//! 共享虚拟网格。DataTable 只画可见窗口；选择和已读取/全量范围留在 session。

mod column_pick;
mod jump;
mod keyboard;
mod record;
mod session;
pub(crate) mod temporal;
pub use session::group_digits;
pub(crate) use session::text_width_estimate;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

pub use session::{display_banner, operation_banner, prove_single_table, GridContextSnapshot, GridMode, GridTarget, QuerySheet, SelectionStats, SharedGrid};

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{CompletionProvider, Editor, EditorState, InputEvent, InputState, Rope};
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableEvent, TableSelection, TableState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _};
use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, Entity, FocusHandle, Focusable as _, InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement as _, Pixels, Render, SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window, div, px,
    relative, DragMoveEvent,
};
use lsp_types::{CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit, TextEdit};

use crate::ui::kit::{self, ControlSize, Palette, Tip as _, Radius, Space, TypeScale};

/// 工具栏角标圆点/计数徽章尺寸。
const TOOLBAR_BADGE_SIZE: f32 = 14.;
/// 状态胶囊高度（选区统计 / 只读锁徽标）。
const STATUS_PILL_H: f32 = 20.;
/// 工具栏单行提示消息最大宽度（超出截断并在悬停提示展示全文）。
const NOTICE_MAX_W: f32 = 360.;
/// SQL WHERE 筛选输入框的补全弹层最大宽度。
const SQL_FILTER_COMPLETION_MAX_W: f32 = 360.;

/// SQL WHERE 筛选补全里的一列元数据（来自当前表结构或结果列）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct SqlFilterColumn {
    name: String,
    type_name: String,
    primary: bool,
    nullable: bool,
}

impl SqlFilterColumn {
    fn detail(&self) -> String {
        let mut parts = Vec::new();
        let ty = self.type_name.trim();
        if !ty.is_empty() {
            parts.push(ty.to_owned());
        }
        if self.primary {
            parts.push("PK".to_owned());
        } else if !self.nullable {
            parts.push("NOT NULL".to_owned());
        } else {
            parts.push("NULL".to_owned());
        }
        parts.join(" · ")
    }
}

/// SQL WHERE 条件常用关键字与运算符。
const SQL_WHERE_KEYWORDS: &[&str] = &[
    "AND",
    "OR",
    "NOT",
    "IN",
    "IS NULL",
    "IS NOT NULL",
    "LIKE",
    "NOT LIKE",
    "BETWEEN",
    "REGEXP",
    "NULL",
    "TRUE",
    "FALSE",
    "COALESCE",
    "LOWER",
    "UPPER",
    "LENGTH",
    "CAST",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
];

struct SqlFilterSuggest {
    columns: Rc<RefCell<Vec<SqlFilterColumn>>>,
}

impl SqlFilterSuggest {
    fn suggest(&self, text: &Rope, offset: usize) -> Vec<CompletionItem> {
        let (start, end, prefix) = sql_filter_word_bounds(text, offset);
        let range = lsp_types::Range {
            start: sql_filter_offset_to_position(text, start),
            end: sql_filter_offset_to_position(text, end),
        };
        let query_lower = prefix.to_ascii_lowercase();
        let mut ranked: Vec<(u8, u8, usize, CompletionItem)> = Vec::new();

        for (idx, col) in self.columns.borrow().iter().enumerate() {
            if let Some(rank) = sql_filter_match_rank(&col.name, &query_lower) {
                let detail = col.detail();
                ranked.push((
                    rank,
                    0,
                    idx,
                    CompletionItem {
                        label: col.name.clone(),
                        kind: Some(CompletionItemKind::FIELD),
                        detail: (!detail.is_empty()).then_some(detail),
                        insert_text: Some(col.name.clone()),
                        text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                            range,
                            new_text: col.name.clone(),
                        })),
                        ..CompletionItem::default()
                    },
                ));
            }
        }

        for (idx, kw) in SQL_WHERE_KEYWORDS.iter().enumerate() {
            if let Some(rank) = sql_filter_match_rank(kw, &query_lower) {
                ranked.push((
                    rank,
                    1,
                    idx,
                    CompletionItem {
                        label: (*kw).to_owned(),
                        kind: Some(CompletionItemKind::KEYWORD),
                        detail: Some("SQL".to_owned()),
                        insert_text: Some((*kw).to_owned()),
                        text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                            range,
                            new_text: (*kw).to_owned(),
                        })),
                        ..CompletionItem::default()
                    },
                ));
            }
        }

        ranked.sort_by_key(|(rank, group, idx, _)| (*rank, *group, *idx));
        ranked
            .into_iter()
            .enumerate()
            .map(|(order, (_, _, _, mut item))| {
                item.sort_text = Some(format!("{order:04}"));
                item
            })
            .collect()
    }
}

impl CompletionProvider for SqlFilterSuggest {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        _trigger: CompletionContext,
        _window: &mut Window,
        _cx: &mut App,
    ) -> gpui_kit::Task<gpui_kit::Result<CompletionResponse>> {
        gpui_kit::Task::ready(Ok(CompletionResponse::Array(self.suggest(text, offset))))
    }

    fn is_completion_trigger(&self, _offset: usize, new_text: &str, _cx: &mut App) -> bool {
        new_text.chars().any(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    }
}

fn sql_filter_match_rank(candidate: &str, query_lower: &str) -> Option<u8> {
    if query_lower.is_empty() {
        return Some(0);
    }
    let lower = candidate.to_ascii_lowercase();
    if lower.starts_with(query_lower) {
        Some(0)
    } else if lower.contains(query_lower) {
        Some(1)
    } else {
        None
    }
}

fn sql_filter_word_bounds(text: &Rope, offset: usize) -> (usize, usize, String) {
    let offset = offset.min(text.len());
    let head = text.slice(0..offset).to_string();
    let prefix: String = head
        .chars()
        .rev()
        .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let start = offset.saturating_sub(prefix.len());
    let tail = text.slice(offset..text.len()).to_string();
    let tail_len: usize = tail
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
        .map(char::len_utf8)
        .sum();
    (start, offset + tail_len, prefix)
}

fn sql_filter_offset_to_position(text: &Rope, offset: usize) -> lsp_types::Position {
    let offset = offset.min(text.len());
    let prefix = text.slice(0..offset).to_string();
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() as u32;
    let character = prefix
        .rsplit_once('\n')
        .map(|(_, rest)| rest.encode_utf16().count())
        .unwrap_or_else(|| prefix.encode_utf16().count()) as u32;
    lsp_types::Position { line, character }
}

/// WHERE 补全项匹配高亮：优先高亮连续子串（词首或下划线后优先），避免未命中整段染蓝。
fn highlight_sql_filter_completion(query: &str, item: &CompletionItem) -> Vec<std::ops::Range<usize>> {
    let q = query.trim();
    if q.is_empty() {
        return Vec::new();
    }
    let q_chars: Vec<char> = q.chars().collect();
    let h_chars: Vec<(usize, char)> = item.label.char_indices().collect();
    if let Some(last_start) = h_chars.len().checked_sub(q_chars.len()) {
        let eq_at = |start: usize| {
            q_chars
                .iter()
                .zip(h_chars[start..].iter())
                .all(|(qc, (_, hc))| qc.eq_ignore_ascii_case(hc) || qc.to_lowercase().eq(hc.to_lowercase()))
        };
        let span_at = |start: usize| {
            let byte_start = h_chars[start].0;
            let (last_ix, last_ch) = h_chars[start + q_chars.len() - 1];
            byte_start..(last_ix + last_ch.len_utf8())
        };
        if eq_at(0) {
            return vec![span_at(0)];
        }
        for start in 1..=last_start {
            if h_chars[start - 1].1 == '_' && eq_at(start) {
                return vec![span_at(start)];
            }
        }
        for start in 1..=last_start {
            if eq_at(start) {
                return vec![span_at(start)];
            }
        }
    }
    gpui_kit::base::input::highlight_characters(q, item)
}
use crate::ui::kit::ScrollAreaExt as _;
use crate::ui::{EditMode, FormatViewer, FormatViewerEvent, TruncationState, ViewerSpec};
use gpui_kit::prelude::FluentBuilder as _;

use crate::application::AppServices;
use crate::grid::commands::{CountDto, CountRequest, FilterArg, PageDto, PageRequest, SchemaDto, TableRef};
use crate::i18n::{self, Locale};

use session::{
    cell_of, columns_from_schema, rows_into_page, schema_from_dto, BatchReject, CellKind, CellPhase, Continuation, CopyBlock, CopyFormat, CopyScope, FindScope,
    ForeignKeyInfo, FullRead, Gate, GridAction, Reference, SheetEmptiness,
};

// Tab / Shift+Tab 在网格里是「下一格 / 上一格」，不是焦点遍历：绑定在网格自己的 key context 上，
// 才比外壳的 Tab（焦点遍历）更靠近焦点、先拿到这个键；表格自己有同名绑定，优先级更高。
gpui_kit::actions!(rillsql_grid, [GridNextCell, GridPrevCell, GridFind, GridEditStay]);

/// 原位编辑格子的 key context：输入框在文字两端交还的 ←/→ 在这里停住，不落到表格的“上一列/下一列”。
const GRID_EDIT_CONTEXT: &str = "GridEdit";

/// 变更预览底部提示的最小宽度。
const PREVIEW_HINT_MIN_W: f32 = 180.;

/// 标题条给网格工具留了多少地方。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadRoom {
    /// 图标带文字。
    Full,
    /// 只放图标。
    Icons,
    /// 放不下：收进宿主的菜单。
    Menu,
}

/// 表数据页的工具画在哪里。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolsPlace {
    /// 单独使用网格：工具与选区统计都在网格里。
    #[default]
    Own,
    /// 在外壳里，但上下文栏放不下：工具在网格自己的一行，选区统计在状态栏。
    Row,
    /// 工具画进外壳的上下文栏，与目标同在一行。
    Bar,
}

/// 用户在宽窗口里开合了详情：外壳记下来，其他网格照做。
pub type RecordChoiceSink = Arc<dyn Fn(bool, &mut App)>;

pub use keyboard::KeyboardWatch;
pub use jump::{GridJump, GridNavigation, JumpOrigin, NavigationSink};

/// 网格右键时的现场事实：外壳据此只给这一格、这一行、这张表此刻真正可做的事。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GridMenuFacts {
    /// 表数据页（可写回、可翻页）；false 是查询结果。
    pub table: bool,
    pub writable: bool,
    /// 这一格 / 这一行有未提交修改：给出对应的撤销。
    pub cell_dirty: bool,
    pub row_dirty: bool,
    /// 这一格所在列是外键：给出跳转到引用行。
    pub foreign_key: bool,
    /// 有生效的筛选或排序：给出一键清除。
    pub conditions: bool,
    /// 右键落在哪里：单元格与行头各有一套菜单；列头仍由表头自己的菜单处理。
    pub area: GridMenuArea,
    /// 不可写时写入项的具体原因（已按界面语言取好文案）；可写时为空。
    pub readonly_reason: String,
    /// 有选区：“复制为”各格式可用。
    pub has_selection: bool,
    /// 网格里有未提交的暂存：给出“撤销”。
    pub dirty: bool,
    /// 窗口里还有没读到原值的预览格：给出“读取完整值”。
    pub unresolved: bool,
    /// 焦点格的值确实需要完整值查看器（截断预览、大字段/二进制、多行、长文本或 JSON）：
    /// 短整数/短文本/NULL 不必在右键菜单里永远占一行“查看完整值”。
    pub needs_full_viewer: bool,
}

/// 网格右键的落点。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GridMenuArea {
    #[default]
    Cell,
    /// 行号列或行尾空白：整行的操作，没有按格编辑和按值筛选。
    RowHeader,
}

/// 单元格右键的出口：表格组件在格子上截住右键（stop_propagation），外层容器收不到；
/// 格子自己把指针位置交给外壳，由外壳弹出网格菜单。
pub type MenuSink = Arc<dyn Fn(gpui_kit::Point<gpui_kit::Pixels>, &mut App)>;

/// 表数据页切换到表结构页的出口签名。
pub type ActionSink = Arc<dyn Fn(&mut App)>;

/// 活动事务里网格的主操作是“应用变更”，不是“预览并提交变更”：最终提交只由事务控件完成（R4）。
pub(crate) fn review_label_key(in_transaction: bool) -> &'static str {
    if in_transaction { "grid.changes.apply" } else { "grid.changes.review" }
}

/// 一次网格写入的回执文案：应用与最终提交必须分开说（R4）；成功提示使用驱动报告的实际影响行数。
fn commit_notice(report: &crate::grid::commands::CommitDto, locale: Locale) -> String {
    let count = report.applied.len().to_string();
    let rows = report.affected_rows.to_string();
    match report.effect {
        crate::transaction::TransactionEffect::ImplicitCommit => i18n::text(locale, "grid.commit.implicitCommit").to_owned(),
        crate::transaction::TransactionEffect::Unknown => i18n::text(locale, "grid.commit.unknown").to_owned(),
        crate::transaction::TransactionEffect::Aborted => i18n::text(locale, "grid.commit.aborted").to_owned(),
        _ if report.applied_not_committed => i18n::fill(&i18n::text(locale, "grid.commit.appliedNotCommitted"), &[("count", &count), ("rows", &rows)]),
        _ if report.committed => i18n::fill(&i18n::text(locale, "grid.commit.committed"), &[("count", &count), ("rows", &rows)]),
        _ => report
            .failed
            .as_ref()
            .map(|failed| localize_grid_failure_message(&failed.message, Some(&failed.error), locale))
            .unwrap_or_default(),
    }
}

/// 来源标签键：失败来自服务器、传输、超时、取消还是本地校验。
fn failure_source_key(source: crate::error_info::FailureSource) -> &'static str {
    use crate::error_info::FailureSource;
    match source {
        FailureSource::Server => "grid.failure.source.server",
        FailureSource::Transport => "grid.failure.source.transport",
        FailureSource::Timeout => "grid.failure.source.timeout",
        FailureSource::Cancelled => "grid.failure.source.cancelled",
        FailureSource::ReadOnly => "grid.failure.source.readOnly",
        FailureSource::Risk => "grid.failure.source.risk",
        FailureSource::LocalValidation => "grid.failure.source.localValidation",
        FailureSource::Unknown => "grid.failure.source.unknown",
    }
}

/// 分类标签键：只在能确定类别时映射，无法识别保持未识别，不猜测。
fn failure_category_key(category: crate::error_info::ErrorCategory) -> &'static str {
    use crate::error_info::ErrorCategory;
    match category {
        ErrorCategory::Syntax => "grid.failure.category.syntax",
        ErrorCategory::MissingObject => "grid.failure.category.missingObject",
        ErrorCategory::MissingColumn => "grid.failure.category.missingColumn",
        ErrorCategory::TypeOrConstraint => "grid.failure.category.typeOrConstraint",
        ErrorCategory::Permission => "grid.failure.category.permission",
        ErrorCategory::Authentication => "grid.failure.category.authentication",
        ErrorCategory::TransactionAborted => "grid.failure.category.transactionAborted",
        ErrorCategory::Timeout => "grid.failure.category.timeout",
        ErrorCategory::ConnectionLost => "grid.failure.category.connectionLost",
        ErrorCategory::Cancelled => "grid.failure.category.cancelled",
        ErrorCategory::ReadOnly => "grid.failure.category.readOnly",
        ErrorCategory::RiskBlocked => "grid.failure.category.riskBlocked",
        ErrorCategory::Unrecognized => "grid.failure.category.unrecognized",
    }
}

/// 把网格提交路径里本地生成的程序文案按当前界面语言呈现；数据库/驱动原文逐字保留不翻译。
fn localize_grid_failure_message(message: &str, error: Option<&crate::error_info::ErrorInfo>, locale: Locale) -> String {
    if locale == Locale::ZhCn || message.is_empty() {
        return message.to_owned();
    }
    let local = error.is_none_or(|error| error.source == crate::error_info::FailureSource::LocalValidation || error.raw_message.is_empty());
    if !local {
        return message.to_owned();
    }
    let mapped = if message == "只有数据表可以新增、修改或删除，视图不行" {
        Some(i18n::text(locale, "grid.failure.local.viewOnly"))
    } else if message == "没有要修改的列" {
        Some(i18n::text(locale, "grid.failure.local.noColumns"))
    } else if message == "新增没有写入行，已停止。已成功的语句不撤销。" {
        Some(i18n::text(locale, "grid.failure.local.insertNoRows"))
    } else if message == "数据库里已找不到这一行，不能修改或删除" {
        Some(i18n::text(locale, "grid.failure.local.rowMissing"))
    } else if let Some(count) = message.strip_prefix("影响 ").and_then(|rest| rest.split_once(" 行，已停止")).map(|(count, _)| count) {
        Some(i18n::fill(&i18n::text(locale, "grid.failure.local.tooManyRows"), &[("count", count)]))
    } else if let Some(column) = message.strip_prefix("新增行缺少必填字段 ") {
        Some(i18n::fill(&i18n::text(locale, "grid.failure.local.missingRequired"), &[("column", column)]))
    } else if message.starts_with("这张表没有主键") || message.starts_with("主键值不完整") || message.starts_with("主键值里有空值") {
        let update = message.ends_with("修改");
        let key = if message.starts_with("这张表没有主键") {
            if update { "grid.failure.local.noKeyUpdate" } else { "grid.failure.local.noKeyDelete" }
        } else if message.starts_with("主键值不完整") {
            if update { "grid.failure.local.incompleteKeyUpdate" } else { "grid.failure.local.incompleteKeyDelete" }
        } else if update {
            "grid.failure.local.nullKeyUpdate"
        } else {
            "grid.failure.local.nullKeyDelete"
        };
        Some(i18n::text(locale, key))
    } else if message == "无法唯一确定这一行，不能修改" {
        Some(i18n::text(locale, "grid.failure.local.unlocatedUpdate"))
    } else if message == "无法唯一确定这一行，不能删除" {
        Some(i18n::text(locale, "grid.failure.local.unlocatedDelete"))
    } else if message == "预览内容不能写回" {
        Some(i18n::text(locale, "grid.failure.local.previewContent"))
    } else if message == "类型未知，不能编辑" {
        Some(i18n::text(locale, "grid.failure.local.unknownType"))
    } else if message == "几何类型不能从格子保存" {
        Some(i18n::text(locale, "grid.failure.local.geometry"))
    } else if message == "不能判断写回方式，不能编辑" {
        Some(i18n::text(locale, "grid.failure.local.unmappedWrite"))
    } else if message == "这不是十六进制" {
        Some(i18n::text(locale, "grid.failure.local.notHex"))
    } else if message == "不能写成布尔字面量" {
        Some(i18n::text(locale, "grid.failure.local.notBool"))
    } else if message == "JSON 不合法，不能写回" {
        Some(i18n::text(locale, "grid.failure.local.invalidJson"))
    } else if message.starts_with("当前事务已中止：先回滚或回滚到保存点") {
        Some(i18n::text(locale, "grid.failure.local.txAborted"))
    } else if message.starts_with("事务结果未知：先核对或回滚事务") {
        Some(i18n::text(locale, "grid.failure.local.txUnknown"))
    } else if message == "没有表名" {
        Some(i18n::text(locale, "grid.failure.local.noTable"))
    } else {
        message
            .strip_prefix("未知排序 ")
            .map(|column| i18n::fill(&i18n::text(locale, "grid.failure.local.unknownSort"), &[("column", column)]))
    };
    mapped.unwrap_or_else(|| message.to_owned())
}

/// 写入失败时“哪些已写入、哪些未写入”的说明：按事务模式区分，手动事务里提醒还要提交事务（R2）。
/// `pending` 是仍留在预览里等待重试的语句数（含失败的那条）。
fn written_scope_text(scope: session::WrittenScope, pending: usize, locale: Locale) -> String {
    let (key, count) = scope.text_key();
    i18n::fill(&i18n::text(locale, key), &[("count", &count.to_string()), ("pending", &pending.to_string())])
}

/// 查看阶段里的 Preview 不等于截断。完整原值保持可编辑；真预览在读完原值前锁定。
fn truncation_for_open_cell(phase: CellPhase, truncated: bool, total_bytes: u64, can_load_full: bool, error: &str) -> TruncationState {
    match phase {
        CellPhase::Full => TruncationState::Full,
        CellPhase::Loading => TruncationState::Loading,
        CellPhase::Error => TruncationState::Error(error.to_owned()),
        CellPhase::Preview if truncated => TruncationState::Preview { total_bytes, can_load_full },
        CellPhase::Preview => TruncationState::Full,
    }
}

/// 来源状态快照：(选择锚点/焦点, 可见首行, 是否有暂存, 查看目标的 (行 id, 列名))。
#[cfg(test)]
pub type GridStateSnapshot = (Option<(String, String)>, usize, bool, Option<(String, String)>);

const RECORD_SIDE_DEFAULT: f32 = 280.;
const RECORD_SIDE_MIN: f32 = 240.;
const RECORD_SIDE_MAX: f32 = 640.;
/// 网格不窄于它时详情停靠在右侧并默认打开；更窄时按需浮在表格上面，不挤压列。
const RECORD_DOCK_ABOVE: f32 = 860.;
/// 浮在表格上的详情至少让出这么宽的表格，看得见自己在哪一行。
const RECORD_OVERLAY_GAP: f32 = 96.;
/// 折叠筛选栏后条件标签的高度与最大宽度；更长的在悬停提示里看全。
const CONDITION_CHIP_H: f32 = 22.;
const CONDITION_CHIP_MAX_W: f32 = 320.;
/// 返回入口的最大宽度：来处的名字再长也不把查找和筛选挤走。
const RETURN_MAX_W: f32 = 220.;

/// 左键按下时的意图。拖拽沿用按下时的意图：Shift 拉大主矩形，Ctrl/Cmd 长出新区域。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PressMode {
    Plain,
    Extend,
    Toggle,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum NoticeTone {
    #[default]
    Info,
    Error,
}

pub struct GridPane {
    session: SharedGrid,
    services: Arc<AppServices>,
    table: Entity<TableState<SheetDelegate>>,
    locale: Locale,
    search_hint_locale: Locale,
    filter_hint_locale: Locale,
    scheduled: u64,
    search_text: String,
    /// 编辑栏使用正式文本输入：光标、选区、粘贴、撤销和输入法都由它处理。
    edit_input: Entity<InputState>,
    /// 正在编辑的格子用稳定行 id 记住，排序或翻页后仍写回同一行。
    edit_target: Option<EditTarget>,
    /// 日期 / 时间格编辑时的选择器浏览位置（R5）：显示哪一种网格、哪一年月；没翻过页时跟随输入。
    picker_cursor: crate::ui::datetime::PickerCursor,
    /// 时 / 分 / 秒 / 小数秒的分段输入；第一次用到时创建，改一段只改时间里的这一段。
    time_inputs: Vec<(temporal::TimeField, Entity<InputState>)>,
    _time_subscriptions: Vec<gpui_kit::Subscription>,
    /// 编辑框处理完 Enter 后，同一次按键可能还会冒泡到网格；这里消费掉那一次回声。
    /// 记的是时间而不是开关：被快捷键（Ctrl/⌘+S 等）消费的按键不会经过网格的 key_down，
    /// 一个永久开关会一直挂着，吞掉之后真正的那次 Enter（例如在变更预览里确认写入）。
    suppress_enter: Option<std::time::Instant>,
    /// 编辑栏要等下一次绘制才能拿到 Window，先把请求记下来。
    pending_edit: Option<PendingEdit>,
    notice: String,
    notice_tone: NoticeTone,
    /// 写入成功（或部分成功）后发起的重读还没落地：落地时恢复这条回执提示，不被“读取完成”清掉。
    after_commit: Option<(String, NoticeTone)>,
    /// 筛选区是否由用户展开。没有条件、没有说明也没展开时整条收起，不占网格的行高。
    filters_open: bool,
    /// 用户主动折叠了筛选区：折叠时保留已生效和草稿条件，工具栏筛选按钮保持激活与计数提示。
    filters_collapsed: bool,
    grid_focus: FocusHandle,
    /// 编辑栏关闭后把键盘焦点还回网格，Esc 之后方向键和 F2 仍然可用。
    refocus: bool,
    loading_more: bool,
    /// 左键按下的格子；拖拽期间用它作为起点，松开、失焦、调整列宽或滚动时结束。
    press: Option<(usize, usize)>,
    /// 正按着行号拖选整行时的按下方式。
    row_press: Option<PressMode>,
    /// 上次按下的行号：Shift 单击行号从它连选。
    row_anchor: Option<usize>,
    /// 按下时的意图：普通替换、Shift 扩展、Ctrl/Cmd 增减非连续区域。拖拽按它分派。
    press_mode: PressMode,
    /// 我们写回表格焦点时发出的 SelectCell 回声（显示列号含行号列）。
    /// 事件是异步送达的，一次选择更新可能连发几条；只有认得出的回声才能被忽略。
    echo_cells: Vec<(usize, usize)>,
    /// 上一次绘制的可见首行；滚动换行后不能继续把指针下的格子当成同一段拖选。
    visible_start: usize,
    /// 表格为行号列进入了行/列模式：事件回调里不能重入表格，下一帧绘制前把选择拉回会话。
    table_resync: bool,
    /// 上一帧键盘焦点是否在网格里；从"在"变成"不在"才算失焦，程序化拖选不受影响。
    focus_inside: bool,
    /// 首屏或替换读取尚未返回；交换面板据此禁止把旧快照当成当前表。
    fetching: bool,
    schema_cache: Option<(GridTarget, Option<Arc<crate::connections::SessionHealth>>, SchemaDto)>,
    /// 本面板里用户解锁过的查询结果（目标 + 语句）：切换结果页签再切回时保持解锁。
    unlocked_sheets: std::collections::HashSet<String>,
    /// 按结果上下文键保存的网格上下文快照（ADR-3）。快照不含大对象数据行副本。
    grid_contexts: std::collections::HashMap<String, session::GridContextSnapshot>,
    /// 当前这份查询结果对应的上下文键；结果切换的统一入口据此先保存旧上下文再恢复目标上下文。
    current_context_key: Option<String>,
    /// 分屏时不在当前侧：只画，不拿键盘。
    background: bool,
    next_offset: u64,
    counting: Option<u64>,
    count_sequence: u64,
    count_scope: Option<CountRequest>,
    /// 正在请求的翻页偏移。偏移在结果读回来之前不改，失败重试仍是同一页。
    pending_page: Option<u64>,
    /// 读取失败是因为连接没打开时，“重试”先请外壳打开这条连接；外壳取走后连上自动重读。
    connect_request: Option<String>,
    /// 筛选条每一行的取值输入（值、上界/集合）；结构变化时整体重建。
    filter_inputs: Vec<FilterRowInputs>,
    filter_subscriptions: Vec<gpui_kit::Subscription>,
    /// 字段选择器（R4）：筛选条件的字段和“跳到列”共用的 ui::picker 弹层。
    column_picker: Option<column_pick::ColumnPicker>,
    /// 集中式列管理弹层：搜索、显隐勾选与列顺序调整。
    column_manager: Option<column_pick::ColumnManager>,
    /// 等绘制阶段拿到 Window 再打开的选择器：添加条件后焦点落到新条件的字段选择器上。
    picker_request: Option<column_pick::ColumnPickTarget>,
    /// 触发按钮上一帧在窗口里的位置。
    picker_anchors: column_pick::PickerAnchors,
    /// 直接 SQL 条件输入框与它的订阅：与结构化条件的输入框分开保存，切换形态不丢文本。
    sql_input: Option<Entity<EditorState>>,
    sql_subscription: Option<gpui_kit::Subscription>,
    sql_tab_subscription: Option<gpui_kit::Subscription>,
    sql_columns: Rc<RefCell<Vec<SqlFilterColumn>>>,
    search: Option<Entity<InputState>>,
    /// 换表后清掉查找框里的旧文字，避免输入框和实际筛选条件不一致。
    clear_search: bool,
    /// 已经发起、等着回填的完整值读取；成功回来后重跑同一条命令，让各入口共用同一个原值。
    /// 除了命令 id 还记住当时的快照代次：目标或行列换了就不再重跑。
    pending_full: Option<PendingFull>,
    /// 外键跳转的出口：由外壳（直接消费者）注入，网格只负责生成目标和定位查询。
    navigation: Option<NavigationSink>,
    /// 外键跳过来的回路，最近的在最后；工具条据此画返回入口。
    trail: Vec<jump::TrailStep>,
    /// 跳转或返回在等的那次整页读取落地后停在哪儿。
    landing: Option<jump::Landing>,
    menu_sink: Option<MenuSink>,
    /// 最近一次右键的落点（单元格或行头）；外壳取菜单事实时读它。
    menu_area: GridMenuArea,
    structure_sink: Option<ActionSink>,
    /// 表数据页键盘的核对，见 `keep_keyboard_on_screen`；查询结果由查询页自己核对。
    keyboard: KeyboardWatch,
    /// 工具画在宿主的标题条里（查询结果），自己不再占一行。
    tools_in_head: bool,
    /// 表数据页的工具画在哪里，由外壳每帧告知；单独使用网格时是 `Own`。
    tools_place: ToolsPlace,
    /// “导出到文件”的出口：外壳打开导出面板。
    export_sink: Option<ActionSink>,
    /// 事务控件动作的出口：外壳执行同一条命令，页面不自己驱动事务状态。
    /// 行头双击等表格事件里不能重入，绘制前再打开完整值查看。
    pending_viewer: bool,
    /// 右侧纵向记录视图是否打开；它始终显示网格的焦点行。
    record_open: bool,
    /// 用户在宽窗口里开合详情的选择，由外壳保存并在各网格间共用；没选过时宽窗口默认打开。
    record_choice: Option<bool>,
    /// 外壳接管了详情的默认开合（表数据页与查询结果）；单独使用的网格保持关闭。
    record_auto: bool,
    /// 上一帧是不是宽到能停靠详情；跨过这条线时按选择重新决定开合。
    record_docked: Option<bool>,
    record_sink: Option<RecordChoiceSink>,
    /// 详情的字段列表：看得见的逻辑列、滚动状态，以及上次对齐时的行与列。
    record_columns: Rc<Vec<usize>>,
    record_list: gpui_kit::ListState,
    record_seen: Option<(String, Option<usize>)>,
    record_reveal_waiting: bool,
    record_reveal: Option<(usize, u8)>,
    /// 展开着的长值（列名）；换行后仍展开。
    record_expanded: std::collections::HashSet<String>,
    /// 展开的字段已经为哪一行、哪份数据安排过读取原值。
    record_reading: Option<(String, u64)>,
    record_search: Entity<InputState>,
    clear_record_search: bool,
    /// 搜索框的占位文字是按哪种语言写的。
    record_search_locale: Option<Locale>,
    _record_search_subscription: gpui_kit::Subscription,
    /// 详情宽度：拖拽限制在上下限之间，双击复位。
    side_width: f32,
    record_dragging: bool,
    /// 记录面板里正在就地暂存的格：稳定行 id + 逻辑列。行 id 才是唯一键——排序、筛选、翻页
    /// 改变显示行号后仍指同一行；渲染和 Enter 都只认这一格，不再按当时的焦点行重新推导。
    record_edit: Option<(String, usize)>,
    /// 记录面板的文本输入：Enter 暂存，Esc 取消。
    record_input: Entity<InputState>,
    /// 记录面板的就地暂存要等下一次绘制才能拿到 Window（同样是行 id + 逻辑列）。
    pending_record: Option<(String, usize)>,
    /// 记录面板就地编辑的本地校验错误；有错误时不关闭输入，就近提示。
    record_error: Option<String>,
    /// 点到还是预览信封的记录字段：记下这一格，按定位读到原值后再回到同一条暂存入口。
    record_edit_deferred: Option<(String, usize)>,
    _record_subscription: gpui_kit::Subscription,
    /// 单元格查看和记录面板共用的格式工作台。预览态不能提交。
    format_viewer: Option<Entity<FormatViewer>>,
    format_subscription: Option<gpui_kit::Subscription>,
    /// 行 id、列名、阶段、语言。阶段没变就不重建，避免清掉编辑草稿。
    format_stamp: Option<(String, String, CellPhase, Locale)>,
    /// 表头菜单"自适应列宽"要用窗口量字宽，绘制前再执行（逻辑列；“自适应全部列宽”一次排入全部可见列）。
    pending_fit: Vec<usize>,
    /// 表头菜单“列设置…”：菜单回调拿不到窗口，绘制阶段再打开列面板。
    manager_request: bool,
    /// 最近一次已记下（或从记忆读到）的列布局与它的归属；没变就不重复写盘（R3）。
    saved_layout: Option<(crate::state::ColumnLayoutKey, crate::state::ColumnLayout)>,
    /// "选区设值"要拿到 Window 才能聚焦输入，绘制时再打开编辑栏。
    pending_batch: bool,
    search_subscription: Option<gpui_kit::Subscription>,
    /// 宿主（查询结果全屏）把 Esc 留给自己：网格不再拿 Esc 清选区，而是让它冒泡出去退出全屏，选区保留。
    escape_to_host: bool,
    /// 查找栏是否展开（R10）。默认收起；⌘F/Ctrl+F 或工具栏按钮展开并聚焦，Esc 收起，查找条件保留。
    find_open: bool,
    /// 下一次绘制把键盘焦点交给查找输入框（打开查找栏时要等拿到 Window）。
    focus_find: bool,
    /// 单元格编辑里输入与列类型不符时的就地提示；有提示时编辑框不关闭、值不暂存。
    edit_error: Option<String>,
    /// 目标连接是不是生产环境（由外壳按环境标签判定）。生产库的变更预览只接受点按确认，
    /// 回车不写入；外壳没告诉之前按生产处理。
    prod_target: bool,
    /// 确认写入正在执行：按钮显示进行中并禁用，Esc / 点背景不关预览，重复确认不重复发送。
    committing: bool,
    /// 发起这次写入的查询结果上下文；写入期间可能切到别的结果。
    commit_context: Option<String>,
    /// 用户在结果未知之后点了刷新：读回来就算核对过。写入后自动发起的重读不算。
    verify_refresh: bool,
    /// 生产库预览里按过回车：提示行改为说明“回车不会写入，请点按确认”。
    prod_enter: bool,
    /// 预览模态自己的焦点：打开时把键盘交给它，Enter / Esc 不会被编辑框或表格吞掉。
    preview_focus: FocusHandle,
    /// 批量放弃必须明确确认，切换数据源后旧确认无效。
    discard_count: Option<usize>,
    /// 预览刚打开，下一帧把焦点移进模态。
    focus_preview: bool,
    /// “展开多行编辑”的大尺寸编辑弹窗：以行内输入的当前文本打开，确认后走与 Enter 同一条暂存路径。
    expand: Option<ExpandEditor>,
    /// 展开编辑弹窗的焦点容器：Tab 只在里面走。
    expand_focus: FocusHandle,
    /// 表格自己改了选择（单击别的格子）而正在编辑：绘制前先把编辑写进暂存。
    pending_settle: bool,
    /// 正在编辑的格子在窗口里的位置（上、下边缘）与窗口高度：编辑面板据此下挂或上翻。
    /// 上一帧量到的工具条宽度。
    tools_width: Rc<std::cell::Cell<Option<f32>>>,
    edit_geometry: Rc<std::cell::Cell<EditGeometry>>,
    _subscription: gpui_kit::Subscription,
    _edit_subscription: gpui_kit::Subscription,
}

/// 正在编辑的格子与编辑面板在窗口里的几何（上一帧测得）：面板据此下挂或上翻。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct EditGeometry {
    pub cell_top: f32,
    pub cell_bottom: f32,
    pub window_h: f32,
    pub panel_h: f32,
    /// 绘制时实际采用的方向；测量结果与它不一致时请求重画一帧。
    pub above: bool,
}

/// 编辑面板放在格子下方还是上方：下方放得下就下挂；放不下且上方更宽裕才上翻。
/// 两种方向都贴着格子外沿，绝不盖住被编辑的格子。
pub(crate) fn edit_panel_above(geometry: EditGeometry) -> bool {
    if geometry.window_h <= 0. || geometry.panel_h <= 0. {
        return false;
    }
    let margin = 8. + Space::XXS;
    let below = geometry.window_h - geometry.cell_bottom - margin;
    let above = geometry.cell_top - margin;
    geometry.panel_h > below && above > below
}

/// R2：`scroll_to_col` 把格子对齐到横向滚动视口的右缘，但纵向滚动条浮在视口最右侧那一条上，
/// 对齐后的格子还有一截被它压住。再让出滚动条的宽度，Tab 一格格往右时当前格完整可见。
/// 内容末尾留有比滚动条宽的空白（`grid_trailing_gap`），最后一列也让得出来。
fn clear_vertical_scrollbar(state: &mut TableState<SheetDelegate>, col_ix: usize) {
    let viewport = state.horizontal_scroll_handle.bounds().size.width;
    if viewport <= Pixels::ZERO {
        return;
    }
    let fixed = state.delegate().columns.iter().take_while(|column| column.2).count();
    if col_ix < fixed {
        return;
    }
    let left: Pixels = (fixed..col_ix).filter_map(|index| state.col_width(index)).sum();
    let Some(width) = state.col_width(col_ix) else {
        return;
    };
    let right = left + width;
    let usable = viewport - gpui_kit::component::scroll::Scrollbar::width();
    let mut offset = state.horizontal_scroll_handle.offset();
    if right + offset.x > usable && left + (usable - right) >= Pixels::ZERO {
        offset.x = usable - right;
        state.horizontal_scroll_handle.set_offset(offset);
    }
}

/// 展开编辑弹窗：它替代行内编辑，关闭时把编辑目标交还行内输入框。
struct ExpandEditor {
    target: EditTarget,
    viewer: Entity<FormatViewer>,
    _subscription: gpui_kit::Subscription,
}

/// 编辑框提交后同一次 Enter 冒泡到网格的时间窗：回声在同一轮事件里到达，人再按一次远比这慢。
const ENTER_ECHO_WINDOW: std::time::Duration = std::time::Duration::from_millis(150);

/// 详情跟随当前格时，焦点停稳多久才按定位读原值。
const FOLLOW_READ_DELAY: std::time::Duration = std::time::Duration::from_millis(150);

/// 等回填时要重跑的命令，以及发起时的快照代次。
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingFull {
    id: String,
    token: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EditTarget {
    row_id: String,
    column: usize,
    original: Option<Option<String>>,
    /// 非空时是"选区设值"：输入的值作为一批暂存到这些格子（行 id、逻辑列）。
    cells: Vec<(String, usize)>,
}

/// 编辑格内图标组里出现哪些动作：只在适用时出现，和右键菜单的设值同一条命令。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct EditActions {
    null: bool,
    default: bool,
}

/// 一条筛选条件的两个取值输入；null/notnull/empty 不用它们。
#[derive(Clone, Default)]
struct FilterRowInputs {
    value: Option<Entity<InputState>>,
    second: Option<Entity<InputState>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingEdit {
    row: usize,
    column: usize,
    select_all: bool,
}

/// 哪些命令会离开当前单元格编辑：执行前先把输入写进待提交修改（`settle_edit`）。
/// 编辑中的设值（NULL/空/默认）与取消作用于编辑中的那一格，不在这里。
fn settles_edit(id: &str) -> bool {
    matches!(
        id,
        "commit"
            | "grid-preview"
            | "grid-insert"
            | "grid-clone-row"
            | "mark-delete"
            | "grid-refresh"
            | "grid-retry"
            | "grid-count"
            | "grid-page-next"
            | "grid-page-prev"
            | "grid-filter"
            | "grid-filter-toggle"
            | "grid-filter-new"
            | "grid-filter-apply"
            | "grid-filter-clear"
            | "grid-filter-value"
            | "grid-filter-exclude"
            | "grid-clear-conditions"
            | "grid-sort"
            | "grid-find-toggle"
            | "grid-jump-staged"
            | "grid-jump-problem"
            | "grid-record-toggle"
            | "grid-selection-null"
            | "grid-selection-set"
            | "grid-paste"
            | "grid-fk-jump"
            | "grid-fk-return"
    )
}

/// 哪些命令需要原值：它们的每一格都会先走同一条共享读取。
fn full_action(id: &str) -> Option<GridAction> {
    Some(match id {
        "grid-value-copy" => GridAction::CopyCell,
        "copy-region" | "grid-copy-with-header" => GridAction::CopyRegion,
        "copy-sql-value" => GridAction::CopySqlValues,
        "grid-copy-row" => GridAction::CopyRow,
        "grid-copy-column" => GridAction::CopyColumn,
        "grid-copy-where" => GridAction::WhereCell,
        "grid-copy-row-where" => GridAction::WhereRow,
        "grid-copy-column-where" => GridAction::WhereColumn,
        "edit-cell" => GridAction::Edit,
        "grid-filter-value" | "grid-filter-exclude" => GridAction::FilterValue,
        "grid-fk-jump" | "grid-fk-select" => GridAction::Reference,
        "grid-full-values" => GridAction::ExportValues,
        // 生成的 SELECT/UPDATE 用整行 WHERE，预览信封先读成原值。
        "grid-sql-select" | "grid-sql-update" => GridAction::WhereRow,
        // 复制为新行要拿到焦点行每一格的原值。
        "grid-clone-row" => GridAction::CopyRow,
        other if CopyFormat::from_command(other).is_some() => GridAction::CopyRegion,
        _ => return None,
    })
}

/// 写入任务交回结果的通道；任务没交回就结束时，写没写进去无从得知。
type CommitReceiver = tokio::sync::oneshot::Receiver<Result<crate::grid::commands::CommitDto, String>>;

impl GridPane {
    pub fn new(services: Arc<AppServices>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let table = cx.new(|cx| {
            TableState::new(SheetDelegate::default(), window, cx)
                .cell_selectable(true)
                // 整行选择由行号格自己处理（支持 Shift 连选与拖选），不用组件库那条没有任何说明的空白行头；
                // 组件库的行选择必须关掉，否则没有行头时再点一次已选中的格子会被升级成整行。
                .row_selectable(false)
                // 列头也能选：整列同样是一个 anchor/focus 矩形，高亮与复制、统计同源。
                .col_selectable(true)
                .col_resizable(true)
                .row_header(false)
        });
        // 表格事件与我们的会话状态互相回声，apply_table_event 只接受真正改变了目标的事件。
        let subscription = cx.subscribe(&table, |this, _, event: &TableEvent, cx| {
            this.apply_table_event(event);
            cx.notify();
        });
        let owner = cx.entity().downgrade();
        table.update(cx, |state, _| state.delegate_mut().owner = Some(owner));
        let edit_geometry = Rc::new(std::cell::Cell::new(EditGeometry::default()));
        table.update(cx, |state, _| state.delegate_mut().edit_geometry = edit_geometry.clone());
        let edit_input = cx.new(|cx| InputState::new(window, cx));
        table.update(cx, |state, _| state.delegate_mut().edit_input = Some(edit_input.clone()));
        // 记录面板复用同一套"Enter 提交、Esc 取消"：值是暂存到行上的字段，不经过弹窗。
        let record_input = cx.new(|cx| InputState::new(window, cx));
        let record_subscription = cx.subscribe(&record_input, |this, _, event: &InputEvent, cx| match event {
            InputEvent::PressEnter { .. } => {
                this.suppress_enter = Some(std::time::Instant::now());
                this.finish_record_edit(cx);
            }
            InputEvent::Change if this.record_error.take().is_some() => {
                cx.notify();
            }
            _ => {}
        });
        let record_search = cx.new(|cx| InputState::new(window, cx));
        let record_search_subscription = cx.subscribe(&record_search, |this, _, event: &InputEvent, cx| match event {
            InputEvent::PressEnter { .. } => {
                this.suppress_enter = Some(std::time::Instant::now());
                this.pick_searched_field(cx);
            }
            InputEvent::Change => cx.notify(),
            _ => {}
        });
        let grid_focus = cx.focus_handle().tab_stop(true);
        // 只在网格自己的 key context 里把 Tab 解释成「下一格」；走到首格/末格时再交还外壳。
        // 同一条绑定重复注册不会改变行为，多个网格共存也只有一种解释。
        cx.bind_keys([
            gpui_kit::KeyBinding::new("tab", GridNextCell, Some("Grid")),
            gpui_kit::KeyBinding::new("shift-tab", GridPrevCell, Some("Grid")),
            // R1：编辑中 ←/→ 只移动光标。输入框在文字开头按 ←、末尾按 → 时会把按键交还祖先，
            // 表格又把 ←/→ 绑成“上一列/下一列”；在编辑格这一层接住，光标停在原地，不会跳到别的单元格。
            gpui_kit::KeyBinding::new("left", GridEditStay, Some(GRID_EDIT_CONTEXT)),
            gpui_kit::KeyBinding::new("right", GridEditStay, Some(GRID_EDIT_CONTEXT)),
        ]);
        // 查找栏快捷键（R10）来自快捷键注册表；外壳启动时同样注册，这里保证单独使用网格时也生效。
        if let Some(find) = crate::app::keymap::shortcut("grid-find") {
            cx.bind_keys(crate::app::keymap::bindings_of(find, cfg!(target_os = "macos")));
        }
        // 只有 Enter 结束编辑。失焦可能来自我们自己的重绘或切换焦点，贸然取消会丢掉正在输入的值。
        // Shift+Enter 不提交：以当前输入打开展开多行编辑（R1 的快捷键入口，与编辑条上的按钮同一条路径）。
        let edit_subscription = cx.subscribe_in(&edit_input, window, |this, _, event: &InputEvent, window, cx| {
            // 日期时间格：边输入边重画面板，解析结果、选中的日期和时间段实时跟着变。
            if matches!(event, InputEvent::Change) && this.temporal_edit().is_some() {
                cx.notify();
            }
            if let InputEvent::PressEnter { shift, secondary } = event {
                this.suppress_enter = Some(std::time::Instant::now());
                if *shift && !*secondary && this.edit_target.as_ref().is_some_and(|target| target.cells.is_empty()) {
                    this.expand_edit_to_viewer(window, cx);
                } else {
                    this.finish_edit(cx);
                }
            }
        });
        Self {
            escape_to_host: false,
            session: SharedGrid::new(),
            services,
            table,
            locale: Locale::ZhCn,
            search_hint_locale: Locale::ZhCn,
            filter_hint_locale: Locale::ZhCn,
            scheduled: 0,
            search_text: String::new(),
            edit_input,
            edit_target: None,
            picker_cursor: Default::default(),
            time_inputs: Vec::new(),
            _time_subscriptions: Vec::new(),
            suppress_enter: None,
            prod_target: true,
            pending_edit: None,
            notice: String::new(),
            notice_tone: NoticeTone::Info,
            after_commit: None,
            grid_focus,
            refocus: false,
            loading_more: false,
            press: None,
            row_press: None,
            row_anchor: None,
            press_mode: PressMode::Plain,
            echo_cells: Vec::new(),
            visible_start: 0,
            table_resync: false,
            focus_inside: false,
            fetching: false,
            schema_cache: None,
            unlocked_sheets: std::collections::HashSet::new(),
            grid_contexts: std::collections::HashMap::new(),
            current_context_key: None,
            background: false,
            next_offset: 0,
            counting: None,
            count_sequence: 0,
            count_scope: None,
            pending_page: None,
            connect_request: None,
            filter_inputs: Vec::new(),
            filter_subscriptions: Vec::new(),
            column_picker: None,
            column_manager: None,
            picker_request: None,
            picker_anchors: Default::default(),
            sql_input: None,
            sql_subscription: None,
            sql_tab_subscription: None,
            sql_columns: Rc::new(RefCell::new(Vec::new())),
            filters_open: false,
            filters_collapsed: false,
            search: None,
            clear_search: false,
            pending_full: None,
            navigation: None,
            trail: Vec::new(),
            landing: None,
            menu_sink: None,
            menu_area: GridMenuArea::Cell,
            structure_sink: None,
            keyboard: KeyboardWatch::default(),
            tools_in_head: false,
            tools_place: ToolsPlace::Own,
            export_sink: None,
            pending_viewer: false,
            record_open: false,
            record_choice: None,
            record_auto: false,
            record_docked: None,
            record_sink: None,
            record_columns: Rc::new(Vec::new()),
            record_list: gpui_kit::ListState::new(0, gpui_kit::ListAlignment::Top, px(200.)),
            record_seen: None,
            record_reveal_waiting: false,
            record_reveal: None,
            record_expanded: Default::default(),
            record_reading: None,
            record_search,
            clear_record_search: false,
            record_search_locale: None,
            _record_search_subscription: record_search_subscription,
            side_width: RECORD_SIDE_DEFAULT,
            record_dragging: false,
            record_edit: None,
            record_input,
            pending_record: None,
            record_error: None,
            record_edit_deferred: None,
            _record_subscription: record_subscription,
            format_viewer: None,
            format_subscription: None,
            format_stamp: None,
            pending_fit: Vec::new(),
            manager_request: false,
            saved_layout: None,
            pending_batch: false,
            search_subscription: None,
            find_open: false,
            focus_find: false,
            edit_error: None,
            committing: false,
            commit_context: None,
            verify_refresh: false,
            prod_enter: false,
            preview_focus: cx.focus_handle(),
            discard_count: None,
            expand_focus: cx.focus_handle(),
            focus_preview: false,
            expand: None,
            pending_settle: false,
            edit_geometry,
            tools_width: Rc::default(),
            _subscription: subscription,
            _edit_subscription: edit_subscription,
        }
    }

    /// 外壳按环境标签告诉网格目标是不是生产库。
    pub fn set_prod_target(&mut self, prod: bool) {
        self.prod_target = prod;
    }

    fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = text.into();
        self.notice_tone = NoticeTone::Info;
    }

    fn set_error_notice(&mut self, text: impl Into<String>) {
        self.notice = text.into();
        self.notice_tone = if self.notice.is_empty() { NoticeTone::Info } else { NoticeTone::Error };
    }

    fn set_gate_notice(&mut self, gate: Gate) {
        let text = self.session.gate_text(gate);
        if matches!(gate, Gate::Readonly | Gate::Unlocated | Gate::Validation | Gate::Execution) && !text.is_empty() {
            self.set_error_notice(text);
        } else {
            self.set_notice(text);
        }
    }

    pub(crate) fn clear_notice(&mut self) {
        self.notice.clear();
        self.notice_tone = NoticeTone::Info;
    }

    fn scroll_focus_into_view(&self, cx: &mut Context<Self>) {
        if let Some((row, col)) = self.session.focus_cell() {
            let display = self.session.logical_to_display(col);
            let frozen = self.session.frozen_count();
            self.table.update(cx, |state, cx| {
                state.scroll_to_row(row, cx);
                if let Some(display) = display {
                    if display >= frozen {
                        state.scroll_to_col(display + 1, cx);
                        clear_vertical_scrollbar(state, display + 1);
                    }
                }
            });
        }
    }

    fn preview_hint_key(&self) -> &'static str {
        if self.session.outcome_unverified() {
            "grid.preview.unverifiedHint"
        } else if self.prod_target && self.prod_enter {
            "grid.preview.prodEnter"
        } else if self.prod_target {
            "grid.preview.prodHint"
        } else {
            "grid.preview.keysHint"
        }
    }

    /// 变更预览里按回车：非生产库直接确认写入；生产库只能点按确认，回车留在预览上并说明原因。
    fn preview_enter(&mut self, cx: &mut Context<Self>) {
        if self.committing || self.session.outcome_unverified() {
            return;
        }
        if self.prod_target {
            self.prod_enter = true;
            return;
        }
        self.confirm(cx);
    }

    pub fn set_locale(&mut self, locale: Locale) -> bool {
        let changed = self.locale != locale;
        self.locale = locale;
        self.session.locale = locale;
        changed
    }

    pub fn set_menu_sink(&mut self, sink: MenuSink) {
        self.menu_sink = Some(sink);
    }

    /// 切换到当前对象的表结构视图，由外壳注入。
    pub fn set_structure_sink(&mut self, sink: ActionSink) {
        self.structure_sink = Some(sink);
    }

    /// 表结构在结构页刚执行变更后：丢掉列结构缓存，切回表数据时重新读取最新列清单。
    pub fn invalidate_schema_cache(&mut self, target: &GridTarget) {
        if self.schema_cache.as_ref().is_some_and(|(cached, _, _)| {
            cached.connection_id == target.connection_id
                && cached.database == target.database
                && cached.schema == target.schema
                && cached.table == target.table
        }) {
            self.schema_cache = None;
        }
    }

    pub fn menu_sink(&self) -> Option<MenuSink> {
        self.menu_sink.clone()
    }

    /// 右键菜单要用的现场事实（按当前焦点格与会话状态现算）。
    pub fn menu_facts(&self) -> GridMenuFacts {
        let focus = self.session.focus_cell();
        let writable = self.session.writable();
        let (needs_full_viewer, cell_unresolved) = focus
            .map(|(row, column)| {
                let shown = self.session.show_cell(row, column, false);
                if shown.preview {
                    return (true, true);
                }
                if matches!(shown.kind, CellKind::Large | CellKind::Binary) {
                    return (true, false);
                }
                if shown.kind != CellKind::Text {
                    return (false, false);
                }
                let text = shown.body.as_str();
                let trimmed = text.trim();
                let looks_json = (trimmed.starts_with('{') && trimmed.ends_with('}'))
                    || (trimmed.starts_with('[') && trimmed.ends_with(']'));
                (text.contains('\n') || text.chars().count() > 48 || looks_json, false)
            })
            .unwrap_or((false, false));
        let unresolved = match self.menu_area {
            GridMenuArea::Cell => cell_unresolved,
            GridMenuArea::RowHeader => focus.is_some_and(|(row, _)| {
                (0..self.session.column_names().len()).any(|column| self.session.show_cell(row, column, false).preview)
            }),
        };
        GridMenuFacts {
            table: self.session.mode == GridMode::Table,
            writable,
            cell_dirty: focus.is_some_and(|(row, column)| self.session.cell_dirty_state(row, column) != session::CellDirty::Clean),
            row_dirty: focus.is_some_and(|(row, _)| row_is_dirty(&self.session, row)),
            foreign_key: self.session.has_reference(),
            conditions: !self.session.filters().is_empty() || self.session.sort_text().is_some(),
            area: self.menu_area,
            readonly_reason: if writable { String::new() } else { self.readonly_text() },
            has_selection: self.session.has_selection(),
            dirty: self.session.uncommitted(),
            unresolved,
            needs_full_viewer,
        }
    }

    /// 不可写时写入项的说明：会话给出的具体原因（视图、无主键、聚合……），没有时用通用的只读说明。
    /// 工具栏的只读原因、单元格菜单与右键菜单共用这一份。
    fn readonly_text(&self) -> String {
        let key = self.session.readonly_reason();
        if key.is_empty() { i18n::text(self.locale, "grid.status.readonly") } else { i18n::text(self.locale, key) }
    }

    /// 行头（行号列、行尾空白）右键：这一行不在选区里时整行选中，菜单作用于整行。
    pub(crate) fn select_row_for_menu(&mut self, row: usize, cx: &mut Context<Self>) {
        let last = self.session.column_names().len().saturating_sub(1);
        let covered = self.session.selection_bounds().is_some_and(|(top, left, bottom, right)| top <= row && row <= bottom && left == 0 && right >= last);
        if !covered {
            self.record_row_changed();
            self.session.select(row, 0, false);
            self.session.select(row, last, true);
            self.clear_notice();
            self.sync_table(cx);
        }
        cx.notify();
    }

    /// 记下这次右键的落点，再交给外壳弹出菜单。
    pub(crate) fn set_menu_area(&mut self, area: GridMenuArea) {
        self.menu_area = area;
    }

    /// 右键落在选区外的格子上：先选中它，菜单动作作用于用户指着的那一格；
    /// 落在已选区域里则保留整块选择，复制/删除作用于整块（桌面表格的通行做法）。
    pub(crate) fn select_for_menu(&mut self, row: usize, column: usize, cx: &mut Context<Self>) {
        if self.session.is_selected(row, column) && self.session.focus_cell().is_some() {
            return;
        }
        self.record_row_changed();
        self.session.select(row, column, false);
        self.clear_notice();
        self.sync_table(cx);
        cx.notify();
    }

    /// 大字段预览上限来自设置 preview_kb。上限一变，旧行列是按别的上限截断出来的，
    /// 查看面板和已读原值都不能继续用：表数据重读第一页，查询结果只能重新执行后生效。
    pub fn set_preview_kb(&mut self, kb: u64, cx: &mut Context<Self>) {
        let bytes = usize::try_from(kb.max(1).saturating_mul(1024)).unwrap_or(usize::MAX);
        if !self.session.set_preview_bytes(bytes) {
            return;
        }
        // 正在编辑的格子按旧上限显示：结束编辑并回到网格，读完的原值缓存也已经作废。
        self.abandon_edit();
        // 新的上限会把同样几行按另一套截断重读：记录面板这次暂存的文字属于旧显示。
        self.record_row_changed();
        self.pending_full = None;
        if self.session.mode == GridMode::Table && !self.session.target.connection_id.is_empty() {
            // 表数据可以重读：从第一页重新读取，行列与预览都按新上限解释。
            self.session.set_page_keep_identity(0, self.session.page_limit().max(1));
            self.fetch_current(true, cx);
        } else if self.session.loaded_len() > 0 {
            // 查询结果不能由网格重跑：保留行，但说明新上限要重新执行查询才生效。
            self.set_notice(i18n::text(self.locale, "grid.preview.reloadQuery"));
        }
        self.sync_table(cx);
        cx.notify();
    }

    /// TSV 里数据库 NULL 的显示文本来自设置；SQL 字面量不受影响。
    /// 空字符串画成弱化提示（true）还是留空（false）。值没变时不重绘。
    pub fn set_empty_hint(&mut self, hint: bool, cx: &mut Context<Self>) {
        if self.session.set_empty_hint(hint) {
            self.sync_table(cx);
            cx.notify();
        }
    }

    pub fn set_null_copy(&mut self, value: &str) {
        self.session.set_null_copy(crate::app::views::settings::null_display(value));
    }

    /// 页大小来自设置；改变后从第一页重读，翻页和查询结果沿用同一上限。
    pub fn set_page_limit(&mut self, limit: u64, cx: &mut Context<Self>) {
        let limit = limit.max(1);
        if self.session.page_limit() == limit {
            return;
        }
        self.session.set_page(0, limit);
        self.pending_page = None;
        // 页大小变了就是换一批行：记录面板的就地暂存不能跨过去。
        self.record_row_changed();
        if self.session.mode == GridMode::Table && !self.session.target.connection_id.is_empty() {
            self.fetch_current(true, cx);
        }
    }

    pub fn clear_sheet(&mut self, cx: &mut Context<Self>) {
        self.leave_sheet(cx);
        let locale = self.locale;
        let preview_bytes = self.session.preview_bytes();
        let null_copy = self.session.null_copy().to_owned();
        // 切到尚无结果的结果上下文前，先保存当前网格上下文，回到旧结果时仍能恢复。
        if let Some(key) = self.current_context_key.clone() {
            let snapshot = self.session.snapshot_context();
            self.grid_contexts.insert(key, snapshot);
        }
        self.fetching = false;
        self.current_context_key = None;
        self.schema_cache = None;
        self.next_offset = 0;
        self.counting = None;
        self.count_scope = None;
        self.pending_page = None;
        self.session = SharedGrid::new();
        self.session.locale = locale;
        self.session.set_preview_bytes(preview_bytes);
        self.session.set_null_copy(&null_copy);
        self.scheduled = 0;
        self.edit_target = None;
        self.pending_edit = None;
        self.picker_cursor = Default::default();
        self.sql_input = None;
        self.sql_subscription = None;
        self.sql_tab_subscription = None;
        self.column_picker = None;
        self.column_manager = None;
        self.record_row_changed();
        self.press = None;
        self.filter_input_reset();
        self.clear_notice();
        self.sync_table(cx);
    }

    /// 菜单/查看面板关闭后把键盘交回网格；下一帧绘制时真正聚焦。
    pub fn request_focus(&mut self) {
        self.refocus = true;
    }

    /// 宿主把键盘送进网格，并保证有一个看得见的当前格。没有行可以落脚时返回 false，不要焦点。
    pub fn land_focus(&mut self, cx: &mut Context<Self>) -> bool {
        if self.session.loaded_len() == 0 {
            return false;
        }
        if self.session.focus_cell().is_none() {
            self.select_for_menu(0, 0, cx);
        }
        self.request_focus();
        cx.notify();
        true
    }

    /// 表数据页的键盘校正，与查询页同一条规则：外壳每帧画完后调用，`drawn` 是焦点所在的控件这一帧有没有画出来。
    /// 详情、筛选条、改动栏或预览收起后没有落点时回到表格；没有行时停在网格容器上，Tab 从那里继续。
    pub fn keep_keyboard_on_screen(&mut self, drawn: bool, window: &mut Window, cx: &mut Context<Self>) {
        if drawn {
            self.keyboard.settled();
            return;
        }
        if self.keyboard.lost(window, cx).is_none() {
            return;
        }
        if self.session.preview_open() || self.discard_count.is_some() {
            window.focus(&self.preview_focus, cx);
        } else {
            // 只还键盘，不替用户选中哪一格：选区、筛选与排序保持原样。
            window.focus(&self.grid_focus, cx);
        }
        cx.notify();
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.grid_focus.clone()
    }

    /// 测试用：会话里的焦点格。
    #[cfg(test)]
    pub fn focus_cell(&self) -> Option<(usize, usize)> {
        self.session.focus_cell()
    }

    /// 测试用：完整值查看面板是否开着。
    #[cfg(test)]
    pub fn viewer_open(&self) -> bool {
        self.session.viewer().is_some()
    }

    /// 宿主要不要接手“无事可做”的 Esc。开着时 Esc 不清选区，直接冒泡给宿主。
    pub fn set_escape_to_host(&mut self, on: bool) {
        self.escape_to_host = on;
    }

    /// 正在原位编辑一格：Esc 属于这一格（取消编辑），外层不拿它做别的事。
    pub fn editing(&self) -> bool {
        self.edit_target.is_some()
    }

    #[cfg(test)]
    pub fn edit_value(&self, cx: &App) -> String {
        self.edit_input.read(cx).value().to_string()
    }

    pub fn uncommitted(&self) -> bool {
        self.session.uncommitted()
    }

    /// 提交或回滚事务之后：同连接的表数据重读；未应用的本地草稿原样保留并说明，
    /// 不把草稿描述成数据库变更（R4、R5）。
    pub fn transaction_settled(&mut self, connection_id: &str, cx: &mut Context<Self>) {
        if self.session.target.connection_id != connection_id {
            return;
        }
        if self.session.uncommitted() {
            self.notice = i18n::text(self.locale, "grid.tx.draftsKept").to_owned();
            cx.notify();
            return;
        }
        if self.session.mode == GridMode::Table && self.live_target() {
            self.fetch_current(true, cx);
        }
        cx.notify();
    }

    /// 首屏或替换读取仍在进行；旧快照不能当成本表的数据源。
    pub fn fetching(&self) -> bool {
        self.fetching
    }

    pub fn writable(&self) -> bool {
        self.session.writable()
    }

    pub fn cell(&self, row: usize, column: usize) -> String {
        self.session.cell_label(row, column)
    }

    pub fn rendered_len(&self) -> usize {
        self.session.rendered_len()
    }

    pub fn loaded_len(&self) -> usize {
        self.session.loaded_len()
    }

    pub fn full_count(&self) -> Option<i64> {
        self.session.full_count()
    }

    pub fn banner(&self) -> String {
        self.session.banner()
    }

    pub fn preview_open(&self) -> bool {
        self.session.preview_open()
    }

    /// 变更预览在等用户确认写入；已经确认、正在写入时不算。
    pub fn awaiting_commit_confirmation(&self) -> bool {
        self.session.preview_open() && !self.committing
    }

    /// 表格上盖着弹层（变更预览或单元格展开编辑）：画在别处的同一组工具也要挡住。
    pub fn covered(&self) -> bool {
        self.session.preview_open() || self.expand.is_some() || self.discard_count.is_some()
    }

    pub fn preview_text(&self) -> String {
        self.session.preview_sql().join("\n")
    }

    pub fn with_session<R>(&mut self, body: impl FnOnce(&mut SharedGrid) -> R) -> R {
        body(&mut self.session)
    }

    /// 当前网格绑定的目标（展示字段随连接清单刷新）。
    pub fn session_target(&self) -> GridTarget {
        self.session.target.clone()
    }

    /// 当前网格是否已经绑定到同一对象（按连接/库/模式/表/引擎身份比较，不比较展示名与环境）。
    pub fn bound_to(&self, target: &GridTarget) -> bool {
        !self.session.target.connection_id.is_empty()
            && self.session.mode == GridMode::Table
            && self.session.target.connection_id == target.connection_id
            && self.session.target.database == target.database
            && self.session.target.schema == target.schema
            && self.session.target.table == target.table
            && self.session.target.engine == target.engine
    }

    /// 同一对象的展示字段刷新（连接改名/环境标签变化）：不重绑、不重读、不丢暂存。
    pub fn refresh_target_display(&mut self, target: &GridTarget) -> bool {
        let mut changed = false;
        if !target.connection_name.is_empty() && self.session.target.connection_name != target.connection_name {
            self.session.target.connection_name = target.connection_name.clone();
            changed = true;
        }
        if self.session.target.environment != target.environment {
            self.session.target.environment = target.environment.clone();
            changed = true;
        }
        changed
    }

    pub fn exchange_metadata(&self) -> (Option<TableRef>, Vec<String>, bool) { self.session.exchange_metadata() }

    /// 交换/导出看到的那份已应用条件：与分页请求、计数取同一个函数，不再各算一套。
    /// 查询结果没有服务器条件（网格只在已读取行上本地筛选），全表导出也不可用，
    /// 因此不能把本地草稿当成要下发给服务器的筛选条件。
    pub fn exchange_condition(&self) -> crate::app::views::export::ExchangeCondition {
        if self.session.mode != GridMode::Table {
            return crate::app::views::export::ExchangeCondition::default();
        }
        let (filters, expression) = self.session.applied_condition().unwrap_or_default();
        crate::app::views::export::ExchangeCondition {
            filters,
            search: self.session.server_search(),
            expression,
        }
    }

    pub fn exchange_stamp(&self) -> (GridTarget, (u64, usize, u64, bool), bool) {
        (self.session.target.clone(), self.session.exchange_stamp(), self.fetching)
    }

    #[allow(clippy::type_complexity)]
    pub fn exchange_sheet(&self) -> (Option<TableRef>, Vec<String>, Vec<Vec<Option<String>>>, bool) {
        self.session.exchange_sheet()
    }

    /// 交换/导出看到的这些行是按哪个预览上限读出来的；导出前的信封检查用它，不用设置里的新值。
    pub fn sheet_preview_bytes(&self) -> usize {
        self.session.sheet_preview_bytes()
    }

    /// 查询结果进网格。截断与完整行数由查询页给出：网格据此区分"已到末尾"与
    /// "这个结果不能由网格继续"，不会把被截断的结果说成已读完。
    pub fn show_query_typed(&mut self, target: GridTarget, sheet: QuerySheet, column_types: Vec<String>, cx: &mut Context<Self>) {
        self.leave_sheet(cx);
        self.current_context_key = None;
        self.counting = None;
        self.count_scope = None;
        self.session.target = target;
        self.apply_connection_read_only();
        self.session.locale = self.locale;
        self.edit_target = None;
        self.pending_edit = None;
        self.record_row_changed();
        self.press = None;
        self.pending_page = None;
        let QuerySheet { sql, columns, rows, truncated, full_count } = sheet;
        let key = unlock_key(&self.session.target, &sql);
        // 查询结果默认只读（R17）。唯一键仍在后台读一次：行定位后外键导航与完整值读取照常可用，
        // 写入要等用户点“解锁编辑”。同一条语句在本面板里解锁过（切结果页签再切回）则保持解锁。
        let token = self.session.show_query_sheet_typed(&sql, columns, column_types, rows, truncated, full_count);
        self.edit_error = None;
        self.scheduled = 0;
        if self.unlocked_sheets.contains(&key) {
            let live = self.live_target();
            let _ = self.session.begin_unlock(live);
        }
        self.sync_table(cx);
        self.schedule_locate(token, cx);
    }

    /// 抓取当前网格的完整编辑上下文（选择/滚动/筛选/排序/列状态/暂存/问题）。
    pub fn snapshot_context(&self) -> session::GridContextSnapshot {
        self.session.snapshot_context()
    }

    /// 把一份上下文快照恢复到当前网格；目标/语句/列或数据不匹配时拒绝并保持原状。
    pub fn restore_context(&mut self, snapshot: &session::GridContextSnapshot, cx: &mut Context<Self>) -> bool {
        if !self.session.restore_context(snapshot) {
            return false;
        }
        self.counting = None;
        self.count_scope = None;
        self.pending_page = None;
        self.clear_notice();
        self.sync_table(cx);
        cx.notify();
        true
    }

    pub fn set_background(&mut self, background: bool) {
        self.background = background;
    }

    /// 按结果上下文键保存当前网格上下文；返回是否确实保存了内容。
    pub fn store_context(&mut self, key: &str) -> bool {
        if key.is_empty() {
            return false;
        }
        let snapshot = self.session.snapshot_context();
        self.grid_contexts.insert(key.to_owned(), snapshot);
        self.current_context_key = Some(key.to_owned());
        true
    }

    /// 当前装载结果对应的上下文键（未通过结果上下文装载时为 None）。
    pub fn current_context_key(&self) -> Option<&str> {
        self.current_context_key.as_deref()
    }

    /// 当前保存的快照中包含未提交暂存的上下文键。
    pub fn uncommitted_context_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self
            .grid_contexts
            .iter()
            .filter(|(_, snapshot)| snapshot.has_uncommitted())
            .map(|(key, _)| key.clone())
            .collect();
        keys.sort();
        keys
    }

    /// 指定前缀下的上下文里是否有未提交暂存。
    pub fn context_uncommitted_with_prefix(&self, prefix: &str) -> bool {
        self.grid_contexts.iter().any(|(key, snapshot)| key.starts_with(prefix) && snapshot.has_uncommitted())
    }

    /// 切到一个查询结果上下文：先保存当前上下文，再装载目标结果，最后恢复目标快照。
    /// 目标快照与装载出来的结果不匹配时丢弃该快照（过期清理），保持新结果默认状态。
    pub fn activate_result_context(
        &mut self,
        key: &str,
        target: GridTarget,
        sheet: QuerySheet,
        column_types: Vec<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.leave_sheet(cx);
        if let Some(previous) = self.current_context_key.clone().filter(|previous| !previous.is_empty()) {
            let snapshot = self.session.snapshot_context();
            self.grid_contexts.insert(previous, snapshot);
        }
        self.show_query_typed(target, sheet, column_types, cx);
        self.current_context_key = Some(key.to_owned());
        let Some(snapshot) = self.grid_contexts.get(key).cloned() else {
            return false;
        };
        if self.session.restore_context(&snapshot) {
            self.counting = None;
            self.count_scope = None;
            self.pending_page = None;
            self.sync_table(cx);
            cx.notify();
            true
        } else {
            self.grid_contexts.remove(key);
            false
        }
    }

    /// 取出一个查询标签名下的全部结果上下文（选择、筛选、列布局、未提交修改）与已解锁的结果，交给另一张网格。
    pub(crate) fn detach_contexts(&mut self, prefix: &str) -> DetachedContexts {
        if let Some(key) = self.current_context_key.clone().filter(|key| key.starts_with(prefix)) {
            self.store_context(&key);
            self.current_context_key = None;
        }
        let keys: Vec<String> = self.grid_contexts.keys().filter(|key| key.starts_with(prefix)).cloned().collect();
        let contexts = keys.into_iter().filter_map(|key| self.grid_contexts.remove(&key).map(|snapshot| (key, snapshot))).collect();
        DetachedContexts { contexts, unlocked: self.unlocked_sheets.clone() }
    }

    pub(crate) fn attach_contexts(&mut self, detached: DetachedContexts) {
        self.grid_contexts.extend(detached.contexts);
        self.unlocked_sheets.extend(detached.unlocked);
    }

    /// 丢弃一个结果上下文的快照（新批次清理当前批次、取消固定或关闭页签时调用）。
    pub fn forget_context(&mut self, key: &str) -> bool {
        if self.current_context_key.as_deref() == Some(key) {
            self.current_context_key = None;
        }
        self.grid_contexts.remove(key).is_some()
    }

    /// 丢弃匹配前缀的全部快照（页签关闭时清理该页签名下所有当前批次快照）。
    pub fn forget_contexts_with_prefix(&mut self, prefix: &str) -> usize {
        let before = self.grid_contexts.len();
        self.grid_contexts.retain(|key, _| !key.starts_with(prefix));
        if self.current_context_key.as_deref().is_some_and(|key| key.starts_with(prefix)) {
            self.current_context_key = None;
        }
        before - self.grid_contexts.len()
    }

    pub fn context_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.grid_contexts.keys().cloned().collect();
        keys.sort();
        keys
    }

    /// 当前结果上下文是否还有未提交暂存（用于关闭守卫与查询页签未提交标记）。
    pub fn context_uncommitted(&self) -> bool {
        self.grid_contexts.values().any(session::GridContextSnapshot::has_uncommitted)
    }

    /// “解锁编辑”：对这份结果自己的语句（去注释）证明单表并读主键；通过后可编辑，不通过把原因留在标签旁。
    pub fn unlock(&mut self, cx: &mut Context<Self>) {
        let live = self.live_target();
        match self.session.begin_unlock(live) {
            Ok(_) => {
                self.clear_notice();
                if self.session.complete_unlock() {
                    // 后台已经读到唯一键：直接打开编辑。
                    self.remember_unlock();
                    self.sync_table(cx);
                } else {
                    // 后台读取还在路上就等它（schedule_locate 会跳过）；失败过的已经清了代次，这里重新发一次。
                    let token = self.session.token;
                    self.schedule_locate(token, cx);
                }
            }
            Err(reason) => self.set_error_notice(i18n::text(self.locale, reason)),
        }
        cx.notify();
    }

    /// 这份查询结果已经解锁：记下它的语句与目标，切页签重新显示时不再锁回去。
    fn remember_unlock(&mut self) {
        let key = unlock_key(&self.session.target, self.session.sql_text());
        self.unlocked_sheets.insert(key);
    }

    /// 查找栏展开前先结束正在进行的单元格编辑：输入按 Enter 的语义提交，
    /// 否则焦点在查找框里时 Esc 会被当成“取消编辑”。输入不合法时编辑框留着并说明原因。
    fn settle_edit_for_find(&mut self, cx: &mut Context<Self>) {
        let _ = self.settle_edit(cx);
    }

    /// 离开单元格编辑的唯一出口：展开编辑、预览并提交、单击别的格子、打开查找/筛选、翻页/刷新、
    /// 工具栏操作都先把输入按 Enter 的语义写进待提交修改；只有 Esc 才放弃输入。
    /// 选区设值没按 Enter 不算数，直接收起。输入不合法时编辑框留着并说明原因，返回 false，调用方停手。
    pub(crate) fn settle_edit(&mut self, cx: &mut Context<Self>) -> bool {
        match self.edit_target.as_ref() {
            None => true,
            Some(target) if !target.cells.is_empty() => {
                self.abandon_edit();
                true
            }
            Some(_) => {
                self.finish_edit(cx);
                if let Some(error) = self.edit_error.clone().filter(|_| self.edit_target.is_some()) {
                    self.set_error_notice(error);
                    return false;
                }
                self.edit_target.is_none()
            }
        }
    }

    /// 打开查找栏并把焦点交给输入框；再按一次（栏已展开且焦点在里面）收起。
    pub fn toggle_find(&mut self, cx: &mut Context<Self>) {
        if !self.find_open {
            self.settle_edit_for_find(cx);
        }
        self.find_open = !self.find_open;
        if self.find_open {
            self.focus_find = true;
        } else {
            self.refocus = true;
        }
        self.sync_table(cx);
        cx.notify();
    }

    pub fn open_find(&mut self, cx: &mut Context<Self>) {
        self.settle_edit_for_find(cx);
        self.find_open = true;
        self.focus_find = true;
        self.sync_table(cx);
        cx.notify();
    }

    /// Esc 收起查找栏：高亮随之清除，滚动位置与选择不动；关键字留在输入框里，再次打开继续用。
    /// 整表筛选（服务器范围）不受影响，仍以筛选标签显示在工具条上。
    pub fn close_find(&mut self, cx: &mut Context<Self>) {
        self.find_open = false;
        self.refocus = true;
        self.sync_table(cx);
        cx.notify();
    }

    /// 打字时把当前命中滚进视野，但不改选择：键盘焦点还在查找框里。
    fn scroll_find_into_view(&mut self, cx: &mut Context<Self>) {
        self.sync_table(cx);
        if let Some((row, column)) = self.session.find_current_cell() {
            let display = self.session.logical_to_display(column);
            let frozen = self.session.frozen_count();
            self.table.update(cx, |state, cx| {
                state.scroll_to_row(row, cx);
                if let Some(display) = display.filter(|display| *display >= frozen) {
                    state.scroll_to_col(display + 1, cx);
                }
            });
        }
    }

    pub fn find_open(&self) -> bool {
        self.find_open
    }

    fn has_sql_filter(&self) -> bool {
        !self.session.applied_sql().trim().is_empty() || !self.session.filter_sql().trim().is_empty()
    }

    /// 正在生效的查找/筛选条件数：关键字算一条，每条可视化筛选或 SQL 筛选各算一条。
    pub fn active_conditions(&self) -> usize {
        let filters = if self.session.applied_source() == session::FilterSource::Sql && self.has_sql_filter() {
            1
        } else {
            self.session.filters().len().max(usize::from(self.has_sql_filter()))
        };
        // 已读取范围的查找只高亮，不算条件；整表筛选（服务器范围的关键字）才算。
        let server_search = self.session.find_scope() == FindScope::Server && !self.session.find_text().trim().is_empty();
        usize::from(server_search) + filters
    }

    /// 写入失败的说明正显示在打开的预览里。
    pub fn commit_failure_in_preview(&self) -> bool {
        self.session.preview_open() && self.session.commit_error().is_some()
    }

    /// 查找按钮上的徽标：只有整表关键字（服务器范围）会改变显示的行；筛选条件在筛选按钮上说明。
    pub fn find_badge_count(&self) -> usize {
        usize::from(self.session.find_scope() == FindScope::Server && !self.session.find_text().trim().is_empty())
    }

    pub fn show_query(&mut self, target: GridTarget, sheet: QuerySheet, cx: &mut Context<Self>) {
        self.show_query_typed(target, sheet, Vec::new(), cx);
    }

    pub fn open_table(&mut self, target: GridTarget, limit: u64, cx: &mut Context<Self>) {
        self.prepare_table(target, limit, cx);
        self.fetch_current(true, cx);
    }

    /// open_table 的同步部分：换目标、换页、复位视图；读取由调用方发起。
    fn prepare_table(&mut self, target: GridTarget, limit: u64, cx: &mut Context<Self>) {
        self.leave_sheet(cx);
        // 换表前先记下当前表的列布局：拖宽、自适应等只改了列宽的变化可能还没经过 sync_table。
        self.persist_column_layout();
        self.session.mode = GridMode::Table;
        let switched = self.session.switch_target(target);
        self.apply_connection_read_only();
        self.session.locale = self.locale;
        self.session.set_page(0, limit);
        self.landing = None;
        if switched {
            self.trail.clear();
            self.restore_column_layout();
            // 所有表标签共用这一个网格：换了表要从左上角开始，不能沿用上一张表的滚动位置。
            self.session.reset_page_view();
            self.reset_table_scroll(cx);
        }
        self.edit_target = None;
        self.pending_edit = None;
        self.record_row_changed();
        self.press = None;
        self.pending_page = None;
        self.search_text.clear();
        self.clear_search = true;
    }

    /// R1：目标换了之后按 AppServices 的同步快照设置这条连接的只读状态（换目标时无条件套用）。
    /// 只读连接上网格不暂存也不提交修改，只读标识的来源是连接本身；写入仍由应用层守卫再拦一道。
    /// 快照里没有这条连接时按可写显示（是否真的能写由应用层守卫判定）。
    fn apply_connection_read_only(&mut self) {
        let read_only = self.services.cached_read_only(&self.session.target.connection_id).unwrap_or(false);
        self.session.set_connection_read_only(read_only);
    }

    /// R1：连接配置变了之后（保存、导入覆盖、删除）同步这份已打开网格的只读状态。
    /// 状态真的变了才动：变成只读时立即拒绝新的暂存并显示「连接为只读」（已暂存的编辑保留），
    /// 变回可写时恢复可暂存。外壳每帧调用一次，所以打开着的页签不会停在旧配置上。
    pub fn sync_connection_read_only(&mut self, cx: &mut Context<Self>) {
        let read_only = self.services.cached_read_only(&self.session.target.connection_id).unwrap_or(false);
        if read_only == self.session.connection_read_only() {
            return;
        }
        self.session.set_connection_read_only(read_only);
        self.sync_table(cx);
        cx.notify();
    }

    /// 表格控件自己的滚动句柄回到左上角（会话里的 scroll 只管可见行计算）。
    fn reset_table_scroll(&mut self, cx: &mut Context<Self>) {
        self.table.update(cx, |state, cx| {
            // 直接改偏移而不是 scroll_to_item：延迟滚动在列表还没有行（新表读取中）的那一帧会被取走丢弃，
            // 之后新行到了，旧偏移被夹到最大值，新表就停在底部。
            let vertical = state.vertical_scroll_handle.0.borrow().base_handle.clone();
            let mut top = vertical.offset();
            top.y = Pixels::ZERO;
            vertical.set_offset(top);
            state.vertical_scroll_handle.0.borrow_mut().deferred_scroll_to_item = None;
            let mut offset = state.horizontal_scroll_handle.offset();
            offset.x = Pixels::ZERO;
            state.horizontal_scroll_handle.set_offset(offset);
            cx.notify();
        });
    }

    #[cfg(test)]
    pub fn table_scroll_offset(&self, cx: &App) -> gpui_kit::Point<gpui_kit::Pixels> {
        let state = self.table.read(cx);
        gpui_kit::point(state.vertical_scroll_handle.0.borrow().base_handle.offset().y, state.horizontal_scroll_handle.offset().x)
    }

    /// 外壳取走“先连接再重读”的请求；只消费一次。
    pub fn take_connect_request(&mut self) -> Option<String> {
        self.connect_request.take()
    }

    /// 连接刚打开：这张表此前因连接未打开而读取失败、又还没有任何行时，按当前条件重读一次。
    /// 恢复会话时标签先于连接出现，用户不必再手动点重试。
    pub fn retry_after_connect(&mut self, connection_id: &str, cx: &mut Context<Self>) -> bool {
        let waiting = self.session.mode == GridMode::Table
            && self.session.target.connection_id == connection_id
            && self.session.read_failure().is_some()
            && self.session.source_len() == 0
            && !self.fetching;
        if waiting {
            self.fetch_current(true, cx);
        }
        waiting
    }

    pub fn command(&mut self, id: &str, cx: &mut Context<Self>) -> Option<String> {
        if self.discard_count.is_some() {
            return None;
        }
        // 右键菜单里针对“这一列”的动作（排序、筛选为空…）：作用于焦点格所在列。
        if let Some(column_command) = id.strip_prefix("grid-column:") {
            if let Some((_, column)) = self.session.focus_cell() {
                self.column_command(column, column_command, cx);
            }
            return None;
        }
        // 离开编辑的动作先把输入写进待提交修改；输入不合法就停在编辑框上，动作不执行。
        if settles_edit(id) && !self.settle_edit(cx) {
            cx.notify();
            return None;
        }
        // 先对齐连接状态：连接在整表筛选期间丢失时，这个命令里的查找/翻页都按已读取行处理。
        self.sync_find_scope();
        // 需要原值的动作先读同一定位结果；没读到就不执行，绝不用预览信封顶替。
        if let Some(action) = full_action(id) {
            if !self.prepare_full(action, id, cx) {
                cx.notify();
                return None;
            }
        }
        // 外键跳转的目标先记下来，网格自己的状态更新完再交给外壳打开工作项。
        let mut navigation: Option<GridNavigation> = None;
        let copied = match id {
            "grid-count" => { self.count_rows(cx); None }
            // 读取失败后按当前条件重读同一窗口；查询结果不重新执行语句，只把原因继续留在屏幕上。
            "grid-retry" => {
                if self.session.mode == GridMode::Table && !self.fetching {
                    if !self.live_target() && !self.session.target.connection_id.is_empty() {
                        // 连接没打开时重读只会再失败一次：先连接，连上后由外壳触发重读。
                        self.connect_request = Some(self.session.target.connection_id.clone());
                        self.set_notice(i18n::text(self.locale, "ui.conn.connecting"));
                    } else {
                        self.refresh(cx);
                    }
                }
                None
            }
            "edit-cell" => {
                self.select_first_if_needed();
                self.request_edit(false);
                None
            }
            "cancel-edit" => {
                self.cancel_edit();
                None
            }
            // 选区设值的编辑栏里点 NULL：整批设为数据库 NULL，而不是只改焦点格。
            "grid-set-null" if self.edit_target.as_ref().is_some_and(|target| !target.cells.is_empty()) => {
                let cells = self.edit_target.take().map(|target| target.cells).unwrap_or_default();
                let result = self.session.stage_batch(cells.into_iter().map(|(row_id, column)| (row_id, column, None)).collect());
                self.report_batch(result);
                self.abandon_edit();
                None
            }
            // 显式 NULL / 空字符串 / 恢复默认（R7、R20）：正在编辑时作用于编辑中的那一格并结束编辑，
            // 否则作用于焦点格。三者是不同的值，绝不互相转换。
            "grid-set-null" | "grid-set-empty" => {
                let value = if id == "grid-set-empty" { Some(String::new()) } else { None };
                if let Some((row_id, column)) = self.value_target() {
                    let gate = self.session.stage_text_by_id(&row_id, column, value);
                    self.set_gate_notice(gate);
                    if gate == Gate::Validation {
                        self.set_error_notice(self.session.overlay_message_by_id(&row_id, column));
                    }
                    self.edit_error = None;
                    self.abandon_edit();
                }
                None
            }
            "grid-set-default" => {
                if let Some((row_id, column)) = self.value_target() {
                    match self.session.stage_default_by_id(&row_id, column) {
                        Ok(gate) => self.set_gate_notice(gate),
                        Err(key) => self.set_error_notice(i18n::text(self.locale, key)),
                    }
                    self.edit_error = None;
                    self.abandon_edit();
                }
                None
            }
            "grid-unlock" => {
                self.unlock(cx);
                None
            }
            "grid-find-toggle" => {
                self.toggle_find(cx);
                None
            }
            "grid-find-close" => {
                self.close_find(cx);
                None
            }
            "commit" => {
                // 工作台 commit 只打开预览。写库只来自预览对话框的 confirm。
                let _ = self.preview(cx);
                None
            }
            "grid-jump-problem" => {
                if let Some((row, column)) = self.session.next_problem_cell() {
                    self.record_row_changed();
                    self.session.select(row, column, false);
                    if let Some(problem) = self.session.cell_issue(row, Some(column)) {
                        self.set_error_notice(problem);
                    }
                    self.scroll_focus_into_view(cx);
                }
                None
            }
            "mark-delete" => {
                if let Some((row, _)) = self.session.focus_cell() {
                    let gate = self.session.stage_delete(row);
                    self.set_gate_notice(gate);
                }
                None
            }
            "copy-region" => {
                if self.session.focus_cell().is_none() {
                    self.session.select_all_loaded();
                }
                // 单格复制值本身；多格复制不含表头的 TSV（R1），粘贴回表格时第一行就是数据。
                Some(self.session.copy_text())
            }
            "grid-copy-with-header" => {
                if self.session.focus_cell().is_none() {
                    self.session.select_all_loaded();
                }
                Some(self.session.copy_text_with_header())
            }
            "copy-sql-value" => {
                if self.session.focus_cell().is_none() {
                    self.session.select_all_loaded();
                }
                Some(self.session.sql_values())
            }
            "grid-copy-row" => {
                if self.session.focus_cell().is_none() {
                    self.session.select(0, 0, false);
                }
                Some(self.session.copy_row())
            }
            "grid-copy-column" => {
                if self.session.focus_cell().is_none() {
                    self.session.select(0, 0, false);
                }
                Some(self.session.copy_column())
            }
            "grid-copy-where" | "grid-copy-row-where" | "grid-copy-column-where" => {
                self.select_first_if_needed();
                let scope = match id {
                    "grid-copy-row-where" => CopyScope::Row,
                    "grid-copy-column-where" => CopyScope::Column,
                    _ => CopyScope::Cell,
                };
                // 没有可复制的条件时保留剪贴板原内容，不写一个空字符串覆盖它。
                let text = self.session.copy_where(scope);
                (!text.is_empty()).then_some(text)
            }
            // 按值筛选/排除立即生效：表数据页按条件重新读取整表，而不是只在已读取的一页里过滤。
            "grid-filter-value" | "grid-filter-exclude" => {
                if id == "grid-filter-value" {
                    self.session.filter_focused_value();
                } else {
                    self.session.filter_focused_value_excluded();
                }
                let _ = self.apply_filters(cx);
                None
            }
            // 清除筛选与排序：一次回到表的原始顺序与全部行。查找文本保留，只是不再作为整表筛选。
            "grid-clear-conditions" => {
                self.session.clear_filters();
                self.session.clear_sort();
                self.filter_input_reset();
                self.reload_after_condition_change(cx);
                None
            }
            "grid-refresh" => {
                if self.session.mode == GridMode::Table && !self.fetching && !self.committing {
                    self.refresh(cx);
                }
                None
            }
            // 用户已经在数据库里核对过上一次未知的写入：解除锁定，预览按现有修改重新打开。
            "grid-outcome-verified" => {
                if self.session.mark_verified() {
                    self.set_notice(i18n::text(self.locale, "grid.commit.verified"));
                    if self.session.preview_open() {
                        self.focus_preview = true;
                    }
                }
                None
            }
            "select-all-cells" => {
                self.session.select_all_loaded();
                None
            }
            "grid-undo" => {
                let _ = self.session.undo_last_stage();
                self.clear_notice();
                None
            }
            "grid-search" => {
                // 查找只高亮已读取的行并定位到第一处，不改行集合、不动选择（R4）；
                // 服务器范围是整表筛选，才把关键字下发并重读。
                let text = self.search_text.clone();
                self.session.set_search(&text);
                if self.session.mode == GridMode::Table && self.session.find_scope() == FindScope::Server {
                    self.record_row_changed();
                    self.session.set_page_keep_identity(0, self.session.page_limit().max(1));
                    self.fetch_current(true, cx);
                } else {
                    self.scroll_find_into_view(cx);
                }
                None
            }
            "grid-find-next" | "grid-find-prev" => {
                if let Some((row, column)) = self.session.find_step(id == "grid-find-next") {
                    self.record_row_changed();
                    self.clear_notice();
                    self.session.select(row, column, false);
                    self.scroll_focus_into_view(cx);
                    self.sync_table(cx);
                }
                // 键盘留在查找框里：连续 Enter / ↓ 一处处往下走。
                if self.find_open {
                    self.focus_find = true;
                }
                None
            }
            "grid-find-scope" => {
                self.toggle_find_scope(cx);
                None
            }
            "grid-sort" => {
                // 任意列都能排序：工具栏作用于当前列，升序 → 降序 → 取消。
                let _ = self.cycle_sort_here(cx);
                None
            }
            "grid-filter" => {
                self.filters_open = true;
                self.filters_collapsed = false;
                let _ = self.add_filter_here(cx);
                None
            }
            "grid-filter-toggle" => {
                if self.filters_shown() {
                    // 折叠筛选栏但保留已生效或草稿条件。
                    self.filters_open = false;
                    self.filters_collapsed = true;
                    self.refocus = true;
                } else {
                    self.filters_collapsed = false;
                    self.filters_open = true;
                    if self.session.filters().is_empty() && self.session.filter_sql().trim().is_empty() {
                        self.new_filter(cx);
                    }
                }
                None
            }
            "grid-filter-new" => {
                // 展开并追加一条以当前列开头的条件。
                self.filters_open = true;
                self.filters_collapsed = false;
                self.new_filter(cx);
                None
            }
            "grid-filter-apply" => {
                let _ = self.apply_filters(cx);
                None
            }
            "grid-filter-clear" => {
                self.clear_filter_panel(cx);
                None
            }
            "grid-page-next" | "grid-page-prev" => {
                // 查询结果没有"下一页"：网格不重新执行语句，多语句和写语句更不能。
                let forward = id == "grid-page-next";
                if self.session.mode != GridMode::Table {
                    self.set_notice(self.session.state_text(false));
                } else if !self.session.can_page(forward) {
                    // 第一页已经没有上一页，读到末尾就没有下一页；这里不假装成功，也不改偏移。
                    self.set_notice(i18n::text(self.locale, if forward { "grid.state.noMorePages" } else { "grid.state.firstPage" }));
                } else if self.fetching || self.loading_more {
                    // 上一次翻页还在路上：重复点击不能叠加请求，也不能提前换页。
                    self.set_notice(i18n::text(self.locale, "grid.state.loading"));
                } else {
                    // 编辑中的输入已在命令入口写进待提交修改（翻页后由 retained 行保留）。
                    // 记录面板的就地暂存同样属于这一页的行，翻页后一律作废。
                    self.record_row_changed();
                    let limit = self.session.page_limit().max(1);
                    let offset = if forward {
                        self.session.page_offset().saturating_add(limit)
                    } else {
                        self.session.page_offset().saturating_sub(limit)
                    };
                    // 偏移留到结果读回来才改：失败时旧页、选择、滚动和暂存都还在，重试还是这一页。
                    self.pending_page = Some(offset);
                    self.session.clear_read_failure();
                    self.fetch_at(offset, true, cx);
                }
                None
            }
            "grid-insert" => {
                let gate = self.session.stage_insert();
                self.set_gate_notice(gate);
                // R2：新行插在选中行下方（或顶部），焦点已落在第一个可编辑列：滚到那一格并直接进入编辑。
                if gate == Gate::Writable {
                    self.record_row_changed();
                    self.request_edit(false);
                    self.scroll_focus_into_view(cx);
                }
                None
            }
            "grid-preview" => {
                let _ = self.preview(cx);
                None
            }
            // 查看完整值：先显示预览，再按定位读原值；普通选择与键盘移动不会打开它。
            "grid-value-open" => {
                self.select_first_if_needed();
                if let Some((row, column)) = self.session.focus_cell() {
                    self.session.open_value(row, column);
                    let reads = self.session.begin_full_cells(&[(row, column)]);
                    self.start_full_reads(reads, None, cx);
                    self.clear_notice();
                    self.refocus = true;
                }
                None
            }
            "grid-value-close" => {
                self.session.close_value();
                self.refocus = true;
                None
            }
            "grid-value-retry" => {
                if let Some((row, column)) = self.session.viewer_cell() {
                    self.session.open_value(row, column);
                    let reads = self.session.begin_full_cells(&[(row, column)]);
                    self.start_full_reads(reads, None, cx);
                }
                None
            }
            // 查看面板里的复制：走同一条按格复制，和网格里的复制值一致。
            "grid-value-copy" => Some(self.session.copy_cell()),
            // 导出前把当前窗口里还是预览的格子一次读成原值，导出与 WHERE 随后共用。
            "grid-full-values" => {
                self.set_notice(i18n::text(self.locale, "grid.status.fullValues"));
                None
            }
            // 外键：两件事分开。"跳转到引用行"真的打开引用表的工作项并带上定位查询；
            // "生成外键查询"只把这段 SELECT 放到剪贴板。条件不完整时两者都说明原因。
            "grid-fk-jump" | "grid-fk-select" => {
                let target = self.session.focus_cell();
                let reference = match target {
                    Some((row, column)) => self.session.reference(row, column),
                    None => Err("grid.fk.none"),
                };
                match reference {
                    Ok(reference) => {
                        let path = if reference.schema.is_empty() {
                            format!("{}.{}", reference.database, reference.table)
                        } else {
                            format!("{}.{}.{}", reference.database, reference.schema, reference.table)
                        };
                        self.set_notice(i18n::fill(&i18n::text(self.locale, "grid.fk.target"), &[("path", &path)]));
                        if id == "grid-fk-select" {
                            Some(reference.sql)
                        } else {
                            navigation = Some(self.reference_navigation(reference));
                            None
                        }
                    }
                    Err(key) => {
                        self.set_error_notice(i18n::text(self.locale, key));
                        None
                    }
                }
            }
            "grid-export" => {
                if let Some(sink) = self.export_sink.clone() {
                    cx.defer(move |cx| sink(cx));
                }
                None
            }
            "grid-columns-open" => {
                self.manager_request = true;
                None
            }
            "grid-fk-return" => {
                self.jump_back(cx);
                None
            }
            // 多格式复制：原值已在 prepare_full 里读好；读不到或没有选区时剪贴板保持原样。
            other if CopyFormat::from_command(other).is_some() => {
                let format = CopyFormat::from_command(other).unwrap_or(CopyFormat::TsvHeader);
                match self.session.copy_as(format) {
                    Ok(copied) => {
                        // 占位表名要说出来：这段 INSERT 不能原样执行。
                        if copied.placeholder {
                            self.set_notice(i18n::text(self.locale, "grid.copyAs.placeholder"));
                        } else {
                            self.clear_notice();
                        }
                        Some(copied.text)
                    }
                    Err(CopyBlock::Empty) => {
                        self.set_error_notice(i18n::text(self.locale, "grid.copyAs.empty"));
                        None
                    }
                    Err(CopyBlock::Missing) => {
                        let cells = self.session.action_cells(GridAction::CopyRegion);
                        self.set_error_notice(self.session.cell_block(&cells).unwrap_or_else(|| i18n::text(self.locale, "grid.value.noOriginal")));
                        None
                    }
                }
            }
            "grid-clone-row" => {
                self.select_first_if_needed();
                match self.session.stage_clone() {
                    Ok(()) => self.set_notice(i18n::text(self.locale, "grid.write.cloned")),
                    Err(reason) => self.set_error_notice(reason),
                }
                None
            }
            "grid-paste" => {
                // 只认剪贴板里的文本（TSV）；为空或不是文本时整次拒绝。
                let text = cx.read_from_clipboard().and_then(|item| item.text());
                let before = self.session.loaded_len();
                let result = self.session.paste_tsv(text.as_deref());
                let added = self.session.loaded_len().saturating_sub(before);
                if result.is_ok() && added > 0 {
                    // 整行或越界粘贴生成了新增行：说清楚是几条新行，而不是几格修改。
                    self.set_notice(i18n::fill(&i18n::text(self.locale, "grid.write.pastedRows"), &[("count", &added.to_string())]));
                    self.scroll_focus_into_view(cx);
                } else {
                    self.report_batch(result);
                }
                None
            }
            "grid-selection-null" => {
                let result = self.session.stage_selection(None);
                self.report_batch(result);
                None
            }
            "grid-selection-set" => {
                if !self.session.writable() {
                    self.set_error_notice(BatchReject::Readonly(self.session.gate_text(Gate::Readonly)).message(self.locale));
                } else if self.session.selection_targets().is_empty() {
                    self.set_error_notice(BatchReject::NoFocus.message(self.locale));
                } else {
                    // 编辑栏要在绘制时拿到 Window 才能聚焦。
                    self.pending_batch = true;
                }
                None
            }
            "grid-record-toggle" => {
                self.record_open = !self.record_open;
                self.choose_record(self.record_open, cx);
                // 关上面板就等于离开这次就地暂存：输入框跟着面板走，不能留到下次打开。
                if !self.record_open {
                    self.record_row_changed();
                    self.refocus = true;
                }
                None
            }
            "grid-record-close" => {
                self.record_open = false;
                self.choose_record(false, cx);
                // 关上之前丢掉这次就地暂存：焦点和输入框都跟着面板一起走，留着会在下次打开时冒出来。
                self.record_row_changed();
                self.refocus = true;
                None
            }
            "grid-record-next" | "grid-record-prev" => {
                // 换行前先丢掉这次就地暂存：否则下一行会显示上一行的文字，Enter 还会写进错的那一行。
                // 已经把值暂存到行上的修改不受影响。
                self.record_row_changed();
                let _ = record::record_step(&mut self.session, id == "grid-record-next");
                self.refocus = true;
                self.sync_table(cx);
                cx.notify();
                None
            }
            // 预览信封记录字段的原值读回来了：回到同一条暂存入口，这次才是真的原值。
            "record-edit" => {
                // 原值读回来了：只有焦点还停在点下去的那一行才继续；行已经换了，这次暂存作废
                // （读到的原值仍留在缓存里，下次点同一格不用再读）。
                if let Some((row_id, column)) = self.record_edit_deferred.take() {
                    if self.session.focused_row_id() == Some(row_id.as_str()) {
                        self.record_field_press(column, cx);
                    }
                }
                None
            }
            "grid-undo-cell" => {
                let target = self.session.focus_cell();
                if let Some((row, column)) = target {
                    let row_id = SharedGrid::row_id(&self.session, row).map(str::to_owned);
                    if let Some(row_id) = row_id {
                        let _ = self.session.revert_cell(&row_id, column);
                    }
                }
                None
            }
            "grid-undo-row" => {
                let target = self.session.focus_cell();
                if let Some((row, _)) = target {
                    let row_id = SharedGrid::row_id(&self.session, row).map(str::to_owned);
                    if let Some(row_id) = row_id {
                        let _ = self.session.revert_row(&row_id);
                    }
                }
                None
            }
            "grid-discard" => {
                if self.covered() || self.committing() {
                    return None;
                }
                let count = self.session.staged_summary().total();
                if count > 1 {
                    self.discard_count = Some(count);
                    self.focus_preview = true;
                    cx.notify();
                    return None;
                }
                self.discard_staged();
                None
            }
            "grid-jump-staged" => {
                if let Some((row, column)) = self.session.next_staged_cell() {
                    // 跳到另一处已暂存的格子：记录面板这次输入先收掉。
                    self.record_row_changed();
                    self.session.select(row, column, false);
                    self.scroll_focus_into_view(cx);
                    self.refocus = true;
                } else {
                    self.set_notice(i18n::text(self.locale, "grid.changes.outside"));
                }
                None
            }
            "grid-sql-select" => {
                let sql = self.session.select_statement();
                if sql.is_empty() { None } else { Some(sql) }
            }
            "grid-sql-update" => {
                let sql = self.session.update_statement();
                if sql.is_empty() { None } else { Some(sql) }
            }
            _ => None,
        };
        if let Some(text) = copied.clone() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
        if !matches!(id, "grid-page-next" | "grid-page-prev" | "commit") {
            self.sync_table(cx);
        }
        if let Some((row, _)) = self.session.focus_cell() {
            self.table.update(cx, |state, cx| state.scroll_to_row(row, cx));
        }
        cx.notify();
        if let Some(navigation) = navigation {
            self.send_jump(GridJump::Open(navigation), cx);
        }
        copied
    }

    /// 设值命令作用的格子：正在单格编辑时是编辑中的那一格，否则是焦点格（稳定行 id、逻辑列）。
    fn value_target(&mut self) -> Option<(String, usize)> {
        if let Some(target) = self.edit_target.as_ref().filter(|target| target.cells.is_empty()) {
            return Some((target.row_id.clone(), target.column));
        }
        self.select_first_if_needed();
        let (row, column) = self.session.focus_cell()?;
        SharedGrid::row_id(&self.session, row).map(|row_id| (row_id.to_owned(), column))
    }

    /// 批量暂存的结果写进提示：成功说暂存了几格，拒绝说具体原因（已有暂存不变）。
    fn report_batch(&mut self, result: Result<usize, BatchReject>) {
        match result {
            Ok(count) => self.set_notice(i18n::fill(&i18n::text(self.locale, "grid.write.staged"), &[("count", &count.to_string())])),
            Err(reject) => self.set_error_notice(reject.message(self.locale)),
        }
    }

    /// 选区规模：一到几格给出准确数，大选区只报"多格"，不把整张表展开成格子。
    /// 记录面板底部每帧都要问，所以先看包围盒面积。
    fn selection_size(&self) -> usize {
        const LIMIT: usize = 256;
        match self.session.selection_bounds() {
            Some((row_start, column_start, row_end, column_end)) => {
                let area = (row_end - row_start + 1).saturating_mul(column_end - column_start + 1);
                if area <= LIMIT {
                    self.session.selection_count()
                } else {
                    usize::MAX
                }
            }
            None => 0,
        }
    }

    /// 外壳接上详情的开合记忆。`choice` 是用户上次在宽窗口里的选择。
    pub fn set_record_choice(&mut self, choice: Option<bool>, sink: RecordChoiceSink) {
        self.record_choice = choice;
        self.record_auto = true;
        self.record_sink = Some(sink);
    }

    /// 别的网格里改了选择：停靠着的详情跟着开合，浮着的不受影响。
    pub fn follow_record_choice(&mut self, choice: Option<bool>, cx: &mut Context<Self>) {
        if self.record_choice == choice {
            return;
        }
        self.record_choice = choice;
        if self.record_docked == Some(true) {
            self.record_open = choice.unwrap_or(true);
            self.record_row_changed();
        }
        cx.notify();
    }

    /// 详情此刻开着。
    pub fn record_shown(&self) -> bool {
        self.record_open
    }

    /// 只有停靠时的开合算用户的长期选择；窄窗口里打开看一眼不改变它。
    fn choose_record(&mut self, open: bool, cx: &mut Context<Self>) {
        if !self.record_auto || self.record_docked != Some(true) {
            return;
        }
        self.record_choice = Some(open);
        if let Some(sink) = self.record_sink.clone() {
            sink(open, cx);
        }
    }

    /// 按上一帧量到的宽度决定详情停靠还是浮着；跨过界线时重新按用户的选择开合。
    fn sync_record_dock(&mut self) {
        let Some(width) = self.tools_width.get() else { return };
        let docked = width >= RECORD_DOCK_ABOVE;
        if self.record_docked.replace(docked) == Some(docked) || !self.record_auto {
            return;
        }
        let open = docked && self.record_choice.unwrap_or(true);
        if self.record_open != open {
            self.record_open = open;
            self.record_row_changed();
        }
    }

    /// 记录面板标题旁的排序/筛选状态：当前结果是按哪一列排的、有多少条已应用的条件。
    fn record_scope_text(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(sorted) = self.session.sort_text() {
            parts.push(sorted);
        }
        let applied = self.session.applied_filter_count();
        if applied > 0 {
            parts.push(i18n::fill(&i18n::text(self.locale, "grid.record.filtered"), &[("count", &applied.to_string())]));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// 记录面板里点一列的值：可写就地暂存，只读说明原因并打开完整值。
    /// 两条路都先选中那一格，记录面板和网格高亮因此始终指同一行同一列。
    pub(crate) fn record_field_press(&mut self, column: usize, cx: &mut Context<Self>) {
        let Some(row) = record::record_row(&self.session) else {
            self.record_row_changed();
            return;
        };
        // 表格里还有没确认的输入：先写进待提交修改；不合法就停在那里。
        if !self.settle_edit(cx) {
            cx.notify();
            return;
        }
        // 目标格在按下这一刻就定下来：行身份（稳定行 id）跟着这次暂存走完整个生命周期。
        let Some(row_id) = self.session.row_id(row).map(str::to_owned) else {
            self.record_row_changed();
            return;
        };
        self.session.select(row, column, false);
        let reason = self.session.write_reason(row, column);
        if !reason.is_empty() {
            self.set_error_notice(reason);
            self.session.open_value(row, column);
            self.pending_viewer = true;
            self.record_row_changed();
            self.refocus = true;
            cx.notify();
            return;
        }
        // 预览信封不是原值：和网格原位编辑（begin_edit）同一条门控，先按定位读一次再进暂存。
        // 否则长文本/二进制格会打开一个空输入框，Enter 接着把空串暂存成一次静默改写。
        if self.session.needs_full_of(&row_id, column) && self.session.full_text_of(&row_id, column).is_none() {
            let cell = (row, column);
            let reads = self.session.begin_full_cells(&[cell]);
            self.record_row_changed();
            if reads.is_empty() {
                self.set_error_notice(self.session.cell_block(&[cell]).unwrap_or_else(|| i18n::text(self.locale, "grid.value.noOriginal")));
                self.refocus = true;
                cx.notify();
                return;
            }
            let pending = PendingFull { id: "record-edit".to_owned(), token: self.session.sheet_serial() };
            self.record_edit_deferred = Some((row_id, column));
            self.pending_full = Some(pending.clone());
            self.start_full_reads(reads, Some(pending), cx);
            cx.notify();
            return;
        }
        self.clear_notice();
        self.record_error = None;
        self.record_edit_deferred = None;
        self.picker_cursor = Default::default();
        self.record_edit = Some((row_id.clone(), column));
        self.pending_record = Some((row_id, column));
        self.sync_table(cx);
        cx.notify();
    }

    /// 丢掉记录面板里这次就地暂存：暂存以行 id 为键，行没了、换了或内容被重读，它就不再成立。
    /// 只清状态，不动输入框（那要 Window），下一次绘制重新写。
    fn discard_record_edit(&mut self) {
        self.record_edit = None;
        self.pending_record = None;
        self.record_error = None;
        self.record_edit_deferred = None;
    }

    /// 行内容、行身份或行集合要变了：记录面板这次就地暂存到此作废。
    /// 所有会动行的入口（点选/行头选择/翻页/排序筛选重读/预览上限/换表/重读结果）都只调这一个钩子，
    /// 而不是各自散着清字段。留着旧状态，新行会渲染上一行的文字，Enter 还会把那段文字写进新行。
    fn record_row_changed(&mut self) {
        self.discard_record_edit();
    }

    /// 绘制阶段才能拿到 Window：把这一格的原值写进面板输入框并聚焦。
    fn begin_record_edit(&mut self, row_id: &str, column: usize, window: &mut Window, cx: &mut Context<Self>) {
        // 目标行已经不在当前快照里（按下之后排序、筛选或翻页换过一批行）：这次暂存作废。
        if self.session.row_index(row_id).is_none() {
            self.record_row_changed();
            return;
        }
        // 值还是预览信封（按下之后刚好又重读过这一行）：不进暂存，说明原因，
        // 绝不把一个空输入框摆出来让 Enter 暂存成空串。正常路径已在 record_field_press 里先读过原值。
        if self.session.needs_full_of(row_id, column) && self.session.full_text_of(row_id, column).is_none() {
            self.record_row_changed();
            let row = self.session.row_index(row_id).unwrap_or(0);
            self.set_error_notice(self.session.cell_block(&[(row, column)]).unwrap_or_else(|| i18n::text(self.locale, "grid.value.noOriginal")));
            self.refocus = true;
            cx.notify();
            return;
        }
        let Some(text) = self.session.edit_text_of(row_id, column) else {
            self.record_row_changed();
            self.set_error_notice(i18n::text(self.locale, "grid.value.noOriginal"));
            self.refocus = true;
            cx.notify();
            return;
        };
        self.record_input.update(cx, |state, cx| state.set_value(text, window, cx));
        let handle = self.record_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    /// Enter：这一格的原样文本按行 id 暂存到按下时的那一行上。只读、未定位和校验失败都给出同一套原因，
    /// 已有的暂存保持不动（和网格原位编辑同一个门控）。
    pub(crate) fn finish_record_edit(&mut self, cx: &mut Context<Self>) {
        let Some((row_id, column)) = self.record_edit.take() else {
            return;
        };
        // 兜底：目标行已经离开当前快照（或这次暂存跨过了行变化），一个字都不写。
        let Some(row) = self.session.row_index(&row_id) else {
            self.record_row_changed();
            self.set_gate_notice(Gate::Unlocated);
            self.refocus = true;
            self.sync_table(cx);
            cx.notify();
            return;
        };
        // 和 begin_edit 同一条判据：值还是预览信封就绝不写，空串不能顶替用户没看过的原值。
        if self.session.needs_full_of(&row_id, column) && self.session.full_text_of(&row_id, column).is_none() {
            self.record_row_changed();
            self.set_error_notice(self.session.cell_block(&[(row, column)]).unwrap_or_else(|| i18n::text(self.locale, "grid.value.noOriginal")));
            self.refocus = true;
            self.sync_table(cx);
            cx.notify();
            return;
        }
        let text = self.record_input.read(cx).value().to_string();
        // 与原位编辑同一套规整：不合法就地报错，输入框保持打开、值不暂存。
        let text = match self.settle_text(column, text) {
            Ok(text) => text,
            Err(problem) => {
                self.record_error = Some(problem);
                self.record_edit = Some((row_id, column));
                cx.notify();
                return;
            }
        };
        // 原来就是 NULL 且没有输入任何文字时保持 NULL；输入空字符串才是空字符串。
        let original = self.session.raw_value_of(&row_id, column);
        let value = match (&original, text.is_empty()) {
            (Some(None), true) => None,
            _ => Some(text),
        };
        // 与原位编辑同一套类型校验：不合就地报错，输入框不关。
        if let Some(problem) = self.session.edit_problem(column, value.as_deref()) {
            self.record_error = Some(problem);
            self.record_edit = Some((row_id, column));
            cx.notify();
            return;
        }
        self.record_error = None;
        let gate = self.session.stage_text_by_id(&row_id, column, value);
        self.set_gate_notice(gate);
        self.refocus = true;
        self.sync_table(cx);
        cx.notify();
    }

    pub(crate) fn record_set_null(&mut self, cx: &mut Context<Self>) {
        let Some((row_id, column)) = self.record_edit.take() else {
            return;
        };
        self.record_error = None;
        let gate = self.session.stage_text_by_id(&row_id, column, None);
        self.set_gate_notice(gate);
        if gate == Gate::Validation {
            self.set_error_notice(self.session.overlay_message_by_id(&row_id, column));
        }
        self.refocus = true;
        self.sync_table(cx);
        cx.notify();
    }

    pub(crate) fn record_set_default(&mut self, cx: &mut Context<Self>) {
        let Some((row_id, column)) = self.record_edit.take() else {
            return;
        };
        self.record_error = None;
        match self.session.stage_default_by_id(&row_id, column) {
            Ok(gate) => self.set_gate_notice(gate),
            Err(key) => self.set_error_notice(i18n::text(self.locale, key)),
        }
        self.refocus = true;
        self.sync_table(cx);
        cx.notify();
    }

    /// Esc：放弃这次输入。已经暂存的其它格子不受影响。
    fn cancel_record_edit(&mut self, cx: &mut Context<Self>) {
        self.record_row_changed();
        self.refocus = true;
        cx.notify();
    }

    /// 记录视图里点开某一列的完整值：焦点移到那一格，再走网格同一条查看路径。
    pub fn open_record_value(&mut self, column: usize, cx: &mut Context<Self>) {
        let Some(row) = record::record_row(&self.session) else {
            return;
        };
        self.session.select(row, column, false);
        let _ = self.command("grid-value-open", cx);
    }

    /// 供外壳状态栏与查询面板读取当前选区的实时统计（单格选择返回 None）。
    pub fn selection_stats(&self) -> Option<SelectionStats> {
        self.session.selection_stats()
    }

    /// 点击 JSON 单元格 `{ }` 标识：先落定当前活跃编辑，再选中该格、展开右侧记录抽屉并立即在 FormatViewer 中美化检视。
    pub fn inspect_cell_in_record(&mut self, row: usize, column: usize, cx: &mut Context<Self>) {
        if row >= self.session.loaded_len() {
            return;
        }
        if self.edit_target.is_some() && !self.settle_edit(cx) {
            cx.notify();
            return;
        }
        self.record_row_changed();
        self.session.select(row, column, false);
        self.record_open = true;
        let _ = self.command("grid-value-open", cx);
    }

    /// 打开"选区设值"的编辑栏：输入一个值，Enter 后作为一批暂存到选区里的每个可见格子。
    fn begin_batch_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cells = self.session.selection_targets();
        let Some((row_id, column)) = cells.first().cloned() else {
            self.set_error_notice(BatchReject::NoFocus.message(self.locale));
            return;
        };
        self.edit_target = Some(EditTarget { row_id, column, original: None, cells });
        self.edit_input.update(cx, |state, cx| state.set_value("", window, cx));
        let handle = self.edit_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        self.clear_notice();
        cx.notify();
    }

    /// 需要原值的动作先读同一定位结果。全部读完才返回 true，调用方随后才执行动作。
    fn prepare_full(&mut self, action: GridAction, id: &str, cx: &mut Context<Self>) -> bool {
        // 导出读的是 exchange_sheet 的整份来源行：被本地查找/筛选隐藏的预览行也在读取范围内，
        // 否则导出被挡而网格上没有能读到它们的入口。
        let exported = action == GridAction::ExportValues;
        let cells = self.session.action_cells(action);
        if cells.is_empty() && !exported {
            return true;
        }
        let reads = if exported {
            self.session.begin_unresolved_full()
        } else {
            self.session.begin_full_cells(&cells)
        };
        if !reads.is_empty() {
            // 一次读取批次成功后重跑同一个命令，查看、复制、编辑、WHERE 因此共用同一个原值。
            // 待重跑的命令带上快照代次：目标或行列一变，回填结果不再触发旧动作。
            let pending = PendingFull { id: id.to_owned(), token: self.session.sheet_serial() };
            self.pending_full = Some(pending.clone());
            self.start_full_reads(reads, Some(pending), cx);
            return false;
        }
        // 没有新请求时还要确认这几格真的拿到了原值：加载中或上次失败都停在这里。
        let block = if exported { self.session.unresolved_block() } else { self.session.cell_block(&cells) };
        match block {
            None => true,
            Some(reason) => {
                self.set_error_notice(reason);
                self.sync_table(cx);
                cx.notify();
                false
            }
        }
    }

    /// 一次按定位读取完整值：读到就缓存，失败保留原因并可重试；两处都不写预览。
    ///
    /// 读取走业务会话并持有串行租约：同连接未提交的修改必须能被看到，不能退回元数据会话（R2）。
    fn start_full_reads(&mut self, reads: Vec<FullRead>, pending: Option<PendingFull>, cx: &mut Context<Self>) {
        if reads.is_empty() {
            return;
        }
        let schema = self.session.schema().cloned();
        let connection_id = self.session.target.connection_id.clone();
        // 连接没打开时同步失败：界面立刻说明原因，不排一个必然失败的后台读取。
        // 这里只检查会话是否存在，真正的值仍从业务会话读取（R2）。
        if self.services.connections.catalog_session(&connection_id).is_none() {
            let reason = i18n::text(self.locale, "grid.value.noConnection").to_owned();
            for read in &reads {
                self.session.fail_full(read, &reason);
            }
            self.set_error_notice(reason);
            self.pending_full = None;
            self.sync_table(cx);
            cx.notify();
            return;
        }
        let no_schema = "没有读到表结构，无法按定位读取完整值".to_owned();
        let no_connection = i18n::text(self.locale, "grid.value.noConnection").to_owned();
        let services = Arc::clone(&self.services);
        let view = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            runtime().spawn(async move {
                let results = match services.connections.query_session(&connection_id).await {
                    Ok(Some(query)) => {
                        let lease = query.lease;
                        let mut results = Vec::new();
                        for read in reads {
                            let locator = read.locator.iter().map(|(name, value)| (name.clone(), cell_of(value.clone()))).collect::<Vec<_>>();
                            let result = match &schema {
                                Some(schema) => crate::grid::read_full_cell(&query.session, schema, &locator, &read.column_name).await,
                                None => Err(no_schema.clone()),
                            };
                            results.push((read, result));
                        }
                        // 读取结束才释放租约：不在一次读取中间把业务连接交给别的批次。
                        drop(lease);
                        results
                    }
                    Ok(None) => reads.into_iter().map(|read| (read, Err(no_connection.clone()))).collect(),
                    Err(message) => reads.into_iter().map(|read| (read, Err(message.clone()))).collect(),
                };
                let _ = tx.send(results);
            });
            if let Ok(results) = rx.await {
                cx.update(|cx| {
                    if let Some(view) = view.upgrade() {
                        view.update(cx, |this, cx| this.finish_full(results, pending, cx));
                    }
                });
            }
        })
        .detach();
    }

    /// 读取回来后把原值放回缓存；全部成功才重跑同一个命令，各自入口因此共用同一个原值。
    fn finish_full(&mut self, results: Vec<(FullRead, Result<crate::grid::Cell, String>)>, pending: Option<PendingFull>, cx: &mut Context<Self>) {
        let mut failure = None;
        let mut applied = 0usize;
        for (read, result) in results {
            match result {
                Ok(cell) => {
                    let value = match cell {
                        crate::grid::Cell::Null => None,
                        crate::grid::Cell::Text(text) => Some(text),
                    };
                    // 目标或行列已经换了的迟到结果被丢弃，不写到同一 id 的另一格上。
                    if self.session.apply_full(&read, value) {
                        applied += 1;
                    }
                }
                Err(message) => {
                    if self.session.fail_full(&read, &message) {
                        failure = Some(message);
                    }
                }
            }
        }
        self.sync_table(cx);
        if self.pending_full.as_ref() == pending.as_ref() {
            self.pending_full = None;
        }
        match failure {
            Some(message) => {
                // 读取失败：预览仍然可见，但已经标成错误，不重跑动作也不退回预览。
                self.set_error_notice(message);
                cx.notify();
            }
            None => {
                // 全部过期时没有新原值可重跑，动作停在原处等用户重试。
                if let Some(pending) = pending.filter(|_| applied > 0) {
                    if pending.token == self.session.sheet_serial() {
                        let _ = self.command(&pending.id, cx);
                    }
                }
                cx.notify();
            }
        }
    }

    /// 当前格所在列名；没有选择时退回第一列。
    fn focused_column_name(&self) -> Option<String> {
        let column = self.session.focus_cell().map(|(_, column)| column).unwrap_or(0);
        self.session.column_names().get(column).cloned()
    }

    /// 目标连接是否真的已经打开。没有打开就不另开连接、也不发读取。
    fn live_target(&self) -> bool {
        !self.session.target.connection_id.is_empty() && self.services.connections.catalog_session(&self.session.target.connection_id).is_some()
    }

    /// 连接状态在界面外也会变（关闭、失联、重连）。每次操作和每帧都同步一次：
    /// 整表筛选失去可重新读取的表时退回已读取行，并留下具体原因。
    fn sync_find_scope(&mut self) -> Option<&'static str> {
        self.session.set_target_live(self.live_target());
        if self.session.demote_server_find_scope() {
            self.set_notice(i18n::text(self.locale, "grid.find.scopeOffline"));
        }
        self.session.find_scope_block()
    }

    /// 条件、排序或查找范围改变后：表数据从第一页重读，查询结果只在本地重排。
    fn reload_after_condition_change(&mut self, cx: &mut Context<Self>) {
        self.sync_find_scope();
        // 条件由用户改了：不再等着停到跳转的那条记录上。
        self.landing = None;
        // 排序/筛选换了行序与行集合：记录面板的就地暂存不再属于任何一行，先作废。
        self.record_row_changed();
        if self.session.mode == GridMode::Table && self.live_target() {
            let limit = self.session.page_limit().max(1);
            // 条件变了，旧偏移指向另一组行；选择仍按行 id 重新挂回。
            self.session.set_page_keep_identity(0, limit);
            // 未确认的输入先写进待提交修改；不合法的输入无处安放，连同编辑框一起收起。
            if !self.settle_edit(cx) {
                self.abandon_edit();
            }
            // 排序/筛选换了行集合与行序：记录面板的就地暂存不再属于任何一行。
            self.record_row_changed();
            self.fetch_current(true, cx);
        } else {
            self.sync_table(cx);
        }
        cx.notify();
    }

    /// 任意列升序 → 降序 → 取消；工具栏和表头菜单共用这条路径。
    pub fn cycle_sort(&mut self, column: &str, cx: &mut Context<Self>) -> Option<bool> {
        let next = self.session.toggle_sort(column);
        self.reload_after_condition_change(cx);
        next
    }

    pub fn cycle_sort_here(&mut self, cx: &mut Context<Self>) -> Option<bool> {
        let name = self.focused_column_name()?;
        self.cycle_sort(&name, cx)
    }

    /// 在当前格所在列上加一条条件：NULL、空串或等于当前值。
    pub fn add_filter_here(&mut self, cx: &mut Context<Self>) -> Option<usize> {
        let name = self.focused_column_name()?;
        let row = self.session.focus_cell();
        let index = self.session.add_filter(&name);
        match row.and_then(|(row, column)| self.session.raw_value(row, column)) {
            Some(None) => {
                self.session.set_filter_op(index, "null");
            }
            Some(Some(text)) if text.is_empty() => {
                self.session.set_filter_op(index, "empty");
            }
            Some(Some(text)) => {
                self.session.set_filter_op(index, "eq");
                self.session.update_filter_text(index, true, &text);
            }
            None => {}
        }
        self.filter_input_reset();
        self.apply_filters(cx).ok()?;
        Some(index)
    }

    /// 应用筛选条里的全部条件；非法输入只提示原因，不发查询也不清旧结果。
    /// 只有表目标在线、而且这次应用真的会发起重读时，条件才挂在读取成功上；
    /// 查询结果没有可重读的表，等一次不会发生的读取只会让条件永远停在"未应用"。
    pub fn apply_filters(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let awaits_read = self.session.mode == GridMode::Table && self.live_target();
        match self.session.apply_filters(awaits_read) {
            Ok(()) => {
                self.clear_notice();
                self.reload_after_condition_change(cx);
                Ok(())
            }
            Err(error) => {
                // 条件输入和上一次有效结果都保留，只把原因显示出来。
                self.set_error_notice(error.clone());
                self.sync_table(cx);
                cx.notify();
                Err(error)
            }
        }
    }

    /// 新建一条空条件（R3）：总是追加，已有条件（包括同一列的）不受影响。默认用焦点列
    /// （没有焦点时用第一个可见列），先不应用；字段选择器随即打开，焦点在它的搜索框里。
    pub fn new_filter(&mut self, cx: &mut Context<Self>) -> Option<usize> {
        let name = self.focused_column_name().or_else(|| {
            let names = self.session.column_names();
            self.session.visible_columns().first().and_then(|index| names.get(*index).cloned())
        })?;
        let index = self.session.add_filter(&name);
        self.filter_input_reset();
        self.picker_request = Some(column_pick::ColumnPickTarget::Filter(index));
        cx.notify();
        Some(index)
    }

    /// 从下拉里换条件的列：运算符不适用新列时退回该列的第一个运算符。
    pub fn pick_filter_column(&mut self, index: usize, column: &str, cx: &mut Context<Self>) {
        if self.session.set_filter_column(index, column) {
            self.filter_input_reset();
            cx.notify();
        }
    }

    /// 从下拉里换运算符：不需要值的运算符（为空、非空、空字符串）立即生效。
    pub fn pick_filter_op(&mut self, index: usize, op: &str, cx: &mut Context<Self>) {
        if !self.session.set_filter_op(index, op) {
            return;
        }
        self.filter_input_reset();
        if matches!(op, "null" | "notnull" | "empty") {
            self.apply_filters(cx).ok();
        }
        cx.notify();
    }

    pub fn cycle_filter_op(&mut self, index: usize, cx: &mut Context<Self>) -> Option<&'static str> {
        let op = self.session.cycle_filter_op(index)?;
        self.filter_input_reset();
        self.apply_filters(cx).ok();
        Some(op)
    }

    pub fn update_filter_text(&mut self, index: usize, first: bool, text: &str) {
        self.session.update_filter_text(index, first, text);
    }

    pub fn remove_filter(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.session.remove_filter(index) {
            self.filter_input_reset();
            self.apply_filters(cx).ok();
        }
    }

    /// 筛选区是否要画：用户主动折叠时隐藏（保留条件）；否则展开过或存在条件/错误/说明时显示。
    pub fn filters_shown(&self) -> bool {
        if self.filters_collapsed {
            return false;
        }
        self.filters_open
            || !self.session.filters().is_empty()
            || !self.session.filter_sql().trim().is_empty()
            || !self.session.applied_sql().trim().is_empty()
            || self.session.filter_error().is_some()
            || self.session.filter_hint().is_some()
    }

    /// 展开筛选区但不新增条件（右键菜单、命令面板与测试用）。
    pub fn open_filters(&mut self, cx: &mut Context<Self>) {
        self.filters_open = true;
        self.filters_collapsed = false;
        cx.notify();
    }

    pub fn clear_filter_panel(&mut self, cx: &mut Context<Self>) {
        // 清除全部同时收起筛选区：回到没有条件时的干净网格。
        self.filters_open = false;
        self.filters_collapsed = false;
        // 查找文本不属于筛选：清除筛选不清空它（R4）。
        self.session.clear_filters();
        self.filter_input_reset();
        self.apply_filters(cx).ok();
    }

    /// 查找范围：已读取行（本地）或整表（服务器筛选，需要重读）。
    /// 查询结果、没有目标表、连接已关闭或失联时不能切到整表筛选：给出原因，
    /// 而不是让关键字静默失效；关键字继续作用于已读取行。
    pub fn set_find_scope(&mut self, scope: FindScope, cx: &mut Context<Self>) -> bool {
        if self.session.find_scope() == scope {
            return true;
        }
        if scope == FindScope::Server {
            if let Some(reason) = self.sync_find_scope() {
                self.set_error_notice(i18n::text(self.locale, reason));
                self.sync_table(cx);
                cx.notify();
                return false;
            }
        }
        match self.session.set_find_scope(scope) {
            Ok(()) => {
                self.clear_notice();
                self.reload_after_condition_change(cx);
                true
            }
            Err(reason) => {
                self.set_error_notice(i18n::text(self.locale, reason));
                self.sync_table(cx);
                cx.notify();
                false
            }
        }
    }

    pub fn toggle_find_scope(&mut self, cx: &mut Context<Self>) -> bool {
        let next = if self.session.find_scope() == FindScope::Loaded { FindScope::Server } else { FindScope::Loaded };
        self.set_find_scope(next, cx)
    }

    fn filter_input_reset(&mut self) {
        self.filter_inputs.clear();
        self.filter_subscriptions.clear();
    }

    /// 筛选条输入与条件行数对齐；结构变化（增删、换条件）后整体重建，避免下标错位。
    fn ensure_filter_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let drafts = self.session.filters().to_vec();
        if self.filter_inputs.len() == drafts.len() {
            if self.filter_hint_locale != self.locale {
                let locale = self.locale;
                let upper_hint = SharedString::from(i18n::text(locale, "grid.filter.upperPlaceholder"));
                for (row, draft) in self.filter_inputs.iter().zip(drafts.iter()) {
                    let value_hint = SharedString::from(i18n::text(locale, if draft.op == "in" { "grid.filter.valuePlaceholder" } else { "grid.filter.value" }));
                    if let Some(state) = &row.value {
                        state.update(cx, |state, cx| state.set_placeholder(value_hint.clone(), window, cx));
                    }
                    if let Some(state) = &row.second {
                        state.update(cx, |state, cx| state.set_placeholder(upper_hint.clone(), window, cx));
                    }
                }
                self.filter_hint_locale = locale;
            }
            return;
        }
        self.filter_input_reset();
        let locale = self.locale;
        let mut inputs = Vec::new();
        let mut subscriptions = Vec::new();
        for (index, draft) in drafts.iter().enumerate() {
            // 只有“属于集合”才提示逗号分隔；其它运算符只要一个值。
            let placeholder = SharedString::from(i18n::text(locale, if draft.op == "in" { "grid.filter.valuePlaceholder" } else { "grid.filter.value" }));
            let upper = SharedString::from(i18n::text(locale, "grid.filter.upperPlaceholder"));
            let mut row = FilterRowInputs::default();
            for (slot, placeholder) in [(0usize, placeholder), (1usize, upper)] {
                let state = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder.clone()));
                let text = if slot == 0 { draft.value.clone() } else { draft.second.clone() };
                state.update(cx, |state, cx| state.set_value(text, window, cx));
                let subscription = cx.subscribe(&state, move |this, state, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        let text = state.read(cx).value().to_string();
                        this.update_filter_text(index, slot == 0, &text);
                        cx.notify();
                    } else if matches!(event, InputEvent::PressEnter { .. }) {
                        // 只有显式应用才会发查询；非法输入停在这里。
                        let _ = this.apply_filters(cx);
                    }
                });
                subscriptions.push(subscription);
                if slot == 0 {
                    row.value = Some(state);
                } else {
                    row.second = Some(state);
                }
            }
            inputs.push(row);
        }
        self.filter_inputs = inputs;
        self.filter_subscriptions = subscriptions;
    }

    fn sql_filter_columns(&self) -> Vec<SqlFilterColumn> {
        if let Some(schema) = self.session.schema() {
            if !schema.columns.is_empty() {
                return schema
                    .columns
                    .iter()
                    .map(|col| SqlFilterColumn {
                        name: col.name.clone(),
                        type_name: col.type_name.clone(),
                        primary: col.primary,
                        nullable: col.nullable,
                    })
                    .collect();
            }
        }
        self.session
            .column_names()
            .into_iter()
            .enumerate()
            .map(|(index, name)| SqlFilterColumn {
                name,
                type_name: self.session.column_type(index).unwrap_or_default().to_owned(),
                primary: false,
                nullable: true,
            })
            .collect()
    }

    fn sync_sql_columns(&self) {
        let next = self.sql_filter_columns();
        let mut slot = self.sql_columns.borrow_mut();
        if *slot != next {
            *slot = next;
        }
    }

    /// 直接 SQL 条件的输入框：按需创建一次，带 SQL 语法高亮与列/关键字智能补全；
    /// 之后每帧把会话里的文本（模式切换生成、清除条件）同步回来；输入变化只改草稿，回车才应用。
    fn ensure_sql_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_sql_columns();
        if let Some(state) = self.sql_input.clone() {
            let current = state.read(cx).value().to_string();
            let wanted = self.session.filter_sql().to_owned();
            if current != wanted {
                state.update(cx, |state, cx| state.set_value(wanted, window, cx));
            }
            return;
        }
        let placeholder = SharedString::from(i18n::text(self.locale, "grid.filter.sqlPlaceholder"));
        let columns = self.sql_columns.clone();
        let state = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language("sql")
                .line_number(false)
                .folding(false)
                .soft_wrap(false)
                // 单行条件不能滚进代码编辑器默认预留的末行下方空白。
                .scroll_beyond_last_line(Some(0))
                .searchable(false)
                .submit_on_enter(true)
                .placeholder(placeholder);
            state.lsp_mut().completion_menu.max_width = px(SQL_FILTER_COMPLETION_MAX_W);
            state.lsp_mut().set_completion_highlighter(Rc::new(highlight_sql_filter_completion));
            state.lsp_mut().completion_provider = Some(Rc::new(SqlFilterSuggest { columns }));
            state
        });
        state.update(cx, |state, cx| state.set_value(self.session.filter_sql().to_owned(), window, cx));
        let subscription = cx.subscribe(&state, |this, state, event: &InputEvent, cx| match event {
            InputEvent::Change => {
                let text = state.read(cx).value().to_string();
                if this.session.set_filter_sql(&text) {
                    cx.notify();
                }
            }
            // 补全弹层打开时 Enter 会先被编辑器消费；弹层关闭时 Enter 才应用筛选。
            InputEvent::PressEnter { shift: false, .. } if !state.read(cx).completion_menu_state().open => {
                let _ = this.apply_filters(cx);
            }
            _ => {}
        });
        // 补全弹层打开时把 Tab 映射成接受当前补全项，关闭时保持默认焦点遍历。
        let tab_subscription = cx.intercept_keystrokes({
            let state = state.downgrade();
            move |event, window, cx| {
                if event.keystroke.key != "tab" || event.keystroke.modifiers.modified() {
                    return;
                }
                let ours = state
                    .update(cx, |state, cx| {
                        state.completion_menu_state().open && state.focus_handle(cx).is_focused(window)
                    })
                    .unwrap_or(false);
                if !ours {
                    return;
                }
                cx.stop_propagation();
                window.dispatch_action(
                    Box::new(gpui_kit::base::input::Enter { secondary: false, shift: false }),
                    cx,
                );
            }
        });
        self.sql_input = Some(state);
        self.sql_subscription = Some(subscription);
        self.sql_tab_subscription = Some(tab_subscription);
    }

    /// 切换条件写法：只换编辑形态，不读取、不丢另一种写法的草稿；被拒绝时说明原因。
    pub fn pick_filter_mode(&mut self, mode: session::FilterMode, cx: &mut Context<Self>) -> bool {
        match self.session.switch_filter_mode(mode) {
            Ok(()) => {
                self.filters_open = true;
                self.filters_collapsed = false;
                self.clear_notice();
                cx.notify();
                true
            }
            Err(reason) => {
                self.set_error_notice(reason);
                self.sync_table(cx);
                cx.notify();
                false
            }
        }
    }

    fn select_first_if_needed(&mut self) {
        if self.session.focus_cell().is_none() {
            self.session.select(0, 0, false);
        }
    }

    /// 左键按下格子。普通按下把选择收拢到这一格；Shift 按下保留锚点扩成矩形；
    /// Ctrl/Cmd 按下把这一格加进选区，或者把已经选中的这一格减掉（非连续选择）。
    pub(crate) fn cell_press(&mut self, row: usize, column: usize, mode: PressMode, cx: &mut Context<Self>) {
        // 点到别的格子就是离开编辑：输入先写进待提交修改；不合法时留在原格报错，不换选择。
        if self.edit_target.is_some() && !self.settle_edit(cx) {
            cx.notify();
            return;
        }
        self.press = Some((row, column));
        self.press_mode = mode;
        // 鼠标点到别的格就是换了目标行/列：记录面板这次就地暂存不能跟着过去。
        self.record_row_changed();
        // Shift 落在焦点格上没有新信息；Ctrl/Cmd 落在同一格上要真的加/减，不能吞掉。
        if mode == PressMode::Extend && self.session.focus_cell() == Some((row, column)) {
            return;
        }
        match mode {
            PressMode::Plain => self.session.select(row, column, false),
            PressMode::Extend => self.session.select(row, column, true),
            PressMode::Toggle => self.session.toggle_press(row, column),
        }
        // 上一次禁写/校验提示属于旧格子，移动目标后不再显示。
        self.clear_notice();
        self.sync_table(cx);
        cx.notify();
    }

    /// 按住左键拖过另一格：普通/Shift 按下时把主矩形扩展到当前格；Ctrl/Cmd 按下时
    /// 从按下格长出一块新区域（或者把已选区域挖掉一块）。没有按下时不改变选择。
    pub(crate) fn cell_drag(&mut self, row: usize, column: usize, cx: &mut Context<Self>) {
        if self.press.is_none() || self.session.focus_cell() == Some((row, column)) {
            return;
        }
        match self.press_mode {
            PressMode::Toggle => self.session.toggle_drag(row, column),
            _ => self.session.select(row, column, true),
        }
        self.clear_notice();
        self.sync_table(cx);
        cx.notify();
    }

    /// 左键按下行号格：选中整行。Shift 从上次按下的行连选到这一行，Ctrl/Cmd 加选或减选整行。
    pub(crate) fn row_press(&mut self, row: usize, mode: PressMode, cx: &mut Context<Self>) {
        if self.edit_target.is_some() && !self.settle_edit(cx) {
            cx.notify();
            return;
        }
        let Some(last) = self.session.column_names().len().checked_sub(1) else { return };
        self.record_row_changed();
        let anchor = match mode {
            PressMode::Extend => self.row_anchor.unwrap_or(row),
            _ => row,
        };
        match mode {
            PressMode::Toggle => {
                self.session.toggle_press(row, 0);
                self.session.toggle_drag(row, last);
            }
            _ => {
                self.session.select(anchor, 0, false);
                self.session.select(row, last, true);
            }
        }
        self.row_anchor = Some(anchor);
        self.row_press = Some(mode);
        self.clear_notice();
        self.sync_table(cx);
        cx.notify();
    }

    /// 按住行号拖过别的行：从按下的行连选到当前行。
    pub(crate) fn row_drag(&mut self, row: usize, cx: &mut Context<Self>) {
        let (Some(mode), Some(anchor)) = (self.row_press, self.row_anchor) else { return };
        if self.session.focus_cell().is_some_and(|(focus, _)| focus == row) {
            return;
        }
        let Some(last) = self.session.column_names().len().checked_sub(1) else { return };
        if mode == PressMode::Toggle {
            self.session.toggle_drag(row, last);
        } else {
            self.session.select(anchor, 0, false);
            self.session.select(row, last, true);
        }
        self.sync_table(cx);
        cx.notify();
    }

    /// 松开左键：结束拖拽并把 Ctrl/Cmd 区域落定。下一个鼠标移动不会继续改选择。
    pub(crate) fn cell_release(&mut self) {
        self.press = None;
        self.row_press = None;
        self.session.finish_region();
    }

    /// 结束拖拽但不改选择：指针在表外松开、窗口失焦、调整列宽或滚动都走这里。
    /// 返回刚才是否真的在拖选，界面据此只重绘真正变了的状态。
    pub(crate) fn cancel_drag(&mut self) -> bool {
        self.session.finish_region();
        let rows = self.row_press.take().is_some();
        self.press.take().is_some() || rows
    }

    /// 开始编辑：可写的格子走正式文本输入，只读的格子改为查看值并说明原因。
    fn request_edit(&mut self, select_all: bool) {
        let Some((row, column)) = self.session.focus_cell() else {
            return;
        };
        let reason = self.session.write_reason(row, column);
        if !reason.is_empty() {
            self.set_error_notice(reason);
            // 只读时退化为查看完整值：统一走查看路径，预览值会先按定位读取原值。
            self.session.open_value(row, column);
            self.pending_viewer = true;
            self.edit_target = None;
            self.pending_edit = None;
            self.refocus = true;
            return;
        }
        self.clear_notice();
        self.pending_edit = Some(PendingEdit { row, column, select_all });
    }

    /// 绘制阶段才能拿到 Window：在这里填充并聚焦编辑输入，选区/光标由输入本身维护。
    fn begin_edit(&mut self, pending: PendingEdit, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row_id) = SharedGrid::row_id(&self.session, pending.row).map(str::to_owned) else {
            return;
        };
        // 预览信封不是原值：双击和 F2 也要先按定位读一次，绝不把信封（或空串）放进编辑框。
        if self.session.needs_full(pending.row, pending.column) && self.session.full_text_at(pending.row, pending.column).is_none() {
            let cell = (pending.row, pending.column);
            let reads = self.session.begin_full_cells(&[cell]);
            self.pending_edit = None;
            if reads.is_empty() {
                self.set_error_notice(self.session.cell_block(&[cell]).unwrap_or_else(|| i18n::text(self.locale, "grid.value.noOriginal")));
                cx.notify();
                return;
            }
            let command = PendingFull { id: "edit-cell".to_owned(), token: self.session.sheet_serial() };
            self.pending_full = Some(command.clone());
            self.start_full_reads(reads, Some(command), cx);
            return;
        }
        // 切换到另一格前先把正在输入的内容暂存，避免双击别处时悄悄丢掉已输入文本。
        // 选区设值没按 Enter 就不算数，不能把整批值写到单格上。
        if let Some(previous) = self.edit_target.take().filter(|target| target.cells.is_empty()) {
            let text = self.edit_input.read(cx).value().to_string();
            let value = match (&previous.original, text.is_empty()) {
                (Some(None), true) => None,
                _ => Some(text),
            };
            let gate = self.session.stage_text_by_id(&previous.row_id, previous.column, value);
            self.set_gate_notice(gate);
        }
        self.edit_error = None;
        // 每次进入编辑，选择器从这一格的日期所在月份、日网格开始。
        self.picker_cursor = Default::default();
        let original = self.session.raw_value(pending.row, pending.column);
        let text = self.session.edit_text(pending.row, pending.column);
        self.edit_target = Some(EditTarget { row_id, column: pending.column, original, cells: Vec::new() });
        self.edit_input.update(cx, |state, cx| {
            state.set_value(text, window, cx);
            if pending.select_all {
                state.select_all(window, cx);
            }
        });
        let handle = self.edit_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        self.clear_notice();
        cx.notify();
    }

    /// 提交编辑栏：把输入原样暂存，不把 "NULL" 之类的文本当成数据库 NULL。
    pub fn finish_edit(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.edit_target.take() else {
            return;
        };
        let text = self.edit_input.read(cx).value().to_string();
        self.finish_edit_with(target, text, cx);
    }

    /// 按列类型规整一段输入；不能保存的给出原因。表格原位编辑与详情就地编辑共用。
    fn settle_text(&self, column: usize, text: String) -> Result<String, String> {
        // 日期 / 时间列：宽松输入（2023/7/4 9:05、20230704、带 T 的 ISO）规整成数据库写法。
        if let Some(kind) = self.edit_temporal_kind(column).filter(|_| !text.trim().is_empty()) {
            return match temporal::normalize(kind, &text) {
                // 列声明了精度（DATETIME(3)）：按声明补齐或截断小数秒，保存后显示与库里一致。
                Ok(Some(normalized)) => {
                    let declared = self.session.column_type(column).and_then(temporal::declared_precision);
                    Ok(match (declared, temporal::split(kind, &normalized)) {
                        (Some(digits), Some(parts)) => temporal::compose(kind, &parts, digits),
                        _ => normalized,
                    })
                }
                Ok(None) => Ok(text),
                // 零日期、无穷值数据库接受，原样保存。
                Err(()) if temporal::special_value(&text) => Ok(text.trim().to_owned()),
                Err(()) => Err(i18n::fill(&i18n::text(self.locale, "grid.temporal.invalid"), &[("format", kind.format_hint())])),
            };
        }
        // 数字列：两端空白去掉；不是数字就报错（R7）。
        let family = self.session.column_type(column).map(crate::grid::value_family);
        let integer = family == Some(crate::grid::ValueFamily::Integer);
        let numeric = integer || matches!(family, Some(crate::grid::ValueFamily::Decimal | crate::grid::ValueFamily::Float));
        if !numeric || text.trim().is_empty() {
            return Ok(text);
        }
        let trimmed = text.trim().to_owned();
        let valid = if integer { crate::grid::integer_text(&trimmed) } else { crate::grid::decimal_text(&trimmed) };
        if valid {
            return Ok(trimmed);
        }
        let kind = i18n::text(self.locale, if integer { "grid.numeric.integer" } else { "grid.numeric.number" });
        Err(i18n::fill(&i18n::text(self.locale, "grid.numeric.invalid"), &[("value", &trimmed), ("kind", &kind)]))
    }

    /// 按 Enter 的语义暂存一段文本：规整、类型检查、暂存。不合法时编辑目标留着并就地报错。
    /// 展开编辑弹窗也走这里：多行文本不经过单行输入框，换行原样保留。
    fn finish_edit_with(&mut self, target: EditTarget, text: String, cx: &mut Context<Self>) {
        if !target.cells.is_empty() {
            // 选区设值：输入原样作为文本，整批预检，任何一格不行就整批不生效。
            let result = self.session.stage_batch(target.cells.into_iter().map(|(row_id, column)| (row_id, column, Some(text.clone()))).collect());
            self.report_batch(result);
            self.pending_edit = None;
            self.refocus = true;
            self.sync_table(cx);
            cx.notify();
            return;
        }
        let text = match self.settle_text(target.column, text) {
            Ok(text) => text,
            // 编辑框留着并就地说明，不关、不暂存。
            Err(problem) => {
                self.edit_error = Some(problem);
                self.edit_target = Some(target);
                cx.notify();
                return;
            }
        };
        // 新增行里交给默认值的格子：什么都没输入就保持“默认 / 自动生成”，不写一个 NULL 进去。
        if text.is_empty() && self.session.cell_pristine(&target.row_id, target.column) {
            self.edit_error = None;
            self.pending_edit = None;
            self.refocus = true;
            self.sync_table(cx);
            cx.notify();
            return;
        }
        // 新增行里还没填的格子：什么都没输入就离开（Enter / Tab / 点别处）是“先不填”，保持未赋值，
        // 不把 NULL 当成输入去校验。否则非空列会把编辑框卡在原格，双击别的格子也进不了编辑（R2）。
        // 这一格已有暂存（用户显式设为 NULL）时同样原样保留：不撤掉暂存，也不重新校验。
        // 没有暂存时本来就是未赋值，什么都不用动。
        if text.is_empty() && matches!(target.original, Some(None)) && self.session.row_inserted_by_id(&target.row_id) {
            self.edit_error = None;
            self.pending_edit = None;
            self.refocus = true;
            self.sync_table(cx);
            cx.notify();
            return;
        }
        // 原来就是 NULL 且没有输入任何文字时保持 NULL；输入空字符串才是空字符串。
        let value = match (&target.original, text.is_empty()) {
            (Some(None), true) => None,
            _ => Some(text),
        };
        // 与暂存同一套类型检查（布尔、JSON、二进制……）：不合就地报错，编辑框保持打开。
        if let Some(problem) = self.session.edit_problem(target.column, value.as_deref()) {
            self.edit_error = Some(problem);
            self.edit_target = Some(target);
            cx.notify();
            return;
        }
        self.edit_error = None;
        let gate = self.session.stage_text_by_id(&target.row_id, target.column, value);
        self.set_gate_notice(gate);
        self.pending_edit = None;
        self.refocus = true;
        self.sync_table(cx);
        cx.notify();
    }

    /// 正在单格编辑的列是不是日期 / 时间列。
    fn edit_temporal_kind(&self, column: usize) -> Option<temporal::TemporalKind> {
        self.session.column_type(column).and_then(temporal::TemporalKind::of)
    }

    /// 正在输入的那一格：表格里原位编辑的，或者详情里就地改的。选区设值不算。
    fn edit_spot(&self) -> Option<EditTarget> {
        if let Some(target) = &self.edit_target {
            return target.cells.is_empty().then(|| target.clone());
        }
        let (row_id, column) = self.record_edit.clone()?;
        let original = self.session.raw_value_of(&row_id, column);
        Some(EditTarget { row_id, column, original, cells: Vec::new() })
    }

    /// 正在输入的那一格用的输入框。
    fn spot_input(&self) -> &Entity<InputState> {
        if self.edit_target.is_none() && self.record_edit.is_some() { &self.record_input } else { &self.edit_input }
    }

    /// 单格编辑中的日期 / 时间列（选区设值不出辅助条）。
    fn temporal_edit(&self) -> Option<temporal::TemporalKind> {
        self.edit_temporal_kind(self.edit_spot()?.column)
    }

    /// 辅助条上的快捷操作：改写输入框内容并把焦点还给输入框，Enter 仍是唯一的提交方式。
    fn set_edit_text(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.spot_input().clone();
        input.update(cx, |state, cx| state.set_value(text, window, cx));
        let handle = input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    /// 选择器使用的小数秒位数：列声明优先，其次是进入编辑时的原值。
    fn edit_precision(&self, cx: &App) -> usize {
        let Some(target) = self.edit_spot() else { return 0 };
        let sample = match &target.original {
            Some(Some(text)) => text.clone(),
            _ => self.spot_input().read(cx).value().to_string(),
        };
        temporal::precision(self.session.column_type(target.column).unwrap_or(""), &sample)
    }

    /// 当前输入拆成的几段；认不出来时用“今天 00:00:00”（日期列）或“00:00:00”起步。
    fn edit_parts(&self, kind: temporal::TemporalKind, cx: &App) -> temporal::Parts {
        let current = self.spot_input().read(cx).value().to_string();
        temporal::split(kind, &current).unwrap_or_else(|| temporal::Parts {
            date: (kind != temporal::TemporalKind::Time).then(|| chrono::Local::now().date_naive()),
            time: chrono::NaiveTime::MIN,
            zone: String::new(),
        })
    }

    /// 选择器上的操作（R5）：翻页只改浏览位置；选日期保留时间，调时间保留日期；Enter 仍是唯一的提交方式。
    fn picker_action(&mut self, action: crate::ui::datetime::PickerAction, window: &mut Window, cx: &mut Context<Self>) {
        use crate::ui::datetime::{self, PickerAction};
        let Some(kind) = self.temporal_edit() else { return };
        let digits = self.edit_precision(cx);
        let now = chrono::Local::now().naive_local();
        let mut parts = self.edit_parts(kind, cx);
        let text = match action {
            PickerAction::PickDay(day) => {
                parts.date = Some(day);
                // 浏览位置回到跟随输入：选中的那天所在月份。
                self.picker_cursor = datetime::PickerCursor::default();
                temporal::compose(kind, &parts, digits)
            }
            PickerAction::Step(field, delta) => {
                parts.time = temporal::step_time_field(parts.time, field, delta, digits);
                let text = temporal::compose(kind, &parts, digits);
                // 焦点留在时间段里：只改主输入框的文字，同时把这一段的显示对齐。
                self.spot_input().clone().update(cx, |state, cx| state.set_value(text, window, cx));
                let value = temporal::field_text(parts.time, field, digits);
                if let Some((_, input)) = self.time_inputs.iter().find(|(item, _)| *item == field) {
                    input.update(cx, |state, cx| state.set_value(value, window, cx));
                }
                cx.notify();
                return;
            }
            PickerAction::Now => {
                parts.date = Some(now.date());
                parts.time = now.time();
                temporal::compose(kind, &parts, digits)
            }
            PickerAction::Today => {
                parts.date = Some(now.date());
                temporal::compose(kind, &parts, digits)
            }
            PickerAction::Null => {
                self.pick_edit_value(None, cx);
                return;
            }
            PickerAction::Restore => match self.edit_spot().map(|target| target.original) {
                Some(Some(Some(text))) => text,
                _ => String::new(),
            },
            navigation => {
                let selected = temporal::date_of(kind, self.spot_input().read(cx).value().as_ref());
                let (year, month) = datetime::resolve_month(self.picker_cursor, selected, now.date());
                self.picker_cursor = datetime::navigate(self.picker_cursor, year, month, navigation);
                cx.notify();
                return;
            }
        };
        self.set_edit_text(text, window, cx);
    }

    /// 时间分段输入：第一次用到时创建四段；键入合法数字立即合进主输入框，Enter 与主输入框一样提交。
    fn ensure_time_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.time_inputs.is_empty() {
            return;
        }
        for field in temporal::TimeField::ALL {
            let input = cx.new(|cx| InputState::new(window, cx));
            let subscription = cx.subscribe_in(&input, window, move |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let Some(kind) = this.temporal_edit() else { return };
                    let digits = this.edit_precision(cx);
                    let typed = state.read(cx).value().to_string();
                    let Ok(value) = typed.trim().parse::<u32>() else { return };
                    // 小数秒按位数解读：DATETIME(3) 里键入 5 是 0.005，不是 0.5。
                    let mut parts = this.edit_parts(kind, cx);
                    let Some(time) = temporal::set_time_field(parts.time, field, value, digits) else { return };
                    parts.time = time;
                    let text = temporal::compose(kind, &parts, digits);
                    this.spot_input().clone().update(cx, |state, cx| state.set_value(text, window, cx));
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.suppress_enter = Some(std::time::Instant::now());
                    if this.edit_target.is_some() {
                        this.finish_edit(cx);
                    } else {
                        this.finish_record_edit(cx);
                    }
                }
                _ => {}
            });
            self.time_inputs.push((field, input));
            self._time_subscriptions.push(subscription);
        }
    }

    fn cancel_edit(&mut self) {
        self.edit_target = None;
        self.pending_edit = None;
        self.edit_error = None;
        self.clear_notice();
        self.refocus = true;
    }

    /// 行号格上的“撤销这条新增行”（R2）：只去掉这一行和它上面的值，其它暂存不动。
    /// 正在编辑这一行时编辑随行一起作废。
    pub(crate) fn discard_inserted_row(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some(row_id) = SharedGrid::row_id(&self.session, row).map(str::to_owned) else {
            return;
        };
        if !self.session.row_inserted(row) {
            return;
        }
        if self.edit_target.as_ref().is_some_and(|target| target.row_id == row_id) {
            self.abandon_edit();
        }
        self.record_row_changed();
        let _ = self.session.revert_row(&row_id);
        self.clear_notice();
        self.sync_table(cx);
        cx.notify();
    }

    fn abandon_edit(&mut self) {
        self.edit_target = None;
        self.pending_edit = None;
        self.edit_error = None;
        self.refocus = true;
    }

    /// 编辑面板上点选的值（布尔、枚举、日历之外的 NULL 等）：直接作为这一格的新值暂存并结束编辑。
    /// 这一列是方言约定的整数开关（如 MySQL tinyint(1)）：编辑面板给开关而不是只给数字输入。
    fn edit_flag_column(&self, column: usize) -> bool {
        self.session
            .column_type(column)
            .is_some_and(|type_name| crate::adapters::ddl::types_named(&self.session.target.engine).flag_type(type_name))
    }

    /// 展开多行编辑：以行内输入框里当前的文本（不是会话里的旧值）打开大尺寸编辑弹窗。
    /// 确定后把弹窗里的文本放回输入框并走与 Enter 同一条规整、校验与暂存路径；
    /// 取消则回到行内编辑，输入框里的文本原样保留。
    fn expand_edit_to_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.edit_target.take().filter(|target| target.cells.is_empty()) else {
            return;
        };
        let text = self.edit_input.read(cx).value().to_string();
        self.edit_error = None;
        self.pending_edit = None;
        if let Some(row) = self.session.row_index(&target.row_id) {
            self.session.select(row, target.column, false);
        }
        let column_name = self.session.column_names().get(target.column).cloned();
        let spec = ViewerSpec {
            text,
            column_hint: column_name.clone(),
            type_hint: self.session.column_type(target.column).map(str::to_owned),
            bytes: None,
            truncation: TruncationState::Full,
            mode: EditMode::Editable,
            locale: self.locale,
        };
        let viewer = cx.new(|cx| FormatViewer::new(spec, window, cx));
        let title = SharedString::from(i18n::fill(&i18n::text(self.locale, "grid.expand.title"), &[("column", column_name.as_deref().unwrap_or(""))]));
        let close = SharedString::from(i18n::text(self.locale, "common.cancel"));
        viewer.update(cx, |viewer, cx| {
            viewer.set_title(Some(title), cx);
            viewer.set_closable(Some(close), cx);
        });
        let subscription = cx.subscribe_in(&viewer, window, |this, _, event: &FormatViewerEvent, window, cx| match event {
            FormatViewerEvent::Commit(text) => this.apply_expand(text.clone(), window, cx),
            FormatViewerEvent::Close => this.close_expand(window, cx),
            FormatViewerEvent::LoadFull => {}
        });
        self.expand = Some(ExpandEditor { target, viewer, _subscription: subscription });
        // 能直接改的先落在正文里接着输入；JSON 先显示树，没有正文可落，停在弹窗上。
        let text = self.expand.as_ref().map(|expand| expand.viewer.read(cx)).filter(|viewer| viewer.format() != crate::ui::DataFormat::Json && viewer.format() != crate::ui::DataFormat::Hex).map(|viewer| viewer.editor().read(cx).focus_handle(cx));
        window.focus(text.as_ref().unwrap_or(&self.expand_focus), cx);
        self.sync_table(cx);
        cx.notify();
    }

    /// 展开弹窗里确定：文本放回行内输入框，再按 Enter 的语义提交（规整、类型检查、暂存）。
    /// 不合法时回到行内编辑并就地报错。
    fn apply_expand(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(expand) = self.expand.take() else { return };
        let target = expand.target;
        if let Some(row) = self.session.row_index(&target.row_id) {
            self.session.select(row, target.column, false);
        }
        self.finish_edit_with(target, text.clone(), cx);
        if self.edit_target.is_some() {
            // 不合法：回到行内编辑并就地报错（单行输入框里换行会折叠，原文仍可再展开修改）。
            self.edit_input.update(cx, |state, cx| state.set_value(text, window, cx));
            let handle = self.edit_input.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        }
        cx.notify();
    }

    /// 网格要换成另一份内容（换表、换结果）：正在输入的内容先暂存回它自己的那一格。
    /// 行 id 只由主键值拼成，两份内容会有同一个 id，编辑框和展开弹窗都不能带过去。
    /// 查看面板的草稿和记录面板的就地输入同样按行 id 认格子，一并收走。
    fn leave_sheet(&mut self, cx: &mut Context<Self>) {
        self.discard_count = None;
        let viewed = self.format_viewer.take().filter(|viewer| viewer.read(cx).dirty() && viewer.read(cx).edits_enabled());
        self.format_subscription = None;
        self.format_stamp = None;
        if let (Some(viewer), Some((row, column))) = (viewed, self.session.viewer_cell()) {
            if let Some(row_id) = SharedGrid::row_id(&self.session, row).map(str::to_owned).filter(|_| !self.session.needs_full(row, column)) {
                let _ = self.session.stage_text_by_id(&row_id, column, Some(viewer.read(cx).draft().to_owned()));
            }
        }
        if let Some((row_id, column)) = self.record_edit.take() {
            let text = self.record_input.read(cx).value().to_string();
            if self.session.edit_text_of(&row_id, column).is_some_and(|now| now != text) {
                let text = self.settle_text(column, text.clone()).unwrap_or(text);
                let _ = self.session.stage_text_by_id(&row_id, column, Some(text));
            }
        }
        let pending = match self.expand.take() {
            Some(expand) => Some((expand.target, expand.viewer.read(cx).draft().to_owned())),
            None => self.edit_target.take().filter(|target| target.cells.is_empty()).map(|target| (target, self.edit_input.read(cx).value().to_string())),
        };
        self.edit_target = None;
        self.edit_error = None;
        let Some((target, text)) = pending else { return };
        if self.session.edit_text_of(&target.row_id, target.column).as_deref() == Some(text.as_str()) {
            return;
        }
        let text = self.settle_text(target.column, text.clone()).unwrap_or(text);
        let _ = self.session.stage_text_by_id(&target.row_id, target.column, Some(text));
    }

    /// 展开弹窗取消：回到行内编辑，输入框里仍是展开前的文本。
    fn close_expand(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(expand) = self.expand.take() else { return };
        self.edit_target = Some(expand.target);
        let handle = self.edit_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    /// 展开弹窗里的“确定”：交给格式工作台提交草稿（非法 JSON 由它就地拦下）。
    fn confirm_expand(&mut self, cx: &mut Context<Self>) {
        if let Some(viewer) = self.expand.as_ref().map(|expand| expand.viewer.clone()) {
            viewer.update(cx, |viewer, cx| {
                let _ = viewer.commit(cx);
            });
        }
    }

    #[cfg(test)]
    pub fn expand_draft(&self, cx: &App) -> Option<String> {
        self.expand.as_ref().map(|expand| expand.viewer.read(cx).draft().to_owned())
    }

    /// 展开编辑弹窗：居中的大尺寸模态，主体是格式工作台（多行、JSON 格式化、换行切换）。
    #[inline(never)]
    fn render_expand(&self, p: &Palette, entity: &Entity<GridPane>) -> Option<gpui_kit::AnyElement> {
        let expand = self.expand.as_ref()?;
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let cancel_owner = entity.clone();
        let apply_owner = entity.clone();
        let dismiss_owner = entity.clone();
        let card = kit::modal_surface("grid-expand", SharedString::from(i18n::fill(&i18n::text(locale, "grid.expand.title"), &[("column", "")]).trim().to_owned()), kit::ModalWidth::WIDE, p)
            .debug_selector(|| "grid-expand".to_owned())
            .h(px(520.))
            .p(px(Space::LG))
            .gap(px(Space::MD))
            .child(div().flex_1().min_h(px(0.)).child(expand.viewer.clone()))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(Space::SM))
                    .child(div().flex_1().min_w_0().child(kit::muted(t("grid.expand.hint"), p)))
                    .child(kit::secondary_button("grid-expand-cancel", None, t("common.cancel"), move |_, window, cx| {
                        cancel_owner.update(cx, |pane, cx| pane.close_expand(window, cx));
                    }))
                    .child(kit::primary_button("grid-expand-apply", Some(IconName::Check), t("grid.expand.apply"), move |_, _, cx| {
                        apply_owner.update(cx, |pane, cx| pane.confirm_expand(cx));
                    })),
            );
        // 点遮罩不关：里面是还没确定的长文本。Esc 与“取消”一样回到行内编辑。
        Some(kit::page_dialog_on(
            "grid-expand-backdrop",
            "grid-expand",
            card,
            &self.expand_focus,
            false,
            move |window, cx| dismiss_owner.update(cx, |pane, cx| pane.close_expand(window, cx)),
            p,
        ))
    }

    fn pick_edit_value(&mut self, value: Option<String>, cx: &mut Context<Self>) {
        let Some(target) = self.edit_spot() else {
            return;
        };
        self.edit_target = None;
        self.discard_record_edit();
        let gate = self.session.stage_text_by_id(&target.row_id, target.column, value);
        self.set_gate_notice(gate);
        self.edit_error = None;
        self.pending_edit = None;
        self.refocus = true;
        self.sync_table(cx);
        cx.notify();
    }

    /// 表头右键菜单的命令。`column` 是数据列序号（不含行号列）。
    pub fn column_command(&mut self, column: usize, id: &str, cx: &mut Context<Self>) {
        let Some(name) = self.session.column_names().get(column).cloned() else {
            return;
        };
        let copied = match id {
            "column-sort-asc" => {
                self.session.set_sort(&name, false);
                self.reload_after_condition_change(cx);
                None
            }
            "column-sort-desc" => {
                self.session.set_sort(&name, true);
                self.reload_after_condition_change(cx);
                None
            }
            "column-sort-cycle" => {
                let _ = self.cycle_sort(&name, cx);
                None
            }
            "column-clear-sort" => {
                self.session.clear_sort();
                self.reload_after_condition_change(cx);
                None
            }
            "column-filter" => {
                self.filters_open = true;
                self.filters_collapsed = false;
                self.session.add_filter(&name);
                self.filter_input_reset();
                None
            }
            "column-filter-null" => {
                self.filters_open = true;
                self.filters_collapsed = false;
                self.session.set_filter(&name, "null", "");
                self.filter_input_reset();
                // 与按值筛选一致：立即生效，表数据页按条件重新读取整表，而不是只筛已读的一页。
                let _ = self.apply_filters(cx);
                None
            }
            "column-clear-filters" => {
                self.search_text.clear();
                // 清掉条件会把行重新放回来：记录面板这次就地暂存属于旧的一批可见行。
                self.record_row_changed();
                self.session.clear_filters();
                self.filter_input_reset();
                None
            }
            "column-copy-name" => Some(name),
            // 隐藏、重排和冻结只改显示；复制、导出、筛选和排序仍按全部逻辑列。
            "column-hide" => {
                if !self.session.hide_column(column) {
                    self.set_error_notice(i18n::text(self.locale, "grid.column.lastVisible"));
                }
                None
            }
            "column-show" => {
                self.session.show_column(column);
                None
            }
            "column-show-all" => {
                self.session.show_all_columns();
                None
            }
            "column-move-left" => {
                self.session.move_column(column, -1);
                None
            }
            "column-move-right" => {
                self.session.move_column(column, 1);
                None
            }
            "column-move-up" => {
                self.session.move_column_in_all(column, -1);
                None
            }
            "column-move-down" => {
                self.session.move_column_in_all(column, 1);
                None
            }
            "column-reset-order" => {
                self.session.reset_column_order();
                None
            }
            "column-show-only" => {
                self.session.show_only_column(column);
                None
            }
            "column-hide-all" => {
                self.session.hide_all_columns();
                None
            }
            "column-pin-toggle" => {
                self.session.toggle_column_pin(column);
                None
            }
            "column-reset-layout" => {
                self.session.reset_column_layout();
                None
            }
            "column-fit-all" => {
                self.pending_fit = self.session.visible_columns();
                None
            }
            "column-open-panel" => {
                self.manager_request = true;
                None
            }
            "column-freeze" => {
                self.session.freeze_to(column);
                None
            }
            "column-unfreeze" => {
                self.session.unfreeze();
                None
            }
            "column-fit" => {
                // 量字宽要用窗口的文字系统，留到下一次绘制。
                self.pending_fit = vec![column];
                None
            }
            // 列头的整列复制与整列 WHERE 走单元格菜单同名动作的同一条原值读取：
            // 有预览就先按定位读取，读不到时说明原因，绝不复制空串或静默无动作。
            "column-copy" | "column-copy-where" => {
                let row = self.session.focus_cell().map(|(row, _)| row).unwrap_or(0);
                self.session.select(row, column, false);
                let command = if id == "column-copy" { "grid-copy-column" } else { "grid-copy-column-where" };
                self.command(command, cx);
                return;
            }
            _ => None,
        };
        if let Some(text) = copied {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
        self.sync_table(cx);
        cx.notify();
    }

    /// 行号列（表格的第 0 列）不是数据列。表格自己的点击处理会为它进入单元格/行/列模式，
    /// 底色、键盘模式和会话选区因此不一致；下一帧绘制前统一按会话焦点复位。
    fn schedule_table_resync(&mut self) {
        self.table_resync = true;
    }

    /// 把表格自己的选择状态拉回会话：有焦点就是那一格，没有焦点就彻底清空。
    /// 表格为行号列留下的列模式、行模式都会消失，键盘回到单元格模式。
    fn resync_table_selection(&mut self, cx: &mut App) {
        let focus = self.table_focus();
        self.table.update(cx, |state, cx| match focus {
            Some((row, column)) if state.selection() != TableSelection::Cell(row, column) => {
                state.set_selected_cell(row, column, cx);
            }
            None if state.selection() != TableSelection::None => state.clear_selection(cx),
            _ => {}
        });
    }

    /// 表格自己拿着键盘、但没有停在某一格时（刚打开、清空选区或选过整列），↑/↓ 先落到首行：
    /// 表格的行选择已关，这时它自己不会移动。返回是否已处理。
    fn enter_first_row(&mut self, cx: &mut Context<Self>) -> bool {
        if self.session.loaded_len() == 0 || matches!(self.table.read(cx).selection(), TableSelection::Cell(..)) {
            return false;
        }
        let column = self.session.focus_cell().map_or(0, |(_, column)| column);
        self.record_row_changed();
        self.session.select(0, column, false);
        self.sync_table(cx);
        self.resync_table_selection(cx);
        self.scroll_focus_into_view(cx);
        cx.notify();
        true
    }

    /// 会话焦点在表格里的位置（含行号列）；焦点列被隐藏时没有位置。
    fn table_focus(&self) -> Option<(usize, usize)> {
        let (row, column) = self.session.focus_cell()?;
        self.session.logical_to_display(column).map(|display| (row, display + 1))
    }

    /// 表格列号（含行号列）→ 逻辑数据列。行号列或越界时为空。
    fn logical_of(&self, col: usize) -> Option<usize> {
        col.checked_sub(1).and_then(|display| self.session.display_to_logical(display))
    }

    fn apply_table_event(&mut self, event: &TableEvent) {
        match event {
            TableEvent::ColumnWidthsChanged(widths) => {
                // 拉宽列会让拖动经过的格子换位置；结束拖拽，别把新格子接进旧矩形。
                self.press = None;
                for (index, width) in widths.iter().enumerate() {
                    // 表格只有可见列：按显示位置找回逻辑列再记宽度。
                    if let Some(logical) = self.logical_of(index) {
                        self.session.set_column_width(logical, f32::from(*width));
                    }
                }
                // 拖宽与自适应（双击分隔柄、菜单/面板里的自适应）都经由这条事件落定宽度：立即记下列布局。
                self.persist_column_layout();
            }
            TableEvent::SelectCell(row, col) | TableEvent::RightClickedCell(row, col) => {
                // 行号列不是数据列：点它不能落到第一列数据上，只把表格的选中状态复位。
                let Some(column) = self.logical_of(*col) else {
                    self.schedule_table_resync();
                    return;
                };
                // sync_table 会把会话焦点写回表格，表格随后又发回同一条事件：认得出的回声直接忽略，
                // 否则一次选择更新连发的旧回声会把刚加进来的非连续区域冲掉。
                if let Some(index) = self.echo_cells.iter().position(|item| *item == (*row, *col)) {
                    self.echo_cells.remove(index);
                    return;
                }
                // 已经一致时不再改写选择。
                if self.session.focus_cell() != Some((*row, column)) {
                    // 单击别的格子就是离开当前编辑：绘制前先把输入写进待提交修改。
                    if self.edit_target.as_ref().is_some_and(|target| target.cells.is_empty()) {
                        self.pending_settle = true;
                    }
                    // 表格自己改的选择同样是一次换行：记录面板的就地暂存到此作废。
                    self.record_row_changed();
                    self.session.select(*row, column, false);
                    // 上一次禁写/校验提示属于旧格子，移动目标后不再显示。
                    self.clear_notice();
                }
            }
            TableEvent::DoubleClickedCell(row, col) => {
                // 双击行号列打开这一行焦点格的完整值，不会落到第一列数据的编辑器上。
                let Some(column) = self.logical_of(*col) else {
                    self.schedule_table_resync();
                    self.pending_viewer = true;
                    return;
                };
                // 双击与 F2 都进入同一条编辑路径（光标在文本末尾，便于接着输入）；只读时退化为查看值并说明原因。
                self.record_row_changed();
                self.session.select(*row, column, false);
                self.request_edit(false);
            }
            TableEvent::SelectColumn(col) => {
                // 列头索引含行号列：点 # 列头不是选择数据列。忽略它，否则会整列选中
                // 第一列数据，高亮和复制都落到用户没点的列上。
                // 表格在此之前已经把自己切成列模式（selected_col=0）并给 # 列刷激活底色，
                // 所以这里必须把表格选择拉回会话焦点：否则 # 整列还亮着，复制和统计却是空的，
                // 方向键也停在列模式。
                let Some(column) = self.logical_of(*col) else {
                    self.schedule_table_resync();
                    return;
                };
                // 列头与行头对称：整列就是从首行到末行的矩形，
                // 高亮、TSV、SQL 值和统计读的是同一段行列。
                let last = self.session.loaded_len().saturating_sub(1);
                if self.session.selection_bounds() != Some((0, column, last, column)) {
                    // 整列选择把焦点移到首行：记录面板的就地暂存跟着作废。
                    self.record_row_changed();
                    self.session.select(0, column, false);
                    self.session.select(last, column, true);
                }
            }
            TableEvent::SelectRow(row) | TableEvent::DoubleClickedRow(row) => {
                // 行头选择走同一组 anchor/focus：整行就是一个从首列到末列的矩形，
                // 高亮、TSV、SQL 值和统计因而和拖选整行得到的结果一致。
                let last = self.session.column_names().len().saturating_sub(1);
                let bounds = self.session.selection_bounds();
                if bounds != Some((*row, 0, *row, last)) {
                    // 行头选中的是另一行：记录面板的就地暂存到此作废。
                    self.record_row_changed();
                    self.session.select(*row, 0, false);
                    self.session.select(*row, last, true);
                }
                if matches!(event, TableEvent::DoubleClickedRow(_)) {
                    // 事件回调里不能重入，绘制前再把完整值查看打开。
                    self.pending_viewer = true;
                }
            }
            // 表格清空高亮常常只是 sync_table 的回声（事件异步送达）；选择身份由会话自己维护，
            // 真正的取消在按键与命令路径里处理，这里不能清掉用户刚选中的行。
            TableEvent::ClearSelection => {}
            _ => {}
        }
    }

    pub fn edit_focus(&mut self, value: Option<String>, cx: &mut Context<Self>) -> Gate {
        let gate = if let Some((row, column)) = self.session.focus_cell() {
            self.session.stage_text(row, column, value)
        } else {
            Gate::Readonly
        };
        self.set_gate_notice(gate);
        self.sync_table(cx);
        gate
    }

    /// “预览并提交”：先把编辑中的输入写进待提交修改，再做提交前校验；有问题就不打开预览，
    /// 选中第一处问题并在改动条上给出问题数。打不开预览的原因一律写进提示，不再静默。
    pub fn preview(&mut self, cx: &mut Context<Self>) -> Result<Vec<String>, String> {
        if !self.settle_edit(cx) {
            cx.notify();
            return Err(self.edit_error.clone().unwrap_or_default());
        }
        // 详情里正在写的字段同样先落定：不合规则就地报错、不开预览，不能悄悄漏在这次提交外面。
        self.finish_record_edit(cx);
        if self.record_edit.is_some() {
            cx.notify();
            return Err(self.record_error.clone().unwrap_or_default());
        }
        let problems = self.session.check_submit();
        if problems > 0 {
            let message = i18n::fill(&i18n::text(self.locale, "grid.check.blocked"), &[("count", &problems.to_string())]);
            if let Some((row, column)) = self.session.next_problem_cell() {
                self.record_row_changed();
                self.session.select(row, column, false);
                self.sync_table(cx);
                self.scroll_focus_into_view(cx);
            }
            self.set_error_notice(message.clone());
            cx.notify();
            return Err(message);
        }
        let sql = self.session.open_preview();
        match &sql {
            Ok(_) => {
                self.focus_preview = true;
                self.prod_enter = false;
                // 上一次被拦下的原因已经不成立；普通提示（如“已复制为新行”）保留。
                if self.notice_tone == NoticeTone::Error {
                    self.clear_notice();
                }
            }
            Err(message) => self.set_error_notice(message.clone()),
        }
        cx.notify();
        sql
    }

    pub fn cancel_preview(&mut self, cx: &mut Context<Self>) {
        // 写入执行中不能关掉预览：结果还要落回这里。
        if self.committing {
            return;
        }
        self.session.cancel_preview();
        self.refocus = true;
        cx.notify();
    }

    pub fn committing(&self) -> bool {
        self.committing
    }

    #[cfg(test)]
    pub fn set_committing_for_test(&mut self, committing: bool) {
        self.committing = committing;
    }

    #[cfg(test)]
    pub fn make_query_result_writable_for_test(&mut self, key: &str, cx: &mut Context<Self>) {
        self.session.unlock_query_for_test(key);
        self.sync_table(cx);
    }

    pub fn confirm(&mut self, cx: &mut Context<Self>) {
        if self.committing {
            return;
        }
        let request = match self.session.confirm_request() {
            Ok(request) => request,
            Err(message) => {
                self.set_error_notice(message);
                cx.notify();
                return;
            }
        };
        self.committing = true;
        self.commit_context = self.current_context_key.clone();
        cx.notify();
        let services = Arc::clone(&self.services);
        let (tx, rx) = tokio::sync::oneshot::channel();
        runtime().spawn(async move {
            let result = crate::application::grid::commit(&services.connections, &request, true).await;
            let _ = tx.send(result);
        });
        self.await_commit(rx, cx);
    }

    /// 等写入任务交回结果；任务中断时按结果未知处理，不能当成没写入。
    fn await_commit(&mut self, rx: CommitReceiver, cx: &mut Context<Self>) {
        cx.spawn(async move |view, cx| {
            let result = rx.await;
            let _ = view.update(cx, |this, cx| match result {
                Ok(result) => this.finish_commit(result, cx),
                Err(_) => this.commit_interrupted(cx),
            });
        })
        .detach();
    }

    /// 确认写入的结果落回网格：成功时预览关闭、改动条与标签的待提交标记一起消失；
    /// 数据库拒绝时预览保持打开并显示失败语句与错误，已成功的部分移除，其余保留可重试。
    /// 最后 notify：外壳观察这个实体，标签上的待提交标记靠它刷新。
    pub fn finish_commit(&mut self, result: Result<crate::grid::commands::CommitDto, String>, cx: &mut Context<Self>) {
        self.committing = false;
        if let Ok(report) = &result {
            if self.settle_elsewhere(Ok(report)) {
                cx.notify();
                return;
            }
        } else if self.commit_context.take_if(|key| self.current_context_key.as_ref() != Some(key)).is_some() {
            // 一条都没写进去，那份结果的修改原样留着。
            cx.notify();
            return;
        }
        let mut refetch = false;
        match result {
            Ok(report) => {
                self.session.apply_commit(&report);
                if let Some(failed) = report.failed.as_ref() {
                    // 部分失败：数据库错误之外还要说清失败之前的语句落到了哪里——
                    // 手动事务里它们还没提交，必须提醒用户提交事务。
                    let scope = session::WrittenScope::of(&report);
                    let reason = localize_grid_failure_message(&failed.message, Some(&failed.error), self.locale);
                    let notice = if scope == session::WrittenScope::Nothing {
                        reason
                    } else {
                        format!("{} {}", reason, written_scope_text(scope, self.session.preview_sql().len(), self.locale))
                    };
                    self.set_error_notice(notice);
                    // 关掉预览就停在出错的那一格上，不用再去找。
                    if self.session.select_failed() {
                        self.record_row_changed();
                        self.scroll_focus_into_view(cx);
                    }
                } else {
                    self.set_notice(commit_notice(&report, self.locale));
                }
                // 写入了任何一条：重读当前页，新增的行以数据库里的真实值（默认值、自增、触发器）出现，
                // 修改过的格子显示数据库存下的值。剩余暂存跨过重读保留。
                refetch = !report.applied.is_empty() && self.session.mode == GridMode::Table && self.live_target();
            }
            Err(message) => {
                self.session.keep_failure(&message);
                let shown = localize_grid_failure_message(&message, None, self.locale);
                self.set_error_notice(shown);
            }
        }
        if self.session.preview_open() {
            self.focus_preview = true;
        } else {
            self.refocus = true;
        }
        self.sync_table(cx);
        if refetch {
            self.after_commit = Some((self.notice.clone(), self.notice_tone));
            self.fetch_current(true, cx);
        }
        cx.notify();
    }

    /// 写入期间切到了别的查询结果：回执记到发起写入的那份上下文里，不落到眼前这份。
    fn settle_elsewhere(&mut self, outcome: Result<&crate::grid::commands::CommitDto, &session::CommitFailure>) -> bool {
        let Some(key) = self.commit_context.take() else { return false };
        if self.current_context_key.as_ref() == Some(&key) {
            return false;
        }
        if let Some(snapshot) = self.grid_contexts.get_mut(&key) {
            snapshot.settle_commit(outcome);
        }
        true
    }

    /// 写入任务没交回结果就结束：语句可能已经执行。修改保留，核对或刷新之前不能再次提交。
    fn commit_interrupted(&mut self, cx: &mut Context<Self>) {
        self.committing = false;
        let failure = session::CommitFailure::interrupted(self.locale);
        if !self.settle_elsewhere(Err(&failure)) {
            self.session.keep_interrupted();
            self.set_error_notice(failure.message);
            if self.session.preview_open() {
                self.focus_preview = true;
            } else {
                self.refocus = true;
            }
            self.sync_table(cx);
        }
        cx.notify();
    }

    /// 正在写入的那份查询结果的上下文键；表数据没有。
    pub fn committing_context(&self) -> Option<&str> {
        self.commit_context.as_deref().filter(|_| self.committing)
    }

    #[cfg(test)]
    pub fn refetch_after_commit_pending(&self) -> bool {
        self.after_commit.is_some()
    }

    /// 用户主动刷新。结果未知时先收起预览，读回来的数据就在眼前，再决定要不要提交。
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.verify_refresh = self.session.outcome_unverified();
        if self.session.preview_open() {
            self.session.cancel_preview();
            self.refocus = true;
        }
        self.fetch_current(true, cx);
    }

    fn fetch_current(&mut self, replace: bool, cx: &mut Context<Self>) {
        // 只有翻页命令自己挂着 pending_page；其余替换读取不能继承那一页的落地语义。
        self.pending_page = None;
        self.fetch_at(self.session.page_offset(), replace, cx);
    }

    fn fetch_at(&mut self, offset: u64, replace: bool, cx: &mut Context<Self>) {
        // 条件非法时不发查询：保留上一次有效结果和条件输入，只说明原因。
        let mut request = match self.session.page_request() {
            Ok(request) => request,
            Err(error) => {
                self.loading_more = false;
                self.fetching = false;
                self.pending_page = None;
                self.set_error_notice(error);
                self.sync_table(cx);
                return;
            }
        };
        request.offset = offset;
        // 表结构连带真实外键一起读：外键导航用的是连接/库/模式同一次定位的结果。
        request.table.include_foreign_keys = true;
        // 分页追加不阻塞交换来源：已读取的窗口仍然完整；替换读取开始后不能被追加清掉。
        if replace {
            self.fetching = true;
        }
        let health = self.services.connections.cancel_transport(&request.table.connection_id).and_then(|transport| transport.health().cloned());
        let paging = !replace || self.pending_page.is_some();
        let cached_total = if paging { self.session.full_count() } else { None };
        let cached = self.schema_cache.as_ref().filter(|(target, old_health, _)| {
            paging && target == &self.session.target && matches!((old_health, &health), (Some(old), Some(current)) if Arc::ptr_eq(old, current))
        }).map(|(_, _, schema)| schema.clone());
        if !paging || self.count_scope.as_ref().is_some_and(|scope| scope != &count_of(&request)) {
            self.counting = None;
            self.count_scope = None;
        }
        self.session.token = self.session.token.saturating_add(1);
        self.session.note_read();
        let token = self.session.token;
        self.scheduled = token;
        let services = Arc::clone(&self.services);
        let view = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            runtime().spawn(async move {
                let described = match cached {
                    Some(schema) => Ok(schema),
                    None => crate::application::grid::describe(&services.connections, &request.table).await,
                };
                let paged = match described.as_ref().map_err(Clone::clone).and_then(schema_from_dto) {
                    Ok(schema) => crate::application::grid::page_described(&services.connections, &request, &schema).await,
                    Err(error) => Err(error),
                };
                // 大表首屏和翻页不执行 COUNT(*)；用户可以按需统计。
                let counted = cached_total.map(|matched| CountDto { matched }).ok_or_else(|| "count not requested".to_owned());
                let _ = tx.send((described, paged, counted));
            });
            if let Ok((described, paged, counted)) = rx.await {
                cx.update(|cx| {
                    if let Some(view) = view.upgrade() {
                        view.update(cx, |this, cx| {
                            if this.session.token != token {
                                // 更新的请求持有 fetching，旧结果不能替它清加载态。
                                this.loading_more = false;
                                return;
                            }
                            // 这次读取无论成败都已经结束：翻页请求不再挂着，失败时也不落新偏移。
                            let landed_page = this.pending_page.take().is_some();
                            // 结构或分页任一失败都算这次读取失败；计数失败只让完整行数未知。
                            let counted = if paging {
                                this.session.full_count().map(|matched| Ok(CountDto { matched })).unwrap_or(counted)
                            } else { counted };
                            let read = described.and_then(|schema| paged.map(|page| (schema, page, counted)));
                            if this.apply_page_result(offset, replace, landed_page, read, cx) {
                                if let Some((_, cached_health, _)) = this.schema_cache.as_mut() { *cached_health = health; }
                            }
                        });
                    }
                });
            }
        })
        .detach();
    }

    /// 一次读取的结果落到会话上。成功时替换/追加已读取窗口；翻页成功才换窗口，
    /// 失败时旧页、条件、选择、滚动和暂存全部保留，偏移也留在上次成功的页上。
    fn apply_page_result(
        &mut self,
        offset: u64,
        replace: bool,
        landed_page: bool,
        read: Result<(SchemaDto, PageDto, Result<CountDto, String>), String>,
        cx: &mut Context<Self>,
    ) -> bool {
        let stale = self.session.stale_target();
        let (schema_dto, page, counted) = match read {
            Ok(read) => read,
            Err(failure) => {
                // 读取失败：旧页、条件、选择、滚动、暂存和偏移都不动。
                self.keep_sheet_after_failure(failure, stale);
                self.sync_table(cx);
                return false;
            }
        };
        let Ok(schema) = schema_from_dto(&schema_dto) else {
            self.keep_sheet_after_failure(i18n::text(self.locale, "grid.state.schemaUnknown"), stale);
            self.sync_table(cx);
            return false;
        };
        let columns = columns_from_schema(&schema, true);
        // 外键来自这次读取的真实结构；没有读到就清空，不沿用上一张表的键。
        self.session.set_foreign_keys(foreign_keys_of(&schema_dto));
        let truncated = page.truncated;
        let end = offset.saturating_add(page.rows.len() as u64);
        let full = if !truncated && (!page.rows.is_empty() || offset == 0) {
            i64::try_from(end).ok()
        } else {
            counted.ok().map(|item| item.matched).filter(|count| u64::try_from(*count).is_ok_and(|count| {
                if truncated { count > end } else { count <= end }
            }))
        };
        self.next_offset = end;
        self.schema_cache = Some((self.session.target.clone(), None, schema_dto));
        let rows = rows_into_page(&columns, page);
        // 写入后的重读：回执提示与部分失败的预览都要跨过这次整页替换留下。
        let after_commit = if replace { self.after_commit.take() } else { None };
        let open_failure = after_commit.as_ref().and_then(|_| self.session.commit_error().cloned());
        if replace {
            // 整页替换：行内容与行集合都换了一套，记录面板的就地暂存不能跨过这次重读。
            self.record_row_changed();
            // 读取成功才把这次的条件换成已应用来源：失败时 pending 已在失败路径丢掉。
            // 必须先提交再替换行：替换会重算本地可见行，来源还是上一份可视化条件时，
            // 服务器刚算好的这一页会被本地条件再筛一遍（SQL 来源只剩上一组条件的行）。
            self.session.commit_applied_filter();
            self.session.replace_fetched(columns, rows, offset, full, truncated, Some(schema));
            // 新的一页真的到了才换窗口；失败路径不动选择、滚动和偏移。
            if landed_page {
                self.session.reset_page_view();
            }
        } else {
            self.session.set_full_count(full);
            self.session.append_page(rows, full, truncated);
        }
        if let Some((notice, tone)) = after_commit {
            if let Some(failure) = open_failure {
                self.session.reopen_failure(failure);
                self.focus_preview = self.session.preview_open();
            }
            self.notice = notice;
            self.notice_tone = tone;
        } else {
            self.clear_notice();
        }
        if replace && std::mem::take(&mut self.verify_refresh) && self.session.mark_verified() {
            self.set_notice(i18n::text(self.locale, "grid.commit.refreshed"));
        }
        self.loading_more = false;
        self.fetching = false;
        self.sync_table(cx);
        if replace {
            self.settle_landing(cx);
        }
        true
    }

    /// 读取失败后决定保留还是丢弃：同一目标的刷新/追加/排序/筛选/翻页失败保留上次有效内容；
    /// 换了表又读失败，旧表快照不能留下来当新表数据。
    fn keep_sheet_after_failure(&mut self, message: String, stale: bool) {
        // 写入后的重读失败：预览（若仍打开）和暂存都没动，只是不再等这次重读。
        self.after_commit = None;
        self.verify_refresh = false;
        self.loading_more = false;
        self.fetching = false;
        self.pending_page = None;
        self.set_error_notice(message.clone());
        // 这次读取失败：草稿、上一次已应用条件和旧结果都留着，条件不算应用成功。
        self.session.discard_pending_filter();
        if stale {
            // 换了表又读失败：旧快照丢掉，但这次失败的原因要留下，
            // 否则空网格会被画成“表里没有行”，把读取失败说成了空表。
            self.session.drop_stale_sheet();
        }
        self.session.keep_after_failure(&message);
    }

    fn count_rows(&mut self, cx: &mut Context<Self>) {
        if self.fetching || self.counting.is_some() || self.session.mode != GridMode::Table { return; }
        let request = match self.session.page_request() { Ok(request) => count_of(&request), Err(error) => { self.set_error_notice(error); return; } };
        self.count_sequence = self.count_sequence.wrapping_add(1);
        let token = self.count_sequence;
        let scope = request.clone();
        self.counting = Some(token);
        self.count_scope = Some(scope.clone());
        self.set_notice(i18n::text(self.locale, "grid.count.running"));
        let services = Arc::clone(&self.services);
        let (tx, rx) = tokio::sync::oneshot::channel();
        runtime().spawn(async move { let _ = tx.send(crate::application::grid::count(&services.connections, &request).await); });
        let owner = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let result = rx.await;
            cx.update(|cx| {
                let Some(owner) = owner.upgrade() else { return };
                owner.update(cx, |pane, cx| {
                    let current = pane.session.page_request().ok().map(|request| count_of(&request));
                    if pane.counting != Some(token) || current.as_ref() != Some(&scope) { return; }
                    pane.counting = None;
                    match result {
                        Ok(Ok(count)) => { pane.session.set_full_count(Some(count.matched)); pane.clear_notice(); }
                        Ok(Err(error)) => pane.set_error_notice(error),
                        Err(_) => pane.set_error_notice(i18n::text(pane.locale, "grid.count.failed")),
                    }
                    pane.sync_table(cx);
                    cx.notify();
                });
            });
        }).detach();
    }

    fn load_next_page(&mut self, cx: &mut Context<Self>) {
        if self.loading_more || self.fetching || self.session.mode != GridMode::Table || self.session.target.connection_id.is_empty() {
            return;
        }
        // 查询结果和没有更多行都不在这里继续读；网格从不重新执行 SQL。
        if self.session.continuation(false) != Continuation::More {
            return;
        }
        self.loading_more = true;
        self.pending_page = None;
        self.fetch_at(self.next_offset, false, cx);
    }

    fn schedule_locate(&mut self, token: u64, cx: &mut Context<Self>) {
        if self.scheduled == token || !self.live_target() {
            return;
        }
        let Ok(proof) = prove_single_table(&self.session.target.engine, self.session.sql_text()) else {
            return;
        };
        self.scheduled = token;
        let services = Arc::clone(&self.services);
        let request = TableRef {
            connection_id: self.session.target.connection_id.clone(),
            database: self.session.target.database.clone(),
            schema: proof.schema.clone().unwrap_or_else(|| self.session.target.schema.clone()),
            table: proof.table.clone(),
            engine: self.session.target.engine.clone(),
            include_foreign_keys: true,
        };
        let view = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            runtime().spawn(async move {
                let result = crate::application::grid::describe(&services.connections, &request).await;
                let _ = tx.send(result);
            });
            let result = rx.await;
            cx.update(|cx| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |this, cx| this.finish_schedule_locate(token, result, cx));
                }
            });
        })
        .detach();
    }

    /// 后台读结构的每种结局都有去处：成功则定位（用户已点解锁时同时打开编辑）；
    /// 读取报错、结构解析不了或任务被丢弃，都回到可解锁并允许重试，不会停在“正在确认”。
    fn finish_schedule_locate(
        &mut self,
        token: u64,
        result: Result<Result<SchemaDto, String>, tokio::sync::oneshot::error::RecvError>,
        cx: &mut Context<Self>,
    ) {
        if self.session.token != token || self.session.mode != GridMode::Query {
            return;
        }
        if self.scheduled == token {
            // 这一次读取已经结束：之后再点“解锁编辑”可以重新发起。
            self.scheduled = 0;
        }
        let failure = match result {
            Ok(Ok(dto)) => {
                self.session.set_foreign_keys(foreign_keys_of(&dto));
                match schema_from_dto(&dto) {
                    Ok(schema) => {
                        if self.session.finish_locate(token, schema) {
                            self.remember_unlock();
                        }
                        None
                    }
                    Err(message) => Some(message),
                }
            }
            Ok(Err(message)) => Some(message),
            Err(_) => Some(i18n::text(self.locale, "grid.unlock.interrupted")),
        };
        if let Some(message) = failure {
            // 只有用户在等解锁时才提示；后台预读失败不打扰，点解锁时会再读一次。
            if self.session.relock() {
                self.set_error_notice(message);
            }
        }
        self.sync_table(cx);
        cx.notify();
    }

    fn sync_table(&mut self, cx: &mut App) {
        self.sync_sql_columns();
        let names = self.session.column_names();
        let widths = self.session.widths();
        let row_count = self.session.loaded_len();
        let loading = self.loading_more || self.fetching;
        let has_more = self.session.continuation(loading) == Continuation::More;
        let locale = self.locale;
        let writable = self.session.writable();
        let dirty = self.session.uncommitted();
        // 排序列用数据列下标传给表头；列顺序变化后重新按列名定位。
        let sort = self.session.sort_index();
        // 表格自己的高亮也要跟着稳定身份走：重排后按会话焦点重新指到同一行。
        // 事件是异步送达的，靠 apply_table_event 的相等判断避免回声改写选择。
        let focus = self.table_focus();
        // 高亮的唯一来源是会话选区：拖选、Shift/Ctrl、键盘扩展和行头选择的每一格都由它画底色。
        // 非连续选择是多块区域加减选的洞，格子逐格问自己算不算选中。
        let selected = SelectionPaint { regions: self.session.selection_regions(), holes: self.session.selection_holes() };
        // 外键入口只在适用行出现；读取完整值的入口只在还有预览值时出现。
        let fk = self.session.has_reference();
        let unresolved = self.session.unresolved_previews();
        // 隐藏列不交给表格画；冻结的前几列和行号列一起固定在左侧。
        let visible = self.session.visible_columns();
        let frozen = self.session.frozen_count();
        let frozen_column = self.session.frozen_column();
        let reordered = self.session.has_custom_column_order();
        let hidden = self.session.hidden_columns();
        let has_selection = self.session.has_selection();
        let logical_count = names.len();
        let headers = (0..names.len()).filter_map(|column| self.session.column_header(column)).collect::<Vec<_>>();
        let jumps = (0..names.len()).map(|column| self.session.jump_key(column).is_some()).collect::<Vec<_>>();
        let temporal_columns = (0..names.len()).map(|column| self.session.column_type(column).and_then(temporal::TemporalKind::of)).collect::<Vec<_>>();
        let (cell_dirty, row_dirty) = self
            .session
            .focus_cell()
            .map(|(row, column)| (self.session.cell_dirty_state(row, column) != session::CellDirty::Clean, row_is_dirty(&self.session, row)))
            .unwrap_or((false, false));
        let write_reason = if writable { String::new() } else { self.readonly_text() };
        // 格子内边距只由当前密度决定；换密度时同步刷新，列宽测量读的也是这一份。
        let cell_pad = cell_padding(kit::Metrics::of(cx));
        // 查找命中（R4）：数据或暂存变了才重算；只有查找栏展开时才画高亮，收起即清除。
        self.session.sync_find();
        let (find_hits, find_current) = if self.find_open {
            (Rc::new(self.session.find_hit_cells().into_iter().collect::<std::collections::HashSet<_>>()), self.session.find_current_cell())
        } else {
            (Rc::new(std::collections::HashSet::new()), None)
        };
        // 格子元素 id 用稳定行 id：查找、排序、筛选后显示行号复用，悬停提示也不会挂到别的行上。
        let row_ids: Rc<Vec<u64>> = Rc::new((0..row_count).map(|row| stable_row_key(self.session.row_id(row).unwrap_or(""))).collect());
        // 写回表格焦点的格子记下来：表格随后发回的 SelectCell 是回声，不是选择变更。
        let mut echoed: Option<(usize, usize)> = None;
        self.table.update(cx, |state, cx| {
            state.delegate_mut().locale = locale;
            state.delegate_mut().cell_pad = cell_pad;
            state.delegate_mut().selected = selected;
            state.delegate_mut().writable = writable;
            state.delegate_mut().dirty = dirty;
            state.delegate_mut().columns = std::iter::once(("#".to_owned(), 56.0, true))
                .chain(visible.iter().enumerate().map(|(display, logical)| (names[*logical].clone(), widths[*logical], display < frozen)))
                .collect();
            state.delegate_mut().visible = visible;
            state.delegate_mut().logical_count = logical_count;
            state.delegate_mut().hidden = hidden;
            state.delegate_mut().frozen_column = frozen_column;
            state.delegate_mut().reordered = reordered;
            state.delegate_mut().has_selection = has_selection;
            state.delegate_mut().headers = headers;
            state.delegate_mut().temporal = temporal_columns;
            state.delegate_mut().jumps = jumps;
            state.delegate_mut().cell_dirty = cell_dirty;
            state.delegate_mut().row_dirty = row_dirty;
            state.delegate_mut().write_reason = write_reason;
            state.delegate_mut().row_count = row_count;
            state.delegate_mut().sort = sort;
            state.delegate_mut().fk = fk;
            state.delegate_mut().unresolved = unresolved;
            state.delegate_mut().has_more = has_more;
            state.delegate_mut().loading = loading;
            state.delegate_mut().find_hits = find_hits;
            state.delegate_mut().find_current = find_current;
            state.delegate_mut().row_ids = row_ids;
            state.refresh(cx);
            // 比较整份选择（行/列/单元格）而不只是 selected_cell：表格为行号列留下的列模式
            // 即使焦点没变也要复位，否则 # 整列会继续画激活底色。
            match focus {
                Some((row, column)) if state.selection() != TableSelection::Cell(row, column) => {
                    state.set_selected_cell(row, column, cx);
                    echoed = Some((row, column));
                }
                None if state.selection() != TableSelection::None => state.clear_selection(cx),
                _ => {}
            }
        });
        self.echo_cells.extend(echoed);
        // 回声表只用来认自己发出去的事件，留最近几条就够。
        if self.echo_cells.len() > 8 {
            let drop = self.echo_cells.len() - 8;
            self.echo_cells.drain(..drop);
        }
        // 列的显隐、顺序、冻结与列宽改变后都会走到这里：顺手按表记下列布局。
        self.persist_column_layout();
    }

    /// 列布局的归属：只有表数据页按“连接 + 库 + schema + 表”记忆，查询结果不记。
    fn layout_key(&self) -> Option<crate::state::ColumnLayoutKey> {
        let target = &self.session.target;
        (self.session.mode == GridMode::Table && !target.table.is_empty()).then(|| crate::state::ColumnLayoutKey {
            connection_id: target.connection_id.clone(),
            database: target.database.clone(),
            schema: target.schema.clone(),
            table: target.table.clone(),
        })
    }

    /// 换到另一张表：读出它记住的列布局，等列读回来时按新列对齐套用。
    fn restore_column_layout(&mut self) {
        let Some(key) = self.layout_key() else {
            self.saved_layout = None;
            return;
        };
        let stored = self.services.state.column_layouts().get(&key);
        self.saved_layout = Some((key, stored.clone().unwrap_or_default()));
        self.session.stage_column_layout(stored);
    }

    /// 当前列布局变了就记下来：内存立即更新，文件在后台原子写入。
    /// 换表后列还没读回来（快照仍是上一张表）或已保存布局还没套用时不记，免得用旧列覆盖记忆。
    fn persist_column_layout(&mut self) {
        let Some(key) = self.layout_key() else {
            return;
        };
        if self.session.layout_pending() || self.session.stale_target() || self.session.column_names().is_empty() {
            return;
        }
        let layout = self.session.column_layout();
        if self.saved_layout.as_ref().is_some_and(|(saved_key, saved)| *saved_key == key && *saved == layout) {
            return;
        }
        self.saved_layout = Some((key.clone(), layout.clone()));
        let store = Arc::clone(self.services.state.column_layouts());
        if let Some((revision, bytes)) = store.put(key, layout) {
            runtime().spawn_blocking(move || {
                let _ = store.write_revision(revision, &bytes);
            });
        }
    }
}

/// 复制菜单与导出菜单里的格式。
const COPY_FORMATS: [(session::CopyFormat, IconName); 5] = [
    (session::CopyFormat::TsvHeader, IconName::Table),
    (session::CopyFormat::Csv, IconName::FileText),
    (session::CopyFormat::Json, IconName::Braces),
    (session::CopyFormat::Insert, IconName::Code),
    (session::CopyFormat::Markdown, IconName::FileCode),
];

/// 工具栏按钮右上角的小徽标：计数或短标记。
fn corner_badge(id: &'static str, text: SharedString, tip: Option<SharedString>, p: &Palette) -> gpui_kit::AnyElement {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .test_support()
        .absolute()
        .top(px(-Space::XXS))
        .right(px(-Space::XXS))
        .min_w(px(TOOLBAR_BADGE_SIZE))
        .h(px(TOOLBAR_BADGE_SIZE))
        .px(px(Space::XXS))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(p.accent)
        .text_color(p.on_accent)
        .text_size(px(TypeScale::XS))
        .when_some(tip, |this, tip| this.tooltip_text(tip))
        .child(text)
        .into_any_element()
}

/// 工具条窄于它时，新增行与表结构只留图标。
const TOOLS_COMPACT_BELOW: f32 = 660.;
/// 再窄（分屏里的一侧）时，删除行也只留图标。
const TOOLS_TIGHT_BELOW: f32 = 480.;

/// 网格行高与表头高：紧凑 24 / 标准 28 / 宽松 36，比列表行更密，一屏多看几行数据。
/// 正文行与表头行共用这一份值，换密度时一起变。
fn row_height(m: kit::Metrics) -> Pixels {
    px(m.grid_row_h())
}

/// 单元格左右内边距：比分栏内边距小一档（紧凑 8 / 标准 10 / 宽松 14），右对齐的数字与下一列的文字之间隔得开。
/// 上下由行高与垂直居中决定，不再叠一层裸间距。列宽测量与自适应也读它。
fn cell_padding(m: kit::Metrics) -> gpui_kit::Edges<Pixels> {
    let horizontal = px(m.pane_pad() - Space::XXS);
    gpui_kit::Edges { top: px(0.), bottom: px(0.), left: horizontal, right: horizontal }
}

/// 单元格的悬停提示：长文本截断后仍能看到整段值；大值/二进制指向查看面板；
/// NULL 与空字符串不给提示（它们本身已经有自己的画法）。
/// 格子的悬停提示。文本只在可能显示不全时才提示（多行，或估算宽度放不进这一列）：
/// 每格都弹出和格子里一模一样的字，扫过表格时只是噪音。估算偏宽，宁可多提示。
fn cell_tooltip(locale: Locale, kind: session::CellKind, text: &str, column_width: f32) -> Option<SharedString> {
    match kind {
        session::CellKind::Text if !text.is_empty() && text_may_clip(text, column_width) => Some(SharedString::from(text.to_owned())),
        session::CellKind::Large | session::CellKind::Binary => Some(SharedString::from(i18n::text(locale, "grid.value.openFullHint"))),
        _ => None,
    }
}

fn text_may_clip(text: &str, column_width: f32) -> bool {
    if text.contains('\n') || text.chars().count() > 80 {
        return true;
    }
    // 估算按 13px 字号的字宽；留出左右内边距和一点余量（粗体、宽字形）。
    session::text_width_estimate(text, 7.8) * 1.1 + 20.0 > column_width
}

fn dirty_mark(state: session::CellDirty) -> u8 {
    match state {
        session::CellDirty::Clean => 0,
        session::CellDirty::Inserted => 1,
        session::CellDirty::Updated => 2,
        session::CellDirty::Deleted => 3,
    }
}

/// 格子的元素 id：稳定行键 + 表格列号（含行号列）。
fn cell_key_id(row_key: u64, col_ix: usize) -> gpui_kit::ElementId {
    gpui_kit::ElementId::named_usize(format!("grid-cell-{row_key:x}"), col_ix)
}

/// 行 id 压成元素 id 用的数字键；同一行无论排在第几位都得到同一个键。
fn stable_row_key(row_id: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    row_id.hash(&mut hasher);
    hasher.finish()
}

fn row_is_dirty(grid: &SharedGrid, row: usize) -> bool {
    (0..grid.column_names().len()).any(|column| grid.cell_dirty_state(row, column) != session::CellDirty::Clean)
}

/// 结构里带回来的真实外键；没有读到时给空表，界面因此不会显示不适用的入口。
/// 查询结果“解锁过”的身份：连接、库与语句原文。换库或改语句都算另一份结果。
/// 不含模式与表名：定位成功后会话会把它们补成实际表，重新显示时还没有。
fn unlock_key(target: &GridTarget, sql: &str) -> String {
    format!("{}\u{1f}{}\u{1f}{}", target.connection_id, target.database, sql)
}

fn foreign_keys_of(dto: &SchemaDto) -> Vec<ForeignKeyInfo> {
    dto.foreign_keys
        .as_ref()
        .map(|keys| {
            keys.iter()
                .map(|key| ForeignKeyInfo {
                    name: key.name.clone(),
                    columns: key.columns.clone(),
                    ref_schema: key.ref_schema.clone(),
                    ref_table: key.ref_table.clone(),
                    ref_columns: key.ref_columns.clone(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn count_of(request: &PageRequest) -> CountRequest {
    CountRequest {
        table: TableRef {
            connection_id: request.table.connection_id.clone(),
            database: request.table.database.clone(),
            schema: request.table.schema.clone(),
            table: request.table.table.clone(),
            engine: request.table.engine.clone(),
            include_foreign_keys: false,
        },
        filters: request
            .filters
            .iter()
            .map(|filter| FilterArg {
                column: filter.column.clone(),
                op: filter.op.clone(),
                value: filter.value.clone(),
                second: filter.second.clone(),
                values: filter.values.clone(),
            })
            .collect(),
        search: request.search.clone(),
        filter_expression: request.filter_expression.clone(),
    }
}

use crate::ui::kit::stack_frame;

/// 条件行里的列名：太长就截断成可辨认的前缀，完整名字走悬停提示。
fn shorten_column(name: &str) -> String {
    const LIMIT: usize = 24;
    if name.chars().count() <= LIMIT {
        return name.to_owned();
    }
    let head = name.chars().take(LIMIT - 1).collect::<String>();
    format!("{head}…")
}

/// 筛选区里的说明行：非法原因或模式说明。整行占满并换行，长错误不会被裁成半句。
fn filter_note(id: &'static str, text: String, color: gpui_kit::Hsla) -> gpui_kit::AnyElement {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .w_full()
        .flex()
        .items_start()
        .gap(px(4.))
        .text_size(px(TypeScale::SM))
        .text_color(color)
        .child(div().flex_none().mt(px(1.)).child(kit::icon(IconName::Info, 12., color)))
        .child(div().flex_1().min_w(px(0.)).child(SharedString::from(text)))
        .into_any_element()
}

/// 换侧时随查询标签一起搬走的结果上下文。
pub(crate) struct DetachedContexts {
    contexts: Vec<(String, session::GridContextSnapshot)>,
    unlocked: std::collections::HashSet<String>,
}

impl Render for GridPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 编辑请求在绘制阶段落地，才能创建输入状态、写入文本并把焦点交给它。
        // 记录面板的就地暂存和网格原位编辑一样，要等绘制阶段才拿得到 Window。
        if let Some((row_id, column)) = self.pending_record.take() {
            self.begin_record_edit(&row_id, column, window, cx);
        }
        // 表格自己换了选择（单击别的格子）时正在编辑：先把输入写进待提交修改，再处理新的编辑请求。
        if std::mem::take(&mut self.pending_settle) {
            let _ = self.settle_edit(cx);
        }
        // 变更预览是模态：新增行留下的“进入编辑”请求不能在预览打开后把键盘抢回格子。
        if self.session.preview_open() {
            self.pending_edit = None;
        }
        if let Some(pending) = self.pending_edit.take() {
            self.begin_edit(pending, window, cx);
        } else if std::mem::take(&mut self.pending_batch) {
            self.begin_batch_edit(window, cx);
        } else if std::mem::take(&mut self.pending_viewer) {
            // 行头双击等表格事件只记下意图，绘制阶段再打开查看并读取原值。
            let _ = self.command("grid-value-open", cx);
        } else if self.edit_target.is_none() && std::mem::take(&mut self.refocus) && !self.background {
            window.focus(&self.grid_focus, cx);
        }
        // 预览一打开就把键盘交给模态：Enter / Esc 由它处理，不会被编辑框或表格吞掉。
        // 不在当前侧时先留着，换回来再给，不从另一侧抢走键盘。
        if (self.session.preview_open() || self.discard_count.is_some()) && !self.background && std::mem::take(&mut self.focus_preview) {
            window.focus(&self.preview_focus, cx);
            self.refocus = false;
        }
        // 行头/列头选择和表格回声只改会话，不一定走 sync_table；绘制前把矩形推给格子画法，
        // 否则高亮会落后复制和统计一步。只写字段、不 notify，本帧的表格紧接着就按新值画。
        let selected = SelectionPaint { regions: self.session.selection_regions(), holes: self.session.selection_holes() };
        if self.table.read(cx).delegate().selected != selected {
            self.table.update(cx, |state, _| state.delegate_mut().selected = selected);
        }
        // 单格编辑原位进行：输入框画在被编辑的格子里；选区设值仍用底部编辑栏。
        let editing = self
            .edit_target
            .as_ref()
            .filter(|target| target.cells.is_empty())
            .and_then(|target| self.session.row_index(&target.row_id).map(|row| (row, target.column)));
        if self.table.read(cx).delegate().editing != editing {
            self.table.update(cx, |state, cx| {
                state.delegate_mut().editing = editing;
                cx.notify();
            });
        }
        // 单元格内编辑器的锚定面板：每帧重建，交给正在编辑的那一格画在它下方。
        let edit_panel = if editing.is_some() { self.build_edit_panel(&Palette::of(cx), &cx.entity(), window, cx) } else { None };
        let edit_actions = editing.map(|(_, column)| EditActions {
            // 日期时间选择器里已经有“设为 NULL”。
            null: self.session.column_nullable(column) && self.edit_temporal_kind(column).is_none(),
            default: self.session.column_has_default(column),
        });
        self.table.update(cx, |state, _| {
            let delegate = state.delegate_mut();
            delegate.edit_panel = edit_panel;
            delegate.edit_actions = edit_actions;
        });
        // 自适应列宽要用窗口量字宽：表格量完发出列宽事件，会话按逻辑列记下新宽度。
        let fits = std::mem::take(&mut self.pending_fit);
        let fitted = !fits.is_empty();
        for logical in fits {
            if let Some(display) = self.session.logical_to_display(logical) {
                // 此时 GridPane 正在 render，delegate 不能再读 owner；先准备有界候选。
                let texts = self.session.fit_column_labels(logical);
                self.table.update(cx, |state, cx| {
                    state.delegate_mut().fit_labels = Some((logical, texts));
                    let _ = state.fit_col(display + 1, window, cx);
                    state.delegate_mut().fit_labels = None;
                });
            }
        }
        if fitted {
            // 量出的宽度经列宽事件送回 apply_table_event 并在那里落盘；这里先把同一轮里已有的布局变化记下（相同则跳过）。
            self.persist_column_layout();
        }
        // 行号列的事件只把表格切进列/行模式就返回了；事件回调不能重入表格，这里在绘制前
        // 按会话焦点复位，本帧的 # 列、行头和键盘模式都回到单元格选择。
        if std::mem::take(&mut self.table_resync) {
            self.resync_table_selection(cx);
        }
        // 切窗口、点别的面板：焦点从网格内移到网格外时结束拖选，已选矩形保留。
        // 表格自己拿焦点也算在网格内，正常点击和方向键不会被误判成失焦。
        let focus_inside = self.grid_focus.is_focused(window) || self.table.read(cx).focus_handle(cx).is_focused(window);
        if self.press.is_some() && self.focus_inside && !focus_inside {
            self.press = None;
        }
        self.focus_inside = focus_inside;
        // 鼠标框选与键盘移动都标出选区内的当前单元格。
        let ring = if focus_inside { self.session.focus_cell() } else { None };
        if self.table.read(cx).delegate().focus_ring != ring {
            self.table.update(cx, |state, cx| {
                state.delegate_mut().focus_ring = ring;
                cx.notify();
            });
        }
        let current = self.session.focus_cell();
        if self.table.read(cx).delegate().current != current {
            self.table.update(cx, |state, cx| {
                state.delegate_mut().current = current;
                cx.notify();
            });
        }
        let start = self.table.read(cx).delegate().visible_start;
        if self.table.read(cx).delegate().visible_seen {
            // 先把屏幕上真实放得下的行数交给会话：翻页步长、可见窗口和滚动钳制都用这一份，
            // 不再让会话里那份默认行数和实际窗口对不上。
            let visible_len = self.table.read(cx).delegate().visible_len;
            if visible_len > 0 && visible_len != self.session.viewport_rows() {
                self.session.set_viewport(visible_len);
            }
            // 滚动换行后指针下的格子已经不是拖选起点的邻居：结束拖拽，保留已选矩形。
            if start != self.visible_start {
                self.visible_start = start;
                self.press = None;
            }
            self.session.scroll_to(start);
        }
        let p = Palette::of(cx);
        // 行高、表头与工具条高度跟随外壳密度（规范 S7.2：网格行 紧凑 26 / 标准 32）。
        let m = kit::Metrics::of(cx);
        let entity = cx.entity();
        let range = SharedString::from(self.session.range_text());
        let banner = SharedString::from(self.session.banner());
        let loading = self.loading_more || self.fetching;
        // 各区域在各自不内联的函数里搭建：未优化构建不复用栈槽，整块写在一个函数里时单帧约 700 KB，
        // 网格又画在查询页/表数据页的布局递归深处，叠上记录视图会撑爆 Windows 主线程默认 1 MB 栈。
        self.sync_record_dock();
        if std::mem::take(&mut self.clear_record_search) {
            self.record_search.update(cx, |state, cx| state.set_value("", window, cx));
        }
        if self.record_search_locale.replace(self.locale) != Some(self.locale) {
            let hint = i18n::text(self.locale, "grid.record.search");
            self.record_search.update(cx, |state, cx| state.set_placeholder(hint, window, cx));
        }
        self.sync_record_list(window, cx);
        self.follow_expanded_values(cx);
        self.follow_focused_value(cx);
        self.sync_format_viewer(window, cx);
        let in_head = self.tools_in_head && self.session.mode == GridMode::Query;
        let tools = if in_head {
            self.sync_search(window, cx);
            None
        } else {
            self.render_tools(loading, &p, m, &entity, window, cx)
        };
        let find_bar = self.render_find_bar(&p, m, &entity, window, cx);
        if std::mem::take(&mut self.focus_find) {
            // ⌘F / 工具栏按钮：查找栏一出现，光标就在输入框里。
            if let Some(search) = self.search.clone() {
                let handle = search.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
                self.refocus = false;
            }
        }
        let filters_strip = self.render_filters(&p, &entity, window, cx);

        let mut column = div()
            .id("shared-grid")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(p.surface)
            .key_context("Grid")
            .track_focus(&self.grid_focus)
            // Tab / Shift+Tab：网格里逐格移动选择；走到边界就把这个键还给外壳的焦点遍历。
            .on_action(cx.listener(|this, _: &GridNextCell, window, cx| {
                this.step_cell(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &GridPrevCell, window, cx| {
                this.step_cell(false, window, cx);
            }))
            // ⌘F / Ctrl+F（快捷键注册表里的 grid-find）：展开查找栏并聚焦；已展开时同样把焦点交回输入框。
            .on_action(cx.listener(|this, _: &GridFind, _, cx| {
                this.open_find(cx);
            }))
            .on_key_down(cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                if this.discard_count.is_some() {
                    cx.stop_propagation();
                    return;
                }
                let key = event.keystroke.key.as_str();
                let key = match key {
                    "arrowup" => "up",
                    "arrowdown" => "down",
                    "arrowleft" => "left",
                    "arrowright" => "right",
                    other => other,
                };
                if let Some(at) = this.suppress_enter.take() {
                    if key == "enter" && at.elapsed() < ENTER_ECHO_WINDOW {
                        cx.stop_propagation();
                        return;
                    }
                }
                // 焦点在查找框里：Enter/↑/↓ 由查找栏自己处理（上一处/下一处），不能再落到网格上变成“编辑格子”。
                // Esc 收起查找栏：高亮清除，关键字留在输入框里。
                if this.find_open && this.search.as_ref().is_some_and(|search| search.read(cx).focus_handle(cx).is_focused(window)) {
                    if key == "escape" {
                        cx.stop_propagation();
                        this.close_find(cx);
                    }
                    return;
                }
                // 详情的字段搜索：Esc 清掉关键字并把键盘还给表格，其他键归输入框。
                if this.record_open && this.record_search.read(cx).focus_handle(cx).is_focused(window) {
                    if key == "escape" {
                        cx.stop_propagation();
                        this.clear_record_search = true;
                        this.refocus = true;
                        cx.notify();
                    }
                    return;
                }
                // 字段选择器开着：按键归它的搜索框（Delete 等不能落到网格命令上）。
                if this.column_picker.is_some() {
                    return;
                }
                // 展开编辑弹窗开着：按键归弹窗里的编辑器，Esc 取消并回到行内编辑。
                if this.expand.is_some() {
                    if key == "escape" {
                        cx.stop_propagation();
                        this.close_expand(window, cx);
                    }
                    return;
                }
                // 文本输入接管字符、光标、选区、粘贴和撤销，这里只处理取消编辑与“设为 NULL/空字符串/默认值”。
                if this.edit_target.is_some() {
                    if key == "escape" {
                        cx.stop_propagation();
                        this.cancel_edit();
                        cx.notify();
                    } else if let Some(id @ ("grid-set-null" | "grid-set-empty" | "grid-set-default")) =
                        grid_shortcut(key, event.keystroke.modifiers.secondary(cx), event.keystroke.modifiers.shift)
                    {
                        cx.stop_propagation();
                        let _ = this.command(id, cx);
                        cx.notify();
                    }
                    return;
                }
                // 记录面板的就地暂存：Esc 取消，其它键交给字段输入框自己处理。
                if this.record_edit.is_some() {
                    if key == "escape" {
                        cx.stop_propagation();
                        this.cancel_record_edit(cx);
                        return;
                    }
                    if !this.grid_focus.is_focused(window) {
                        return;
                    }
                    // 键盘已经回到表格：方向键、Enter 归表格，没写完的字段与换行时一样放下；复制、保存等组合键不动它。
                    if !event.keystroke.modifiers.modified() {
                        this.cancel_record_edit(cx);
                    }
                }
                // 键盘在工具栏、详情、改动栏或预览的按钮与输入框上：不带组合键的按键归那个控件。
                // 否则回车变成编辑单元格，停在预览的“取消”上按回车会变成确认写入。
                let on_sheet = this.grid_focus.is_focused(window) || this.table.read(cx).focus_handle(cx).is_focused(window) || this.preview_focus.is_focused(window);
                if !on_sheet && key != "escape" && !event.keystroke.modifiers.secondary(cx) && !event.keystroke.modifiers.alt {
                    return;
                }
                if key == "enter" && this.session.preview_open() {
                    cx.stop_propagation();
                    this.preview_enter(cx);
                    cx.notify();
                    return;
                }
                if key == "escape" {
                    // 网格自己处理了的 Esc（关预览、关查看面板）到此为止，不再冒泡让宿主再做一件事（例如退出全屏）。
                    if this.session.preview_open() {
                        cx.stop_propagation();
                        this.cancel_preview(cx);
                        this.refocus = true;
                    } else if this.session.viewer().is_some() {
                        // 关闭查看面板后键盘回到网格，方向和 Enter 仍然可用。
                        cx.stop_propagation();
                        this.session.close_value();
                        this.refocus = true;
                        cx.notify();
                    } else if this.record_open && this.record_docked == Some(false) {
                        // 浮着的详情盖住了右边几列：Esc 先收起它。
                        cx.stop_propagation();
                        let _ = this.command("grid-record-close", cx);
                    } else if this.escape_to_host {
                        // 宿主接手：选区保持不变，Esc 冒泡出去。
                    } else {
                        this.session.clear_selection();
                        this.sync_table(cx);
                        this.table.update(cx, |state, cx| state.clear_selection(cx));
                    }
                    return;
                }
                let table_focused = this.table.read(cx).focus_handle(cx).is_focused(window);
                // 方向键、Home/End 和 PageUp/PageDown 都走同一条会话移动路径；滚动跟在焦点后面。
                if matches!(key, "up" | "down" | "left" | "right" | "home" | "end" | "pageup" | "pagedown") {
                    // 表格自身已移动过一次时不要再移动；Shift 没有绑定，由这里扩展选区。
                    if table_focused && !event.keystroke.modifiers.shift {
                        return;
                    }
                    this.session.move_key(key, event.keystroke.modifiers.shift);
                    this.sync_table(cx);
                    this.scroll_focus_into_view(cx);
                } else if key == "enter" {
                    // Enter 是写入口（和快捷键帮助里的 "Enter / F2" 一致）：可写格直接进编辑，
                    // 只读格退化为查看完整值并说明原因。Ctrl/Cmd+Enter 才是显式的查看完整值。
                    cx.stop_propagation();
                    if event.keystroke.modifiers.secondary(cx) {
                        let _ = this.command("grid-value-open", cx);
                    } else {
                        let _ = this.command("edit-cell", cx);
                    }
                    cx.notify();
                } else if let Some(id) = grid_shortcut_with(key, event.keystroke.modifiers.secondary(cx), event.keystroke.modifiers.alt, event.keystroke.modifiers.shift) {
                    cx.stop_propagation();
                    let _ = this.command(id, cx);
                    cx.notify();
                }
            }))
            .child(self.tools_width_probe(&entity))
            .children(tools)
            .children(find_bar)
            .children(self.render_read_error(&p, m, &entity))
            .children(filters_strip)
            .child(div().id("grid-range").hidden().child(range))
            .child(div().id("grid-banner").hidden().child(banner));
        column = column.child(self.render_grid_body(loading, &p, m, &entity, cx)).children(self.render_changes_bar(&p, m, &entity)).children(self.render_query_strip(loading, &p, m, &entity));
        if self.has_page_controls() {
            column = column.child(self.render_page_footer(loading, &p, m, &entity));
        }
        if let Some(bar) = self.render_edit_bar(&p, &entity) {
            column = column.child(bar);
        }
        column = column.children(self.render_value_viewer(&p, &entity, cx));
        if let Some(preview) = self.render_preview(&p, &entity, cx) {
            column = column.child(preview);
        }
        if let Some(expand) = self.render_expand(&p, &entity) {
            column = column.child(expand);
        }
        column
            .children(self.render_discard(&p, &entity))
            .children(self.render_column_picker(window, cx))
            .children(self.render_column_manager(window, cx))
    }
}

impl GridPane {
    /// 详情里打开的完整值跟着当前格走：换行、排序、翻页之后不能还停在旧格子上。
    /// 只有预览的格子等焦点停稳才去读原值，按住方向键不会逐行发读取。
    fn follow_focused_value(&mut self, cx: &mut Context<Self>) {
        if !self.record_open || self.session.viewer_state().is_none() {
            return;
        }
        let Some((row, column)) = self.session.focus_cell().filter(|cell| self.session.viewer_cell() != Some(*cell)) else {
            return;
        };
        self.session.open_value(row, column);
        if !self.session.needs_full(row, column) || self.session.full_text_at(row, column).is_some() {
            return;
        }
        let opened = self.session.viewer_state().map(|state| (state.row_id.clone(), state.column_name.clone()));
        cx.spawn(async move |view, cx| {
            cx.background_executor().timer(FOLLOW_READ_DELAY).await;
            let _ = view.update(cx, |this, cx| {
                let current = this.session.viewer_state().map(|state| (state.row_id.clone(), state.column_name.clone()));
                if current != opened {
                    return;
                }
                if let Some(cell) = this.session.viewer_cell() {
                    let reads = this.session.begin_full_cells(&[cell]);
                    this.start_full_reads(reads, None, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 把当前查看格交给 FormatViewer。同一格的草稿保留；完整值到达后才替换。
    #[inline(never)]
    fn sync_format_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.session.viewer_state().cloned() else {
            self.format_viewer = None;
            self.format_subscription = None;
            self.format_stamp = None;
            return;
        };
        let Some(shown) = self.session.viewer() else {
            self.format_viewer = None;
            self.format_subscription = None;
            self.format_stamp = None;
            return;
        };
        let stamp = (state.row_id.clone(), state.column_name.clone(), state.phase, self.locale);
        if let (Some(viewer), Some(previous)) = (&self.format_viewer, self.format_stamp.clone()) {
            if previous.0 == stamp.0 && previous.1 == stamp.1 && previous.2 == stamp.2 && previous.3 == stamp.3 {
                return;
            }
            if previous.0 == stamp.0 && previous.1 == stamp.1 && previous.3 == stamp.3 && stamp.2 == CellPhase::Full && previous.2 != CellPhase::Full {
                let text = if shown.body.is_empty() { shown.label.clone() } else { shown.body };
                viewer.update(cx, |view, cx| view.replace_full(text, None, window, cx));
                self.format_stamp = Some(stamp);
                return;
            }
            if previous.0 == stamp.0 && previous.1 == stamp.1 && previous.2 == stamp.2 && previous.3 != stamp.3 {
                viewer.update(cx, |view, cx| view.set_locale(self.locale, window, cx));
                self.format_stamp = Some(stamp);
                return;
            }
        }
        let spec = self.viewer_spec(&state, &shown);
        let viewer = cx.new(|cx| FormatViewer::new(spec, window, cx));
        self.format_subscription = Some(cx.subscribe(&viewer, |this, _, event: &FormatViewerEvent, cx| match event {
            FormatViewerEvent::LoadFull => {
                let _ = this.command("grid-value-retry", cx);
            }
            FormatViewerEvent::Close => {}
            FormatViewerEvent::Commit(text) => {
                let Some((row, column)) = this.session.viewer_cell() else {
                    return;
                };
                // 截断预览和两种信封都不能写回；非法 JSON 由暂存校验拦住，草稿留在查看器里。
                if this.session.needs_full(row, column) || text.contains('\u{1}') {
                    return;
                }
                let Some(row_id) = SharedGrid::row_id(&this.session, row).map(str::to_owned) else {
                    return;
                };
                let gate = this.session.stage_text_by_id(&row_id, column, Some(text.clone()));
                this.set_gate_notice(gate);
                this.sync_table(cx);
                cx.notify();
            }
        }));
        self.format_viewer = Some(viewer);
        self.format_stamp = Some(stamp);
    }

    fn viewer_spec(&self, state: &session::ViewerState, shown: &session::ShownCell) -> ViewerSpec {
        let (row, column) = self.session.viewer_cell().unwrap_or((0, 0));
        // open_value 在没有完整值缓存时一律标成 Preview。那只是“还没另读”，
        // 不是截断。只有真信封（\u{1}t / \u{1}b）才锁住编辑。
        let truncated = shown.preview || self.session.needs_full(row, column);
        let truncation = truncation_for_open_cell(
            state.phase,
            truncated,
            self.session.preview_total(row, column).unwrap_or(0),
            self.session.can_reread(row),
            &state.message,
        );
        let text = if shown.kind == session::CellKind::Null {
            String::new()
        } else if !shown.body.is_empty() {
            shown.body.clone()
        } else if state.phase == CellPhase::Full {
            shown.label.clone()
        } else {
            shown.body.clone()
        };
        ViewerSpec {
            text,
            column_hint: Some(state.column_name.clone()),
            type_hint: self.session.column_type(column).map(str::to_owned),
            bytes: None,
            truncation,
            mode: if self.session.write_reason(row, column).is_empty() { EditMode::Editable } else { EditMode::ReadOnly },
            locale: self.locale,
        }
    }

    /// 换了结果要清掉的查找文字，以及每帧对齐连接状态：失去连接的整表筛选退回已读取行，查找栏收起时同样要对齐。
    fn sync_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let search = self.search_input(window, cx);
        if std::mem::take(&mut self.clear_search) {
            search.update(cx, |state, cx| state.set_value("", window, cx));
        }
        let _ = self.sync_find_scope();
    }

    /// 工具条（一行）：左边是“找什么”——查找、筛选、当前排序；右边是“在哪儿、能做什么”——
    /// 只读标记、行范围与翻页、新增/删除行、刷新、记录视图。
    /// 复制、设为 NULL、复制为新行、外键跳转这些按格子发生的动作放在右键菜单与快捷键里，
    /// 不在工具条上摆一排无字图标；未提交修改有自己的一条（见 render_changes_bar）。
    #[inline(never)]
    fn render_tools(&mut self, loading: bool, p: &Palette, m: kit::Metrics, entity: &Entity<GridPane>, window: &mut Window, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        self.sync_search(window, cx);
        let table_mode = self.session.mode == GridMode::Table;
        // 工具已经画进外壳的上下文栏：这一行只剩返回入口和生效中的整表筛选、排序，一样都没有就不占地方。
        let in_bar = self.tools_in_bar();
        let server_filter = self.session.find_scope() == FindScope::Server && !self.session.find_text().trim().is_empty();
        if in_bar && self.return_label().is_none() && !server_filter && self.session.sort_text().is_none() {
            return None;
        }
        let mut left = div().id("grid-tools-left").flex().flex_wrap().items_center().gap(px(Space::XS)).min_w(px(0.));
        // 从别的记录跳过来的：回去的入口排在最前面，不靠快捷键也找得到。
        if let Some(name) = self.return_label() {
            let label = i18n::fill(&i18n::text(locale, "grid.fk.back"), &[("name", name)]);
            left = left.child(
                div()
                    .id("grid-return-slot")
                    .flex_none()
                    .max_w(px(RETURN_MAX_W))
                    .child(kit::tool_button("grid-fk-return", Some(IconName::ArrowLeft), SharedString::from(label.clone()), pane_click(entity, "grid-fk-return")).tooltip(SharedString::from(label))),
            );
        }
        if !in_bar {
            left = left.child(self.render_find_slot(p, entity));
            left = left.child(self.render_filter_slot(true, entity)).children(self.render_columns_slot(true, p, entity));
        }
        // 整表筛选（服务器范围的关键字）是筛选，不是查找：单独一枚筛选标签，点 × 退回只在已读取行里查找。
        if server_filter {
            let label = i18n::fill(&i18n::text(locale, "grid.find.serverChip"), &[("text", self.session.find_text().trim())]);
            left = left.child(
                div()
                    .id("grid-server-filter-chip")
                    .debug_selector(|| "grid-server-filter-chip".to_owned())
                    .test_support()
                    .flex()
                    .items_center()
                    .gap(px(Space::XXS))
                    .h(px(m.control_h))
                    .max_w(px(ControlSize::PICKER_MIN_W))
                    .pl(px(Space::MD))
                    .pr(px(Space::XXS))
                    .rounded(px(Radius::CONTROL))
                    .bg(p.accent_soft)
                    .text_size(px(TypeScale::XS))
                    .text_color(p.accent_text)
                    .child(kit::icon(IconName::ListFilter, 12., p.accent_text))
                    .child(div().min_w(px(0.)).truncate().child(SharedString::from(label)))
                    .child(kit::icon_button("grid-server-filter-clear", IconName::X, t("grid.find.serverClear"), {
                        let entity = entity.clone();
                        move |_, _, cx| {
                            entity.update(cx, |pane, cx| {
                                pane.set_find_scope(FindScope::Loaded, cx);
                            });
                        }
                    }).xsmall()),
            );
        }
        left = left.children(self.render_sort_chip(p, entity));

        let tools = div()
            .id("grid-tools")
            .test_support()
            .relative()
            .flex_none()
            .min_h(px(if table_mode { m.tools_h() } else { m.bar_h() }))
            .py(px(if table_mode { Space::XS } else { Space::XXS }))
            .px(px(Space::MD))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(Space::SM))
            .bg(p.surface)
            .border_b_1()
            .border_color(p.line_soft)
            .child(left)
            .when(!self.has_page_controls(), |this| this.child(self.render_tools_status(loading, p, entity)))
            .when(!in_bar, |this| this.child(self.render_tools_actions(self.tools_compact(), self.tools_compact(), p, entity)));
        Some(tools.into_any_element())
    }

    /// 外壳每帧告知表数据页的工具画在哪里；变了返回 true。
    pub fn set_tools_place(&mut self, place: ToolsPlace) -> bool {
        std::mem::replace(&mut self.tools_place, place) != place
    }

    /// 工具此刻在外壳的上下文栏里。离线空表仍用自己的一行，那里还要说明为什么没有数据。
    pub fn tools_in_bar(&self) -> bool {
        self.tools_place == ToolsPlace::Bar && self.session.mode == GridMode::Table && self.has_page_controls()
    }

    /// 上下文栏里紧跟目标的一组：查找、筛选、列。
    pub fn render_bar_tools(&self, p: &Palette, entity: &Entity<GridPane>) -> Vec<gpui_kit::AnyElement> {
        let mut items = vec![self.render_find_slot(p, entity), self.render_filter_slot(true, entity)];
        items.extend(self.render_columns_slot(true, p, entity));
        items
    }

    /// 上下文栏靠右的一组：新增、删除行带文字，其余是图标。
    pub fn render_bar_actions(&self, p: &Palette, entity: &Entity<GridPane>) -> gpui_kit::AnyElement {
        self.render_tools_actions(false, true, p, entity)
    }

    /// 查找按钮：展开时高亮；整表关键字仍生效时带计数徽标，免得把筛过的结果当成全部数据。
    #[inline(never)]
    fn render_find_slot(&self, p: &Palette, entity: &Entity<GridPane>) -> gpui_kit::AnyElement {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        // 查找栏默认收起（R10）：工具栏只放一个紧凑查找图标按钮。展开时按钮高亮；收起但仍有生效的关键字或筛选时
        // 按钮带计数徽标并说明“显示的不是全部行”，免得把筛过的结果当成全部数据。
        // 查找按钮的徽标只计整表关键字；筛选条件由筛选按钮自己的徽标说明，同一个数不在两处重复（R14）。
        let active = self.find_badge_count();
        let find_tip = SharedString::from(match crate::app::keymap::shortcut("grid-find").map(|shortcut| shortcut.chord()).filter(|chord| !chord.is_empty()) {
            Some(chord) => format!("{}  {}", i18n::text(locale, "grid.find.toggle"), crate::app::keymap::display_chord(chord)),
            None => i18n::text(locale, "grid.find.toggle"),
        });
        let find_button = kit::icon_button("grid-find-toggle", IconName::Search, t("grid.action.search"), pane_click(entity, "grid-find-toggle"))
            .tooltip(find_tip)
            .selected(self.find_open);
        let mut find_slot = div().id("grid-find-slot").debug_selector(|| "grid-find-slot".to_owned()).relative().flex_none().child(find_button);
        if active > 0 {
            find_slot = find_slot.child(corner_badge("grid-find-badge", SharedString::from(active.to_string()), Some(t("grid.find.active")), p));
        }
        find_slot.into_any_element()
    }

    /// 筛选按钮：有条件或展开着时高亮。
    #[inline(never)]
    fn render_filter_slot(&self, labeled: bool, entity: &Entity<GridPane>) -> gpui_kit::AnyElement {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let visual_filters = self.session.filters().len();
        let sql_filter = self.has_sql_filter();
        let has_filter = visual_filters > 0 || sql_filter;
        // 按钮只用高亮表示有条件；是哪些条件，展开时看筛选栏，折叠时看下面那一行标签，不再另外计数。
        let on = has_filter || self.filters_shown();
        let click = pane_click(entity, "grid-filter-toggle");
        let filter_button = if labeled {
            kit::tool_button("grid-filter-add", Some(IconName::ListFilter), t("grid.action.filter"), click).tooltip(t("grid.action.filterHint")).selected(on).into_any_element()
        } else {
            kit::icon_button("grid-filter-add", IconName::ListFilter, t("grid.action.filter"), click).tooltip(t("grid.action.filterHint")).selected(on).into_any_element()
        };
        div().id("grid-filter-slot").debug_selector(|| "grid-filter-slot".to_owned()).flex_none().child(filter_button).into_any_element()
    }

    /// 列按钮（R3）：面板里搜索、显隐、拖动排序、固定、恢复默认，点列名跳到该列。还没有列时没有它。
    #[inline(never)]
    fn render_columns_slot(&self, labeled: bool, p: &Palette, entity: &Entity<GridPane>) -> Option<gpui_kit::AnyElement> {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let hidden_count = self.session.hidden_columns().len();
        if self.session.column_names().is_empty() {
            return None;
        }
        let managing = self.column_manager.is_some();
        let on = managing || hidden_count > 0;
        let label = t("grid.column.manage");
        let tip = column_manage_tooltip(locale, managing, hidden_count);
        let manage = {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, window: &mut Window, cx: &mut App| {
                entity.update(cx, |pane, cx| pane.toggle_column_manager(window, cx));
            }
        };
        let button = if labeled {
            let button = kit::tool_button("grid-columns-manage", Some(IconName::Columns3), label, manage).selected(on);
            match tip {
                Some(tip) => button.tooltip(tip).into_any_element(),
                None => button.into_any_element(),
            }
        } else {
            kit::icon_button("grid-columns-manage", IconName::Columns3, label.clone(), manage).selected(on).tooltip(tip.unwrap_or(label)).into_any_element()
        };
        let slot = div()
            .id("grid-columns-manage-slot")
            .relative()
            .flex_none()
            .child(button)
            .child(column_pick::anchor_probe(&self.picker_anchors, column_pick::ColumnPickTarget::Manage))
            // 隐藏了列时在角上写隐藏数。
            .when(hidden_count > 0, |this| this.child(corner_badge("grid-hidden-columns-badge", SharedString::from(hidden_count.to_string()), None, p)));
        Some(slot.into_any_element())
    }

    fn render_sort_chip(&self, p: &Palette, entity: &Entity<GridPane>) -> Option<gpui_kit::AnyElement> {
        let t = |key: &str| SharedString::from(i18n::text(self.locale, key));
        // 当前排序是一枚可清除的标签：看得出按哪列哪个方向排，点 × 回到原始顺序。
        let sorted = self.session.sort_text()?;
        Some(
                div()
                    .id("grid-sort-chip")
                    .debug_selector(|| "grid-sort-chip".to_owned())
                    .flex()
                    .items_center()
                    .gap(px(Space::XXS))
                    .h(px(22.))
                    .pl(px(Space::MD))
                    .pr(px(Space::XXS))
                    .rounded(px(Radius::CONTROL))
                    .bg(p.accent_soft)
                    .text_size(px(TypeScale::XS))
                    .text_color(p.accent_text)
                    .child(SharedString::from(sorted))
                    .child(kit::icon_button("grid-sort-clear", IconName::X, t("grid.action.clearSort"), {
                        let entity = entity.clone();
                        move |_, _, cx| {
                            entity.update(cx, |pane, cx| {
                                if let Some((_, column)) = pane.session.focus_cell().or(Some((0, 0))) {
                                    pane.column_command(column, "column-clear-sort", cx);
                                }
                            });
                        }
                    }).xsmall())
                .into_any_element(),
        )
    }

    /// 宿主（查询页）把工具画进自己的标题条：网格不再单独占一行工具条。
    pub fn set_tools_in_head(&mut self, export: ActionSink) {
        self.tools_in_head = true;
        self.export_sink = Some(export);
    }

    /// 标题条里的工具：能不能改、筛选、导出。查找、列与详情平时在宿主的“更多”菜单里（见 `head_menu`），
    /// 有隐藏列时列按钮才露出来，免得少了几列却看不出。放不下时筛选与导出也进菜单。
    pub fn render_head_tools(&self, room: HeadRoom, p: &Palette, entity: &Entity<GridPane>) -> Vec<gpui_kit::AnyElement> {
        let labeled = room == HeadRoom::Full;
        let mut items = Vec::new();
        items.extend(self.render_lock(!labeled, p, entity));
        if room != HeadRoom::Menu {
            items.push(self.render_filter_slot(labeled, entity));
            if self.columns_in_head() {
                items.extend(self.render_columns_slot(false, p, entity));
            }
            items.push(self.render_export_menu(labeled, entity));
        }
        items
    }

    fn columns_in_head(&self) -> bool {
        !self.session.hidden_columns().is_empty()
    }

    /// 宿主“更多”菜单里的表格动作：命令、图标、文案、快捷键所属命令。`packed` 时筛选与导出也在这里。
    pub fn head_menu(&self, packed: bool) -> Vec<(&'static str, IconName, &'static str)> {
        let mut items = vec![("grid-find-toggle", IconName::Search, "grid.action.search")];
        if packed {
            items.push(("grid-filter-toggle", IconName::ListFilter, "grid.action.filter"));
        }
        items.push(("grid-columns-open", IconName::Columns3, "grid.column.manage"));
        items.push(("grid-record-toggle", IconName::PanelRight, if self.record_open { "grid.record.close" } else { "grid.record.open" }));
        if packed {
            items.push(("grid-export", IconName::ArrowDownUp, "grid.export.file"));
        }
        items
    }

    /// 列面板的锚点：标题条里没有列按钮时，宿主把它放在“更多”按钮上。
    pub fn columns_anchor(&self, packed: bool) -> Option<gpui_kit::AnyElement> {
        (packed || !self.columns_in_head()).then(|| column_pick::anchor_probe(&self.picker_anchors, column_pick::ColumnPickTarget::Manage))
    }

    /// 导出：复制成各种格式，或者打开导出到文件。
    #[inline(never)]
    fn render_export_menu(&self, labeled: bool, entity: &Entity<GridPane>) -> gpui_kit::AnyElement {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let owner = entity.clone();
        let button = kit::menu_button("grid-export-menu").tooltip(t("grid.export.hint")).accessibility_label(t("grid.export.action")).disabled(self.session.loaded_len() == 0);
        let button = if labeled { button.label(t("grid.export.action")) } else { button.icon(IconName::Download) };
        button
            .dropdown_menu(move |menu, _, _| {
                let item = |command: &'static str, icon: IconName, key: &str| {
                    let entity = owner.clone();
                    let label = SharedString::from(i18n::text(locale, key));
                    PopupMenuItem::element(move |_, cx| kit::popup_menu_row(Some(icon), label.clone(), None, false, &Palette::of(cx))).on_click(move |_, _, cx| {
                        entity.update(cx, |pane, cx| {
                            let _ = pane.command(command, cx);
                        });
                    })
                };
                COPY_FORMATS.iter().fold(menu.item(item("grid-export", IconName::ArrowDownUp, "grid.export.file")).separator(), |menu, (format, icon)| {
                    menu.item(item(format.command(), *icon, format.menu_label_key()))
                })
            })
            .into_any_element()
    }

    /// 查询结果下沿的一行说明：只有排着序、正在读取或有话要说时才出现，不常驻。
    #[inline(never)]
    fn render_query_strip(&self, loading: bool, p: &Palette, m: kit::Metrics, entity: &Entity<GridPane>) -> Option<gpui_kit::AnyElement> {
        let sort = self.render_sort_chip(p, entity);
        let notices = self.render_notices(loading, p);
        if !self.tools_in_head || self.session.mode != GridMode::Query || (sort.is_none() && notices.is_empty()) {
            return None;
        }
        Some(
            div()
                .id("grid-query-strip")
                .test_support()
                .flex_none()
                .h(px(m.strip_h()))
                .px(px(Space::MD))
                .flex()
                .items_center()
                .gap(px(Space::SM))
                .border_t_1()
                .border_color(p.line_soft)
                .children(sort)
                .children(notices)
                .into_any_element(),
        )
    }

    /// 读取中的转圈、编辑提示和一句当前操作的反馈。
    fn render_notices(&self, loading: bool, p: &Palette) -> Vec<gpui_kit::AnyElement> {
        let t = |key: &str| SharedString::from(i18n::text(self.locale, key));
        let mut items = Vec::new();
        if loading {
            items.push(gpui_kit::component::spinner::Spinner::new().xsmall().color(p.accent).into_any_element());
        }
        // R1：编辑中的快捷键提示放在状态区，不再浮在格子下方挡住其它行；编辑结束即消失。
        // 有提示（校验失败等）时让位给那句话。
        if self.notice.is_empty() && self.edit_target.as_ref().is_some_and(|target| target.cells.is_empty()) {
            items.push(
                div()
                    .id("grid-edit-hint")
                    .debug_selector(|| "grid-edit-hint".to_owned())
                    .test_support()
                    .min_w_0()
                    .truncate()
                    .text_size(px(TypeScale::XS))
                    .text_color(p.text_faint)
                    .child(t("grid.edit.statusHint"))
                    .into_any_element(),
            );
        }
        // 读取失败的原因已经由工具条下方的错误条说一次；这里不再重复同一段话。
        // 写入失败且预览仍打开时，预览里已有完整错误与失败语句，工具条不再挤一条截断的副本。
        if !self.notice.is_empty() && self.session.read_failure().is_none() && !self.commit_failure_in_preview() {
            let text = SharedString::from(self.notice.clone());
            let color = match self.notice_tone {
                NoticeTone::Info => p.text_muted,
                NoticeTone::Error => p.danger,
            };
            items.push(
                div()
                    .id("grid-notice")
                    .debug_selector(|| "grid-notice".to_owned())
                    .test_support()
                    .min_w_0()
                    .max_w(px(NOTICE_MAX_W))
                    .truncate()
                    .text_size(px(TypeScale::SM))
                    .text_color(color)
                    .tooltip_text(text.clone())
                    .child(text)
                    .into_any_element(),
            );
        }
        items
    }

    /// 能不能改：可解锁时给入口，只读时给带原因的锁；可编辑是默认状态，不挂标签。
    fn render_lock(&self, compact: bool, p: &Palette, entity: &Entity<GridPane>) -> Option<gpui_kit::AnyElement> {
        let t = |key: &str| SharedString::from(i18n::text(self.locale, key));
        // 查询结果（R17）：结构上是单表 SELECT 的给一个可点的“解锁编辑”，代替只读标签；
        // 其余（联接、聚合、无主键…）统一收敛为紧凑只读锁徽标 + 悬停完整原因提示，不再占用大段工具栏宽度。
        if self.session.unlockable() {
            let click = pane_click(entity, "grid-unlock");
            let button = if compact {
                kit::icon_button("grid-unlock", IconName::LockOpen, t("grid.unlock.action"), click).tooltip(t("grid.unlock.hint")).into_any_element()
            } else {
                kit::tool_button("grid-unlock", Some(IconName::LockOpen), t("grid.unlock.action"), click).tooltip(t("grid.unlock.hint")).into_any_element()
            };
            return Some(div().id("grid-unlock-slot").debug_selector(|| "grid-unlock-slot".to_owned()).flex_none().child(button).into_any_element());
        }
        // 可编辑是默认状态，不挂标签；只读时给一个带锁的紧凑徽标，完整原因放在悬停提示里。
        if self.session.writable() {
            return None;
        }
            let key = self.session.readonly_reason().to_owned();
            let checking = key == "grid.readonly.locatePending";
            let label = if checking { t("grid.unlock.checking") } else { t("grid.status.readonly") };
            let reason = if key.is_empty() {
                t("grid.status.readonly")
            } else if checking {
                t("grid.unlock.checking")
            } else {
                t(&key)
            };
            Some(
                div()
                    .id("grid-readonly-reason")
                    .debug_selector(|| "grid-readonly-reason".to_owned())
                    .test_support()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(Space::XS))
                    .px(px(Space::SM))
                    .h(px(STATUS_PILL_H))
                    .rounded(px(Radius::TAG))
                    .bg(p.badge)
                    .text_size(px(TypeScale::XS))
                    .text_color(p.text_muted)
                    .tooltip_text(reason)
                    .child(kit::icon(IconName::Lock, 11., p.text_muted))
                    .when(!compact || checking, |this| this.child(label))
                    .into_any_element(),
            )
    }

    /// 查找栏（R10）：展开时在工具条下面占一条固定高度的横条，结果区只整体下移一次、不随输入跳动。
    /// 输入框、查找范围在这里；Esc（焦点在输入框里）收起，关键字保留。
    #[inline(never)]
    fn render_find_bar(&mut self, p: &Palette, m: kit::Metrics, entity: &Entity<GridPane>, window: &mut Window, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        if !self.find_open {
            return None;
        }
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let search = self.search_input(window, cx);
        // 查询结果、没有目标表、连接已关闭或失联时，整表筛选的开关不该看起来可以用。
        // 这里同时把失去连接的整表筛选退回已读取行，原因随后一起画出来。
        let scope_block = self.sync_find_scope();
        let find_scope = self.session.find_scope();
        let searching = !self.session.find_text().trim().is_empty();
        let (current, total) = self.session.find_status();
        let step_up = entity.clone();
        let step_down = entity.clone();
        let mut bar = div()
            .id("grid-find-bar")
            .debug_selector(|| "grid-find-bar".to_owned())
            .test_support()
            // 单行输入框把 ↑/↓ 当成移动光标吃掉：查找栏在捕获阶段先接住，改成上一处/下一处。
            .capture_action(move |_: &gpui_kit::base::input::MoveUp, _, cx| {
                cx.stop_propagation();
                step_up.update(cx, |pane, cx| {
                    let _ = pane.command("grid-find-prev", cx);
                    cx.notify();
                });
            })
            .capture_action(move |_: &gpui_kit::base::input::MoveDown, _, cx| {
                cx.stop_propagation();
                step_down.update(cx, |pane, cx| {
                    let _ = pane.command("grid-find-next", cx);
                    cx.notify();
                });
            })
            .flex_none()
            // 查找框是一整个输入控件（含聚焦光环），细条高度放不下会被上下裁掉：取区块标题栏的高度。
            .h(px(m.bar_h().max(m.control_h + Space::SM)))
            .px(px(Space::MD))
            .flex()
            .items_center()
            .gap(px(Space::SM))
            .bg(p.surface)
            .border_b_1()
            .border_color(p.line_soft)
            .child(
                div().w(px(260.)).child(
                    kit::text_input("grid-search", &search, t("grid.action.searchHint"))
                        .small()
                        .prefix(kit::input_prefix(IconName::Search, 13., p.text_faint))
                        .cleanable(true),
                ),
            );
        // “i / n” 与上一处 / 下一处；没有命中时写“无匹配”。
        if searching {
            let label = if total == 0 {
                t("grid.find.noMatch")
            } else {
                SharedString::from(format!("{} / {total}", current.map(|index| index.to_string()).unwrap_or_else(|| "–".to_owned())))
            };
            bar = bar
                .child(
                    div()
                        .id("grid-find-count")
                        .debug_selector(|| "grid-find-count".to_owned())
                        .test_support()
                        .flex_none()
                        .text_size(px(TypeScale::XS))
                        .font_features(kit::tabular_figures())
                        .text_color(if total == 0 { p.danger } else { p.text_muted })
                        .child(label),
                )
                .child(kit::icon_button("grid-find-prev", IconName::ChevronUp, t("grid.find.prev"), pane_click(entity, "grid-find-prev")).xsmall().disabled(total == 0))
                .child(kit::icon_button("grid-find-next", IconName::ChevronDown, t("grid.find.next"), pane_click(entity, "grid-find-next")).xsmall().disabled(total == 0));
        }
        // 查找范围只在真的在查找、且能切到整表时出现：没有可选的另一档就不常驻一个开关。
        if searching && scope_block.is_none() {
            bar = bar.child(
                div().id("grid-find-scope-hint").debug_selector(|| "grid-find-scope-hint".to_owned()).child(
                    kit::tool_button(
                        "grid-find-scope",
                        Some(if find_scope == FindScope::Server { IconName::Database } else { IconName::Rows3 }),
                        if find_scope == FindScope::Server { t("grid.find.server") } else { t("grid.find.loaded") },
                        pane_click(entity, "grid-find-scope"),
                    ),
                ),
            );
        }
        bar = bar.child(div().flex_1()).child(
            div()
                .flex()
                .items_center()
                .gap(px(4.))
                .text_size(px(TypeScale::XS))
                .text_color(p.text_faint)
                .child(kit::kbd("Esc", p))
                .child(t("common.close")),
        ).child(kit::icon_button("grid-find-close", IconName::X, t("common.close"), {
            let entity = entity.clone();
            move |_, _, cx| entity.update(cx, |pane, cx| pane.close_find(cx))
        }).xsmall());
        Some(bar.into_any_element())
    }

    /// 中间的状态区：只读标记与一句当前操作的反馈。占住剩余空间、靠右，放不下就截断。
    #[inline(never)]
    fn render_tools_status(&self, loading: bool, p: &Palette, entity: &Entity<GridPane>) -> gpui_kit::AnyElement {
        let locale = self.locale;
        let mut status = div()
            .id("grid-tools-status")
            .flex_1()
            .min_w(px(80.))
            .flex()
            .items_center()
            .justify_end()
            .gap(px(6.));
        status = status.children(self.render_notices(loading, p));
        // 外壳的状态栏已经写着选区统计，不在页脚再说一遍。
        if let Some(stats) = self.session.selection_stats().filter(|_| self.tools_place == ToolsPlace::Own) {
            let cells_txt = i18n::fill(&i18n::text(locale, "grid.selection.summary"), &[("count", &stats.cells.to_string())]);
            let mut parts = vec![cells_txt];
            if let Some(non_null) = stats.non_null_count {
                parts.push(i18n::fill(&i18n::text(locale, "grid.selection.nonNull"), &[("count", &non_null.to_string())]));
            }
            if stats.numeric_count >= 2 {
                parts.push(i18n::fill(
                    &i18n::text(locale, "grid.selection.stats"),
                    &[("sum", &format_stat_num(stats.sum)), ("avg", &format_stat_num(stats.avg))],
                ));
            }
            let summary_txt = parts.join(" · ");
            let stats_tip = match (stats.min, stats.max) {
                (Some(min), Some(max)) if stats.numeric_count >= 2 => {
                    let range = i18n::fill(
                        &i18n::text(locale, "grid.selection.minMax"),
                        &[("min", &format_stat_num(min)), ("max", &format_stat_num(max))],
                    );
                    Some(SharedString::from(format!("{summary_txt} · {range}")))
                }
                _ => None,
            };
            status = status.child(
                div()
                    .id("grid-selection-stats")
                    .test_support()
                    .aria_label(SharedString::from(summary_txt.clone()))
                    .min_w_0()
                    .px(px(Space::SM))
                    .h(px(STATUS_PILL_H))
                    .flex()
                    .items_center()
                    .rounded(px(Radius::TAG))
                    .bg(p.accent_soft)
                    .text_size(px(TypeScale::XS))
                    .font_features(kit::tabular_figures())
                    .text_color(p.accent_text)
                    .tooltip_text(stats_tip.unwrap_or_else(|| SharedString::from(summary_txt.clone())))
                    .child(div().min_w_0().truncate().child(SharedString::from(summary_txt))),
            );
        }
        status = status.children(self.render_lock(false, p, entity));
        status.into_any_element()
    }

    /// 工具条窄到放不下全部文字：次要动作收成图标，整条仍是一行。
    fn tools_compact(&self) -> bool {
        self.tools_width.get().is_some_and(|width| width < TOOLS_COMPACT_BELOW)
    }

    /// 量工具条宽度；结论（宽/窄）变了才多画一帧。
    fn tools_width_probe(&self, entity: &Entity<GridPane>) -> impl IntoElement {
        let cell = self.tools_width.clone();
        let entity = entity.downgrade();
        gpui_kit::canvas(
            move |area, window, _| {
                let width = f32::from(area.size.width);
                let class = |width: Option<f32>| width.map(|width| (width < TOOLS_COMPACT_BELOW, width < TOOLS_TIGHT_BELOW, width >= RECORD_DOCK_ABOVE));
                let before = cell.replace(Some(width));
                if class(before) != class(Some(width)) {
                    window.on_next_frame(move |_, cx| {
                        let _ = entity.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0()
    }

    /// 工具栏多格式复制下拉菜单（TSV 含表头 / CSV / JSON / SQL INSERT / Markdown），直接复用既有 CopyFormat 实现。
    #[inline(never)]
    fn render_copy_menu(&self, entity: &Entity<GridPane>) -> gpui_kit::AnyElement {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let owner = entity.clone();
        let empty = self.session.loaded_len() == 0;
        kit::menu_button("grid-copy-menu")
            .icon(IconName::Copy)
            .tooltip(t("grid.copy.menuHint"))
            .accessibility_label(t("grid.copy.menu"))
            .disabled(empty)
            .dropdown_menu(move |menu, _, _| {
                COPY_FORMATS.iter().fold(menu, |menu, (format, icon)| {
                    let entity = owner.clone();
                    let label = SharedString::from(i18n::text(locale, format.menu_label_key()));
                    let (command, icon) = (format.command(), *icon);
                    menu.item(PopupMenuItem::element(move |_, cx| kit::popup_menu_row(Some(icon), label.clone(), None, false, &Palette::of(cx))).on_click(move |_, _, cx| {
                        entity.update(cx, |pane, cx| {
                            let _ = pane.command(command, cx);
                        });
                    }))
                })
            })
            .into_any_element()
    }

    /// 离线空表只提供连接和读取动作。
    fn has_page_controls(&self) -> bool {
        self.session.mode == GridMode::Table
            && (self.session.target.connection_id.is_empty() || self.live_target() || self.session.source_len() > 0)
    }

    // 页码和选区统计随表格宽度换行，不挤占筛选和编辑动作。
    #[inline(never)]
    fn render_page_footer(&self, loading: bool, p: &Palette, m: kit::Metrics, entity: &Entity<GridPane>) -> gpui_kit::AnyElement {
        let t = |key: &str| SharedString::from(i18n::text(self.locale, key));
        // 范围写成“起–止 / 总数 行”；总数未知时点击统计（大表可能较慢，所以按需）。
        let range = SharedString::from(self.session.range_text());
        let counted = self.session.full_count().is_some();
        let busy = self.fetching || self.loading_more;
        let can_prev = self.session.can_page(false) && !busy;
        let can_next = self.session.can_page(true) && !busy;
        let mut prev_btn = grid_icon("grid-page-prev", IconName::ChevronLeft, t("grid.action.pagePrev"), entity.clone())
            .xsmall()
            .disabled(!can_prev);
        if !self.session.can_page(false) {
            prev_btn = prev_btn.tooltip(t("grid.state.firstPage"));
        }
        let mut next_btn = grid_icon("grid-page-next", IconName::ChevronRight, t("grid.action.pageNext"), entity.clone())
            .xsmall()
            .disabled(!can_next);
        if !self.session.can_page(true) {
            next_btn = next_btn.tooltip(t("grid.state.noMorePages"));
        }
        let pager = div()
            .id("grid-pager")
            .test_support()
            .flex_none()
            .font_features(kit::tabular_figures())
            .flex()
            .items_center()
            .gap(px(Space::XXS))
            .child(prev_btn)
            .child(
                div()
                    .id("grid-range-label")
                    .test_support()
                    .role(gpui_kit::Role::Button)
                    .cursor_pointer()
                    .tooltip_text(if counted { t("grid.range.hint") } else { t("grid.count.hint") })
                    .flex()
                    .items_center()
                    .whitespace_nowrap()
                    .h(px(22.))
                    .px(px(Space::SM))
                    .rounded(px(Radius::TAG))
                    .hover(|style| style.bg(p.hover))
                    .text_size(px(TypeScale::SM))
                    .text_color(p.text_muted)
                    .child(range)
                    .when(!counted, |this| this.child(div().ml(px(Space::XS)).text_color(p.accent_text).child(t("grid.count.action"))))
                    .on_click(pane_click(entity, "grid-count")),
            )
            .child(next_btn);
        div()
            .id("grid-footer")
            .test_support()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .min_h(px(m.strip_h()))
            .px(px(Space::MD))
            .py(px(Space::XXS))
            .gap(px(Space::SM))
            .bg(p.surface)
            .border_t_1()
            .border_color(p.line_soft)
            .child(pager)
            .child(self.render_tools_status(loading, p, entity))
            .into_any_element()
    }

    #[inline(never)]
    fn render_tools_actions(&self, compact: bool, structure_icon: bool, p: &Palette, entity: &Entity<GridPane>) -> gpui_kit::AnyElement {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let writable = self.session.writable();
        let mut actions = div().id("grid-tools-actions").min_w_0().ml_auto().flex().flex_wrap().items_center().gap(px(Space::XS));
        if self.has_page_controls() {
            if writable {
                actions = actions.child(if compact {
                    grid_icon("grid-insert", IconName::Plus, t("grid.action.insertShort"), entity.clone()).into_any_element()
                } else {
                    kit::tool_button("grid-insert", Some(IconName::Plus), t("grid.action.insertShort"), pane_click(entity, "grid-insert")).into_any_element()
                });
                if self.session.has_selection() {
                    // 分屏里一侧很窄时连它也收成图标，工具仍是一行。
                    actions = actions.child(if compact && self.tools_width.get().is_some_and(|width| width < TOOLS_TIGHT_BELOW) {
                        grid_icon("mark-delete", IconName::Trash, t("grid.action.deleteShort"), entity.clone()).into_any_element()
                    } else {
                        kit::tool_button("mark-delete", Some(IconName::Trash), t("grid.action.deleteShort"), pane_click(entity, "mark-delete")).into_any_element()
                    });
                }
            }
            actions = actions.child(kit::vline(p)).child(self.render_copy_menu(entity));
            if let Some(sink) = self.structure_sink.clone() {
                let label = t("ui.table.switchStructure");
                actions = actions.child(if structure_icon {
                    kit::icon_button("grid-open-structure", IconName::TableProperties, label.clone(), move |_, _, cx| sink(cx)).tooltip(label).into_any_element()
                } else {
                    kit::tool_button("grid-open-structure", Some(IconName::TableProperties), label, move |_, _, cx| sink(cx)).into_any_element()
                });
            }
        } else {
            actions = actions.child(self.render_copy_menu(entity));
        }
        let record = grid_icon("grid-record-toggle", IconName::PanelRight, t("grid.record.open"), entity.clone());
        actions.child(if self.record_open { record.selected(true) } else { record }).into_any_element()
    }

    fn discard_staged(&mut self) {
        self.abandon_edit();
        self.discard_record_edit();
        self.session.discard_all_staged();
        self.refocus = true;
    }

    fn close_discard(&mut self, confirmed: bool, cx: &mut Context<Self>) {
        let Some(count) = self.discard_count.take() else { return };
        if confirmed && !self.committing() && self.session.staged_summary().total() == count {
            self.discard_staged();
            self.sync_table(cx);
        }
        self.refocus = true;
        cx.notify();
    }

    #[inline(never)]
    fn render_discard(&self, p: &Palette, entity: &Entity<GridPane>) -> Option<gpui_kit::AnyElement> {
        let count = self.discard_count?;
        let t = |key: &str| SharedString::from(i18n::text(self.locale, key));
        let title = i18n::fill(&t("grid.changes.discardTitle"), &[("count", &count.to_string())]);
        let cancel = entity.clone();
        let confirm = entity.clone();
        let dismiss = entity.clone();
        let card = kit::modal_card("grid-discard-dialog", IconName::CircleAlert, p.warn, title.into(), t("grid.changes.discardBody"), p)
            .child(
                kit::modal_actions()
                    .child(kit::secondary_button("grid-discard-cancel", None, t("common.cancel"), move |_, _, cx| {
                        cancel.update(cx, |pane, cx| pane.close_discard(false, cx));
                    }))
                    .child(kit::danger_button("grid-discard-confirm", None, t("grid.changes.discard"), move |_, _, cx| {
                        confirm.update(cx, |pane, cx| pane.close_discard(true, cx));
                    })),
            );
        Some(kit::page_dialog_on(
            "grid-discard-backdrop", "grid-discard-dialog", card, &self.preview_focus, true,
            move |_, cx| dismiss.update(cx, |pane, cx| pane.close_discard(false, cx)), p,
        ))
    }

    /// 改动栏：只在真有暂存修改时出现，贴着表格下沿；表数据与已解锁的查询结果共用，别处没有第二个提交入口。
    /// 说清楚改了多少（新增/修改/删除），给出定位、撤销、全部放弃，以及唯一的主操作“预览并提交”。
    #[inline(never)]
    fn render_changes_bar(&self, p: &Palette, m: kit::Metrics, entity: &Entity<GridPane>) -> Option<gpui_kit::AnyElement> {
        let summary = self.session.staged_summary();
        // 与 uncommitted 同一判定：标签标着待提交时改动条一定在，被拦下或写入失败的修改也算。
        let total = summary.total();
        if total == 0 && summary.failed == 0 && summary.invalid == 0 {
            return None;
        }
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let count = |key: &str, value: usize| SharedString::from(i18n::fill(&i18n::text(locale, key), &[("count", &value.to_string())]));
        let (can_undo_cell, can_undo_row) = self
            .session
            .focus_cell()
            .and_then(|(row, column)| {
                let row_id = self.session.row_id(row)?;
                Some((self.session.can_revert_cell(row_id, column), self.session.can_revert_row(row_id)))
            })
            .unwrap_or((false, false));
        let bar_accent = if summary.failed > 0 || summary.invalid > 0 { p.danger } else { p.warn };
        let compact = self.tools_compact();
        let committing = self.committing();
        // 事务里这一步只是应用到事务，还没有提交：文案跟着变，免得以为已经写定。
        let in_transaction = self
            .services
            .connections
            .transaction_snapshot(&self.session.target.connection_id)
            .is_some_and(|snapshot| snapshot.state == crate::transaction::TransactionState::Active);
        let review = kit::primary_button(
            "grid-preview-open",
            Some(IconName::Check),
            if committing { t("grid.preview.committing") } else { t(review_label_key(in_transaction)) },
            pane_click(entity, "grid-preview"),
        )
        .disabled(committing);
        let review = if in_transaction { review.tooltip(t("grid.changes.applyHint")) } else { review };
        let locate = if compact {
            kit::icon_button("grid-jump-staged", IconName::LocateFixed, t("grid.changes.locate"), pane_click(entity, "grid-jump-staged")).into_any_element()
        } else {
            kit::tool_button("grid-jump-staged", Some(IconName::LocateFixed), t("grid.changes.locate"), pane_click(entity, "grid-jump-staged")).into_any_element()
        };
        Some(
            div()
                .id("grid-staged-summary")
                .test_support()
                .debug_selector(|| "grid-staged-summary".to_owned())
                .flex_none()
                .flex()
                .items_stretch()
                .bg(p.surface)
                .border_t_1()
                .border_color(p.line_soft)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .min_h(px(m.strip_h() + Space::MD))
                        .px(px(Space::MD))
                        .py(px(Space::XS))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        // 窄窗口折行时，落到第二行的主按钮仍在右侧。
                        .justify_end()
                        .gap(px(Space::SM))
                        .child(kit::icon(if summary.failed > 0 || summary.invalid > 0 { IconName::CircleAlert } else { IconName::CircleDot }, 13., bar_accent))
                        .child(div().text_size(px(TypeScale::SM)).font_weight(gpui_kit::FontWeight::MEDIUM).text_color(p.text).child(count("grid.changes.total", total)))
                        .when(summary.inserts > 0, |this| this.child(kit::pill(count("grid.write.stagedInserts", summary.inserts), p.ok, p.ok_soft)))
                        .when(summary.updates > 0, |this| this.child(kit::pill(count("grid.write.stagedUpdates", summary.updates), p.warn, p.raised)))
                        .when(summary.deletes > 0, |this| this.child(kit::pill(count("grid.write.stagedDeletes", summary.deletes), p.danger, p.danger_soft)))
                        .when(summary.failed > 0, |this| this.child(kit::pill(count("grid.changes.failed", summary.failed), p.danger, p.danger_soft)))
                        .when(summary.invalid > 0, |this| {
                            this.child(
                                div()
                                    .id("grid-problems")
                                    .debug_selector(|| "grid-problems".to_owned())
                                    .test_support()
                                    .flex()
                                    .items_center()
                                    .gap(px(Space::XS))
                                    .child(kit::pill(count("grid.check.count", summary.invalid), p.danger, p.danger_soft))
                                    .child(kit::tool_button("grid-jump-problem", Some(IconName::CircleAlert), t("grid.check.locate"), pane_click(entity, "grid-jump-problem")).xsmall()),
                            )
                        })
                        .child(div().flex_1())
                        .child(locate)
                        .child(kit::icon_button("grid-undo-cell", IconName::Undo2, t("grid.write.undoCell"), pane_click(entity, "grid-undo-cell")).disabled(!can_undo_cell || committing))
                        .child(kit::icon_button("grid-undo-row", IconName::RotateCcw, t("grid.write.undoRow"), pane_click(entity, "grid-undo-row")).disabled(!can_undo_row || committing))
                        .child(kit::tool_button("grid-discard", None, t("grid.changes.discard"), pane_click(entity, "grid-discard")).disabled(committing))
                        .child(review),
                )
                .into_any_element(),
        )
    }

    /// 筛选区：形态切换、条件行、添加/删除、应用与清除在同一处。
    /// 三段宽度下动作都可达：动作靠右，条件与说明各自换行，长列名与长错误都不裁掉关键信息。
    #[inline(never)]
    fn render_filters(&mut self, p: &Palette, entity: &Entity<GridPane>, window: &mut Window, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        // 没有列就没有可筛选的东西；没有条件、没有说明也没被展开时收起，
        // 入口是工具栏的“筛选”。折叠着而条件仍在生效时留一行标签，免得把筛过的结果当成全部数据。
        if self.session.column_names().is_empty() {
            return None;
        }
        if !self.filters_shown() {
            return self.render_condition_chips(p, entity);
        }
        let mode = self.session.filter_mode();
        let unapplied = self.session.unapplied_filters();
        let drafts = self.session.filters().to_vec();
        let filter_error = self.session.filter_error().map(str::to_owned);
        let hint = self.session.filter_hint().map(str::to_owned);
        self.ensure_filter_inputs(window, cx);
        self.ensure_sql_input(window, cx);
        let pick_mode = |target: session::FilterMode| {
            let entity = entity.clone();
            kit::click(move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                entity.update(cx, |pane, cx| {
                    pane.pick_filter_mode(target, cx);
                });
            })
        };
        let modes = kit::segmented_sized(
            vec![
                (SharedString::from("grid-filter-mode-visual"), t("grid.filter.modeVisual"), mode == session::FilterMode::Visual, pick_mode(session::FilterMode::Visual)),
                (SharedString::from("grid-filter-mode-sql"), t("grid.filter.modeSql"), mode == session::FilterMode::Sql, pick_mode(session::FilterMode::Sql)),
            ],
            p,
            22.,
        );
        let apply = {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                entity.update(cx, |pane, cx| {
                    let _ = pane.command("grid-filter-apply", cx);
                });
            }
        };
        let clear = {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                entity.update(cx, |pane, cx| {
                    let _ = pane.command("grid-filter-clear", cx);
                });
            }
        };
        let add = {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                entity.update(cx, |pane, cx| {
                    let _ = pane.command("grid-filter-new", cx);
                });
            }
        };
        // 一行排开：写法切换 | 条件（可视化条件块或 SQL 表达式框，占满中间） | 未应用提示、应用、清除。
        // 动作紧跟在条件后面，不被推到窗口另一头；窄窗口里整行换行，条件框单独占一行。
        let content = if mode == session::FilterMode::Visual {
            let mut rows = div()
                .id("grid-filter-rows")
                .debug_selector(|| "grid-filter-rows".to_owned())
                .flex_1()
                .min_w(px(220.))
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(Space::SM));
            for (index, draft) in drafts.iter().enumerate() {
                // 条件之间是“且”：写出来，避免误以为是“或”。
                if index > 0 {
                    rows = rows.child(
                        div()
                            .text_size(px(TypeScale::XS))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(p.text_faint)
                            .child(t("grid.filter.and")),
                    );
                }
                rows = rows.child(self.render_filter_row(index, draft, p, entity));
            }
            if drafts.is_empty() {
                // 一条条件都没有时，这里是一句可读说明，不是键名。
                rows = rows.child(
                    div()
                        .id("grid-filter-empty")
                        .debug_selector(|| "grid-filter-empty".to_owned())
                        .text_size(px(TypeScale::SM))
                        .text_color(p.text_faint)
                        .child(t("grid.filter.emptyVisual")),
                );
            }
            // “添加条件”跟在最后一个条件后面：加完的条件就出现在按钮原来的位置。
            rows.child(kit::tool_button("grid-filter-add-strip", Some(IconName::Plus), t("grid.filter.add"), add).into_any_element())
                .into_any_element()
        } else {
            // 默认只占一行。粘贴多行条件或 Shift+Enter 换行时，最多展开四行，余下内容由编辑器滚动。
            let m = kit::Metrics::of(cx);
            let lines = 1 + self.session.filter_sql().matches('\n').take(3).count();
            let line_h = m.control_h - 2.;
            let mono = cx.theme().mono_font_family.clone();
            let mut row = div()
                .id("grid-filter-sql-row")
                .debug_selector(|| "grid-filter-sql-row".to_owned())
                .flex_1()
                .min_w(px(220.))
                .h(px(line_h * lines as f32 + 2.))
                .pl(px(Space::SM))
                .pr(px(Space::XS))
                .flex()
                .items_center()
                .gap(px(Space::SM))
                .rounded(px(Radius::CONTROL))
                .border_1()
                // 改了还没应用时边框用强调色，与可视化条件块同一个意思。
                .border_color(if unapplied { p.accent } else { p.line })
                .bg(p.surface)
                .child(
                    div()
                        .flex_none()
                        .px(px(Space::SM))
                        .py(px(Space::XXS))
                        .rounded(px(Radius::TAG))
                        .bg(p.accent_soft)
                        .font_family(mono.clone())
                        .text_size(px(TypeScale::XS))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(p.accent_text)
                        .child(SharedString::from("WHERE")),
                );
            if let Some(state) = self.sql_input.clone() {
                row = row.child(
                    div()
                        .id("grid-filter-sql-input")
                        .debug_selector(|| "grid-filter-sql-input".to_owned())
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .items_center()
                        .font_family(mono)
                        // 输入框的可读名字用"直接写 WHERE 表达式"；示例长句留在占位符里。
                        .child(
                            Editor::new(&state)
                                .xsmall()
                                .h(relative(1.))
                                .appearance(false)
                                .bordered(false)
                                .aria_label(t("grid.filter.sqlTitle"))
                                .text_size(px(TypeScale::SM))
                                .line_height(px(line_h)),
                        ),
                );
            }
            row.child(
                div()
                    .id("grid-filter-sql-hint")
                    .flex_none()
                    .tooltip_text(t("grid.filter.sqlHint"))
                    .child(kit::icon(IconName::Info, 13., p.text_faint)),
            )
            .into_any_element()
        };
        let mut actions = div().id("grid-filter-actions").debug_selector(|| "grid-filter-actions".to_owned()).flex_none().flex().items_center().gap(px(Space::XS));
        if unapplied {
            // 条件改了还没应用：写成字，而不是只有一个小圆点。
            actions = actions.child(
                div()
                    .id("grid-filter-unapplied-badge")
                    .debug_selector(|| "grid-filter-unapplied-badge".to_owned())
                    .px(px(Space::SM))
                    .h(px(20.))
                    .flex()
                    .items_center()
                    .rounded(px(Radius::CONTROL))
                    .bg(p.accent_soft)
                    .text_size(px(TypeScale::XS))
                    .text_color(p.accent_text)
                    .tooltip_text(t(if mode == session::FilterMode::Sql { "grid.filter.sqlUnapplied" } else { "grid.filter.unapplied" }))
                    .child(t("grid.filter.unapplied")),
            );
        }
        // 有未应用的条件时“应用”是主按钮；没有改动时退成描边按钮，仍可点来按当前条件重读。按钮文字始终写出来。
        actions = actions
            .child(if unapplied {
                kit::primary_button("grid-filter-apply", Some(IconName::Check), t("grid.filter.apply"), apply).tooltip(SharedString::from("Enter")).into_any_element()
            } else {
                kit::secondary_button("grid-filter-apply", Some(IconName::Check), t("grid.filter.apply"), apply).into_any_element()
            })
            .child(kit::tool_button("grid-filter-clear", Some(IconName::X), t("grid.filter.clear"), clear).tooltip(t("grid.filter.clearAll")));
        let header = div()
            .id("grid-filter-header")
            .debug_selector(|| "grid-filter-header".to_owned())
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(Space::MD))
            .child(
                div()
                    .id("grid-filter-title")
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(Space::SM))
                    // 说明只挂在漏斗图标上：悬停写法切换时不弹出一大段提示挡住表格。
                    .child(div().id("grid-filter-mode-help").tooltip_text(t("grid.filter.modeHint")).child(kit::icon(IconName::Funnel, 13., p.text_muted)))
                    .child(modes),
            )
            .child(content)
            .child(actions);
        let mut strip = div()
            .id("grid-filters")
            .debug_selector(|| "grid-filters".to_owned())
            .flex_none()
            .px(px(Space::MD))
            .py(px(Space::SM))
            .flex()
            .flex_col()
            .gap(px(Space::XS))
            .border_b_1()
            .border_color(p.line_soft)
            .bg(p.chrome)
            .child(header);
        if let Some(error) = filter_error {
            strip = strip.child(filter_note("grid-filter-error", error, p.danger));
        } else if let Some(hint) = hint {
            strip = strip.child(filter_note("grid-filter-hint", hint, p.text_muted));
        }
        Some(strip.into_any_element())
    }

    /// 筛选栏折叠时的一行标签：每条生效的可视化条件可以单独去掉；SQL 条件是一整条，点它展开编辑，或整条去掉。
    #[inline(never)]
    fn render_condition_chips(&self, p: &Palette, entity: &Entity<GridPane>) -> Option<gpui_kit::AnyElement> {
        let mut chips = Vec::new();
        if let Some(sql) = self.session.applied_expression() {
            let clear = entity.clone();
            chips.push(self.condition_chip(0, SharedString::from(format!("WHERE {sql}")), Some(Box::new(move |_, _, cx| clear.update(cx, |pane, cx| pane.clear_filter_panel(cx)))), p, entity));
        } else {
            let mut taken = std::collections::HashSet::new();
            for (at, applied) in self.session.applied_filters().iter().enumerate() {
                // 草稿改过而没应用的条件找不到对应的一格：照样列出来，只能展开后处理。
                let slot = (0..self.session.filters().len()).find(|index| !taken.contains(index) && self.session.draft_matches(*index, applied));
                taken.extend(slot);
                let remove: Option<kit::Click> = slot.map(|index| {
                    let owner = entity.clone();
                    kit::click(move |_, _, cx| owner.update(cx, |pane, cx| pane.remove_filter(index, cx)))
                });
                chips.push(self.condition_chip(at, SharedString::from(self.session.condition_text(applied)), remove, p, entity));
            }
        }
        if chips.is_empty() {
            return None;
        }
        Some(
            div()
                .id("grid-condition-chips")
                .debug_selector(|| "grid-condition-chips".to_owned())
                .test_support()
                .flex_none()
                .px(px(Space::MD))
                .py(px(Space::XS))
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(Space::SM))
                .border_b_1()
                .border_color(p.line_soft)
                .children(chips)
                .into_any_element(),
        )
    }

    fn condition_chip(&self, at: usize, text: SharedString, remove: Option<kit::Click>, p: &Palette, entity: &Entity<GridPane>) -> gpui_kit::AnyElement {
        div()
            .id(("grid-condition-chip", at))
            .flex()
            .items_center()
            .max_w(px(CONDITION_CHIP_MAX_W))
            .h(px(CONDITION_CHIP_H))
            .pl(px(Space::MD))
            .pr(px(Space::XXS))
            .gap(px(Space::XXS))
            .rounded(px(Radius::CONTROL))
            .bg(p.accent_soft)
            .text_size(px(TypeScale::XS))
            .text_color(p.accent_text)
            .child(
                div()
                    .id(SharedString::from(format!("grid-condition-edit-{at}")))
                    .test_support()
                    .role(gpui_kit::Role::Button)
                    .aria_label(text.clone())
                    .tooltip_text(text.clone())
                    .min_w_0()
                    .truncate()
                    .cursor_pointer()
                    .child(text)
                    .on_click(pane_click(entity, "grid-filter-toggle")),
            )
            .children(remove.map(|remove| {
                kit::icon_button(SharedString::from(format!("grid-condition-remove-{at}")), IconName::X, SharedString::from(i18n::text(self.locale, "grid.filter.remove")), remove).xsmall()
            }))
            .into_any_element()
    }

    #[inline(never)]
    fn render_filter_row(&self, index: usize, draft: &session::FilterDraft, p: &Palette, entity: &Entity<GridPane>) -> gpui_kit::AnyElement {
        let locale = self.locale;
        // 改过而还没应用的条件（与已应用的那份比较；不完整的条件不算）。
        let unapplied = self.session.filter_draft_unapplied(index);
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let remove = {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                entity.update(cx, |pane, cx| pane.remove_filter(index, cx));
            }
        };
        // 列：下拉列出全部列，换列不丢掉已经输入的值。长列名在条件行里缩短，
        // 完整名字留在悬停提示里，窄窗口下也不会把整个条件行撑破。
        // 几百列时用可搜索的选择器（ui::picker），不再是一长串菜单。
        let column_entity = entity.clone();
        let column_label = shorten_column(&draft.column);
        let picking = self.column_picker_target() == Some(column_pick::ColumnPickTarget::Filter(index));
        let column_picker = stack_frame(|| kit::inline_menu_button(SharedString::from(format!("grid-filter-column-{index}")))
            .label(SharedString::from(column_label))
            .dropdown_caret(true)
            .selected(picking)
            .tooltip(t("grid.filter.pickColumn"))
            .on_click(move |_, window, cx| {
                column_entity.update(cx, |pane, cx| pane.toggle_column_picker(column_pick::ColumnPickTarget::Filter(index), window, cx));
            })
        );
        // 运算符：只列出这一列类型适用的运算符，当前项打勾。
        let ops = self.session.filter_ops_for(&draft.column);
        let current = draft.op.clone();
        let op_entity = entity.clone();
        let op_picker = stack_frame(|| kit::inline_menu_button(SharedString::from(format!("grid-filter-op-{index}")))
            .label(SharedString::from(self.session.op_label(&draft.op)))
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                // 运算符不多，仍用菜单；窗口很矮时也能滚到最后一项。
                let mut menu = menu.scrollable(true);
                for op in ops.clone() {
                    let entity = op_entity.clone();
                    let label = i18n::text(locale, &format!("grid.op.{op}"));
                    menu = menu.item(PopupMenuItem::new(label).checked(op == current).on_click(move |_, _, cx| {
                        entity.update(cx, |pane, cx| pane.pick_filter_op(index, op, cx));
                    }));
                }
                menu
            })
        );
        let mut row = div()
            .id(SharedString::from(format!("grid-filter-chip-{index}")))
            .flex()
            .items_center()
            .gap(px(Space::XXS))
            .pl(px(Space::XXS))
            .pr(px(Space::XXS))
            .h(px(26.))
            .rounded(px(Radius::CONTROL))
            .border_1()
            // 正在编辑、尚未应用的条件用强调边框标出来，避免把旧结果当成新条件的结果。
            .border_color(if unapplied { p.accent } else { p.line_soft })
            .bg(p.raised)
            .max_w(px(420.))
            .child(
                div()
                    .id(SharedString::from(format!("grid-filter-column-slot-{index}")))
                    .relative()
                    .max_w(px(180.))
                    .min_w_0()
                    .flex_none()
                    .tooltip_text(draft.column.clone())
                    .child(column_picker)
                    .child(column_pick::anchor_probe(&self.picker_anchors, column_pick::ColumnPickTarget::Filter(index))),
            )
            .child(op_picker);
        if unapplied {
            row = row.child(
                div()
                    .id(SharedString::from(format!("grid-filter-unapplied-{index}")))
                    .debug_selector(|| "grid-filter-unapplied".to_owned())
                    .mx(px(Space::XXS))
                    .size(px(6.))
                    .rounded_full()
                    .bg(p.accent)
                    .tooltip_text(t("grid.filter.unapplied")),
            );
        }
        let needs_value = !matches!(draft.op.as_str(), "null" | "notnull" | "empty");
        if let Some(inputs) = self.filter_inputs.get(index) {
            if needs_value {
                if let Some(state) = inputs.value.as_ref() {
                    let placeholder = if draft.op == "in" { t("grid.filter.valuePlaceholder") } else { t("grid.filter.value") };
                    row = row.child(
                        div()
                            .w(px(if draft.op == "in" { 180. } else { 120. }))
                            .child(kit::inline_input(SharedString::from(format!("grid-filter-value-{index}")), state, placeholder).xsmall()),
                    );
                }
            }
            if draft.op == "between" {
                if let Some(state) = inputs.second.as_ref() {
                    row = row
                        .child(div().text_size(px(TypeScale::XS)).text_color(p.text_faint).child(t("grid.filter.and")))
                        .child(
                            div()
                                .w(px(120.))
                                .child(kit::inline_input(SharedString::from(format!("grid-filter-upper-{index}")), state, t("grid.filter.upper")).xsmall()),
                        );
                }
            }
        }
        row.child(kit::icon_button(SharedString::from(format!("grid-filter-remove-{index}")), IconName::X, t("grid.filter.remove"), remove).xsmall())
            .into_any_element()
    }

    /// 网格主体：表格（可带右侧记录视图）、加载中或空结果。
    /// 表格加右侧详情：够宽时并排，左缘可拖宽、双击复位；窄时浮在表格右侧。
    #[inline(never)]
    fn render_with_record(&self, sheet: gpui_kit::Div, p: &Palette, m: kit::Metrics, entity: &Entity<GridPane>, cx: &mut Context<Self>) -> gpui_kit::Div {
        let mut width = self.side_width.clamp(RECORD_SIDE_MIN, RECORD_SIDE_MAX);
        if self.record_docked == Some(false) {
            if let Some(pane) = self.tools_width.get() {
                width = width.min((pane - RECORD_OVERLAY_GAP).max(RECORD_SIDE_MIN));
            }
            let panel = div().absolute().top_0().right_0().bottom_0().occlude().shadow_lg().child(self.render_record(p, m, entity, width));
            return div().relative().flex_1().min_h(px(0.)).flex().child(sheet).child(panel);
        }
        let reset = entity.clone();
        div()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<kit::ResizeDrag>, _, cx| {
                if event.drag(cx).key.as_ref() != "grid-record-resize" {
                    return;
                }
                let width = f32::from(event.bounds.right() - event.event.position.x);
                this.side_width = width.clamp(RECORD_SIDE_MIN, RECORD_SIDE_MAX);
                this.record_dragging = true;
                cx.notify();
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| {
                if this.record_dragging {
                    this.record_dragging = false;
                    cx.notify();
                }
            }))
            .child(sheet)
            // 详情自己有左边线：拖拽条叠在它的左内边距里，平时不画线，也不在表格与详情之间留一道空隙。
            .child(div().relative().flex_none().h_full().child(self.render_record(p, m, entity, width)).child(
                div().absolute().top_0().bottom_0().left_0().child(kit::resize_handle_plain(
                    "grid-record-resize",
                    SharedString::from(i18n::text(self.locale, "grid.record.open")),
                    self.record_dragging,
                    p,
                    move |_, _, cx| {
                        reset.update(cx, |pane, cx| {
                            pane.side_width = RECORD_SIDE_DEFAULT;
                            cx.notify();
                        });
                    },
                )),
            ))
    }

    #[inline(never)]
    fn render_grid_body(&self, loading: bool, p: &Palette, m: kit::Metrics, entity: &Entity<GridPane>, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        // 有已读取的行才画表格；空表格不保留表头骨架，交给下面的三态（需求 R4）。
        if !self.session.column_names().is_empty() && self.session.loaded_len() > 0 {
            let table = self.table.clone();
            // 行高、表头高与格子内边距只由当前密度决定，网格不再自带一套尺寸常量。
            // 关闭空白区域交替斑马纹，仅以清爽发丝线分隔真实数据行，避免短结果集下方出现整片空条纹。
            let data_table = DataTable::new(&table)
                .with_size(gpui_kit::component::Size::Size(row_height(m)))
                .header_row_height(row_height(m))
                .stripe(false)
                // 网格贴着工具条与面板边缘铺满，不再套一层圆角框。
                .bordered(false)
                // 行号列后面不画竖线；用户冻结了数据列时才标出冻结的边界。
                .fixed_cols_border(self.session.frozen_count() > 0)
                // 横向滚动条不叠在表格上：放到表格下面单独的一条里（见 grid_hscroll_band），
                // 滚到最底时最后一行不被它压住（ADR-8）。纵向条同样单独占一列（见 grid_vscroll_gutter）：
                // 不管横向滚到哪里，右边缘的数字都不在它下面。
                .scrollbar_visible(false, false)
                .accessibility_label("shared-grid");
            let hbar = grid_hscroll_band(&table, cx);
            let vbar = grid_vscroll_gutter(&table, row_height(m), cx);
            let rows = div().flex_1().min_h(px(0.)).flex().child(div().flex_1().min_w(px(0.)).h_full().child(data_table)).child(vbar);
            let sheet = div().flex_1().min_w(px(0.)).min_h(px(0.)).h_full().flex().flex_col().child(rows).child(hbar);
            let content = if self.record_open {
                self.render_with_record(sheet, p, m, entity, cx)
            } else {
                sheet
            };
            // 横向滚动只发生在网格正文里：容器收窄到可用宽度并裁掉溢出，
            // 列再宽也只是表格自己的横向滚动条，不会把查询页/表数据页撑宽。
            return div()
                .id("grid-body")
                .debug_selector(|| "grid-body".to_owned())
                .test_support()
                .relative()
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .overflow_hidden()
                .capture_action(cx.listener(|this, _: &gpui_kit::base::actions::SelectDown, _, cx| {
                    if this.enter_first_row(cx) {
                        cx.stop_propagation();
                    }
                }))
                .capture_action(cx.listener(|this, _: &gpui_kit::base::actions::SelectUp, _, cx| {
                    if this.enter_first_row(cx) {
                        cx.stop_propagation();
                    }
                }))
                .on_mouse_down(gpui_kit::MouseButton::Left, cx.listener(|this, _, window, cx| {
                    // 点中格子时把键盘交给网格本身，之后的方向键、Enter 和 F2 才有效。
                    window.focus(&this.grid_focus, cx);
                }))
                // 在表格外松开（拖到表格下方空白）也结束拖选，不持续跟手。
                .on_mouse_up_out(gpui_kit::MouseButton::Left, cx.listener(|this, _, _, cx| {
                    if this.cancel_drag() {
                        cx.notify();
                    }
                }))
                .child(content)
                .into_any_element();
        }
        if loading {
            // 首屏、换表与替换读取还没回来：按当前密度排骨架行（规范 S8.5 的加载优先于空），
            // 行数取自可视行数，密度一换骨架行高也跟着换，不再用整块转圈盖住内容区。
            let rows = self.session.viewport_rows().clamp(4, 10);
            return div()
                .id("grid-loading")
                .debug_selector(|| "grid-loading".to_owned())
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .flex()
                .flex_col()
                .child(kit::skeleton_state(rows, &m, p))
                .into_any_element();
        }
        // 一次都没读到、也没有可保留的结果：用统一错误态替换内容区，并给出能立刻做的纠正动作。
        // 已经读到行时的失败不走这里：正文保留上次结果，只在工具栏下方挂一条错误条。
        if self.session.read_failure().is_some() {
            let message = SharedString::from(self.session.read_failure().unwrap_or_default().to_owned());
            let retry = {
                let entity = entity.clone();
                move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                    entity.update(cx, |pane, cx| {
                        let _ = pane.command("grid-retry", cx);
                    });
                }
            };
            // 连接还没打开（恢复会话时标签先于连接出现）不是读取出错：给中性的说明和“连接并读取”主按钮，
            // 不用红色错误态吓人；连上后外壳会自动重读。
            let offline = self.session.mode == GridMode::Table && !self.session.target.connection_id.is_empty() && !self.live_target();
            let body = if offline {
                kit::empty_state_with_action(
                    IconName::Plug,
                    t("grid.state.offlineTitle"),
                    t("grid.state.offlineHint"),
                    kit::primary_button("grid-retry", Some(IconName::Plug), t("grid.action.connectRead"), retry).into_any_element(),
                    p,
                )
                .into_any_element()
            } else if self.session.mode == GridMode::Table {
                kit::error_state_with_action(
                    t("grid.state.readErrorTitle"),
                    message,
                    kit::secondary_button("grid-retry", Some(IconName::RotateCcw), t("grid.action.retry"), retry).into_any_element(),
                    p,
                )
                .into_any_element()
            } else {
                kit::error_state(t("grid.state.readErrorTitle"), message, p).into_any_element()
            };
            return div()
                .id("grid-error")
                .debug_selector(|| "grid-error".to_owned())
                .test_support()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .flex()
                .flex_col()
                .child(body)
                .into_any_element();
        }
        // 空网格按语义分三类：无命中（调条件）、表里没有行（插入）、查询没有返回行（改语句）。
        // 三类文案不同、下一步不同，都不保留表头骨架。
        let emptiness = self.session.emptiness();
        let body = match emptiness {
            SheetEmptiness::NoMatch => {
                let clear = {
                    let entity = entity.clone();
                    move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                        entity.update(cx, |pane, cx| {
                            let _ = pane.command("grid-filter-clear", cx);
                        });
                    }
                };
                kit::no_match_state_with_action(
                    IconName::Search,
                    t("grid.state.noMatch"),
                    t("grid.state.noMatchDetail"),
                    kit::tool_button("grid-condition-clear", Some(IconName::ListRestart), t("grid.state.clearConditions"), clear).into_any_element(),
                    p,
                )
                .into_any_element()
            }
            SheetEmptiness::TableEmpty | SheetEmptiness::Rows => {
                let detail = t("grid.state.tableEmptyDetail");
                if self.session.writable() {
                    let insert = {
                        let entity = entity.clone();
                        move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                            entity.update(cx, |pane, cx| {
                                let _ = pane.command("grid-insert", cx);
                            });
                        }
                    };
                    kit::empty_state_with_action(
                        IconName::Table,
                        t("ui.grid.empty"),
                        detail,
                        kit::tool_button("grid-empty-insert", Some(IconName::Plus), t("grid.action.insert"), insert).into_any_element(),
                        p,
                    )
                    .into_any_element()
                } else {
                    kit::empty_state(IconName::Table, t("ui.grid.empty"), detail, p).into_any_element()
                }
            }
            SheetEmptiness::ResultEmpty => {
                kit::empty_state(IconName::Table, t("ui.grid.emptyResult"), t("grid.state.resultEmptyDetail"), p).into_any_element()
            }
        };
        div()
            .debug_selector(|| "grid-empty".to_owned())
            .flex_1()
            .min_h(px(0.))
            .min_w(px(0.))
            .flex()
            .flex_col()
            .child(body)
            .into_any_element()
    }

    /// 网格自己的 Tab / Shift+Tab：逐格移动选择并让滚动跟过去；
    /// 走到首格或末格时不再拦截，把 Tab 交还给外壳的焦点遍历，键盘用户不会被关在网格里。
    fn step_cell(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        // 编辑中按 Tab / Shift+Tab：先像 Enter 一样提交这一格，再移到下一格；类型不符时留在原格报错。
        let was_editing = self.edit_target.as_ref().is_some_and(|target| target.cells.is_empty());
        // 键盘在查找框、筛选条、详情或按钮上：Tab 是走到下一个控件，不是下一格。
        if !was_editing && !self.grid_focus.is_focused(window) && !self.table.read(cx).focus_handle(cx).is_focused(window) {
            cx.propagate();
            return;
        }
        if was_editing {
            self.finish_edit(cx);
            if self.edit_target.is_some() {
                return;
            }
        }
        if !self.session.move_tab(forward) {
            cx.propagate();
            return;
        }
        // R2：在新增行里编辑时 Tab 一格格往下填：下一格仍在新增行上就直接继续编辑。
        if was_editing {
            if let Some((row, column)) = self.session.focus_cell() {
                if self.session.row_inserted(row) && self.session.write_reason(row, column).is_empty() {
                    self.request_edit(false);
                }
            }
        }
        self.sync_table(cx);
        self.scroll_focus_into_view(cx);
        cx.notify();
    }

    /// 读取失败但上次结果还在时的一条错误条：原因只说一次、只出现在一处，并带一个重试动作。
    /// 失败不清空旧页，所以这条挂在工具条下面，不替换正文；一次都没读到时用整块错误态。
    #[inline(never)]
    fn render_read_error(&self, p: &Palette, m: kit::Metrics, entity: &Entity<GridPane>) -> Option<gpui_kit::AnyElement> {
        if self.session.column_names().is_empty() {
            return None;
        }
        let message = self.session.read_failure()?.to_owned();
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let retry = {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                entity.update(cx, |pane, cx| {
                    let _ = pane.command("grid-retry", cx);
                });
            }
        };
        let mut strip = div()
            .id("grid-read-error")
            .debug_selector(|| "grid-read-error".to_owned())
            .test_support()
            .flex_none()
            .min_h(px(m.strip_h()))
            .px(px(m.pane_pad()))
            .py(px(3.))
            .flex()
            .items_center()
            .gap(px(8.))
            // 底色与描边取错误色，和 kit 的错误态同一个语义，只是压成一条不占内容区的横条。
            .bg(p.danger_soft)
            .border_b_1()
            .border_color(p.danger)
            .child(kit::icon(IconName::CircleAlert, 14., p.danger))
            .child(div().flex_none().text_size(px(TypeScale::SM)).text_color(p.danger).child(t("grid.state.readErrorTitle")))
            .child(
                div()
                    .id("grid-read-error-detail")
                    .debug_selector(|| "grid-read-error-detail".to_owned())
                    .test_support()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(px(TypeScale::SM))
                    .text_color(p.text_muted)
                    .tooltip_text(SharedString::from(message.clone()))
                    .child(SharedString::from(message)),
            );
        if self.session.mode == GridMode::Table {
            strip = strip.child(kit::tool_button("grid-retry", Some(IconName::RotateCcw), t("grid.action.retry"), retry));
        }
        Some(strip.into_any_element())
    }

    /// 单元格内编辑器的锚定面板（R7）：画在正在编辑的格子正下方，跟着格子走，不再是底部辅助栏。
    /// 按列类型族给出：日期/日期时间的日历与“现在/今天”，时间的“现在”，布尔的开关，枚举的下拉；
    /// 输入与列类型不符时在这里就地报错。普通文本列没有面板，保持格子干净。
    /// 面板上的动作只改输入框或直接暂存这一格；Enter/Tab 提交、Esc 取消的语义不变。
    #[inline(never)]
    fn build_edit_panel(&mut self, p: &Palette, entity: &Entity<GridPane>, window: &mut Window, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        let target = self.edit_spot()?;
        // 详情里的面板嵌在字段下面，不浮起来；报错由字段自己写在输入框下。
        let docked = self.edit_target.is_none();
        let column = target.column;
        let family = self.session.column_type(column).map(crate::grid::value_family);
        let temporal_kind = self.edit_temporal_kind(column);
        let choices = self.session.column_choices(column).to_vec();
        // 开关：真正的布尔类型写 true/false；以整数存放的开关（方言决定，如 MySQL tinyint(1)）写 1/0。
        let flag = self.edit_flag_column(column);
        let boolean = family == Some(crate::grid::ValueFamily::Bool) || flag;
        let (on_value, off_value) = if flag && family != Some(crate::grid::ValueFamily::Bool) { ("1", "0") } else { ("true", "false") };
        let error = self.edit_error.clone().filter(|_| !docked);
        // 普通列没有选择器也没有报错：不浮出面板，NULL / 默认 / 放大收在格子右侧的图标组里，
        // 快捷键提示在状态栏，下方各行不被挡住（R1）。
        if error.is_none() && choices.is_empty() && !boolean && temporal_kind.is_none() {
            return None;
        }
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let current = self.spot_input().read(cx).value().to_string();
        let pick = |id: SharedString, label: SharedString, value: Option<String>, selected: bool| {
            let owner = entity.clone();
            let button = kit::tool_button(id, None, label, move |_, _, cx| {
                let value = value.clone();
                owner.update(cx, |pane, cx| pane.pick_edit_value(value, cx));
            })
            .xsmall();
            if selected { button.selected(true) } else { button }
        };
        let geometry = self.edit_geometry.clone();
        let mut panel = div()
            .id("grid-edit-panel")
            .debug_selector(|| "grid-edit-panel".to_owned())
            .test_support()
            .occlude()
            .relative()
            // 面板量自己的高度：方向和上一帧用的不一致时再画一帧，第一次打开在窗口底部也会翻到上方。
            .child(
                gpui_kit::canvas(
                    move |area, window, _| {
                        let mut current = geometry.get();
                        current.panel_h = f32::from(area.size.height);
                        geometry.set(current);
                        if !docked && edit_panel_above(current) != current.above {
                            window.refresh();
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .flex()
            .flex_col()
            .gap(px(Space::SM))
            .map(|this| {
                if docked {
                    return this.w_full().pt(px(Space::XS));
                }
                this.min_w(px(220.)).max_w(px(360.)).p(px(Space::MD)).bg(p.raised).border_1().border_color(p.line_soft).rounded(px(Radius::PANEL)).shadow_lg()
            });
        if let Some(error) = error {
            panel = panel.child(
                div()
                    .id("grid-edit-error")
                    .debug_selector(|| "grid-edit-error".to_owned())
                    .test_support()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(TypeScale::SM))
                    .text_color(p.danger)
                    .child(kit::icon(IconName::CircleAlert, 13., p.danger))
                    .child(div().min_w(px(0.)).child(SharedString::from(error))),
            );
        }
        if !choices.is_empty() {
            // 枚举：可选值一列排开，点一下就暂存；仍可直接在格子里输入。
            let mut list = div().id("grid-edit-choices").debug_selector(|| "grid-edit-choices".to_owned()).test_support().flex().flex_col().gap(px(2.));
            for (index, choice) in choices.iter().enumerate() {
                list = list.child(pick(SharedString::from(format!("grid-edit-choice-{index}")), SharedString::from(choice.clone()), Some(choice.clone()), *choice == current));
            }
            panel = panel.child(list);
        } else if boolean {
            // 布尔：开 / 关两档，写成 true / false，由各方言的布尔字面量规则落库。
            let on = matches!(current.trim().to_ascii_lowercase().as_str(), "t" | "true" | "1" | "yes");
            let off = matches!(current.trim().to_ascii_lowercase().as_str(), "f" | "false" | "0" | "no");
            panel = panel.child(
                div()
                    .id("grid-edit-bool")
                    .debug_selector(|| "grid-edit-bool".to_owned())
                    .test_support()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(pick("grid-edit-true".into(), t("grid.bool.true"), Some(on_value.to_owned()), on))
                    .child(pick("grid-edit-false".into(), t("grid.bool.false"), Some(off_value.to_owned()), off)),
            );
        }
        if let Some(kind) = temporal_kind {
            // 顶部一行实时解析格子里键入的文字：可保存的规整结果、或不能保存的原因。
            let parsed = temporal::normalize(kind, &current);
            let (status_icon, status_color, status_text) = match &parsed {
                Ok(None) => (IconName::Info, p.text_faint, SharedString::from(i18n::fill(&i18n::text(locale, "grid.temporal.format"), &[("format", kind.format_hint())]))),
                Ok(Some(normalized)) if normalized == current.trim() => (IconName::CircleCheck, p.ok, SharedString::from(
                    temporal::describe(kind, normalized, locale, chrono::Local::now().naive_local()).unwrap_or_else(|| normalized.clone()),
                )),
                Ok(Some(normalized)) => (IconName::CornerDownLeft, p.accent_text, SharedString::from(i18n::fill(&i18n::text(locale, "grid.temporal.willSave"), &[("value", normalized)]))),
                Err(()) if temporal::special_value(&current) => (IconName::Info, p.text_faint, SharedString::from(current.trim().to_owned())),
                Err(()) => (IconName::TriangleAlert, p.danger, SharedString::from(i18n::fill(&i18n::text(locale, "grid.temporal.invalid"), &[("format", kind.format_hint())]))),
            };
            panel = panel.child(
                div()
                    .id("grid-edit-temporal-status")
                    .debug_selector(|| "grid-edit-temporal-status".to_owned())
                    .test_support()
                    .flex()
                    .items_center()
                    .gap(px(Space::SM))
                    .child(kit::icon(status_icon, 13., status_color))
                    .child(div().flex_1().min_w(px(0.)).truncate().text_size(px(TypeScale::XS)).text_color(status_color).child(status_text)),
            );
            let digits = self.edit_precision(cx);
            let parts = temporal::split(kind, &current);
            let time_inputs = if kind == temporal::TemporalKind::Date {
                Vec::new()
            } else {
                self.ensure_time_inputs(window, cx);
                // 没有焦点的段跟着主输入框走；正在键入的那一段不去打断它。
                for (field, input) in &self.time_inputs {
                    if input.read(cx).focus_handle(cx).is_focused(window) {
                        continue;
                    }
                    let wanted = parts.as_ref().map(|parts| temporal::field_text(parts.time, *field, digits)).unwrap_or_default();
                    if input.read(cx).value() != wanted.as_str() {
                        input.update(cx, |state, cx| state.set_value(wanted, window, cx));
                    }
                }
                self.time_inputs.iter().filter(|(field, _)| *field != temporal::TimeField::Fraction || digits > 0).cloned().collect()
            };
            let today = chrono::Local::now().date_naive();
            let selected = parts.as_ref().and_then(|parts| parts.date);
            let (year, month) = crate::ui::datetime::resolve_month(self.picker_cursor, selected, today);
            let props = crate::ui::datetime::PickerProps {
                kind,
                locale,
                selected,
                today,
                year,
                month,
                view: self.picker_cursor.view,
                time_inputs,
                nullable: self.session.column_nullable(column),
                restorable: target.original.is_some(),
            };
            let owner = entity.downgrade();
            let on: crate::ui::datetime::PickerHandler = Rc::new(move |action, window, cx| {
                if let Some(owner) = owner.upgrade() {
                    owner.update(cx, |pane, cx| pane.picker_action(action, window, cx));
                }
            });
            panel = panel.child(crate::ui::datetime::render(props, p, on));
        }
        Some(panel.into_any_element())
    }

    /// 单元格编辑栏；选区设值时说清会写到几格。
    #[inline(never)]
    fn render_edit_bar(&self, p: &Palette, entity: &Entity<GridPane>) -> Option<gpui_kit::AnyElement> {
        let target = self.edit_target.as_ref().filter(|target| !target.cells.is_empty())?;
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let hint = if target.cells.is_empty() {
            t("shell.shortcuts.editCell")
        } else {
            SharedString::from(i18n::fill(&i18n::text(locale, "grid.write.setValueHint"), &[("count", &target.cells.len().to_string())]))
        };
        let input = self.edit_input.clone();
        let set_null = {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                entity.update(cx, |pane, cx| {
                    let _ = pane.command("grid-set-null", cx);
                });
            }
        };
        Some(
            div()
                .id("grid-edit")
                .flex_none()
                .px(px(12.))
                .py(px(8.))
                .flex()
                .items_center()
                .gap(px(10.))
                .bg(p.accent_soft)
                .border_t_1()
                .border_color(p.accent)
                .child(kit::icon(IconName::Pencil, 14., p.accent_text))
                .child(div().flex_1().child(kit::text_input("grid-edit-input", &input, hint).small()))
                .child(kit::tool_button("grid-set-null", None, t("grid.value.null"), set_null))
                .child(kit::kbd("Enter", p))
                .child(kit::kbd("Esc", p))
                .into_any_element(),
        )
    }

    /// 单元格值查看面板与其说明行；没有打开查看时为空。
    /// 记录面板展开时，右侧记录面板已内嵌 `FormatViewer`，底部不再重复渲染同一格的 `#grid-value`。
    #[inline(never)]
    fn render_value_viewer(&self, p: &Palette, entity: &Entity<GridPane>, cx: &mut Context<Self>) -> Vec<gpui_kit::AnyElement> {
        if self.record_open && !self.session.column_names().is_empty() && self.session.loaded_len() > 0 {
            return Vec::new();
        }
        let Some(shown) = self.session.viewer() else {
            return Vec::new();
        };
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let state = self.session.viewer_state().cloned();
        let phase = state.as_ref().map(|state| state.phase).unwrap_or(CellPhase::Preview);
        // 预览、加载、完整和错误各有自己的标记：预览绝不被读成原值。
        let tag = match phase {
            CellPhase::Preview => t("grid.value.previewTag"),
            CellPhase::Loading => t("grid.value.loadingTag"),
            CellPhase::Full => t("grid.value.fullTag"),
            CellPhase::Error => t("grid.value.errorTag"),
        };
        let body = match phase {
            CellPhase::Loading => t("grid.value.loadingFull"),
            CellPhase::Error => SharedString::from(state.as_ref().map(|state| state.message.clone()).unwrap_or_default()),
            _ => SharedString::from(if shown.body.is_empty() { shown.label.clone() } else { shown.body.clone() }),
        };
        let column_name = state.as_ref().map(|state| state.column_name.clone()).unwrap_or_default();
        let column_type = self
            .session
            .viewer_cell()
            .and_then(|(_, column)| self.session.column_type(column))
            .map(|kind| kind.to_uppercase())
            .unwrap_or_default();
        let source = SharedString::from(self.session.banner());
        let copy = {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                entity.update(cx, |pane, cx| {
                    let _ = pane.command("grid-value-copy", cx);
                });
            }
        };
        let close = {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                entity.update(cx, |pane, cx| {
                    let _ = pane.command("grid-value-close", cx);
                });
            }
        };
        let embed = self.format_viewer.clone().filter(|_| !self.record_open);
        let mut panel = div()
            .id("grid-value")
            .debug_selector(|| format!("grid-value-{phase:?}").to_lowercase())
            .test_support()
            .role(gpui_kit::Role::Dialog)
            .aria_label(t("grid.value.copyValue"))
            .flex_none()
            .max_h(px(if embed.is_some() { 460. } else { 180. }))
            .scroll_area_y()
            .px(px(Space::LG))
            .py(px(Space::MD))
            .border_t_1()
            .border_color(p.line_soft)
            .bg(p.chrome)
            .flex()
            .flex_col()
            .gap(px(Space::SM))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(Space::MD))
                    // 列名与类型放在最前面：用户先确认看的是哪一格；完整值不再挂“完整”标签，只有预览 / 加载 / 失败才标出来。
                    .when(phase != CellPhase::Full, |this| this.child(kit::eyebrow(tag, p)))
                    .child(div().flex_none().text_size(px(TypeScale::SM)).font_weight(gpui_kit::FontWeight::SEMIBOLD).text_color(p.text).child(SharedString::from(column_name.clone())))
                    .when(!column_type.is_empty(), |this| {
                        this.child(
                            div()
                                .flex_none()
                                .px(px(Space::XS))
                                .rounded(px(Radius::TAG))
                                .bg(p.badge)
                                .text_size(px(TypeScale::XS))
                                .text_color(p.text_faint)
                                .child(SharedString::from(column_type.clone())),
                        )
                    })
                    .child(div().id("grid-value-source").flex_1().min_w(px(0.)).truncate().text_size(px(TypeScale::XS)).text_color(p.text_faint).tooltip_text(source.clone()).child(source))
                    .child(kit::icon_button("grid-value-copy", IconName::Copy, t("grid.value.copyValue"), copy))
                    .child(kit::icon_button("grid-value-close", IconName::X, t("grid.value.close"), close)),
            );
        if let Some(viewer) = embed {
            panel = panel.child(div().h(px(280.)).min_h(px(180.)).child(viewer));
        } else {
            panel = panel.child(div().font_family(cx.theme().mono_font_family.clone()).text_size(px(TypeScale::SM)).child(body));
        }
        if phase == CellPhase::Error {
            let retry = {
                let entity = entity.clone();
                move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                    entity.update(cx, |pane, cx| {
                        let _ = pane.command("grid-value-retry", cx);
                    });
                }
            };
            panel = panel.child(kit::tool_button("grid-value-retry", None, t("grid.value.retry"), retry));
        }
        let mut items = vec![panel.into_any_element()];
        let reason = self.session.viewer_reason();
        if !reason.is_empty() {
            items.push(
                div()
                    .id("grid-value-reason")
                    .flex_none()
                    .px(px(14.))
                    .pb(px(8.))
                    .bg(p.chrome)
                    .text_size(px(TypeScale::SM))
                    .text_color(p.text_muted)
                    .child(SharedString::from(reason))
                    .into_any_element(),
            );
        }
        items
    }

    /// 变更预览浮层：写入前列出将执行的 SQL，确认或取消。
    #[inline(never)]
    fn render_preview(&self, p: &Palette, entity: &Entity<GridPane>, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        if !self.session.preview_open() {
            return None;
        }
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let sql = self.session.preview_sql().join("\n");
        let backdrop_owner = entity.clone();
        let copy_owner = entity.clone();
        let copy_sql = sql.clone();
        let busy = self.committing;
        let unverified = self.session.outcome_unverified();
        let confirm_label = if busy { t("grid.preview.committing") } else { t("grid.preview.confirm") };
        let failure = self.session.commit_error().cloned().map(|failure| self.render_commit_failure(&failure, p, cx));
        let card = kit::modal_surface("grid-preview", t("grid.preview.title"), kit::ModalWidth::PREVIEW, p)
            .debug_selector(|| "grid-preview".to_owned())
            .p(px(Space::XL))
            .gap(px(Space::MD))
            .child(
                div()
                    .flex_none().flex().flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(Space::MD))
                    .child(kit::title(t("grid.preview.title"), TypeScale::LG, p))
                    .child(
                        kit::tool_button("grid-preview-copy", Some(IconName::Copy), t("grid.preview.copySql"), move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_sql.clone()));
                            copy_owner.update(cx, |pane, cx| {
                                pane.set_notice(i18n::text(pane.locale, "grid.preview.copied"));
                                cx.notify();
                            });
                        })
                        .xsmall(),
                    ),
            )
            .child(
                div()
                    .id("grid-preview-content")
                    .test_support()
                    .min_h(px(Space::ZERO))
                    .scroll_area_y()
                    .child(kit::muted(SharedString::from(self.session.display_banner()), p))
                    .children(failure)
                    .child(
                        div()
                            .id("grid-preview-sql")
                            .mt(px(Space::MD))
                            .p(px(Space::LG))
                            .rounded(px(Radius::CONTROL))
                            .bg(p.sunken)
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_size(px(TypeScale::SM))
                            .text_color(p.text)
                            .child(SharedString::from(sql)),
                    ),
            )
            .child(
                div()
                    .flex_none().flex().flex_wrap()
                    .items_center()
                    .justify_end()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("grid-preview-hint")
                            .test_support()
                            .flex_1()
                            // 按钮多时提示自己占一行，不被挤成一字一行。
                            .min_w(px(PREVIEW_HINT_MIN_W))
                            .child(kit::muted(t(self.preview_hint_key()), p)),
                    )
                    // 按钮是一组：放不下时整组换到下一行，不把“确认写入”单独甩下去。
                    .child(
                        div()
                            .max_w_full()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_end()
                            .gap(px(Space::MD))
                            .when(unverified, |this| {
                                this.when(self.session.mode == GridMode::Table, |this| {
                                    this.child(kit::secondary_button("grid-outcome-refresh", Some(IconName::RefreshCw), t("grid.commit.refreshCheck"), pane_click(entity, "grid-refresh")))
                                })
                                .child(kit::secondary_button("grid-outcome-verified", None, t("grid.commit.markVerified"), pane_click(entity, "grid-outcome-verified")))
                            })
                            .child(grid_button("grid-preview-cancel", false, t("grid.preview.cancel"), busy, false, entity.clone()))
                            .child(grid_button("grid-preview-confirm", true, confirm_label, busy, unverified, entity.clone())),
                    ),
            );
        // 写入中取消不了：`cancel_preview` 留着弹窗，提示行说明正在写入。
        Some(kit::page_dialog_on(
            "grid-preview-backdrop",
            "grid-preview",
            card,
            &self.preview_focus,
            true,
            move |_, cx| backdrop_owner.update(cx, |pane, cx| pane.cancel_preview(cx)),
            p,
        ))
    }

    /// 预览顶部的写入失败说明：来源、原始原因、错误码/补充、失败语句、对应行/列，以及已写入/未写入的范围。
    fn render_commit_failure(&self, failure: &session::CommitFailure, p: &Palette, cx: &App) -> gpui_kit::AnyElement {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let scope = SharedString::from(written_scope_text(failure.written, self.session.preview_sql().len(), locale));
        let reason = localize_grid_failure_message(&failure.message, failure.error.as_ref(), locale);
        let meta = failure.error.as_ref().map(|error| {
            let source = i18n::fill(&i18n::text(locale, "grid.failure.source"), &[("source", &i18n::text(locale, failure_source_key(error.source)))]);
            let category = i18n::fill(&i18n::text(locale, "grid.failure.category"), &[("category", &i18n::text(locale, failure_category_key(error.category)))]);
            let mut parts = vec![source, category];
            if let Some(code) = error.code.as_deref().filter(|code| !code.trim().is_empty()) {
                parts.push(i18n::fill(&i18n::text(locale, "grid.failure.code"), &[("code", code)]));
            }
            if let Some(detail) = error.detail.as_deref().filter(|detail| !detail.trim().is_empty()) {
                parts.push(i18n::fill(&i18n::text(locale, "grid.failure.detail"), &[("detail", detail)]));
            }
            if let Some(hint) = error.hint.as_deref().filter(|hint| !hint.trim().is_empty()) {
                parts.push(i18n::fill(&i18n::text(locale, "grid.failure.hint"), &[("hint", hint)]));
            }
            parts.join(" · ")
        });
        let location = {
            let mut parts = Vec::new();
            if let Some(row) = failure.row_id.as_deref().filter(|row| !row.is_empty()) {
                parts.push(i18n::fill(&i18n::text(locale, "grid.failure.row"), &[("row", row)]));
            }
            if let Some(column) = failure.column.as_deref().filter(|column| !column.is_empty()) {
                parts.push(i18n::fill(&i18n::text(locale, "grid.failure.column"), &[("column", column)]));
            }
            (!parts.is_empty()).then(|| i18n::fill(&i18n::text(locale, "grid.failure.location"), &[("location", &parts.join(" · "))]))
        };
        let copy = [Some(reason.as_str()), location.as_deref(), Some(scope.as_ref()), meta.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n");
        div()
            .id("grid-preview-error")
            .mt(px(Space::MD))
            .debug_selector(|| "grid-preview-error".to_owned())
            .test_support()
            .flex()
            .flex_col()
            .gap(px(Space::SM))
            .p(px(Space::MD))
            .rounded(px(Radius::CONTROL))
            .bg(p.danger_soft)
            .child(
                div()
                    .flex().flex_wrap()
                    .items_center()
                    .gap(px(Space::SM))
                    .text_size(px(TypeScale::SM))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(p.danger)
                    .child(kit::icon(IconName::CircleAlert, 13., p.danger))
                    .child(t(if self.session.outcome_unverified() { "grid.preview.unknownTitle" } else { "grid.preview.failedTitle" }))
                    .child(div().flex_1())
                    .child(kit::tool_button("grid-failure-copy", Some(IconName::Copy), t("query.error.copy"), move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                    }).xsmall()),
            )
            .child(div().id("grid-failure-reason").text_size(px(TypeScale::MD)).text_color(p.text).child(SharedString::from(reason)))
            .child(div().text_size(px(TypeScale::SM)).font_weight(gpui_kit::FontWeight::MEDIUM).text_color(p.danger).child(scope))
            .when_some(location, |this, location| {
                this.child(div().id("grid-failure-location").text_size(px(TypeScale::SM)).text_color(p.text).child(SharedString::from(location)))
            })
            .when_some(meta, |this, meta| {
                this.child(div().id("grid-failure-meta").text_size(px(TypeScale::SM)).text_color(p.text_muted).child(SharedString::from(meta)))
            })
            .when_some(failure.statement.clone(), |this, statement| {
                this.child(kit::eyebrow(t("grid.preview.failedStatement"), p)).child(
                    div()
                        .id("grid-preview-failed-sql")
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_size(px(TypeScale::XS))
                        .text_color(p.text)
                        .child(SharedString::from(statement)),
                )
            })
            .into_any_element()
    }

    fn search_input(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some(state) = &self.search {
            if self.search_hint_locale != self.locale {
                let hint = SharedString::from(i18n::text(self.locale, "ui.grid.searchPlaceholder"));
                state.update(cx, |state, cx| state.set_placeholder(hint, window, cx));
                self.search_hint_locale = self.locale;
            }
            return state.clone();
        }
        let placeholder = SharedString::from(i18n::text(self.locale, "ui.grid.searchPlaceholder"));
        let state = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let subscription = cx.subscribe(&state, |this, state, event: &InputEvent, cx| match event {
            InputEvent::Change => {
                this.search_text = state.read(cx).value().to_string();
                let _ = this.command("grid-search", cx);
                cx.notify();
            }
            // Enter 下一处、Shift+Enter 上一处（↑/↓ 由查找栏在捕获阶段接住）。
            InputEvent::PressEnter { shift, .. } => {
                this.suppress_enter = Some(std::time::Instant::now());
                let _ = this.command(if *shift { "grid-find-prev" } else { "grid-find-next" }, cx);
                cx.notify();
            }
            _ => {}
        });
        self.search_subscription = Some(subscription);
        self.search = Some(state.clone());
        state
    }
}

fn pane_click(entity: &Entity<GridPane>, id: &'static str) -> impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static {
    let entity = entity.clone();
    move |_, _, cx| {
        entity.update(cx, |pane, cx| {
            let _ = pane.command(id, cx);
        });
    }
}

fn grid_icon(id: &'static str, icon: IconName, label: SharedString, entity: Entity<GridPane>) -> kit::IconButton {
    kit::icon_button(id, icon, label, move |_, _, cx| {
        entity.update(cx, |pane, cx| {
            let _ = pane.command(id, cx);
        });
    })
}

fn grid_button(id: &'static str, primary: bool, label: SharedString, busy: bool, blocked: bool, entity: Entity<GridPane>) -> impl IntoElement {
    let click = move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
        entity.update(cx, |pane, cx| {
            if id.ends_with("confirm") {
                pane.confirm(cx);
            } else {
                pane.cancel_preview(cx);
            }
        });
    };
    // 写入执行中两个按钮都禁用：确认显示进行中，取消不能丢掉还在路上的结果。
    if primary {
        kit::primary_button(id, Some(IconName::Check), label, click).loading(busy).disabled(busy || blocked)
    } else {
        kit::secondary_button(id, None, label, click).disabled(busy)
    }
}

#[derive(Default)]
struct SheetDelegate {
    columns: Vec<(String, f32, bool)>,
    row_count: usize,
    /// 从 GridPane 内发起自适应时使用，避免读取正在更新的父实体；调用后立即释放。
    fit_labels: Option<(usize, Vec<String>)>,
    /// 当前排序列（数据列下标）与方向。表头据此标出 ↑/↓，与焦点无关。
    sort: Option<(usize, bool)>,
    has_more: bool,
    loading: bool,
    /// 会话选区的区域与减选的洞（行起、列起、行止、列止，数据列下标）。
    /// 格子据此逐格画高亮，和复制、统计读的是同一份；行号列属于整行。
    selected: SelectionPaint,
    visible_start: usize,
    visible_seen: bool,
    owner: Option<gpui_kit::WeakEntity<GridPane>>,
    locale: Locale,
    writable: bool,
    dirty: bool,
    /// 焦点格适用外键导航（列有真实外键且行已定位）；菜单项只在适用行出现。
    fk: bool,
    /// 当前窗口里还没读到原值的预览格子数：大于零才给"读取完整值"入口。
    unresolved: usize,
    /// 界面第 n 个数据列对应的逻辑列；隐藏列不在里面。
    visible: Vec<usize>,
    /// 逻辑列总数：选区矩形和"整行点亮行号"都按逻辑列算。
    logical_count: usize,
    /// 被隐藏的列（逻辑列号、列名），表头菜单用它给出恢复入口。
    hidden: Vec<(usize, String)>,
    /// 当前冻结边界的逻辑列。
    frozen_column: Option<usize>,
    /// 是否存在自定义列顺序。
    reordered: bool,
    /// 有没有选区：空选区时"复制为"禁用。
    has_selection: bool,
    /// 与可见数据列对齐的表头：类型缩写、主键、外键。
    headers: Vec<session::ColumnHeader>,
    /// 每个逻辑列是不是日期 / 时间列；悬停说明据此给出星期和相对时间。
    temporal: Vec<Option<temporal::TemporalKind>>,
    cell_dirty: bool,
    row_dirty: bool,
    /// 只读时写操作禁用的原因，悬停时显示。
    write_reason: String,
    /// 正在原位编辑的格子（已读取行下标、逻辑列）；输入框直接画在这一格里。
    editing: Option<(usize, usize)>,
    edit_input: Option<Entity<InputState>>,
    /// 正在编辑的格子下方的锚定面板（日历、布尔、枚举、就地报错）；由 GridPane 每帧放进来，画一次就取走。
    edit_panel: Option<gpui_kit::AnyElement>,
    /// 编辑格右侧的小图标组（NULL / 默认值 / 放大）：嵌在格子里，不再浮出一块面板盖住下方各行（R1）。
    edit_actions: Option<EditActions>,
    /// 单元格左右内边距：按当前密度发布，正文格与表头格共用同一个值。
    cell_pad: gpui_kit::Edges<Pixels>,
    /// 键盘焦点所在的格子（已读取行下标、逻辑列）：只有键盘刚动过、焦点还在网格里时才画焦点环。
    focus_ring: Option<(usize, usize)>,
    /// 当前单元格（已读取行下标、逻辑列）：键盘不在网格里时也留着，当前行浅底和当前格边框按它画。
    current: Option<(usize, usize)>,
    /// 每个逻辑列能不能作为外键跳转的起点；格子有没有值再逐格判断。
    jumps: Vec<bool>,
    /// 与 GridPane 共用的编辑几何：格子测量自己的位置，面板测量自己的高度，下一帧据此决定上翻。
    edit_geometry: Rc<std::cell::Cell<EditGeometry>>,
    /// 最近一帧屏幕上真实放得下的行数；会话据此更新翻页步长和可见窗口。
    visible_len: usize,
    /// 查找命中的格子（已读取行下标、逻辑列）与当前命中；查找栏收起时为空。
    find_hits: Rc<std::collections::HashSet<(usize, usize)>>,
    find_current: Option<(usize, usize)>,
    /// 每个显示行的稳定行键（行 id 的哈希）：格子元素 id 用它，不随显示序号漂移。
    row_ids: Rc<Vec<u64>>,
}

impl SheetDelegate {
    /// 表格列号（含行号列）→ 逻辑数据列。
    fn logical(&self, col_ix: usize) -> Option<usize> {
        col_ix.checked_sub(1).and_then(|display| self.visible.get(display).copied())
    }

    /// 这一格画不画跳转箭头：先看列级标志，再看这一行的外键值齐不齐。
    fn can_jump(&self, row_ix: usize, column: usize, cx: &App) -> bool {
        self.jumps.get(column).copied().unwrap_or(false)
            && self.owner.as_ref().and_then(|owner| owner.upgrade()).is_some_and(|owner| owner.read(cx).session.can_jump(row_ix, column))
    }

    /// DataTable 只请求可见格；文字与暂存标记直接来自会话，不保留全量显示副本。
    fn cell_at(&self, row_ix: usize, col_ix: usize, cx: &App) -> Option<(String, u8)> {
        if row_ix >= self.row_count {
            return None;
        }
        let owner = self.owner.as_ref()?.upgrade()?;
        let grid = &owner.read(cx).session;
        if row_ix >= grid.loaded_len() {
            return None;
        }
        if col_ix == 0 {
            let state = grid.cell_dirty_state(row_ix, 0);
            let mark = if matches!(state, session::CellDirty::Inserted | session::CellDirty::Deleted) { dirty_mark(state) } else { 0 };
            return Some((grid.row_number(row_ix), mark));
        }
        let column = self.logical(col_ix)?;
        grid.column_type(column)?;
        Some((grid.cell_label(row_ix, column), dirty_mark(grid.cell_dirty_state(row_ix, column))))
    }

    /// 这一行是不是还没提交的新增行。
    fn row_inserted(&self, row_ix: usize, cx: &App) -> bool {
        let Some(owner) = self.owner.as_ref().and_then(|owner| owner.upgrade()) else {
            return false;
        };
        owner.read(cx).session.row_inserted(row_ix)
    }

    /// 这一格要标红的原因：提交前校验问题、暂存校验失败或写入失败。行号列只看整行（新增/删除）失败。
    fn cell_issue_at(&self, row_ix: usize, col_ix: usize, cx: &App) -> Option<String> {
        let owner = self.owner.as_ref()?.upgrade()?;
        let owner = owner.read(cx);
        if row_ix >= owner.session.loaded_len() {
            return None;
        }
        owner.session.cell_issue(row_ix, self.logical(col_ix))
    }

    /// 这一格的语义（NULL / 空字符串 / 大值预览）：与 `cell_label` 同一套判据，只是不拼显示文本。
    /// 界面据此决定是否弱化斜体、给什么悬停提示，不再拿显示文本和 "NULL" 字面量比较。
    fn cell_kind_at(&self, row_ix: usize, col_ix: usize, cx: &App) -> session::CellKind {
        let Some(column) = self.logical(col_ix) else {
            return session::CellKind::Unset;
        };
        let Some(owner) = self.owner.as_ref().and_then(|owner| owner.upgrade()) else {
            return session::CellKind::Unset;
        };
        let owner = owner.read(cx);
        if row_ix >= owner.session.loaded_len() {
            return session::CellKind::Unset;
        }
        owner.session.cell_kind_at(row_ix, column)
    }
}

/// 一个格子是否落在会话选择的矩形里。列 0 是行号列，它只表示"整行被选中"：
/// 只有矩形从首列一直盖到末列（行头选择、横跨整行拖选、全选）才点亮行号，
/// 单格选择或只覆盖部分列的矩形不会把行号格当成第一个数据列的颜色。
/// `column` 是逻辑数据列；None 表示行号列。隐藏列不改变矩形的逻辑范围。
fn cell_selected(
    paint: &SelectionPaint,
    row_ix: usize,
    column: Option<usize>,
    data_columns: usize,
) -> bool {
    let covered = |row: usize, column: usize| {
        paint.regions.iter().any(|(row_start, column_start, row_end, column_end)| {
            row >= *row_start && row <= *row_end && column >= *column_start && column <= *column_end
        })
    };
    let holed = |row: usize, column: usize| {
        paint.holes.iter().any(|(row_start, column_start, row_end, column_end)| {
            row >= *row_start && row <= *row_end && column >= *column_start && column <= *column_end
        })
    };
    match column {
        None => {
            // 整行才亮行号：某一区域从首列盖到末列，并且这一行没被减选的洞挖掉。
            data_columns > 0
                && paint.regions.iter().any(|(row_start, column_start, row_end, column_end)| {
                    row_ix >= *row_start && row_ix <= *row_end && *column_start == 0 && column_end + 1 >= data_columns
                })
                && !(0..data_columns).all(|column| holed(row_ix, column))
        }
        Some(column) => covered(row_ix, column) && !holed(row_ix, column),
    }
}

/// 画高亮用的选区快照：区域加减选的洞，和会话里的 selection_regions/selection_holes 同源。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SelectionPaint {
    regions: Vec<(usize, usize, usize, usize)>,
    holes: Vec<(usize, usize, usize, usize)>,
}

impl SelectionPaint {
    /// 选区就是一格。
    fn single(&self) -> bool {
        self.holes.is_empty() && matches!(self.regions.as_slice(), [(row, column, row_end, column_end)] if row == row_end && column == column_end)
    }
}

/// 行内编辑中打开展开多行编辑的组合键（R1）。由编辑框的 `InputEvent::PressEnter { shift: true }`
/// 处理，只在编辑中生效，因此不登记到网格获得焦点时解析的 `keymap::SHORTCUTS` table 组。
const EDIT_EXPAND_CHORD: &str = "Shift+Enter";

/// 表格获得焦点时的快捷键：直接按快捷键注册表（`keymap::SHORTCUTS` 的 table 组）解析，
/// 帮助面板、菜单上的组合键与这里是同一份。由注册表自己绑定动作的项（如 ⌘F）不在这里处理。
/// 粘贴只在网格拿到键盘焦点时生效；编辑栏里的 Ctrl/⌘+V 仍由文本输入自己处理。
fn grid_shortcut(key: &str, secondary: bool, shift: bool) -> Option<&'static str> {
    grid_shortcut_with(key, secondary, false, shift)
}

/// 同 [`grid_shortcut`]，带 Alt：⌥⇧⌘C（复制为 SQL 值）和 ⇧⌘C（复制含表头）要分得开。
fn grid_shortcut_with(key: &str, secondary: bool, alt: bool, shift: bool) -> Option<&'static str> {
    let mac = cfg!(target_os = "macos");
    let lead = if secondary { if mac { "cmd-" } else { "ctrl-" } } else { "" };
    let exact = format!("{lead}{}{}{key}", if alt { "alt-" } else { "" }, if shift { "shift-" } else { "" });
    // Delete、F2 这类单键不区分 Shift。
    let loose = (!secondary).then(|| key.to_owned());
    crate::app::keymap::SHORTCUTS
        .iter()
        // Tab 由 GridNextCell/GridPrevCell 动作处理（走到边界要交还外壳），这一行只用于展示。
        .filter(|shortcut| shortcut.group == "table" && shortcut.bind.is_empty() && shortcut.id != "grid-next-cell")
        .find(|shortcut| {
            let strokes = crate::app::keymap::keystrokes(shortcut.chord_for(mac), mac);
            strokes.iter().any(|stroke| *stroke == exact || loose.as_deref() == Some(stroke.as_str()))
        })
        // 条目 id 即网格命令；只有粘贴的登记名与命令名不同。
        .map(|shortcut| if shortcut.id == "paste-cells" { "grid-paste" } else { shortcut.command.unwrap_or(shortcut.id) })
}

fn format_stat_num(value: f64) -> String {
    if (value - value.round()).abs() < 1e-9 && value.abs() < 1e15 {
        format!("{}", value.round() as i64)
    } else {
        let s = format!("{value:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

fn shortcut_hint(id: &str) -> Option<&'static str> {
    let mac = cfg!(target_os = "macos");
    Some(match id {
        "copy-region" => if mac { "⌘C" } else { "Ctrl+C" },
        "copy-sql-value" => if mac { "⌥⇧⌘C" } else { "Ctrl+Alt+Shift+C" },
        "grid-copy-with-header" => if mac { "⇧⌘C" } else { "Ctrl+Shift+C" },
        "select-all-cells" => if mac { "⌘A" } else { "Ctrl+A" },
        "grid-undo" => if mac { "⌘Z" } else { "Ctrl+Z" },
        "grid-paste" => if mac { "⌘V" } else { "Ctrl+V" },
        "edit-cell" => "F2",
        "mark-delete" => "Delete",
        _ => return None,
    })
}

fn menu_label(locale: Locale, key: &str, id: &str) -> SharedString {
    let text = i18n::text(locale, key);
    match shortcut_hint(id) {
        Some(hint) => SharedString::from(format!("{text}    {hint}")),
        None => SharedString::from(text),
    }
}

/// 表头菜单需要的状态：当前排序方向、是否有活动排序、能不能再藏一列、能否左右移动、是否重排过、哪些列被藏了、这一列是否已固定。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ColumnMenuState {
    sorted: Option<bool>,
    any_sorted: bool,
    can_hide: bool,
    can_move_left: bool,
    can_move_right: bool,
    reordered: bool,
    hidden: Vec<(usize, String)>,
    /// 这一列在冻结区里：菜单给“取消固定”，否则给“固定到此列”。
    pinned: bool,
}

#[inline(never)]
fn column_menu(
    menu: PopupMenu,
    owner: Option<gpui_kit::WeakEntity<GridPane>>,
    locale: Locale,
    column: usize,
    state: ColumnMenuState,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let mut menu = menu;
    let click = |id: &'static str, label: SharedString, owner: Option<gpui_kit::WeakEntity<GridPane>>| {
        PopupMenuItem::new(label).on_click(move |_, _, cx| {
            if let Some(owner) = owner.as_ref().and_then(|owner| owner.upgrade()) {
                owner.update(cx, |pane, cx| pane.column_command(column, id, cx));
            }
        })
    };
    // 排序与筛选。
    for (id, key) in [("column-sort-asc", "grid.menu.sortAsc"), ("column-sort-desc", "grid.menu.sortDesc"), ("column-clear-sort", "grid.menu.clearSort")] {
        if id == "column-clear-sort" && !state.any_sorted {
            menu = menu.item(column_disabled_item(locale, key, id, true, Some(i18n::text(locale, "grid.column.notSorted")), owner.clone(), column));
            continue;
        }
        let current = matches!((id, state.sorted), ("column-sort-asc", Some(false)) | ("column-sort-desc", Some(true)));
        let label = if current { SharedString::from(format!("✓ {}", i18n::text(locale, key))) } else { menu_label(locale, key, id) };
        menu = menu.item(click(id, label, owner.clone()));
    }
    menu = menu.item(click("column-filter", menu_label(locale, "grid.menu.filterColumn", "column-filter"), owner.clone()));
    // 固定与显隐。
    let pin_key = if state.pinned { "grid.column.unpin" } else { "grid.column.pin" };
    menu = menu.separator().item(click("column-pin-toggle", menu_label(locale, pin_key, "column-pin-toggle"), owner.clone()));
    let hide_reason = (!state.can_hide).then(|| i18n::text(locale, "grid.column.lastVisible"));
    menu = menu.item(column_disabled_item(locale, "grid.column.hide", "column-hide", !state.can_hide, hide_reason, owner.clone(), column));
    menu = menu.item(column_disabled_item(locale, "grid.column.showOnly", "column-show-only", !state.can_hide, None, owner.clone(), column));
    // 列宽与复制。
    menu = menu
        .separator()
        .item(click("column-fit", menu_label(locale, "grid.column.fit", "column-fit"), owner.clone()))
        .item(click("column-fit-all", menu_label(locale, "grid.column.fitAll", "column-fit-all"), owner.clone()))
        .item(click("column-copy-name", menu_label(locale, "grid.menu.copyColumnName", "column-copy-name"), owner.clone()))
        .separator()
        .item(click("column-open-panel", menu_label(locale, "grid.column.openPanel", "column-open-panel"), owner.clone()));
    let hidden = state.hidden.clone();
    let can_move_left = state.can_move_left;
    let can_move_right = state.can_move_right;
    let reordered = state.reordered;
    menu.submenu(SharedString::from(i18n::text(locale, "grid.column.menu")), window, cx, move |menu, _, _| {
        let mut menu = menu;
        menu = menu.item(column_disabled_item(locale, "grid.column.moveLeft", "column-move-left", !can_move_left, None, owner.clone(), column));
        menu = menu.item(column_disabled_item(locale, "grid.column.moveRight", "column-move-right", !can_move_right, None, owner.clone(), column));
        menu = menu.item(column_disabled_item(locale, "grid.column.resetOrder", "column-reset-order", !reordered, None, owner.clone(), column));
        for (hidden_index, name) in hidden.iter().cloned() {
            let owner_show = owner.clone();
            let label = SharedString::from(i18n::fill(&i18n::text(locale, "grid.column.show"), &[("name", &name)]));
            menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                if let Some(owner) = owner_show.as_ref().and_then(|owner| owner.upgrade()) {
                    owner.update(cx, |pane, cx| pane.column_command(hidden_index, "column-show", cx));
                }
            }));
        }
        menu.item(column_disabled_item(locale, "grid.column.showAll", "column-show-all", hidden.is_empty(), None, owner.clone(), column))
    })
}

fn column_disabled_item(
    locale: Locale,
    key: &'static str,
    id: &'static str,
    disabled: bool,
    reason: Option<String>,
    owner: Option<gpui_kit::WeakEntity<GridPane>>,
    column: usize,
) -> PopupMenuItem {
    let label = menu_label(locale, key, id);
    if disabled {
        let reason = reason.unwrap_or_default();
        PopupMenuItem::element(move |_, cx| {
            let p = Palette::of(cx);
            div()
                .id(SharedString::from(format!("grid-col-menu-{id}")))
                .test_support()
                .w_full()
                .px(px(8.))
                .py(px(4.))
                .text_size(px(TypeScale::SM))
                .text_color(p.text_faint)
                .child(label.clone())
                .tooltip_text(SharedString::from(reason.clone()))
        })
        .disabled(true)
    } else {
        PopupMenuItem::new(label).on_click(move |_, _, cx| {
            if let Some(owner) = owner.as_ref().and_then(|owner| owner.upgrade()) {
                owner.update(cx, |pane, cx| pane.column_command(column, id, cx));
            }
        })
    }
}


/// 末列之后的留白：横向滚到最右时末列（含右对齐的数字）不贴边。纵向滚动条另占一列，不在这段留白里。
pub(crate) fn grid_trailing_gap() -> gpui_kit::Pixels {
    px(Space::MD)
}

/// 表格右侧的纵向滚动条列：行放不下时才出现，宽度等于滚动条，表格因此变窄，不会被它盖住。
/// 顶上一段与表头同高、接着表头的分隔线，滚动条只对着数据行。
fn grid_vscroll_gutter(table: &Entity<TableState<SheetDelegate>>, header: Pixels, cx: &App) -> gpui_kit::AnyElement {
    use gpui_kit::component::scroll::Scrollbar;
    let handle = table.read(cx).vertical_scroll_handle.clone();
    // 与横向条带同理：是否溢出要画完才知道，变了再画一帧。两条都只会让对方更需要出现，不会来回跳。
    let overflows = |handle: &gpui_kit::UniformListScrollHandle| f32::from(handle.0.borrow().base_handle.max_offset().y) > 1.;
    let overflowing = overflows(&handle);
    let probe = {
        let handle = handle.clone();
        let table = table.downgrade();
        gpui_kit::canvas(
            move |_, _, cx| {
                if overflows(&handle) != overflowing {
                    let table = table.clone();
                    cx.defer(move |cx| {
                        let owner = table.upgrade().and_then(|table| table.read(cx).delegate().owner.clone());
                        if let Some(pane) = owner.and_then(|owner| owner.upgrade()) {
                            pane.update(cx, |_, cx| cx.notify());
                        }
                    });
                }
            },
            |_, _, _, _| {},
        )
        .size_0()
    };
    if !overflowing {
        return probe.into_any_element();
    }
    div()
        .id("grid-vscroll")
        .debug_selector(|| "grid-vscroll".to_owned())
        .flex_none()
        .w(Scrollbar::width())
        .h_full()
        .flex()
        .flex_col()
        .child(div().flex_none().h(header).bg(cx.theme().table_head).border_b_1().border_color(cx.theme().border))
        .child(div().relative().flex_1().min_h(px(0.)).child(Scrollbar::vertical(&handle).id("grid-vscroll-bar").viewport_from_layout().max_fps(60)))
        .child(probe)
        .into_any_element()
}

/// 表格下方的横向滚动条带：高度等于滚动条宽度，左侧让出冻结列（它们不随横向滚动）。
/// 与表格的横向滚动句柄同步；不和最后一行重叠。
fn grid_hscroll_band(table: &Entity<TableState<SheetDelegate>>, cx: &App) -> gpui_kit::AnyElement {
    use gpui_kit::component::scroll::Scrollbar;
    let state = table.read(cx);
    let frozen = state
        .delegate()
        .columns
        .iter()
        .enumerate()
        .filter(|(_, column)| column.2)
        .map(|(ix, column)| state.col_width(ix).unwrap_or(px(column.1)))
        .fold(px(0.), |sum, width| sum + width);
    let handle = state.horizontal_scroll_handle.clone();
    // 列都放得下时不留这条空白。是否溢出要等画完才量得出来：探针发现结论变了就再画一帧；
    // 条带只改变高度，不影响横向是否溢出，所以不会来回跳。
    let overflows = |handle: &gpui_kit::ScrollHandle| f32::from(handle.max_offset().x) > 1.;
    let overflowing = overflows(&handle);
    let probe = {
        let handle = handle.clone();
        let table = table.downgrade();
        gpui_kit::canvas(
            move |_, _, cx| {
                if overflows(&handle) != overflowing {
                    let table = table.clone();
                    cx.defer(move |cx| {
                        let owner = table.upgrade().and_then(|table| table.read(cx).delegate().owner.clone());
                        if let Some(pane) = owner.and_then(|owner| owner.upgrade()) {
                            pane.update(cx, |_, cx| cx.notify());
                        }
                    });
                }
            },
            |_, _, _, _| {},
        )
        .size_0()
    };
    if !overflowing {
        return probe.into_any_element();
    }
    div()
        .id("grid-hscroll")
        .debug_selector(|| "grid-hscroll".to_owned())
        .flex_none()
        .relative()
        .h(Scrollbar::width())
        .w_full()
        .child(div().absolute().top_0().bottom_0().right_0().left(frozen).child(Scrollbar::horizontal(&handle).id("grid-hscroll-bar").viewport_from_layout()))
        .child(probe)
        .into_any_element()
}

impl TableDelegate for SheetDelegate {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len().max(1)
    }

    fn rows_count(&self, _: &App) -> usize {
        self.row_count
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let (name, width, fixed) = self.columns.get(col_ix).cloned().unwrap_or_else(|| (" ".to_owned(), 120.0, false));
        // 行号列不能拉宽；冻结的数据列仍然能拉。宽度上限和会话里记宽度的上限一致。
        // 列宽来自会话记下的宽度；内边距来自当前密度，表格不再用自己的默认 8/4 一组常量。
        let mut column = Column::new(format!("c{col_ix}"), name)
            .width(px(width))
            // 内边距画在格子里面：选中、暂存、查找的底色和描边铺满整格，不留一圈空白。
            .paddings(gpui_kit::Edges::default())
            .resizable(col_ix != 0)
            .max_width(px(640.));
        // 第 0 列是行号列，不是数据列：整列选择在数据列之外没有意义。声明成不可选，
        // 表头点击就不会把表格切进列模式，也不会给 # 列和它的格子刷激活底色。
        if col_ix == 0 {
            column = column.selectable(false);
        }
        if fixed {
            column = column.fixed_left();
        }
        column
    }

    fn render_td(&mut self, row_ix: usize, col_ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let (text, mark) = self.cell_at(row_ix, col_ix, cx).unwrap_or_default();
        // 语义跟着值从会话回来：不再拿显示文本和 "NULL" 字面量比较，
        // 真正存着 "NULL" 的字符串是普通文本，NULL 与空字符串各自可辨认。
        let kind = self.cell_kind_at(row_ix, col_ix, cx);
        let null = kind == session::CellKind::Null;
        // 占位标签不是数据（R7/R20）：NULL 是弱色斜体；空字符串是更浅、更小的正体“空”（设置可留空）；
        // 新增行的“默认: …”“自动生成”是弱色正体。四者一眼可分，也不会和真的存着这些字的文本混在一起。
        let empty = kind == session::CellKind::Empty;
        let pending = matches!(kind, session::CellKind::Default | session::CellKind::Auto);
        let placeholder = null || empty || pending;
        let temporal_kind = self.logical(col_ix).and_then(|logical| self.temporal.get(logical).copied().flatten());
        let column_width = self.columns.get(col_ix).map(|column| column.1).unwrap_or(120.);
        let tooltip = match temporal_kind {
            Some(temporal_kind) if kind == session::CellKind::Text => temporal::describe(temporal_kind, &text, self.locale, chrono::Local::now().naive_local())
                .map(SharedString::from)
                .or_else(|| cell_tooltip(self.locale, kind, &text, column_width)),
            _ => cell_tooltip(self.locale, kind, &text, column_width),
        };
        // 校验问题或写入失败：红框，悬停直接说原因（盖过普通的长文本提示）。
        let issue = self.cell_issue_at(row_ix, col_ix, cx);
        let tooltip = issue.clone().map(SharedString::from).or(tooltip);
        // 行号与数字列右对齐、行号用弱色：数据列的位数可比，行号不和数据抢视线。
        let row_number = self.logical(col_ix).is_none();
        let numeric = row_number || self.logical(col_ix).and_then(|logical| self.headers.get(logical)).is_some_and(|header| header.numeric);
        let p = Palette::of(cx);
        // 表格的 SelectCell 不带修饰键和拖拽阶段，直接在格子上取鼠标事件：该格里按下、
        // 拖到另一格、松开都带着真实行列，不需要按像素反推行号。
        // 行号格不是数据格：按下、拖动都不改选择，也不会把第一列数据顺手选中。
        let logical = self.logical(col_ix);
        let owner = self.owner.clone().filter(|_| logical.is_some());
        let column = logical.unwrap_or(0);
        // 选中的每一格自己画底色，不是只让焦点那格亮：矩形里没有画的格子会让高亮和
        // 复制/统计说的范围对不上。行号列（col 0）只在整行被选中时亮，单格选择不点亮它。
        let selected = cell_selected(&self.selected, row_ix, logical, self.logical_count);
        // 只选中一格时它已经有边框和当前行的浅底，不再叠一层选区色；暂存的底色因此仍看得见。
        let filled = selected && !(self.selected.single() && logical.is_some());
        // 元素 id 绑定稳定行而不是显示序号：查找/排序/筛选让序号换了人时，悬停提示不会漂到别的行。
        let row_key = self.row_ids.get(row_ix).copied().unwrap_or(row_ix as u64);
        let cell_id = cell_key_id(row_key, col_ix);
        // R2：新增行整行浅色底，只在行号格左侧画一条色条；数据格不再各自带竖线，整行连成一片。
        let inserted_row = self.row_inserted(row_ix, cx);
        let (tone_bg, tone_line) = match mark {
            1 if inserted_row && !row_number => (Some(p.ok_soft), None),
            1 => (Some(p.ok_soft), Some(p.ok)),
            2 => (Some(p.warn_soft), Some(p.warn)),
            3 => (Some(p.danger_soft), Some(p.danger)),
            _ => (None, None),
        };
        let inserted_row = inserted_row && mark != 3;
        if let (Some(edit), Some(input)) = (self.editing, self.edit_input.as_ref()) {
            if logical.is_some() && edit == (row_ix, column) {
                // 原位编辑：输入框占满这一格，强调色描边；Enter 写入暂存，Esc 取消。
                let panel = self.edit_panel.take();
                // 面板方向取上一帧测得的几何：底部放不下且上方更宽裕时上翻，贴着格子上沿，不盖住格子。
                let geometry = self.edit_geometry.clone();
                let mut placed = geometry.get();
                placed.above = edit_panel_above(placed);
                geometry.set(placed);
                let above = placed.above;
                let actions = self.edit_actions.unwrap_or_default();
                let action_group = self.owner.clone().map(|owner| {
                    let t = |key: &str| SharedString::from(i18n::text(self.locale, key));
                    let run = |owner: gpui_kit::WeakEntity<GridPane>, command: &'static str| {
                        move |_: &gpui_kit::ClickEvent, window: &mut Window, cx: &mut App| {
                            if let Some(pane) = owner.upgrade() {
                                pane.update(cx, |pane, cx| {
                                    if command == "grid-edit-expand" {
                                        pane.expand_edit_to_viewer(window, cx);
                                    } else {
                                        let _ = pane.command(command, cx);
                                    }
                                });
                            }
                        }
                    };
                    div()
                        .id("grid-edit-actions")
                        .debug_selector(|| "grid-edit-actions".to_owned())
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(Space::XXS))
                        .pr(px(Space::XXS))
                        .when(actions.null, |this| {
                            this.child(kit::icon_button("grid-edit-null", IconName::Ban, t("grid.value.setNull"), run(owner.clone(), "grid-set-null")).xsmall())
                        })
                        .when(actions.default, |this| {
                            this.child(kit::icon_button("grid-edit-default", IconName::RotateCcw, t("grid.value.setDefault"), run(owner.clone(), "grid-set-default")).xsmall())
                        })
                        .child(
                            kit::icon_button("grid-edit-expand", IconName::Maximize2, t("grid.edit.expand"), run(owner.clone(), "grid-edit-expand"))
                                .xsmall()
                                .tooltip(SharedString::from(format!("{} ({})", i18n::text(self.locale, "grid.edit.expand"), crate::app::keymap::display_chord(EDIT_EXPAND_CHORD)))),
                        )
                        .test_support()
                });
                return div()
                    .id(cell_id)
                    .debug_selector(move || format!("grid-cell-{row_ix}-{col_ix}"))
                    .key_context(GRID_EDIT_CONTEXT)
                    // 输入框在文字两端交还的 ←/→：停在这一格，光标不动（见 GridPane::new 的绑定）。
                    .on_action(|_: &GridEditStay, _, _| {})
                    .relative()
                    .size_full()
                    .flex()
                    .items_center()
                    .bg(p.raised)
                    .border_1()
                    .border_color(p.accent)
                    .shadow(vec![kit::focus_ring(p.accent.opacity(0.45), 1.)])
                    // 输入框在表格里面：Esc 绑定的是表格的 Cancel 动作，动作先于按键监听分发。
                    // 在格子这一层接住它，取消编辑而不是让表格当成清除选择。
                    .when_some(self.owner.clone(), |this, owner| {
                        this.on_action(move |_: &gpui_kit::base::actions::Cancel, _, cx| {
                            if let Some(pane) = owner.upgrade() {
                                pane.update(cx, |pane, cx| {
                                    pane.cancel_edit();
                                    pane.sync_table(cx);
                                    cx.notify();
                                });
                            }
                        })
                    })
                    // Tab / Shift+Tab 在输入框里同样落到表格的“下一列/上一列”：在格子这一层接住，
                    // 先提交这一格（类型不符就留在原格报错），再移到下一格 —— 与 Enter 提交、Esc 取消一致。
                    .when_some(self.owner.clone(), |this, owner| {
                        let back = owner.clone();
                        this.on_action(move |_: &gpui_kit::base::actions::SelectNextColumn, window, cx| {
                            if let Some(pane) = owner.upgrade() {
                                pane.update(cx, |pane, cx| pane.step_cell(true, window, cx));
                            }
                        })
                        .on_action(move |_: &gpui_kit::base::actions::SelectPrevColumn, window, cx| {
                            if let Some(pane) = back.upgrade() {
                                pane.update(cx, |pane, cx| pane.step_cell(false, window, cx));
                            }
                        })
                    })
                    .child(div().flex_1().min_w_0().h_full().flex().items_center().child(kit::inline_input("grid-edit-input", input, SharedString::from(i18n::text(self.locale, "shell.shortcuts.editCell")))))
                    .children(action_group)
                    // 格子量自己在窗口里的位置与窗口高度，供下一帧决定面板方向。
                    .child(
                        gpui_kit::canvas(
                            move |area, window, _| {
                                let mut current = geometry.get();
                                current.cell_top = f32::from(area.origin.y);
                                current.cell_bottom = f32::from(area.origin.y + area.size.height);
                                current.window_h = f32::from(window.viewport_size().height);
                                geometry.set(current);
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                    )
                    // 面板锚在格子左下角（上翻时左上角），延后绘制并贴住窗口边缘：不被表格裁掉，也不把行撑高。
                    .when_some(panel, |this, panel| {
                        let anchored = if above {
                            gpui_kit::anchored().anchor(gpui_kit::Anchor::BottomLeft).snap_to_window_with_margin(px(8.)).child(div().pb(px(Space::XXS)).child(panel))
                        } else {
                            gpui_kit::anchored().snap_to_window_with_margin(px(8.)).child(div().pt(px(Space::XXS)).child(panel))
                        };
                        let (holder, name) = if above {
                            (div().id("grid-edit-panel-above").absolute().bottom_full().left_0(), "grid-edit-panel-above")
                        } else {
                            (div().id("grid-edit-panel-below").absolute().top_full().left_0(), "grid-edit-panel-below")
                        };
                        this.child(holder.debug_selector(move || name.to_owned()).test_support().child(gpui_kit::deferred(anchored).with_priority(3)))
                    })
                    .test_support()
                    .into_any_element();
            }
        }
        // 新增行的行号格：“新”字加一键撤销这一行（R2），左侧色条和整行底色一起标出这是一条新行。
        if row_number && inserted_row {
            let undo = self.owner.clone().map(|owner| {
                kit::icon_button(("grid-row-undo-new", row_key), IconName::Undo2, SharedString::from(i18n::text(self.locale, "grid.row.undoNew")), move |_, _, cx| {
                    if let Some(pane) = owner.upgrade() {
                        pane.update(cx, |pane, cx| pane.discard_inserted_row(row_ix, cx));
                    }
                })
                .xsmall()
            });
            return div()
                .id(cell_id)
                .debug_selector(move || format!("grid-cell-{row_ix}-{col_ix}"))
                .size_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(Space::XXS))
                .overflow_hidden()
                .bg(if selected { p.selection } else { p.ok_soft })
                .border_l(px(Space::XS - 1.))
                .border_color(p.ok)
                .when_some(issue.clone().map(SharedString::from), |this, tip| this.tooltip_text(tip))
                .child(
                    div()
                        .id(("grid-row-new", row_key))
                        .debug_selector(move || format!("grid-row-new-{row_ix}"))
                        .flex_none()
                        .pl(px(Space::XXS))
                        .text_size(px(TypeScale::XS))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(p.ok)
                        .child(SharedString::from(text))
                        .test_support(),
                )
                .children(undo)
                .aria_selected(selected)
                .test_support()
                .into_any_element();
        }
        // 查找命中：软高亮；当前命中再加一圈描边，被选中时也看得出是哪一处。
        let find_current = logical.is_some() && self.find_current == Some((row_ix, column));
        let find_hit = logical.is_some() && (find_current || self.find_hits.contains(&(row_ix, column)));
        let json_col = logical.and_then(|col| self.headers.get(col)).is_some_and(|header| header.json);
        let is_json = !row_number && matches!(kind, session::CellKind::Text | session::CellKind::Large) && session::is_json_value(json_col, &text);
        let json_badge = is_json.then(|| {
            let inspect = self.owner.clone();
            let tip = SharedString::from(i18n::text(self.locale, "grid.cell.jsonHint"));
            div()
                .id(("grid-cell-json", (row_key << 16) | (col_ix as u64 & 0xffff)))
                .debug_selector(move || format!("grid-cell-json-{row_ix}-{col_ix}"))
                .test_support()
                .flex_none()
                .mr(px(Space::XS))
                .px(px(Space::XXS))
                .rounded(px(Radius::TAG))
                .bg(p.accent_soft)
                .text_size(px(TypeScale::XS))
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(p.accent_text)
                .cursor_pointer()
                .tooltip_text(tip)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    if let Some(pane) = inspect.as_ref().and_then(|owner| owner.upgrade()) {
                        pane.update(cx, |pane, cx| pane.inspect_cell_in_record(row_ix, column, cx));
                    }
                })
                .child(SharedString::from("{ }"))
        });
        // 外键格右端的箭头：点它打开被引用的表并停在那条记录上。跳不过去的格子不画。
        let jump = logical.filter(|column| self.can_jump(row_ix, *column, cx)).map(|column| {
            let owner = self.owner.clone();
            let tip = SharedString::from(i18n::text(self.locale, "grid.fk.open"));
            div()
                .id(SharedString::from(format!("grid-cell-jump-{row_ix}-{col_ix}")))
                .test_support()
                .role(gpui_kit::Role::Button)
                .aria_label(tip.clone())
                .tooltip_text(tip)
                .flex_none()
                .ml(px(Space::XS))
                .size(px(16.))
                .rounded(px(Radius::TAG))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|style| style.bg(p.accent_soft))
                .child(kit::icon(IconName::ArrowUpRight, 12., p.text_faint))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    if let Some(pane) = owner.as_ref().and_then(|owner| owner.upgrade()) {
                        pane.update(cx, |pane, cx| pane.jump_from(row_ix, column, cx));
                    }
                })
        });
        let current = logical.is_some() && self.current == Some((row_ix, column));
        let outline = if issue.is_some() {
            Some((p.danger, 2.))
        } else if find_current {
            Some((p.warn, 2.))
        } else if current {
            Some((p.accent, if self.focus_ring.is_some() { 2. } else { 1. }))
        } else {
            None
        };
        div()
            .id(cell_id)
            // 测试按住真实坐标点击/拖拽时用它找到格子；只在测试/debug+test-support 记录。
            .debug_selector(move || format!("grid-cell-{row_ix}-{col_ix}"))
            .size_full()
            .pl(self.cell_pad.left)
            .pr(self.cell_pad.right)
            // 文字在行内垂直居中：标准/宽松密度下行更高，顶对齐时文字贴着上沿，
            // 双击进入原位编辑（输入框居中）时还会往下跳一截。
            .flex()
            .items_center()
            .overflow_hidden()
            .when(numeric && !placeholder, |this| {
                this.justify_end()
                    .text_right()
                    .font_features(kit::tabular_figures())
            })
            .when(row_number, |this| this.text_size(px(TypeScale::XS)).text_color(if selected { p.accent_text } else { p.text_faint }).cursor_pointer())
            // 时间列退一步：一眼扫过去先看到业务值。
            .when(temporal_kind.is_some() && !placeholder, |this| this.text_color(p.text_muted))
            .when(empty, |this| this.text_color(p.text_muted).italic().text_size(px(TypeScale::XS)))
            .when(mark == 3, |this| this.line_through())
            .when_some(tone_line, |this, color| {
                this.child(div().absolute().left_0().top_0().bottom_0().w(px(Space::XXS)).bg(color))
            })
            .when_some(tooltip, |this, tip| this.tooltip_text(tip))
            // 选区保留选择色；其余暂存格用新增/修改/删除底色。
            .when(!filled, |this| this.when_some(tone_bg, |this, color| this.bg(color)))
            .when(find_hit && !filled, |this| this.bg(if find_current { p.warn.opacity(0.35) } else { p.warn_soft }))
            .when(filled, |this| this.bg(if row_number { p.accent_soft } else { p.selection }))
            // 边框浮在格子上面画，不占排版宽度：焦点移过来时文字不跟着挪。
            // 键盘在网格里时当前格是 2px 强调色，离开后收成 1px，位置仍看得出。
            .when_some(outline, |this, (color, width)| this.child(div().absolute().inset_0().border(px(width)).border_color(color)))
            .children(json_badge)
            .child(
                div()
                    .min_w(px(0.))
                    .truncate()
                    .when(null, |this| this.text_size(px(TypeScale::XS)).italic().text_color(p.text_faint))
                    .when(pending, |this| {
                        // 新增行里交给数据库的格子（默认值 / 自动生成）：灰色斜体，和用户已填的值一眼分开（R2）。
                        this.px(px(Space::XS))
                            .rounded(px(Radius::TAG))
                            .bg(p.hover)
                            .border_1()
                            .border_color(p.line)
                            .text_size(px(TypeScale::XS))
                            .italic()
                            .text_color(p.text_faint)
                    })
                    .child(SharedString::from(text)),
            )
            .children(jump)
            // 行号格就是行头：单击选整行，Shift 连选，按住拖过多行也行。
            .when_some(self.owner.clone().filter(|_| row_number), |this, owner| {
                let drag = owner.clone();
                let release = owner.clone();
                let release_out = owner.clone();
                this.on_mouse_down(MouseButton::Left, move |event: &MouseDownEvent, _, cx| {
                    if event.click_count >= 2 {
                        return;
                    }
                    let mode = if event.modifiers.secondary(cx) {
                        PressMode::Toggle
                    } else if event.modifiers.shift {
                        PressMode::Extend
                    } else {
                        PressMode::Plain
                    };
                    if let Some(pane) = owner.upgrade() {
                        pane.update(cx, |pane, cx| pane.row_press(row_ix, mode, cx));
                    }
                })
                .on_mouse_move(move |event: &MouseMoveEvent, _, cx| {
                    if event.pressed_button != Some(MouseButton::Left) {
                        return;
                    }
                    if let Some(pane) = drag.upgrade() {
                        pane.update(cx, |pane, cx| pane.row_drag(row_ix, cx));
                    }
                })
                .on_mouse_up(MouseButton::Left, move |_, _, cx| {
                    if let Some(pane) = release.upgrade() {
                        pane.update(cx, |pane, _| pane.cell_release());
                    }
                })
                .on_mouse_up_out(MouseButton::Left, move |_, _, cx| {
                    if let Some(pane) = release_out.upgrade() {
                        pane.update(cx, |pane, _| pane.cell_release());
                    }
                })
            })
            .when_some(owner, move |this, owner| {
                let drag = owner.clone();
                let release = owner.clone();
                let release_out = owner.clone();
                this.on_mouse_down(MouseButton::Left, move |event: &MouseDownEvent, _, cx| {
                    // Ctrl/Cmd 单击增减这一格；Shift 单击扩展主矩形，与键盘 Shift 一致。
                    let mode = if event.modifiers.secondary(cx) {
                        PressMode::Toggle
                    } else if event.modifiers.shift {
                        PressMode::Extend
                    } else {
                        PressMode::Plain
                    };
                    if let Some(pane) = owner.upgrade() {
                        pane.update(cx, |pane, cx| pane.cell_press(row_ix, column, mode, cx));
                    }
                })
                .on_mouse_move(move |event: &MouseMoveEvent, _, cx| {
                    // 只在左键仍按着时扩展；松开后单纯悬停不改选择。
                    if event.pressed_button != Some(MouseButton::Left) {
                        return;
                    }
                    if let Some(pane) = drag.upgrade() {
                        pane.update(cx, |pane, cx| pane.cell_drag(row_ix, column, cx));
                    }
                })
                .on_mouse_up(MouseButton::Left, move |_, _, cx| {
                    if let Some(pane) = release.upgrade() {
                        pane.update(cx, |pane, _| pane.cell_release());
                    }
                })
                // 从这一格按下、在别的格子或表外松开：同样结束拖选，不会一直跟着指针。
                .on_mouse_up_out(MouseButton::Left, move |_, _, cx| {
                    if let Some(pane) = release_out.upgrade() {
                        pane.update(cx, |pane, _| pane.cell_release());
                    }
                })
            })
            // 右键：表格组件随后会在格子上截住这次右键并选中该格；菜单由外壳在指针处弹出。
            // 行号格是行头：整行选中，弹出整行的菜单；数据格弹出这一格的菜单。
            .when_some(self.owner.clone(), |this, owner| {
                this.on_mouse_down(MouseButton::Right, move |event: &MouseDownEvent, _, cx| {
                    let Some(pane) = owner.upgrade() else { return };
                    let sink = pane.update(cx, |pane, cx| {
                        match logical {
                            Some(column) => {
                                pane.set_menu_area(GridMenuArea::Cell);
                                pane.select_for_menu(row_ix, column, cx);
                            }
                            None => {
                                pane.set_menu_area(GridMenuArea::RowHeader);
                                pane.select_row_for_menu(row_ix, cx);
                            }
                        }
                        pane.menu_sink()
                    });
                    if let Some(sink) = sink {
                        sink(event.position, cx);
                    }
                })
            })
            // 选中状态同时写进这一格的语义，帧级测试按同样的值核对"画出来的高亮"。
            .aria_selected(selected)
            .test_support()
            .into_any_element()
    }

    fn render_last_empty_col(&mut self, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        div().id("grid-trailing-gap").debug_selector(|| "grid-trailing-gap".to_owned()).w(grid_trailing_gap()).h_full().flex_shrink_0()
    }

    fn render_th(&mut self, col_ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let p = Palette::of(cx);
        let name = self.columns.get(col_ix).map(|column| column.0.clone()).unwrap_or_default();
        let Some(logical) = self.logical(col_ix) else {
            return div()
                .id(("grid-th", col_ix))
                .debug_selector(move || format!("grid-th-{col_ix}"))
                .relative()
                .size_full()
                .pr(self.cell_pad.right)
                .flex()
                .items_center()
                .justify_end()
                .overflow_hidden()
                .text_color(p.text_faint)
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .child(div().min_w(px(0.)).truncate().child(SharedString::from(name)))
                .test_support()
                .into_any_element();
        };
        // 表头自己带方向标记：焦点移到工具栏或别的格子后，仍然看得出按哪一列、哪个方向排的。
        let sorted = self.sort.filter(|(index, _)| *index == logical).map(|(_, descending)| descending);
        let meta = self.headers.get(logical);
        let numeric = meta.is_some_and(|item| item.numeric);
        let mut detail = name.clone();
        if let Some(column) = meta {
            if !column.type_name.is_empty() {
                detail.push_str(" · ");
                detail.push_str(&column.type_name);
            }
            if column.primary {
                detail.push_str(" · PK");
            }
            if column.foreign {
                detail.push_str(" · FK");
            }
        }
        // 表头也留稳定选择器：测试点击真实表头坐标，区分 # 列头和第一列数据。
        let mut header = div()
            .id(("grid-th", col_ix))
            .debug_selector(move || format!("grid-th-{col_ix}"))
            .relative()
            .size_full()
            .pl(if numeric { px(kit::HitArea::INLINE) } else { self.cell_pad.left })
            .pr(if numeric { self.cell_pad.right } else { px(kit::HitArea::INLINE) })
            .flex()
            .items_center()
            .gap(px(Space::XS))
            .overflow_hidden()
            // 数字列的列名跟着数字靠右。
            .when(numeric, |this| this.justify_end())
            // 列窄时先让出类型缩写（收缩权重大），列名最后才省略。
            .child(
                div()
                    .id(("grid-th-name", col_ix))
                    .tooltip_text(SharedString::from(detail))
                    .min_w(px(0.))
                    .flex_shrink(1.)
                    .truncate()
                    // 界面字体没有 500 这一档，列名用半粗才与数据分得出层级。
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(if sorted.is_some() || self.focus_ring.is_some_and(|(_, col)| logical == col) { p.accent_text } else { p.text })
                    .child(SharedString::from(name)),
            )
            .test_support();
        let primary = meta.is_some_and(|item| item.primary);
        let foreign = meta.is_some_and(|item| item.foreign);
        let abbr = meta.map(|item| item.abbr.clone()).unwrap_or_default();
        let frozen = self.columns.get(col_ix).is_some_and(|(_, _, fixed)| *fixed);
        if primary {
            header = header.child(div().id(("grid-th-pk", col_ix)).debug_selector(move || format!("grid-th-pk-{col_ix}")).flex_none().child(kit::icon(IconName::Key, 12., p.accent_text)));
        }
        if foreign {
            header = header.child(div().id(("grid-th-fk", col_ix)).debug_selector(move || format!("grid-th-fk-{col_ix}")).flex_none().child(kit::icon(IconName::Link, 12., p.info)));
        }
        if !abbr.is_empty() {
            header = header.child(
                div()
                    .id(("grid-th-type", col_ix))
                    .debug_selector(move || format!("grid-th-type-{col_ix}"))
                    .min_w(px(Space::ZERO))
                    .flex_shrink(1000.)
                    .whitespace_nowrap()
                    .truncate()
                    .text_size(px(TypeScale::XS))
                    .text_color(p.text_faint)
                    .child(SharedString::from(abbr.to_lowercase())),
            );
        }
        if frozen {
            header = header.child(
                div()
                    .id(("grid-th-frozen", col_ix))
                    .debug_selector(move || format!("grid-th-frozen-{col_ix}"))
                    .flex_none()
                    .child(kit::icon(IconName::Bookmark, 12., p.text_faint)),
            );
        }
        // 排序开关放在文字对侧，保留数字列与正文的右对齐。
        // 点它在 升序 → 降序 → 不排序 之间轮换；按下不冒泡，免得同时把整列选中。
        // 始终保留热区，鼠标移入时不覆盖字段名或类型。
        let head_bg = cx.theme().table_head;
        let group = SharedString::from(format!("grid-th-group-{col_ix}"));
        let (sort_icon, sort_key) = match sorted {
            Some(false) => (IconName::ArrowUpNarrowWide, "grid.menu.sortDesc"),
            Some(true) => (IconName::ArrowDownWideNarrow, "grid.menu.clearSort"),
            None => (IconName::ArrowDownUp, "grid.menu.sortAsc"),
        };
        let sort_owner = self.owner.clone();
        let sort_label = SharedString::from(i18n::text(self.locale, sort_key));
        header = header.group(group.clone()).child(
            div()
                .id(("grid-th-sort", col_ix))
                .debug_selector(move || format!("grid-th-sort-{col_ix}"))
                .test_support()
                .role(gpui_kit::Role::Button)
                .aria_label(sort_label.clone())
                .tooltip_text(sort_label)
                .absolute()
                .when(numeric, |this| this.left_0())
                .when(!numeric, |this| this.right_0())
                .top(relative(0.5))
                .mt(px(-kit::HitArea::INLINE / 2.))
                .size(px(kit::HitArea::INLINE))
                .rounded(px(Radius::CONTROL))
                .bg(if sorted.is_some() { p.accent_soft } else { head_bg })
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .when(sorted.is_none(), |this| this.opacity(0.).group_hover(group, |style| style.opacity(1.)))
                .hover(|style| style.bg(p.hover))
                .child(kit::icon(sort_icon, 12., if sorted.is_some() { p.accent_text } else { p.text_faint }))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    if let Some(owner) = sort_owner.as_ref().and_then(|owner| owner.upgrade()) {
                        owner.update(cx, |pane, cx| pane.column_command(logical, "column-sort-cycle", cx));
                    }
                }),
        );
        let owner = self.owner.clone();
        let locale = self.locale;
        let display_pos = self.visible.iter().position(|index| *index == logical);
        let state = ColumnMenuState {
            sorted,
            any_sorted: self.sort.is_some(),
            can_hide: self.visible.len() > 1,
            can_move_left: display_pos.is_some_and(|pos| pos > 0),
            can_move_right: display_pos.is_some_and(|pos| pos + 1 < self.visible.len()),
            reordered: self.reordered,
            hidden: self.hidden.clone(),
            pinned: self.frozen_column.is_some() && frozen,
        };
        header
            .context_menu(move |menu, window, cx| column_menu(menu, owner.clone(), locale, logical, state.clone(), window, cx))
            .into_any_element()
    }

    /// 行上不在格子里的右键（行尾空白）：与行号格一样是整行菜单，同样交给外壳弹出。
    /// 网格只有外壳这一套右键菜单，表格组件自己的行菜单不再使用。
    fn render_tr(&mut self, row_ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> gpui_kit::Stateful<gpui_kit::Div> {
        // 当前行整行浅底，横向滚动后也看得出正在看哪一行；格子自己的底色（选中、暂存、查找）叠在上面。
        let current = self.current.is_some_and(|(row, _)| row == row_ix) && row_ix < self.row_count;
        let p = Palette::of(cx);
        let row = div().id(("row", row_ix)).border_color(p.line_soft).when(current, |this| this.bg(p.accent_soft));
        let Some(owner) = self.owner.clone() else { return row };
        row.on_mouse_down(MouseButton::Right, move |event: &MouseDownEvent, _, cx| {
            let Some(pane) = owner.upgrade() else { return };
            let sink = pane.update(cx, |pane, cx| {
                pane.set_menu_area(GridMenuArea::RowHeader);
                pane.select_row_for_menu(row_ix, cx);
                pane.menu_sink()
            });
            if let Some(sink) = sink {
                cx.stop_propagation();
                sink(event.position, cx);
            }
        })
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, cx: &App) -> Option<SharedString> {
        self.cell_at(row_ix, col_ix, cx).map(|(text, _)| SharedString::from(text))
    }

    /// 自适应列宽：用表格正文的字体量已加载行里这一列的文字和列名，取最宽的。
    /// 这里加上格子内边距，表格再把结果夹在列的最大宽度里。
    fn fit_column(&mut self, col_ix: usize, window: &mut Window, cx: &mut Context<TableState<Self>>) -> Option<Pixels> {
        let logical = self.logical(col_ix)?;
        let font = gpui_kit::Font { family: cx.theme().font_family.clone(), ..Default::default() };
        let size = window.rem_size() * 0.875;
        let color = cx.theme().foreground;
        let texts = match self.fit_labels.take().filter(|(column, _)| *column == logical) {
            Some((_, texts)) => texts,
            // 表头双击从 TableState 发起，此时父实体没有处于更新中。
            None => self.owner.as_ref()?.upgrade()?.read(cx).session.fit_column_labels(logical),
        };
        let header = self.columns.get(col_ix).map(|column| column.0.clone()).unwrap_or_default();
        let widest = std::iter::once(header.as_str())
            .chain(texts.iter().map(String::as_str))
            .map(|text| {
                let line = text.lines().next().unwrap_or("").to_owned();
                let run = gpui_kit::TextRun { len: line.len(), font: font.clone(), color, background_color: None, underline: None, strikethrough: None };
                window.text_system().shape_line(SharedString::from(line), size, &[run], None).width
            })
            .fold(px(0.), Pixels::max);
        // 表头还要放排序箭头。
        Some(widest + px(16.) + self.cell_pad.left + self.cell_pad.right)
    }

    fn has_more(&self, _: &App) -> bool {
        self.has_more && !self.loading
    }

    fn load_more(&mut self, _: &mut Window, cx: &mut Context<TableState<Self>>) {
        if self.loading || !self.has_more {
            return;
        }
        self.loading = true;
        let Some(owner) = self.owner.clone() else {
            self.loading = false;
            return;
        };
        cx.spawn(async move |_, cx| {
            cx.update(|cx| {
                if let Some(owner) = owner.upgrade() {
                    owner.update(cx, |pane, cx| pane.load_next_page(cx));
                }
            });
        })
        .detach();
    }

    fn visible_rows_changed(&mut self, visible_range: std::ops::Range<usize>, _: &mut Window, _: &mut Context<TableState<Self>>) {
        self.visible_start = visible_range.start;
        // 屏幕上真实放得下多少行：翻页步长和会话的可见窗口都用它，
        // 否则会话里那份默认行数会和实际可见窗口对不上。
        self.visible_len = visible_range.len();
        self.visible_seen = true;
    }
}

pub(crate) fn runtime_for_views() -> &'static tokio::runtime::Runtime {
    runtime()
}

#[cfg(test)]
impl GridPane {
    /// 测试用：这条连接当前是否按只读处理（外壳在连接配置变更后同步它）。
    pub fn connection_read_only_for_test(&self) -> bool {
        self.session.connection_read_only()
    }

    /// 测试用：按预览确认并让数据库“全部写入成功”，回执走与真实写入同一个落地入口。
    pub fn commit_all_for_test(&mut self, cx: &mut Context<Self>) {
        let _ = self.preview(cx);
        let request = self.session.confirm_request().expect("有可确认的预览");
        let report = crate::grid::commands::CommitDto {
            applied: request
                .changes
                .iter()
                .map(|change| crate::grid::commands::StepDto { id: change.id.clone(), sql: String::new(), label: String::new(), affected: Some(1) })
                .collect(),
            affected_rows: request.changes.len() as u64,
            failed: None,
            pending_ids: Vec::new(),
            rolled_back: false,
            rule: String::new(),
            effect: crate::transaction::TransactionEffect::Unchanged,
            transaction: None,
            applied_not_committed: false,
            committed: true,
        };
        self.finish_commit(Ok(report), cx);
    }

    pub fn stage_sample_edit(&mut self) {
        let target = GridTarget {
            connection_id: "notes".to_owned(),
            connection_name: "笔记".to_owned(),
            database: "main".to_owned(),
            schema: String::new(),
            table: "customers".to_owned(),
            engine: "sqlite".to_owned(),
            environment: "dev".to_owned(),
        };
        self.stage_sample_edit_for(target);
    }

    /// 测试用：按当前网格绑定的目标装一份带暂存的示例表（用于外壳关闭/暂存保护用例）。
    pub fn stage_sample_edit_for(&mut self, target: GridTarget) {
        use session::{column_of, schema_from_parts, GridColumn, GridRow};
        self.session.target = target.clone();
        let schema = schema_from_parts(
            &target.engine,
            &target.schema,
            &target.table,
            "table",
            vec![column_of("id", "integer", true), column_of("name", "text", false)],
            vec!["id".to_owned()],
        )
        .expect("schema");
        let columns = vec![
            GridColumn {
                name: "id".into(),
                type_name: "integer".into(),
                nullable: false,
                primary: true,
                unique: true,
                auto: true,
                width: 80.0,
                editable: true,
                ..GridColumn::default()
            },
            GridColumn {
                name: "name".into(),
                type_name: "text".into(),
                nullable: true,
                primary: false,
                unique: false,
                auto: false,
                width: 140.0,
                editable: true,
                ..GridColumn::default()
            },
        ];
        self.session.load_local(
            columns,
            vec![GridRow {
                id: "1".into(),
                values: vec![Some("1".into()), Some("甲".into())],
                located: true,
                locator: vec![("id".into(), Some("1".into()))],
                inserted: false,
            }],
            Some(1),
            Some(schema),
        );
        self.fetching = false;
        self.session.token = self.session.token.saturating_add(1);
        // 指向 name 列，后续的显式 NULL、复制和预览都作用在这一格。
        self.session.select(0, 1, false);
        let _ = self.session.stage_text(0, 1, Some("乙".into()));
    }

    /// 装一张真正可写的表：用于键盘编辑、显式 NULL 与预览的行为测试。
    #[cfg(test)]
    pub fn plant_writable(&mut self, target: GridTarget, columns: Vec<(&str, &str)>, rows: Vec<Vec<Option<&str>>>, key: &str, cx: &mut Context<Self>) {
        use session::{schema_from_parts, GridRow};
        let schema: crate::grid::TableSchema = schema_from_parts(
            &target.engine,
            &target.schema,
            &target.table,
            "table",
            columns.iter().map(|(name, type_name)| session::column_of(name, type_name, *name == key)).collect(),
            vec![key.to_owned()],
        )
        .expect("schema");
        let grid_columns = columns_from_schema(&schema, true);
        let key_index = columns.iter().position(|(name, _)| *name == key).unwrap_or(0);
        let grid_rows = rows
            .into_iter()
            .enumerate()
            .map(|(index, values)| {
                let locator = vec![(key.to_owned(), values.get(key_index).cloned().flatten().map(str::to_owned))];
                GridRow {
                    id: (index + 1).to_string(),
                    locator,
                    values: values.into_iter().map(|value| value.map(str::to_owned)).collect(),
                    located: true,
                    inserted: false,
                }
            })
            .collect::<Vec<_>>();
        let count = grid_rows.len() as i64;
        self.persist_column_layout();
        self.session.mode = GridMode::Table;
        if self.session.switch_target(target) {
            self.restore_column_layout();
        }
        self.session.locale = self.locale;
        self.session.load_local(grid_columns, grid_rows, Some(count), Some(schema));
        // 测试夹具直接给出一份已加载快照：取消可能仍在途的初始读取，避免迟到结果覆盖夹具。
        self.fetching = false;
        self.session.token = self.session.token.saturating_add(1);
        self.sync_table(cx);
    }

    /// 测试用：焦点移到某一格，不改锚点以外的状态。
    pub fn choose_cell(&mut self, row: usize, column: usize) {
        self.session.select(row, column, false);
    }

    pub fn select_cell(&mut self, row: usize, column: usize, extend: bool) {
        self.session.select(row, column, extend);
    }

    /// 测试用：在某一格暂存一个修改。
    pub fn stage_cell(&mut self, row: usize, column: usize, value: &str) -> bool {
        self.session.stage_text(row, column, Some(value.to_owned())) == Gate::Writable
    }

    /// 测试用：当前表确实读到了外键，跳转才有目标。
    pub fn has_reference(&self) -> bool {
        self.session.has_reference()
    }

    /// 测试用：一次跳转前后应当完全一致的来源状态（选择、滚动、暂存、查看目标）。
    pub fn notice_text(&self) -> &str {
        &self.notice
    }

    pub fn state_snapshot(&self) -> GridStateSnapshot {
        (
            self.session.selection_ids().map(|(anchor, focus)| (anchor.to_owned(), focus.to_owned())),
            self.session.visible_bounds().0,
            self.session.uncommitted(),
            self.session.viewer_state().map(|state| (state.row_id.clone(), state.column_name.clone())),
        )
    }

    pub fn plant_loaded(&mut self, target: GridTarget, columns: Vec<String>, rows: Vec<Vec<Option<String>>>, cx: &mut Context<Self>) {
        use session::{GridColumn, GridRow};
        self.session.mode = GridMode::Table;
        self.session.target = target;
        self.session.locale = self.locale;
        let grid_columns = columns
            .iter()
            .map(|name| GridColumn {
                name: name.clone(),
                type_name: "TEXT".to_owned(),
                nullable: true,
                primary: false,
                unique: false,
                auto: false,
                width: 120.0,
                editable: true,
                ..GridColumn::default()
            })
            .collect();
        let grid_rows = rows
            .into_iter()
            .enumerate()
            .map(|(index, values)| GridRow {
                id: index.to_string(),
                values,
                located: true,
                locator: Vec::new(),
                inserted: false,
            })
            .collect::<Vec<_>>();
        let count = grid_rows.len() as i64;
        self.session.load_local(grid_columns, grid_rows, Some(count), None);
        self.fetching = false;
        self.session.token = self.session.token.saturating_add(1);
        self.sync_table(cx);
    }
}

fn runtime() -> &'static tokio::runtime::Runtime {
    // 全局共用同一个 Tokio 运行时：mysql_async 连接池、SSH 转发器与网格读流不再跨运行时。
    crate::app::shell::jobs::runtime()
}


/// “列”按钮的提示气泡：面板已经打开时不显示（修订 6，气泡会盖住面板顶部）；
/// 有隐藏列时说明隐藏了几列，否则说明按钮用途。
fn column_manage_tooltip(locale: Locale, managing: bool, hidden_count: usize) -> Option<SharedString> {
    if managing {
        return None;
    }
    Some(SharedString::from(if hidden_count > 0 {
        i18n::fill(&i18n::text(locale, "grid.column.hiddenCount"), &[("count", &hidden_count.to_string())])
    } else {
        i18n::text(locale, "grid.column.manageHint")
    }))
}

#[cfg(test)]
mod commit_safety_tests;
#[cfg(test)]
mod unlock_parity_tests;

#[cfg(test)]
mod pane_tests {
    use super::*;
    use crate::grid::commands::{ColumnDto, RowDto};
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{AnyWindowHandle, Bounds, Point, TestAppContext, VisualTestContext, WindowBounds, WindowOptions, size};

    fn target() -> GridTarget {
        GridTarget {
            connection_id: "notes".to_owned(),
            connection_name: "笔记".to_owned(),
            database: "main".to_owned(),
            schema: String::new(),
            table: "customers".to_owned(),
            engine: "sqlite".to_owned(),
            environment: "dev".to_owned(),
        }
    }

    fn open(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<GridPane>) {
        let dir = std::env::temp_dir().join(format!("rillsql-grid-pane-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
        cx.update(gpui_kit::init);
        cx.update(|cx| {
            let bounds = Bounds { origin: Point::default(), size: size(px(1100.), px(720.)) };
            gpui_kit::open_window(
                WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
                cx,
                |window, cx| cx.new(|cx| GridPane::new(services, window, cx)),
            )
            .expect("grid pane")
        })
    }

    fn plant(pane: &Entity<GridPane>, cx: &mut App) {
        pane.update(cx, |pane, cx| {
            pane.plant_writable(
                target(),
                vec![("id", "integer"), ("name", "text")],
                vec![vec![Some("1"), Some("甲")], vec![Some("2"), Some("乙")]],
                "id",
                cx,
            );
        });
    }

    /// R7：单元格内编辑器按类型分派。DATETIME 格的日历锚在格子下方；INT 列输入 abc 就地报错、编辑框不关、
    /// 不进暂存；布尔列在面板上点“是”直接暂存；Tab 提交并移到下一格。
    #[gpui_kit::test]
    fn cell_editors_follow_the_column_type_and_reject_bad_numbers_in_place(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.plant_writable(
                    target(),
                    vec![("id", "integer"), ("created", "datetime"), ("qty", "integer"), ("flag", "boolean"), ("name", "text")],
                    vec![vec![Some("1"), Some("2024-03-01 08:00:00"), Some("5"), Some("false"), Some("甲")]],
                    "id",
                    cx,
                );
                pane.choose_cell(0, 1);
                let _ = pane.command("edit-cell", cx);
            });
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(pane.read(cx).editing());
            assert!(window.find("grid-edit-panel").visible(), "日期时间格出现锚定面板");
            assert!(window.find("grid-edit-datetime").visible(), "面板里是日期时间选择器");
            assert!(window.find("dt-days").visible(), "日期时间列有日历");
            assert!(window.find("dt-time").visible(), "日期时间列有时间输入");
        })
        .unwrap();
        {
            let mut visual = VisualTestContext::from_window(window, cx);
            let cell = visual.debug_bounds("grid-cell-0-2").expect("正在编辑的格子");
            let panel = visual.debug_bounds("grid-edit-panel").expect("锚定面板");
            assert!(panel.origin.y >= cell.origin.y + cell.size.height - px(1.), "面板在格子下方：{cell:?} / {panel:?}");
            assert!((panel.origin.x - cell.origin.x).abs() < px(2.), "面板左边与格子对齐：{cell:?} / {panel:?}");
        }
        cx.update_window(window, |_, window, cx| {
            window.press("escape", cx);
            window.render_frame(cx);
        })
        .unwrap();
        settle(cx);
        cx.update_window(window, |_, window, cx| {
            assert!(!pane.read(cx).editing());
            pane.update(cx, |pane, cx| {
                pane.choose_cell(0, 2);
                let _ = pane.command("edit-cell", cx);
            });
            window.render_frame(cx);
            // R1：普通列不再浮出面板；放大入口收在格子里的图标组。
            assert!(window.try_find("grid-edit-panel").is_none(), "普通数字列原位编辑不浮出面板");
            assert!(window.try_find("grid-edit-expand").is_some(), "提供展开多行编辑入口");
            assert!(window.try_find("grid-edit-error").is_none(), "合法值尚无报错");
            window.press("secondary-a", cx);
            window.input("abc", cx);
            window.press("enter", cx);
        })
        .unwrap();
        settle(cx);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(pane.read(cx).editing(), "类型不符时编辑框不关");
            assert!(window.find("grid-edit-error").visible(), "就地报错");
            assert!(!pane.read(cx).uncommitted(), "abc 没有暂存");
            assert_eq!(pane.read(cx).cell(0, 2), "5");
            window.press("secondary-a", cx);
            window.input("7", cx);
            window.press("tab", cx);
        })
        .unwrap();
        settle(cx);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(pane.read(cx).cell(0, 2), "7", "Tab 提交这一格");
            assert_eq!(pane.read(cx).session.focus_cell(), Some((0, 3)), "并移到下一格");
            pane.update(cx, |pane, cx| {
                let _ = pane.command("edit-cell", cx);
            });
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(pane.read(cx).editing(), "布尔格进入编辑：{:?} {}", pane.read(cx).session.focus_cell(), pane.read(cx).notice);
            assert!(window.find("grid-edit-bool").visible(), "布尔列给出开关");
            window.click("grid-edit-true", cx);
            window.render_frame(cx);
        })
        .unwrap();
        settle(cx);
        cx.update(|cx| {
            assert!(!pane.read(cx).editing());
            assert_eq!(pane.read(cx).cell(0, 3), "true");
        });
    }

    /// 编辑器事件由应用队列异步送达，断言前先清空队列。
    fn settle(cx: &mut TestAppContext) {
        cx.run_until_parked();
    }


    fn query_sheet(sql: &str, columns: &[&str], rows: Vec<Vec<Option<&str>>>, truncated: bool) -> QuerySheet {
        let rows: Vec<Vec<Option<String>>> = rows.into_iter().map(|row| row.into_iter().map(|value| value.map(str::to_owned)).collect()).collect();
        // 未截断时行数就是完整行数；被截断时完整行数未知，与查询页给网格的信息一致。
        let full_count = if truncated { None } else { Some(rows.len() as i64) };
        QuerySheet { sql: sql.to_owned(), columns: columns.iter().map(|name| (*name).to_owned()).collect(), rows, truncated, full_count }
    }

    fn schema_dto() -> SchemaDto {
        SchemaDto {
            engine: "sqlite".to_owned(),
            database: "main".to_owned(),
            schema: String::new(),
            name: "customers".to_owned(),
            kind: "table".to_owned(),
            columns: vec![
                ColumnDto { name: "id".to_owned(), type_name: "integer".to_owned(), nullable: false, primary: true, unique: true, auto: true, default: None, generated: false, choices: Vec::new() },
                ColumnDto { name: "name".to_owned(), type_name: "text".to_owned(), nullable: true, primary: false, unique: false, auto: false, default: None, generated: false, choices: Vec::new() },
            ],
            key: vec!["id".to_owned()],
            foreign_keys: None,
        }
    }

    fn row_dto(id: &str, name: &str) -> RowDto {
        let mut cells = std::collections::BTreeMap::new();
        cells.insert("id".to_owned(), Some(id.to_owned()));
        cells.insert("name".to_owned(), Some(name.to_owned()));
        RowDto { id: id.to_owned(), cells, located: true, locator_columns: vec!["id".to_owned()], locator_values: vec![Some(id.to_owned())] }
    }


    #[gpui_kit::test]
    fn query_results_report_completion_and_never_page_by_replay(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.show_query(target(), query_sheet("select * from customers", &["name"], vec![vec![Some("乙")]], false), cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
        settle(cx);
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                assert_eq!(pane.session.continuation(false), Continuation::Complete);
                assert_eq!(pane.session.state_text(false), "", "读完不再常驻一句状态说明");
                // 查询结果没有"下一页"：这里只改窗口状态，从不重发 SQL。
                let before = pane.session.page_offset();
                let _ = pane.command("grid-page-next", cx);
                assert_eq!(pane.session.page_offset(), before);
                assert!(!pane.fetching(), "查询结果不会发新的读取请求");
                assert!(!pane.session.can_page(true), "查询结果不能翻页");
                // 查询结果不能切到整表筛选：给出原因，关键字仍在已读取行里生效。
                assert_eq!(pane.session.find_scope_block(), Some("grid.find.scopeQueryOnly"));
                assert!(!pane.set_find_scope(FindScope::Server, cx));
                assert_eq!(pane.session.find_scope(), FindScope::Loaded);
                assert_eq!(pane.notice, i18n::text(Locale::ZhCn, "grid.find.scopeQueryOnly"));
                pane.session.set_search("乙");
                assert_eq!(pane.loaded_len(), 1, "查找仍然作用于已读取行，没有被静默忽略");
                pane.session.set_search("");
            });
        });
        // 被读取上限截断的结果：不能说成"已读到末尾"，也不能由网格延续。
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                pane.show_query(target(), query_sheet("select * from customers", &["name"], vec![vec![Some("乙")]], true), cx);
            });
        });
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                assert!(pane.session.full_count().is_none(), "截断的结果没有完整行数");
                assert_eq!(pane.session.continuation(false), Continuation::Unavailable);
                assert_eq!(pane.session.state_text(false), "", "不能续读不再常驻一句解释");
                let _ = pane.command("grid-page-next", cx);
                assert_eq!(pane.session.page_offset(), 0);
                assert!(!pane.fetching());
            });
        });
        // 空结果集用结果集措辞，而不是"表里没有行"。
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                pane.show_query(target(), query_sheet("select * from customers where 0", &["name"], Vec::new(), false), cx);
            });
        });
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert_eq!(pane.session.emptiness(), super::session::SheetEmptiness::ResultEmpty);
            assert_eq!(pane.session.state_text(false), i18n::text(Locale::ZhCn, "grid.state.resultEmpty"));
        });
    }

    /// R2：写入后重读当前页。重读落地时格子换成数据库里的值，回执提示保留；部分失败时预览连同失败说明
    /// 跨过重读重新打开，手动事务下提示还要提交事务。
    #[gpui_kit::test]
    fn a_partial_write_rereads_the_page_and_keeps_the_failure_and_transaction_reminder(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            plant(&pane, cx);
            pane.update(cx, |pane, _| {
                assert_eq!(pane.session.stage_text(0, 1, Some("甲改".to_owned())), Gate::Writable);
                assert_eq!(pane.session.stage_text(1, 1, Some("乙改".to_owned())), Gate::Writable);
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                pane.preview(cx).expect("预览");
                let ids: Vec<String> = pane.session.confirm_request().unwrap().changes.iter().map(|change| change.id.clone()).collect();
                let report = crate::grid::commands::CommitDto {
                    applied: vec![crate::grid::commands::StepDto { id: ids[0].clone(), sql: String::new(), label: String::new(), affected: Some(1) }],
                    affected_rows: 1,
                    failed: Some(crate::grid::commands::FailedDto {
                        id: ids[1].clone(),
                        sql: "UPDATE customers SET name = '乙改' WHERE id = 2".to_owned(),
                        label: String::new(),
                        message: "Lock wait timeout".to_owned(),
                        error: crate::grid::database_failure_info("UPDATE customers SET name = '乙改' WHERE id = 2", "Lock wait timeout"),
                    }),
                    pending_ids: Vec::new(),
                    rolled_back: false,
                    rule: String::new(),
                    effect: crate::transaction::TransactionEffect::StillActive,
                    transaction: None,
                    applied_not_committed: true,
                    committed: false,
                };
                pane.finish_commit(Ok(report), cx);
                assert!(pane.preview_open(), "部分失败时预览保持打开");
                assert!(pane.notice.contains("Lock wait timeout"));
                assert!(pane.notice.contains("提交事务"), "手动事务提醒提交：{}", pane.notice);
                // 测试里没有活动连接，不会真的发起重读；按活动连接的路径挂上“等待重读”。
                assert!(!pane.refetch_after_commit_pending());
                pane.after_commit = Some((pane.notice.clone(), pane.notice_tone));
                // 重读落地：数据库里存的是规整后的值。
                let page = PageDto { rows: vec![row_dto("1", "甲改(db)"), row_dto("2", "乙")], truncated: false, sql: "select".to_owned() };
                pane.apply_page_result(0, true, false, Ok((schema_dto(), page, Ok(CountDto { matched: 2 }))), cx);
                assert_eq!(pane.cell(0, 1), "甲改(db)", "已写入的格子显示数据库里的值");
                assert_eq!(pane.cell(1, 1), "乙改", "失败的暂存跨过重读保留");
                assert!(pane.preview_open(), "重读后预览仍打开");
                let failure = pane.session.commit_error().cloned().expect("失败说明仍在");
                assert_eq!(failure.written, session::WrittenScope::InTransaction(1));
                assert!(pane.notice.contains("提交事务"), "重读不清掉回执提示");
                assert!(!pane.refetch_after_commit_pending());
                assert_eq!(pane.session.staged_summary().updates, 1);
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("grid-preview-error").is_some());
            assert!(window.find("grid-failure-copy").visible());
            assert!(window.find("grid-preview-cancel").visible());
            assert!(pane.read(cx).commit_failure_in_preview());
            assert!(window.try_find("grid-notice").is_none(), "预览里已有完整错误，工具条不重复截断副本");
            pane.update(cx, |pane, cx| pane.cancel_preview(cx));
            window.render_frame(cx);
            assert!(!pane.read(cx).commit_failure_in_preview());
            assert!(window.try_find("grid-notice").is_some(), "关掉预览后工具条仍留着失败回执");
        })
        .unwrap();
    }

}

/// 结果复制、列显示、记录视图和批量写入在真实窗口里的行为（R2/R3/R4/R13）。
#[cfg(test)]
mod workbench_tests {
    use super::*;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{AnyWindowHandle, Bounds, Point, TestAppContext, VisualTestContext, WindowBounds, WindowOptions, size};

    fn target() -> GridTarget {
        GridTarget {
            connection_id: "notes".to_owned(),
            connection_name: "笔记".to_owned(),
            database: "main".to_owned(),
            schema: String::new(),
            table: "people".to_owned(),
            engine: "sqlite".to_owned(),
            environment: "dev".to_owned(),
        }
    }

    fn open(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<GridPane>) {
        let dir = std::env::temp_dir().join(format!("rillsql-grid-workbench-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
        cx.update(gpui_kit::init);
        cx.update(|cx| {
            let bounds = Bounds { origin: Point::default(), size: size(px(1100.), px(720.)) };
            gpui_kit::open_window(
                WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
                cx,
                |window, cx| cx.new(|cx| GridPane::new(services, window, cx)),
            )
            .expect("grid pane")
        })
    }

    /// 指定窗口宽度的网格窗口：1360/900/640 三档证据共用同一条布局路径。
    fn open_sized(cx: &mut TestAppContext, width: f32) -> (AnyWindowHandle, Entity<GridPane>) {
        let dir = std::env::temp_dir().join(format!("rillsql-grid-width-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
        cx.update(gpui_kit::init);
        cx.update(|cx| {
            let bounds = Bounds { origin: Point::default(), size: size(px(width), px(720.)) };
            gpui_kit::open_window(
                WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
                cx,
                |window, cx| cx.new(|cx| GridPane::new(services, window, cx)),
            )
            .expect("grid pane")
        })
    }

    /// people(id 主键, name, note)：两行，含一个 NULL 和一个带逗号与引号的文本。
    fn plant(pane: &Entity<GridPane>, cx: &mut App) {
        pane.update(cx, |pane, cx| {
            pane.plant_writable(
                target(),
                vec![("id", "integer"), ("name", "text"), ("note", "text")],
                vec![vec![Some("1"), Some("a,\"b\""), None], vec![Some("2"), Some("乙"), Some("x")], vec![Some("3"), Some("丙"), Some("y")]],
                "id",
                cx,
            );
        });
    }

    /// 超过默认 1 KB 预览上限的文本：页面读取只会给它截断预览。
    fn long_body() -> String {
        format!("\u{1}t:4096:{}", "预".repeat(12))
    }

    fn plant_long_record(pane: &Entity<GridPane>, cx: &mut App) {
        let body = long_body();
        pane.update(cx, |pane, cx| {
            pane.plant_writable(
                target(),
                vec![("id", "integer"), ("body", "text")],
                vec![vec![Some("1"), Some(body.as_str())], vec![Some("2"), Some(body.as_str())]],
                "id",
                cx,
            );
        });
    }

    #[gpui_kit::test]
    fn multiple_staged_edits_survive_escape_and_require_explicit_discard(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            plant(&pane, cx);
            pane.update(cx, |pane, cx| {
                assert!(pane.stage_cell(0, 1, "first"));
                assert!(pane.stage_cell(1, 1, "second"));
                pane.sync_table(cx);
                cx.notify();
            });
            window.render_frame(cx);
            window.render_frame(cx);
            window.click("grid-discard", cx);
            window.render_frame(cx);
            assert!(window.find("grid-discard-dialog").visible());
            window.press("enter", cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).session.staged_summary().total(), 2);
            window.press("escape", cx);
            window.render_frame(cx);
            assert!(!pane.read(cx).covered());
            assert_eq!(pane.read(cx).session.staged_summary().total(), 2);
            window.click("grid-discard", cx);
            window.render_frame(cx);
            window.click("grid-discard-confirm", cx);
            window.render_frame(cx);
            assert!(!pane.read(cx).session.uncommitted());
            assert_eq!(pane.read(cx).session.current_text(1, 1).as_deref(), Some("乙"));
        }).unwrap();
    }

    #[gpui_kit::test]
    fn locating_changes_skips_hidden_columns_without_changing_the_layout(cx: &mut TestAppContext) {
        let (_, pane) = open(cx);
        cx.update(|cx| {
            plant(&pane, cx);
            pane.update(cx, |pane, cx| {
                assert!(pane.stage_cell(0, 1, "hidden edit"));
                assert!(pane.session.hide_column(1));
                pane.session.select(0, 0, false);
                let _ = pane.command("grid-jump-staged", cx);
                assert_eq!(pane.session.focus_cell(), Some((0, 0)));
                assert_eq!(pane.notice, i18n::text(pane.locale, "grid.changes.outside"));
                assert!(pane.stage_cell(1, 2, "visible edit"));
                let _ = pane.command("grid-jump-staged", cx);
                assert_eq!(pane.session.focus_cell(), Some((1, 2)));
                assert!(pane.session.column_hidden(1));
                assert_eq!(pane.session.staged_summary().total(), 2);
            });
        });
    }

    #[gpui_kit::test]
    fn record_copy_uses_the_requested_field_and_preserves_grid_focus(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            plant(&pane, cx);
            pane.update(cx, |pane, cx| {
                pane.session.select(0, 0, false);
                pane.session.set_null_copy("∅");
                if !pane.record_shown() {
                    let _ = pane.command("grid-record-toggle", cx);
                }
                cx.notify();
            });
            for _ in 0..3 {
                window.render_frame(cx);
            }
            for (column, expected) in [(1usize, "a,\"b\""), (2, "∅")] {
                window.click(("grid-record-copy-value", column), cx);
                window.render_frame(cx);
                assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(expected));
                assert_eq!(pane.read(cx).session.focus_cell(), Some((0, 0)));
            }
            plant_long_record(&pane, cx);
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(window.try_find(("grid-record-copy-value", 1usize)).is_none());
        }).unwrap();
    }

    /// 就算暂存状态被别的路径带进绘制阶段，长文本格也不会摆出空输入框：
    /// 值还是预览信封时只解释原因，不进入暂存。
    #[gpui_kit::test]
    fn record_panel_never_opens_a_blank_editor_for_a_preview_cell(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            plant_long_record(&pane, cx);
            pane.update(cx, |pane, cx| {
                let _ = pane.command("grid-record-toggle", cx);
                // 绕过 record_field_press 直接摆出暂存状态，模拟按下之后这一行又被重读过。
                pane.record_edit = Some(("1".to_owned(), 1));
                pane.pending_record = Some(("1".to_owned(), 1));
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert_eq!(pane.record_edit, None, "预览值不进暂存");
            assert!(pane.pending_record.is_none());
            assert!(!pane.notice.is_empty(), "要说明原值还没读到");
            assert_eq!(pane.record_input.read(cx).value().to_string(), "", "输入框没有被填上空串再提交");
        });
        // 这时按 Enter 不会把空串暂存上去。
        cx.update_window(window, |_, window, cx| window.press("enter", cx)).unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert!(!pane.read(cx).session.uncommitted(), "Enter 没有暂存空串"));
    }

    /// finish 自己的兜底：目标行还在，但这一格只是预览信封（原值从未读到）。
    /// 这时输入框是空的，Enter 也绝不能用空串顶替用户没看过的长文本/二进制值。
    #[gpui_kit::test]
    fn record_panel_enter_never_writes_a_blank_over_an_unread_preview_value(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            plant_long_record(&pane, cx);
            pane.update(cx, |pane, cx| {
                let _ = pane.command("grid-record-toggle", cx);
                // 直接摆出暂存状态（绕开 record_field_press 的原值门控）：输入框因此是空的。
                pane.record_edit = Some(("1".to_owned(), 1));
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert_eq!(pane.record_input.read(cx).value().to_string(), "", "输入框没有任何文字");
            assert!(pane.session.needs_full_of("1", 1), "这一格仍是预览信封");
            assert!(pane.session.full_text_of("1", 1).is_none(), "原值没有读到");
        });
        cx.update(|cx| pane.update(cx, |pane, cx| pane.finish_record_edit(cx)));
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert!(!pane.session.uncommitted(), "没有暂存空串");
            assert_eq!(pane.record_edit, None, "这次暂存结束");
            assert!(!pane.notice.is_empty(), "要说明原值还没读到");
        });
    }

    fn pane_preview_open(pane: &Entity<GridPane>, cx: &mut TestAppContext) -> bool {
        cx.update(|cx| pane.read(cx).preview_open())
    }

    /// 变更预览里按回车：非生产库直接确认（提交后预览关闭）；生产库或外壳尚未告知环境时，
    /// 回车不写入，预览保持打开，页脚提示改为点按确认。
    #[gpui_kit::test]
    fn enter_confirms_the_change_preview_except_on_production(cx: &mut TestAppContext) {
        // 确认写入在 tokio 线程上执行（这里连接不存在，结果是失败回填），允许测试调度器等待它。
        cx.executor().allow_parking();
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            plant(&pane, cx);
            pane.update(cx, |pane, cx| {
                let _ = pane.command("grid-insert", cx);
                let _ = pane.command("grid-preview", cx);
            });
            let handle = pane.read(cx).focus_handle();
            window.focus(&handle, cx);
            window.render_frame(cx);
            assert!(window.find("grid-preview-confirm").visible());
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(pane_preview_open(&pane, cx), "默认按生产处理：回车不写入");
        // 生产库里按过回车：页脚明确说回车不会写入，请点按确认。
        assert_eq!(cx.update(|cx| pane.read(cx).preview_hint_key()), "grid.preview.prodEnter");
        // 之前编辑格子留下的回声标记已经过时（中间的 Ctrl/⌘+S 被快捷键消费，没经过网格）：
        // 不能再吞掉这次确认用的 Enter。
        cx.update(|cx| pane.update(cx, |pane, _| {
            pane.set_prod_target(false);
            pane.suppress_enter = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(2));
        }));
        assert_eq!(cx.update(|cx| pane.read(cx).preview_hint_key()), "grid.preview.keysHint");
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.press("enter", cx);
        })
        .unwrap();
        // 回车立刻进入“写入中”：按钮禁用，重复回车不再发送。
        assert!(cx.update(|cx| pane.read(cx).committing()), "非生产库回车即确认写入");
        let started = std::time::Instant::now();
        while cx.update(|cx| pane.read(cx).committing()) && started.elapsed() < std::time::Duration::from_secs(5) {
            cx.run_until_parked();
            std::thread::park_timeout(std::time::Duration::from_millis(20));
        }
        // 这里的连接不存在：一条都没写进去。预览保持打开并说明原因，暂存全部保留可重试。
        assert!(pane_preview_open(&pane, cx), "写入失败时预览保持打开");
        let failure = cx.update(|cx| pane.read(cx).session.commit_error().cloned()).expect("失败原因留在预览里");
        assert!(failure.nothing_written());
        assert!(!failure.message.is_empty());
        assert!(cx.update(|cx| pane.read(cx).session.uncommitted()), "修改仍在");
        assert_eq!(cx.update(|cx| pane.read(cx).session.staged_summary().inserts), 1, "新增行仍待提交");
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("grid-preview-error").is_some(), "预览顶部显示写入失败");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn delete_without_a_selection_does_not_target_the_first_row(cx: &mut TestAppContext) {
        let (_window, pane) = open(cx);
        cx.update(|cx| {
            plant(&pane, cx);
            pane.update(cx, |pane, cx| {
                pane.session.clear_selection();
                pane.command("mark-delete", cx);
                assert!(!pane.session.uncommitted());
                assert_eq!(pane.session.focus_cell(), None);
                pane.session.select(1, 0, false);
                pane.command("mark-delete", cx);
                assert!(pane.session.uncommitted());
            });
        });
    }

    #[gpui_kit::test]
    fn sql_filter_keeps_its_single_line_visible_when_scrolled(cx: &mut TestAppContext) {
        use gpui_kit::{InputEvent as _, ScrollDelta, ScrollEvent, point};

        let (window, pane) = open(cx);
        let mut visual = VisualTestContext::from_window(window, cx);
        visual.update(|_, cx| {
            plant(&pane, cx);
            pane.update(cx, |pane, cx| {
                pane.session.set_target_live(true);
                assert!(pane.pick_filter_mode(session::FilterMode::Sql, cx));
                assert!(!pane.session.unapplied_filters());
                pane.session.set_filter_sql("id > 1");
                assert!(pane.session.unapplied_filters());
            });
        });
        for metrics in [kit::Metrics::compact(), kit::Metrics::standard(), kit::Metrics::relaxed()] {
            visual.update(|window, cx| {
                metrics.publish(cx);
                window.render_frame(cx);
            });
            let field = visual.debug_bounds("grid-filter-sql-input").expect("SQL 条件框");
            visual.update(|window, cx| {
                let event = ScrollEvent {
                    position: field.center(),
                    delta: ScrollDelta::Pixels(point(px(0.), px(-80.))),
                    ..Default::default()
                };
                window.dispatch_event(event.to_platform_input(), cx);
                window.render_frame(cx);
                let state = pane.read(cx).sql_input.as_ref().unwrap().read(cx);
                assert_eq!(state.scroll_offset().y, px(0.), "单行条件不应滚入空白区域");
                let line = state.range_to_bounds(&(0..2)).expect("条件首列");
                assert!((line.center().y - field.center().y).abs() <= px(1.), "条件文字应垂直居中");
            });
        }
        visual.update(|window, cx| {
            pane.update(cx, |pane, _| {
                pane.session.set_filter_sql("id > 1\nAND name IS NOT NULL");
            });
            window.render_frame(cx);
        });
        let field = visual.debug_bounds("grid-filter-sql-input").unwrap();
        visual.update(|_, cx| {
            let state = pane.read(cx).sql_input.as_ref().unwrap().read(cx);
            let second = state.range_to_bounds(&(7..10)).expect("第二行条件");
            assert!(second.top() > field.top() && second.bottom() <= field.bottom());
        });
    }

    /// 行高、表头高与格子内边距只从密度 token 来；选中底色从色板来，两套主题各一份。
    /// 三档宽度（1360/900/640）下即使列宽总和远大于窗口，网格正文也不会撑出窗口。
    #[gpui_kit::test]
    fn grid_geometry_comes_from_tokens_and_stays_inside_three_widths(cx: &mut TestAppContext) {
        // token：紧凑 24 / 标准 28 / 宽松 36，内边距比分栏内边距小一档。
        for (metrics, expected) in [(kit::Metrics::compact(), 24.), (kit::Metrics::standard(), 28.), (kit::Metrics::relaxed(), 36.)] {
            assert_eq!(row_height(metrics), px(expected), "行高跟密度走");
            let pad = cell_padding(metrics);
            assert_eq!((pad.top, pad.bottom), (px(0.), px(0.)), "上下由行高与居中决定");
            assert_eq!(pad.left, pad.right, "左右内边距对称");
            assert_eq!(pad.left, px(metrics.pane_pad() - kit::Space::XXS), "内边距按密度算，不是裸数字");
        }
        assert_ne!(kit::Palette::light().selection, kit::Palette::dark().selection, "两套主题的选中底色不同");
        assert_ne!(kit::Palette::light().chrome, kit::Palette::dark().chrome, "表头底色也随主题变");
        // 三档宽度：六列各 260px 远超窗口，正文仍然等于窗口宽度（横向滚动留在正文里）。
        for width in [640., 900., 1360.] {
            let (window, pane) = open_sized(cx, width);
            let mut visual = VisualTestContext::from_window(window, cx);
            visual.update(|window, cx| {
                pane.update(cx, |pane, cx| {
                    let columns = (0..6).map(|index| (format!("c{index}"), "text")).collect::<Vec<_>>();
                    let named = columns.iter().map(|(name, kind)| (name.as_str(), *kind)).collect::<Vec<_>>();
                    let rows = (0..8).map(|_| vec![Some("值"), Some("值"), Some("值"), Some("值"), Some("值"), Some("值")]).collect::<Vec<_>>();
                    pane.plant_writable(target(), named, rows, "c0", cx);
                    for column in 0..6 {
                        pane.session.set_column_width(column, 260.);
                    }
                });
                window.render_frame(cx);
            });
            let body = visual.debug_bounds("grid-body").expect("网格正文");
            assert!(
                body.size.width <= px(width) + px(1.),
                "{width} 宽：正文 {} 不能超过窗口",
                body.size.width
            );
        }
    }

}


/// R1–R3 在真实窗口里的编辑闭环：离开编辑即写入待提交修改、展开多行编辑、新增行显示、
/// 提交前校验拦下预览、编辑面板按剩余空间上翻。
#[cfg(test)]
mod edit_flow_tests {
    use super::*;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{AnyWindowHandle, Bounds, Point, TestAppContext, WindowBounds, WindowOptions, size};

    fn target() -> GridTarget {
        GridTarget {
            connection_id: "notes".to_owned(),
            connection_name: "笔记".to_owned(),
            database: "main".to_owned(),
            schema: String::new(),
            table: "people".to_owned(),
            engine: "sqlite".to_owned(),
            environment: "dev".to_owned(),
        }
    }

    fn open(cx: &mut TestAppContext, height: f32) -> (AnyWindowHandle, Entity<GridPane>) {
        let dir = std::env::temp_dir().join(format!("rillsql-grid-edit-flow-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
        cx.update(gpui_kit::init);
        cx.update(|cx| {
            let bounds = Bounds { origin: Point::default(), size: size(px(1100.), px(height)) };
            gpui_kit::open_window(
                WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
                cx,
                |window, cx| cx.new(|cx| GridPane::new(services, window, cx)),
            )
            .expect("grid pane")
        })
    }

    fn plant(pane: &Entity<GridPane>, cx: &mut App) {
        pane.update(cx, |pane, cx| {
            pane.plant_writable(
                target(),
                vec![("id", "integer"), ("name", "text"), ("note", "text")],
                vec![vec![Some("1"), Some("甲"), None], vec![Some("2"), Some("乙"), Some("x")], vec![Some("3"), Some("丙"), Some("y")]],
                "id",
                cx,
            );
        });
    }

    fn edit(window: AnyWindowHandle, pane: &Entity<GridPane>, row: usize, column: usize, typed: &str, cx: &mut TestAppContext) {
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.session.select(row, column, false);
                let _ = pane.command("edit-cell", cx);
            });
            window.render_frame(cx);
            window.input(typed, cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    /// 展开编辑开着时网格换了表：行 id 只由主键值拼成，两张表会有同一个 id，内容不能落到新表上。
    #[gpui_kit::test]
    fn an_open_expand_editor_never_writes_into_another_table(cx: &mut TestAppContext) {
        let (window, pane) = open(cx, 720.);
        cx.update(|cx| plant(&pane, cx));
        edit(window, &pane, 0, 1, "长", cx);
        cx.update_window(window, |_, window, cx| window.press("shift-enter", cx)).unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("grid-expand").is_some());
            let other = GridTarget { table: "other_orders".into(), ..target() };
            pane.update(cx, |pane, cx| {
                pane.prepare_table(other.clone(), 100, cx);
                pane.plant_writable(other, vec![("id", "integer"), ("name", "text")], vec![vec![Some("1"), Some("另一张表")]], "id", cx);
            });
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| pane.apply_expand("写到了别的表".to_owned(), window, cx));
            window.render_frame(cx);
            assert!(window.try_find("grid-expand").is_none());
        })
        .unwrap();
        cx.update(|cx| assert!(!pane.read(cx).session.uncommitted(), "新表上没有任何暂存"));
    }

}
