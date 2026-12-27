//! 资源管理器的扁平行模型：分组标题、连接行与对象树行合成一条可见行序列，
//! 渲染只创建视口附近的行元素。鼠标、键盘与右键命令都认这里的稳定 id，
//! 不再按下标索引内层 Vec，虚拟化后上下移动也不会错行。

use crate::catalog::hierarchy::NavRow;
use crate::ui::kit::Metrics;

/// 一行资源管理器。分组与连接来自本地配置，Nav 行来自目录树。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplorerItem {
    /// 用户分组标题：空组也在序列里，删除后的连接回顶层由构建这一步保证。
    Group { id: String, collapsed: bool, members: usize },
    /// 一条连接；名字、状态与徽标由渲染阶段按 id 取，不在这里复制。
    Connection { id: String },
    /// 连接级读取失败：原因只写在这一条连接下面。
    ConnectionError { connection_id: String, error: String },
    /// 连接本身没有连上：写出最近一次失败的原因，并给出重试与编辑。
    ConnectFailed { connection_id: String, reason: String },
    /// 连接下“没有对象 / 无命中 / 读取中”的说明行。
    Note { connection_id: String, key: &'static str },
    /// 目录树的一行（库、模式、种类分组、对象、列、索引）。
    Nav(NavRow),
    /// 全局目录读取失败，只留一条。
    CatalogError { message: String },
    /// 筛选之后没有任何命中。
    NoMatch,
    /// 小节标题：固定、最近、连接。
    Section { key: &'static str },
    /// 固定或最近打开的一个对象；名字、图标与状态由渲染阶段按 key 取。
    Shortcut { key: String },
    /// 快捷对象打不开的原因，写在它自己下面，旁边是重试与移除。
    ShortcutFailed { key: String, failure: super::shortcuts::ShortcutFailure },
}

impl ExplorerItem {
    /// 行高：树行与说明行用树高，连接行用列表行高；窗口计算与渲染读同一份。
    pub fn height(&self, m: &Metrics) -> f32 {
        match self {
            ExplorerItem::Connection { .. } | ExplorerItem::CatalogError { .. } => m.row_h,
            _ => m.tree_row_h,
        }
    }

    /// 稳定 id：同一行在任何一帧、任何滚动位置都得到同一个字符串。
    pub fn id(&self) -> String {
        match self {
            ExplorerItem::Group { id, .. } => format!("group:{id}"),
            ExplorerItem::Connection { id } => format!("conn:{id}"),
            ExplorerItem::ConnectionError { connection_id, .. } => format!("conn-error:{connection_id}"),
            ExplorerItem::ConnectFailed { connection_id, .. } => format!("conn-failed:{connection_id}"),
            ExplorerItem::Note { connection_id, .. } => format!("note:{connection_id}"),
            ExplorerItem::Nav(row) => format!("nav:{}", row.id),
            ExplorerItem::CatalogError { .. } => "catalog-error".to_owned(),
            ExplorerItem::NoMatch => "explorer-no-match".to_owned(),
            ExplorerItem::Section { key } => format!("section:{key}"),
            ExplorerItem::Shortcut { key } => format!("shortcut:{key}"),
            ExplorerItem::ShortcutFailed { key, .. } => format!("shortcut-failed:{key}"),
        }
    }

    /// 键盘能停的行：说明行、错误行与无命中提示不参与移动。
    pub fn focusable(&self) -> bool {
        matches!(self, ExplorerItem::Group { .. } | ExplorerItem::Connection { .. } | ExplorerItem::Nav(_) | ExplorerItem::Shortcut { .. })
    }

    pub fn nav_row(&self) -> Option<&NavRow> {
        match self {
            ExplorerItem::Nav(row) => Some(row),
            _ => None,
        }
    }
}

/// 拖拽中的连接：只带稳定 id，具体落到哪个分组由放手时的那一行决定。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionDrag {
    pub connection: String,
}

/// R6：拖拽中的分组标题。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupDrag {
    pub group: String,
}

/// 键盘当前行。分组、连接、树节点与快捷对象的身份都来自这里的稳定 id。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplorerRow {
    Group(String),
    Connection(String),
    Node(String),
    /// 固定或最近的对象。
    Shortcut(String),
}

impl ExplorerRow {
    /// 这一行在扁平序列里的稳定 id（与 ExplorerItem::id 同一套前缀）。
    pub fn item_id(&self) -> String {
        match self {
            ExplorerRow::Group(id) => format!("group:{id}"),
            ExplorerRow::Connection(id) => format!("conn:{id}"),
            ExplorerRow::Node(id) => format!("nav:{id}"),
            ExplorerRow::Shortcut(key) => format!("shortcut:{key}"),
        }
    }

    pub fn of(item: &ExplorerItem) -> Option<Self> {
        match item {
            ExplorerItem::Group { id, .. } => Some(ExplorerRow::Group(id.clone())),
            ExplorerItem::Connection { id } => Some(ExplorerRow::Connection(id.clone())),
            ExplorerItem::Nav(row) => Some(ExplorerRow::Node(row.id.clone())),
            ExplorerItem::Shortcut { key } => Some(ExplorerRow::Shortcut(key.clone())),
            _ => None,
        }
    }
}

/// 键盘可停留的行，按渲染顺序。
pub fn focus_rows(items: &[ExplorerItem]) -> Vec<ExplorerRow> {
    items.iter().filter(|item| item.focusable()).filter_map(ExplorerRow::of).collect()
}

/// 视口窗口：只渲染这一段，上下用空白撑起其余高度，元素数量不随总节点增长。
#[derive(Debug, Clone, PartialEq)]
pub struct ViewportWindow {
    /// 要渲染的行区间（左闭右开）。
    pub range: std::ops::Range<usize>,
    /// 这段行上方的空白高度。
    pub pad_top: f32,
    /// 这段行下方的空白高度。
    pub pad_bottom: f32,
}

/// 视口高度还未知（第一帧）时的兜底：宁可按普通窗口算，也不渲染全部行。
pub const FALLBACK_VIEWPORT_H: f32 = 480.;
/// 视口上下各多渲染几行，滚动手感和滚动条下沿不会露白。
pub const OVERSCAN_ROWS: usize = 4;

/// 按每行真实高度累加，给出视口内（含 overscan）的行区间与上下空白。
pub fn window_rows(heights: &[f32], scroll_top: f32, viewport_h: f32, overscan: usize) -> ViewportWindow {
    let total: f32 = heights.iter().sum();
    if heights.is_empty() {
        return ViewportWindow { range: 0..0, pad_top: 0., pad_bottom: 0. };
    }
    let viewport = if viewport_h.is_finite() && viewport_h > 0. { viewport_h } else { FALLBACK_VIEWPORT_H };
    let scroll = if scroll_top.is_finite() { scroll_top.max(0.) } else { 0. };
    let top = scroll.min((total - viewport).max(0.));
    let mut offset = 0.;
    let mut start = 0usize;
    let mut end = heights.len();
    for (index, height) in heights.iter().enumerate() {
        if offset + height > top {
            start = index;
            break;
        }
        offset += height;
    }
    let mut position = offset;
    let limit = top + viewport;
    for (index, height) in heights.iter().enumerate().skip(start) {
        if position >= limit {
            end = index;
            break;
        }
        position += height;
    }
    let start = start.saturating_sub(overscan);
    let end = (end.saturating_add(overscan)).min(heights.len());
    let pad_top: f32 = heights[..start].iter().sum();
    let pad_bottom: f32 = (total - pad_top - heights[start..end].iter().sum::<f32>()).max(0.);
    ViewportWindow { range: start..end, pad_top, pad_bottom }
}

/// 把某一行滚进视口需要的目标偏移（正数，单位像素，行顶对齐到视口顶）。
pub fn scroll_offset_for(heights: &[f32], index: usize, viewport_h: f32) -> f32 {
    let offset: f32 = heights[..index.min(heights.len())].iter().sum();
    let total: f32 = heights.iter().sum();
    let viewport = if viewport_h.is_finite() && viewport_h > 0. { viewport_h } else { FALLBACK_VIEWPORT_H };
    offset.min((total - viewport).max(0.))
}

/// 对象行、连接行与分组标题共用的一个提示串：完整名称永远可读。
pub fn full_label(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix} / {name}")
    }
}
