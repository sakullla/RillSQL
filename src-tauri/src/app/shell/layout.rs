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
                let right = layout.gutter_width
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
        assert_eq!(side.sidebar_width, 900 - CARD_GUTTER - MIN_DOCKED_CONTENT);
        assert_eq!(side.content_width, MIN_DOCKED_CONTENT);
        assert_eq!(side.overflow, 0);
    }

    #[test]
    fn docked_width_only_limits_the_current_frame() {
        let mut model = crate::app::shell::model::WorkbenchModel::new(crate::app::Shell::default());
        model.shell.sidebar_open = true;
        model.set_sidebar_width(SIDEBAR_MAX);
        for width in [1360, 760, 721, 720, 900, 1360] {
            model.viewport_width = width;
            let layout = model.layout();
            assert_eq!(model.sidebar_width, SIDEBAR_MAX);
            assert_eq!(model.painted().sidebar_width, layout.sidebar_width);
            assert!(layout.content_width >= MIN_DOCKED_CONTENT);
            assert!(layout.sidebar_width >= SIDEBAR_MIN as i32);
            if width == 1360 || width == 720 {
                assert_eq!(layout.sidebar_width, SIDEBAR_MAX as i32);
            }
        }
    }

    #[test]
    fn workspace_chrome_is_two_rows_above_the_content_at_every_width() {
        for metrics in [Metrics::compact(), Metrics::standard(), Metrics::relaxed()] {
            for width in [640, 760, 900, 1360] {
                for open in [true, false] {
                    let layout = layout_with_sidebar_metrics(width, open, SIDEBAR_DEFAULT as i32, metrics);
                    assert_eq!(layout.toolbar_height, metrics.topbar_h as i32);
                    assert_eq!(layout.context_height, context_bar_height(metrics), "{width}: 上下文栏始终单行");
                    assert_eq!(layout.status_height, metrics.status_h as i32);
                    assert!(layout.workspace_layers_height() <= 122, "{width}: 外壳不能挤占正文 {}", layout.workspace_layers_height());
                }
            }
        }
        // 断点跟内容列宽走：900px 视口停靠侧栏后次要动作收成图标，1360 仍带文字。
        let docked = layout_with_sidebar(900, true, SIDEBAR_DEFAULT as i32);
        assert_eq!(docked.content_width, 900 - CARD_GUTTER - SIDEBAR_DEFAULT as i32);
        assert!(context_compact(docked.content_width));
        assert!(!context_compact(layout_with_sidebar(1360, true, SIDEBAR_DEFAULT as i32).content_width));
    }

    #[test]
    fn card_gutters_are_reserved_once_so_the_workspace_is_not_squeezed() {
        // 留白只在布局里扣一次：内容宽等于扣除卡片留白与停靠侧栏后的全部宽度。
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
                    let gutter = if frame.sidebar_in_flex { CARD_GUTTER } else { CARD_GUTTER * 2 };
                    assert_eq!(frame.gutter_width, gutter, "{width} open={open}");
                    let expected = frame.body_width
                        - gutter
                        - if frame.sidebar_in_flex { frame.sidebar_width } else { 0 };
                    assert_eq!(frame.content_width, expected.max(0), "{width} {density:?}");
                    // 行宽加两侧 padding 正好等于视口，没有留白也没有被裁掉的列。
                    assert_eq!(frame.occupied_width(), width, "{width} open={open} {density:?}");
                }
            }
        }
    }
}
