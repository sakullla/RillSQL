//! 共享页签：工作项、查询结果与固定结果共用同一份几何、状态与滚动规则。
//!
//! 业务层仍拥有自己的语义（工作项切换、结果选择、固定与重命名、关闭确认），
//! 但类型图标、标题、选中/运行/未保存、关闭动作、完整标题和横向滚动只在这里实现一次。
//! 页面不再自绘第二套页签样式。

use gpui_kit::assets::IconName;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyView, ElementId, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, div, px,
};

use super::kit::{self, HitArea, IconSize, Metrics, Palette, Radius, Space, Tip as _, TypeScale};

/// 页签最大宽度：长标题在这里截断，完整标题留在 tooltip 与无障碍名称上。
pub const TAB_MAX_W: f32 = 220.;
/// 页签最小宽度：标题很短（新建的空查询）也保持可点，关闭动作不与标题挤在一起。
pub const TAB_MIN_W: f32 = 96.;
/// 标题的显示宽度预算（半角字符计 1，全角计 2）：约等于最大页签宽度去掉图标、
/// 间距和关闭动作后，SM 字号能放下的宽度。超出时在中间省略，保留开头和结尾
/// （`orders_2024_…_backup`），同前缀的多张表仍能靠结尾区分。
pub const TAB_TITLE_UNITS: usize = 26;
/// 类型图标、标题与未保存标记之间的间距。
pub const TAB_GAP: f32 = 7.;
/// 左侧内边距：图标不贴边。
pub const TAB_PAD_L: f32 = 10.;
/// 右侧内边距：关闭动作与相邻页签之间留出呼吸。
pub const TAB_PAD_R: f32 = 5.;
/// 当前页签选中指示条高度（线条，不是控件）。
const TAB_MARK_H: f32 = 2.;

/// 页签呈现形态：区分顶部融合工作区页签与面板内子页签，均去除厚重竖向分隔线。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TabStyle {
    /// 面板内结果子页签（查询结果、固定结果、消息日志）：底线指示条，贴合内容区。
    #[default]
    Panel,
    /// 标题栏里的工作区页签：激活项是一张与内容同色的圆角卡片，生产与测试连接在左缘有细色条。
    Workspace,
}

/// 一个页签的表现数据。点击后做什么由调用方挂事件，组件不持有业务语义。
#[derive(Clone)]
pub struct TabSpec {
    /// 元素 id，同时是测试与无障碍定位用的名字（例如 `tab-3`）。
    pub id: SharedString,
    pub icon: IconName,
    pub title: SharedString,
    pub active: bool,
    pub quiet: bool,
    pub running: bool,
    pub dirty: bool,
    /// 是否关联生产环境连接：指示条与图标改用危险色，防止跨环境误操作。
    pub prod: bool,
    /// 所属连接开了只读：标题后画一枚小锁（R1）。
    pub read_only: bool,
    /// 连接环境语义标识（如 `prod` / `test` / `dev` / `info`）：工作区页签左缘呈现 2px 细色条。
    pub env: Option<SharedString>,
    /// 连接/库上下文说明（例如 `Atlas / orders · PROD`）：进入 tooltip，不占页签宽度。
    pub context: Option<SharedString>,
    /// 仅同名工作项展示区分标识，标题与持久化数据保持原样。
    pub qualifier: Option<SharedString>,
    /// 状态短标签（已翻译，例如“未保存”）：进入 tooltip，状态不只靠颜色表达。
    pub status: Option<SharedString>,
    /// 预览标签（单击对象树打开、会被下一次单击就地替换）：标题用斜体区分，双击或操作后转为固定标签。
    pub preview: bool,
    /// 固定标签：标题后画一个小图钉，状态写进 tooltip。
    pub pinned: Option<SharedString>,
    /// 运行中的转圈：调用方持有的隔离实体（`ui::spinner_view`），动画帧只通知它自己。
    /// 没给时运行态只把类型图标改成强调色，不在页签里直接画动画。
    pub spinner: Option<AnyView>,
    /// 页签形态：面板子页签或融合顶栏工作区页签。
    pub style: TabStyle,
    /// 不画类型图标：同一排页签都是同一类东西时，图标不说明任何事。
    pub plain: bool,
}

impl TabSpec {
    pub fn new(id: impl Into<SharedString>, icon: IconName, title: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            icon,
            title: title.into(),
            active: false,
            quiet: false,
            running: false,
            dirty: false,
            prod: false,
            read_only: false,
            env: None,
            context: None,
            qualifier: None,
            status: None,
            preview: false,
            pinned: None,
            spinner: None,
            style: TabStyle::Panel,
            plain: false,
        }
    }

    /// 只有文字，不画类型图标。
    pub fn plain(mut self, plain: bool) -> Self {
        self.plain = plain;
        self
    }

    /// 切换为融合顶栏工作区页签样式。
    #[allow(dead_code)] // 由 T2 融合顶栏工作区标签条接入。
    pub fn workspace(mut self) -> Self {
        self.style = TabStyle::Workspace;
        self
    }

    /// 显式指定页签样式。
    #[allow(dead_code)]
    pub fn style(mut self, style: TabStyle) -> Self {
        self.style = style;
        self
    }

    /// 运行中的转圈视图；只在 `running` 时画出来。
    pub fn spinner(mut self, spinner: Option<AnyView>) -> Self {
        self.spinner = spinner;
        self
    }

    /// 固定标签；参数是 tooltip 里的状态文字（已翻译）。
    pub fn pinned(mut self, label: Option<SharedString>) -> Self {
        self.pinned = label;
        self
    }

    /// 选中但不在当前侧（分屏）：保留选中的底色，文字退到次要。
    pub fn quiet(mut self, quiet: bool) -> Self {
        self.quiet = quiet;
        self
    }

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    pub fn running(mut self, running: bool) -> Self {
        self.running = running;
        self
    }

    /// 生产环境警示与连接上下文提示。
    pub fn prod(mut self, prod: bool) -> Self {
        self.prod = prod;
        self
    }

    /// 页签所属连接开了只读：标题后画一枚小锁，状态写进 tooltip（R1）。
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// 绑定连接环境语义标识（`prod`/`test`/`dev`/`info`），工作区页签据此绘制左缘细色条。
    pub fn env(mut self, env: Option<SharedString>) -> Self {
        self.env = env;
        self
    }

    /// 解析页签环境色与是否按生产态着色：仅识别 `kit::env_tint` 支持的色阶；未识别时按 `self.prod` 回退。
    fn resolve_env_tint(&self, p: &Palette) -> Option<(gpui_kit::Hsla, bool)> {
        if let Some(env) = self.env.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
            if let Some((fg, _)) = kit::env_tint(env, p) {
                let is_prod = env.eq_ignore_ascii_case("prod") || env.eq_ignore_ascii_case("production");
                return Some((fg, is_prod));
            }
        }
        self.prod.then_some((p.danger, true))
    }

    pub fn qualifier(mut self, qualifier: Option<SharedString>) -> Self {
        self.qualifier = qualifier;
        self
    }

    pub fn context(mut self, context: Option<SharedString>) -> Self {
        self.context = context;
        self
    }

    pub fn preview(mut self, preview: bool) -> Self {
        self.preview = preview;
        self
    }

    /// 未保存修改：画标记，并把状态写进 tooltip。
    pub fn dirty(mut self, dirty: bool, status: Option<SharedString>) -> Self {
        self.dirty = dirty;
        self.status = status;
        self
    }

    /// 完整标题：截断后仍可获取，连接上下文与未保存状态一并带上。
    fn hint(&self) -> SharedString {
        let mut parts = vec![self.title.to_string()];
        if self.read_only {
            parts.push(crate::i18n::text(crate::i18n::interface_locale(), "ui.readonly.tag"));
        }
        if let Some(ctx) = self.context.as_ref().filter(|ctx| !ctx.is_empty()) {
            parts.push(ctx.to_string());
        }
        if let Some(extra) = &self.qualifier {
            if !parts.iter().any(|part| part == extra.as_ref()) {
                parts.push(extra.to_string());
            }
        }
        if let Some(pinned) = self.pinned.as_ref().filter(|label| !label.is_empty()) {
            parts.push(pinned.to_string());
        }
        if self.dirty {
            if let Some(status) = self.status.as_ref().filter(|s| !s.is_empty()) {
                parts.push(status.to_string());
            }
        }
        SharedString::from(parts.join(" · "))
    }
}

/// 页签主体：高度撑满页签条，图标、标题、未保存标记和关闭动作共用同一条垂直中心。
/// 返回的元素由调用方继续挂 on_click / 右键 / 中键，再追加 `close_action`。
pub fn tab(spec: TabSpec, p: &Palette) -> impl IntoElement + gpui_kit::ParentElement + gpui_kit::StatefulInteractiveElement {
    // 显示用的标题在中间省略；完整标题仍在 tooltip 与无障碍名称上。
    let title_units = if spec.qualifier.is_some() { 13 } else { TAB_TITLE_UNITS };
    let title = SharedString::from(middle_ellipsis(&spec.title, title_units));
    let hint = spec.hint();
    let resolved_env = spec.resolve_env_tint(p);
    let env_color = resolved_env.map(|(fg, _)| fg);
    let is_prod = resolved_env.is_some_and(|(_, prod)| prod);
    let strong = spec.active && !spec.quiet;
    let tone = if strong { p.text } else { p.text_muted };
    let icon_tone = if is_prod { p.danger } else if strong { p.accent_text } else { p.text_muted };
    let weight = if strong { FontWeight::SEMIBOLD } else { FontWeight::NORMAL };
    // 图标与转圈占同一个方形槽位，页签在运行/空闲之间切换时标题不左右跳。
    let slot = |child: AnyElement| {
        div()
            .id(ElementId::Name(SharedString::from(format!("{}-icon", spec.id))))
            .test_support()
            .flex_none()
            .size(px(IconSize::CONTROL))
            .flex()
            .items_center()
            .justify_center()
            .child(child)
            .into_any_element()
    };
    let leading = if let Some(spinner) = spec.spinner.clone().filter(|_| spec.running) {
        slot(spinner.into_any_element())
    } else if spec.running {
        slot(kit::icon(spec.icon, IconSize::CONTROL, p.accent).into_any_element())
    } else {
        slot(kit::icon(spec.icon, IconSize::CONTROL, icon_tone).into_any_element())
    };
    let workspace = spec.style == TabStyle::Workspace;
    // 面板页签用底线表示选中；工作区页签的左缘色条只提醒需要留意的环境（生产、测试），
    // 开发与本地连接不画，环境名在提示与上下文栏里。
    let mark_color = if workspace {
        env_color.filter(|color| *color == p.danger || *color == p.warn)
    } else {
        spec.active.then_some(p.accent)
    };
    kit::interactive_states(div().id(ElementId::Name(spec.id.clone())), p, false)
        .test_support()
        .role(gpui_kit::Role::Tab)
        .aria_label(if spec.qualifier.is_some() { hint.clone() } else { spec.title.clone() })
        .aria_selected(spec.active)
        .tooltip_text(hint)
        .group("tab")
        .relative()
        .flex_none()
        .when(!workspace, |this| this.h_full())
        // 工作区页签上下留白，激活卡片才浮在标题栏里，不顶满整条。
        .when(workspace, |this| this.self_stretch().my(px(Space::XS)).rounded(px(Radius::CONTROL)).border_1().border_color(gpui_kit::transparent_black()))
        .min_w(px(TAB_MIN_W))
        .max_w(px(TAB_MAX_W))
        .pl(px(TAB_PAD_L))
        .pr(px(TAB_PAD_R))
        .flex()
        .items_center()
        .gap(px(TAB_GAP))
        .when(workspace && spec.active, |this| this.bg(p.raised).border_color(p.line).shadow_xs())
        .when(!spec.active, |this| {
            this.text_color(p.text_muted)
                .hover(|style| style.bg(p.hover).text_color(p.text))
        })
        .when_some(mark_color, |this, color| {
            let mark = div()
                .id(ElementId::Name(SharedString::from(format!("{}-mark", spec.id))))
                .test_support()
                .absolute()
                .rounded(px(Radius::TAG))
                .bg(color);
            this.child(if workspace {
                mark.left(px(Space::XS)).top(px(Space::SM)).bottom(px(Space::SM)).w(px(TAB_MARK_H))
            } else {
                mark.left(px(TAB_PAD_L)).right(px(TAB_PAD_R)).bottom_0().h(px(TAB_MARK_H))
            })
        })
        .when(!spec.plain, |this| this.child(leading))
        .child(
            kit::control_text(title, TypeScale::SM, weight, tone)
                .id(ElementId::Name(SharedString::from(format!("{}-title", spec.id))))
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .when(spec.preview, |this| this.italic())
                .test_support(),
        )
        .when_some(spec.qualifier, |el, qualifier| el.child(
            div()
                .id(SharedString::from(format!("{}-qualifier", spec.id)))
                .test_support()
                .aria_label(qualifier.clone())
                .flex_none()
                .px(px(Space::XS)).rounded(px(Radius::TAG))
                .bg(if strong { p.accent_soft } else { p.badge })
                .text_size(px(TypeScale::XS)).text_color(if strong { p.accent_text } else { p.text_muted })
                .child(SharedString::from(middle_ellipsis(&qualifier, 10))),
        ))
        // 只读用一枚小锁表示，文字说明在提示与上下文栏里，页签不再重复整块标签。
        .when(spec.read_only, |this| {
            this.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!("{}-readonly", spec.id))))
                    .test_support()
                    .aria_label(SharedString::from(crate::i18n::text(crate::i18n::interface_locale(), "ui.readonly.tag")))
                    .flex_none()
                    .child(kit::icon(IconName::Lock, IconSize::INLINE, p.warn)),
            )
        })
        .when(spec.pinned.is_some(), |this| {
            this.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!("{}-pinned", spec.id))))
                    .test_support()
                    .flex_none()
                    .child(kit::icon(IconName::Pin, IconSize::INLINE, p.text_faint)),
            )
        })
        .when(spec.dirty, |this| this.child(kit::status_dot(p.warn)))
        .test_support()
}

/// 一个字符的显示宽度单位：全角（CJK、全角符号）计 2，其余计 1。
fn char_units(ch: char) -> usize {
    let code = ch as u32;
    let wide = matches!(code,
        0x1100..=0x115F | 0x2E80..=0x303E | 0x3041..=0x33FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE30..=0xFE4F | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6 | 0x1F300..=0x1F64F | 0x1F900..=0x1F9FF | 0x20000..=0x3FFFD);
    if wide { 2 } else { 1 }
}

/// 超出 `max_units` 显示宽度时在中间省略：开头多留一点，结尾保留足够区分的部分。
pub fn middle_ellipsis(title: &str, max_units: usize) -> String {
    let total: usize = title.chars().map(char_units).sum();
    if total <= max_units || max_units < 3 {
        return title.to_owned();
    }
    let budget = max_units - 1; // 省略号占 1
    let tail_budget = budget * 2 / 5;
    let head_budget = budget - tail_budget;
    let mut head = String::new();
    let mut used = 0;
    for ch in title.chars() {
        let units = char_units(ch);
        if used + units > head_budget {
            break;
        }
        used += units;
        head.push(ch);
    }
    let mut tail = Vec::new();
    let mut used = 0;
    for ch in title.chars().rev() {
        let units = char_units(ch);
        if used + units > tail_budget {
            break;
        }
        used += units;
        tail.push(ch);
    }
    tail.reverse();
    format!("{}…{}", head.trim_end(), tail.into_iter().collect::<String>().trim_start())
}

/// 页签关闭动作：固定 20px 命中范围、12px 图标，与标题同一垂直中心。
/// 关闭确认仍由业务层处理，组件只负责把点击交回去；页签本身不可关闭时不调用它。
pub fn close_action(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
    p: &Palette,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> impl IntoElement + gpui_kit::StatefulInteractiveElement {
    kit::icon_action(id, IconName::X, label, HitArea::INLINE, if active { p.text_muted } else { p.text_faint }, p, false, false, on_click)
}

/// 页签是否已经完整落在列表视口内。用上一帧记下的列表区域、页签位置和滚动偏移判断，
/// 位置还没量出来（首帧、刚新建）时按“还看不见”处理，让调用方再请求一次滚动。
pub fn tab_visible(scroll: &gpui_kit::ScrollHandle, index: usize) -> bool {
    let viewport = scroll.bounds();
    if f32::from(viewport.size.width) <= 0.5 {
        return false;
    }
    let Some(item) = scroll.bounds_for_item(index) else { return false };
    let offset = scroll.offset();
    let left = item.origin.x + offset.x;
    if item.size.width > viewport.size.width {
        // 页签比视口还宽：对齐左缘就是能看到的最大程度。
        return f32::from(left - viewport.origin.x) <= 0.5;
    }
    let right = left + item.size.width;
    f32::from(left - viewport.origin.x) >= -0.5
        && f32::from(right - (viewport.origin.x + viewport.size.width)) <= 0.5
}

/// 一次“把当前页签滚进视口”的请求。`frames` 是已经为它请求过的帧数，
/// 用于给同一个请求设上限；当前页签或页签数量一变就重新从 0 开始。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reveal {
    pub index: usize,
    pub frames: u8,
}

impl Reveal {
    pub fn new(index: usize) -> Self {
        Self { index, frames: 0 }
    }
}

/// 同一个请求最多再请求几帧。首帧只是发起滚动，第二帧才量得出页签是否真的进来了；
/// 超过这个帧数仍在视口外，就说明几何确认不了（零宽视口、列表还没挂载、被别的布局压成
/// 零高），此时必须放弃确认并清掉请求，否则每帧都会再要一次重绘。
pub const REVEAL_MAX_FRAMES: u8 = 2;

/// 推进一帧的滚动确认：
/// - 已经完整可见 → 结束请求，之后不再动滚动位置（用户手动横向滚开不会被拉回）；
/// - 还在视口外且没超过 `REVEAL_MAX_FRAMES` → 再请求一帧，返回要滚的下标；
/// - 已经请求够帧数 → 放弃确认并清掉请求，宁可停在当前位置也不再每帧重绘。
pub fn reveal_step(pending: &mut Option<Reveal>, visible: bool) -> Option<usize> {
    let reveal = (*pending)?;
    if visible {
        *pending = None;
        return None;
    }
    if reveal.frames >= REVEAL_MAX_FRAMES {
        *pending = None;
        return None;
    }
    *pending = Some(Reveal { frames: reveal.frames + 1, ..reveal });
    Some(reveal.index)
}

/// 页签条：页签列表自己横向滚动，尾部动作（新建）固定在右侧。
/// 列表 `flex_shrink` + `min_w(0)`，窄窗口里滚动而不是被裁切；尾部动作 `flex_none`，始终留在视口内。
///
/// `scroll` 是调用方持有的滚动句柄（跨帧保存偏移，不能每帧新建），`reveal` 是本帧要把哪个
/// 页签（下标）完整滚进列表视口：当前项由 Ctrl+Tab/新建切过去之后，列表自己滚到它，
/// 不必用户手动横向拖动。调用方每帧用 `tab_visible` + `reveal_step` 确认它真的进来了
/// 才停止给 `Some`（超过 `REVEAL_MAX_FRAMES` 帧仍确认不了就放弃），
/// 确认之后不再动滚动位置，用户手动横向滚开不会被每帧拉回。
/// `backdrop` 是页签条所在容器的底色：溢出一侧淡出到它。
#[allow(clippy::too_many_arguments)]
pub fn tab_strip_on(
    id: impl Into<SharedString>,
    aria_label: impl Into<SharedString>,
    list_id: impl Into<SharedString>,
    tabs: Vec<AnyElement>,
    actions: Vec<AnyElement>,
    scroll: &gpui_kit::ScrollHandle,
    reveal: Option<usize>,
    layout: &Metrics,
    backdrop: gpui_kit::Hsla,
    p: &Palette,
) -> AnyElement {
    tab_strip_inner(id, aria_label, list_id, tabs, actions, scroll, reveal, Some(layout.tabs_h), backdrop, p)
}

/// 溢出一侧淡出带的宽度。边缘页签的关闭图标离页签边缘 `TAB_PAD_R` 加上命中区内的留白，
/// 淡出带比这段距离窄，图标始终完整可见。
const OVERFLOW_FADE_W: f32 = 8.;

/// 从边缘的底色淡到透明；`angle` 90 为从左向右，270 为从右向左。
fn overflow_fade(angle: f32, backdrop: gpui_kit::Hsla) -> gpui_kit::Background {
    gpui_kit::linear_gradient(angle, gpui_kit::linear_color_stop(backdrop, 0.), gpui_kit::linear_color_stop(backdrop.opacity(0.), 1.))
}

/// 页签列表当前是否向左侧或右侧溢出，用于展示溢出提示。
pub fn tab_overflow(scroll: &gpui_kit::ScrollHandle) -> (bool, bool) {
    let max_x = f32::from(scroll.max_offset().x);
    if max_x <= 1.0 {
        return (false, false);
    }
    let offset_x = f32::from(scroll.offset().x);
    let left = offset_x < -1.0;
    let right = (-offset_x) < (max_x - 1.0);
    (left, right)
}

/// 标题栏里的工作区页签条：透明底色、无底边线。右侧空白不挂任何交互，
/// 留给标题栏拖动窗口与双击最大化。
#[allow(clippy::too_many_arguments)]
pub fn tab_strip_integrated(
    id: impl Into<SharedString>,
    aria_label: impl Into<SharedString>,
    list_id: impl Into<SharedString>,
    tabs: Vec<AnyElement>,
    actions: Vec<AnyElement>,
    scroll: &gpui_kit::ScrollHandle,
    reveal: Option<usize>,
    backdrop: gpui_kit::Hsla,
    p: &Palette,
) -> AnyElement {
    tab_strip_inner(id, aria_label, list_id, tabs, actions, scroll, reveal, None, backdrop, p)
}

/// `panel_height` 为空时是标题栏内嵌形态，否则是带底边线的面板页签条。
#[allow(clippy::too_many_arguments)]
fn tab_strip_inner(
    id: impl Into<SharedString>,
    aria_label: impl Into<SharedString>,
    list_id: impl Into<SharedString>,
    tabs: Vec<AnyElement>,
    actions: Vec<AnyElement>,
    scroll: &gpui_kit::ScrollHandle,
    reveal: Option<usize>,
    panel_height: Option<f32>,
    backdrop: gpui_kit::Hsla,
    p: &Palette,
) -> AnyElement {
    let mut list = div()
        .id(ElementId::Name(list_id.into()))
        .flex()
        .items_center()
        .gap(px(Space::XXS))
        .h_full()
        .test_support()
        .flex_shrink(1.)
        .min_w(px(0.))
        // 标签条高度只够一行标签，浮动横条会压住标签文字与激活指示条；溢出靠滚轮/触控板横滑，
        // 当前标签总由 reveal 滚进视野。滚动条例外：页签条不画横向滚动条。
        .overflow_x_scroll()
        .track_scroll(scroll);
    if let Some(index) = reveal {
        // 只滚到能看见为止（gpui 的 FirstVisible 策略），不把列表强行拉回最左。
        scroll.scroll_to_item(index);
    }
    for tab in tabs {
        list = list.child(tab);
    }
    let (overflow_left, overflow_right) = tab_overflow(scroll);
    let list_wrap = div()
        .relative()
        .flex()
        .items_center()
        .h_full()
        .flex_shrink(1.)
        .min_w(px(0.))
        .child(list)
        .when(overflow_left, |this| {
            this.child(
                div()
                    .id("tab-overflow-left")
                    .test_support()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(px(OVERFLOW_FADE_W))
                    .bg(overflow_fade(90., backdrop)),
            )
        })
        .when(overflow_right, |this| {
            this.child(
                div()
                    .id("tab-overflow-right")
                    .test_support()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right_0()
                    .w(px(OVERFLOW_FADE_W))
                    .bg(overflow_fade(270., backdrop)),
            )
        });
    let mut trailing = div().h_full().flex_none().flex().items_center().gap(px(Space::XXS)).px(px(Space::XS));
    for action in actions {
        trailing = trailing.child(action);
    }
    let strip_id: SharedString = id.into();
    div()
        .id(ElementId::Name(strip_id))
        .test_support()
        .role(gpui_kit::Role::TabList)
        .aria_label(aria_label.into())
        .min_w(px(0.))
        .flex()
        .items_center()
        .when(panel_height.is_none(), |this| this.flex_1().h_full())
        .when_some(panel_height, |this, height| {
            this.flex_none()
                .w_full()
                .pl(px(Space::SM))
                .h(px(height))
                .border_b_1()
                .border_color(p.line_soft)
        })
        .child(list_wrap)
        .child(trailing)
        .child(div().flex_1().h_full())
        .into_any_element()
}
#[cfg(test)]
mod tab_tests {
    use super::*;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{AppContext as _, Bounds, Context, Point, Render, TestAppContext, Window, WindowBounds, WindowOptions};

    const LONG_TITLE: &str = "一个非常长的查询标签标题，用来确认截断之后仍然能读到完整名称";

    struct Probe {
        layout: Metrics,
        count: usize,
        clicks: usize,
        closes: usize,
        /// 当前页签下标：改动它会触发一次“把当前项滚进视口”。
        active: usize,
        /// 跨帧持有的滚动句柄，和 Workbench 一样由界面自己保存。
        scroll: gpui_kit::ScrollHandle,
        /// 上一次已经请求过的（当前项，页签数量），与 Workbench 的 `tab_scroll_seen` 同义。
        seen: Option<(usize, usize)>,
        /// 还没确认进入视口的请求，与 Workbench 的 `tab_scroll_pending` 同义。
        pending: Option<Reveal>,
        /// 已经为滚动请求过多少帧：几何不可测时必须停下来，不能每帧都要一帧重绘。
        requests: usize,
        /// 页签条外面套一层零宽容器，模拟列表视口量不出宽度（零宽、未挂载）。
        starved: bool,
        /// 页签、关闭动作、尾部新建各自的焦点句柄：用来确认焦点顺序落在哪个元素上。
        focus: [gpui_kit::FocusHandle; 3],
    }

    impl Render for Probe {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let p = Palette::of(cx);
            let layout = self.layout;
            // 与 Workbench 的页签条完全同一套协议：当前项/数量变了就挂请求，
            // 每帧用上一帧几何确认它是否已经进来，确认后就不再动滚动位置。
            let key = Some((self.active, self.count));
            if self.seen != key {
                self.seen = key;
                self.pending = Some(Reveal::new(self.active));
            }
            let visible = self.pending.is_some_and(|reveal| tab_visible(&self.scroll, reveal.index));
            let reveal = reveal_step(&mut self.pending, visible);
            if reveal.is_some() {
                self.requests += 1;
            }
            let focus = self.focus.clone();
            let items: Vec<AnyElement> = (0..self.count)
                .map(|index| {
                    let active = index == self.active;
                    let spec = TabSpec::new(format!("tab-{index}"), IconName::Code, LONG_TITLE)
                        .active(active)
                        .running(index == 2)
                        .dirty(index == 1, Some(SharedString::from("有未提交的修改")));
                    let close = close_action(
                        format!("tab-close-{index}"),
                        "关闭",
                        active,
                        &p,
                        cx.listener(|this: &mut Self, _, _, cx| {
                            this.closes += 1;
                            cx.notify();
                        }),
                    );
                    // 第一个页签与它的关闭动作挂上测试持有的焦点句柄：
                    // 焦点顺序断言因此能指名到具体元素，而不只是“三个互不相同的句柄”。
                    let close = if index == 0 { close.track_focus(&focus[1]) } else { close };
                    let mut chip = tab(spec, &p)
                        .child(close)
                        .on_click(cx.listener(|this: &mut Self, _, _, cx| {
                            this.clicks += 1;
                            cx.notify();
                        }));
                    if index == 0 {
                        chip = chip.track_focus(&focus[0]);
                    }
                    chip.into_any_element()
                })
                .collect();
            let new_tab = kit::icon_action(
                "tab-new",
                IconName::Plus,
                "新建查询",
                HitArea::CONTROL,
                p.text_muted,
                &p,
                false,
                false,
                cx.listener(|this: &mut Self, _, _, cx| {
                    this.clicks += 100;
                    cx.notify();
                }),
            )
            .track_focus(&self.focus[2])
            .into_any_element();
            let strip = tab_strip_on(
                "tabs",
                "打开的标签",
                "tab-list",
                items,
                vec![new_tab],
                &self.scroll,
                reveal,
                &layout,
                p.surface,
                &p,
            );
            let root = div().id("tab-probe").test_support().size_full().flex().flex_col();
            // starved：外面套一层零宽容器，列表视口量不出宽度，页签几何永远确认不了。
            if self.starved {
                root.child(div().w(px(0.)).overflow_hidden().child(strip))
            } else {
                root.child(strip)
            }
        }
    }

    fn open(
        cx: &mut TestAppContext,
        width: f32,
        layout: Metrics,
        dark: bool,
        count: usize,
    ) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<Probe>) {
        open_with(cx, width, layout, dark, count, false)
    }

    fn open_with(
        cx: &mut TestAppContext,
        width: f32,
        layout: Metrics,
        dark: bool,
        count: usize,
        starved: bool,
    ) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<Probe>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            kit::apply_theme(dark, cx);
        });
        let bounds = Bounds { origin: Point::default(), size: gpui_kit::size(px(width), px(600.)) };
        cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
                cx,
                |_, cx| {
                    // 显式跟踪的句柄由自己声明 tab 停靠属性：gpui 只对自动创建的句柄套用
                    // 元素的 tab_index/tab_stop，句柄默认不是停靠点。
                    let focus = [
                        cx.focus_handle().tab_stop(true),
                        cx.focus_handle().tab_stop(true),
                        cx.focus_handle().tab_stop(true),
                    ];
                    cx.new(|_| Probe {
                        layout,
                        count,
                        clicks: 0,
                        closes: 0,
                        active: 0,
                        scroll: gpui_kit::ScrollHandle::new(),
                        seen: None,
                        pending: None,
                        requests: 0,
                        starved,
                        focus,
                    })
                },
            )
            .expect("tabs window")
        })
    }

    /// 键盘 Tab 依次走到页签、它的关闭动作和尾部新建：三个停靠点互不相同，
    /// 走完一圈回到第一个；三者几何上都留在页签条内，不被裁切也不互相遮挡。
    #[gpui_kit::test]
    fn keyboard_focus_visits_tab_close_and_new_in_order(cx: &mut TestAppContext) {
        let layout = Metrics::standard();
        let (window, view) = open(cx, 900., layout, false, 1);
        let focus = cx.update(|cx| view.read(cx).focus.clone());
        // 每一步记下焦点句柄，以及三个具名元素各自是否报告持有焦点。
        let steps = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                let mut steps = Vec::new();
                for _ in 0..4 {
                    window.focus_next(cx);
                    window.render_frame(cx);
                    let handle = window.focused(cx).expect("页签条里的控件应当都是 Tab 停靠点");
                    let facts = ["tab-0", "tab-close-0", "tab-new"].map(|id| window.find(id).focused());
                    steps.push((handle, facts));
                }
                steps
            })
            .unwrap();
        // 逐个指名：第一个停靠点就是页签本体，第二个是它的关闭动作，第三个是尾部新建。
        assert_eq!(steps[0].0, focus[0], "第一个停靠点是 tab-0");
        assert_eq!(steps[1].0, focus[1], "第二个停靠点是 tab-close-0");
        assert_eq!(steps[2].0, focus[2], "第三个停靠点是 tab-new");
        assert_eq!(steps[3].0, focus[0], "走完一圈回到 tab-0，焦点不会跑出页签条");
        // 元素自身也报告持有焦点；关闭动作是页签的子元素，所以页签的作用域同时包含它。
        assert_eq!(steps[0].1[0], Some(true), "tab-0 持有焦点");
        assert_eq!(steps[0].1[1], Some(false), "焦点不在关闭动作上");
        assert_eq!(steps[1].1[1], Some(true), "tab-close-0 持有焦点");
        assert_eq!(steps[1].1[2], Some(false), "焦点不在尾部新建上");
        assert_eq!(steps[2].1[2], Some(true), "tab-new 持有焦点");
        assert_eq!(steps[1].1[0], Some(true), "关闭动作在页签作用域内");
        // 焦点环是 2px inset 阴影，headless 读不到像素；可读的焦点事实就是句柄与持有关系。
        assert_eq!(steps[2].1[0], Some(false), "焦点不在页签作用域内");
        let (strip, chip, title, close, new_tab) = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                (
                    window.find("tabs").bounds(),
                    window.find("tab-0").bounds(),
                    window.find("tab-0-title").bounds(),
                    window.find("tab-close-0").bounds(),
                    window.find("tab-new").bounds(),
                )
            })
            .unwrap();
        let inside = |bounds: Bounds<gpui_kit::Pixels>| {
            f32::from(bounds.origin.x) >= f32::from(strip.origin.x) - 0.5
                && f32::from(bounds.origin.x + bounds.size.width) <= f32::from(strip.origin.x + strip.size.width) + 0.5
        };
        for (name, bounds) in [("页签", chip), ("标题", title), ("关闭动作", close), ("新建动作", new_tab)] {
            assert!(inside(bounds), "{name} 留在页签条内，不被裁切");
        }
        assert!(
            f32::from(title.origin.x + title.size.width) <= f32::from(close.origin.x) + 0.5,
            "关闭动作不压住页签标题"
        );
        assert!(
            f32::from(close.origin.x + close.size.width) <= f32::from(new_tab.origin.x) + 0.5,
            "新建动作不压住关闭动作"
        );
    }

}
