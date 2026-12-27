//! 执行计划画布：把 `Plan.roots` 排成自上而下的整齐树，节点是卡片，父子之间是贝塞尔连线。
//!
//! 布局是纯函数（`layout`）：子树宽度自底向上累加，子节点按顺序水平排开，父节点在子节点块的正上方居中，
//! 同一棵子树占用的水平区间互不相交，所以节点框不会重叠；多个根节点并排放置。
//!
//! 视图变换以视口中心为锚点：屏幕位置 = 视口中心 + 平移 + (内容坐标 − 内容中心) × 缩放。
//! 平移为 0 时内容居中，单节点计划因此天然在画布中央。视口尺寸在 `canvas` 预绘制阶段记下，
//! “适配”与选中节点滚入视口都按最近一次的视口计算。
//!
//! 选中与列表视图共享 `QueryPane::plan_selected`；画布容器持有同一个计划焦点，方向键导航照常可用。

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    canvas, div, px, relative, AnyElement, Bounds, Entity, FocusHandle, FontWeight, Hsla, InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement as _,
    PathBuilder, Pixels, ScrollDelta, ScrollEvent, SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _,
};

use crate::i18n::{self, Locale};
use crate::query::plan::{NodeKind, OpKind, Plan, PlanNode};
use crate::ui::kit::{self, Palette, Radius, Space, TypeScale};

use super::plan_view;
use super::QueryPane;

/// 节点槽位的未缩放尺寸与间距：表、操作与子查询卡片占满槽位，JOIN 与虚拟根是槽位中央的小胶囊。
pub const NODE_W: f32 = 236.;
pub const NODE_H: f32 = 104.;
pub const PILL_W: f32 = 176.;
pub const PILL_H: f32 = 52.;
pub const GAP_X: f32 = 28.;
pub const GAP_Y: f32 = 52.;
/// 虚拟根胶囊与下面一层根节点之间的竖向间距。
pub const ROOT_GAP: f32 = 32.;
/// 内容四周的留白。
pub const MARGIN: f32 = 24.;
pub const ZOOM_MIN: f32 = 0.4;
pub const ZOOM_MAX: f32 = 2.0;
/// 多个根节点时加在顶部的虚拟“查询”根的下标（不在 `Plan::lines()` 里）。
pub const VIRTUAL_ROOT: usize = usize::MAX;
/// 按钮缩放的步进倍数。
const ZOOM_STEP: f32 = 1.2;
/// ⌘/Ctrl + 滚轮：每像素滚动量对应的缩放指数。
const WHEEL_ZOOM_RATE: f32 = 0.002;
/// 按行滚动（鼠标滚轮）时一行折算的像素。
const WHEEL_LINE_PX: f32 = 40.;
/// 拖拽超过这个距离才算平移（否则视为点击）。
const DRAG_SLOP: f32 = 3.;
/// 适配视口时四周保留的距离。
const FIT_PAD: f32 = 24.;
/// 自动适配的可读下限（修订 6）：结果区很小时也不缩到看不清，放不下的部分平移查看。
pub const FIT_MIN_ZOOM: f32 = 0.7;
/// 缩放低于该值时卡片只保留标题两行，避免文字挤成一团。
const COMPACT_ZOOM: f32 = 0.6;
const HEAT_BAR_H: f32 = 3.;
const CARD_PAD: f32 = 8.;
const EDGE_W: f32 = 1.4;
const EDGE_HOT_W: f32 = 2.2;
/// 选中卡片外发光的模糊半径与扩散（未缩放）。
const GLOW_BLUR: f32 = 10.;
const GLOW_SPREAD: f32 = 1.;

/// 一张卡片在内容坐标系中的位置（左上角）与尺寸。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NodeBox {
    /// 前序下标，与 `Plan::lines()` 一致；虚拟根为 [`VIRTUAL_ROOT`]。
    pub index: usize,
    /// 计划树里的深度（与列表视图一致）；虚拟根为 0，真实节点在有虚拟根时画在下一层。
    pub depth: usize,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl NodeBox {
    pub fn center_x(&self) -> f32 {
        self.x + self.w / 2.
    }

    pub fn center_y(&self) -> f32 {
        self.y + self.h / 2.
    }
}

/// 父子连线（前序下标；父节点可以是 [`VIRTUAL_ROOT`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edge {
    pub parent: usize,
    pub child: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layout {
    /// 真实节点，按前序下标排列。
    pub nodes: Vec<NodeBox>,
    /// 多个根节点时的虚拟“查询”根：保证各根之间也有连线。
    pub virtual_root: Option<NodeBox>,
    pub edges: Vec<Edge>,
    pub width: f32,
    pub height: f32,
}

impl Layout {
    /// 按下标取卡片（含虚拟根）。
    pub fn node(&self, index: usize) -> Option<&NodeBox> {
        if index == VIRTUAL_ROOT {
            self.virtual_root.as_ref()
        } else {
            self.nodes.get(index)
        }
    }
}

/// 卡片尺寸：JOIN 是紧凑胶囊（按标题和本地化行数文本加宽，最宽不超过槽位），其余占满槽位。
pub fn card_size_for(node: &PlanNode, locale: Locale) -> (f32, f32) {
    match node.node_kind() {
        NodeKind::Join => (pill_width_for(node, locale), PILL_H),
        _ => (NODE_W, NODE_H),
    }
}

/// 估算一段文字在 100% 缩放下的宽度：CJK 等宽字符按一个字号，其余按约 0.62 个字号。
fn text_width(text: &str, size: f32) -> f32 {
    text.chars().map(|ch| if (ch as u32) >= 0x2E80 { size } else { size * 0.62 }).sum()
}

/// 按目标语言的 i18n 行数模板计算 JOIN 胶囊宽度：避免写死中文模板导致英文下截断或过宽。
pub fn pill_width_for(node: &PlanNode, locale: Locale) -> f32 {
    let title = text_width(&node.title(), TypeScale::SM);
    let rows = rows_badge(node, locale).map(|label| text_width(&label, TypeScale::XS) + Space::XS).unwrap_or(0.);
    let loops = loops_badge(node, locale).map(|label| text_width(&label, TypeScale::XS) + Space::XS).unwrap_or(0.);
    let chrome = CARD_PAD * 1.5 * 2. + 14. + Space::XS + 4.;
    (chrome + title + rows + loops).ceil().clamp(PILL_W, NODE_W)
}

/// 确定性整齐树布局（按当前界面语言精确度量 JOIN 胶囊宽度）。
pub fn layout_for(plan: &Plan, locale: Locale) -> Layout {
    layout_with(plan, |node| card_size_for(node, locale))
}

fn layout_with(plan: &Plan, size_of: impl Fn(&PlanNode) -> (f32, f32) + Copy) -> Layout {
    // 先按前序算每个节点的子树宽度（自底向上），再自顶向下放置。
    fn widths(node: &PlanNode, out: &mut Vec<f32>) -> f32 {
        let at = out.len();
        out.push(0.);
        let mut kids = 0.;
        for (n, child) in node.children.iter().enumerate() {
            if n > 0 {
                kids += GAP_X;
            }
            kids += widths(child, out);
        }
        let width = if node.children.is_empty() { NODE_W } else { f32::max(NODE_W, kids) };
        out[at] = width;
        width
    }
    fn subtree_len(node: &PlanNode) -> usize {
        1 + node.children.iter().map(subtree_len).sum::<usize>()
    }
    /// 卡片在槽位里水平、垂直居中。
    fn card(index: usize, depth: usize, top: f32, slot_x: f32, (w, h): (f32, f32)) -> NodeBox {
        NodeBox { index, depth, x: slot_x + (NODE_W - w) / 2., y: top + (NODE_H - h) / 2., w, h }
    }
    struct Ctx<'a> {
        widths: &'a [f32],
        /// 虚拟根占用的顶部高度（没有虚拟根时为 0）。
        band: f32,
        out: Layout,
        max_depth: usize,
    }
    /// 放置一棵子树，返回根卡片的槽位左边。
    fn place(node: &PlanNode, index: usize, left: f32, depth: usize, parent: Option<usize>, ctx: &mut Ctx<'_>, size_of: impl Fn(&PlanNode) -> (f32, f32) + Copy) -> f32 {
        let width = ctx.widths[index];
        let top = MARGIN + ctx.band + depth as f32 * (NODE_H + GAP_Y);
        ctx.max_depth = ctx.max_depth.max(depth);
        let slot = ctx.out.nodes.len();
        ctx.out.nodes.push(card(index, depth, top, left + (width - NODE_W) / 2., size_of(node)));
        if let Some(parent) = parent {
            ctx.out.edges.push(Edge { parent, child: index });
        }
        let mut kids = 0.;
        for (n, child_width) in child_starts(node, index).iter().map(|start| ctx.widths[*start]).enumerate() {
            kids += child_width + if n > 0 { GAP_X } else { 0. };
        }
        let mut cursor = left + (width - kids) / 2.;
        let mut span: Option<(f32, f32)> = None;
        for (child, start) in node.children.iter().zip(child_starts(node, index)) {
            let child_slot = place(child, start, cursor, depth + 1, Some(index), ctx, size_of);
            span = Some(span.map_or((child_slot, child_slot), |(first, _)| (first, child_slot)));
            cursor += ctx.widths[start] + GAP_X;
        }
        // 父节点放在首尾子节点的正中上方；子节点都在本子树区间内，父节点因此也不越界。
        let mut slot_x = left + (width - NODE_W) / 2.;
        if let Some((first, last)) = span {
            slot_x = (first + last) / 2.;
            ctx.out.nodes[slot] = card(index, depth, top, slot_x, size_of(node));
        }
        slot_x
    }
    /// 子节点在前序中的下标：第一个子节点紧跟父节点，之后每个跳过前一个子树的大小。
    fn child_starts(node: &PlanNode, index: usize) -> Vec<usize> {
        let mut at = index + 1;
        node.children
            .iter()
            .map(|child| {
                let start = at;
                at += subtree_len(child);
                start
            })
            .collect()
    }

    let mut out = Layout::default();
    if plan.roots.is_empty() {
        return out;
    }
    let mut all_widths = Vec::new();
    for root in &plan.roots {
        widths(root, &mut all_widths);
    }
    let multi = plan.roots.len() > 1;
    // 虚拟根是一条矮胶囊：只占胶囊高度加较短的间距，不占一整层卡片高度。
    let band = if multi { PILL_H + ROOT_GAP } else { 0. };
    let mut ctx = Ctx { widths: &all_widths, band, out: Layout::default(), max_depth: 0 };
    let mut cursor = MARGIN;
    let mut index = 0;
    let mut root_slots = Vec::new();
    for (n, root) in plan.roots.iter().enumerate() {
        if n > 0 {
            cursor += GAP_X;
        }
        root_slots.push(place(root, index, cursor, 0, multi.then_some(VIRTUAL_ROOT), &mut ctx, size_of));
        cursor += all_widths[index];
        index += subtree_len(root);
    }
    out = Layout { width: cursor + MARGIN, ..ctx.out };
    let max_depth = ctx.max_depth;
    if multi {
        // 虚拟根在各根节点块的正上方居中。
        let first = root_slots.first().copied().unwrap_or(MARGIN);
        let last = root_slots.last().copied().unwrap_or(MARGIN);
        let slot_x = (first + last) / 2.;
        out.virtual_root = Some(NodeBox { index: VIRTUAL_ROOT, depth: 0, x: slot_x + (NODE_W - PILL_W) / 2., y: MARGIN, w: PILL_W, h: PILL_H });
    }
    // 节点按前序下标排好，渲染与测试都可以直接用下标取。
    out.nodes.sort_by_key(|node| node.index);
    out.height = MARGIN * 2. + band + (max_depth + 1) as f32 * NODE_H + max_depth as f32 * GAP_Y;
    out
}

/// 拖拽平移的起点。
#[derive(Clone, Copy, Debug)]
struct Drag {
    x: f32,
    y: f32,
    pan_x: f32,
    pan_y: f32,
    moved: bool,
}

/// 画布视图状态（缩放、平移、拖拽），由 `QueryPane` 跨帧持有。
#[derive(Clone, Debug)]
pub struct CanvasState {
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
    drag: Option<Drag>,
    /// 刚结束的一次拖拽移动过：随后的点击不当作选中节点。
    suppress_click: bool,
    /// 新计划进来后等视口尺寸可用时自动适配一次。
    pub fit_pending: bool,
    /// 最近一次绘制时的视口（窗口坐标）。
    viewport: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// 当前内容尺寸（未缩放）。
    content: (f32, f32),
    /// 用户手动缩放过（按钮、⌘/Ctrl 滚轮）：之后视口尺寸变化不再自动适配，保留用户的缩放。
    user_zoomed: bool,
    /// 最近一次适配时的视口尺寸；没手动缩放时，视口尺寸变了（如结果区最大化）就按新尺寸重新适配。
    fitted_for: Option<(f32, f32)>,
}

impl Default for CanvasState {
    fn default() -> Self {
        Self { zoom: 1., pan_x: 0., pan_y: 0., drag: None, suppress_click: false, fit_pending: true, viewport: Rc::new(Cell::new(None)), content: (0., 0.), user_zoomed: false, fitted_for: None }
    }
}

pub fn clamp_zoom(zoom: f32) -> f32 {
    zoom.clamp(ZOOM_MIN, ZOOM_MAX)
}

impl CanvasState {
    /// 换了一份计划：回到默认视图，等视口可用时自动适配。
    pub fn reset(&mut self) {
        self.zoom = 1.;
        self.pan_x = 0.;
        self.pan_y = 0.;
        self.drag = None;
        self.suppress_click = false;
        self.fit_pending = true;
        self.user_zoomed = false;
        self.fitted_for = None;
    }

    /// 视口尺寸变化时是否自动重新适配：用户没有手动缩放过。
    pub fn auto_fit(&self) -> bool {
        self.fit_pending || !self.user_zoomed
    }

    fn viewport_size(&self) -> Option<(f32, f32)> {
        self.viewport.get().map(|bounds| (bounds.size.width.as_f32(), bounds.size.height.as_f32())).filter(|(w, h)| *w > 1. && *h > 1.)
    }

    /// 每帧渲染前同步内容尺寸；视口已知且有待适配时执行适配。
    /// 用户没手动缩放时，视口尺寸与上次适配时不同（结果区最大化、拖动分隔条）也重新适配。
    pub fn sync(&mut self, content_w: f32, content_h: f32) {
        self.content = (content_w, content_h);
        if let Some((w, h)) = self.viewport_size() {
            if self.fit_pending || (!self.user_zoomed && self.fitted_for != Some((w, h))) {
                self.fit_to(w, h);
                self.fit_pending = false;
            }
        }
    }

    /// 适配视口：整体缩小到能放下（不放大超过 100%，也不低于可读下限 `FIT_MIN_ZOOM`）；
    /// 缩到下限仍放不下时从左上角开始看，其余部分拖动或滚轮平移。
    pub fn fit_to(&mut self, viewport_w: f32, viewport_h: f32) {
        self.fitted_for = Some((viewport_w, viewport_h));
        let (w, h) = self.content;
        if w <= 1. || h <= 1. {
            self.zoom = 1.;
            self.pan_x = 0.;
            self.pan_y = 0.;
            return;
        }
        let zx = (viewport_w - FIT_PAD * 2.).max(1.) / w;
        let zy = (viewport_h - FIT_PAD * 2.).max(1.) / h;
        self.zoom = zx.min(zy).clamp(FIT_MIN_ZOOM, 1.);
        let scaled_w = w * self.zoom;
        self.pan_x = if scaled_w > viewport_w { (scaled_w - viewport_w) / 2. } else { 0. };
        let scaled_h = h * self.zoom;
        self.pan_y = if scaled_h > viewport_h { (scaled_h - viewport_h) / 2. } else { 0. };
    }

    /// “适配”按钮：回到自动适配，之后视口尺寸变化也跟着重新适配。
    pub fn fit(&mut self) {
        self.user_zoomed = false;
        match self.viewport_size() {
            Some((w, h)) => {
                self.fit_to(w, h);
                self.fit_pending = false;
            }
            None => self.fit_pending = true,
        }
    }

    /// 以视口内某点（相对视口中心）为不动点缩放。
    pub fn zoom_at(&mut self, zoom: f32, at_x: f32, at_y: f32) {
        let next = clamp_zoom(zoom);
        self.user_zoomed = true;
        let ratio = next / self.zoom;
        self.pan_x = at_x - (at_x - self.pan_x) * ratio;
        self.pan_y = at_y - (at_y - self.pan_y) * ratio;
        self.zoom = next;
    }

    pub fn zoom_in(&mut self) {
        self.zoom_at(self.zoom * ZOOM_STEP, 0., 0.);
    }

    pub fn zoom_out(&mut self) {
        self.zoom_at(self.zoom / ZOOM_STEP, 0., 0.);
    }

    pub fn zoom_reset(&mut self) {
        self.zoom_at(1., 0., 0.);
    }

    /// 滚轮：普通滚动平移，⌘/Ctrl + 滚动以指针为中心缩放。`at` 为指针相对视口中心的位置。
    pub fn wheel(&mut self, dx: f32, dy: f32, zoom_modifier: bool, at: (f32, f32)) {
        if zoom_modifier {
            if dy.abs() > f32::EPSILON {
                self.zoom_at(self.zoom * (dy * WHEEL_ZOOM_RATE).exp(), at.0, at.1);
            }
        } else {
            self.pan_x += dx;
            self.pan_y += dy;
        }
    }

    pub fn begin_drag(&mut self, x: f32, y: f32) {
        self.suppress_click = false;
        self.drag = Some(Drag { x, y, pan_x: self.pan_x, pan_y: self.pan_y, moved: false });
    }

    /// 拖拽中：返回是否改变了平移。
    pub fn move_drag(&mut self, x: f32, y: f32) -> bool {
        let Some(drag) = self.drag.as_mut() else { return false };
        let dx = x - drag.x;
        let dy = y - drag.y;
        if !drag.moved && dx.abs() < DRAG_SLOP && dy.abs() < DRAG_SLOP {
            return false;
        }
        drag.moved = true;
        self.pan_x = drag.pan_x + dx;
        self.pan_y = drag.pan_y + dy;
        true
    }

    pub fn end_drag(&mut self) {
        if let Some(drag) = self.drag.take() {
            self.suppress_click = drag.moved;
        }
    }

    pub fn dragging(&self) -> bool {
        self.drag.is_some_and(|drag| drag.moved)
    }

    /// 点击节点前调用：刚拖拽过的这一下不算点击。
    pub fn take_click(&mut self) -> bool {
        let moved = self.dragging() || self.suppress_click;
        self.suppress_click = false;
        !moved
    }

    /// 节点相对视口中心的屏幕偏移（左上角）。
    pub fn node_offset(&self, node: &NodeBox) -> (f32, f32) {
        let (w, h) = self.content;
        (self.pan_x + (node.x - w / 2.) * self.zoom, self.pan_y + (node.y - h / 2.) * self.zoom)
    }

    /// 选中节点不完整在视口内时，把它移到视口中央。视口未知时不动。
    pub fn reveal(&mut self, node: &NodeBox) {
        let Some((vw, vh)) = self.viewport_size() else { return };
        let (x, y) = self.node_offset(node);
        let (w, h) = (node.w * self.zoom, node.h * self.zoom);
        let inside = x >= -vw / 2. && x + w <= vw / 2. && y >= -vh / 2. && y + h <= vh / 2.;
        if !inside {
            let (cw, ch) = self.content;
            self.pan_x = -(node.center_x() - cw / 2.) * self.zoom;
            self.pan_y = -(node.center_y() - ch / 2.) * self.zoom;
        }
    }

    fn viewport_cell(&self) -> Rc<Cell<Option<Bounds<Pixels>>>> {
        Rc::clone(&self.viewport)
    }
}

fn wheel_delta(delta: &ScrollDelta) -> (f32, f32) {
    match delta {
        ScrollDelta::Pixels(point) => (point.x.as_f32(), point.y.as_f32()),
        ScrollDelta::Lines(point) => (point.x * WHEEL_LINE_PX, point.y * WHEEL_LINE_PX),
    }
}

fn op_icon(node: &PlanNode, p: &Palette) -> (IconName, Hsla) {
    let warn = !node.issues.is_empty();
    match node.kind() {
        OpKind::Scan => (IconName::Rows3, if warn { p.danger } else { p.text_muted }),
        OpKind::Seek => (IconName::Search, p.ok),
        OpKind::Join => (IconName::Merge, p.info),
        OpKind::Sort => (IconName::ArrowDownWideNarrow, if warn { p.warn } else { p.text_muted }),
        OpKind::Aggregate => (IconName::Sigma, p.info),
        OpKind::Other => (IconName::Circle, p.text_faint),
    }
}

/// 卡片绘制用的缩放后尺寸。
struct CardStyle {
    zoom: f32,
    text_sm: f32,
    text_xs: f32,
    radius: f32,
    tag_radius: f32,
    pad: f32,
    gap: f32,
    compact: bool,
    mono: SharedString,
}

impl CardStyle {
    fn chip(&self, label: impl Into<SharedString>, fg: Hsla, bg: Hsla) -> gpui_kit::Div {
        let (text_xs, tag_radius) = (self.text_xs, self.tag_radius);
        div()
            .flex_none()
            .px(px(self.gap * 1.5))
            .rounded(px(tag_radius))
            .bg(bg)
            .text_size(px(text_xs))
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .child(label.into())
    }
}

/// JOIN 节点：紧凑胶囊，连接方式加产出行数（与卡片徽标同一份文案，实际执行分析时并列预估与循环次数）。
fn join_pill(node: &PlanNode, style: &CardStyle, locale: Locale, p: &Palette) -> AnyElement {
    let (text_sm, text_xs) = (style.text_sm, style.text_xs);
    let rows = rows_badge(node, locale);
    let loops = loops_badge(node, locale);
    div()
        .size_full()
        .px(px(style.pad * 1.5))
        .flex()
        .items_center()
        .gap(px(style.gap))
        .child(kit::icon(IconName::Merge, 14. * style.zoom, p.info))
        // 名称独占一行，行数与循环次数在下一行：指标再长也不会把操作名挤没。
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(div().truncate().text_size(px(text_sm)).font_weight(FontWeight::SEMIBOLD).text_color(p.text).child(SharedString::from(node.title())))
                .when(rows.is_some() || loops.is_some(), |this| {
                    let metrics = [rows, loops].into_iter().flatten().collect::<Vec<_>>().join(" · ");
                    this.child(div().truncate().text_size(px(text_xs)).font_features(kit::tabular_figures()).text_color(p.text_muted).child(SharedString::from(metrics)))
                }),
        )
        .into_any_element()
}

/// 紧凑行数：千以下原样，其余用 K / M / B 加一位小数（1.2K、3M）。
pub(super) fn count_text(value: f64) -> String {
    let value = value.max(0.).round();
    if value < 1e3 {
        return format!("{value:.0}");
    }
    const UNITS: [(f64, &str); 3] = [(1e3, "K"), (1e6, "M"), (1e9, "B")];
    // 从能用的最大单位往下找起点；按一位小数四舍五入后到 1000 就进位到下一个单位（999_950 → 1M，而不是 1000K）。
    let mut at = UNITS.iter().rposition(|(scale, _)| value >= *scale).unwrap_or(0);
    let mut scaled = (value / UNITS[at].0 * 10.).round() / 10.;
    while scaled >= 1000. && at + 1 < UNITS.len() {
        at += 1;
        scaled = (value / UNITS[at].0 * 10.).round() / 10.;
    }
    let text = format!("{scaled:.1}");
    format!("{}{}", text.trim_end_matches('0').trim_end_matches('.'), UNITS[at].1)
}

/// 卡片右上角的行数：实际执行分析带回实际行数时与预估并列（“实际 / 预估”），不做差值阈值；
/// 只有预估时显示预估扫描行数，过滤率低于 100% 时追加过滤率和产出行数（≈ 行数 × 过滤率 / 100），如 “1.2K 行 · 10% → 120”。
pub(super) fn rows_badge(node: &PlanNode, locale: Locale) -> Option<String> {
    if let Some(actual) = node.actual_rows {
        let actual_text = i18n::fill(&i18n::text(locale, "query.plan.actualRowsSummary"), &[("rows", &count_text(actual))]);
        return Some(match node.rows {
            Some(rows) => i18n::fill(&i18n::text(locale, "query.plan.actualAndEstRows"), &[("actual", &count_text(actual)), ("rows", &count_text(rows))]),
            None => actual_text,
        });
    }
    let rows = node.rows?;
    match node.filtered.filter(|filtered| *filtered < 100.) {
        Some(filtered) => {
            let filtered = filtered.max(0.);
            let output = rows * filtered / 100.;
            Some(i18n::fill(
                &i18n::text(locale, "query.plan.rowsFiltered"),
                &[("rows", &count_text(rows)), ("filtered", &plan_view::percent_text(filtered)), ("output", &count_text(output))],
            ))
        }
        None => Some(i18n::fill(&i18n::text(locale, "query.plan.estRows"), &[("rows", &count_text(rows))])),
    }
}

/// 卡片上的循环次数：只有实际执行分析带回循环次数时才显示（详情面板另有完整指标）。
pub(super) fn loops_badge(node: &PlanNode, locale: Locale) -> Option<String> {
    node.loops.map(|loops| i18n::fill(&i18n::text(locale, "query.plan.loopsBadge"), &[("loops", &count_text(loops as f64))]))
}

/// 表、操作与子查询卡片：顶部热度条；标题（表名加别名）与访问类型标签；代价或耗时、行数一行；
/// 索引或条件一行；底部风险标签。
#[allow(clippy::too_many_arguments)]
fn node_card(node: &PlanNode, kind: NodeKind, share: Option<f32>, time_share: bool, style: &CardStyle, locale: Locale, p: &Palette) -> AnyElement {
    let heat = share.map(|share| plan_view::heat_bar_color(share, p));
    let (gap, text_sm, text_xs) = (style.gap, style.text_sm, style.text_xs);
    let (icon, tone) = op_icon(node, p);
    let icon = match kind {
        NodeKind::Table => IconName::Table,
        NodeKind::Subquery => IconName::Braces,
        _ => icon,
    };

    // 角标：左上相对代价（有代价数据时），右上行数。
    let cost_badge = if time_share {
        node.actual_time_ms.map(plan_view::time_ms_text)
    } else {
        node.cost.map(|cost| format!("{} {}", i18n::text(locale, "query.plan.cost"), plan_view::cost_text(cost)))
    }
    .map(|text| match share {
        Some(share) => format!("{text} · {}%", (share * 100.).round() as i32),
        None => text,
    });
    let rows_badge = rows_badge(node, locale);
    let loops_badge = loops_badge(node, locale);
    let hot = share.is_some_and(|share| share > 0.6);
    // 角标行放不下时换行而不是截断：实际/预估行数、循环次数与耗时占比都要看得全。
    let badges = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(gap))
        .min_w_0()
        .min_h(px(style.text_xs * 1.4))
        .text_size(px(text_xs))
        .font_features(kit::tabular_figures())
        .child(
            div()
                .flex_none()
                .text_color(if hot { p.danger } else { p.text_faint })
                .child(SharedString::from(cost_badge.unwrap_or_default())),
        )
        .when_some(rows_badge, |this, rows| this.child(div().flex_none().text_color(p.text_muted).child(SharedString::from(rows))))
        .when_some(loops_badge, |this, loops| this.child(div().flex_none().text_color(p.text_faint).child(SharedString::from(loops))));

    // 标题：表名（加别名）或操作名；访问类型是带颜色的标签，没有访问类型的表节点用操作名作标签。
    let mut title = div()
        .flex()
        .items_center()
        .gap(px(gap))
        .min_w_0()
        .child(kit::icon(icon, 14. * style.zoom, if kind == NodeKind::Table { p.accent_text } else { tone }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .when(kind == NodeKind::Table, |this| this.font_family(style.mono.clone()))
                .text_size(px(text_sm))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(SharedString::from(node.title())),
        );
    match (&node.access_type, kind) {
        (Some(access), _) => {
            let (fg, bg) = plan_view::access_type_colors(access, p);
            title = title.child(style.chip(access.clone(), fg, bg));
        }
        (None, NodeKind::Table) => title = title.child(style.chip(node.op.clone(), p.text_muted, p.badge)),
        _ => {}
    }

    let mut inner = div()
        .flex_1()
        .min_h_0()
        .px(px(style.pad))
        .py(px(style.pad * 0.6))
        .flex()
        .flex_col()
        .gap(px(gap))
        .child(title)
        .child(badges);
    if !style.compact {
        // 索引（粗体，与 Workbench 一致）或条件；非表节点的对象也在这一行。
        let line = node
            .key_used
            .clone()
            .map(|key| (true, key))
            .or_else(|| node.object.clone().filter(|_| kind != NodeKind::Table).map(|object| (false, object)))
            .or_else(|| {
                let detail = node.detail.trim();
                (!detail.is_empty()).then(|| (false, detail.to_owned()))
            });
        inner = inner.child(div().flex().items_center().gap(px(gap)).min_w_0().h(px(style.text_xs * 1.4)).when_some(line, |this, (is_key, text)| {
            this.when(is_key, |this| this.child(kit::icon(IconName::Key, 11. * style.zoom, p.text_faint))).child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(style.mono.clone())
                    .text_size(px(text_xs))
                    .when(is_key, |this| this.font_weight(FontWeight::BOLD).text_color(p.text))
                    .when(!is_key, |this| this.text_color(p.text_muted))
                    .child(SharedString::from(text)),
            )
        }));
        // 底部风险标签：全表扫描、临时排序、临时表；覆盖索引是正面标签。
        let mut tags = div().flex().items_center().gap(px(gap)).min_w_0().overflow_hidden();
        for issue in &node.issues {
            tags = tags.child(style.chip(i18n::text(locale, issue.label_key()), p.danger, p.danger_soft));
        }
        if node.covering_index {
            tags = tags.child(style.chip(i18n::text(locale, "query.plan.coveringIndex"), p.ok, p.ok_soft));
        }
        inner = inner.child(tags);
    }
    div()
        .size_full()
        .flex()
        .flex_col()
        .child(
            div()
                .flex_none()
                .h(px(HEAT_BAR_H * style.zoom))
                .w_full()
                .bg(p.sunken)
                .when_some(share.zip(heat), |this, (share, color)| this.child(div().h_full().w(relative(share.max(0.02))).bg(color))),
        )
        .child(inner)
        .into_any_element()
}

/// 一条连线：起点、终点（相对视口中心）与是否高亮。
type Wire = ((f32, f32), (f32, f32), bool);

/// 画布视图需要的只读输入。
pub struct CanvasView<'a> {
    pub plan: &'a Plan,
    pub layout: &'a Layout,
    pub state: &'a CanvasState,
    pub selected: usize,
    pub locale: Locale,
    pub mono: SharedString,
    pub focus: FocusHandle,
}

impl CanvasView<'_> {
    pub fn render(&self, p: &Palette, entity: &Entity<QueryPane>) -> AnyElement {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let lines = self.plan.lines();
        let zoom = self.state.zoom;
        let total_cost = self.plan.total_cost().filter(|cost| *cost > 0.);
        let total_time = self.plan.total_actual_time_ms().filter(|time| *time > 0.);
        let use_time_share = total_time.is_some();
        let multi = lines.len() > 1;

        // 连线：父卡片底部中点到子卡片顶部中点的竖向贝塞尔；与选中节点相连的边高亮。
        let mut wires: Vec<Wire> = Vec::new();
        for edge in &self.layout.edges {
            let (Some(from), Some(to)) = (self.layout.node(edge.parent), self.layout.node(edge.child)) else { continue };
            let (fx, fy) = self.state.node_offset(from);
            let (tx, ty) = self.state.node_offset(to);
            let hot = edge.parent == self.selected || edge.child == self.selected;
            wires.push(((fx + from.w * zoom / 2., fy + from.h * zoom), (tx + to.w * zoom / 2., ty), hot));
        }
        let (wire, hot_wire) = (p.line_strong, p.accent);
        let viewport = self.state.viewport_cell();
        let auto_fit = self.state.auto_fit();
        let notify_entity = entity.clone();
        let wires_layer = canvas(
            move |bounds, window, _| {
                let previous = viewport.get();
                viewport.set(Some(bounds));
                // 第一次拿到视口尺寸（或尺寸变了）且需要自动适配：下一帧按真实尺寸重画。
                if auto_fit && previous.map(|old| old.size) != Some(bounds.size) {
                    let entity = notify_entity.clone();
                    window.on_next_frame(move |_, cx| entity.update(cx, |_, cx| cx.notify()));
                }
            },
            move |bounds, _, window, _| {
                let center = bounds.center();
                for ((sx, sy), (ex, ey), hot) in &wires {
                    let start = center + gpui_kit::point(px(*sx), px(*sy));
                    let end = center + gpui_kit::point(px(*ex), px(*ey));
                    let bend = ((end.y - start.y) / 2.).max(px(GAP_Y * 0.3));
                    let c1 = gpui_kit::point(start.x, start.y + bend);
                    let c2 = gpui_kit::point(end.x, end.y - bend);
                    let mut builder = PathBuilder::stroke(px(if *hot { EDGE_HOT_W } else { EDGE_W }));
                    builder.move_to(start);
                    builder.cubic_bezier_to(end, c1, c2);
                    if let Ok(path) = builder.build() {
                        window.paint_path(path, if *hot { hot_wire } else { wire });
                    }
                }
            },
        )
        .absolute()
        .inset_0();

        // 卡片挂在视口中心的零尺寸锚点上，偏移即 `node_offset`。
        let style = CardStyle {
            zoom,
            text_sm: TypeScale::SM * zoom,
            text_xs: TypeScale::XS * zoom,
            radius: Radius::PANEL * zoom,
            tag_radius: Radius::TAG * zoom,
            pad: CARD_PAD * zoom,
            gap: Space::XS * zoom,
            compact: zoom < COMPACT_ZOOM,
            mono: self.mono.clone(),
        };
        let (text_sm, radius) = (style.text_sm, style.radius);
        let mut anchor = div().absolute().left(relative(0.5)).top(relative(0.5)).size_0();
        if let Some(root) = &self.layout.virtual_root {
            let (x, y) = self.state.node_offset(root);
            anchor = anchor.child(
                div()
                    .id("query-plan-card-root")
                    .test_support()
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(root.w * zoom))
                    .h(px(root.h * zoom))
                    .rounded_full()
                    .border_1()
                    .border_color(p.line_strong)
                    .bg(p.raised)
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(style.gap))
                    .child(kit::icon(IconName::Route, 14. * zoom, p.accent_text))
                    .child(div().text_size(px(text_sm)).font_weight(FontWeight::SEMIBOLD).text_color(p.text).child(t("query.plan.canvas.root"))),
            );
        }
        for (line, node_box) in lines.iter().zip(&self.layout.nodes) {
            let node = line.node;
            let index = node_box.index;
            let (x, y) = self.state.node_offset(node_box);
            let is_selected = index == self.selected;
            let share = if use_time_share { plan_view::cost_share(node.actual_time_ms, total_time) } else { plan_view::cost_share(node.cost, total_cost) };
            let share = share.filter(|_| multi);
            let kind = node.node_kind();
            let body = match kind {
                NodeKind::Join => join_pill(node, &style, locale, p),
                _ => node_card(node, kind, share, use_time_share, &style, locale, p),
            };
            let warn = !node.issues.is_empty();
            let border = if is_selected {
                p.accent
            } else if warn {
                p.danger
            } else {
                p.line_strong
            };
            // 选中态只用强调色边框加外发光，底色不变，文字始终清晰可读。
            let glow = gpui_kit::BoxShadow {
                color: p.accent.opacity(if p.dark { 0.55 } else { 0.4 }),
                offset: Default::default(),
                blur_radius: px(GLOW_BLUR * zoom),
                spread_radius: px(GLOW_SPREAD * zoom),
                inset: false,
            };
            let mut card = div()
                .id(SharedString::from(format!("query-plan-card-{index}")))
                .test_support()
                .role(gpui_kit::Role::TreeItem)
                .aria_label(SharedString::from(plan_view::node_label(&lines, index)))
                .aria_selected(is_selected)
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(node_box.w * zoom))
                .h(px(node_box.h * zoom))
                .border_color(border)
                .when(is_selected, |this| this.border_2().shadow(vec![glow]))
                .when(!is_selected, |this| this.border_1().shadow_sm().hover(|style| style.border_color(p.accent)))
                .when(kind == NodeKind::Subquery && !is_selected, |this| this.border_dashed())
                .bg(if kind == NodeKind::Subquery { p.raised } else { p.surface })
                .when(kind == NodeKind::Join, |this| this.rounded_full())
                .when(kind != NodeKind::Join, |this| this.rounded(px(radius)))
                .overflow_hidden()
                .cursor_pointer()
                .child(body);
            let focus = self.focus.clone();
            let select = entity.clone();
            card = card.on_click(move |_, window, cx| {
                let accept = select.update(cx, |pane, _| pane.plan_canvas.take_click());
                if accept {
                    window.focus(&focus, cx);
                    select.update(cx, |pane, cx| pane.command(&format!("plan-select:{index}"), cx));
                }
            });
            anchor = anchor.child(card);
        }

        // 右上角工具条：适配 / 100% / − / +，以及当前缩放比例。
        let act = |id: &'static str| {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut gpui_kit::Window, cx: &mut gpui_kit::App| entity.update(cx, |pane, cx| pane.command(id, cx))
        };
        let tools = div()
            .id("query-plan-canvas-tools")
            .test_support()
            .flex()
            .items_center()
            .gap(px(Space::XXS))
            .p(px(Space::XXS))
            .rounded(px(Radius::CONTROL))
            .bg(p.surface)
            .border_1()
            .border_color(p.line_soft)
            .shadow_sm()
            // 工具条上的点击不开始平移拖拽。
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(kit::tool_button("plan-canvas-fit", Some(IconName::Maximize), t("query.plan.canvas.fit"), act("plan-canvas:fit")).tooltip(t("query.plan.canvas.fit")))
            .child(kit::icon_button("plan-canvas-zoom-out", IconName::Minus, t("query.plan.canvas.zoomOut"), act("plan-canvas:out")).tooltip(t("query.plan.canvas.zoomOut")))
            // 缩放比例就是复位按钮，与关系图一致：点一下回到 100%。
            .child(
                kit::tool_button("plan-canvas-reset", None, SharedString::from(format!("{}%", (zoom * 100.).round() as i32)), act("plan-canvas:reset"))
                    .tooltip(t("query.plan.canvas.resetTip")),
            )
            .child(kit::icon_button("plan-canvas-zoom-in", IconName::Plus, t("query.plan.canvas.zoomIn"), act("plan-canvas:in")).tooltip(t("query.plan.canvas.zoomIn")));

        let ring = p.accent;
        let nav = entity.clone();
        let wheel_entity = entity.clone();
        let down_entity = entity.clone();
        let move_entity = entity.clone();
        let up_entity = entity.clone();
        let viewport = div()
            .id("query-plan-canvas")
            .test_support()
            .role(gpui_kit::Role::Tree)
            .aria_label(t("query.plan.title"))
            .track_focus(&self.focus)
            .border_1()
            .border_color(gpui_kit::transparent_black())
            .focus_visible(move |style| style.border_color(ring))
            .on_key_down(move |event: &gpui_kit::KeyDownEvent, _, cx| {
                if let Some(key) = plan_view::nav_key(event) {
                    cx.stop_propagation();
                    nav.update(cx, |pane, cx| pane.command(&format!("plan-nav:{key}"), cx));
                }
            })
            .on_scroll(move |event: &ScrollEvent, _, cx| {
                let (dx, dy) = wheel_delta(&event.delta);
                let zoom_modifier = event.modifiers.platform || event.modifiers.control;
                wheel_entity.update(cx, |pane, cx| {
                    let at = pane
                        .plan_canvas
                        .viewport
                        .get()
                        .map(|bounds| {
                            let center = bounds.center();
                            ((event.position.x - center.x).as_f32(), (event.position.y - center.y).as_f32())
                        })
                        .unwrap_or((0., 0.));
                    pane.plan_canvas.wheel(dx, dy, zoom_modifier, at);
                    cx.notify();
                });
            })
            .on_mouse_down(MouseButton::Left, move |event: &MouseDownEvent, _, cx| {
                down_entity.update(cx, |pane, _| pane.plan_canvas.begin_drag(event.position.x.as_f32(), event.position.y.as_f32()));
            })
            .on_mouse_move(move |event: &MouseMoveEvent, _, cx| {
                move_entity.update(cx, |pane, cx| {
                    if pane.plan_canvas.move_drag(event.position.x.as_f32(), event.position.y.as_f32()) {
                        cx.notify();
                    }
                });
            })
            .on_mouse_up(MouseButton::Left, move |_: &gpui_kit::MouseUpEvent, _, cx| {
                up_entity.update(cx, |pane, cx| {
                    let was = pane.plan_canvas.dragging();
                    pane.plan_canvas.end_drag();
                    if was {
                        cx.notify();
                    }
                });
            })
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(p.chrome)
            .child(wires_layer)
            .child(anchor);
        // 工具条放在画布视口外的顶部行：缩小或窄窗口时不会压住任何节点卡片（历史 760 重叠缺陷）。
        div()
            .id("query-plan-canvas-wrap")
            .test_support()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("query-plan-canvas-toolbar")
                    .test_support()
                    .flex_none()
                    .w_full()
                    .px(px(Space::MD))
                    .py(px(Space::XXS))
                    .flex()
                    .justify_end()
                    .bg(p.chrome)
                    .child(tools),
            )
            .child(viewport)
            .into_any_element()
    }
}
