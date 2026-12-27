//! 1360 / 900 / 640 的外壳几何。侧栏在窄窗口改为覆盖，避免把内容挤出视口。
//! 高度取自共享密度指标，不再和绘制各留一套常量。

use crate::ui::kit::{Metrics, Space};

/// 内容卡片与窗口边缘之间的留白。侧栏停靠时左侧由侧栏自己的内边距隔开，只留右侧。
pub const CARD_GUTTER: i32 = 8;

/// 视口不宽于它时侧栏改为覆盖在内容上，免得把编辑器和表格挤到不可用。
pub const SIDEBAR_OVERLAY_MAX: i32 = 720;

/// 内容列窄于它时，上下文栏的次要动作收成纯图标，整条栏始终只有一行。
pub const CONTEXT_COMPACT_BELOW: i32 = 940;

/// `width` 是内容卡片的宽度（已扣除停靠侧栏与两侧留白），不是视口宽度。
pub fn context_compact(width: i32) -> bool {
    width < CONTEXT_COMPACT_BELOW
}

/// 上下文栏高度：始终单行，取控件高加内边距。活动事务的控件在它下面单独一条，不挤占这里。
pub fn context_bar_height(metrics: Metrics) -> i32 {
    (metrics.control_h + Space::MD + Space::XXS).round() as i32
}

/// 对象树侧栏宽度。双击拖拽条回到默认值。
pub const SIDEBAR_DEFAULT: f32 = 248.;
pub const SIDEBAR_MIN: f32 = 200.;
pub const SIDEBAR_MAX: f32 = 480.;
/// 刚超过覆盖式侧栏的断点时，也要能同时放下最窄侧栏、运行选区、目标和辅助按钮。
const MIN_DOCKED_CONTENT: i32 = SIDEBAR_OVERLAY_MAX + 1 - CARD_GUTTER - SIDEBAR_MIN as i32;

/// 历史页并排预览宽度。左侧列表至少留 240；内容区窄于 820 时改为上下堆叠。
pub const HISTORY_PREVIEW_DEFAULT: f32 = 360.;
pub const HISTORY_PREVIEW_MIN: f32 = 260.;
pub const HISTORY_PREVIEW_MAX: f32 = 520.;
pub const HISTORY_LIST_MIN: f32 = 240.;
pub const HISTORY_STACK_BELOW: f32 = 820.;

pub fn clamp_sidebar(width: f32) -> f32 {
    width.clamp(SIDEBAR_MIN, SIDEBAR_MAX)
}

/// 并排时预览不能把列表挤到 240 以下；堆叠时只把记住的宽度留在 260–520。
pub fn clamp_history_preview(requested: f32, content_width: f32) -> f32 {
    let max = if content_width >= HISTORY_STACK_BELOW {
        (content_width - HISTORY_LIST_MIN).clamp(HISTORY_PREVIEW_MIN, HISTORY_PREVIEW_MAX)
    } else {
        HISTORY_PREVIEW_MAX
    };
    requested.clamp(HISTORY_PREVIEW_MIN, max)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarMode {
    Docked,
    Hidden,
    Overlay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChromeLayout {
    pub width: i32,
    /// 内容卡片左右留白之和。
    pub gutter_width: i32,
    pub sidebar_width: i32,
    pub sidebar_mode: SidebarMode,
    pub content_width: i32,
    pub menu_height: i32,
    /// 标题栏高度：窗口拖动区、工作区页签与命令入口同在这一行。
    pub toolbar_height: i32,
    /// 工作项上下文栏高度（单行）；绘制时按该高度约束内容，不因长目标额外增高。
    pub context_height: i32,
    pub status_height: i32,
    pub overflow: i32,
}

impl ChromeLayout {
    /// 工作区纵向分层高度合计（标题栏 + 上下文栏 + 状态栏）。
    #[cfg(test)]
    pub fn workspace_layers_height(&self) -> i32 {
        self.toolbar_height + self.context_height + self.status_height
    }
}

pub fn layout_with_sidebar(width: i32, sidebar_open: bool, sidebar_width: i32) -> ChromeLayout {
    layout_with_sidebar_metrics(width, sidebar_open, sidebar_width, Metrics::standard())
}

/// 与 `layout_with_sidebar` 相同，但按当前密度指标计算上下文栏高度，保证绘制高度与遮罩偏移一致。
pub fn layout_with_sidebar_metrics(width: i32, sidebar_open: bool, sidebar_width: i32, metrics: Metrics) -> ChromeLayout {
    let sidebar_width = clamp_sidebar(sidebar_width as f32) as i32;
    let (sidebar_width, sidebar_mode) = if width <= SIDEBAR_OVERLAY_MAX {
        if sidebar_open { (sidebar_width, SidebarMode::Overlay) } else { (0, SidebarMode::Hidden) }
    } else if sidebar_open {
        // 只限制本帧实际占用的宽度，不覆盖用户保存的拖拽值。
        let available = width - CARD_GUTTER - MIN_DOCKED_CONTENT;
        (sidebar_width.min(available), SidebarMode::Docked)
    } else {
        (0, SidebarMode::Hidden)
    };
    let docked = if sidebar_mode == SidebarMode::Docked { sidebar_width } else { 0 };
    let gutter_width = if docked > 0 { CARD_GUTTER } else { CARD_GUTTER * 2 };
    let content_width = width - gutter_width - docked;
    let mut overflow = 0;
    if content_width < 160 {
        overflow += 160 - content_width;
    }
    if sidebar_mode == SidebarMode::Overlay && sidebar_width > width {
        overflow += sidebar_width - width;
    }
    let menu_labels = 7 * 36 + 80;
    if menu_labels > width {
        overflow += menu_labels - width;
    }
    let toolbar = 8 * 32 + 80;
    if toolbar > width {
        overflow += toolbar - width;
    }
    ChromeLayout {
        width,
        gutter_width,
        sidebar_width: if sidebar_mode == SidebarMode::Hidden { 0 } else { sidebar_width },
        sidebar_mode,
        content_width: content_width.max(0),
        menu_height: 26,
        toolbar_height: metrics.topbar_h as i32,
        context_height: context_bar_height(metrics),
        status_height: metrics.status_h as i32,
        overflow,
    }
}

/// 根节点有密度 padding。内容盒宽度不含左右 padding；窄侧栏覆盖在内容上，不占 flex 行。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaintedFrame {
    pub viewport: i32,
    pub pad: i32,
    pub body_width: i32,
    pub gutter_width: i32,
    pub content_width: i32,
    pub sidebar_width: i32,
    pub sidebar_in_flex: bool,
    pub sidebar_overlay: bool,
    pub toolbar_wrap: bool,
    pub toolbar_height: i32,
    pub row_width: i32,
}

impl PaintedFrame {
    pub fn occupied_width(self) -> i32 {
        self.pad * 2 + self.row_width
    }
}

pub fn painted_frame_with_sidebar(viewport: i32, sidebar_open: bool, pad: i32, sidebar_width: i32) -> PaintedFrame {
    let layout = layout_with_sidebar(viewport, sidebar_open, sidebar_width);
    let pad = pad.max(0);
    let body_width = (viewport - pad * 2).max(0);
    let sidebar_in_flex = layout.sidebar_mode == SidebarMode::Docked;
    let docked = if sidebar_in_flex { layout.sidebar_width } else { 0 };
    let content_width = (body_width - layout.gutter_width - docked).max(0);
    let row_width = layout.gutter_width + docked + content_width;
    // 顶栏是单行：窄窗口把文字按钮换成图标、收窄搜索框，不换行也不加高。
    let toolbar_wrap = false;
    PaintedFrame {
        viewport,
        pad,
        body_width,
        gutter_width: layout.gutter_width,
        content_width,
        sidebar_width: if layout.sidebar_mode == SidebarMode::Hidden { 0 } else { layout.sidebar_width },
        sidebar_in_flex,
        sidebar_overlay: layout.sidebar_mode == SidebarMode::Overlay,
        toolbar_wrap,
        toolbar_height: layout.toolbar_height,
        row_width,
    }
}

/// 中文按字折行，英文按空白折行。返回无法折开的最长片段宽度。
pub fn unbreakable_px(text: &str) -> i32 {
    let mut best = 0;
    let mut current = 0;
    for ch in text.chars() {
        if ch.is_whitespace() || !ch.is_ascii() {
            best = best.max(current);
            current = 0;
            if !ch.is_whitespace() && !ch.is_ascii() {
                best = best.max(14);
            }
        } else {
            current += 7;
        }
    }
    best.max(current)
}
