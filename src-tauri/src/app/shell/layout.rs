//! 1360 / 900 / 640 的外壳几何。侧栏在窄窗口改为覆盖，避免把内容挤出视口。
//! 高度取自共享密度指标，不再和绘制各留一套常量。

use crate::ui::kit::{Metrics, Space};

/// 零活动栏极简外壳：常驻左侧活动栏已移除，全局导航轻入口并入应用栏。
pub const RAIL_WIDTH: i32 = 0;

/// 工作项上下文栏在内容列宽窄于该宽度时自动换成两行（目标行 + 操作行）。
pub const CONTEXT_TWO_LINE_BELOW: i32 = 761;

/// `width` 是内容列宽（已扣除停靠侧栏），不是视口宽度：900px 停靠侧栏后内容只有 666px，同样要换两行。
pub fn context_two_line(width: i32) -> bool {
    width < CONTEXT_TWO_LINE_BELOW
}

/// 上下文栏高度：单行取控件高加内边距；窄宽两行（目标行 + 操作行）再加行距。
pub fn context_bar_height(metrics: Metrics, two_line: bool) -> i32 {
    let base = metrics.control_h + Space::XS * 2.;
    if two_line {
        (metrics.control_h * 2. + Space::SM + Space::XS * 2.).round() as i32
    } else {
        base.round() as i32
    }
}

/// 对象树侧栏宽度。双击拖拽条回到默认值。
pub const SIDEBAR_DEFAULT: f32 = 234.;
pub const SIDEBAR_MIN: f32 = 200.;
pub const SIDEBAR_MAX: f32 = 480.;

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
    pub activity_width: i32,
    pub sidebar_width: i32,
    pub sidebar_mode: SidebarMode,
    pub content_width: i32,
    pub menu_height: i32,
    /// 应用栏高度（全局导航/命令，不再内嵌工作区页签）。
    pub toolbar_height: i32,
    /// 独立页签栏高度。
    pub tab_height: i32,
    /// 工作项上下文栏高度：由内容列宽决定单行或两行；绘制时按该高度约束内容，不因长目标或事务行额外增高。
    pub context_height: i32,
    pub status_height: i32,
    pub overflow: i32,
}

impl ChromeLayout {
    /// 工作区纵向分层高度合计（应用栏 + 页签栏 + 上下文栏 + 状态栏）。
    pub fn workspace_layers_height(&self) -> i32 {
        self.toolbar_height + self.tab_height + self.context_height + self.status_height
    }
}

pub fn layout_with_sidebar(width: i32, sidebar_open: bool, sidebar_width: i32) -> ChromeLayout {
    layout_with_sidebar_metrics(width, sidebar_open, sidebar_width, Metrics::standard())
}

/// 与 `layout_with_sidebar` 相同，但按当前密度指标计算上下文栏高度，保证绘制高度与遮罩偏移一致。
pub fn layout_with_sidebar_metrics(width: i32, sidebar_open: bool, sidebar_width: i32, metrics: Metrics) -> ChromeLayout {
    // 零活动栏模式：不再占用左侧固定宽度，内容区从 0px 起算。
    let activity_width = RAIL_WIDTH;
    let sidebar_width = clamp_sidebar(sidebar_width as f32) as i32;
    let (sidebar_width, sidebar_mode) = if width <= 640 {
        if sidebar_open { (sidebar_width, SidebarMode::Overlay) } else { (0, SidebarMode::Hidden) }
    } else if sidebar_open {
        (sidebar_width, SidebarMode::Docked)
    } else {
        (0, SidebarMode::Hidden)
    };
    let docked = if sidebar_mode == SidebarMode::Docked { sidebar_width } else { 0 };
    let content_width = width - activity_width - docked;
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
        activity_width,
        sidebar_width: if sidebar_mode == SidebarMode::Hidden { 0 } else { sidebar_width },
        sidebar_mode,
        content_width: content_width.max(0),
        menu_height: 26,
        toolbar_height: metrics.topbar_h as i32,
        tab_height: metrics.tabs_h as i32,
        context_height: context_bar_height(metrics, context_two_line(content_width)),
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
    pub activity_width: i32,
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

#[cfg(test)]
pub fn painted_frame(viewport: i32, sidebar_open: bool, pad: i32) -> PaintedFrame {
    painted_frame_with_sidebar(viewport, sidebar_open, pad, SIDEBAR_DEFAULT as i32)
}

pub fn painted_frame_with_sidebar(viewport: i32, sidebar_open: bool, pad: i32, sidebar_width: i32) -> PaintedFrame {
    let layout = layout_with_sidebar(viewport, sidebar_open, sidebar_width);
    let pad = pad.max(0);
    let body_width = (viewport - pad * 2).max(0);
    let sidebar_in_flex = layout.sidebar_mode == SidebarMode::Docked;
    let docked = if sidebar_in_flex { layout.sidebar_width } else { 0 };
    let content_width = (body_width - layout.activity_width - docked).max(0);
    let row_width = layout.activity_width + docked + content_width;
    // 顶栏是单行：窄窗口把文字按钮换成图标、收窄搜索框，不换行也不加高。
    let toolbar_wrap = false;
    PaintedFrame {
        viewport,
        pad,
        body_width,
        activity_width: layout.activity_width,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn layout_for(width: i32, sidebar_open: bool) -> ChromeLayout {
        layout_with_sidebar(width, sidebar_open, SIDEBAR_DEFAULT as i32)
    }

    #[test]
    fn three_widths_do_not_overflow() {
        for width in [1360, 900, 640] {
            for open in [true, false] {
                let layout = layout_for(width, open);
                assert_eq!(layout.overflow, 0, "{width} open={open}");
                assert!(layout.content_width >= 160, "{width}");
                let right = layout.activity_width
                    + if layout.sidebar_mode == SidebarMode::Docked { layout.sidebar_width } else { 0 }
                    + layout.content_width;
                assert!(right <= width, "{width} right={right}");
            }
        }
        assert_eq!(layout_for(640, true).sidebar_mode, SidebarMode::Overlay);
        assert_eq!(layout_for(900, false).sidebar_mode, SidebarMode::Hidden);
        assert_eq!(layout_for(1360, true).sidebar_mode, SidebarMode::Docked);
        assert_eq!(clamp_sidebar(10.), SIDEBAR_MIN);
        assert_eq!(clamp_sidebar(900.), SIDEBAR_MAX);
        assert_eq!(clamp_sidebar(SIDEBAR_DEFAULT), SIDEBAR_DEFAULT);
        assert_eq!(clamp_history_preview(10., 1360.), HISTORY_PREVIEW_MIN);
        assert_eq!(clamp_history_preview(900., 1360.), HISTORY_PREVIEW_MAX);
        // 内容区 500 时并排会把列表挤没，钳制仍把记住的宽度留在上限内。
        assert_eq!(clamp_history_preview(400., 500.), 400.);
        let side = layout_with_sidebar(900, true, 480);
        assert_eq!(side.sidebar_width, 480);
        assert!(side.content_width >= 160, "{}", side.content_width);
        assert_eq!(side.overflow, 0);
    }

    #[test]
    fn workspace_chrome_layers_keep_header_heights_and_two_line_breakpoint() {
        let metrics = Metrics::standard();
        for width in [640, 760, 900, 1360] {
            let layout = layout_with_sidebar(width, false, SIDEBAR_DEFAULT as i32);
            assert_eq!(layout.toolbar_height, metrics.topbar_h as i32);
            assert_eq!(layout.tab_height, metrics.tabs_h as i32);
            assert_eq!(layout.context_height, context_bar_height(metrics, context_two_line(width)));
            assert_eq!(layout.status_height, metrics.status_h as i32);
            if context_two_line(width) {
                assert!(layout.context_height > context_bar_height(metrics, false), "{width}: 窄宽上下文栏换成两行");
            } else {
                assert_eq!(layout.context_height, context_bar_height(metrics, false), "{width}: 宽屏单行");
            }
            assert_eq!(
                layout.workspace_layers_height(),
                layout.toolbar_height + layout.tab_height + layout.context_height + layout.status_height
            );
            assert!(layout.workspace_layers_height() <= 190, "{width}: 分层不应把正文压到不可用");
        }
        assert!(context_two_line(640));
        assert!(context_two_line(760));
        assert!(!context_two_line(900));
        assert!(!context_two_line(1360));
        // 断点跟内容列宽走：900px 视口停靠侧栏后只剩 666px，上下文栏改用两行高度。
        let docked = layout_with_sidebar(900, true, SIDEBAR_DEFAULT as i32);
        assert_eq!(docked.content_width, 666);
        assert!(context_two_line(docked.content_width));
        assert_eq!(docked.context_height, context_bar_height(metrics, true));
        let wide = layout_with_sidebar(1360, false, SIDEBAR_DEFAULT as i32);
        assert_eq!(wide.context_height, context_bar_height(metrics, false));
    }

    #[test]
    fn rail_width_is_reserved_once_so_the_workspace_is_not_squeezed() {
        // 零活动栏模式：RAIL_WIDTH 与 activity_width 均为 0，内容宽等于扣除停靠侧栏后的全部宽度。
        assert_eq!(RAIL_WIDTH, 0);
        for width in [1360, 900, 640] {
            for open in [true, false] {
                for density in [crate::app::Density::Compact, crate::app::Density::Standard, crate::app::Density::Relaxed] {
                    let pad = density.metrics().pad as i32;
                    let frame = painted_frame(width, open, pad);
                    assert_eq!(frame.body_width, width - pad * 2);
                    assert_eq!(frame.sidebar_in_flex, open && width > 640);
                    assert_eq!(frame.sidebar_overlay, open && width <= 640);
                    assert!(!frame.toolbar_wrap);
                    assert_eq!(frame.toolbar_height, Metrics::standard().topbar_h as i32);
                    assert_eq!(frame.activity_width, 0, "{width} open={open}");
                    let expected = frame.body_width
                        - if frame.sidebar_in_flex { frame.sidebar_width } else { 0 };
                    assert_eq!(frame.content_width, expected.max(0), "{width} {density:?}");
                    // 行宽加两侧 padding 正好等于视口，没有留白也没有被裁掉的列。
                    assert_eq!(frame.occupied_width(), width, "{width} open={open} {density:?}");
                }
            }
        }
    }
}
