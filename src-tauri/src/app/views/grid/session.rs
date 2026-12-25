//! 共享结果网格的无界面状态。
//! 查找、排序、筛选和提交语句复用 grid 领域；这里只区分已读取窗口、选择和暂存。

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use crate::grid::commands::{ChangeArg, ColumnDto, CommitDto, PageDto, PageRequest, SchemaDto, SortArg, TableRef, ValueArg};
use crate::grid::{delete_sql, insert_sql, locate_sheet, qualified_name, quote_ident, sql_cell, update_sql, value_family, Cell, Column, Engine, TableSchema, ValueFamily};
use crate::error_info::ErrorInfo;
use crate::i18n::{self, Locale};
use crate::query::split_sql;
use crate::state::ColumnLayout;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SelectionStats {
    pub cells: usize,
    /// 非空单元格计数；当选区超过 4,096 格跳过逐格扫描时为 `None`，与全 NULL 的 `Some(0)` 明确区分。
    pub non_null_count: Option<usize>,
    pub numeric_count: usize,
    pub sum: f64,
    pub avg: f64,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellKind {
    Null,
    Empty,
    Text,
    Binary,
    Large,
    Unset,
    /// 新增行里还没动过、提交时交给数据库默认值的格子（R7）。
    Default,
    /// 新增行里由数据库生成的格子：自增或生成列。
    Auto,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShownCell {
    pub kind: CellKind,
    pub label: String,
    pub body: String,
    /// 这一格显示的只是预览信封里的片段，不是数据库原值。
    pub preview: bool,
}

/// 完整值的四种状态。预览、加载、完整和错误必须彼此可分：
/// 预览不是原值，加载中不能说成已读取，失败也不能退回预览冒充原值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellPhase {
    Preview,
    Loading,
    Full,
    Error,
}

/// 完整值查看的定位：稳定行 id + 列名，重排、翻页和选择移动都不改变它。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewerState {
    pub row_id: String,
    pub column_name: String,
    pub phase: CellPhase,
    pub message: String,
}

/// 一次按定位读取完整值的请求；调用方执行后把结果交回 apply_full。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FullRead {
    pub row_id: String,
    pub column_name: String,
    pub locator: Vec<(String, Option<String>)>,
    /// 发起读取时的目标与快照代次：读回来时目标或行列已经换了，这次结果就不能落到当前格子上。
    pub target: GridTarget,
    pub token: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FullState {
    Loading,
    Ready(Option<String>),
    Failed(String),
}

/// 一格值能不能直接当原值用。需要完整值时先读一次，读不到就明确拒绝。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CellRead {
    Ready(Option<String>),
    /// 读取请求比普通值大得多，装进 Box 以免整个枚举被撑大。
    NeedsFull(Box<FullRead>),
    /// 没定位（无唯一键、未定位行或外键缺列），不能读取也不能当原值。
    Unavailable(&'static str),
}

/// 当前表的外键；列、引用模式/表和引用列都来自真实结构。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignKeyInfo {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
}

/// 外键导航目标：连接、库、模式、表与条件值都在这里一次算清。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    pub connection_id: String,
    pub database: String,
    pub schema: String,
    pub table: String,
    pub columns: Vec<String>,
    pub values: Vec<Option<String>>,
    pub sql: String,
}

/// 会读到原值的动作。查看、复制、编辑、导出和 WHERE 都先按这些格子读完整值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GridAction {
    Value,
    CopyRegion,
    CopySqlValues,
    CopyRow,
    CopyColumn,
    CopyCell,
    WhereCell,
    WhereRow,
    WhereColumn,
    Edit,
    FilterValue,
    Reference,
    /// 导出前把当前窗口里所有还是预览的格子读成原值。
    ExportValues,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Writable,
    Readonly,
    Unlocated,
    Validation,
    Execution,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GridColumn {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub primary: bool,
    pub unique: bool,
    pub auto: bool,
    pub width: f32,
    pub editable: bool,
    /// 列默认值原文；没有默认值（或默认 NULL）为 None。新增行据此显示“默认”并在 INSERT 里省略。
    pub default: Option<String>,
    /// 生成列：值由数据库算出，新增行显示“自动生成”，不能写。
    pub generated: bool,
    /// 枚举列的可选值；单元格编辑器据此给出下拉。
    pub choices: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GridRow {
    pub id: String,
    pub values: Vec<Option<String>>,
    pub located: bool,
    pub locator: Vec<(String, Option<String>)>,
    pub inserted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Overlay {
    /// 当前显示行号，只用于把暂存值画回格子；重排后由 reattach_overlays 更新。
    row: usize,
    /// 可视行号会随排序和筛选重排，挂回和预览都用这个稳定 id。
    row_id: String,
    /// 当前显示列号，同样只用于绘制。
    column: usize,
    /// 列顺序变化时按名字重新定位暂存目标。
    column_name: String,
    value: Option<String>,
    gate: Gate,
    message: String,
    change_id: Option<String>,
    kind: &'static str,
    /// 同一次批量暂存（粘贴、选区设值）共用的编号；撤销时整批一起回退。
    batch: Option<u64>,
}

/// "复制为"支持的格式。除带表头的 TSV 外都复用 export::write 的写法。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyFormat {
    TsvHeader,
    Csv,
    Json,
    Markdown,
    Insert,
}

impl CopyFormat {
    pub const ALL: [CopyFormat; 5] = [CopyFormat::TsvHeader, CopyFormat::Csv, CopyFormat::Json, CopyFormat::Markdown, CopyFormat::Insert];

    pub fn command(self) -> &'static str {
        match self {
            CopyFormat::TsvHeader => "grid-copy-as-tsv",
            CopyFormat::Csv => "grid-copy-as-csv",
            CopyFormat::Json => "grid-copy-as-json",
            CopyFormat::Markdown => "grid-copy-as-markdown",
            CopyFormat::Insert => "grid-copy-as-insert",
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            CopyFormat::TsvHeader => "grid.copyAs.tsv",
            CopyFormat::Csv => "grid.copyAs.csv",
            CopyFormat::Json => "grid.copyAs.json",
            CopyFormat::Markdown => "grid.copyAs.markdown",
            CopyFormat::Insert => "grid.copyAs.insert",
        }
    }

    pub fn menu_label_key(self) -> &'static str {
        match self {
            CopyFormat::TsvHeader => "grid.copy.tsvHeader",
            CopyFormat::Csv => "grid.copy.csv",
            CopyFormat::Json => "grid.copy.json",
            CopyFormat::Markdown => "grid.copy.markdown",
            CopyFormat::Insert => "grid.copy.sqlInsert",
        }
    }

    pub fn from_command(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|format| format.command() == id)
    }
}

/// 复制出来的文本；placeholder 为真表示 INSERT 用了占位表名，界面要告诉用户。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopiedText {
    pub text: String,
    pub placeholder: bool,
}

/// 复制停下的原因：没有选区，或选区里还有只读到预览、拿不到原值的格子。
/// 两种情况调用方都不写剪贴板。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyBlock {
    Empty,
    Missing,
}

/// 一次批量暂存被整体拒绝的原因。拒绝时不写任何覆盖层，已有暂存保持不变。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BatchReject {
    /// 剪贴板为空或不是文本。
    Empty,
    /// 没有焦点格或选区，不知道从哪里开始。
    NoFocus,
    /// 超出已加载行且这里不能新增行（查询结果），或目标列不存在。
    OutOfRange,
    /// 粘贴内容的第 `position` 列（1 起）没有对应的目标列；`last` 是表的最后一个目标列。
    ExtraColumn { position: usize, last: String },
    /// 整行粘贴时列数不够：只有 `pasted` 列，第 `position` 列 `column` 没有值。
    MissingColumn { position: usize, column: String, pasted: usize },
    /// 整个网格只读，原因沿用现有的只读文案。
    Readonly(String),
    /// 目标区域含主键或自增列。
    KeyColumn(String),
    /// 某一格被现有写入门控拒绝（不可写、未定位或校验失败）。
    Blocked { column: String, reason: String },
}

impl BatchReject {
    pub fn message(&self, locale: Locale) -> String {
        match self {
            BatchReject::Empty => i18n::text(locale, "grid.batch.empty"),
            BatchReject::NoFocus => i18n::text(locale, "grid.batch.noFocus"),
            BatchReject::OutOfRange => i18n::text(locale, "grid.batch.outOfRange"),
            BatchReject::ExtraColumn { position, last } => {
                i18n::fill(&i18n::text(locale, "grid.batch.extraColumn"), &[("position", &position.to_string()), ("last", last)])
            }
            BatchReject::MissingColumn { position, column, pasted } => i18n::fill(
                &i18n::text(locale, "grid.batch.missingColumn"),
                &[("position", &position.to_string()), ("column", column), ("pasted", &pasted.to_string())],
            ),
            BatchReject::Readonly(reason) => i18n::fill(&i18n::text(locale, "grid.batch.readonly"), &[("reason", reason)]),
            BatchReject::KeyColumn(column) => i18n::fill(&i18n::text(locale, "grid.batch.keyColumn"), &[("column", column)]),
            BatchReject::Blocked { column, reason } => {
                i18n::fill(&i18n::text(locale, "grid.batch.blocked"), &[("column", column), ("reason", reason)])
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GridTarget {
    pub connection_id: String,
    pub connection_name: String,
    pub database: String,
    pub schema: String,
    pub table: String,
    pub engine: String,
    pub environment: String,
}

impl GridTarget {
    /// 同一个对象：连接名与环境只是展示，改名不算换目标。
    pub fn same_object(&self, other: &Self) -> bool {
        (&self.connection_id, &self.database, &self.schema, &self.table, &self.engine) == (&other.connection_id, &other.database, &other.schema, &other.table, &other.engine)
    }

    /// 给人看的完整目标：连接 / 库 / 模式 / 对象，空段省略。
    pub fn path(&self) -> String {
        let connection = if self.connection_name.trim().is_empty() { &self.connection_id } else { &self.connection_name };
        [connection, &self.database, &self.schema, &self.table].into_iter().map(|part| part.trim()).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" / ")
    }
}

impl Default for GridTarget {
    fn default() -> Self {
        Self {
            connection_id: String::new(),
            connection_name: String::new(),
            database: String::new(),
            schema: String::new(),
            table: String::new(),
            engine: String::new(),
            environment: "none".to_owned(),
        }
    }
}

/// 查询页交给网格的结果集：截断与完整行数随结果一起给，网格不能自己猜。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuerySheet {
    pub sql: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    /// 语句的读取上限命中了，结果还有没读到的行；网格不会重新执行语句来延续。
    pub truncated: bool,
    /// 完整行数：结果未被截断时就是本次返回的行数，被截断时未知。
    pub full_count: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GridMode {
    Table,
    Query,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeScope {
    /// 屏幕上的行只是最近一次读取的页，本地查找不代表全表。
    Fetched,
    /// 本地查找或筛选之后，选择只覆盖当前已读取子集。
    LoadedSubset,
}

/// 一处查找命中：稳定行 id、当前显示行号与逻辑列。
#[derive(Clone, Debug, PartialEq, Eq)]
struct FindHit {
    row_id: String,
    row: usize,
    column: usize,
}

/// 查找只覆盖已经读取的行；服务器范围才把关键字下发到数据库。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FindScope {
    Loaded,
    Server,
}

/// 空网格的原因：表本来没有行、结果集本来没有行，还是当前条件没有命中。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SheetEmptiness {
    Rows,
    TableEmpty,
    /// 查询结果的空结果集：语句成功但没有返回行，与"表为空"不是一回事。
    ResultEmpty,
    NoMatch,
}

/// 复制范围：当前格、整行、整列。行按稳定 id、列按列名取身份，视觉重排不改变逻辑列。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyScope {
    Cell,
    Row,
    Column,
}

/// 还能不能继续读。加载中、还有更多、已完整、以及网格不能自己延续的结果要分开。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Continuation {
    Loading,
    More,
    Complete,
    /// 查询结果不能由网格重新执行来延续；写语句和多语句更不能。
    Unavailable,
}

/// 后端已经支持、并且可以出现在筛选条里的条件。
pub const FILTER_OPS: [&str; 11] = ["eq", "ne", "contains", "starts", "gt", "lt", "between", "in", "null", "notnull", "empty"];

/// 表达式字符串回到后端枚举；未知条件按相等处理（compile_draft 已经挡住未知值）。
fn op_of(op: &str) -> crate::grid::FilterOp {
    match op {
        "ne" => crate::grid::FilterOp::Ne,
        "contains" => crate::grid::FilterOp::Contains,
        "starts" => crate::grid::FilterOp::Starts,
        "gt" => crate::grid::FilterOp::Gt,
        "lt" => crate::grid::FilterOp::Lt,
        "between" => crate::grid::FilterOp::Between,
        "in" => crate::grid::FilterOp::In,
        "null" => crate::grid::FilterOp::Null,
        "notnull" => crate::grid::FilterOp::NotNull,
        "empty" => crate::grid::FilterOp::Empty,
        _ => crate::grid::FilterOp::Eq,
    }
}

/// 筛选的两种编辑形态。切换形态本身不读取、不应用，也不丢另一边的草稿。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FilterMode {
    /// 列 + 操作符 + 值的结构化条件。
    #[default]
    Visual,
    /// 直接写 WHERE 表达式；只有本界面生成的、未改过的 SQL 才能回到可视化。
    Sql,
}

impl FilterMode {
    pub fn label_key(self) -> &'static str {
        match self {
            Self::Visual => "grid.filter.modeVisual",
            Self::Sql => "grid.filter.modeSql",
        }
    }
}

/// 当前真正驱动读取的那一份来源：同一时刻只有一种，分页、计数和导出都读它。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FilterSource {
    #[default]
    Visual,
    Sql,
}

/// 已经通过校验、等着这次读取落地的条件。只有读取成功才替换已应用来源，
/// 数据库拒绝或校验失败时整个丢掉，草稿、上次来源和旧结果都还在。
#[derive(Clone, Debug)]
struct PendingCondition {
    mode: FilterMode,
    /// 规范化后的完整条件；不完整的草稿已经被跳过。
    drafts: Vec<FilterDraft>,
    expression: String,
}

/// 一条筛选条件草稿。文本保留用户的原文，只有"应用"时才编译成请求参数。
/// 是否"未应用"不记在草稿上：规范化后与已应用的那份条件比较得出（R3）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterDraft {
    pub column: String,
    pub op: String,
    pub value: String,
    /// between 的上界。
    pub second: String,
    /// in 的集合输入，逗号或换行分隔。
    pub values: String,
}

/// 表数据此刻是怎么读的：条件、排序、第几页，以及当前格。外键跳转借用一张开着的表之前记下，返回时放回去。
#[derive(Clone, Debug)]
pub struct ReadView {
    filters: Vec<FilterDraft>,
    applied_filters: Vec<FilterDraft>,
    filter_mode: FilterMode,
    filter_sql: String,
    generated_sql: String,
    applied: FilterSource,
    applied_sql: String,
    find_scope: FindScope,
    offset: u64,
    /// 当前格的行 id 与列名；没有选择时为空。
    spot: Option<(String, String)>,
}

/// 引用键的一列换成相等条件；空字符串没有可写的值，用“为空字符串”。
fn key_filter(column: &str, value: &str) -> FilterDraft {
    let op = if value.is_empty() { "empty" } else { "eq" };
    FilterDraft { column: column.to_owned(), op: op.to_owned(), value: value.to_owned(), ..FilterDraft::default() }
}

/// 一个矩形选区（行起、列起、行止、列止），始终归一化成 起 <= 止。
pub type Rect = (usize, usize, usize, usize);

fn rect_of(a: (usize, usize), b: (usize, usize)) -> Rect {
    (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1))
}

fn rect_has(rect: Rect, row: usize, column: usize) -> bool {
    row >= rect.0 && row <= rect.2 && column >= rect.1 && column <= rect.3
}

fn overlaps(left: Rect, right: Rect) -> bool {
    left.0 <= right.2 && right.0 <= left.2 && left.1 <= right.3 && right.1 <= left.3
}

/// 按矩形边界扫描并集减去洞的面积，内存取决于选区数量，不随选中格子数增长。
fn selected_cell_count(regions: &[Rect], holes: &[Rect], rows: usize, columns: usize) -> usize {
    let clip = |rect: &Rect| {
        let end_row = rect.2.saturating_add(1).min(rows);
        let end_column = rect.3.saturating_add(1).min(columns);
        (rect.0 < end_row && rect.1 < end_column).then_some((rect.0, rect.1, end_row, end_column))
    };
    let regions: Vec<_> = regions.iter().filter_map(clip).collect();
    if regions.is_empty() { return 0; }
    let holes: Vec<_> = holes.iter().filter_map(clip).collect();
    if regions.len() == 1 && holes.is_empty() {
        let (r0, c0, r1, c1) = regions[0];
        return (r1 - r0).saturating_mul(c1 - c0);
    }
    let mut boundaries: Vec<_> = regions.iter().chain(&holes).flat_map(|rect| [rect.0, rect.2]).collect();
    boundaries.sort_unstable();
    boundaries.dedup();
    let mut total = 0usize;
    let mut events = Vec::with_capacity((regions.len() + holes.len()) * 2);
    for band in boundaries.windows(2) {
        events.clear();
        for (rects, is_hole) in [(&regions, false), (&holes, true)] {
            for rect in rects.iter().filter(|rect| rect.0 <= band[0] && rect.2 > band[0]) {
                events.push((rect.1, if is_hole { 0 } else { 1i64 }, if is_hole { 1i64 } else { 0 }));
                events.push((rect.3, if is_hole { 0 } else { -1 }, if is_hole { -1 } else { 0 }));
            }
        }
        events.sort_unstable_by_key(|event| event.0);
        let (mut included, mut excluded, mut previous, mut width) = (0i64, 0i64, 0usize, 0usize);
        for &(column, plus, minus) in &events {
            if included > 0 && excluded == 0 { width += column - previous; }
            included += plus;
            excluded += minus;
            previous = column;
        }
        total = total.saturating_add(width.saturating_mul(band[1] - band[0]));
    }
    total
}

/// 正在用 Ctrl/Cmd 拖出来的区域：按下时就知道这一拖是加还是减，松开才落定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RegionDrag {
    anchor: (usize, usize),
    subtract: bool,
    /// 减选时要跟着指针改写的 minus 下标；加选时为 None，主矩形本身就是那一块。
    slot: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableProof {
    pub schema: Option<String>,
    pub table: String,
}

pub struct SharedGrid {
    pub mode: GridMode,
    pub target: GridTarget,
    pub locale: Locale,
    columns: Vec<GridColumn>,
    // 来源与排序/筛选视图共享行；只有修改已读原值时才写时复制。
    source: Vec<Arc<GridRow>>,
    rows: Vec<Arc<GridRow>>,
    schema: Option<TableSchema>,
    search: String,
    find_scope: FindScope,
    /// 查找命中的格子（R4）：按显示行、可见列顺序排列，含暂存的新值。查找不再筛掉行，只高亮与导航。
    find_hits: Vec<FindHit>,
    /// 当前命中在 `find_hits` 里的位置；还没定位到任何一处时为 None。
    find_current: Option<usize>,
    /// 上一次计算命中时的输入指纹：行、暂存、列显隐和关键字都没变时不重算。
    find_key: u64,
    /// 本地重排（排序、筛选、换页）的次数，作为命中指纹的一部分。
    view_serial: u64,
    /// 目标表所在连接是否仍然可用（已打开且未失联）；会话自己拿不到服务，由 GridPane 同步。
    target_live: bool,
    filters: Vec<FilterDraft>,
    /// 已应用的可视化条件（规范化后）：请求、本地筛选和"未应用"判定都以它为准。
    applied_filters: Vec<FilterDraft>,
    /// 已读到的行是数据库按哪些可视化条件筛出来的：本地不再重筛，相等、大小比较以数据库的排序规则和类型为准。
    served_filters: Vec<FilterDraft>,
    /// 正在进行的读取带着的可视化条件；读取落地时转成 `served_filters`。
    reading_filters: Vec<FilterDraft>,
    /// 当前正在编辑的筛选形态；切换它本身不读取。
    filter_mode: FilterMode,
    /// 直接 SQL 条件的草稿文本；与可视化草稿分开保存，互不覆盖。
    filter_sql: String,
    /// 上一次从可视化条件生成出来的表达式：只有草稿仍等于它时才允许回到可视化。
    generated_sql: String,
    /// 当前驱动读取的来源与它的表达式。
    applied: FilterSource,
    applied_sql: String,
    /// 已校验、等这次读取落地的条件；成功才提交，失败就丢掉。
    pending_filter: Option<PendingCondition>,
    /// 最近一次应用筛选时的非法输入原因；不解成请求，也不改已有结果。
    filter_error: Option<String>,
    /// 模式切换或反向映射失败时的说明（不是错误，条件本身没变）。
    filter_hint: Option<String>,
    /// 最近一次替换/追加读取失败的原因；旧行列仍保留，界面据此提示重试。
    read_failure: Option<String>,
    /// 换了目标表但还没读到新数据：这时读取失败才丢弃旧表快照。
    target_changed: bool,
    sort: Option<(String, bool)>,
    offset: u64,
    limit: u64,
    full_count: Option<i64>,
    truncated: bool,
    scope: RangeScope,
    scroll: usize,
    viewport: usize,
    anchor: (usize, usize),
    focus: (usize, usize),
    /// 选择的锚点与焦点用稳定行 id 记住，重排后按 id 找回显示行号。
    anchor_id: String,
    focus_id: String,
    selected: bool,
    /// 选区的全部矩形：普通单击/拖选只有一块，Ctrl/Cmd 加选会往后面追加区域。
    /// 这块表是选择的唯一来源，高亮、复制、统计和批量动作都从它算起。
    regions: Vec<Rect>,
    /// 被 Ctrl/Cmd 从选择里减掉的矩形；加色区域减去这里才是真正的选区。
    minus: Vec<Rect>,
    /// 正在用 Ctrl/Cmd 拖选的区域：按下时已经决定这一拖是加还是减，松开时才落定。
    region_drag: Option<RegionDrag>,
    /// 完整值查看同样记住行 id + 列名，滚动、重排或改变列顺序后仍指向原来那一格。
    viewer: Option<ViewerState>,
    /// 按 (行 id, 列名) 缓存的完整原值：查看、复制、编辑、导出和 WHERE 共用同一次读取。
    full: HashMap<String, HashMap<String, FullState>>,
    /// 当前表的真实外键；只有读到结构时才可能有内容。
    keys: Vec<ForeignKeyInfo>,
    overlays: Vec<Overlay>,
    /// 已经离开当前读取窗口、但仍被暂存引用的行；翻页后预览和提交仍用它们。
    retained: Vec<Arc<GridRow>>,
    /// 没有对应暂存的失败（例如提交报告给出未知 id）单独记账，不伪造格子。
    failures: Vec<(String, String)>,
    preview_sql: Vec<String>,
    preview_ids: Vec<String>,
    preview_open: bool,
    /// 大字段预览的截断上限（字节）；来自设置 preview_kb，只用于下一次读取。
    preview_bytes: usize,
    /// 当前这份行列读出来时用的预览上限。判断预览信封、导出和编辑都用它，
    /// 设置改了也不会把旧快照按新上限重新解释。
    sheet_preview_bytes: usize,
    /// 快照代次：每次载入或替换行列都加一。按定位读完整值的批次带着它，
    /// 目标、行列一变，迟到的读取结果就会被丢弃。
    sheet_serial: u64,
    export_revision: u64,
    /// TSV 里数据库 NULL 的显示文本；SQL 字面量始终是 NULL。
    null_copy: String,
    readonly_reason: String,
    /// 连接配置里开了只读（R1）：这张表不能暂存或提交修改，来源与表结构无关。
    connection_read_only: bool,
    seq: u64,
    pub token: u64,
    sql: String,
    /// 只影响显示的隐藏列（按列名）；复制、导出、筛选和排序仍按全部逻辑列。
    hidden: BTreeSet<String>,
    /// 会话内列显示顺序（按列名）；空表示保持结构原始顺序。
    column_order: Vec<String>,
    /// 冻结到哪一列（按列名）；它和它左边的可见列固定在左侧。
    frozen: Option<String>,
    /// 用户拖过或自适应过宽度的列（按列名）：列布局只记这些列宽，其余每次按内容估宽。
    user_widths: BTreeSet<String>,
    /// 换表后等列读回来再套用的已保存列布局（R3）。
    pending_layout: Option<ColumnLayout>,
    /// 批量暂存替换掉的旧覆盖层及其移除时的下标：撤销整批时按原位置放回去，保持暂存顺序。
    batches: Vec<(u64, Vec<(usize, Overlay)>)>,
    /// 由"复制为新行"产生的新增行：它们的主键和自增列留空时不写进 INSERT。
    cloned: Vec<String>,
    /// 空字符串画成弱化提示（默认）还是留空；来自设置 empty_display。
    empty_hint: bool,
    /// 新增行里仍交给数据库给值的格子（行 id、列名）：有默认值、自增或生成列，且用户还没动过。
    /// 它们显示“默认 / 自动生成”，INSERT 里不写；用户改过或明确设为 NULL 后移出，“恢复默认”再放回。
    pristine: HashSet<(String, String)>,
    /// 查询结果的唯一键已在后台读到并定位了行（外键与完整值读取因此可用），但写入仍锁着，
    /// 直到用户点“解锁编辑”；点了以后不必再读一次结构。
    query_located: bool,
    /// 最近一次“预览并提交”被校验拦下后显示的问题；修正暂存时自动重新计算，全部消失后收起。
    problems: Vec<SubmitProblem>,
    problems_shown: bool,
    /// 最近一次确认写入失败的原因：预览保持打开，失败语句与数据库错误显示在顶部。
    commit_error: Option<CommitFailure>,
    /// 有一次写入结果未知、用户还没核对或刷新：这期间不给出提交请求，免得同一批修改写两次。
    unverified: Option<CommitFailure>,
    /// 查询结果里算出来的列（表达式、改名、常量）：名字和来源表的列相同也不是那一列，
    /// 不能用来定位、编辑或跳转。
    derived: HashSet<String>,
}

/// 一份查询结果/表格网格的呈现与编辑上下文快照（R4/ADR-3）。
///
/// 只保存呈现和编辑上下文，不复制当前窗口的数据行；离开当前窗口但仍被暂存引用的行
/// 以及尚未写入的新增行随快照保留引用，恢复时仍能重放暂存与预览。
/// 可比较的结构快照：结构只在内存里重建，不保存借用。
#[derive(Clone, Debug, PartialEq, Eq)]
struct SchemaColumnSnapshot {
    name: String,
    type_name: String,
    nullable: bool,
    primary: bool,
    unique: bool,
    auto: bool,
    default: Option<String>,
    generated: bool,
    choices: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TableSchemaSnapshot {
    engine: Engine,
    schema: String,
    name: String,
    kind: String,
    columns: Vec<SchemaColumnSnapshot>,
    key: Vec<String>,
}

impl TableSchemaSnapshot {
    fn of(schema: &TableSchema) -> Self {
        Self {
            engine: schema.engine,
            schema: schema.schema.clone(),
            name: schema.name.clone(),
            kind: schema.kind.to_owned(),
            columns: schema
                .columns
                .iter()
                .map(|column| SchemaColumnSnapshot {
                    name: column.name.clone(),
                    type_name: column.type_name.clone(),
                    nullable: column.nullable,
                    primary: column.primary,
                    unique: column.unique,
                    auto: column.auto,
                    default: column.default.clone(),
                    generated: column.generated,
                    choices: column.choices.clone(),
                })
                .collect(),
            key: schema.key.clone(),
        }
    }

    fn restore(&self) -> TableSchema {
        TableSchema {
            engine: self.engine,
            schema: self.schema.clone(),
            name: self.name.clone(),
            kind: if self.kind == "view" { "view" } else { "table" },
            columns: self
                .columns
                .iter()
                .map(|column| crate::grid::Column {
                    name: column.name.clone(),
                    type_name: column.type_name.clone(),
                    nullable: column.nullable,
                    primary: column.primary,
                    unique: column.unique,
                    auto: column.auto,
                    default: column.default.clone(),
                    generated: column.generated,
                    choices: column.choices.clone(),
                })
                .collect(),
            key: self.key.clone(),
        }
    }
}

type RowLocation = (String, bool, Vec<(String, Option<String>)>);

#[derive(Clone, Debug, PartialEq)]
pub struct GridContextSnapshot {
    mode: GridMode,
    target: GridTarget,
    sql: String,
    column_names: Vec<String>,
    /// 当前非新增行的内容指纹：同一语句的新批次数据不同时不能把旧上下文套到新结果上。
    data_signature: u64,
    selected: bool,
    anchor_id: String,
    focus_id: String,
    anchor: (usize, usize),
    focus: (usize, usize),
    regions: Vec<Rect>,
    minus: Vec<Rect>,
    scroll: usize,
    search: String,
    find_scope: FindScope,
    find_current: Option<usize>,
    filters: Vec<FilterDraft>,
    applied_filters: Vec<FilterDraft>,
    filter_mode: FilterMode,
    filter_sql: String,
    generated_sql: String,
    applied: FilterSource,
    applied_sql: String,
    filter_error: Option<String>,
    filter_hint: Option<String>,
    sort: Option<(String, bool)>,
    hidden: BTreeSet<String>,
    column_order: Vec<String>,
    frozen: Option<String>,
    user_widths: BTreeSet<String>,
    /// 列元数据、宽度与编辑属性（editable/primary/unique/default/generated/choices 等）。
    columns: Vec<GridColumn>,
    /// 定位完成后真实表结构与编辑元数据；恢复时一起还原，离线/未重跑 locate 也能保持可写与正确表名。
    schema: Option<TableSchemaSnapshot>,
    /// 真实外键（外键导航与完整值读取共用）。
    foreign_keys: Vec<ForeignKeyInfo>,
    /// 基础行的定位状态与定位值（按稳定行 id）；真实结果恢复后提交预览仍能定位。
    row_locations: Vec<RowLocation>,
    overlays: Vec<Overlay>,
    /// 当前窗口外仍被暂存引用的行。
    retained: Vec<Arc<GridRow>>,
    /// 尚未写入的新增行及其原始位置（按下标插入回来源，保持顺序）。
    inserted_rows: Vec<(usize, Arc<GridRow>)>,
    failures: Vec<(String, String)>,
    cloned: Vec<String>,
    pristine: HashSet<(String, String)>,
    batches: Vec<(u64, Vec<(usize, Overlay)>)>,
    seq: u64,
    problems: Vec<SubmitProblem>,
    problems_shown: bool,
    commit_error: Option<CommitFailure>,
    unverified: Option<CommitFailure>,
    preview_open: bool,
    preview_sql: Vec<String>,
    preview_ids: Vec<String>,
    query_located: bool,
    readonly_reason: String,
}

impl GridContextSnapshot {
    /// 这份上下文是否包含尚未提交的暂存覆盖层。
    pub fn has_uncommitted(&self) -> bool {
        !self.overlays.is_empty()
    }

    /// 写入途中切走了结果，回执回来时这份上下文不在网格上：写成功的暂存在这里移除，
    /// 失败的留下原因，结果未知的上锁。否则切回来还能把已经写过的修改再提交一次。
    pub fn settle_commit(&mut self, outcome: Result<&CommitDto, &CommitFailure>) {
        self.preview_open = false;
        self.preview_sql.clear();
        self.preview_ids.clear();
        self.commit_error = None;
        let report = match outcome {
            Ok(report) => report,
            Err(failure) => {
                if !failure.nothing_written() {
                    self.unverified = Some(failure.clone());
                }
                return;
            }
        };
        let applied = |id: &Option<String>| id.as_deref().is_some_and(|id| report.applied.iter().any(|step| step.id == id));
        let inserted: Vec<String> = self.overlays.iter().filter(|item| item.kind == "insert" && applied(&item.change_id)).map(|item| item.row_id.clone()).collect();
        self.overlays.retain(|item| !applied(&item.change_id) && !inserted.contains(&item.row_id));
        self.inserted_rows.retain(|(_, row)| !inserted.contains(&row.id));
        if !report.applied.is_empty() {
            self.batches.clear();
            for item in &mut self.overlays {
                item.batch = None;
            }
        }
        if let Some(failed) = &report.failed {
            if let Some(item) = self.overlays.iter_mut().find(|item| item.change_id.as_deref() == Some(failed.id.as_str())) {
                item.gate = Gate::Execution;
                item.message = failed.message.clone();
            }
        }
        if WrittenScope::outcome_unknown(report) {
            self.unverified = Some(CommitFailure::of_report(report));
        }
    }
}

/// 提交前校验发现的一处问题：按稳定行 id 与逻辑列定位，界面据此画红框并逐个定位。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmitProblem {
    pub row_id: String,
    pub column: usize,
    pub kind: ProblemKind,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProblemKind {
    /// 新增行里 NOT NULL、无默认、非自增的列没有赋值。
    Required,
    /// 把 NOT NULL 列显式设成了 NULL。
    NotNull,
    /// 类型不符（数字、布尔、JSON、二进制……）或暂存时已被拦下的值。
    Invalid,
    /// 日期 / 时间认不出来。
    Temporal,
    /// 超出 char/varchar/binary 声明长度。
    Length,
    /// 超出 decimal 声明的整数位数。
    Precision,
}

/// 一次确认写入失败的说明：失败的那条语句（事务层整体拒绝时没有）、数据库错误、失败之前的语句落到了哪里。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitFailure {
    pub statement: Option<String>,
    pub message: String,
    pub written: WrittenScope,
    /// 结构化失败诊断；写入前整批被拒绝时没有服务器/驱动原文，为 None。
    pub error: Option<ErrorInfo>,
    /// 失败对应的暂存行与列（由本地暂存确定；新增/删除只有行，更新有具体列）。
    pub row_id: Option<String>,
    pub column: Option<String>,
}

impl CommitFailure {
    /// 一条都没写进去：暂存全部原样可重试。
    pub fn nothing_written(&self) -> bool {
        self.written == WrittenScope::Nothing
    }

    /// 写入任务没交回结果就结束：语句可能已经执行，也可能没有。
    pub fn interrupted(locale: Locale) -> Self {
        let mut error = crate::grid::local_failure_info("");
        error.source = crate::error_info::FailureSource::Unknown;
        error.write_outcome = crate::error_info::WriteOutcome::Unknown;
        Self {
            statement: None,
            message: i18n::text(locale, "grid.commit.interrupted"),
            written: WrittenScope::Unconfirmed(0),
            error: Some(error),
            row_id: None,
            column: None,
        }
    }

    fn of_report(report: &CommitDto) -> Self {
        let failed = report.failed.as_ref();
        Self {
            statement: failed.map(|failed| failed.sql.clone()).filter(|sql| !sql.trim().is_empty()),
            message: failed.map(|failed| failed.message.clone()).unwrap_or_default(),
            written: WrittenScope::of(report),
            error: failed.map(|failed| failed.error.clone()),
            row_id: None,
            column: None,
        }
    }
}

/// 部分失败时，失败之前已执行的语句按事务模式落到了哪里（R2：说明哪些已写入、哪些未写入）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrittenScope {
    /// 一条都没执行。
    Nothing,
    /// 自动提交：这些语句已写入并成为最终结果。
    Committed(usize),
    /// 手动事务：这些语句已在当前事务中执行、尚未提交，需要提交事务才会生效。
    InTransaction(usize),
    /// 已执行，但事务结果无法确认（中止、未知）。
    Unconfirmed(usize),
}

impl WrittenScope {
    pub fn of(report: &CommitDto) -> Self {
        let count = report.applied.len();
        if Self::outcome_unknown(report) {
            // 首条失败也要进入未知：不能用 applied 为空推断“未写入”。
            return Self::Unconfirmed(count);
        }
        if count == 0 {
            Self::Nothing
        } else if report.applied_not_committed {
            Self::InTransaction(count)
        } else if report.committed {
            Self::Committed(count)
        } else {
            Self::Unconfirmed(count)
        }
    }

    /// 有语句写没写进去无从得知。已知被中止或回滚的不算：那是确定的结果。
    pub fn outcome_unknown(report: &CommitDto) -> bool {
        report.failed.as_ref().is_some_and(|failed| failed.error.write_outcome == crate::error_info::WriteOutcome::Unknown)
            || report.transaction.as_ref().is_some_and(|snapshot| snapshot.state == crate::transaction::TransactionState::Unknown)
            || report.effect == crate::transaction::TransactionEffect::Unknown
    }

    /// 这一种落点的说明文案键与已执行条数。
    pub fn text_key(self) -> (&'static str, usize) {
        match self {
            Self::Nothing => ("grid.preview.nothingWritten", 0),
            Self::Committed(count) => ("grid.preview.partlyCommitted", count),
            Self::InTransaction(count) => ("grid.preview.partlyInTransaction", count),
            Self::Unconfirmed(count) => ("grid.preview.partlyUnconfirmed", count),
        }
    }
}

/// 暂存/原位编辑校验用的程序文案按当前界面语言呈现；grid 领域层只返回稳定中文原文，
/// 这里映射到 i18n 键，非已知原文保持原样（服务器/驱动原文不翻译）。
pub(crate) fn localize_validation_message(message: &str, locale: Locale) -> String {
    let key = match message {
        "类型未知，不能编辑" => "grid.failure.local.unknownType",
        "几何类型不能从格子保存" => "grid.failure.local.geometry",
        "不能判断写回方式，不能编辑" => "grid.failure.local.unmappedWrite",
        "预览内容不能写回" => "grid.failure.local.previewContent",
        "这不是十六进制" => "grid.failure.local.notHex",
        "不能写成布尔字面量" => "grid.failure.local.notBool",
        "JSON 不合法，不能写回" => "grid.failure.local.invalidJson",
        _ => return message.to_owned(),
    };
    i18n::text(locale, key)
}

impl Default for SharedGrid {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedGrid {
    pub fn new() -> Self {
        Self {
            mode: GridMode::Table,
            target: GridTarget::default(),
            locale: Locale::ZhCn,
            columns: Vec::new(),
            source: Vec::new(),
            rows: Vec::new(),
            schema: None,
            search: String::new(),
            find_scope: FindScope::Loaded,
            find_hits: Vec::new(),
            find_current: None,
            find_key: 0,
            view_serial: 0,
            target_live: true,
            filters: Vec::new(),
            applied_filters: Vec::new(),
            served_filters: Vec::new(),
            reading_filters: Vec::new(),
            filter_mode: FilterMode::Visual,
            filter_sql: String::new(),
            generated_sql: String::new(),
            applied: FilterSource::Visual,
            applied_sql: String::new(),
            pending_filter: None,
            filter_error: None,
            filter_hint: None,
            read_failure: None,
            target_changed: false,
            sort: None,
            offset: 0,
            limit: 100,
            full_count: None,
            truncated: false,
            scope: RangeScope::Fetched,
            scroll: 0,
            viewport: 24,
            anchor: (0, 0),
            focus: (0, 0),
            anchor_id: String::new(),
            focus_id: String::new(),
            selected: false,
            regions: Vec::new(),
            minus: Vec::new(),
            region_drag: None,
            viewer: None,
            full: HashMap::new(),
            keys: Vec::new(),
            overlays: Vec::new(),
            retained: Vec::new(),
            failures: Vec::new(),
            preview_sql: Vec::new(),
            preview_ids: Vec::new(),
            preview_open: false,
            preview_bytes: crate::grid::DEFAULT_PREVIEW_BYTES,
            sheet_preview_bytes: crate::grid::DEFAULT_PREVIEW_BYTES,
            sheet_serial: 0,
            export_revision: 0,
            null_copy: "NULL".to_owned(),
            readonly_reason: String::new(),
            connection_read_only: false,
            seq: 0,
            token: 0,
            sql: String::new(),
            hidden: BTreeSet::new(),
            column_order: Vec::new(),
            frozen: None,
            user_widths: BTreeSet::new(),
            pending_layout: None,
            batches: Vec::new(),
            cloned: Vec::new(),
            pristine: HashSet::new(),
            query_located: false,
            empty_hint: true,
            problems: Vec::new(),
            problems_shown: false,
            commit_error: None,
            unverified: None,
            derived: HashSet::new(),
        }
    }

    /// 返回 true 表示画法真的变了。
    pub fn set_empty_hint(&mut self, hint: bool) -> bool {
        std::mem::replace(&mut self.empty_hint, hint) != hint
    }

    pub fn empty_hint(&self) -> bool {
        self.empty_hint
    }

    pub fn load_local(&mut self, columns: Vec<GridColumn>, rows: Vec<GridRow>, full_count: Option<i64>, schema: Option<TableSchema>) {
        self.mode = GridMode::Table;
        // 换了表：旧表同名列（如 id）的宽度不带过来，新表的列宽只来自估宽和它自己记住的布局。
        let previous = if self.target_changed { Vec::new() } else { std::mem::take(&mut self.columns) };
        self.columns = merge_widths(&previous, columns, &rows);
        self.apply_pending_layout();
        self.source = rows.into_iter().map(Arc::new).collect();
        self.source.shrink_to_fit();
        self.served_filters.clear();
        // 清理已离开当前页且未被暂存引用的大字段完整值缓存，避免翻页后内存持续上涨。
        if !self.full.is_empty() {
            let live_ids: HashSet<&str> = self
                .source
                .iter()
                .chain(self.retained.iter())
                .map(|row| row.id.as_str())
                .collect();
            self.full.retain(|row_id, _| live_ids.contains(row_id.as_str()));
            self.full.shrink_to_fit();
        }
        self.schema = schema;
        self.full_count = full_count;
        self.truncated = full_count.is_some_and(|count| count > self.source.len() as i64);
        self.scope = RangeScope::Fetched;
        self.overlays.clear();
        self.batches.clear();
        self.cloned.clear();
        self.pristine.clear();
        self.retained.clear();
        self.failures.clear();
        self.selected = false;
        // 这份行列是这一次读取的结果：预览上限随快照一起记下来，旧原值缓存作废。
        self.record_sheet_limit();
        self.viewer = None;
        self.full.clear();
        self.keys.clear();
        self.read_failure = None;
        self.target_changed = false;
        self.unverified = None;
        self.derived.clear();
        self.close_preview();
        self.refresh_readonly_reason();
        self.recompute();
    }

    /// 同一张表翻页或刷新时替换已读取窗口：暂存仍按行 id 挂回，列宽按列名保留。
    /// 选择和完整值查看也按行 id 重新挂回；只有那一行真的不在新窗口里才消失。
    pub fn replace_fetched(&mut self, columns: Vec<GridColumn>, rows: Vec<GridRow>, offset: u64, full_count: Option<i64>, truncated: bool, schema: Option<TableSchema>) {
        self.retain_staged_rows();
        // 换了表：旧表同名列（如 id）的宽度不带过来，新表的列宽只来自估宽和它自己记住的布局。
        let previous = if self.target_changed { Vec::new() } else { std::mem::take(&mut self.columns) };
        self.columns = merge_widths(&previous, columns, &rows);
        self.apply_pending_layout();
        self.source = rows.into_iter().map(Arc::new).collect();
        self.source.shrink_to_fit();
        self.served_filters = std::mem::take(&mut self.reading_filters);
        // 清理已离开当前页且未被暂存引用的大字段完整值缓存，避免翻页后内存持续上涨。
        if !self.full.is_empty() {
            let live_ids: HashSet<&str> = self
                .source
                .iter()
                .chain(self.retained.iter())
                .map(|row| row.id.as_str())
                .collect();
            self.full.retain(|row_id, _| live_ids.contains(row_id.as_str()));
            self.full.shrink_to_fit();
        }
        self.schema = schema;
        self.offset = offset;
        self.full_count = full_count;
        self.truncated = truncated;
        self.scope = RangeScope::Fetched;
        self.read_failure = None;
        self.target_changed = false;
        self.record_sheet_limit();
        self.close_preview();
        self.refresh_readonly_reason();
        self.recompute();
    }

    /// 查询结果进入网格：截断与完整行数由查询页给出，网格据此区分"已读到末尾"
    /// 和"这个结果不能由网格继续"，不再把两者都写成完成。
    pub fn show_query_sheet(&mut self, sql: &str, columns: Vec<String>, rows: Vec<Vec<Option<String>>>, truncated: bool, full_count: Option<i64>) -> u64 {
        self.show_query_sheet_typed(sql, columns, Vec::new(), rows, truncated, full_count)
    }

    pub fn show_query_sheet_typed(
        &mut self,
        sql: &str,
        columns: Vec<String>,
        column_types: Vec<String>,
        rows: Vec<Vec<Option<String>>>,
        truncated: bool,
        full_count: Option<i64>,
    ) -> u64 {
        self.mode = GridMode::Query;
        self.sql = sql.to_owned();
        self.token = self.token.saturating_add(1);
        self.schema = None;
        self.query_located = false;
        // 查询结果默认只读（R17）。结构上像单表 SELECT 的给出“解锁编辑”，由用户点按后再读主键；
        // 联接、聚合等从一开始就说明原因。每个结果页签只看它自己的语句。
        self.readonly_reason = match prove_single_table(&self.target.engine, sql) {
            Ok(_) => "grid.readonly.locked".to_owned(),
            Err(reason) => reason.to_owned(),
        };
        self.columns = columns
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let raw_type = column_types
                    .get(index)
                    .map(|item| item.trim())
                    .filter(|item| !item.is_empty() && *item != "类型未知")
                    .unwrap_or("")
                    .to_owned();
                let mut column = GridColumn {
                    name: name.clone(),
                    type_name: raw_type,
                    nullable: true,
                    primary: false,
                    unique: false,
                    auto: false,
                    width: 140.0,
                    editable: false,
                    ..GridColumn::default()
                };
                let probe = GridColumn {
                    type_name: type_abbr(&column.type_name),
                    ..column.clone()
                };
                column.width = estimate_width(&probe, rows.iter().map(|row| row.get(index).and_then(|value| value.as_deref())));
                column
            })
            .collect();
        self.source = rows
            .into_iter()
            .enumerate()
            .map(|(index, values)| Arc::new(GridRow {
                id: format!("q{index}"),
                values,
                located: false,
                locator: Vec::new(),
                inserted: false,
            }))
            .collect();
        self.full_count = full_count;
        self.truncated = truncated;
        self.offset = 0;
        self.scope = RangeScope::Fetched;
        self.overlays.clear();
        self.batches.clear();
        self.cloned.clear();
        self.pristine.clear();
        self.retained.clear();
        self.failures.clear();
        self.selected = false;
        self.anchor = (0, 0);
        self.focus = (0, 0);
        self.anchor_id.clear();
        self.focus_id.clear();
        self.regions.clear();
        self.minus.clear();
        self.region_drag = None;
        self.scroll = 0;
        self.search.clear();
        self.find_hits.clear();
        self.find_current = None;
        self.find_key = 0;
        self.sort = None;
        self.hidden.clear();
        self.column_order.clear();
        self.frozen = None;
        self.user_widths.clear();
        self.record_sheet_limit();
        self.viewer = None;
        self.full.clear();
        self.keys.clear();
        self.read_failure = None;
        self.target_changed = false;
        self.find_scope = FindScope::Loaded;
        self.unverified = None;
        self.derived = derived_columns(&self.target.engine, sql, &columns);
        self.served_filters.clear();
        // 新的结果集不是上一份结果的行：条件草稿和已应用来源一起清空，
        // 否则旧表达式会被当成这份结果的筛选条件。
        self.reset_filter_state();
        self.close_preview();
        self.recompute();
        self.token
    }

    /// 迟到的表结构只有代次仍是当前结果时才生效。结果出现时就在后台读一次：行据此定位，
    /// 外键导航与完整值读取照常可用，但写入保持锁定；只有用户已经点了“解锁编辑”（正在确认）时才打开编辑。
    /// 返回值表示这次是否真的解锁了。
    pub fn finish_locate(&mut self, token: u64, schema: TableSchema) -> bool {
        if token != self.token || self.mode != GridMode::Query {
            return false;
        }
        let unlock = self.readonly_reason == "grid.readonly.locatePending";
        let proof = match prove_single_table(&self.target.engine, &self.sql) {
            Ok(proof) => proof,
            Err(reason) => {
                self.readonly_reason = reason.to_owned();
                return false;
            }
        };
        if schema.kind != "table" {
            self.readonly_reason = "grid.errors.viewReadonly".to_owned();
            self.schema = Some(schema);
            return false;
        }
        if schema.key.is_empty() {
            self.readonly_reason = "grid.status.unlocated".to_owned();
            self.schema = Some(schema);
            return false;
        }
        let names: Vec<String> = self.columns.iter().map(|column| column.name.clone()).collect();
        // 唯一键是算出来的值时，按它定位会指到别的行：当成没有唯一键。
        if schema.key.iter().any(|key| self.derived.contains(key)) {
            self.readonly_reason = "grid.status.unlocated".to_owned();
            self.schema = Some(schema);
            return false;
        }
        let located = locate_sheet(&schema, &names, self.source.iter().map(|row| &row.values));
        if !self.source.is_empty() && located.iter().all(|row| !row.located) {
            self.readonly_reason = "grid.status.unlocated".to_owned();
            self.rows.clear();
            for (row, item) in self.source.iter_mut().zip(located) {
                let row = Arc::make_mut(row);
                row.located = item.located;
                row.locator = item.locator;
            }
            self.schema = Some(schema);
            self.rows = self.source.clone();
            return false;
        }
        let mut editable = editable_names(&schema, &names, &proof);
        editable.retain(|name| !self.derived.contains(name));
        let missing_key = schema.key.iter().any(|key| !names.iter().any(|name| name == key));
        if missing_key {
            self.readonly_reason = "grid.status.unlocated".to_owned();
            self.schema = Some(schema);
            return false;
        }
        for (index, (column, name)) in self.columns.iter_mut().zip(names.iter()).enumerate() {
            if let Some(origin) = schema.columns.iter().find(|item| item.name == *name) {
                column.type_name = origin.type_name.clone();
                column.nullable = origin.nullable;
                column.primary = origin.primary;
                column.unique = origin.unique;
                column.auto = origin.auto;
                column.default = origin.default.clone();
                column.generated = origin.generated;
                column.choices = origin.choices.clone();
                if !self.user_widths.contains(&column.name) {
                    let estimated = estimate_width(column, self.source.iter().map(|row| row.values.get(index).and_then(|value| value.as_deref())));
                    column.width = column.width.max(estimated);
                }
            }
            column.editable = editable.iter().any(|item| item == name);
        }
        self.rows.clear();
        for (row, item) in self.source.iter_mut().zip(located) {
            let row = Arc::make_mut(row);
            row.located = item.located;
            row.locator = item.locator;
        }
        self.target.table = schema.name.clone();
        if self.target.schema.is_empty() {
            self.target.schema = schema.schema.clone();
        }
        self.schema = Some(schema);
        self.query_located = true;
        self.rows = self.source.clone();
        if unlock {
            self.readonly_reason.clear();
        }
        unlock
    }

    /// 点了“解锁编辑”且唯一键已在后台读到：直接打开编辑，不再读结构。
    pub fn complete_unlock(&mut self) -> bool {
        if self.mode == GridMode::Query && self.query_located && self.readonly_reason == "grid.readonly.locatePending" {
            self.readonly_reason.clear();
            return true;
        }
        false
    }

    /// 正在等唯一键的结果（用户点了“解锁编辑”）。
    pub fn unlock_pending(&self) -> bool {
        self.mode == GridMode::Query && self.readonly_reason == "grid.readonly.locatePending"
    }

    /// 查询结果能否点“解锁编辑”：结构证明已通过、还没开始读主键。连接只读时不能解锁。
    pub fn unlockable(&self) -> bool {
        !self.connection_read_only && self.mode == GridMode::Query && self.readonly_reason == "grid.readonly.locked"
    }

    /// 点了“解锁编辑”：再证明一次这条语句（去注释后）是单表 SELECT。通过后进入“正在确认唯一键”，
    /// 由调用方读结构并交给 finish_locate；不通过则把具体原因留在只读标签旁。
    pub fn begin_unlock(&mut self, live: bool) -> Result<TableProof, &'static str> {
        if self.connection_read_only {
            return Err("grid.readonly.connection");
        }
        if self.mode != GridMode::Query {
            return Err("grid.readonly.notSelect");
        }
        let proof = match prove_single_table(&self.target.engine, &self.sql) {
            Ok(proof) => proof,
            Err(reason) => {
                self.readonly_reason = reason.to_owned();
                return Err(reason);
            }
        };
        if !live {
            // 连接没打开：只说明原因，结果仍可解锁；重新连接后再点一次即可，不必重跑查询。
            return Err("grid.readonly.offline");
        }
        self.readonly_reason = "grid.readonly.locatePending".to_owned();
        Ok(proof)
    }

    /// 解锁时读主键失败：回到“可解锁”，原因由界面另行提示。返回 true 表示确实是在等解锁时失败的。
    pub fn relock(&mut self) -> bool {
        if self.unlock_pending() {
            self.readonly_reason = "grid.readonly.locked".to_owned();
            return true;
        }
        false
    }

    pub fn writable(&self) -> bool {
        !self.connection_read_only && self.readonly_reason.is_empty() && self.schema.as_ref().is_some_and(|schema| schema.kind == "table" && !schema.key.is_empty())
    }

    /// 读这份行列时用的预览上限；查看、复制、编辑、WHERE、导出和外键判断都按它比较。
    pub fn sheet_preview_bytes(&self) -> usize {
        self.sheet_preview_bytes
    }

    /// 当前快照代次；按定位读取的批次带着它，目标或行列一变就作废。
    pub fn sheet_serial(&self) -> u64 {
        self.sheet_serial
    }

    fn record_sheet_limit(&mut self) {
        self.sheet_preview_bytes = self.preview_bytes.max(1);
        self.sheet_serial = self.sheet_serial.saturating_add(1);
    }

    /// 预览上限变了：按旧上限得到的原值缓存和查看面板都不再可信。
    /// 返回 true 表示上限真的变了，调用方应重读行列（不能重读时至少清空派生状态）。
    pub fn set_preview_bytes(&mut self, bytes: usize) -> bool {
        let bytes = bytes.max(1);
        if bytes == self.preview_bytes {
            return false;
        }
        self.preview_bytes = bytes;
        // 迟到的完整值读取带着旧代次回来，这里换代后一律丢弃。
        self.invalidate_previews();
        true
    }

    /// 清空按定位读取的原值缓存并关闭查看面板；代次加一，在路上读取的结果随之作废。
    pub fn invalidate_previews(&mut self) {
        self.full.clear();
        self.viewer = None;
        self.sheet_serial = self.sheet_serial.saturating_add(1);
    }

    /// 只读时给出的具体原因；可写时为空。界面用它解释禁写，而不是只画一个“只读”。
    /// 连接开了只读（R1）时，来源是连接本身，优先于表结构与查询结果的原因。
    pub fn readonly_reason(&self) -> &str {
        if self.connection_read_only {
            "grid.readonly.connection"
        } else {
            &self.readonly_reason
        }
    }

    /// 这条连接在配置库里开了只读：网格不能暂存或提交任何修改。
    pub fn set_connection_read_only(&mut self, value: bool) {
        self.connection_read_only = value;
    }

    pub fn connection_read_only(&self) -> bool {
        self.connection_read_only
    }

    pub fn uncommitted(&self) -> bool {
        !self.overlays.is_empty()
    }

    pub fn failures(&self) -> &[(String, String)] {
        &self.failures
    }

    /// 换到另一张表时清掉旧表的筛选、排序、选择和暂存；同一张表翻页不算换表。
    /// 返回值表示目标是否真的换了：换了以后读取失败才丢弃旧表快照。
    pub fn switch_target(&mut self, target: GridTarget) -> bool {
        let same = self.mode == GridMode::Table
            && self.target.connection_id == target.connection_id
            && self.target.database == target.database
            && self.target.schema == target.schema
            && self.target.table == target.table;
        if !same {
            self.overlays.clear();
            self.overlays.shrink_to_fit();
            self.batches.clear();
            self.cloned.clear();
            self.pristine.clear();
            // 换了表：隐藏、顺序、冻结和调过的列宽属于旧表的列，不带到新表上；新表的已保存布局由调用方另行套用。
            self.hidden.clear();
            self.column_order.clear();
            self.frozen = None;
            self.user_widths.clear();
            self.pending_layout = None;
            self.retained.clear();
            self.retained.shrink_to_fit();
            self.failures.clear();
            self.search.clear();
            self.find_scope = FindScope::Loaded;
            self.reset_filter_state();
            self.read_failure = None;
            self.sort = None;
            self.selected = false;
            // 换了目标：查看面板和按定位读到的原值都不属于新表，代次一并换代。
            self.invalidate_previews();
            self.full.shrink_to_fit();
            self.keys.clear();
            self.anchor_id.clear();
            self.focus_id.clear();
            self.unverified = None;
            self.derived.clear();
            self.close_preview();
        }
        self.target_changed = !same;
        self.target = target;
        !same
    }

    /// 当前快照是否属于另一个还没读到的目标；读取失败时用它决定丢弃还是保留。
    pub fn stale_target(&self) -> bool {
        self.target_changed
    }

    pub fn read_failure(&self) -> Option<&str> {
        self.read_failure.as_deref()
    }

    pub fn clear_read_failure(&mut self) {
        self.read_failure = None;
    }

    /// 同目标的刷新、追加、排序、筛选或翻页失败：只记原因，行列、条件、选择、滚动和暂存都保留。
    pub fn keep_after_failure(&mut self, message: &str) {
        self.read_failure = Some(message.to_owned());
    }

    /// 表模式下只读原因由结构决定：视图、无唯一键或不可写都由这里统一给出。
    fn refresh_readonly_reason(&mut self) {
        if self.mode == GridMode::Query {
            return;
        }
        self.readonly_reason = match &self.schema {
            Some(schema) if schema.kind != "table" => "grid.errors.viewReadonly".to_owned(),
            Some(schema) if schema.key.is_empty() => "grid.status.unlocated".to_owned(),
            _ => String::new(),
        };
    }

    pub fn set_viewport(&mut self, rows: usize) {
        self.viewport = rows.max(1);
        self.clamp_scroll();
    }

    pub fn scroll_to(&mut self, row: usize) {
        self.scroll = row;
        self.clamp_scroll();
    }

    pub fn visible_bounds(&self) -> (usize, usize) {
        let count = self.rows.len();
        if count == 0 {
            return (0, 0);
        }
        let start = self.scroll.min(count - 1);
        let end = (start + self.viewport).min(count);
        (start, end)
    }

    pub fn rendered_len(&self) -> usize {
        let (start, end) = self.visible_bounds();
        end.saturating_sub(start)
    }

    pub fn loaded_len(&self) -> usize {
        self.rows.len()
    }

    pub fn full_count(&self) -> Option<i64> {
        self.full_count
    }

    pub fn scope(&self) -> RangeScope {
        self.scope
    }

    /// 行数摘要：完整行数已知时写“起–止 / 总数 行”（读完时只写总数），未知时只写已读行数。
    pub fn range_text(&self) -> String {
        let loaded = self.rows.len();
        let unit = i18n::text(self.locale, "ui.grid.rows");
        let first = self.offset + 1;
        let last = self.offset + loaded as u64;
        match self.full_count {
            Some(count) if self.offset == 0 && loaded as i64 >= count => format!("{} {unit}", group_digits(count)),
            Some(count) if loaded == 0 => format!("0 / {} {unit}", group_digits(count)),
            Some(count) => format!("{}–{} / {} {unit}", group_digits(first as i64), group_digits(last as i64), group_digits(count)),
            None if (self.offset > 0 || (self.mode == GridMode::Table && self.truncated)) && loaded > 0 => {
                format!("{}–{} {unit}", group_digits(first as i64), group_digits(last as i64))
            }
            None => format!("{} {unit}", group_digits(loaded as i64)),
        }
    }

    pub fn find_text(&self) -> &str {
        &self.search
    }

    pub fn find_scope(&self) -> FindScope {
        self.find_scope
    }

    /// 查找（R4）：已读取范围内不再筛掉行，只算出命中的格子供高亮与“i / n”导航；
    /// 关键字一变，当前命中回到第一处。服务器范围是整表筛选，行由服务器筛过，调用方随后重读。
    pub fn set_search(&mut self, text: &str) {
        let changed = self.search != text;
        self.search = text.to_owned();
        if self.find_scope == FindScope::Server {
            self.recompute();
        } else {
            self.refresh_find();
        }
        if changed {
            self.find_current = (!self.find_hits.is_empty()).then_some(0);
        }
    }

    /// 命中输入的指纹：关键字、行视图、暂存值、可见列与已读到的原值。
    fn find_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.search.hash(&mut hasher);
        self.view_serial.hash(&mut hasher);
        self.sheet_serial.hash(&mut hasher);
        self.rows.len().hash(&mut hasher);
        self.visible_columns().hash(&mut hasher);
        self.full.values().map(HashMap::len).sum::<usize>().hash(&mut hasher);
        self.pristine.len().hash(&mut hasher);
        for overlay in &self.overlays {
            overlay.row_id.hash(&mut hasher);
            overlay.column_name.hash(&mut hasher);
            overlay.value.hash(&mut hasher);
            overlay.kind.hash(&mut hasher);
        }
        hasher.finish()
    }

    /// 数据或暂存变了才重算命中；界面每次同步表格时调用，没有变化时只算一个指纹。
    pub fn sync_find(&mut self) {
        if self.find_fingerprint() != self.find_key {
            self.refresh_find();
        }
    }

    /// 重算命中：逐行、按可见列顺序比较格子里显示的文字（暂存的新值优先于原值；NULL、默认/自动生成占位与二进制不算）。
    /// 当前命中尽量停在原来那一格；那一格不再命中时保留同一序号（越界则退到末尾）。
    pub fn refresh_find(&mut self) {
        let previous = self.find_current.and_then(|index| self.find_hits.get(index)).map(|hit| (hit.row_id.clone(), hit.column));
        let previous_index = self.find_current;
        self.find_hits.clear();
        let needle = self.search.trim().to_lowercase();
        if !needle.is_empty() {
            let columns = self.visible_columns();
            for row in 0..self.rows.len() {
                for &column in &columns {
                    let shown = self.show_cell_raw(row, column, false);
                    if matches!(shown.kind, CellKind::Text | CellKind::Large) && shown.label.to_lowercase().contains(&needle) {
                        self.find_hits.push(FindHit { row_id: self.rows[row].id.clone(), row, column });
                    }
                }
            }
        }
        self.find_current = match previous {
            _ if self.find_hits.is_empty() => None,
            Some((row_id, column)) => self
                .find_hits
                .iter()
                .position(|hit| hit.row_id == row_id && hit.column == column)
                .or_else(|| previous_index.map(|index| index.min(self.find_hits.len() - 1))),
            None => None,
        };
        self.find_key = self.find_fingerprint();
    }

    /// 命中的格子（显示行、逻辑列）。
    pub fn find_hit_cells(&self) -> Vec<(usize, usize)> {
        self.find_hits.iter().map(|hit| (hit.row, hit.column)).collect()
    }

    /// 当前命中的格子。
    pub fn find_current_cell(&self) -> Option<(usize, usize)> {
        self.find_current.and_then(|index| self.find_hits.get(index)).map(|hit| (hit.row, hit.column))
    }

    /// 查找栏上的“i / n”：当前是第几处（从 1 起，未定位时为 None）与命中总数。
    pub fn find_status(&self) -> (Option<usize>, usize) {
        (self.find_current.map(|index| index + 1), self.find_hits.len())
    }

    /// 下一处 / 上一处（首尾相接），返回要跳到的格子；没有命中时为 None。
    pub fn find_step(&mut self, forward: bool) -> Option<(usize, usize)> {
        let count = self.find_hits.len();
        if count == 0 {
            self.find_current = None;
            return None;
        }
        let next = match (self.find_current, forward) {
            (None, true) => 0,
            (None, false) => count - 1,
            (Some(index), true) => (index + 1) % count,
            (Some(index), false) => (index + count - 1) % count,
        };
        self.find_current = Some(next);
        self.find_current_cell()
    }

    /// 目标连接是否仍可用：只有它为真时整表筛选才可能重新读表。
    pub fn target_live(&self) -> bool {
        self.target_live
    }

    /// 连接已打开、失联或关闭会随时变化；界面每次操作和每帧都把真实状态同步进来。
    pub fn set_target_live(&mut self, live: bool) {
        self.target_live = live;
    }

    /// 服务器范围筛选要求这个网格能重新读取某张表才能成立。
    /// 查询结果已由语句返回、没有目标表、目标连接已关闭或失联，都不该给出一个点了却不发请求的开关。
    pub fn find_scope_block(&self) -> Option<&'static str> {
        if self.mode == GridMode::Query {
            return Some("grid.find.scopeQueryOnly");
        }
        if self.target.connection_id.is_empty() || self.target.table.is_empty() {
            return Some("grid.find.scopeNoTable");
        }
        // 表目标还在，但连接不能重新读取：切到服务器范围只会让关键字静默失效。
        if !self.target_live {
            return Some("grid.find.scopeOffline");
        }
        None
    }

    /// 整表筛选生效期间连接丢失：退回已读取行，关键字继续在本地筛；返回是否真的退回了。
    pub fn demote_server_find_scope(&mut self) -> bool {
        if self.find_scope != FindScope::Server || self.find_scope_block().is_none() {
            return false;
        }
        self.find_scope = FindScope::Loaded;
        self.recompute();
        true
    }

    /// 切到服务器范围表示"在整表里筛选"，调用方需要重新读取；切回来同样重读。
    /// 不可用时返回原因，范围保持原样，关键字仍只在已读取行里生效。
    pub fn set_find_scope(&mut self, scope: FindScope) -> Result<(), &'static str> {
        if self.find_scope == scope {
            return Ok(());
        }
        if scope == FindScope::Server {
            if let Some(reason) = self.find_scope_block() {
                return Err(reason);
            }
        }
        self.find_scope = scope;
        self.recompute();
        Ok(())
    }

    /// 只有服务器范围的非空关键字才作为整表条件下发。
    pub fn server_search(&self) -> Option<String> {
        (self.find_scope == FindScope::Server && !self.search.trim().is_empty()).then(|| self.search.clone())
    }

    pub fn filters(&self) -> &[FilterDraft] {
        &self.filters
    }

    pub fn filter_error(&self) -> Option<&str> {
        self.filter_error.as_deref()
    }

    /// 模式切换被降级时的说明；它不改变任何条件，只是解释"为什么没切过去"。
    pub fn filter_hint(&self) -> Option<&str> {
        self.filter_hint.as_deref()
    }

    pub fn filter_mode(&self) -> FilterMode {
        self.filter_mode
    }

    /// 直接 SQL 条件的草稿文本。
    pub fn filter_sql(&self) -> &str {
        &self.filter_sql
    }

    /// 当前驱动读取的来源；导出与计数按它取条件。
    pub fn applied_source(&self) -> FilterSource {
        self.applied
    }

    /// 已应用的直接表达式；来源是可视化时为空。
    pub fn applied_expression(&self) -> Option<String> {
        match self.applied {
            FilterSource::Visual => None,
            FilterSource::Sql => {
                let text = self.applied_sql.trim();
                (!text.is_empty()).then(|| text.to_owned())
            }
        }
    }

    /// 已应用的表达式原文（可能是空串）：界面用它显示 SQL 草稿的已应用版本。
    pub fn applied_sql(&self) -> &str {
        &self.applied_sql
    }

    /// 唯一已应用条件：只有一份来源，结构化条件与直接表达式不会同时出现。
    /// 分页请求、计数和全表导出都取这一份，不能各自再算一套；这里不含 pending，
    /// 因为读取还没回来时屏幕上的行仍是上一次已应用条件的结果。
    pub fn applied_condition(&self) -> Result<(Vec<crate::grid::commands::FilterArg>, Option<String>), String> {
        match self.applied {
            FilterSource::Visual => Ok((self.filter_args()?, None)),
            FilterSource::Sql => {
                let text = self.applied_sql.trim().to_owned();
                Ok((Vec::new(), (!text.is_empty()).then_some(text)))
            }
        }
    }

    /// 直连 SQL 筛选在哪些情形下不可用：查询结果没有可重读的表，网格不会重跑原语句。
    pub fn sql_block(&self) -> Option<&'static str> {
        if self.mode == GridMode::Query {
            return Some("grid.filter.sqlQueryOnly");
        }
        if self.target.connection_id.is_empty() || self.target.table.is_empty() {
            return Some("grid.filter.sqlNoTable");
        }
        if !self.target_live {
            return Some("grid.filter.sqlOffline");
        }
        None
    }

    fn engine_name(&self) -> String {
        match &self.schema {
            Some(schema) => schema.engine.as_str().to_owned(),
            None => self.target.engine.clone(),
        }
    }

    /// 走闸门后的表达式：空白表示无条件，被拒绝时给出可直接显示的当前语言原因。
    pub fn gated_sql(&self) -> Result<Option<String>, String> {
        crate::grid::gate_filter_expression(&self.engine_name(), &self.filter_sql)
            .map_err(|refusal| refusal.message(self.locale))
    }

    /// 只有本界面生成且没被改过的 SQL（或空表达式）才允许回到可视化。
    pub fn sql_mappable(&self) -> bool {
        let draft = self.filter_sql.trim();
        draft.is_empty() || draft == self.generated_sql.trim()
    }

    /// 逐字更新 SQL 草稿：只改文本，不读取、不应用。
    pub fn set_filter_sql(&mut self, text: &str) -> bool {
        if self.filter_sql == text {
            return false;
        }
        self.filter_sql = text.to_owned();
        self.filter_error = None;
        true
    }

    /// 切换筛选形态：可视化 → SQL 用现有 compile_where 生成可审阅表达式；
    /// SQL → 可视化只接受未改过的生成结果，否则保留 SQL 并说明原因。
    pub fn switch_filter_mode(&mut self, mode: FilterMode) -> Result<(), String> {
        if self.filter_mode == mode {
            return Ok(());
        }
        match mode {
            FilterMode::Sql => {
                if let Some(reason) = self.sql_block() {
                    let text = i18n::text(self.locale, reason);
                    self.filter_hint = Some(text.clone());
                    return Err(text);
                }
                let generated = self.generate_sql()?;
                // 已经有用户手写的表达式时保留它：切换形态不丢内容。
                let draft = self.filter_sql.trim();
                if draft.is_empty() || draft == self.generated_sql.trim() {
                    self.filter_sql = generated.clone();
                }
                self.generated_sql = generated;
                self.filter_mode = FilterMode::Sql;
                self.filter_hint = None;
                self.filter_error = None;
                Ok(())
            }
            FilterMode::Visual => {
                if !self.sql_mappable() {
                    let text = i18n::text(self.locale, "grid.filter.sqlUnmapped");
                    self.filter_hint = Some(text.clone());
                    return Err(text);
                }
                // 生成结果与已应用表达式一致时，来源等价地回到可视化条件。
                if self.applied == FilterSource::Sql && self.applied_sql.trim() == self.filter_sql.trim() {
                    self.applied = FilterSource::Visual;
                    // 数据库执行的就是由这些条件生成的表达式。
                    if !self.applied_sql.trim().is_empty() {
                        self.served_filters = self.applied_filters.clone();
                    }
                }
                self.filter_mode = FilterMode::Visual;
                self.filter_hint = None;
                self.filter_error = None;
                Ok(())
            }
        }
    }

    /// 当前已应用的可视化条件编译成 SQL 表达式；没有条件时是空串。
    fn generate_sql(&self) -> Result<String, String> {
        let filters = self.filter_args()?;
        let Some(schema) = self.schema.as_ref() else {
            return Err(i18n::text(self.locale, "grid.filter.sqlNoSchema"));
        };
        let compiled = filters.into_iter().map(|arg| crate::grid::Filter {
            column: arg.column,
            op: op_of(&arg.op),
            value: arg.value,
            second: arg.second,
            values: arg.values,
        }).collect::<Vec<_>>();
        crate::grid::compile_where(schema, &compiled)
    }

    /// 这一列适用的条件：数字/日期给范围，文本给包含，二进制只留相等与 NULL。
    pub fn filter_ops_for(&self, column: &str) -> Vec<&'static str> {
        let family = self.columns.iter().find(|item| item.name == column).map(|item| value_family(&item.type_name)).unwrap_or(ValueFamily::Unknown);
        match family {
            ValueFamily::Integer | ValueFamily::Decimal | ValueFamily::Float | ValueFamily::Date | ValueFamily::Time | ValueFamily::Datetime => {
                vec!["eq", "ne", "gt", "lt", "between", "in", "null", "notnull"]
            }
            ValueFamily::Text => vec!["eq", "ne", "contains", "starts", "in", "null", "notnull", "empty"],
            _ => vec!["eq", "ne", "null", "notnull"],
        }
    }

    pub fn op_label(&self, op: &str) -> String {
        i18n::text(self.locale, &format!("grid.op.{op}"))
    }

    fn filter_values(draft: &FilterDraft) -> Vec<String> {
        draft.values.split([',', '\n']).map(str::trim).filter(|item| !item.is_empty()).map(str::to_owned).collect()
    }

    /// 一条草稿的规范形态：None 表示不完整（没选列或缺值），不进查询也不算"未应用"；
    /// Err 是非法条件；Ok 是去掉了与运算符无关的输入后的条件，用来和已应用的条件比较。
    fn normalize_draft(&self, draft: &FilterDraft) -> Option<Result<FilterDraft, String>> {
        if draft.column.trim().is_empty() {
            return None;
        }
        let op = draft.op.as_str();
        if !FILTER_OPS.contains(&op) {
            return Some(Err(i18n::text(self.locale, "grid.filter.unknownOp")));
        }
        let mut normal = FilterDraft { column: draft.column.clone(), op: op.to_owned(), ..FilterDraft::default() };
        match op {
            "null" | "notnull" | "empty" => {}
            "between" => {
                if draft.value.trim().is_empty() || draft.second.trim().is_empty() {
                    return None;
                }
                normal.value = draft.value.clone();
                normal.second = draft.second.clone();
            }
            "in" => {
                let values = Self::filter_values(draft);
                if values.is_empty() {
                    return None;
                }
                normal.values = values.join(",");
            }
            _ => {
                if draft.value.trim().is_empty() {
                    return None;
                }
                normal.value = draft.value.clone();
            }
        }
        Some(Ok(normal))
    }

    /// 当前草稿里会参与查询的条件（规范化后）；不完整的跳过，非法的给出原因。
    fn effective_filters(&self) -> Result<Vec<FilterDraft>, String> {
        let mut out = Vec::with_capacity(self.filters.len());
        for draft in &self.filters {
            match self.normalize_draft(draft) {
                Some(Ok(normal)) => out.push(normal),
                Some(Err(error)) => return Err(error),
                None => {}
            }
        }
        Ok(out)
    }

    /// 因为不完整而不参与查询的条件数。
    pub fn incomplete_filters(&self) -> usize {
        self.filters.iter().filter(|draft| self.normalize_draft(draft).is_none()).count()
    }

    /// 已应用的可视化条件。
    pub fn applied_filters(&self) -> &[FilterDraft] {
        &self.applied_filters
    }

    /// 第 `index` 条草稿就是这条已应用的条件。
    pub fn draft_matches(&self, index: usize, applied: &FilterDraft) -> bool {
        self.filters.get(index).is_some_and(|draft| matches!(self.normalize_draft(draft), Some(Ok(normal)) if normal == *applied))
    }

    /// 一条条件写成一句话：列、运算、值。
    pub fn condition_text(&self, draft: &FilterDraft) -> String {
        let value = match draft.op.as_str() {
            "null" | "notnull" | "empty" => String::new(),
            "between" => format!(" {} ~ {}", draft.value, draft.second),
            "in" => format!(" {}", draft.values),
            _ => format!(" {}", draft.value),
        };
        format!("{} {}{value}", draft.column, self.op_label(&draft.op))
    }

    /// 已应用的可视化条件数（记录面板、状态文字用）。
    pub fn applied_filter_count(&self) -> usize {
        self.applied_filters.len()
    }

    /// 这一条草稿改过而还没应用：完整、且已应用条件里找不到与它相同的一份。不完整的条件不算。
    /// 同一条件重复出现时按出现次数配对，第二份相同条件也会被标出来。
    pub fn filter_draft_unapplied(&self, index: usize) -> bool {
        let Some(draft) = self.filters.get(index) else {
            return false;
        };
        match self.normalize_draft(draft) {
            None => false,
            Some(Err(_)) => true,
            Some(Ok(normal)) => {
                let seen = self.filters[..=index].iter().filter(|item| matches!(self.normalize_draft(item), Some(Ok(ref other)) if *other == normal)).count();
                self.applied_filters.iter().filter(|item| **item == normal).count() < seen
            }
        }
    }

    /// 按列替换一条条件并立即应用；保持既有"设了就生效"的用法（按值筛选、快速筛选）。
    /// "添加条件"不走这里：它总是追加一条新的空条件。
    pub fn set_filter(&mut self, column: &str, op: &str, value: &str) {
        self.set_filter_full(column, op, value, "", "");
    }

    pub fn set_filter_full(&mut self, column: &str, op: &str, value: &str, second: &str, values: &str) {
        let draft = FilterDraft {
            column: column.to_owned(),
            op: op.to_owned(),
            value: value.to_owned(),
            second: second.to_owned(),
            values: values.to_owned(),
        };
        // 结构化条件被使用时，编辑形态回到可视化一侧。
        self.filter_mode = FilterMode::Visual;
        // 可视化条件立即生效，取代还在等读取的直接表达式；否则这次读取仍会带着那条表达式。
        if self.pending_filter.as_ref().is_some_and(|pending| pending.mode == FilterMode::Sql) {
            self.pending_filter = None;
        }
        // 先按替换前的草稿配对，被替换那一格原来生效的条件（包括它改过而没应用时藏着的旧条件）才能一起换掉。
        let mut paired = self.pair_applied();
        let slot = match self.filters.iter().position(|item| item.column == column) {
            Some(index) => {
                self.filters[index] = draft.clone();
                index
            }
            None => {
                self.filters.push(draft);
                paired.push(None);
                self.filters.len() - 1
            }
        };
        // 只有这一格立即生效；不完整或非法的条件不进查询。其他草稿保持各自原来的生效状态。
        paired[slot] = match self.normalize_draft(&self.filters[slot]) {
            Some(Ok(normal)) => Some(normal),
            _ => None,
        };
        self.applied_filters = paired.into_iter().flatten().collect();
        self.applied = FilterSource::Visual;
        self.filter_error = None;
        self.recompute();
    }

    /// 把当前生效的可视化条件按草稿顺序配给草稿：每条草稿规范化后与一份相同的生效条件配对，
    /// 同一条件出现多次时按出现次数依次配（与 filter_draft_unapplied 的判定一致）。
    /// 生效条件取还在等读取的可视化 pending（它就是马上要落地的那份），否则取已应用的可视化来源；
    /// pending 被吸收进来后清掉，调用方随后的读取带上合并后的结果。
    /// 没有配上任何草稿的生效条件（草稿改过而没应用时藏着的旧条件）被丢弃：
    /// 立即生效的操作之后，结果只由屏幕上可见、且没有标为未应用的条件决定。
    fn pair_applied(&mut self) -> Vec<Option<FilterDraft>> {
        let pending_visual = self.pending_filter.as_ref().is_some_and(|pending| pending.mode == FilterMode::Visual);
        let mut remaining = if pending_visual {
            self.pending_filter.take().map(|pending| pending.drafts).unwrap_or_default()
        } else if self.applied == FilterSource::Visual {
            std::mem::take(&mut self.applied_filters)
        } else {
            Vec::new()
        };
        self.filters
            .iter()
            .map(|draft| match self.normalize_draft(draft) {
                Some(Ok(normal)) => remaining.iter().position(|item| *item == normal).map(|at| remaining.remove(at)),
                _ => None,
            })
            .collect()
    }

    /// 两组条件是否等价：按多重集合比较，与顺序无关（条件之间是 AND）。
    fn same_conditions(left: &[FilterDraft], right: &[FilterDraft]) -> bool {
        if left.len() != right.len() {
            return false;
        }
        let mut rest = right.to_vec();
        left.iter().all(|item| match rest.iter().position(|other| other == item) {
            Some(at) => {
                rest.remove(at);
                true
            }
            None => false,
        })
    }

    /// 追加一条新的空条件（R3）：同一列可以有多条，已有条件不受影响；
    /// 它在填好值之前不完整，不参与查询，也不算"未应用"。
    pub fn add_filter(&mut self, column: &str) -> usize {
        self.filter_mode = FilterMode::Visual;
        let op = self.filter_ops_for(column).first().copied().unwrap_or("eq").to_owned();
        self.filters.push(FilterDraft { column: column.to_owned(), op, ..FilterDraft::default() });
        self.filters.len() - 1
    }

    pub fn set_filter_column(&mut self, index: usize, column: &str) -> bool {
        self.filter_mode = FilterMode::Visual;
        let ops = self.filter_ops_for(column);
        let Some(draft) = self.filters.get_mut(index) else {
            return false;
        };
        draft.column = column.to_owned();
        if !ops.iter().any(|op| *op == draft.op) {
            draft.op = ops.first().copied().unwrap_or("eq").to_owned();
            draft.second.clear();
            draft.values.clear();
        }
        true
    }

    pub fn set_filter_op(&mut self, index: usize, op: &str) -> bool {
        self.filter_mode = FilterMode::Visual;
        let Some(column) = self.filters.get(index).map(|item| item.column.clone()) else {
            return false;
        };
        if !self.filter_ops_for(&column).contains(&op) {
            return false;
        }
        let Some(draft) = self.filters.get_mut(index) else {
            return false;
        };
        draft.op = op.to_owned();
        if op != "between" {
            draft.second.clear();
        }
        if op != "in" {
            draft.values.clear();
        }
        true
    }

    /// 循环到这一列的下一个适用条件，返回新条件。
    pub fn cycle_filter_op(&mut self, index: usize) -> Option<&'static str> {
        let column = self.filters.get(index)?.column.clone();
        let ops = self.filter_ops_for(&column);
        if ops.is_empty() {
            return None;
        }
        let current = self.filters.get(index)?.op.clone();
        let position = ops.iter().position(|op| *op == current).unwrap_or(usize::MAX);
        let next = ops[position.wrapping_add(1) % ops.len()];
        self.set_filter_op(index, next).then_some(next)
    }

    pub fn update_filter(&mut self, index: usize, op: &str, value: &str, second: &str, values: &str) -> bool {
        self.filter_mode = FilterMode::Visual;
        let Some(draft) = self.filters.get_mut(index) else {
            return false;
        };
        draft.op = op.to_owned();
        draft.value = value.to_owned();
        draft.second = second.to_owned();
        draft.values = values.to_owned();
        true
    }

    /// 编辑输入框的逐字更新：只改草稿文本，不应用、不发查询。
    pub fn update_filter_value(&mut self, index: usize, slot: usize, value: &str) -> bool {
        self.filter_mode = FilterMode::Visual;
        let Some(draft) = self.filters.get_mut(index) else {
            return false;
        };
        match slot {
            0 => draft.value = value.to_owned(),
            1 => draft.second = value.to_owned(),
            _ => draft.values = value.to_owned(),
        }
        true
    }

    /// 界面上的取值输入：按当前条件决定这是值、上界还是集合。
    pub fn update_filter_text(&mut self, index: usize, first: bool, text: &str) -> bool {
        self.filter_mode = FilterMode::Visual;
        let Some(draft) = self.filters.get_mut(index) else {
            return false;
        };
        if first {
            if draft.op == "in" {
                draft.values = text.to_owned();
            } else {
                draft.value = text.to_owned();
            }
        } else {
            draft.second = text.to_owned();
        }
        true
    }

    pub fn remove_filter(&mut self, index: usize) -> bool {
        if index >= self.filters.len() {
            return false;
        }
        self.filter_mode = FilterMode::Visual;
        // 删掉的是哪一格就去掉那一格配到的生效条件，不会误删另一条相同条件的生效份。
        // 生效的是直接表达式时它不受影响，只删草稿。
        let visual = self.applied == FilterSource::Visual
            || self.pending_filter.as_ref().is_some_and(|pending| pending.mode == FilterMode::Visual);
        let mut paired = self.pair_applied();
        self.filters.remove(index);
        paired.remove(index);
        if visual {
            self.applied_filters = paired.into_iter().flatten().collect();
            self.applied = FilterSource::Visual;
        }
        self.filter_error = None;
        self.recompute();
        true
    }

    /// 全清筛选：可视化条件与直接表达式清掉，来源显式回到无条件。查找文本保留（R4）；
    /// 整表筛选（服务器范围的关键字）也是筛选，退回已读取范围，关键字继续用来高亮。
    pub fn clear_filters(&mut self) {
        self.reset_filter_state();
        self.find_scope = FindScope::Loaded;
        self.recompute();
    }

    /// 只清条件状态，不动行、也不重算：换结果集时用。
    fn reset_filter_state(&mut self) {
        self.filters.clear();
        self.applied_filters.clear();
        self.filter_sql.clear();
        self.generated_sql.clear();
        self.filter_mode = FilterMode::Visual;
        self.applied = FilterSource::Visual;
        self.applied_sql.clear();
        self.pending_filter = None;
        self.filter_error = None;
        self.filter_hint = None;
    }

    /// 当前的条件、页和当前格。
    pub fn read_view(&self) -> ReadView {
        let spot = self.focus_cell().and_then(|(row, column)| Some((self.rows.get(row)?.id.clone(), self.columns.get(column)?.name.clone())));
        ReadView {
            filters: self.filters.clone(),
            applied_filters: self.applied_filters.clone(),
            filter_mode: self.filter_mode,
            filter_sql: self.filter_sql.clone(),
            generated_sql: self.generated_sql.clone(),
            applied: self.applied,
            applied_sql: self.applied_sql.clone(),
            find_scope: self.find_scope,
            offset: self.offset,
            spot,
        }
    }

    /// 放回记下的条件和页；行由调用方重读，读回来再用 `select_spot` 停到原来那一格。
    pub fn adopt_read_view(&mut self, view: &ReadView) {
        self.reset_filter_state();
        self.filters = view.filters.clone();
        self.applied_filters = view.applied_filters.clone();
        self.filter_mode = view.filter_mode;
        self.filter_sql = view.filter_sql.clone();
        self.generated_sql = view.generated_sql.clone();
        self.applied = view.applied;
        self.applied_sql = view.applied_sql.clone();
        self.find_scope = view.find_scope;
        self.offset = view.offset;
        self.recompute();
    }

    /// 停到记下的那一格；那一行已经不在这一页时不动。
    pub fn select_spot(&mut self, view: &ReadView) -> bool {
        let Some((row_id, column)) = &view.spot else { return false };
        let (Some(row), Some(column)) = (self.row_index(row_id), self.columns.iter().position(|item| item.name == *column)) else {
            return false;
        };
        self.select(row, column, false);
        true
    }

    /// 只看引用键指向的记录：原来的条件全部换掉，直接算已应用，读取失败后重试的仍是这组条件。
    pub fn restrict_to_key(&mut self, keys: &[(String, String)]) {
        self.reset_filter_state();
        self.find_scope = FindScope::Loaded;
        self.offset = 0;
        self.filters = keys.iter().map(|(column, value)| key_filter(column, value)).collect();
        self.applied_filters = self.effective_filters().unwrap_or_default();
        self.recompute();
    }

    /// 条件仍然是这组引用键，用户没有再改过。
    pub fn restricted_to(&self, keys: &[(String, String)]) -> bool {
        self.applied == FilterSource::Visual && self.filters.len() == keys.len() && self.filters.iter().zip(keys).all(|(draft, (column, value))| *draft == key_filter(column, value))
    }

    fn compile_draft(&self, draft: &FilterDraft) -> Result<crate::grid::commands::FilterArg, String> {
        let op = draft.op.as_str();
        if !FILTER_OPS.contains(&op) {
            return Err(i18n::text(self.locale, "grid.filter.unknownOp"));
        }
        let mut value = None;
        let mut second = None;
        let mut values = Vec::new();
        match op {
            "null" | "notnull" | "empty" => {}
            "between" => {
                if draft.value.trim().is_empty() || draft.second.trim().is_empty() {
                    return Err(i18n::text(self.locale, "grid.filter.needRange"));
                }
                value = Some(draft.value.clone());
                second = Some(draft.second.clone());
            }
            "in" => {
                values = Self::filter_values(draft);
                if values.is_empty() {
                    return Err(i18n::text(self.locale, "grid.filter.needList"));
                }
            }
            _ => {
                if draft.value.trim().is_empty() {
                    return Err(i18n::text(self.locale, "grid.filter.needValue"));
                }
                value = Some(draft.value.clone());
            }
        }
        Ok(crate::grid::commands::FilterArg { column: draft.column.clone(), op: op.to_owned(), value, second, values })
    }

    /// 已应用条件的请求参数；还在编辑的草稿不进请求。
    pub fn filter_args(&self) -> Result<Vec<crate::grid::commands::FilterArg>, String> {
        self.applied_filters.iter().map(|draft| self.compile_draft(draft)).collect()
    }

    /// 校验全部条件（含正在编辑的），非法时给出原因；不完整的条件被跳过，不算错误。
    pub fn validate_filters(&self) -> Result<(), String> {
        self.effective_filters().map(|_| ())
    }

    /// 校验当前形态的全部条件；SQL 形态走表达式闸门。
    pub fn validate_conditions(&self) -> Result<(), String> {
        match self.filter_mode {
            FilterMode::Visual => self.validate_filters(),
            FilterMode::Sql => self.gated_sql().map(|_| ()),
        }
    }

    /// 应用当前形态的全部条件。非法输入只记录原因：不发查询，已有结果、草稿和
    /// 上一次已应用来源都保留。
    ///
    /// 还要重新读取时（表目标在线）只登记 pending，等这次读取成功才提交；
    /// 不会发起读取时（查询结果、表目标离线）立即提交，本地筛选照旧生效：
    /// 查询结果没有可重读的表，条件不能挂在一次永远不会发生的读取上。
    pub fn apply_filters(&mut self, awaits_read: bool) -> Result<(), String> {
        if let Err(error) = self.validate_conditions() {
            self.filter_error = Some(error.clone());
            return Err(error);
        }
        // 直接表达式只有数据库能算：这次不会重读时宁可拒绝，也不假装筛过。
        // 原因按现场取：查询结果没有可重读的表，不能把它说成"连接已关闭"。
        if self.filter_mode == FilterMode::Sql && !awaits_read {
            let text = i18n::text(self.locale, self.sql_block().unwrap_or("grid.filter.sqlOffline"));
            self.filter_error = Some(text.clone());
            return Err(text);
        }
        self.filter_error = None;
        self.filter_hint = None;
        let drafts = if self.filter_mode == FilterMode::Visual { self.effective_filters()? } else { Vec::new() };
        // 不完整的条件没进查询：说一声，免得以为它也生效了。
        let skipped = if self.filter_mode == FilterMode::Visual { self.incomplete_filters() } else { 0 };
        if skipped > 0 {
            self.filter_hint = Some(i18n::fill(&i18n::text(self.locale, "grid.filter.incompleteIgnored"), &[("count", &skipped.to_string())]));
        }
        self.pending_filter = Some(PendingCondition {
            mode: self.filter_mode,
            drafts,
            expression: self.filter_sql.trim().to_owned(),
        });
        if !awaits_read {
            self.commit_applied_filter();
        }
        self.recompute();
        Ok(())
    }

    /// 这次读取成功了：把 pending 换成已应用来源。
    pub fn commit_applied_filter(&mut self) {
        let Some(pending) = self.pending_filter.take() else {
            return;
        };
        match pending.mode {
            FilterMode::Visual => {
                self.applied_filters = pending.drafts;
                self.applied = FilterSource::Visual;
            }
            FilterMode::Sql => {
                // 等这次读取时已经换回可视化、而且两者等价：来源同样回到可视化条件。
                let same = self.filter_mode == FilterMode::Visual && self.is_generated(&pending.expression);
                self.applied = if same { FilterSource::Visual } else { FilterSource::Sql };
                self.applied_sql = pending.expression;
            }
        }
        self.filter_error = None;
    }

    /// 这次读取失败了：丢掉 pending，草稿、上一次已应用来源和旧结果都不动。
    pub fn discard_pending_filter(&mut self) {
        self.pending_filter = None;
    }

    /// 有没有等这次读取落地的条件。
    pub fn has_pending_filter(&self) -> bool {
        self.pending_filter.is_some()
    }

    pub fn sort_state(&self) -> Option<(&str, bool)> {
        self.sort.as_ref().map(|(column, descending)| (column.as_str(), *descending))
    }

    /// 还有正在编辑、尚未应用的筛选条件：界面据此标出"未应用"，避免把旧结果当成新条件的结果。
    /// 可视化条件按规范化后的结果与已应用的条件比较：改了又改回原值不算，不完整的条件不算。
    pub fn unapplied_filters(&self) -> bool {
        if self.pending_filter.is_some() {
            return true;
        }
        match self.filter_mode {
            FilterMode::Visual => match self.effective_filters() {
                Ok(effective) => !Self::same_conditions(&effective, &self.applied_filters),
                Err(_) => true,
            },
            FilterMode::Sql => self.applied != FilterSource::Sql || self.applied_sql != self.filter_sql.trim(),
        }
    }

    /// 排序列在数据列里的下标；表头用它标出方向，和焦点无关。
    pub fn sort_index(&self) -> Option<(usize, bool)> {
        let (column, descending) = self.sort.as_ref()?;
        self.columns.iter().position(|item| item.name == *column).map(|index| (index, *descending))
    }

    /// 当前排序列与方向的文字；没有排序时为空。它不依赖焦点，状态栏因此始终可读。
    pub fn sort_text(&self) -> Option<String> {
        let (column, descending) = self.sort.as_ref()?;
        let arrow = if *descending { "↓" } else { "↑" };
        Some(i18n::fill(&i18n::text(self.locale, "grid.state.sorted"), &[("column", column), ("arrow", arrow)]))
    }

    /// 这一列当前的方向；没有排序时为 None。
    pub fn sort_for(&self, column: &str) -> Option<bool> {
        self.sort.as_ref().filter(|(name, _)| name == column).map(|(_, descending)| *descending)
    }

    /// 任意列升序 → 降序 → 取消排序，返回新的方向。
    pub fn toggle_sort(&mut self, column: &str) -> Option<bool> {
        if !self.columns.iter().any(|item| item.name == column) {
            return None;
        }
        let next = match self.sort_for(column) {
            None => Some(false),
            Some(false) => Some(true),
            Some(true) => None,
        };
        self.sort = next.map(|descending| (column.to_owned(), descending));
        self.recompute();
        next
    }

    pub fn set_sort(&mut self, column: &str, descending: bool) {
        if self.columns.iter().any(|item| item.name == column) {
            self.sort = Some((column.to_owned(), descending));
            self.recompute();
        }
    }

    pub fn clear_sort(&mut self) {
        self.sort = None;
        self.recompute();
    }

    /// 空网格到底是表为空、结果集为空还是条件没命中。
    pub fn emptiness(&self) -> SheetEmptiness {
        if !self.rows.is_empty() {
            return SheetEmptiness::Rows;
        }
        let narrowing = (self.find_scope == FindScope::Server && !self.search.trim().is_empty())
            || match self.applied {
                FilterSource::Sql => !self.applied_sql.trim().is_empty(),
                FilterSource::Visual => !self.applied_filters.is_empty(),
            };
        if narrowing {
            return SheetEmptiness::NoMatch;
        }
        if self.mode == GridMode::Query {
            SheetEmptiness::ResultEmpty
        } else {
            SheetEmptiness::TableEmpty
        }
    }

    /// 还能不能继续读；查询结果不允许网格用重新执行来延续。
    pub fn continuation(&self, loading: bool) -> Continuation {
        if loading {
            return Continuation::Loading;
        }
        if self.mode == GridMode::Query {
            return if self.truncated { Continuation::Unavailable } else { Continuation::Complete };
        }
        if self.has_more_rows() {
            Continuation::More
        } else {
            Continuation::Complete
        }
    }

    /// 状态栏一句话：读取失败、无匹配、表/结果集为空、加载中、还有更多、已到末尾各自可辨认。
    /// 加载优先于"空"：首屏、换表和替换读取还没回来时不能说表里没有行。
    pub fn state_text(&self, loading: bool) -> String {
        if let Some(failure) = &self.read_failure {
            return failure.clone();
        }
        if loading && self.rows.is_empty() {
            return i18n::text(self.locale, "grid.state.loading");
        }
        match self.emptiness() {
            SheetEmptiness::NoMatch => return i18n::text(self.locale, "grid.state.noMatch"),
            SheetEmptiness::TableEmpty => return i18n::text(self.locale, "grid.state.tableEmpty"),
            SheetEmptiness::ResultEmpty => return i18n::text(self.locale, "grid.state.resultEmpty"),
            SheetEmptiness::Rows => {}
        }
        // 还有更多、已到末尾、不能续读都不是需要用户处理的事：行数摘要和翻页按钮已经说明，
        // 这里不再常驻一句解释。
        match self.continuation(loading) {
            Continuation::Loading => i18n::text(self.locale, "grid.state.loading"),
            Continuation::More | Continuation::Complete | Continuation::Unavailable => String::new(),
        }
    }

    /// 这次读取要用的条件：pending 优先（它就是这次要落地的条件），否则用已应用来源。
    /// 可视化条件与直接表达式不会同时出现：同一时刻只有一个来源。
    fn request_condition(&self) -> Result<(Vec<crate::grid::commands::FilterArg>, Option<String>), String> {
        if let Some(pending) = &self.pending_filter {
            return match pending.mode {
                FilterMode::Visual => {
                    let args = pending.drafts.iter().map(|draft| self.compile_draft(draft)).collect::<Result<Vec<_>, String>>()?;
                    Ok((args, None))
                }
                FilterMode::Sql => {
                    let text = pending.expression.trim().to_owned();
                    Ok((Vec::new(), (!text.is_empty()).then_some(text)))
                }
            };
        }
        // 没有 pending 时就是已应用来源：与导出、计数取的是同一个函数。
        self.applied_condition()
    }

    /// 一次读取发出去了：记下它带着的可视化条件，与 `page_request` 取的是同一份。
    /// 直接表达式就是由已应用条件生成的那一句时也算带着它们：读取途中换回可视化，落地的行不必再筛。
    pub fn note_read(&mut self) {
        let sql = match &self.pending_filter {
            Some(pending) if pending.mode == FilterMode::Visual => {
                self.reading_filters = pending.drafts.clone();
                return;
            }
            Some(pending) => pending.expression.as_str(),
            None if self.applied == FilterSource::Visual => {
                self.reading_filters = self.applied_filters.clone();
                return;
            }
            None => self.applied_sql.as_str(),
        };
        self.reading_filters = if self.is_generated(sql) { self.applied_filters.clone() } else { Vec::new() };
    }

    /// 这句表达式与已应用的可视化条件等价。
    fn is_generated(&self, sql: &str) -> bool {
        self.generate_sql().is_ok_and(|generated| generated.trim() == sql.trim())
    }

    /// 读取请求。条件非法时返回原因：调用方不能发出这条查询，也不能清掉旧结果。
    pub fn page_request(&self) -> Result<PageRequest, String> {
        let (filters, filter_expression) = self.request_condition()?;
        Ok(PageRequest {
            filter_expression,
            table: self.table_ref(),
            filters,
            sort: self.sort.as_ref().map(|(column, descending)| SortArg {
                column: column.clone(),
                direction: if *descending { "desc".to_owned() } else { "asc".to_owned() },
            }),
            offset: self.offset,
            limit: self.limit,
            preview_bytes: self.preview_bytes as u64,
            search: self.server_search(),
        })
    }

    /// 条件变化后回到第一页，但保留按行 id 记住的选择与完整值查看。
    pub fn set_page_keep_identity(&mut self, offset: u64, limit: u64) {
        self.offset = offset;
        self.limit = limit.max(1);
    }

    pub fn set_page(&mut self, offset: u64, limit: u64) {
        self.offset = offset;
        self.limit = limit.max(1);
        self.clear_selection();
        self.viewer = None;
        self.scroll = 0;
    }

    /// 还能不能翻页。查询结果和没有目标表的对象都不能；读取失败后偏移仍停在上次成功的页上，
    /// 所以重试还是同一页，不会跳过失败页，也不会因为旧页没有更多就报告"已读完"。
    pub fn can_page(&self, forward: bool) -> bool {
        if self.mode != GridMode::Table || self.target.connection_id.is_empty() || self.target.table.is_empty() {
            return false;
        }
        if forward {
            self.has_more_rows()
        } else {
            self.offset > 0
        }
    }

    /// 新的一页真的读回来了才换窗口：旧页的选择和完整值查看不属于这一页。
    pub fn reset_page_view(&mut self) {
        self.clear_selection();
        self.viewer = None;
        self.scroll = 0;
    }

    pub fn page_offset(&self) -> u64 {
        self.offset
    }

    pub fn page_limit(&self) -> u64 {
        self.limit
    }

    /// 下一次读取要用的大字段预览上限（字节）；由设置 preview_kb 下发。
    pub fn preview_bytes(&self) -> usize {
        self.preview_bytes
    }

    /// TSV 里数据库 NULL 的显示文本。
    pub fn null_copy(&self) -> &str {
        &self.null_copy
    }

    pub fn set_null_copy(&mut self, token: &str) {
        self.null_copy = token.to_owned();
    }

    pub fn clear_selection(&mut self) {
        self.selected = false;
        self.anchor_id.clear();
        self.focus_id.clear();
        self.regions.clear();
        self.minus.clear();
        self.region_drag = None;
    }

    pub fn column_width(&self, index: usize) -> f32 {
        self.columns.get(index).map(|column| column.width).unwrap_or(120.0)
    }

    pub fn set_column_width(&mut self, index: usize, width: f32) {
        if let Some(column) = self.columns.get_mut(index) {
            let width = width.clamp(COLUMN_MIN_WIDTH, COLUMN_MAX_WIDTH);
            // 表格每次报全部可见列宽：只有真的变了的列才算用户调过。
            if (column.width - width).abs() > 0.5 {
                self.user_widths.insert(column.name.clone());
            }
            column.width = width;
        }
    }

    pub fn widths(&self) -> Vec<f32> {
        self.columns.iter().map(|column| column.width).collect()
    }

    pub fn select(&mut self, row: usize, column: usize, extend: bool) {
        if self.rows.is_empty() || self.columns.is_empty() {
            self.clear_selection();
            return;
        }
        let row = row.min(self.rows.len() - 1);
        let column = column.min(self.columns.len() - 1);
        if !extend || !self.selected || self.regions.is_empty() {
            self.anchor = (row, column);
            self.anchor_id = self.rows[row].id.clone();
            self.regions.clear();
            self.regions.push((row, column, row, column));
            self.minus.clear();
        } else {
            // Shift 扩展改的是最后一块区域；Ctrl/Cmd 加进来其它区域保持不动。
            let rect = rect_of(self.anchor, (row, column));
            let last = self.regions.len() - 1;
            self.regions[last] = rect;
            self.minus.clear();
        }
        self.region_drag = None;
        self.focus = (row, column);
        self.focus_id = self.rows[row].id.clone();
        self.selected = true;
    }

    pub fn select_all_loaded(&mut self) {
        if self.rows.is_empty() || self.columns.is_empty() {
            self.clear_selection();
            return;
        }
        self.anchor = (0, 0);
        self.anchor_id = self.rows[0].id.clone();
        self.focus = (self.rows.len() - 1, self.columns.len() - 1);
        self.focus_id = self.rows[self.rows.len() - 1].id.clone();
        self.regions.clear();
        self.regions.push((0, 0, self.rows.len() - 1, self.columns.len() - 1));
        self.minus.clear();
        self.region_drag = None;
        self.selected = true;
    }

    /// 当前选择焦点对应的稳定行 id。排序、筛选和翻页后它就是“同一行”的判据。
    pub fn focused_row_id(&self) -> Option<&str> {
        if self.selected && !self.focus_id.is_empty() {
            Some(self.focus_id.as_str())
        } else {
            None
        }
    }

    pub fn row_id(&self, row: usize) -> Option<&str> {
        self.rows.get(row).map(|item| item.id.as_str())
    }

    pub fn row_index(&self, row_id: &str) -> Option<usize> {
        self.rows.iter().position(|row| row.id == row_id)
    }

    /// 选区的整体边界（行起、列起、行止、列止）。非连续选择取全部区域的包围盒；
    /// 逐格的判据是 selection_regions + selection_holes，这里是给"整行/整列"判断用的摘要。
    pub fn selection_bounds(&self) -> Option<(usize, usize, usize, usize)> {
        if !self.selected || self.rows.is_empty() || self.columns.is_empty() {
            return None;
        }
        let mut bounds: Option<Rect> = None;
        for rect in self.regions.iter().copied() {
            bounds = Some(match bounds {
                Some(current) => (
                    current.0.min(rect.0).min(self.rows.len() - 1),
                    current.1.min(rect.1).min(self.columns.len() - 1),
                    current.2.max(rect.2).min(self.rows.len() - 1),
                    current.3.max(rect.3).min(self.columns.len() - 1),
                ),
                None => (rect.0.min(self.rows.len() - 1), rect.1.min(self.columns.len() - 1), rect.2.min(self.rows.len() - 1), rect.3.min(self.columns.len() - 1)),
            });
        }
        bounds
    }

    /// 选择锚点与焦点各自对应的稳定行 id；滚动、排序、筛选和翻页后仍是同两行。
    pub fn selection_ids(&self) -> Option<(&str, &str)> {
        if !self.selected || self.anchor_id.is_empty() || self.focus_id.is_empty() {
            return None;
        }
        Some((self.anchor_id.as_str(), self.focus_id.as_str()))
    }

    /// 选中的格子数：非连续选择把各区域并起来再减掉洞，不是包围盒的面积。
    pub fn selection_count(&self) -> usize {
        if !self.selected { return 0; }
        selected_cell_count(&self.regions, &self.minus, self.rows.len(), self.columns.len())
    }

    /// 多格选区的即时统计（选中格数、非空数；存在数值格时给出求和、均值、最小值与最大值）。
    /// 单格选择不出现统计胶囊；超大选区对逐格扫描设上限以免每帧阻塞主线程。
    pub fn selection_stats(&self) -> Option<SelectionStats> {
        let (r0, c0, r1, c1) = self.selection_bounds()?;
        if r0 == r1 && c0 == c1 && self.regions.len() <= 1 {
            return None;
        }
        let count = self.selection_count();
        if count < 2 {
            return None;
        }
        let mut non_null_count = None;
        let mut numeric_count = 0usize;
        let mut sum = 0.0f64;
        let mut min: Option<f64> = None;
        let mut max: Option<f64> = None;
        if count <= 4_096 {
            let mut non_null = 0usize;
            for (row, column) in self.selection() {
                if row < self.rows.len() && column < self.columns.len() {
                    let shown = self.show_cell(row, column, false);
                    if !matches!(shown.kind, CellKind::Null | CellKind::Unset | CellKind::Default | CellKind::Auto) {
                        non_null += 1;
                    }
                    if shown.kind == CellKind::Text {
                        if let Ok(value) = shown.label.trim().parse::<f64>() {
                            if value.is_finite() {
                                numeric_count += 1;
                                sum += value;
                                min = Some(min.map_or(value, |cur| cur.min(value)));
                                max = Some(max.map_or(value, |cur| cur.max(value)));
                            }
                        }
                    }
                }
            }
            non_null_count = Some(non_null);
        }
        let avg = if numeric_count > 0 { sum / numeric_count as f64 } else { 0.0 };
        Some(SelectionStats { cells: count, non_null_count, numeric_count, sum, avg, min, max })
    }

    pub fn selection_within_loaded(&self) -> bool {
        self.selection().iter().all(|(row, column)| *row < self.rows.len() && *column < self.columns.len())
    }

    /// Ctrl/Cmd 单击：已选中的格子从选择里减掉，没选中的加成一块新区域。
    /// 拖选时从按下这一格开始扩成矩形，松开才落定（见 toggle_drag）。
    pub fn toggle_press(&mut self, row: usize, column: usize) {
        if self.rows.is_empty() || self.columns.is_empty() {
            self.clear_selection();
            return;
        }
        let row = row.min(self.rows.len() - 1);
        let column = column.min(self.columns.len() - 1);
        let already = self.is_selected(row, column);
        self.anchor = (row, column);
        self.anchor_id = self.rows[row].id.clone();
        self.focus = (row, column);
        self.focus_id = self.rows[row].id.clone();
        self.selected = true;
        if already {
            // 减选：这一格先挖掉，拖动时把洞扩成矩形。
            self.minus.push((row, column, row, column));
            let slot = self.minus.len() - 1;
            self.region_drag = Some(RegionDrag { anchor: (row, column), subtract: true, slot: Some(slot) });
        } else {
            self.regions.push((row, column, row, column));
            let slot = self.regions.len() - 1;
            self.region_drag = Some(RegionDrag { anchor: (row, column), subtract: false, slot: Some(slot) });
        }
    }

    /// Ctrl/Cmd 拖过另一格：把按下时那一块区域换成从按下格到当前格的矩形；
    /// 减选时改的是洞，原来的区域保持不动。
    pub fn toggle_drag(&mut self, row: usize, column: usize) {
        let Some(drag) = self.region_drag else {
            return;
        };
        if self.rows.is_empty() || self.columns.is_empty() {
            return;
        }
        let row = row.min(self.rows.len() - 1);
        let column = column.min(self.columns.len() - 1);
        let rect = rect_of(drag.anchor, (row, column));
        if drag.subtract {
            if let Some(slot) = drag.slot {
                self.minus[slot] = rect;
            }
        } else if let Some(slot) = drag.slot {
            self.regions[slot] = rect;
        }
        self.focus = (row, column);
        self.focus_id = self.rows[row].id.clone();
    }

    /// 松开左键：这一段拖选结束了。整块被洞盖住的区域直接收掉，不留空区域。
    pub fn finish_region(&mut self) {
        self.region_drag = None;
        let holes = self.minus.clone();
        self.regions.retain(|rect| !holes.iter().any(|hole| hole == rect));
        if self.regions.is_empty() {
            self.minus.clear();
            self.selected = false;
            self.anchor_id.clear();
            self.focus_id.clear();
        } else {
            let regions = self.regions.clone();
            // 洞只在还和某块区域相交时才有意义。
            self.minus.retain(|hole| regions.iter().any(|rect| overlaps(*rect, *hole)));
        }
    }

    /// 这一格现在算不算选中：落在任何区域里、并且没有被减选的洞挖掉。
    pub fn is_selected(&self, row: usize, column: usize) -> bool {
        if !self.selected {
            return false;
        }
        let hit = self.regions.iter().any(|rect| rect_has(*rect, row, column));
        hit && !self.minus.iter().any(|hole| rect_has(*hole, row, column))
    }

    /// 选择的全部矩形（Ctrl/Cmd 加进来的区域也在内）。高亮按它逐格判断，
    /// 和复制、统计、批量动作读的是同一份。
    pub fn selection_regions(&self) -> Vec<Rect> {
        if !self.selected {
            return Vec::new();
        }
        self.regions.clone()
    }

    /// 减选的洞：这些矩形里的格子即使落在区域里也不算选中。
    pub fn selection_holes(&self) -> Vec<Rect> {
        if !self.selected {
            return Vec::new();
        }
        self.minus.clone()
    }

    /// 选区是不是由多块区域拼起来的（Ctrl/Cmd 加选过）。
    pub fn has_extra_regions(&self) -> bool {
        self.selected && self.regions.len() > 1
    }

    /// 有没有真的选中格子。工具条每帧都问，所以只看区域表，不展开成格子。
    pub fn has_selection(&self) -> bool {
        self.selected && !self.regions.is_empty()
    }

    pub fn move_key(&mut self, key: &str, extend: bool) {
        if self.rows.is_empty() || self.columns.is_empty() {
            return;
        }
        if !self.selected {
            self.select(0, 0, false);
        }
        let (row, column) = self.focus;
        // 左右和 Home/End 只在可见列之间移动；隐藏列不会接住焦点。
        let visible = self.visible_columns();
        let position = visible
            .iter()
            .position(|item| *item == column)
            .or_else(|| visible.iter().position(|item| *item >= column))
            .unwrap_or(visible.len().saturating_sub(1));
        let at = |index: usize| visible.get(index).copied().unwrap_or(column);
        // 翻页按当前可视行数整页走；可视行数由外面按窗口高度发布，边界处停在首/末行。
        let page = self.viewport.max(1);
        let next = match key {
            "up" => (row.saturating_sub(1), column),
            "down" => ((row + 1).min(self.rows.len() - 1), column),
            "left" => (row, at(position.saturating_sub(1))),
            "right" => (row, at((position + 1).min(visible.len().saturating_sub(1)))),
            "home" => (row, at(0)),
            "end" => (row, at(visible.len().saturating_sub(1))),
            "pagedown" => ((row + page).min(self.rows.len() - 1), column),
            "pageup" => (row.saturating_sub(page), column),
            _ => (row, column),
        };
        self.select(next.0, next.1, extend);
        self.follow_focus();
    }

    /// Tab / Shift+Tab：在可见列之间逐格移动，走到行首/行尾就换到上一行或下一行，
    /// 首格和末格处不动。隐藏列不接住 Tab，和方向键的可见列范围一致。
    /// 返回是否真的移动了：停在边界时调用方不再拦 Tab，键盘用户可以从网格两端用 Tab 离开。
    pub fn move_tab(&mut self, forward: bool) -> bool {
        if self.rows.is_empty() || self.columns.is_empty() {
            return false;
        }
        if !self.selected {
            self.select(0, 0, false);
            return true;
        }
        let (row, column) = self.focus;
        let visible = self.visible_columns();
        let Some(position) = visible.iter().position(|item| *item == column) else {
            self.select(row, visible[0], false);
            return true;
        };
        let next = if forward {
            match visible.get(position + 1) {
                Some(column) => Some((row, *column)),
                None if row + 1 < self.rows.len() => Some((row + 1, visible[0])),
                None => None,
            }
        } else if position > 0 {
            Some((row, visible[position - 1]))
        } else if row > 0 {
            Some((row - 1, visible[visible.len() - 1]))
        } else {
            None
        };
        let Some((row, column)) = next else {
            return false;
        };
        self.select(row, column, false);
        self.follow_focus();
        true
    }

    /// 可视行数：翻页步长和“屏幕上的行”都用它，由网格按窗口高度发布。
    pub fn viewport_rows(&self) -> usize {
        self.viewport.max(1)
    }

    /// 键盘移动后让滚动跟着焦点行走：焦点在窗口上方就顶到顶，在下方就滚到底。横向不动。
    fn follow_focus(&mut self) {
        let row = self.focus.0;
        if row < self.scroll {
            self.scroll = row;
        } else if row >= self.scroll + self.viewport {
            self.scroll = row + 1 - self.viewport;
        }
        self.clamp_scroll();
    }

    /// 选区按块拼成的 TSV 正文（不含表头）：数据库 NULL 写成不带引号的 NULL，
    /// 字符串 "NULL" 写成带引号的 "NULL"，空字符串保持空字段；制表符、换行和引号按 TSV 规则转义。
    /// 非连续选择里没选中的格子留空，行内从最小列排到最大列。
    pub fn tsv(&self) -> String {
        let points = self.selection();
        if self.missing_full(&points) {
            return String::new();
        }
        self.tsv_grid(&points)
    }

    /// ⌘C 复制到剪贴板的文本：单格复制值本身，多格复制不带表头的 TSV（R1）。
    /// 不带表头，粘贴回表格时第一行就是数据；需要表头用 [`Self::copy_text_with_header`]（⇧⌘C）。
    /// 多格式复制（grid-copy-as-*）仍然各写各的格式，长值和二进制的原值保护照旧。
    pub fn copy_text(&self) -> String {
        self.copy_text_inner(false)
    }

    /// ⇧⌘C：多格复制时第一行是列名；单格仍只复制值本身。
    pub fn copy_text_with_header(&self) -> String {
        self.copy_text_inner(true)
    }

    fn copy_text_inner(&self, header: bool) -> String {
        let Some((rows, column_start, column_end)) = self.selection_block() else {
            return String::new();
        };
        let points = self.selection();
        if self.missing_full(&points) {
            return String::new();
        }
        if rows.len() == 1 && column_start == column_end {
            return self.tsv_field(rows[0], column_start);
        }
        if header {
            format!("{}\n{}", self.header_tsv(column_start, column_end), self.tsv_grid(&points))
        } else {
            self.tsv_grid(&points)
        }
    }

    /// 复制块的表头：列名按逻辑列顺序，和正文同一套 TSV 转义。
    fn header_tsv(&self, column_start: usize, column_end: usize) -> String {
        (column_start..=column_end.min(self.columns.len().saturating_sub(1)))
            .filter_map(|column| self.columns.get(column).map(|item| quote_tsv(&item.name, false)))
            .collect::<Vec<_>>()
            .join("\t")
    }

    /// SQL 值复制：按目标引擎写成字面量，NULL 与 'NULL' 在文本上也可区分。
    pub fn sql_values(&self) -> String {
        let points = self.selection();
        if self.missing_full(&points) {
            return String::new();
        }
        self.sql_grid(&points)
    }

    /// 一组单元格（显示行列）拼成多行 TSV；行内顺序就是传入顺序（逻辑列顺序）。
    fn tsv_grid(&self, points: &[(usize, usize)]) -> String {
        if points.is_empty() {
            return String::new();
        }
        // 块按整段列范围对齐：非连续选择里没选中的格子留空字段，每行宽度一致。
        let column_start = points.iter().map(|(_, column)| *column).min().unwrap_or(0);
        let column_end = points.iter().map(|(_, column)| *column).max().unwrap_or(0);
        let width = column_end.saturating_sub(column_start) + 1;
        let finish = |line: Vec<Option<String>>| line.into_iter().map(|field| field.unwrap_or_default()).collect::<Vec<_>>().join("\t");
        let mut lines: Vec<String> = Vec::new();
        let mut line: Vec<Option<String>> = vec![None; width];
        let mut current = usize::MAX;
        for (row, column) in points.iter().copied() {
            if row != current {
                if current != usize::MAX {
                    lines.push(finish(line));
                }
                line = vec![None; width];
                current = row;
            }
            if let Some(slot) = line.get_mut(column.saturating_sub(column_start)) {
                *slot = Some(self.tsv_field(row, column));
            }
        }
        lines.push(finish(line));
        lines.join("\n")
    }

    fn sql_grid(&self, points: &[(usize, usize)]) -> String {
        if points.is_empty() {
            return String::new();
        }
        let engine = crate::adapters::registry::grid_engine(&self.target.engine);
        let mut lines: Vec<Vec<String>> = Vec::new();
        let mut current = usize::MAX;
        for (row, column) in points.iter().copied() {
            if row != current {
                lines.push(Vec::new());
                current = row;
            }
            let cell = match self.original(row, column) {
                Some(Some(text)) => Cell::Text(text),
                _ => Cell::Null,
            };
            let origin = self.columns.get(column).map(domain_column);
            lines.last_mut().expect("line").push(sql_cell(engine, origin.as_ref(), &cell));
        }
        lines.into_iter().map(|line| line.join(", ")).collect::<Vec<_>>().join("\n")
    }

    /// 打开完整值查看：先给预览，再按定位读取原值。普通选择与键盘移动不会走到这里。
    pub fn open_value(&mut self, row: usize, column: usize) {
        let (Some(row_id), Some(name)) = (self.rows.get(row).map(|item| item.id.clone()), self.columns.get(column).map(|item| item.name.clone()))
        else {
            return;
        };
        let (phase, message) = match self.full_state(&row_id, &name) {
            Some(FullState::Ready(_)) => (CellPhase::Full, String::new()),
            Some(FullState::Loading) => (CellPhase::Loading, String::new()),
            Some(FullState::Failed(message)) => (CellPhase::Error, message.clone()),
            // 结果集里本来就是完整值（没被截断、不是二进制信封）：直接就是原值，不再标成“预览”。
            None if !self.needs_full(row, column) => (CellPhase::Full, String::new()),
            None => (CellPhase::Preview, String::new()),
        };
        self.viewer = Some(ViewerState { row_id, column_name: name, phase, message });
    }

    pub fn close_value(&mut self) {
        self.viewer = None;
    }

    /// 查看面板当前的定位与状态；界面据此区分预览、加载、完整和错误。
    pub fn viewer_state(&self) -> Option<&ViewerState> {
        self.viewer.as_ref()
    }

    pub fn viewer(&self) -> Option<ShownCell> {
        let (row, column) = self.viewer_cell()?;
        Some(self.show_cell(row, column, true))
    }

    /// 完整值查看当前落在哪一格；行或列已不在当前快照时返回 None，而不是指向别的格子。
    pub fn viewer_cell(&self) -> Option<(usize, usize)> {
        let state = self.viewer.as_ref()?;
        let row = self.row_index(&state.row_id)?;
        let column = self.columns.iter().position(|item| item.name == state.column_name)?;
        Some((row, column))
    }

    pub fn viewer_reason(&self) -> String {
        match self.viewer_cell() {
            Some((row, column)) => self.write_reason(row, column),
            None => String::new(),
        }
    }

    pub fn show_cell(&self, row: usize, column: usize, opened: bool) -> ShownCell {
        let mut shown = self.show_cell_raw(row, column, opened);
        // 设置为“留空”时空字符串什么也不画；语义（CellKind::Empty）不变，复制和编辑仍按空字符串处理。
        if shown.kind == CellKind::Empty && !self.empty_hint {
            shown.label.clear();
        }
        shown
    }

    fn show_cell_raw(&self, row: usize, column: usize, opened: bool) -> ShownCell {
        if let Some(shown) = self.pristine_cell(row, column) {
            return shown;
        }
        let type_name = self.columns.get(column).map(|item| item.type_name.as_str()).unwrap_or("");
        // 已经读到原值就显示原值；否则显示预览信封里的片段，并把它标成预览。
        if let Some(Some(text)) = self.full_text_at(row, column) {
            return classify_with_limit(self.locale, Some(Some(text)), type_name, true, self.sheet_preview_bytes);
        }
        let mut shown = classify_with_limit(self.locale, self.value_at(row, column), type_name, opened, self.sheet_preview_bytes);
        shown.preview = self.needs_full(row, column);
        shown
    }

    fn full_state(&self, row_id: &str, column_name: &str) -> Option<&FullState> {
        self.full.get(row_id)?.get(column_name)
    }

    /// 这一格的定位列（唯一键整组）；未定位的行或没有唯一键的表给不出定位。
    fn cell_locator(&self, row: usize) -> Vec<(String, Option<String>)> {
        let Some(item) = self.rows.get(row) else {
            return Vec::new();
        };
        if item.inserted || !item.located || item.locator.is_empty() {
            return Vec::new();
        }
        item.locator.clone()
    }

    /// 已知行直接借用当前值，避免在逐格扫描时反复按 id 查找行、复制长文本。
    fn value_in_row<'a>(&'a self, row: &'a GridRow, column: usize) -> Option<Option<&'a str>> {
        let column_name = self.columns.get(column)?.name.as_str();
        if let Some(item) = self.overlays.iter().find(|item| item.row_id == row.id && item.column_name == column_name && item.kind == "update") {
            return Some(item.value.as_deref());
        }
        row.values.get(column).map(|value| value.as_deref())
    }

    fn row_needs_full(&self, row: &GridRow, column: usize) -> bool {
        let Some(Some(text)) = self.value_in_row(row, column) else {
            return false;
        };
        let type_name = self.columns.get(column).map(|item| item.type_name.as_str()).unwrap_or("");
        crate::grid::preview_envelope(text, type_name, self.sheet_preview_bytes).is_some()
    }

    /// 这一格（按行 id）显示的是否只是预览信封：长文本被截断或二进制只有长度时成立。
    pub fn needs_full_of(&self, row_id: &str, column: usize) -> bool {
        self.any_row(row_id).is_some_and(|row| self.row_needs_full(row, column))
    }

    /// 这一格（按行 id）已缓存的原值；仍在预览阶段、加载或失败时为空，绝不拿预览充当原值。
    pub fn full_text_of(&self, row_id: &str, column: usize) -> Option<Option<String>> {
        let column_name = self.columns.get(column)?.name.as_str();
        match self.full_state(row_id, column_name) {
            Some(FullState::Ready(value)) => Some(value.clone()),
            _ => None,
        }
    }

    /// 这一格显示的是否只是预览信封：长文本被截断或二进制只有长度时成立。
    pub fn needs_full(&self, row: usize, column: usize) -> bool {
        self.rows.get(row).is_some_and(|row| self.row_needs_full(row, column))
    }

    /// 已缓存的原值；仍在预览阶段、加载或失败时为空，绝不拿预览充当原值。
    pub fn full_text_at(&self, row: usize, column: usize) -> Option<Option<String>> {
        let row_id = self.rows.get(row)?.id.as_str();
        self.full_text_of(row_id, column)
    }

    /// 一格值按原值处理还是需要先读取；未定位时明确说明读不了。
    /// 测试用：这一格现在需要的那次按定位读取。
    #[cfg(test)]
    pub fn pending_read(&self, row: usize, column: usize) -> Option<FullRead> {
        match self.cell_read(row, column) {
            CellRead::NeedsFull(read) => Some(*read),
            _ => None,
        }
    }

    pub fn cell_read(&self, row: usize, column: usize) -> CellRead {
        if self.needs_full(row, column) {
            if let Some(ready) = self.full_text_at(row, column) {
                return CellRead::Ready(ready);
            }
            let locator = self.cell_locator(row);
            if locator.is_empty() {
                return CellRead::Unavailable("grid.value.noLocator");
            }
            let Some(row_id) = self.rows.get(row).map(|item| item.id.clone()) else {
                return CellRead::Unavailable("grid.value.noLocator");
            };
            let Some(column_name) = self.columns.get(column).map(|item| item.name.clone()) else {
                return CellRead::Unavailable("grid.value.noLocator");
            };
            return CellRead::NeedsFull(Box::new(FullRead { row_id, column_name, locator, target: self.target.clone(), token: self.sheet_serial }));
        }
        match self.value_at(row, column) {
            Some(value) => CellRead::Ready(value),
            None => CellRead::Unavailable("grid.value.noLocator"),
        }
    }

    /// 开始读取这个格子的完整值；已经在读、已经读到或本来就不需要时返回 None。
    /// 上次失败的读取在这里重新发起，失败原因不留在缓存里冒充结果。
    pub fn begin_full(&mut self, row: usize, column: usize) -> Option<FullRead> {
        let row_id = self.rows.get(row)?.id.clone();
        self.begin_full_of(&row_id, column)
    }

    /// 按稳定行 id 开始读取完整值：导出扫描要读被本地查找/筛选隐藏的行，
    /// 这些行没有显示位置，只能靠行 id 和它们自己的定位列发起读取。
    pub fn begin_full_of(&mut self, row_id: &str, column: usize) -> Option<FullRead> {
        if !self.needs_full_of(row_id, column) {
            return None;
        }
        let column_name = self.columns.get(column)?.name.clone();
        match self.full_state(row_id, &column_name) {
            Some(FullState::Ready(_)) | Some(FullState::Loading) => return None,
            _ => {}
        }
        let locator = {
            let row = self.any_row(row_id)?;
            if row.inserted || !row.located || row.locator.is_empty() {
                return None;
            }
            row.locator.clone()
        };
        let read = FullRead {
            row_id: row_id.to_owned(),
            column_name: column_name.clone(),
            locator,
            target: self.target.clone(),
            token: self.sheet_serial,
        };
        self.full.entry(row_id.to_owned()).or_default().insert(column_name.clone(), FullState::Loading);
        if let Some(state) = self.viewer.as_mut().filter(|state| state.row_id == row_id && state.column_name == column_name) {
            state.phase = CellPhase::Loading;
            state.message.clear();
        }
        Some(read)
    }

    /// 原值读回来了。查看面板同时从加载状态转到完整状态。
    /// 读取结果只在同一目标、同一快照代次时落到格子上；换了表、翻了页或改了预览上限，
    /// 迟到的结果直接丢弃，绝不写到同 id 的另一行上。返回值表示是否采纳。
    pub fn apply_full(&mut self, read: &FullRead, value: Option<String>) -> bool {
        if !self.accepts_full(read) {
            return false;
        }
        self.store_full(&read.row_id, &read.column_name, FullState::Ready(value), CellPhase::Full, String::new());
        true
    }

    /// 完整值读取失败：保留预览可见，但标记为错误并给原因，绝不当成原值。过期失败同样丢弃。
    pub fn fail_full(&mut self, read: &FullRead, message: &str) -> bool {
        if !self.accepts_full(read) {
            return false;
        }
        self.store_full(&read.row_id, &read.column_name, FullState::Failed(message.to_owned()), CellPhase::Error, message.to_owned());
        true
    }

    /// 这次读取是否还属于当前目标与当前行列：代次一致，行和列也还在。
    fn accepts_full(&self, read: &FullRead) -> bool {
        if read.token != self.sheet_serial {
            return false;
        }
        if read.target.connection_id != self.target.connection_id
            || read.target.database != self.target.database
            || read.target.schema != self.target.schema
            || read.target.table != self.target.table
        {
            return false;
        }
        let row_known = self.rows.iter().chain(self.source.iter()).chain(self.retained.iter()).any(|row| row.id == read.row_id);
        row_known && self.columns.iter().any(|column| column.name == read.column_name)
    }

    fn store_full(&mut self, row_id: &str, column_name: &str, state: FullState, phase: CellPhase, message: String) {
        self.export_revision = self.export_revision.wrapping_add(1);
        self.full.entry(row_id.to_owned()).or_default().insert(column_name.to_owned(), state);
        if let Some(viewer) = self.viewer.as_mut().filter(|viewer| viewer.row_id == row_id && viewer.column_name == column_name) {
            viewer.phase = phase;
            viewer.message = message;
        }
    }

    /// 还没有原值的格子（行 id + 列序号）：扫描范围与 exchange_sheet 给出的导出行完全一致，
    /// 只看当前来源行、跳过还没写库的新增行，并且包含被本地查找/筛选隐藏的行。
    /// 导出会写出隐藏行，所以它们也必须算进"还有多少预览"，否则导出被挡而网格没有读取入口。
    fn unresolved_source_iter(&self) -> impl Iterator<Item = (&str, usize)> {
        self.source.iter().filter(|row| !row.inserted).flat_map(move |row| {
            self.columns.iter().enumerate().filter_map(move |(column, origin)| {
                (self.row_needs_full(row, column) && !matches!(self.full_state(&row.id, &origin.name), Some(FullState::Ready(_))))
                    .then_some((row.id.as_str(), column))
            })
        })
    }

    fn unresolved_source_cells(&self) -> Vec<(String, usize)> {
        self.unresolved_source_iter().map(|(row_id, column)| (row_id.to_owned(), column)).collect()
    }

    /// 仅计数不分配行 id，也不复制已经缓存的完整值（包括数据库 NULL）。
    pub fn unresolved_previews(&self) -> usize {
        self.unresolved_source_iter().count()
    }

    /// 当前视图里能看到的未读格子（显示行列）：界面用它说明预览位置。
    pub fn unresolved_cells(&self) -> Vec<(usize, usize)> {
        self.unresolved_source_cells()
            .into_iter()
            .filter_map(|(row_id, column)| self.rows.iter().position(|row| row.id == row_id).map(|row| (row, column)))
            .collect()
    }

    /// 导出前按定位读取所有还没有原值的格子；隐藏行也在这里读到，读回的原值随后共享给所有入口。
    pub fn begin_unresolved_full(&mut self) -> Vec<FullRead> {
        let mut reads: Vec<FullRead> = Vec::new();
        for (row_id, column) in self.unresolved_source_cells() {
            if let Some(read) = self.begin_full_of(&row_id, column) {
                if !reads.iter().any(|item| item.row_id == read.row_id && item.column_name == read.column_name) {
                    reads.push(read);
                }
            }
        }
        reads
    }

    /// 这些导出行里还有拿不到原值的格子：没定位、加载中或上次失败都给出原因，动作必须停在这里。
    pub fn unresolved_block(&self) -> Option<String> {
        for (row_id, column) in self.unresolved_source_cells() {
            let Some(column_name) = self.columns.get(column).map(|item| item.name.clone()) else {
                continue;
            };
            match self.full_state(&row_id, &column_name) {
                Some(FullState::Ready(_)) => {}
                Some(FullState::Failed(message)) => return Some(message.clone()),
                Some(FullState::Loading) => return Some(i18n::text(self.locale, "grid.value.loadingFull")),
                _ => {
                    // 连读取都没能发起：这一行没有唯一键定位，原因比"没有原值"更具体。
                    let locatable = self.any_row(&row_id).is_some_and(|row| !row.inserted && row.located && !row.locator.is_empty());
                    return Some(i18n::text(self.locale, if locatable { "grid.value.noOriginal" } else { "grid.value.noLocator" }));
                }
            }
        }
        None
    }

    /// 当前焦点格是否适用外键导航。
    pub fn has_reference(&self) -> bool {
        self.focus_cell().is_some_and(|(row, column)| self.can_jump(row, column))
    }

    /// 这一列能不能作为外键跳转的起点：有真实外键，外键的每一列都在结果里、都是来源表的原列。
    /// 只看列，不看行：每次同步算一次，格子绘制时直接用。
    pub fn jump_key(&self, column: usize) -> Option<&ForeignKeyInfo> {
        self.schema.as_ref()?;
        let key = self.foreign_key_for(&self.columns.get(column)?.name)?;
        let complete = !key.columns.is_empty()
            && key.ref_columns.len() == key.columns.len()
            && !key.ref_table.is_empty()
            && key.columns.iter().all(|name| !self.derived.contains(name) && self.columns.iter().any(|item| item.name == *name));
        complete.then_some(key)
    }

    /// 这一格显示跳转入口：外键各列都有值，还是预览的也能按定位读到原值。
    pub fn can_jump(&self, row: usize, column: usize) -> bool {
        let Some(key) = self.jump_key(column) else { return false };
        let Some(item) = self.rows.get(row).filter(|item| !item.inserted) else { return false };
        key.columns.iter().all(|name| {
            let Some(index) = self.columns.iter().position(|column| column.name == *name) else { return false };
            matches!(self.value_in_row(item, index), Some(Some(_))) && (!self.row_needs_full(item, index) || (item.located && !item.locator.is_empty()))
        })
    }

    /// 一次动作会读到哪些格子：查看、复制、编辑、WHERE、导出和外键导航共用这张表。
    pub fn action_cells(&self, action: GridAction) -> Vec<(usize, usize)> {
        match action {
            GridAction::Value | GridAction::CopyCell | GridAction::WhereCell | GridAction::Edit | GridAction::FilterValue => {
                self.focus_cell().into_iter().collect()
            }
            GridAction::CopyRegion | GridAction::CopySqlValues => self.selection(),
            GridAction::CopyRow => self.scope_points(CopyScope::Row).unwrap_or_default(),
            GridAction::CopyColumn => self.scope_points(CopyScope::Column).unwrap_or_default(),
            GridAction::WhereRow => self.scope_points(CopyScope::Row).unwrap_or_default(),
            GridAction::WhereColumn => self.scope_points(CopyScope::Column).unwrap_or_default(),
            GridAction::ExportValues => self.unresolved_cells(),
            // 外键条件要读齐外键的每一列；单列外键就是当前这一列。
            GridAction::Reference => match self.focus_cell() {
                Some((row, column)) => {
                    let names = self.columns.get(column).and_then(|item| self.foreign_key_for(&item.name)).map(|key| key.columns.clone());
                    match names {
                        Some(names) => names.iter().filter_map(|name| self.columns.iter().position(|item| item.name == *name)).map(|index| (row, index)).collect(),
                        None => vec![(row, column)],
                    }
                }
                None => Vec::new(),
            },
        }
    }

    /// 这些格子里还没拿到原值的读取请求；调用方一次发起，读回来后共用。
    pub fn begin_full_cells(&mut self, cells: &[(usize, usize)]) -> Vec<FullRead> {
        let mut reads = Vec::new();
        for (row, column) in cells.iter().copied() {
            if let Some(read) = self.begin_full(row, column) {
                if !reads.iter().any(|item: &FullRead| item.row_id == read.row_id && item.column_name == read.column_name) {
                    reads.push(read);
                }
            }
        }
        reads
    }

    /// 这些格子里还有没有拿不到原值的；有就返回原因，动作必须停在这里。
    pub fn cell_block(&self, cells: &[(usize, usize)]) -> Option<String> {
        for (row, column) in cells.iter().copied() {
            let row_id = self.rows.get(row).map(|item| item.id.clone());
            let column_name = self.columns.get(column).map(|item| item.name.clone());
            let (Some(row_id), Some(column_name)) = (row_id, column_name) else {
                continue;
            };
            match self.full_state(&row_id, &column_name) {
                Some(FullState::Ready(_)) => {}
                Some(FullState::Failed(message)) => return Some(message.clone()),
                Some(FullState::Loading) => return Some(i18n::text(self.locale, "grid.value.loadingFull")),
                _ => {
                    if self.needs_full(row, column) {
                        return Some(i18n::text(self.locale, "grid.value.noOriginal"));
                    }
                }
            }
            if let CellRead::Unavailable(key) = self.cell_read(row, column) {
                return Some(i18n::text(self.locale, key));
            }
        }
        None
    }

    /// 缓存只保留当前快照里还有的行；翻页和重新读取后不会留下过期原值。
    fn prune_full(&mut self) {
        if self.full.is_empty() && self.viewer.is_none() {
            return;
        }
        let ids: HashSet<&str> = self.rows.iter().chain(self.source.iter()).chain(self.retained.iter()).map(|row| row.id.as_str()).collect();
        self.full.retain(|row_id, _| ids.contains(row_id.as_str()));
        if let Some(viewer) = &self.viewer {
            if !ids.contains(viewer.row_id.as_str()) {
                self.viewer = None;
            }
        }
    }

    /// 当前表结构（引擎、模式、唯一键）；完整值读取按它定位和引用标识符。
    pub fn schema(&self) -> Option<&TableSchema> {
        self.schema.as_ref()
    }

    pub fn set_foreign_keys(&mut self, keys: Vec<ForeignKeyInfo>) {
        self.keys = keys;
    }

    pub fn foreign_keys(&self) -> &[ForeignKeyInfo] {
        &self.keys
    }

    /// 这一列属于哪个外键；不是外键列时为空，菜单据此只在适用行出现。
    pub fn foreign_key_for(&self, column: &str) -> Option<&ForeignKeyInfo> {
        self.keys.iter().find(|key| key.columns.iter().any(|name| name == column))
    }

    /// 按外键算出引用目标与条件：复合外键必须列齐，NULL、缺列和预览都拒绝。
    pub fn reference(&self, row: usize, column: usize) -> Result<Reference, &'static str> {
        if self.schema.is_none() {
            return Err("grid.fk.needTable");
        }
        let name = self.columns.get(column).map(|item| item.name.clone()).ok_or("grid.fk.none")?;
        let key = self.foreign_key_for(&name).ok_or("grid.fk.none")?.clone();
        if key.columns.iter().any(|name| self.derived.contains(name)) {
            return Err("grid.fk.derived");
        }
        let mut values = Vec::new();
        let mut origins: Vec<Option<&GridColumn>> = Vec::new();
        for fk_column in &key.columns {
            let index = self.columns.iter().position(|item| item.name == *fk_column).ok_or("grid.fk.missingColumn")?;
            match self.cell_read(row, index) {
                CellRead::Ready(Some(text)) => {
                    values.push(Some(text));
                    origins.push(self.columns.get(index));
                }
                CellRead::Ready(None) => return Err("grid.fk.null"),
                CellRead::NeedsFull(_) => return Err("grid.fk.preview"),
                CellRead::Unavailable(_) => return Err("grid.fk.missingColumn"),
            }
        }
        if key.ref_columns.len() != key.columns.len() || key.ref_table.is_empty() {
            return Err("grid.fk.missingColumn");
        }
        // 只有空白的值写不成筛选条件：不去打开一张没筛过的表冒充找到了。
        if values.iter().flatten().any(|text| !text.is_empty() && text.trim().is_empty()) {
            return Err("grid.fk.blank");
        }
        let engine = crate::adapters::registry::grid_engine(&self.target.engine);
        // 与网格读取同样的限定方式：会话已经绑定库，引用部分只带模式（模式为空就只带表）。
        let table = if key.ref_schema.is_empty() {
            quote_ident(engine, &key.ref_table)
        } else {
            format!("{}.{}", quote_ident(engine, &key.ref_schema), quote_ident(engine, &key.ref_table))
        };
        let conditions = key
            .ref_columns
            .iter()
            .zip(values.iter())
            .zip(origins.iter())
            .map(|((ref_column, value), origin)| {
                // 值按本表这一列的类型写成字面量，和复制 WHERE 用的是同一套字面量规则。
                format!("{} = {}", quote_ident(engine, ref_column), self.literal(*origin, value.clone()))
            })
            .collect::<Vec<_>>()
            .join(" AND ");
        let list = key.ref_columns.iter().map(|column| quote_ident(engine, column)).collect::<Vec<_>>().join(", ");
        Ok(Reference {
            connection_id: self.target.connection_id.clone(),
            database: self.target.database.clone(),
            schema: key.ref_schema.clone(),
            table: key.ref_table.clone(),
            columns: key.ref_columns.clone(),
            values,
            sql: format!("SELECT {list} FROM {table} WHERE {conditions}"),
        })
    }

    pub fn cell_label(&self, row: usize, column: usize) -> String {
        if let Some(overlay) = self.overlay_at(row, column).filter(|item| item.kind == "update" && item.gate != Gate::Writable) {
            return match &overlay.value {
                Some(text) if text.is_empty() && !self.empty_hint => String::new(),
                Some(text) if text.is_empty() => i18n::text(self.locale, "grid.value.emptyLabel"),
                Some(text) => text.clone(),
                None => "NULL".to_owned(),
            };
        }
        self.show_cell(row, column, false).label
    }

    /// 这一格要按哪种语义画：NULL、空字符串、普通文本、大值预览各自不同。
    /// 与 `cell_label` 同一套判据（先看被拦下的暂存值，再看原值/预览信封），
    /// 界面不再拿显示文本和 "NULL" 字面量比较 —— 真正存着 "NULL" 的字符串不能被画成空值。
    pub fn cell_kind_at(&self, row: usize, column: usize) -> CellKind {
        if let Some(overlay) = self.overlay_at(row, column).filter(|item| item.kind == "update" && item.gate != Gate::Writable) {
            return match &overlay.value {
                Some(text) if text.is_empty() => CellKind::Empty,
                Some(_) => CellKind::Text,
                None => CellKind::Null,
            };
        }
        self.show_cell(row, column, false).kind
    }

    /// 当前格子的原始值，供编辑栏判断“NULL 未改动”和抽取文本。
    /// 预览信封不是原值：还没读到完整值时为空，编辑必须先读完整值。
    pub fn raw_value(&self, row: usize, column: usize) -> Option<Option<String>> {
        self.original(row, column)
    }

    /// 进入文本编辑时使用的原值：数据库 NULL 与空字符串保持不同。
    pub fn edit_text(&self, row: usize, column: usize) -> String {
        match self.original(row, column) {
            Some(Some(text)) => text,
            _ => String::new(),
        }
    }

    /// 按稳定行 id 取这一格的原值：长文本/二进制已读到完整值时才用它，预览信封绝不当原值。
    /// 行不在了、列越界或原值还没读到时为空——调用方据此停手，不会拿空串顶替。
    pub fn raw_value_of(&self, row_id: &str, column: usize) -> Option<Option<String>> {
        let row = self.any_row(row_id)?;
        if self.row_needs_full(row, column) {
            return self.full_text_of(row_id, column);
        }
        self.value_in_row(row, column).map(|value| value.map(str::to_owned))
    }

    /// 按稳定行 id 取进入编辑时要摆进输入框的文本：原值没到手时为空，不留一个空框。
    pub fn edit_text_of(&self, row_id: &str, column: usize) -> Option<String> {
        self.raw_value_of(row_id, column).map(|value| value.unwrap_or_default())
    }

    /// 当前格子是否真的可写；不可写时给出具体原因。只看结构，不看已存值。
    pub fn write_reason(&self, row: usize, column: usize) -> String {
        let gate = self.structural_gate(Some(row), column);
        if gate == Gate::Readonly && self.column_generated(column) && (self.writable() || self.rows.get(row).is_some_and(|item| item.inserted)) {
            return i18n::text(self.locale, "grid.readonly.generated");
        }
        self.gate_text(gate)
    }

    /// 把 Gate 翻成界面文案；可写时为空。
    pub fn gate_text(&self, gate: Gate) -> String {
        let key = match gate {
            Gate::Writable => return String::new(),
            Gate::Readonly => {
                if self.readonly_reason().is_empty() {
                    "grid.status.readonly"
                } else {
                    self.readonly_reason()
                }
            }
            Gate::Unlocated => "grid.status.unlocated",
            Gate::Validation => "grid.status.validation",
            Gate::Execution => "grid.status.execution",
        };
        i18n::text(self.locale, key)
    }

    pub fn row_unlocated(&self, row: usize) -> bool {
        self.rows.get(row).is_some_and(|item| !item.inserted && !item.located)
    }

    pub fn gate_at(&self, row: usize, column: usize) -> Option<Gate> {
        self.overlay_at(row, column).map(|item| item.gate)
    }

    /// 按当前显示位置暂存一次编辑。位置先解析成稳定行 id，再交给 stage_text_by_id。
    pub fn stage_text(&mut self, row: usize, column: usize, value: Option<String>) -> Gate {
        let Some(row_id) = self.rows.get(row).map(|item| item.id.clone()) else {
            return Gate::Readonly;
        };
        self.stage_text_by_id(&row_id, column, value)
    }

    /// 按稳定行 id 暂存编辑：排序、筛选或翻页改变显示行号后仍落在同一行。
    pub fn stage_text_by_id(&mut self, row_id: &str, column: usize, value: Option<String>) -> Gate {
        let display = self.row_index(row_id);
        let Some(column_name) = self.columns.get(column).map(|item| item.name.clone()) else {
            return Gate::Readonly;
        };
        let Some(inserted) = self.any_row(row_id).map(|row| row.inserted) else {
            return Gate::Readonly;
        };
        let draw_row = display.unwrap_or(usize::MAX);
        // 生成列由数据库算出：新增行与已有行都不能写。
        if self.column_generated(column) {
            return Gate::Readonly;
        }
        if inserted {
            // 新增行与修改行同一模型：用户输入进覆盖层，显示、预览和 INSERT 都只读这一份。
            // 覆盖层就是“用户显式赋过值”的记号（包括明确设成的 NULL）；新增行上的值不单独提交，
            // 所以没有提交编号，由那条 INSERT 带上。撤销这一步后格子自然回到“默认 / 未赋值”。
            let message = self.validation_message(column, value.as_deref());
            let gate = if message.is_some() { Gate::Validation } else { Gate::Writable };
            self.overlays.retain(|item| !(item.kind == "update" && item.row_id == row_id && item.column_name == column_name));
            self.revive_row(row_id);
            self.overlays.push(overlay(draw_row, row_id.to_owned(), column, column_name, value, gate, message.unwrap_or_default(), None, "update"));
            self.close_preview();
            return gate;
        }
        // 改回数据库里的原值就是撤销这一格的修改：不留一条“待提交”。否则 MySQL 对未变化的 UPDATE 报告影响 0 行，
        // 写入失败后用户把值改回原样重试会被当成“影响 0 行，已停止”。原值只是预览信封时不判定相等。
        if self.matches_source_value(row_id, column, value.as_deref()) {
            self.overlays.retain(|item| !(item.kind == "update" && item.row_id == row_id && item.column_name == column_name));
            self.close_preview();
            return self.gate_for_edit(display, column, value.as_deref());
        }
        let gate = self.gate_for_edit(display, column, value.as_deref());
        let message = match gate {
            Gate::Readonly => self.readonly_reason.clone(),
            Gate::Unlocated => "grid.status.unlocated".to_owned(),
            Gate::Validation => self.validation_message(column, value.as_deref()).unwrap_or_else(|| "grid.status.validation".to_owned()),
            Gate::Writable => String::new(),
            Gate::Execution => "grid.status.execution".to_owned(),
        };
        // 只读或无法定位的格子不制造“看起来已修改”的暂存；界面用 gate_text 解释原因。
        if !matches!(gate, Gate::Writable | Gate::Validation) {
            return gate;
        }
        self.seq += 1;
        let change_id = if gate == Gate::Writable { Some(format!("u:{}", self.seq)) } else { None };
        self.overlays.retain(|item| !(item.kind == "update" && item.row_id == row_id && item.column_name == column_name));
        self.revive_row(row_id);
        self.overlays.push(overlay(draw_row, row_id.to_owned(), column, column_name, value, gate, message, change_id, "update"));
        self.close_preview();
        gate
    }

    /// 已有行这一格从数据库读到的原值是否就是 `value`（不看暂存）。原值是长文本 / 二进制的预览信封时返回 false。
    fn matches_source_value(&self, row_id: &str, column: usize, value: Option<&str>) -> bool {
        let Some(row) = self.any_row(row_id).filter(|row| !row.inserted) else {
            return false;
        };
        let Some(original) = row.values.get(column) else {
            return false;
        };
        let type_name = self.columns.get(column).map(|item| item.type_name.as_str()).unwrap_or("");
        if original.as_deref().is_some_and(|text| crate::grid::preview_envelope(text, type_name, self.sheet_preview_bytes).is_some()) {
            return false;
        }
        original.as_deref() == value
    }

    /// 撤销最近一次暂存的修改（更新、插入或删除）。没有可撤销的内容时返回 false。
    pub fn undo_last_stage(&mut self) -> bool {
        let Some(last) = self.overlays.pop() else {
            return false;
        };
        // 批量暂存整批回退：同批的其它格子一起去掉，被它替换的旧暂存放回来。
        if let Some(batch) = last.batch {
            // 同一批里粘贴出来的新增行：行本身也跟着这一批一起撤掉。
            let mut rows: Vec<String> = self.overlays.iter().filter(|item| item.batch == Some(batch) && item.kind == "insert").map(|item| item.row_id.clone()).collect();
            if last.kind == "insert" {
                rows.push(last.row_id.clone());
            }
            if !rows.is_empty() {
                self.drop_inserted_rows(&rows);
                self.recompute();
            }
            self.overlays.retain(|item| item.batch != Some(batch));
            if let Some(index) = self.batches.iter().position(|(id, _)| *id == batch) {
                let (_, replaced) = self.batches.remove(index);
                // 按移除的逆序插回各自原下标，恢复批量暂存前的顺序，下一次撤销仍按原暂存顺序。
                for (position, item) in replaced.into_iter().rev() {
                    let position = position.min(self.overlays.len());
                    self.overlays.insert(position, item);
                }
            }
            self.reattach_overlays();
        }
        if last.kind == "insert" {
            if let Some(id) = last.change_id.as_deref() {
                self.source.retain(|item| item.id != id);
                self.overlays.retain(|item| item.row_id != last.row_id);
                self.recompute();
            }
        }
        self.prune_retained();
        self.close_preview();
        true
    }

    pub fn stage_insert(&mut self) -> Gate {
        if self.connection_read_only {
            // 只读连接：不新增暂存行，也不动表结构给出的原因。
            return Gate::Readonly;
        }
        if self.mode == GridMode::Query || !self.writable() {
            // 查询结果本身不能新增行：即使定位成功，也只读。原因要具体，不能退回一句"只读"。
            if self.readonly_reason.is_empty() {
                self.readonly_reason = "grid.readonly.queryResult".to_owned();
            }
            return Gate::Readonly;
        }
        // R2：有选中行时插在它下方，否则插在顶部；插入后焦点落在第一个可编辑列。
        let after = if self.selected { self.focused_row_id().map(str::to_owned) } else { None };
        let id = self.insert_blank_row(after.as_deref());
        self.recompute();
        self.close_preview();
        if let Some(row) = self.row_index(&id) {
            let column = self.first_editable_column();
            self.select(row, column, false);
            self.follow_focus();
        }
        Gate::Writable
    }

    /// 新增行里第一个用户要填的可见列：跳过自增、生成和不可写的列；都不行时取第一个可见列。
    pub fn first_editable_column(&self) -> usize {
        let visible = self.visible_columns();
        visible
            .iter()
            .copied()
            .find(|index| self.columns.get(*index).is_some_and(|column| column.editable && !column.auto && !column.generated))
            .or_else(|| visible.first().copied())
            .unwrap_or(0)
    }

    /// 在来源里放一条空的新增行并登记它的 INSERT 暂存：`after` 是插在哪一行下方，空时放在顶部。
    /// 不重算显示、不动选择，调用方自己收尾。返回新行 id。
    fn insert_blank_row(&mut self, after: Option<&str>) -> String {
        self.seq += 1;
        let id = format!("i:{}", self.seq);
        let values = vec![None; self.columns.len()];
        let position = after.and_then(|after| self.source.iter().position(|row| row.id == after)).map(|index| index + 1).unwrap_or(0);
        self.source.insert(position, Arc::new(GridRow { id: id.clone(), values, located: false, locator: Vec::new(), inserted: true }));
        // 有默认值、自增或生成的列先交给数据库：显示“默认 / 自动生成”而不是 NULL，INSERT 里不写。
        for column in self.columns.iter().filter(|column| column.auto || column.generated || column.default.is_some()) {
            self.pristine.insert((id.clone(), column.name.clone()));
        }
        // 新增行在筛选/查找下可能不在显示快照里，身份必须始终用新行自己的 id，
        // 不能退化成最后一行，否则预览会把别人的行当成新增内容。显示位置由 reattach_overlays 重新挂回。
        self.overlays.push(overlay(usize::MAX, id.clone(), 0, String::new(), None, Gate::Writable, String::new(), Some(id.clone()), "insert"));
        id
    }

    /// 把刚放进来、还没有任何值的新增行整行去掉（粘贴整次被拒绝时回滚用）。
    fn drop_inserted_rows(&mut self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        self.source.retain(|row| !ids.contains(&row.id));
        self.overlays.retain(|item| !ids.contains(&item.row_id));
        self.pristine.retain(|(row_id, _)| !ids.contains(row_id));
        self.cloned.retain(|row_id| !ids.contains(row_id));
    }

    pub fn stage_delete(&mut self, row: usize) -> Gate {
        if self.rows.get(row).is_some_and(|item| item.inserted) {
            let id = self.rows[row].id.clone();
            // 新增行上的批量值也挂在这一行上，行没了它们一起去掉。
            self.overlays.retain(|item| item.change_id.as_deref() != Some(id.as_str()) && item.row_id != id);
            self.cloned.retain(|item| item != &id);
            self.source.retain(|item| item.id != id);
            self.recompute();
            self.close_preview();
            return Gate::Writable;
        }
        // 删除针对整行，只需要判断行是否可定位，与具体列无关。
        let gate = if self.schema.as_ref().is_some_and(|schema| schema.kind != "table") || (self.mode == GridMode::Query && !self.writable()) {
            Gate::Readonly
        } else if self.row_unlocated(row) || self.schema.as_ref().is_some_and(|schema| schema.key.is_empty()) {
            Gate::Unlocated
        } else if !self.writable() {
            Gate::Readonly
        } else {
            Gate::Writable
        };
        // 只读或无法定位的行不接受删除暂存，也不该把网格标成未提交。
        if gate != Gate::Writable {
            return gate;
        }
        self.seq += 1;
        let row_id = self.rows.get(row).map(|item| item.id.clone()).unwrap_or_default();
        self.overlays.retain(|item| !(item.kind == "delete" && item.row_id == row_id));
        self.overlays.push(overlay(row, row_id, 0, String::new(), None, Gate::Writable, String::new(), Some(format!("d:{}", self.seq)), "delete"));
        self.close_preview();
        gate
    }

    pub fn overlay_message(&self, row: usize, column: usize) -> String {
        self.overlays
            .iter()
            .find(|item| item.row == row && item.column == column)
            .map(|item| item.message.clone())
            .unwrap_or_default()
    }

    /// 按稳定行 id 取这一格被拦下的暂存的原因（界面文案）。
    pub fn overlay_message_by_id(&self, row_id: &str, column: usize) -> String {
        let Some(name) = self.columns.get(column).map(|item| item.name.as_str()) else {
            return String::new();
        };
        self.overlays
            .iter()
            .find(|item| item.kind == "update" && item.row_id == row_id && item.column_name == name)
            .map(|item| if item.message.starts_with("grid.") { i18n::text(self.locale, &item.message) } else { item.message.clone() })
            .unwrap_or_default()
    }

    pub fn rejected_visible(&self) -> bool {
        self.overlays.iter().any(|item| item.gate != Gate::Writable) || !self.failures.is_empty()
    }

    pub fn open_preview(&mut self) -> Result<Vec<String>, String> {
        // 结果未知还没核对：再打开预览仍然先说这件事。
        self.commit_error = self.unverified.clone();
        let schema = self.schema.clone().ok_or_else(|| i18n::text(self.locale, "grid.status.readonly"))?;
        let staged = self.overlays.clone();
        let planned = staged
            .iter()
            .filter(|item| pending_change(item))
            .filter_map(|overlay| {
                let row = self.row_for(overlay)?;
                Some((
                    overlay.kind,
                    overlay.change_id.clone().unwrap_or_default(),
                    overlay.column_name.clone(),
                    overlay.value.clone(),
                    row.id.clone(),
                    row.locator.clone(),
                    row.values.clone(),
                ))
            })
            .collect::<Vec<_>>();
        let mut sql = Vec::new();
        let mut ids = Vec::new();
        for (kind, id, column_name, value, row_id, locator, values) in planned {
            let statement = match kind {
                "delete" => delete_sql(&schema, &pairs(&locator)),
                "insert" => {
                    let row = GridRow { id: row_id, values, located: false, locator: locator.clone(), inserted: true };
                    insert_sql(&schema, &self.insert_values(&row))
                }
                _ => update_sql(&schema, &[(column_name, cell_of(value))], &pairs(&locator)),
            };
            ids.push(id);
            sql.push(statement);
        }
        if sql.is_empty() {
            return Err(i18n::text(self.locale, "grid.commit.needPreview"));
        }
        self.preview_sql = sql.clone();
        self.preview_ids = ids;
        self.preview_open = true;
        Ok(sql)
    }

    pub fn preview_open(&self) -> bool {
        self.preview_open
    }

    pub fn preview_sql(&self) -> &[String] {
        &self.preview_sql
    }

    pub fn banner(&self) -> String {
        operation_banner(&self.target)
    }

    pub fn display_banner(&self) -> String {
        display_banner(&self.target, self.locale)
    }

    pub fn focus_cell(&self) -> Option<(usize, usize)> {
        if self.selected { Some(self.focus) } else { None }
    }

    pub fn sql_text(&self) -> &str {
        &self.sql
    }

    /// 整批写入在执行任何语句之前就被拒绝（事务已中止、连接断开、结构读取失败……）：
    /// 一条都没写进去，暂存全部保留为可重试；预览保持打开并在顶部说明原因。
    pub fn keep_failure(&mut self, message: &str) {
        let mut error = crate::grid::local_failure_info("");
        if message.starts_with("当前事务已中止") {
            error.category = crate::error_info::ErrorCategory::TransactionAborted;
        } else if message.starts_with("事务结果未知") {
            error.source = crate::error_info::FailureSource::Unknown;
        } else if message.contains("只读") || message.to_ascii_lowercase().contains("read-only") || message.to_ascii_lowercase().contains("read only") {
            error.source = crate::error_info::FailureSource::ReadOnly;
            error.category = crate::error_info::ErrorCategory::ReadOnly;
        }
        let failure = CommitFailure {
            statement: None,
            message: message.to_owned(),
            written: WrittenScope::Nothing,
            error: Some(error),
            row_id: None,
            column: None,
        };
        if self.preview_open {
            let _ = self.open_preview();
        }
        self.commit_error = Some(failure);
    }

    /// 写入任务中断：写没写进去无从得知，修改保留并上锁，等用户核对或刷新。
    pub fn keep_interrupted(&mut self) {
        let failure = CommitFailure::interrupted(self.locale);
        self.unverified = Some(failure.clone());
        if self.preview_open {
            let _ = self.open_preview();
        }
        self.commit_error = Some(failure);
    }

    /// 上一次写入结果未知，用户还没核对或刷新：这期间不能再次提交。
    pub fn outcome_unverified(&self) -> bool {
        self.unverified.is_some()
    }

    /// 用户核对过数据库，或已重新读取：可以再次提交。返回之前是否锁着。
    pub fn mark_verified(&mut self) -> bool {
        let locked = self.unverified.take().is_some();
        if locked {
            self.commit_error = None;
        }
        locked
    }

    /// 最近一次确认写入失败的说明；重新修改、取消或成功后清除。
    pub fn commit_error(&self) -> Option<&CommitFailure> {
        self.commit_error.as_ref()
    }

    /// 写入后的重读换掉了整页（会关掉预览）：部分失败的说明要跟着剩下的暂存重新打开，
    /// 失败语句、数据库错误和已写入范围都不能因为刷新而消失。
    pub fn reopen_failure(&mut self, failure: CommitFailure) {
        if self.open_preview().is_ok() {
            self.commit_error = Some(failure);
        }
    }

    pub fn cancel_preview(&mut self) {
        self.preview_open = false;
        self.commit_error = None;
    }

    /// 暂存每变一次都会关掉预览（预览里的 SQL 已经不是当前暂存）；顺带重算已显示的校验问题，
    /// 修正一格后红框和改动条上的问题数立刻跟着变。
    pub fn close_preview(&mut self) {
        self.preview_open = false;
        self.preview_sql.clear();
        self.preview_ids.clear();
        self.commit_error = None;
        self.refresh_problems();
    }

    /// 只有预览仍打开时才给出提交请求。调用方还必须把 confirmed 传给 application::grid::commit。
    pub fn confirm_request(&self) -> Result<crate::grid::commands::CommitRequest, String> {
        if self.outcome_unverified() {
            return Err(i18n::text(self.locale, "grid.commit.unverified"));
        }
        if !self.preview_open || self.preview_ids.is_empty() {
            return Err(i18n::text(self.locale, "grid.commit.needPreview"));
        }
        let changes = self.committable().into_iter().filter(|change| self.preview_ids.iter().any(|id| id == &change.id)).collect::<Vec<_>>();
        if changes.is_empty() {
            return Err(i18n::text(self.locale, "grid.commit.needPreview"));
        }
        Ok(crate::grid::commands::CommitRequest {
            table: self.table_ref(),
            changes,
            // 写回前的信封判断用读出这些值时的上限，和查看/复制/导出比较的是同一个值。
            preview_bytes: self.sheet_preview_bytes as u64,
        })
    }

    /// 把提交结果如实落回显示：成功项写回已读取行，失败项保留在原来的格子上并写明原因。
    pub fn apply_commit(&mut self, report: &CommitDto) {
        for step in &report.applied {
            let Some(index) = self.overlays.iter().position(|item| item.change_id.as_deref() == Some(step.id.as_str())) else {
                continue;
            };
            let applied = self.overlays.remove(index);
            match applied.kind {
                "insert" => self.settle_inserted_row(&applied.row_id),
                "delete" => {
                    self.source.retain(|row| row.id != applied.row_id);
                    self.rows.retain(|row| row.id != applied.row_id);
                    self.retained.retain(|row| row.id != applied.row_id);
                }
                _ => self.set_row_value(&applied.row_id, &applied.column_name, applied.value.clone()),
            }
        }
        // 失败的那条标成执行失败（格子红框 + 原因），但仍是待提交的暂存：修正或直接重试都会再次进预览。
        // 没执行到的其余暂存保持原样。
        let mut failed_row = None;
        let mut failed_column = None;
        if let Some(failed) = &report.failed {
            if let Some(overlay) = self.overlays.iter_mut().find(|item| item.change_id.as_deref() == Some(failed.id.as_str())) {
                overlay.gate = Gate::Execution;
                overlay.message = failed.message.clone();
                failed_row = Some(overlay.row_id.clone());
                failed_column = (!overlay.column_name.is_empty()).then(|| overlay.column_name.clone());
            } else {
                // 未知 id 没有对应格子，只记录失败本身，不在首格伪造一个值。
                self.failures.push((failed.id.clone(), failed.message.clone()));
            }
        }
        let failure = report.failed.as_ref().map(|failed| CommitFailure {
            statement: Some(failed.sql.clone()).filter(|sql| !sql.trim().is_empty()),
            message: failed.message.clone(),
            written: WrittenScope::of(report),
            error: Some(failed.error.clone()),
            row_id: failed_row,
            column: failed_column,
        });
        if WrittenScope::outcome_unknown(report) {
            self.unverified = Some(failure.clone().unwrap_or_else(|| CommitFailure {
                message: i18n::text(self.locale, "grid.commit.unknown"),
                ..CommitFailure::of_report(report)
            }));
        }
        self.prune_retained();
        // 提交之后剩下的暂存逐条撤销：批次里已有一部分写库，不能再按整批放回旧值。
        if !report.applied.is_empty() {
            self.batches.clear();
            for item in &mut self.overlays {
                item.batch = None;
            }
        }
        // 写库成功后原值可能已经变了：缓存的完整值和查看面板显示的状态都不能再用。
        self.invalidate_previews();
        self.close_preview();
        self.recompute();
        // 有一条被数据库拒绝：预览按剩下的暂存重建并保持打开，已成功的语句不再出现，
        // 顶部写明失败语句与数据库错误。
        if let Some(failure) = failure {
            let _ = self.open_preview();
            self.commit_error = Some(failure);
        }
    }

    /// 当前非新增数据行（语句/表返回的原始行）的内容指纹：用于拒绝把旧上下文套到新批次上。
    /// 只算稳定身份与数据内容；定位后补全的 target.table/schema 不参与（切回结果时它们可能尚未重跑 locate）。
    fn data_signature(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.mode.hash(&mut hasher);
        self.sql.hash(&mut hasher);
        self.target.connection_id.hash(&mut hasher);
        self.target.database.hash(&mut hasher);
        self.target.engine.hash(&mut hasher);
        for column in &self.columns {
            column.name.hash(&mut hasher);
        }
        for row in self.source.iter().filter(|row| !row.inserted) {
            row.id.hash(&mut hasher);
            for value in &row.values {
                value.hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    /// 抓取当前网格的完整编辑上下文：选择/活动格、滚动、查找、筛选草稿与已应用条件、排序、
    /// 列显隐/顺序/宽度/冻结、暂存覆盖层、保留行、校验/预检问题与失败状态。
    pub fn snapshot_context(&self) -> GridContextSnapshot {
        GridContextSnapshot {
            mode: self.mode,
            target: self.target.clone(),
            sql: self.sql.clone(),
            column_names: self.columns.iter().map(|column| column.name.clone()).collect(),
            data_signature: self.data_signature(),
            selected: self.selected,
            anchor_id: self.anchor_id.clone(),
            focus_id: self.focus_id.clone(),
            anchor: self.anchor,
            focus: self.focus,
            regions: self.regions.clone(),
            minus: self.minus.clone(),
            scroll: self.scroll,
            search: self.search.clone(),
            find_scope: self.find_scope,
            find_current: self.find_current,
            filters: self.filters.clone(),
            applied_filters: self.applied_filters.clone(),
            filter_mode: self.filter_mode,
            filter_sql: self.filter_sql.clone(),
            generated_sql: self.generated_sql.clone(),
            applied: self.applied,
            applied_sql: self.applied_sql.clone(),
            filter_error: self.filter_error.clone(),
            filter_hint: self.filter_hint.clone(),
            sort: self.sort.clone(),
            hidden: self.hidden.clone(),
            column_order: self.column_order.clone(),
            frozen: self.frozen.clone(),
            user_widths: self.user_widths.clone(),
            columns: self.columns.clone(),
            schema: self.schema.as_ref().map(TableSchemaSnapshot::of),
            foreign_keys: self.keys.clone(),
            row_locations: self
                .source
                .iter()
                .filter(|row| !row.inserted)
                .map(|row| (row.id.clone(), row.located, row.locator.clone()))
                .collect(),
            overlays: self.overlays.clone(),
            retained: self.retained.clone(),
            inserted_rows: self
                .source
                .iter()
                .enumerate()
                .filter(|(_, row)| row.inserted)
                .map(|(index, row)| (index, Arc::clone(row)))
                .collect(),
            failures: self.failures.clone(),
            cloned: self.cloned.clone(),
            pristine: self.pristine.clone(),
            batches: self.batches.clone(),
            seq: self.seq,
            problems: self.problems.clone(),
            problems_shown: self.problems_shown,
            commit_error: self.commit_error.clone(),
            unverified: self.unverified.clone(),
            preview_open: self.preview_open,
            preview_sql: self.preview_sql.clone(),
            preview_ids: self.preview_ids.clone(),
            query_located: self.query_located,
            readonly_reason: self.readonly_reason.clone(),
        }
    }

    /// 把快照恢复回当前网格。目标、语句、列清单或数据内容不同则拒绝，避免把旧上下文
    /// 重新解释到另一份结果上；拒绝时当前状态完全不动。
    /// 查询结果定位后补全的 target.table/schema 属于同一结果的元数据：不参与稳定身份比较，
    /// 恢复时按快照还原，保证离线/未重跑定位也能保持正确表名与可写/可解锁状态。
    pub fn restore_context(&mut self, snapshot: &GridContextSnapshot) -> bool {
        let target_matches = self.mode == snapshot.mode
            && self.target.connection_id == snapshot.target.connection_id
            && self.target.database == snapshot.target.database
            && self.target.engine == snapshot.target.engine
            && (self.mode != GridMode::Table
                || (self.target.schema == snapshot.target.schema && self.target.table == snapshot.target.table));
        if !target_matches
            || self.sql != snapshot.sql
            || self.columns.len() != snapshot.column_names.len()
            || self.columns.iter().zip(&snapshot.column_names).any(|(column, name)| column.name != *name)
            || self.data_signature() != snapshot.data_signature
        {
            return false;
        }
        // 暂存引用的行必须仍能在这份结果（或快照自己保留的新增/保留行）里找到；找不到就是过期快照。
        let known_ids: HashSet<&str> = self
            .source
            .iter()
            .filter(|row| !row.inserted)
            .map(|row| row.id.as_str())
            .chain(snapshot.inserted_rows.iter().map(|(_, row)| row.id.as_str()))
            .chain(snapshot.retained.iter().map(|row| row.id.as_str()))
            .collect();
        if snapshot.overlays.iter().any(|overlay| !overlay.row_id.is_empty() && !known_ids.contains(overlay.row_id.as_str())) {
            return false;
        }
        if snapshot.overlays.iter().any(|overlay| !overlay.column_name.is_empty() && !snapshot.column_names.iter().any(|name| name == &overlay.column_name)) {
            return false;
        }
        // 定位后补全的真实表名/模式、结构与列编辑元数据：切换回来即使后台 locate 尚未重跑也能继续编辑/提交。
        if !snapshot.target.schema.is_empty() {
            self.target.schema = snapshot.target.schema.clone();
        }
        if !snapshot.target.table.is_empty() {
            self.target.table = snapshot.target.table.clone();
        }
        self.columns = snapshot.columns.clone();
        self.schema = snapshot.schema.as_ref().map(TableSchemaSnapshot::restore);
        self.keys = snapshot.foreign_keys.clone();
        for row in self.source.iter_mut().filter(|row| !row.inserted) {
            if let Some((_, located, locator)) = snapshot.row_locations.iter().find(|(id, _, _)| id == &row.id) {
                let row = Arc::make_mut(row);
                row.located = *located;
                row.locator = locator.clone();
            }
        }
        // 列状态。
        self.hidden = snapshot.hidden.clone();
        self.column_order = snapshot.column_order.clone();
        self.frozen = snapshot.frozen.clone();
        self.user_widths = snapshot.user_widths.clone();
        // 查找、筛选、排序。
        self.search = snapshot.search.clone();
        self.find_scope = snapshot.find_scope;
        self.filters = snapshot.filters.clone();
        self.applied_filters = snapshot.applied_filters.clone();
        self.filter_mode = snapshot.filter_mode;
        self.filter_sql = snapshot.filter_sql.clone();
        self.generated_sql = snapshot.generated_sql.clone();
        self.applied = snapshot.applied;
        self.applied_sql = snapshot.applied_sql.clone();
        self.filter_error = snapshot.filter_error.clone();
        self.filter_hint = snapshot.filter_hint.clone();
        self.sort = snapshot.sort.clone();
        // 暂存与新增行。
        self.source.retain(|row| !row.inserted);
        let mut inserted = snapshot.inserted_rows.clone();
        inserted.sort_by_key(|(index, _)| *index);
        for (index, row) in inserted {
            let position = index.min(self.source.len());
            self.source.insert(position, row);
        }
        self.retained = snapshot.retained.clone();
        self.overlays = snapshot.overlays.clone();
        self.failures = snapshot.failures.clone();
        self.cloned = snapshot.cloned.clone();
        self.pristine = snapshot.pristine.clone();
        self.batches = snapshot.batches.clone();
        self.seq = snapshot.seq;
        self.commit_error = snapshot.commit_error.clone();
        self.unverified = snapshot.unverified.clone();
        self.preview_open = snapshot.preview_open;
        self.preview_sql = snapshot.preview_sql.clone();
        self.preview_ids = snapshot.preview_ids.clone();
        self.query_located = snapshot.query_located;
        self.readonly_reason = snapshot.readonly_reason.clone();
        self.problems = snapshot.problems.clone();
        self.problems_shown = snapshot.problems_shown;
        self.recompute();
        // 重算会收拢非连续选区并重置滚动；这里按快照恢复完整选择与滚动位置。
        self.selected = snapshot.selected;
        self.anchor_id = snapshot.anchor_id.clone();
        self.focus_id = snapshot.focus_id.clone();
        self.anchor = snapshot.anchor;
        self.focus = snapshot.focus;
        self.regions = snapshot.regions.clone();
        self.minus = snapshot.minus.clone();
        self.region_drag = None;
        self.scroll = snapshot.scroll;
        self.find_current = snapshot.find_current.filter(|index| *index < self.find_hits.len());
        self.clamp_scroll();
        true
    }

    pub fn column_names(&self) -> Vec<String> {
        self.columns.iter().map(|column| column.name.clone()).collect()
    }

    pub fn column_count(&self) -> usize {
        self.columns.len()
    }

    pub fn column_name(&self, column: usize) -> Option<&str> {
        self.columns.get(column).map(|item| item.name.as_str())
    }

    /// 这一格现在的文字：暂存的新值优先，其次是读到的原值；只有预览、NULL 或占位时为空。
    pub fn current_text(&self, row: usize, column: usize) -> Option<String> {
        let item = self.rows.get(row)?;
        if self.row_needs_full(item, column) {
            return self.full_text_at(row, column).flatten();
        }
        self.value_in_row(item, column).flatten().map(str::to_owned)
    }

    /// 列的声明类型；记录视图把它写在列名旁边。
    pub fn column_type(&self, column: usize) -> Option<&str> {
        self.columns.get(column).map(|item| item.type_name.as_str())
    }

    pub fn exchange_stamp(&self) -> (u64, usize, u64, bool) {
        (self.sheet_serial, self.source.len(), self.export_revision, self.has_more_rows())
    }

    pub fn exchange_metadata(&self) -> (Option<TableRef>, Vec<String>, bool) {
        let table = if self.target.connection_id.is_empty() || self.target.table.is_empty() { None } else { Some(self.table_ref()) };
        (table, self.column_names(), self.has_more_rows())
    }

    /// 当前已读取的表、列和行。没有连接或表名时不给出导入目标。
    #[allow(clippy::type_complexity)]
    pub fn exchange_sheet(&self) -> (Option<TableRef>, Vec<String>, Vec<Vec<Option<String>>>, bool) {
        let table = if self.target.connection_id.is_empty() || self.target.table.is_empty() { None } else { Some(self.table_ref()) };
        // 暂存的新增行还没写进数据库，交换与导出都不能把它们当成已读取内容。
        // 已经读到完整值的格子交原值；仍是预览的格子交给导出前的形状检查挡住。
        let names = self.column_names();
        let rows = self
            .source
            .iter()
            .filter(|row| !row.inserted)
            .map(|row| {
                row.values
                    .iter()
                    .enumerate()
                    .map(|(index, value)| match names.get(index) {
                        Some(name) => match self.full_state(&row.id, name) {
                            Some(FullState::Ready(full)) => full.clone(),
                            _ => value.clone(),
                        },
                        None => value.clone(),
                    })
                    .collect()
            })
            .collect();
        (table, names, rows, self.has_more_rows())
    }

    pub fn rendered_labels(&self) -> Vec<Vec<String>> {
        let (start, end) = self.visible_bounds();
        (start..end).map(|row| self.sheet_line(row)).collect()
    }

    /// 自适应列宽只保留最长的 64 项；相同字符数保持行顺序，与稳定排序后取前 64 项一致。
    pub fn fit_column_labels(&self, column: usize) -> Vec<String> {
        if column >= self.columns.len() {
            return Vec::new();
        }
        let mut candidates: Vec<(usize, String)> = Vec::with_capacity(65);
        for row in 0..self.rows.len() {
            let text = self.cell_label(row, column);
            let length = text.chars().count();
            let index = candidates.partition_point(|(other, _)| *other >= length);
            if index < 64 {
                candidates.insert(index, (length, text));
                candidates.truncate(64);
            }
        }
        candidates.into_iter().map(|(_, text)| text).collect()
    }

    /// 换了目标表又读失败时丢弃上一张表的快照，避免旧行被当成新表的数据导出。
    /// 同一张表的刷新/追加失败不走这里，走 keep_after_failure。
    pub fn drop_stale_sheet(&mut self) {
        self.columns.clear();
        self.source.clear();
        self.rows.clear();
        self.schema = None;
        self.full_count = None;
        self.truncated = false;
        self.reset_filter_state();
        self.search.clear();
        self.find_scope = FindScope::Loaded;
        self.sort = None;
        self.selected = false;
        self.invalidate_previews();
        self.keys.clear();
        self.scroll = 0;
        self.hidden.clear();
        self.frozen = None;
        self.retained.clear();
        self.read_failure = None;
        self.target_changed = false;
        self.close_preview();
    }

    /// 已读取的服务器行数；未提交的新增行不计入分页偏移。
    pub fn source_len(&self) -> usize {
        self.source.iter().filter(|row| !row.inserted).count()
    }

    /// 测试用：只改声明的完整行数，模拟服务器上还有没读到的行。
    #[cfg(test)]
    pub fn set_total_rows_for_test(&mut self, total: i64) {
        self.full_count = Some(total);
        self.truncated = self.page_offset().saturating_add(self.source_len() as u64) < total.max(0) as u64;
    }

    pub fn set_full_count(&mut self, count: Option<i64>) { self.full_count = count.filter(|count| *count >= 0); }

    pub fn has_more_rows(&self) -> bool {
        // 是否还有页以最近一次服务器的 limit+1 探测为准，不能被过期计数驱动循环续读。
        self.truncated
    }

    /// 追加下一页。只对表数据成立；查询结果延续由查询页自己负责，网格不重新执行 SQL。
    /// 已经读到的稳定行 id 不再追加第二份，返回真正新增的行数。
    pub fn append_page(&mut self, rows: Vec<GridRow>, full_count: Option<i64>, truncated: bool) -> usize {
        if self.mode != GridMode::Table {
            return 0;
        }
        // 新旧两批行都由数据库按它筛过的条件，才不用本地再筛。
        let reading = std::mem::take(&mut self.reading_filters);
        self.served_filters.retain(|draft| reading.contains(draft));
        let mut added = 0;
        let mut ids: HashSet<String> = self.source.iter().map(|row| row.id.clone()).collect();
        for row in rows {
            if !ids.insert(row.id.clone()) {
                continue;
            }
            self.source.push(Arc::new(row));
            added += 1;
        }
        if full_count.is_some() {
            self.full_count = full_count;
        }
        self.truncated = truncated;
        self.read_failure = None;
        let scroll = self.scroll;
        // 选择按行 id 重新挂回，不按刚才的显示行号硬塞回去。
        self.recompute();
        self.scroll = scroll;
        self.clamp_scroll();
        added
    }

    /// 整行复制：按焦点行的稳定 id 找到当前显示行，再按逻辑列顺序取全部列。
    /// 复制不改变选择，排序、筛选或翻页后仍对应同一行。
    pub fn copy_row(&mut self) -> String {
        self.copy_scope(CopyScope::Row, false)
    }

    pub fn copy_row_sql(&mut self) -> String {
        self.copy_scope(CopyScope::Row, true)
    }

    /// 整列复制：列按列名定位，视觉重排不改变逻辑列顺序。
    pub fn copy_column(&mut self) -> String {
        self.copy_scope(CopyScope::Column, false)
    }

    pub fn copy_column_sql(&mut self) -> String {
        self.copy_scope(CopyScope::Column, true)
    }

    /// 当前格复制：一格 TSV / 一格 SQL 字面量，与矩形选择的输入一致。
    pub fn copy_cell(&mut self) -> String {
        self.copy_scope(CopyScope::Cell, false)
    }

    pub fn copy_cell_sql(&mut self) -> String {
        self.copy_scope(CopyScope::Cell, true)
    }

    fn copy_scope(&mut self, scope: CopyScope, sql: bool) -> String {
        let Some(points) = self.scope_points(scope) else {
            return String::new();
        };
        if self.missing_full(&points) {
            return String::new();
        }
        if sql {
            self.sql_grid(&points)
        } else {
            self.tsv_grid(&points)
        }
    }

    /// 复制范围展开成显示行列：行取全部逻辑列，列取全部已读取行，格只取一格。
    fn scope_points(&self, scope: CopyScope) -> Option<Vec<(usize, usize)>> {
        let (row, column) = self.focus_cell()?;
        let points = match scope {
            CopyScope::Cell => vec![(row, column)],
            CopyScope::Row => (0..self.columns.len()).map(|column| (row, column)).collect(),
            CopyScope::Column => (0..self.rows.len()).map(|row| (row, column)).collect(),
        };
        Some(points)
    }

    /// WHERE 复制：行用稳定定位列（没有定位列时退回全部列），列用该列在选区里的
    /// 去重值集合；条件里的列名来自列身份，不依赖当前显示位置。
    pub fn copy_where(&mut self, scope: CopyScope) -> String {
        self.where_text(scope)
    }

    pub fn where_text(&self, scope: CopyScope) -> String {
        let Some((row, column)) = self.focus_cell() else {
            return String::new();
        };
        let cells = self.action_cells(match scope {
            CopyScope::Cell => GridAction::WhereCell,
            CopyScope::Row => GridAction::WhereRow,
            CopyScope::Column => GridAction::WhereColumn,
        });
        if self.missing_full(&cells) {
            return String::new();
        }
        let conditions = match scope {
            CopyScope::Cell => self.cell_conditions(row, column),
            CopyScope::Row => self.row_conditions(row),
            CopyScope::Column => self.column_conditions(column),
        };
        if conditions.is_empty() {
            return String::new();
        }
        format!("WHERE {}", conditions.join(" AND "))
    }

    fn cell_conditions(&self, row: usize, column: usize) -> Vec<String> {
        self.condition(row, column).into_iter().collect()
    }

    fn row_conditions(&self, row: usize) -> Vec<String> {
        let locator = self.rows.get(row).map(|item| item.locator.clone()).unwrap_or_default();
        if !locator.is_empty() {
            let conditions = locator
                .iter()
                .filter_map(|(name, value)| {
                    let column = self.columns.iter().position(|item| item.name == *name)?;
                    Some(self.condition_with(column, value.clone()))
                })
                .collect::<Vec<_>>();
            if !conditions.is_empty() {
                return conditions;
            }
        }
        (0..self.columns.len()).filter_map(|column| self.condition(row, column)).collect()
    }

    fn column_conditions(&self, column: usize) -> Vec<String> {
        let Some(name) = self.columns.get(column).map(|item| item.name.clone()) else {
            return Vec::new();
        };
        let mut values: Vec<String> = Vec::new();
        let mut has_null = false;
        for (row, cell_column) in self.selection() {
            if cell_column != column {
                continue;
            }
            match self.original(row, column) {
                Some(None) => has_null = true,
                Some(Some(text)) if !values.contains(&text) => values.push(text),
                _ => {}
            }
        }
        let ident = self.ident(&name);
        let origin = self.columns.get(column);
        let mut clauses = Vec::new();
        if !values.is_empty() {
            let literals = values.iter().map(|value| self.literal(origin, Some(value.clone()))).collect::<Vec<_>>();
            clauses.push(format!("{ident} IN ({})", literals.join(", ")));
        }
        if has_null {
            clauses.push(format!("{ident} IS NULL"));
        }
        if clauses.len() > 1 {
            vec![format!("({})", clauses.join(" OR "))]
        } else {
            clauses
        }
    }

    fn condition(&self, row: usize, column: usize) -> Option<String> {
        let value = self.original(row, column)?;
        Some(self.condition_with(column, value))
    }

    fn condition_with(&self, column: usize, value: Option<String>) -> String {
        let name = self.columns.get(column).map(|item| item.name.clone()).unwrap_or_default();
        let ident = self.ident(&name);
        match value {
            None => format!("{ident} IS NULL"),
            Some(text) => format!("{ident} = {}", self.literal(self.columns.get(column), Some(text))),
        }
    }

    /// 条件里的列名带表名前缀（有结构证明时），并按目标引擎引用。
    fn ident(&self, name: &str) -> String {
        let engine = crate::adapters::registry::grid_engine(&self.target.engine);
        match &self.schema {
            Some(schema) => format!("{}.{}", qualified_name(schema), quote_ident(engine, name)),
            None => quote_ident(engine, name),
        }
    }

    fn literal(&self, column: Option<&GridColumn>, value: Option<String>) -> String {
        let engine = crate::adapters::registry::grid_engine(&self.target.engine);
        sql_cell(engine, column.map(domain_column).as_ref(), &cell_of(value))
    }

    pub fn filter_focused_value(&mut self) {
        let Some((row, column)) = self.focus_cell() else {
            return;
        };
        let Some(name) = self.columns.get(column).map(|item| item.name.clone()) else {
            return;
        };
        // 按值筛选同样要原值：预览信封不能变成一条针对截断文本的条件。
        match self.original(row, column).unwrap_or(None) {
            None => self.set_filter(&name, "null", ""),
            Some(text) if text.is_empty() => self.set_filter(&name, "empty", ""),
            Some(text) => self.set_filter(&name, "eq", &text),
        }
    }

    /// 排除焦点格的值：NULL 排除为“非空”，其余为“不等于”。同样按原值，不用截断的预览。
    pub fn filter_focused_value_excluded(&mut self) {
        let Some((row, column)) = self.focus_cell() else {
            return;
        };
        let Some(name) = self.columns.get(column).map(|item| item.name.clone()) else {
            return;
        };
        match self.original(row, column).unwrap_or(None) {
            None => self.set_filter(&name, "notnull", ""),
            Some(text) => self.set_filter(&name, "ne", &text),
        }
    }

    fn sheet_line(&self, row: usize) -> Vec<String> {
        let mut line = vec![self.row_number(row)];
        line.extend((0..self.columns.len()).map(|column| self.cell_label(row, column)));
        line
    }

    /// 这一行（按稳定 id）是不是还没提交的新增行。
    pub fn row_inserted_by_id(&self, row_id: &str) -> bool {
        self.any_row(row_id).is_some_and(|row| row.inserted)
    }

    /// 这一显示行是不是还没提交的新增行。
    pub fn row_inserted(&self, row: usize) -> bool {
        self.rows.get(row).is_some_and(|item| item.inserted)
    }

    pub fn row_number(&self, row: usize) -> String {
        if self.rows.get(row).is_some_and(|item| item.inserted) {
            // R2：新增行的行号区直接写“新”，和整行底色、左侧色条一起一眼可辨。
            i18n::text(self.locale, "grid.row.new")
        } else {
            (self.offset as usize + row + 1).to_string()
        }
    }

    /// 暂存只认稳定身份：行按 id、列按列名挂回当前显示位置。
    fn reattach_overlays(&mut self) {
        let column_names: Vec<String> = self.columns.iter().map(|column| column.name.clone()).collect();
        let row_ids: Vec<String> = self.rows.iter().map(|row| row.id.clone()).collect();
        for item in &mut self.overlays {
            if !item.column_name.is_empty() {
                if let Some(index) = column_names.iter().position(|name| name == &item.column_name) {
                    item.column = index;
                }
            }
            item.row = if item.row_id.is_empty() { usize::MAX } else { row_ids.iter().position(|id| id == &item.row_id).unwrap_or(usize::MAX) };
        }
    }

    fn any_row(&self, row_id: &str) -> Option<&GridRow> {
        self.shared_row(row_id).map(Arc::as_ref)
    }

    fn shared_row(&self, row_id: &str) -> Option<&Arc<GridRow>> {
        self.rows
            .iter()
            .find(|row| row.id == row_id)
            .or_else(|| self.source.iter().find(|row| row.id == row_id))
            .or_else(|| self.retained.iter().find(|row| row.id == row_id))
    }

    fn row_for(&self, overlay: &Overlay) -> Option<&GridRow> {
        self.any_row(&overlay.row_id)
    }

    /// 行离开当前读取窗口时，把仍被暂存引用的行留在 retained，预览和提交仍能定位它。
    fn retain_staged_rows(&mut self) {
        let mut keep = Vec::new();
        for overlay in &self.overlays {
            if overlay.change_id.is_none() {
                continue;
            }
            if let Some(row) = self.shared_row(&overlay.row_id) {
                if !keep.iter().any(|item: &Arc<GridRow>| item.id == row.id) {
                    keep.push(row.clone());
                }
            }
        }
        self.retained = keep;
    }

    /// 新增行已经写进数据库：它不再是待提交的新增，但也不能从网格里消失。
    /// 把用户赋的值落到行上，转成普通的已读取行；数据库给的值（默认、自增）还不知道，
    /// 也没有定位列，所以在重读之前保持不可定位（只读），表模式随后的重读会换成数据库里的真实行。
    fn settle_inserted_row(&mut self, row_id: &str) {
        let assigned: Vec<(String, Option<String>)> = self
            .overlays
            .iter()
            .filter(|item| item.row_id == row_id && item.kind == "update")
            .map(|item| (item.column_name.clone(), item.value.clone()))
            .collect();
        let names: Vec<String> = self.columns.iter().map(|column| column.name.clone()).collect();
        if !self.source.iter().any(|row| row.id == row_id) {
            if let Some(row) = self.retained.iter().find(|row| row.id == row_id).cloned() {
                self.source.push(row);
            }
        }
        for row in self.source.iter_mut().chain(self.rows.iter_mut()).filter(|row| row.id == row_id) {
            let row = Arc::make_mut(row);
            row.inserted = false;
            row.located = false;
            row.locator.clear();
            for (name, value) in &assigned {
                if let Some(slot) = names.iter().position(|item| item == name).and_then(|index| row.values.get_mut(index)) {
                    *slot = value.clone();
                }
            }
        }
        self.retained.retain(|row| row.id != row_id);
        // 新增行上没有提交编号的批量值已经随 INSERT 写入，不能留下来冒充未提交。
        self.overlays.retain(|item| item.row_id != row_id);
        self.cloned.retain(|item| item != row_id);
        self.pristine.retain(|(id, _)| id != row_id);
    }

    fn prune_retained(&mut self) {
        self.retained.retain(|row| self.overlays.iter().any(|overlay| overlay.row_id == row.id));
    }

    /// 提交成功后把新值写回三个行来源，界面不再显示提交前的旧值。
    fn set_row_value(&mut self, row_id: &str, column_name: &str, value: Option<String>) {
        let Some(column) = self.columns.iter().position(|item| item.name == column_name) else {
            return;
        };
        for row in self.source.iter_mut().chain(self.rows.iter_mut()).chain(self.retained.iter_mut()).filter(|row| row.id == row_id) {
            let row = Arc::make_mut(row);
            if let Some(slot) = row.values.get_mut(column) {
                *slot = value.clone();
            }
            if let Some(slot) = row.locator.iter_mut().find(|(name, _)| name == column_name) {
                slot.1 = value.clone();
            }
        }
    }

    fn recompute(&mut self) {
        self.prune_display();
        let mut rows = self.source.clone();
        // 直接 SQL 条件已经由服务器筛过，这里不再套用可视化条件（它们不是当前来源）。
        let visual = self.applied == FilterSource::Visual;
        let applied = if visual { self.applied_filters.len() } else { 0 };
        // 已读取范围的查找只高亮不筛行（R4）；服务器范围的关键字是整表筛选，行已经由服务器筛过。
        let server_search = self.find_scope == FindScope::Server && !self.search.is_empty();
        let filtering = server_search || applied > 0 || self.sort.is_some();
        // 还在编辑、没有应用的草稿不改变可见行；非法条件也不改变可见行，
        // 否则一个漏填的上界会让整张表突然变空。
        let drafts: Vec<FilterDraft> = if visual {
            self.applied_filters.iter().filter(|draft| !self.served_filters.contains(draft) && self.compile_draft(draft).is_ok()).cloned().collect()
        } else {
            Vec::new()
        };
        if !drafts.is_empty() {
            let indices: Vec<Option<usize>> = drafts.iter().map(|draft| self.columns.iter().position(|item| item.name == draft.column)).collect();
            rows.retain(|row| {
                drafts.iter().zip(indices.iter()).all(|(draft, index)| match index {
                    Some(index) => draft_matches(row.values.get(*index).and_then(|value| value.as_deref()), self.columns.get(*index), draft),
                    None => false,
                })
            });
        }
        if let Some((column, descending)) = &self.sort {
            if let Some(index) = self.columns.iter().position(|item| item.name == *column) {
                let numeric = self.columns.get(index).is_some_and(|item| matches!(value_family(&item.type_name), ValueFamily::Integer | ValueFamily::Decimal | ValueFamily::Float));
                rows.sort_by(|left, right| {
                    let order = compare_cell(left.values.get(index).and_then(|value| value.as_deref()), right.values.get(index).and_then(|value| value.as_deref()), numeric);
                    if *descending { order.reverse() } else { order }
                });
            }
        }
        self.rows = rows;
        self.scope = if filtering { RangeScope::LoadedSubset } else { RangeScope::Fetched };
        self.scroll = 0;
        self.reattach_overlays();
        self.reattach_selection();
        // 重排后让焦点行仍在可见范围内；选择被筛掉时退回顶部。
        if let Some((focus, _)) = self.focus_cell() {
            let (start, end) = self.visible_bounds();
            if focus < start || focus >= end {
                self.scroll = focus;
            }
        }
        self.clamp_scroll();
        // 重排后不再存在的行不能留着它的完整值；查看面板也跟着关闭。
        self.prune_full();
        // 行序或行集合变了：查找命中的显示行号跟着重算。
        self.view_serial = self.view_serial.wrapping_add(1);
        self.refresh_find();
    }

    /// 选择的锚点和焦点按行 id 找回；原来那一行真的消失时才清空选择。
    fn reattach_selection(&mut self) {
        if !self.selected {
            self.anchor_id.clear();
            self.focus_id.clear();
            self.regions.clear();
            self.minus.clear();
            self.region_drag = None;
            return;
        }
        // 区域和洞按显示行号记：重排、筛选换行后行号已经不是同一批人，
        // 无法按行身份还原，收拢成主矩形。主矩形按 id 重新定位。
        self.regions.truncate(1);
        self.minus.clear();
        self.region_drag = None;
        let anchor = self.row_index(&self.anchor_id);
        let focus = self.row_index(&self.focus_id);
        match (anchor, focus) {
            (Some(anchor), Some(focus)) => {
                self.anchor.0 = anchor;
                self.focus.0 = focus;
            }
            (None, Some(focus)) => {
                self.anchor = (focus, self.anchor.1);
                self.focus.0 = focus;
            }
            (Some(_), None) | (None, None) => {
                self.clear_selection();
                return;
            }
        }
        let last_column = self.columns.len().saturating_sub(1);
        self.anchor.1 = self.anchor.1.min(last_column);
        self.focus.1 = self.focus.1.min(last_column);
        self.regions = vec![rect_of(self.anchor, self.focus)];
    }

    fn clamp_scroll(&mut self) {
        if self.rows.is_empty() {
            self.scroll = 0;
            return;
        }
        let max = self.rows.len().saturating_sub(1);
        self.scroll = self.scroll.min(max);
    }

    /// 选择展开成显示行列：各区域并起来、去掉减选的洞，按行优先排序。
    /// 复制、WHERE、批量动作和统计都读它，因此非连续选择在任何入口都是同一组格子。
    fn selection(&self) -> Vec<(usize, usize)> {
        if !self.selected || self.rows.is_empty() || self.columns.is_empty() {
            return Vec::new();
        }
        let mut points: BTreeSet<(usize, usize)> = BTreeSet::new();
        for (row_start, column_start, row_end, column_end) in self.regions.iter().copied() {
            for row in row_start..=row_end.min(self.rows.len() - 1) {
                for column in column_start..=column_end.min(self.columns.len() - 1) {
                    if !self.minus.iter().any(|hole| rect_has(*hole, row, column)) {
                        points.insert((row, column));
                    }
                }
            }
        }
        points.into_iter().collect()
    }

    /// 选区的复制块：参与的行（升序）、最小列、最大列。表头、TSV 和导出都按这个块对齐，
    /// 非连续选择里没选中的格子留空，块因此始终是矩形的。
    pub fn selection_block(&self) -> Option<(Vec<usize>, usize, usize)> {
        let points = self.selection();
        let first = *points.first()?;
        let mut rows: Vec<usize> = Vec::new();
        let mut last = usize::MAX;
        let (mut column_start, mut column_end) = (first.1, first.1);
        for (row, column) in points.iter().copied() {
            if row != last {
                rows.push(row);
                last = row;
            }
            column_start = column_start.min(column);
            column_end = column_end.max(column);
        }
        Some((rows, column_start, column_end))
    }

    /// 行内当前值（含暂存修改），按显示位置读取；越界返回 None。
    fn value_at(&self, row: usize, column: usize) -> Option<Option<String>> {
        if let Some(overlay) = self.overlay_at(row, column).filter(|item| item.kind == "update") {
            return Some(overlay.value.clone());
        }
        self.rows.get(row).and_then(|item| item.values.get(column).cloned())
    }

    /// 复制、导出和 WHERE 用的原值：已读到完整值时用它，预览信封绝不当原值。
    fn original(&self, row: usize, column: usize) -> Option<Option<String>> {
        if self.needs_full(row, column) {
            return self.full_text_at(row, column);
        }
        self.value_at(row, column)
    }

    /// 这些格子里还有只是预览、没有原值的：动作必须停下来先读完整值。
    fn missing_full(&self, points: &[(usize, usize)]) -> bool {
        points
            .iter()
            .any(|(row, column)| self.needs_full(*row, *column) && self.full_text_at(*row, *column).is_none())
    }

    fn tsv_field(&self, row: usize, column: usize) -> String {
        // 新增行里仍交给数据库给值的格子（默认/自动生成）还没有值：复制为空文本，
        // 既不写成 NULL（它提交后未必是 NULL），也不写“默认”这类界面标签。
        if self.pristine_cell(row, column).is_some() {
            return String::new();
        }
        match self.original(row, column) {
            Some(Some(text)) if text == "NULL" => quote_tsv(&text, true),
            Some(Some(text)) => quote_tsv(&text, false),
            // 数据库 NULL 的显示文本来自设置；字符串 "NULL" 仍然强制加引号。
            _ => self.null_copy.clone(),
        }
    }

    fn overlay_at(&self, row: usize, column: usize) -> Option<&Overlay> {
        self.overlays.iter().find(|item| item.row == row && item.column == column && item.kind == "update")
    }

    /// 结构上是否允许写这一格：不看已存值，所以预览信封里的旧值仍可被替换。
    fn structural_gate(&self, row: Option<usize>, column: usize) -> Gate {
        if row.is_some_and(|row| self.rows.get(row).is_some_and(|item| item.inserted)) {
            return if self.column_generated(column) { Gate::Readonly } else { Gate::Writable };
        }
        let query_waiting = self.mode == GridMode::Query && !self.writable() && self.readonly_reason != "grid.status.unlocated";
        if query_waiting || self.schema.as_ref().is_some_and(|schema| schema.kind != "table") {
            return Gate::Readonly;
        }
        if row.is_some_and(|row| self.row_unlocated(row)) || self.schema.as_ref().is_some_and(|schema| schema.key.is_empty()) {
            return Gate::Unlocated;
        }
        if !self.writable() || self.columns.get(column).is_none() {
            return Gate::Readonly;
        }
        if self.mode == GridMode::Query && self.columns.get(column).is_some_and(|item| !item.editable) {
            return Gate::Readonly;
        }
        if self.column_generated(column) {
            return Gate::Readonly;
        }
        Gate::Writable
    }

    fn gate_for_edit(&self, row: Option<usize>, column: usize, value: Option<&str>) -> Gate {
        match self.structural_gate(row, column) {
            Gate::Writable if self.validation_message(column, value).is_some() => Gate::Validation,
            other => other,
        }
    }

    /// 暂存前的写回校验和查看/复制/WHERE/导出/commit 用同一个上限：
    /// 上限来自读出这份行列时的 preview_kb，协议形状但确实没被截断的文本因此还能保存。
    /// 编辑框提交前的类型检查：与暂存校验同一套规则，给出不能暂存的原因。
    pub fn edit_problem(&self, column: usize, value: Option<&str>) -> Option<String> {
        self.validation_message(column, value)
    }

    fn validation_message(&self, column: usize, value: Option<&str>) -> Option<String> {
        let schema = self.schema.as_ref()?;
        let name = self.columns.get(column)?.name.as_str();
        let origin = schema.columns.iter().find(|item| item.name == name)?;
        // 网格编辑里的数字列只收数字（R7）：`abc` 在暂存前就拦下，不等数据库报错。
        // 只管这里的用户输入；对比、迁移等读出来的原值仍按原样生成字面量。
        if let Some(text) = value {
            let family = value_family(&origin.type_name);
            if family == ValueFamily::Integer && !crate::grid::integer_text(text) {
                return Some(i18n::fill(
                    &i18n::text(self.locale, "grid.numeric.invalid"),
                    &[("value", text.trim()), ("kind", &i18n::text(self.locale, "grid.numeric.integer"))],
                ));
            }
            if matches!(family, ValueFamily::Decimal | ValueFamily::Float) && !crate::grid::decimal_text(text) {
                return Some(i18n::fill(
                    &i18n::text(self.locale, "grid.numeric.invalid"),
                    &[("value", text.trim()), ("kind", &i18n::text(self.locale, "grid.numeric.number"))],
                ));
            }
        }
        let message = crate::grid::reject_literal_with(origin, &cell_of(value.map(str::to_owned)), false, self.sheet_preview_bytes)?;
        Some(localize_validation_message(&message, self.locale))
    }

    /// 测试用：模拟真实“解锁编辑”路径——按单表证明读结构并通过 finish_locate 完成定位，
    /// 从而补全 target.table/schema、结构、列编辑元数据与行 locator（不绕过真实定位逻辑）。
    #[cfg(test)]
    pub(crate) fn unlock_query_for_test(&mut self, key: &str) {
        let Ok(proof) = prove_single_table(&self.target.engine, &self.sql) else {
            return;
        };
        let table = if proof.table.trim().is_empty() { "query_result".to_owned() } else { proof.table };
        let schema_name = proof.schema.unwrap_or_else(|| self.target.schema.clone());
        let columns: Vec<Column> = self
            .columns
            .iter()
            .map(|column| column_of(&column.name, if column.type_name.is_empty() { "text" } else { &column.type_name }, column.name == key))
            .collect();
        let Some(schema) = schema_from_parts(&self.target.engine, &schema_name, &table, "table", columns, vec![key.to_owned()]).ok() else {
            return;
        };
        let token = self.token;
        if self.begin_unlock(true).is_err() {
            return;
        }
        let _ = self.finish_locate(token, schema);
    }

    fn committable(&self) -> Vec<ChangeArg> {
        let mut changes = Vec::new();
        let staged = self.overlays.clone();
        for overlay in &staged {
            if !pending_change(overlay) {
                continue;
            }
            let Some(id) = overlay.change_id.clone() else { continue };
            let Some(row) = self.row_for(overlay).cloned() else { continue };
            match overlay.kind {
                "delete" => changes.push(ChangeArg {
                    id,
                    kind: "delete".to_owned(),
                    sets: Vec::new(),
                    locator: value_args(&row.locator),
                    values: Vec::new(),
                }),
                "insert" => changes.push(ChangeArg {
                    id,
                    kind: "insert".to_owned(),
                    sets: Vec::new(),
                    locator: Vec::new(),
                    values: self.insert_cells(&row).into_iter().map(|(column, value)| ValueArg { column, value, resolved: false }).collect(),
                }),
                _ => {
                    if overlay.column_name.is_empty() {
                        continue;
                    }
                    changes.push(ChangeArg {
                        id,
                        kind: "update".to_owned(),
                        sets: vec![ValueArg { column: overlay.column_name.clone(), value: overlay.value.clone(), resolved: false }],
                        locator: value_args(&row.locator),
                        values: Vec::new(),
                    });
                }
            }
        }
        changes
    }

    fn insert_values(&self, row: &GridRow) -> Vec<(String, Cell)> {
        self.insert_cells(row).into_iter().map(|(column, value)| (column, cell_of(value))).collect()
    }

    /// 新增行写进 INSERT 的列（预览与提交同源）：只有用户显式赋过值的列（含显式 NULL）。
    /// 没碰过的列一律省略，交给数据库默认值处理，不再替用户写一个 NULL。
    /// “复制为新行”的行沿用原行的值（主键、自增、生成列除外）。
    fn insert_cells(&self, row: &GridRow) -> Vec<(String, Option<String>)> {
        let cloned = self.cloned.iter().any(|item| item == &row.id);
        self.columns
            .iter()
            .enumerate()
            .filter_map(|(index, column)| {
                if self.pristine_value(&row.id, column) {
                    return None;
                }
                let value = match self.writable_overlay(&row.id, &column.name) {
                    Some(value) => value,
                    None if cloned => row.values.get(index).cloned()?,
                    None => return None,
                };
                if value.is_none() && self.unassigned(&row.id, column) {
                    return None;
                }
                Some((column.name.clone(), value))
            })
            .collect()
    }

    /// 改了一格就把这一行上次写入失败的标记去掉：新增/删除本身回到待提交，等下一次预览再试。
    fn revive_row(&mut self, row_id: &str) {
        for item in self.overlays.iter_mut().filter(|item| item.row_id == row_id && item.kind != "update" && item.gate == Gate::Execution) {
            item.gate = Gate::Writable;
            item.message.clear();
        }
    }

    /// 新增行里留空就不写进 INSERT 的列：自增列总是如此；"复制为新行"的主键列也一样，
    /// 由数据库给值或报错，而不是显式写一个 NULL 主键。
    fn unassigned(&self, row_id: &str, column: &GridColumn) -> bool {
        column.auto || column.generated || (column.primary && self.cloned.iter().any(|item| item == row_id))
    }

    /// 新增行的这一格仍交给数据库给值：生成列永远如此；默认值/自增列在用户没有改过（也没有批量设值）时如此。
    fn pristine_value(&self, row_id: &str, column: &GridColumn) -> bool {
        if column.generated {
            return true;
        }
        self.pristine.contains(&(row_id.to_owned(), column.name.clone()))
            && !self.overlays.iter().any(|item| item.kind == "update" && item.gate == Gate::Writable && item.row_id == row_id && item.column_name == column.name)
    }

    /// 新增行里交给数据库的格子怎么画：自增与生成列是“自动生成”，有默认值的是“默认: 表达式”。
    fn pristine_cell(&self, row: usize, column: usize) -> Option<ShownCell> {
        let item = self.rows.get(row).filter(|item| item.inserted)?;
        let origin = self.columns.get(column)?;
        if !self.pristine_value(&item.id, origin) {
            return None;
        }
        if origin.auto || origin.generated {
            return Some(ShownCell { kind: CellKind::Auto, label: i18n::text(self.locale, "grid.value.autoLabel"), body: String::new(), preview: false });
        }
        let shown = match self.default_spec(origin) {
            // 空字符串默认值按 R20 写成“空”，不留一个像是缺字的“默认:”。
            crate::ddl::DefaultSpec::Literal(value) if value.is_empty() => i18n::text(self.locale, "grid.value.emptyLabel"),
            _ => self.default_text(origin).unwrap_or_default(),
        };
        Some(ShownCell {
            kind: CellKind::Default,
            label: i18n::fill(&i18n::text(self.locale, "grid.value.defaultLabel"), &[("value", &shown)]),
            body: String::new(),
            preview: false,
        })
    }

    /// 列默认值的四态（由适配器的类型规则解析原文）。没有结构或没有默认值时为 None 态。
    fn default_spec(&self, column: &GridColumn) -> crate::ddl::DefaultSpec {
        let Some(engine) = self.schema.as_ref().map(|schema| schema.engine).or_else(|| Engine::parse(&self.target.engine).ok()) else {
            return crate::ddl::DefaultSpec::None;
        };
        crate::ddl::sql::existing_default(engine, column.default.as_deref())
    }

    /// 默认值给人看的写法：字面量写值本身，表达式原样。
    pub fn default_text(&self, column: &GridColumn) -> Option<String> {
        match self.default_spec(column) {
            crate::ddl::DefaultSpec::Literal(value) => Some(value),
            crate::ddl::DefaultSpec::Expression(text) => Some(text),
            crate::ddl::DefaultSpec::Null => Some("NULL".to_owned()),
            crate::ddl::DefaultSpec::None => None,
        }
    }

    /// 这一列能不能“恢复默认”：有默认值、自增或生成列。
    pub fn column_has_default(&self, column: usize) -> bool {
        self.columns.get(column).is_some_and(|item| item.auto || item.generated || item.default.is_some())
    }

    /// 生成列不能写：新增与修改都由数据库算出。
    pub fn column_generated(&self, column: usize) -> bool {
        self.columns.get(column).is_some_and(|item| item.generated)
    }

    /// 枚举列的可选值（来自适配器读到的结构）。
    pub fn column_choices(&self, column: usize) -> &[String] {
        self.columns.get(column).map(|item| item.choices.as_slice()).unwrap_or(&[])
    }

    /// 这一列是否可为 NULL（查询结果没有结构时按可空处理）。
    pub fn column_nullable(&self, column: usize) -> bool {
        self.columns.get(column).is_none_or(|item| item.nullable)
    }

    /// 这一格是不是新增行里仍交给数据库给值的格子；编辑时据此把“没改动”当作保持默认。
    pub fn cell_pristine(&self, row_id: &str, column: usize) -> bool {
        let Some(origin) = self.columns.get(column) else {
            return false;
        };
        self.any_row(row_id).is_some_and(|row| row.inserted) && self.pristine_value(row_id, origin)
    }

    /// 把一格恢复为默认值（R7）。新增行：交还给数据库默认值/自增，INSERT 不写这一列。
    /// 已有行：字面量默认值与默认 NULL 按普通修改暂存；表达式默认值（CURRENT_TIMESTAMP 等）只能在新增行使用。
    /// 失败时返回界面文案键。
    pub fn stage_default_by_id(&mut self, row_id: &str, column: usize) -> Result<Gate, &'static str> {
        let Some(origin) = self.columns.get(column).cloned() else {
            return Err("grid.default.none");
        };
        let Some(inserted) = self.any_row(row_id).map(|row| row.inserted) else {
            return Err("grid.default.none");
        };
        if inserted {
            if !(origin.auto || origin.generated || origin.default.is_some()) {
                return Err("grid.default.none");
            }
            self.overlays.retain(|item| !(item.kind == "update" && item.row_id == row_id && item.column_name == origin.name));
            for slot in self.source.iter_mut().chain(self.rows.iter_mut()).filter(|item| item.id == row_id) {
                if let Some(value) = Arc::make_mut(slot).values.get_mut(column) {
                    *value = None;
                }
            }
            self.pristine.insert((row_id.to_owned(), origin.name.clone()));
            self.close_preview();
            return Ok(Gate::Writable);
        }
        if origin.generated {
            return Err("grid.readonly.generated");
        }
        match self.default_spec(&origin) {
            crate::ddl::DefaultSpec::Literal(value) => Ok(self.stage_text_by_id(row_id, column, Some(value))),
            crate::ddl::DefaultSpec::Null => Ok(self.stage_text_by_id(row_id, column, None)),
            crate::ddl::DefaultSpec::Expression(_) => Err("grid.default.expression"),
            crate::ddl::DefaultSpec::None => Err("grid.default.none"),
        }
    }

    fn writable_overlay(&self, row_id: &str, column_name: &str) -> Option<Option<String>> {
        self.overlays
            .iter()
            .find(|item| item.row_id == row_id && item.column_name == column_name && item.kind == "update" && item.gate == Gate::Writable)
            .map(|item| item.value.clone())
    }

    fn table_ref(&self) -> TableRef {
        TableRef {
            connection_id: self.target.connection_id.clone(),
            database: self.target.database.clone(),
            schema: self.target.schema.clone(),
            table: self.target.table.clone(),
            engine: self.target.engine.clone(),
            include_foreign_keys: false,
        }
    }
}

/// 列显示（隐藏、重排、冻结、自适应）。只改变画哪些列、显示顺序与哪些列固定在左侧；
/// 复制、导出、筛选和排序一律按逻辑列，数据范围不变。
impl SharedGrid {
    /// 全部逻辑列按当前会话显示顺序排列（含隐藏列）。
    pub fn ordered_columns(&self) -> Vec<usize> {
        if self.column_order.is_empty() {
            return (0..self.columns.len()).collect();
        }
        let mut order = Vec::with_capacity(self.columns.len());
        let mut seen = vec![false; self.columns.len()];
        for name in &self.column_order {
            if let Some(index) = self.columns.iter().position(|item| &item.name == name) {
                if !seen[index] {
                    seen[index] = true;
                    order.push(index);
                }
            }
        }
        for (index, already) in seen.into_iter().enumerate() {
            if !already {
                order.push(index);
            }
        }
        order
    }

    /// 可见的逻辑列（按当前会话显示顺序）。界面的第 n 个数据列就是这里的第 n 项。
    pub fn visible_columns(&self) -> Vec<usize> {
        let ordered = self.ordered_columns();
        let visible: Vec<usize> = ordered.iter().copied().filter(|index| !self.hidden.contains(&self.columns[*index].name)).collect();
        // 至少保留一个可见列；万一列变了导致全部被藏，就全部显示。
        if visible.is_empty() {
            ordered
        } else {
            visible
        }
    }

    /// 按显示顺序向左（-1）或向右（+1）移动指定列（与相邻可见列交换位置）。
    pub fn can_move_column(&self, column: usize, delta: isize) -> bool {
        let visible = self.visible_columns();
        let Some(pos) = visible.iter().position(|index| *index == column) else {
            return false;
        };
        let target = pos as isize + delta;
        target >= 0 && (target as usize) < visible.len()
    }

    pub fn move_column(&mut self, column: usize, delta: isize) -> bool {
        let visible = self.visible_columns();
        let Some(pos) = visible.iter().position(|index| *index == column) else {
            return false;
        };
        let target = pos as isize + delta;
        if target < 0 || (target as usize) >= visible.len() {
            return false;
        }
        let other = visible[target as usize];
        let mut names: Vec<String> = self.ordered_columns().into_iter().map(|index| self.columns[index].name.clone()).collect();
        let Some(a) = names.iter().position(|name| name == &self.columns[column].name) else {
            return false;
        };
        let Some(b) = names.iter().position(|name| name == &self.columns[other].name) else {
            return false;
        };
        names.swap(a, b);
        self.column_order = names;
        true
    }

    /// 在全部列顺序中按相邻位置移动（列管理面板中隐藏列也可调整顺序）。
    pub fn move_column_in_all(&mut self, column: usize, delta: isize) -> bool {
        let ordered = self.ordered_columns();
        let Some(pos) = ordered.iter().position(|index| *index == column) else {
            return false;
        };
        let target = pos as isize + delta;
        if target < 0 || (target as usize) >= ordered.len() {
            return false;
        }
        let mut names: Vec<String> = ordered.into_iter().map(|index| self.columns[index].name.clone()).collect();
        names.swap(pos, target as usize);
        self.column_order = names;
        true
    }

    pub fn has_custom_column_order(&self) -> bool {
        let ordered = self.ordered_columns();
        ordered.iter().enumerate().any(|(pos, logical)| pos != *logical)
    }

    pub fn reset_column_order(&mut self) -> bool {
        let changed = self.has_custom_column_order();
        self.column_order.clear();
        changed
    }

    pub fn column_hidden(&self, column: usize) -> bool {
        self.columns.get(column).is_some_and(|item| self.hidden.contains(&item.name)) && self.visible_columns().len() < self.columns.len()
    }

    /// 只剩一列可见时不能再藏。
    pub fn can_hide(&self, column: usize) -> bool {
        !self.column_hidden(column) && column < self.columns.len() && self.visible_columns().len() > 1
    }

    pub fn hide_column(&mut self, column: usize) -> bool {
        if !self.can_hide(column) {
            return false;
        }
        let prev_visible = self
            .visible_columns()
            .iter()
            .position(|index| *index == column)
            .and_then(|pos| pos.checked_sub(1))
            .and_then(|prev| self.visible_columns().get(prev).copied());
        let name = self.columns[column].name.clone();
        self.hidden.insert(name.clone());
        if self.frozen.as_deref() == Some(name.as_str()) {
            // 冻结边界列被藏起来时，边界退到它左边最近的可见列。
            self.frozen = prev_visible.map(|index| self.columns[index].name.clone());
        }
        self.keep_selection_visible();
        true
    }

    pub fn show_column(&mut self, column: usize) -> bool {
        let Some(name) = self.columns.get(column).map(|item| item.name.clone()) else {
            return false;
        };
        self.hidden.remove(&name)
    }

    pub fn show_all_columns(&mut self) -> bool {
        let changed = !self.hidden.is_empty();
        self.hidden.clear();
        changed
    }

    /// 当前隐藏的列（逻辑列号、列名），表头菜单用它列出可恢复的列。
    pub fn hidden_columns(&self) -> Vec<(usize, String)> {
        self.ordered_columns()
            .into_iter()
            .filter(|index| self.column_hidden(*index))
            .map(|index| (index, self.columns[index].name.clone()))
            .collect()
    }

    pub fn freeze_to(&mut self, column: usize) -> bool {
        if self.column_hidden(column) {
            return false;
        }
        let Some(name) = self.columns.get(column).map(|item| item.name.clone()) else {
            return false;
        };
        self.frozen = Some(name);
        true
    }

    pub fn unfreeze(&mut self) -> bool {
        self.frozen.take().is_some()
    }

    /// 冻结边界的逻辑列。
    pub fn frozen_column(&self) -> Option<usize> {
        let name = self.frozen.as_deref()?;
        self.columns.iter().position(|item| item.name == name)
    }

    /// 前多少个可见数据列固定在左侧（不含行号列）。
    pub fn frozen_count(&self) -> usize {
        match self.frozen_column().and_then(|frozen| self.visible_columns().iter().position(|index| *index == frozen)) {
            Some(pos) => pos + 1,
            None => 0,
        }
    }

    /// 界面第 n 个数据列对应的逻辑列。
    pub fn display_to_logical(&self, display: usize) -> Option<usize> {
        self.visible_columns().get(display).copied()
    }

    /// 逻辑列在界面上是第几个数据列；被藏起来时没有位置。
    pub fn logical_to_display(&self, logical: usize) -> Option<usize> {
        self.visible_columns().iter().position(|index| *index == logical)
    }

    /// 拖动排序：把 `column` 放到 `target` 当前所在的位置（全部列顺序，含隐藏列）。
    /// 向下拖时落在目标之后，向上拖时落在目标之前。
    pub fn move_column_to(&mut self, column: usize, target: usize) -> bool {
        let ordered = self.ordered_columns();
        let (Some(from), Some(to)) = (ordered.iter().position(|index| *index == column), ordered.iter().position(|index| *index == target)) else {
            return false;
        };
        if from == to {
            return false;
        }
        let mut names: Vec<String> = ordered.into_iter().map(|index| self.columns[index].name.clone()).collect();
        let name = names.remove(from);
        names.insert(to, name);
        self.column_order = names;
        true
    }

    /// 仅显示此列：其余列全部隐藏；冻结边界不在这一列时取消冻结。
    pub fn show_only_column(&mut self, column: usize) -> bool {
        let Some(keep) = self.columns.get(column).map(|item| item.name.clone()) else {
            return false;
        };
        let hidden: BTreeSet<String> = self.columns.iter().map(|item| item.name.clone()).filter(|name| *name != keep).collect();
        let changed = hidden != self.hidden;
        self.hidden = hidden;
        if self.frozen.as_ref().is_some_and(|name| *name != keep) {
            self.frozen = None;
        }
        self.keep_selection_visible();
        changed
    }

    /// 列面板的“全不选”：至少保留一列，留下当前显示顺序里的第一个可见列。
    pub fn hide_all_columns(&mut self) -> bool {
        match self.visible_columns().first().copied() {
            Some(first) => self.show_only_column(first),
            None => false,
        }
    }

    /// 这一列是否在冻结区（冻结边界及其左侧的可见列）。
    pub fn column_pinned(&self, column: usize) -> bool {
        self.logical_to_display(column).is_some_and(|display| display < self.frozen_count())
    }

    /// 列面板的固定开关：没固定的列固定到此列；已固定的列取消固定，边界退到它左边的可见列。
    pub fn toggle_column_pin(&mut self, column: usize) -> bool {
        if !self.column_pinned(column) {
            return self.freeze_to(column);
        }
        let visible = self.visible_columns();
        let previous = self.logical_to_display(column).and_then(|display| display.checked_sub(1)).and_then(|display| visible.get(display).copied());
        self.frozen = previous.map(|index| self.columns[index].name.clone());
        true
    }

    /// 当前列布局（按列名），按“连接 + 库 + 表”记忆用。默认状态的各项都为空。
    pub fn column_layout(&self) -> ColumnLayout {
        let order = if self.has_custom_column_order() {
            self.ordered_columns().into_iter().map(|index| self.columns[index].name.clone()).collect()
        } else {
            Vec::new()
        };
        let hidden = self.hidden_columns().into_iter().map(|(_, name)| name).collect();
        let frozen = self.frozen_column().filter(|index| !self.column_hidden(*index)).map(|index| self.columns[index].name.clone());
        let widths = self.columns.iter().filter(|column| self.user_widths.contains(&column.name)).map(|column| (column.name.clone(), column.width)).collect();
        ColumnLayout { order, hidden, frozen, widths }
    }

    /// 换表后记下已保存的布局：列读回来（load_local / replace_fetched）时按新列对齐再套用。
    pub fn stage_column_layout(&mut self, layout: Option<ColumnLayout>) {
        self.pending_layout = layout;
    }

    /// 还有没套用的已保存布局：这时的列不是这张表的最终布局，不能拿去覆盖记忆。
    pub fn layout_pending(&self) -> bool {
        self.pending_layout.is_some()
    }

    fn apply_pending_layout(&mut self) {
        let Some(layout) = self.pending_layout.take() else {
            return;
        };
        let layout = layout.aligned(&self.column_names());
        self.column_order = layout.order;
        self.hidden = layout.hidden.into_iter().collect();
        self.frozen = layout.frozen;
        self.user_widths.clear();
        for column in self.columns.iter_mut() {
            if let Some(width) = layout.widths.get(&column.name) {
                column.width = width.clamp(COLUMN_MIN_WIDTH, COLUMN_MAX_WIDTH);
                self.user_widths.insert(column.name.clone());
            }
        }
    }

    /// 恢复默认：结构原始顺序、全部显示、不冻结，调过的列宽按内容重新估。
    pub fn reset_column_layout(&mut self) -> bool {
        let changed = !self.column_layout().is_default();
        self.column_order.clear();
        self.hidden.clear();
        self.frozen = None;
        for index in 0..self.columns.len() {
            if self.user_widths.contains(&self.columns[index].name) {
                let width = estimate_width(&self.columns[index], self.source.iter().take(COLUMN_SAMPLE_ROWS).map(|row| row.values.get(index).and_then(|value| value.as_deref())));
                self.columns[index].width = width;
            }
        }
        self.user_widths.clear();
        changed
    }

    /// 列变了（新结果、列被删）时丢掉不再存在的隐藏、顺序和冻结设置。
    fn prune_display(&mut self) {
        let names: BTreeSet<String> = self.columns.iter().map(|item| item.name.clone()).collect();
        self.hidden.retain(|name| names.contains(name));
        self.column_order.retain(|name| names.contains(name));
        self.user_widths.retain(|name| names.contains(name));
        if !self.columns.is_empty() && self.hidden.len() >= names.len() {
            self.hidden.clear();
        }
        if self.frozen.as_ref().is_some_and(|name| !names.contains(name)) {
            self.frozen = None;
        }
    }

    /// 选择的焦点或锚点落在被藏起来的列上时，挪到最近的可见列。
    fn keep_selection_visible(&mut self) {
        let visible = self.visible_columns();
        let nearest = |column: usize| -> usize {
            visible.iter().copied().find(|index| *index >= column).or_else(|| visible.last().copied()).unwrap_or(column)
        };
        if self.column_hidden(self.focus.1) {
            self.focus.1 = nearest(self.focus.1);
        }
        if self.column_hidden(self.anchor.1) {
            self.anchor.1 = nearest(self.anchor.1);
        }
        // 区域的列号也一起挪；挪不动的收拢成主矩形，免得高亮落在被藏起来的列上。
        if !self.regions.is_empty() {
            self.regions = vec![rect_of(self.anchor, self.focus)];
            self.minus.clear();
            self.region_drag = None;
        }
    }
}

/// 多格式复制。选区按逻辑行列拼成一张表（隐藏列也在内），再交给 export::write 写成各格式；
/// 和普通复制一样先要原值，预览信封绝不进剪贴板。
impl SharedGrid {
    pub fn copy_as(&self, format: CopyFormat) -> Result<CopiedText, CopyBlock> {
        let Some((block_rows, column_start, column_end)) = self.selection_block() else {
            return Err(CopyBlock::Empty);
        };
        let points = self.selection();
        if points.is_empty() {
            return Err(CopyBlock::Empty);
        }
        if self.missing_full(&points) {
            return Err(CopyBlock::Missing);
        }
        let columns: Vec<usize> = (column_start..=column_end).collect();
        let names: Vec<String> = columns.iter().map(|index| self.columns[*index].name.clone()).collect();
        // 非连续选择按块导出：没选中的格子留空，列名仍然覆盖整个块。
        let rows: Vec<Vec<Option<String>>> = block_rows
            .iter()
            .map(|row| {
                columns
                    .iter()
                    .map(|column| if self.is_selected(*row, *column) { self.original(*row, *column).unwrap_or(None) } else { None })
                    .collect()
            })
            .collect();
        let table = crate::export::ParsedTable { columns: names.clone(), rows };
        let render = |name: &str, null_token: &str| -> String {
            crate::export::render(name, &table, ',', null_token, false, "", "").map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default()
        };
        let mut placeholder = false;
        let text = match format {
            CopyFormat::TsvHeader => {
                let header = names.iter().map(|name| quote_tsv(name, false)).collect::<Vec<_>>().join("\t");
                format!("{header}\n{}", self.tsv_grid(&points))
            }
            CopyFormat::Csv => render("csv", &self.null_copy),
            CopyFormat::Json => render("json", ""),
            CopyFormat::Markdown => render("markdown", "NULL"),
            CopyFormat::Insert => {
                let engine = crate::adapters::registry::grid_engine(&self.target.engine);
                let (schema, table_name) = match (&self.schema, self.mode) {
                    (_, GridMode::Table) if !self.target.table.is_empty() => (self.target.schema.clone(), self.target.table.clone()),
                    // 查询结果只有在证明是单表并读到结构后才用真实表名。
                    (Some(schema), GridMode::Query) => (schema.schema.clone(), schema.name.clone()),
                    _ => {
                        placeholder = true;
                        (String::new(), PLACEHOLDER_TABLE.to_owned())
                    }
                };
                let origins: Vec<Column> = columns.iter().map(|index| domain_column(&self.columns[*index])).collect();
                crate::export::render_insert_for(engine, &schema, &table_name, &origins, &table)
            }
        };
        Ok(CopiedText { text, placeholder })
    }
}

/// INSERT 复制在查询结果没有定位到表时用的占位表名。
pub const PLACEHOLDER_TABLE: &str = "table_name";

const COLUMN_MIN_WIDTH: f32 = 48.0;
const COLUMN_MAX_WIDTH: f32 = 640.0;

/// 批量写入：复制为新行、粘贴 TSV、选区设值。全部只进暂存，写库仍走预览→确认→提交。
impl SharedGrid {
    /// 唯一的批量暂存入口：先把整批格子逐一过写入门控和校验，任何一格不行就整批拒绝，
    /// 不写覆盖层、不动已有暂存；全部通过才逐格暂存，同一批共用一个编号，撤销时整批回退。
    pub fn stage_batch(&mut self, cells: Vec<(String, usize, Option<String>)>) -> Result<usize, BatchReject> {
        if cells.is_empty() {
            return Err(BatchReject::NoFocus);
        }
        if !self.writable() {
            return Err(BatchReject::Readonly(self.gate_text(Gate::Readonly)));
        }
        for (row_id, column, value) in &cells {
            let Some(origin) = self.columns.get(*column) else {
                return Err(BatchReject::OutOfRange);
            };
            let Some(row) = self.any_row(row_id) else {
                return Err(BatchReject::OutOfRange);
            };
            // 已有行不改主键和自增列；新增行还没有主键，由用户填（和逐格编辑一致）。
            if !row.inserted && (origin.primary || origin.auto) {
                return Err(BatchReject::KeyColumn(origin.name.clone()));
            }
            if origin.generated {
                return Err(BatchReject::Blocked { column: origin.name.clone(), reason: i18n::text(self.locale, "grid.readonly.generated") });
            }
            if !origin.editable {
                return Err(BatchReject::Blocked { column: origin.name.clone(), reason: self.gate_text(Gate::Readonly) });
            }
            if row.inserted {
                if let Some(message) = self.validation_message(*column, value.as_deref()) {
                    return Err(BatchReject::Blocked { column: origin.name.clone(), reason: message });
                }
                continue;
            }
            match self.gate_for_edit(self.row_index(row_id), *column, value.as_deref()) {
                Gate::Writable => {}
                Gate::Validation => {
                    let reason = self.validation_message(*column, value.as_deref()).unwrap_or_else(|| self.gate_text(Gate::Validation));
                    return Err(BatchReject::Blocked { column: origin.name.clone(), reason });
                }
                other => return Err(BatchReject::Blocked { column: origin.name.clone(), reason: self.gate_text(other) }),
            }
        }
        self.seq += 1;
        let batch = self.seq;
        let mut replaced = Vec::new();
        let count = cells.len();
        for (row_id, column, value) in cells {
            let column_name = self.columns[column].name.clone();
            let inserted = self.any_row(&row_id).is_some_and(|row| row.inserted);
            // 同一格已有的暂存被这批替换；记下来，撤销整批时放回去。
            let mut index = 0;
            while index < self.overlays.len() {
                let item = &self.overlays[index];
                if item.kind == "update" && item.row_id == row_id && item.column_name == column_name {
                    replaced.push((index, self.overlays.remove(index)));
                } else {
                    index += 1;
                }
            }
            let draw_row = self.row_index(&row_id).unwrap_or(usize::MAX);
            // 新增行上的值不单独提交，由那条 INSERT 带上；已有行才各自形成一条 UPDATE。
            let change_id = if inserted {
                None
            } else {
                self.seq += 1;
                Some(format!("u:{}", self.seq))
            };
            let mut item = overlay(draw_row, row_id, column, column_name, value, Gate::Writable, String::new(), change_id, "update");
            item.batch = Some(batch);
            self.overlays.push(item);
        }
        self.batches.push((batch, replaced));
        self.close_preview();
        Ok(count)
    }

    /// 粘贴剪贴板里的 TSV（R1）。
    /// - 选中的是整行（点行号）：每一行都作为新增行插在选中行下方，列按全部列或可见列对齐；
    ///   列数都对不上时说出具体是哪一列。
    /// - 否则从焦点格开始按可见列铺开，覆盖已有格子；超出已加载行的部分作为新增行接在末尾。
    ///   超出最后一个可见列时说出粘贴内容的第几列越界。
    ///
    /// 第一行和目标列名完全一致时当作表头跳过。新增行上的自增、生成列不写，仍交给数据库。
    /// 整次校验通过才生效；任何一格不行就整次拒绝，刚放进来的新增行一起去掉。一次撤销回退整次粘贴。
    pub fn paste_tsv(&mut self, text: Option<&str>) -> Result<usize, BatchReject> {
        let Some(text) = text.filter(|text| !text.trim_matches(['\r', '\n']).is_empty()) else {
            return Err(BatchReject::Empty);
        };
        if !self.writable() {
            return Err(BatchReject::Readonly(self.gate_text(Gate::Readonly)));
        }
        let Some((anchor_row, anchor_column)) = self.focus_cell() else {
            return Err(BatchReject::NoFocus);
        };
        let mut block = parse_tsv(text, &self.null_copy);
        let visible = self.visible_columns();
        let all: Vec<usize> = (0..self.columns.len()).collect();
        let can_insert = self.mode == GridMode::Table;
        // 每一行要写到哪里：已有行的 id，或第几条新增行。
        enum Target {
            Existing(String),
            New(usize),
        }
        let whole_rows = self.whole_rows_selected().filter(|_| can_insert);
        let (targets, mapping, insert_after): (Vec<Target>, Vec<Vec<usize>>, Option<String>) = if let Some((_, last_row)) = whole_rows {
            // 表头：第一行恰好是全部列名或可见列名。
            if (block.len() > 1 || block.first().is_some_and(|line| line.len() > 1))
                && block.first().is_some_and(|line| self.line_is_header(line, &all) || self.line_is_header(line, &visible))
            {
                block.remove(0);
            }
            let mut mapping = Vec::with_capacity(block.len());
            for line in &block {
                let width = line.len();
                if width == all.len() {
                    mapping.push(all.clone());
                } else if width == visible.len() {
                    mapping.push(visible.clone());
                } else if width > all.len() {
                    let last = self.columns.last().map(|column| column.name.clone()).unwrap_or_default();
                    return Err(BatchReject::ExtraColumn { position: all.len() + 1, last });
                } else {
                    // 列数不够：按可见列（不够可见列时）或全部列指出第一个没有值的列。
                    let reference = if width < visible.len() { &visible } else { &all };
                    let column = reference.get(width).and_then(|index| self.columns.get(*index)).map(|column| column.name.clone()).unwrap_or_default();
                    return Err(BatchReject::MissingColumn { position: width + 1, column, pasted: width });
                }
            }
            let after = self.rows.get(last_row).map(|row| row.id.clone());
            ((0..block.len()).map(Target::New).collect(), mapping, after)
        } else {
            let Some(start) = visible.iter().position(|index| *index == anchor_column) else {
                return Err(BatchReject::NoFocus);
            };
            if block.len() > 1 || block.first().is_some_and(|line| line.len() > 1) {
                let width = block.first().map(Vec::len).unwrap_or(0);
                let names: Vec<usize> = visible.iter().skip(start).take(width).copied().collect();
                if block.first().is_some_and(|line| line.len() == names.len() && self.line_is_header(line, &names)) {
                    block.remove(0);
                }
            }
            let mut mapping = Vec::with_capacity(block.len());
            let mut targets = Vec::with_capacity(block.len());
            let mut fresh = 0;
            for (offset, line) in block.iter().enumerate() {
                if start + line.len() > visible.len() {
                    let last = visible.last().and_then(|index| self.columns.get(*index)).map(|column| column.name.clone()).unwrap_or_default();
                    return Err(BatchReject::ExtraColumn { position: visible.len() - start + 1, last });
                }
                mapping.push(visible[start..start + line.len()].to_vec());
                match self.rows.get(anchor_row + offset) {
                    Some(row) => targets.push(Target::Existing(row.id.clone())),
                    None if can_insert => {
                        targets.push(Target::New(fresh));
                        fresh += 1;
                    }
                    None => return Err(BatchReject::OutOfRange),
                }
            }
            (targets, mapping, self.rows.last().map(|row| row.id.clone()))
        };
        if targets.is_empty() {
            return Err(BatchReject::Empty);
        }
        // 新增行先放进来（按顺序一条接一条），整批校验失败时再去掉。
        let fresh_count = targets.iter().filter(|target| matches!(target, Target::New(_))).count();
        let mut created: Vec<String> = Vec::with_capacity(fresh_count);
        let mut after = insert_after;
        for _ in 0..fresh_count {
            let id = self.insert_blank_row(after.as_deref());
            after = Some(id.clone());
            created.push(id);
        }
        let mut cells = Vec::new();
        for ((target, line), columns) in targets.iter().zip(block).zip(mapping) {
            let (row_id, fresh) = match target {
                Target::Existing(id) => (id.clone(), false),
                Target::New(index) => (created[*index].clone(), true),
            };
            for (value, column) in line.into_iter().zip(columns) {
                // 新增行上的自增、生成列交给数据库：复制来的旧 id 不能跟着写进 INSERT。
                if fresh && self.columns.get(column).is_some_and(|origin| origin.auto || origin.generated) {
                    continue;
                }
                cells.push((row_id.clone(), column, value));
            }
        }
        if created.is_empty() {
            return self.stage_batch(cells);
        }
        self.recompute();
        let result = if cells.is_empty() {
            // 只有自增/生成列的值：新行本身就是这一批。
            self.seq += 1;
            self.batches.push((self.seq, Vec::new()));
            Ok(0)
        } else {
            self.stage_batch(cells)
        };
        match result {
            Ok(count) => {
                // 新增行和它们的值是同一批：一次撤销把行和值一起去掉。
                let batch = self.batches.last().map(|(batch, _)| *batch);
                for item in self.overlays.iter_mut().filter(|item| item.kind == "insert" && created.contains(&item.row_id)) {
                    item.batch = batch;
                }
                self.close_preview();
                // 整行粘贴后选中新增的这几行，一眼看得到粘到了哪里；按格粘贴的焦点留在原处。
                if whole_rows.is_some() {
                    let first = self.row_index(&created[0]);
                    let last = created.last().and_then(|id| self.row_index(id));
                    if let (Some(first), Some(last)) = (first, last) {
                        self.select(first, 0, false);
                        self.select(last, self.columns.len().saturating_sub(1), true);
                        self.follow_focus();
                    }
                }
                Ok(count.max(created.len()))
            }
            Err(reject) => {
                self.drop_inserted_rows(&created);
                self.recompute();
                Err(reject)
            }
        }
    }

    /// 选区是不是若干整行（从第一列到最后一列的一个矩形）；是就返回首末显示行。
    pub fn whole_rows_selected(&self) -> Option<(usize, usize)> {
        if self.columns.is_empty() || self.regions.len() > 1 || !self.minus.is_empty() {
            return None;
        }
        let (row_start, column_start, row_end, column_end) = self.selection_bounds()?;
        (column_start == 0 && column_end + 1 == self.columns.len()).then_some((row_start, row_end))
    }

    /// 一行粘贴内容是不是这组列的列名（逐个完全相同，不含 NULL）。
    fn line_is_header(&self, line: &[Option<String>], columns: &[usize]) -> bool {
        !line.is_empty()
            && line.len() == columns.len()
            && line.iter().zip(columns).all(|(value, index)| value.as_deref().is_some_and(|text| self.columns.get(*index).is_some_and(|column| column.name == text)))
    }

    /// 选区里的每个可见格子暂存为同一个值（None 是数据库 NULL）。隐藏列不在写入范围里。
    pub fn stage_selection(&mut self, value: Option<String>) -> Result<usize, BatchReject> {
        if !self.writable() {
            return Err(BatchReject::Readonly(self.gate_text(Gate::Readonly)));
        }
        let cells = self.selection_targets().into_iter().map(|(row_id, column)| (row_id, column, value.clone())).collect::<Vec<_>>();
        if cells.is_empty() {
            return Err(BatchReject::NoFocus);
        }
        self.stage_batch(cells)
    }

    /// 选区里会被设值的格子（稳定行 id、逻辑列）；不含隐藏列。
    pub fn selection_targets(&self) -> Vec<(String, usize)> {
        self.selection()
            .into_iter()
            .filter(|(_, column)| !self.column_hidden(*column))
            .filter_map(|(row, column)| self.rows.get(row).map(|item| (item.id.clone(), column)))
            .collect()
    }

    /// 按焦点行的值暂存一条新行：主键和自增列留空，INSERT 里不写它们；其余列与原行一致。
    /// 原行里还是预览的格子要先读到原值，否则返回原因，不暂存。
    pub fn stage_clone(&mut self) -> Result<(), String> {
        if !self.writable() {
            return Err(self.gate_text(Gate::Readonly));
        }
        if self.mode == GridMode::Query {
            // 和“新增行”一致：定位成功的查询结果也不新增行，说明具体原因但不改写只读状态。
            return Err(i18n::text(self.locale, "grid.readonly.queryResult"));
        }
        let Some((row, _)) = self.focus_cell() else {
            return Err(i18n::text(self.locale, "grid.batch.noRow"));
        };
        let mut values = Vec::with_capacity(self.columns.len());
        for (column, origin) in self.columns.iter().enumerate() {
            if origin.primary || origin.auto || origin.generated {
                values.push(None);
                continue;
            }
            match self.original(row, column) {
                Some(value) => values.push(value),
                None => return Err(i18n::text(self.locale, "grid.value.noOriginal")),
            }
        }
        self.seq += 1;
        let id = format!("i:{}", self.seq);
        // 和“新增行”同一条规则：克隆出来的行紧贴在原行下方，焦点跟过去。
        let after = self.rows.get(row).map(|item| item.id.clone());
        let position = after.and_then(|after| self.source.iter().position(|item| item.id == after)).map(|index| index + 1).unwrap_or(self.source.len());
        self.source.insert(position, Arc::new(GridRow { id: id.clone(), values, located: false, locator: Vec::new(), inserted: true }));
        self.cloned.push(id.clone());
        self.recompute();
        let row = self.rows.iter().position(|item| item.id == id).unwrap_or(self.rows.len());
        self.overlays.push(overlay(row, id.clone(), 0, String::new(), None, Gate::Writable, String::new(), Some(id), "insert"));
        self.close_preview();
        if row < self.rows.len() {
            let column = self.focus.1;
            self.select(row, column, false);
            self.follow_focus();
        }
        Ok(())
    }

    /// 暂存里有多少条将要进预览的变更（按提交编号计）。
    pub fn staged_count(&self) -> usize {
        self.overlays.iter().filter(|item| pending_change(item)).count()
    }

    /// 新增行、修改格、删除行分开计数。只算能进预览的暂存。
    pub fn staged_summary(&self) -> StagedSummary {
        let mut inserts = BTreeSet::new();
        let mut updates = BTreeSet::new();
        let mut deletes = BTreeSet::new();
        let mut blocked = 0;
        let mut failed = 0;
        for item in &self.overlays {
            if item.gate == Gate::Execution {
                failed += 1;
            }
            // 被校验拦下、没有提交编号的已有行修改：仍是未提交的改动（标签也标着待提交），改动条不能消失。
            // 新增行上的格子已经算在那一行的新增里。
            if item.gate == Gate::Validation && item.kind == "update" && !self.any_row(&item.row_id).is_some_and(|row| row.inserted) {
                blocked += 1;
            }
            if !pending_change(item) {
                continue;
            }
            match item.kind {
                "insert" => {
                    inserts.insert(item.row_id.clone());
                }
                "delete" => {
                    deletes.insert(item.row_id.clone());
                }
                "update" if !item.column_name.is_empty() => {
                    updates.insert((item.row_id.clone(), item.column_name.clone()));
                }
                _ => {}
            }
        }
        StagedSummary {
            inserts: inserts.len(),
            updates: updates.len(),
            deletes: deletes.len(),
            blocked,
            failed,
            invalid: if self.problems_shown { self.problems.len() } else { 0 },
        }
    }

    /// 提交前校验：必填、非空列的显式 NULL、类型、日期时间、长度与精度。无法从结构确定的约束
    /// （唯一、外键、CHECK）交给数据库，失败时由预览保留并说明。结果按显示位置排序。
    pub fn submit_problems(&self) -> Vec<SubmitProblem> {
        let mut problems: Vec<SubmitProblem> = Vec::new();
        if self.schema.is_none() {
            return problems;
        }
        let push = |problems: &mut Vec<SubmitProblem>, row_id: &str, column: usize, kind: ProblemKind, message: String| {
            if !problems.iter().any(|item| item.row_id == row_id && item.column == column) {
                problems.push(SubmitProblem { row_id: row_id.to_owned(), column, kind, message });
            }
        };
        // 暂存时已经被拦下的值先列：它们的原因最具体。
        for item in self.overlays.iter().filter(|item| item.kind == "update" && item.gate == Gate::Validation) {
            let Some(column) = self.columns.iter().position(|column| column.name == item.column_name) else { continue };
            let message = if item.message.is_empty() {
                i18n::text(self.locale, "grid.status.validation")
            } else if item.message.starts_with("grid.") {
                i18n::text(self.locale, &item.message)
            } else {
                item.message.clone()
            };
            push(&mut problems, &item.row_id, column, ProblemKind::Invalid, message);
        }
        for insert in self.overlays.iter().filter(|item| item.kind == "insert" && pending_change(item)) {
            let Some(row) = self.any_row(&insert.row_id) else { continue };
            let cells = self.insert_cells(row);
            for (index, column) in self.columns.iter().enumerate() {
                if column.generated || column.auto || self.pristine_value(&row.id, column) {
                    continue;
                }
                match cells.iter().find(|(name, _)| *name == column.name) {
                    None if !column.nullable && column.default.is_none() && !self.unassigned(&row.id, column) => {
                        let message = i18n::fill(&i18n::text(self.locale, "grid.check.required"), &[("column", &column.name)]);
                        push(&mut problems, &row.id, index, ProblemKind::Required, message);
                    }
                    Some((_, None)) if !column.nullable => {
                        let message = i18n::fill(&i18n::text(self.locale, "grid.check.notNull"), &[("column", &column.name)]);
                        push(&mut problems, &row.id, index, ProblemKind::NotNull, message);
                    }
                    Some((_, Some(text))) => {
                        if let Some((kind, message)) = self.submit_check(index, text) {
                            push(&mut problems, &row.id, index, kind, message);
                        }
                    }
                    _ => {}
                }
            }
        }
        for item in self.overlays.iter().filter(|item| item.kind == "update" && item.change_id.is_some() && pending_change(item)) {
            let Some(index) = self.columns.iter().position(|column| column.name == item.column_name) else { continue };
            let column = &self.columns[index];
            match &item.value {
                None if !column.nullable => {
                    let message = i18n::fill(&i18n::text(self.locale, "grid.check.notNull"), &[("column", &column.name)]);
                    push(&mut problems, &item.row_id, index, ProblemKind::NotNull, message);
                }
                Some(text) => {
                    if let Some((kind, message)) = self.submit_check(index, text) {
                        push(&mut problems, &item.row_id, index, kind, message);
                    }
                }
                None => {}
            }
        }
        problems.sort_by_key(|item| (self.row_index(&item.row_id).unwrap_or(usize::MAX), self.logical_to_display(item.column).unwrap_or(item.column)));
        problems
    }

    /// 一个已显式赋值的文本能不能写进这一列：与暂存同一套类型检查，再加上日期时间、长度与精度。
    fn submit_check(&self, column: usize, text: &str) -> Option<(ProblemKind, String)> {
        if text.contains('\u{1}') {
            return None;
        }
        if let Some(message) = self.validation_message(column, Some(text)) {
            return Some((ProblemKind::Invalid, message));
        }
        let type_name = self.columns.get(column)?.type_name.as_str();
        if let Some(kind) = super::temporal::TemporalKind::of(type_name) {
            if !text.trim().is_empty() && super::temporal::normalize(kind, text).is_err() {
                let message = i18n::fill(&i18n::text(self.locale, "grid.check.temporal"), &[("value", text.trim()), ("format", kind.format_hint())]);
                return Some((ProblemKind::Temporal, message));
            }
        }
        check_declared_size(self.locale, type_name, text)
    }

    /// “预览并提交”前的校验：有问题就记下并显示（红框、改动条上的问题数），返回问题数。
    pub fn check_submit(&mut self) -> usize {
        self.problems = self.submit_problems();
        self.problems_shown = !self.problems.is_empty();
        self.problems.len()
    }

    /// 已显示的问题随暂存重算；全部修正后收起。
    fn refresh_problems(&mut self) {
        if !self.problems_shown {
            return;
        }
        self.problems = self.submit_problems();
        self.problems_shown = !self.problems.is_empty();
    }

    /// 当前显示的校验问题（按显示位置排序）。
    pub fn problems(&self) -> &[SubmitProblem] {
        if self.problems_shown { &self.problems } else { &[] }
    }

    /// 数据库拒绝的那一处修改：把当前格移过去。整行的新增、删除停在当前列。
    /// 行不在这一页时不动，原因仍写在预览里。
    pub fn select_failed(&mut self) -> bool {
        let Some(failure) = self.commit_error.as_ref() else { return false };
        let Some(row) = failure.row_id.as_deref().and_then(|id| self.row_index(id)) else { return false };
        let named = failure.column.as_deref().and_then(|name| self.columns.iter().position(|column| column.name == name));
        let column = named.or_else(|| self.focus_cell().map(|(_, column)| column)).or_else(|| self.visible_columns().first().copied());
        let Some(column) = column else { return false };
        self.select(row, column, false);
        true
    }

    /// 焦点之后的下一处校验问题（显示行、逻辑列）；到末尾回到第一处。
    pub fn next_problem_cell(&self) -> Option<(usize, usize)> {
        let cells: Vec<(usize, usize)> = self.problems().iter().filter_map(|item| Some((self.row_index(&item.row_id)?, item.column))).collect();
        let focus = self.focus_cell();
        let order = |cell: &(usize, usize)| (cell.0, self.logical_to_display(cell.1).unwrap_or(cell.1));
        if let Some(focus) = focus {
            if let Some(next) = cells.iter().copied().find(|cell| order(cell) > order(&focus)) {
                return Some(next);
            }
        }
        cells.first().copied()
    }

    /// 这一格要画成“有问题”的原因：提交前校验、暂存校验或写入失败。没有问题时为空。
    /// 新增/删除整行失败时，这一行的每一格（含行号，column 为 None）都带上原因。
    pub fn cell_issue(&self, row: usize, column: Option<usize>) -> Option<String> {
        let row_id = self.rows.get(row)?.id.as_str();
        if let Some(column) = column {
            if let Some(problem) = self.problems().iter().find(|item| item.row_id == row_id && item.column == column) {
                return Some(problem.message.clone());
            }
            let name = self.columns.get(column)?.name.as_str();
            if let Some(item) = self
                .overlays
                .iter()
                .find(|item| item.kind == "update" && item.row_id == row_id && item.column_name == name && matches!(item.gate, Gate::Validation | Gate::Execution))
            {
                return Some(self.overlay_text(item));
            }
        }
        self.overlays
            .iter()
            .find(|item| item.kind != "update" && item.row_id == row_id && item.gate == Gate::Execution)
            .map(|item| self.overlay_text(item))
    }

    fn overlay_text(&self, item: &Overlay) -> String {
        if item.message.is_empty() {
            self.gate_text(item.gate)
        } else if item.message.starts_with("grid.") {
            i18n::text(self.locale, &item.message)
        } else {
            item.message.clone()
        }
    }

    /// 这一格相对已读取原值的暂存状态。删除盖过修改，新增行整行都算新增。
    pub fn cell_dirty_state(&self, row: usize, column: usize) -> CellDirty {
        let Some(item) = self.rows.get(row) else {
            return CellDirty::Clean;
        };
        if self.overlays.iter().any(|overlay| overlay.kind == "delete" && overlay.row_id == item.id && overlay.gate == Gate::Writable) {
            return CellDirty::Deleted;
        }
        if item.inserted {
            return CellDirty::Inserted;
        }
        if self.overlay_at(row, column).is_some_and(|overlay| overlay.kind == "update" && overlay.gate == Gate::Writable) {
            return CellDirty::Updated;
        }
        CellDirty::Clean
    }

    /// 这一格是否有可撤销的暂存修改（与 `revert_cell` 一致）。
    pub fn can_revert_cell(&self, row_id: &str, column: usize) -> bool {
        self.columns
            .get(column)
            .is_some_and(|col| self.overlays.iter().any(|item| item.kind == "update" && item.row_id == row_id && item.column_name == col.name))
    }

    /// 这一行是否有可撤销的暂存修改或新增（与 `revert_row` 一致）。
    pub fn can_revert_row(&self, row_id: &str) -> bool {
        self.any_row(row_id).is_some_and(|row| row.inserted) || self.overlays.iter().any(|item| item.row_id == row_id)
    }

    /// 去掉这一格的暂存修改。新增行和删除标记不动。
    pub fn revert_cell(&mut self, row_id: &str, column: usize) -> bool {
        let Some(name) = self.columns.get(column).map(|item| item.name.clone()) else {
            return false;
        };
        let before = self.overlays.len();
        self.overlays.retain(|item| !(item.kind == "update" && item.row_id == row_id && item.column_name == name));
        if self.overlays.len() == before {
            return false;
        }
        self.close_preview();
        true
    }

    /// 去掉这一行上的全部暂存。新增行连同行一起丢掉。
    pub fn revert_row(&mut self, row_id: &str) -> bool {
        let inserted = self.any_row(row_id).is_some_and(|row| row.inserted) || self.overlays.iter().any(|item| item.kind == "insert" && item.row_id == row_id);
        let before = self.overlays.len();
        if inserted {
            self.source.retain(|item| item.id != row_id);
            self.overlays.retain(|item| item.row_id != row_id);
            self.cloned.retain(|item| item != row_id);
            self.recompute();
        } else {
            self.overlays.retain(|item| item.row_id != row_id);
            if self.overlays.len() == before {
                return false;
            }
        }
        self.close_preview();
        true
    }

    /// 丢掉全部暂存，包括还没写库的新增行。
    pub fn discard_all_staged(&mut self) {
        let inserted: Vec<String> = self
            .overlays
            .iter()
            .filter(|item| item.kind == "insert")
            .map(|item| item.row_id.clone())
            .chain(self.source.iter().filter(|row| row.inserted).map(|row| row.id.clone()))
            .collect();
        self.overlays.clear();
        self.batches.clear();
        if !inserted.is_empty() {
            self.source.retain(|item| !inserted.iter().any(|id| id == &item.id));
            self.cloned.retain(|item| !inserted.iter().any(|id| id == item));
            self.recompute();
        }
        self.close_preview();
    }

    /// 焦点之后的下一处暂存格；到末尾则回到第一处。
    pub fn next_staged_cell(&self) -> Option<(usize, usize)> {
        let mut cells = Vec::new();
        for item in &self.overlays {
            if !pending_change(item) {
                continue;
            }
            let Some(row) = self.rows.iter().position(|row| row.id == item.row_id) else {
                continue;
            };
            let column = if item.kind == "update" {
                self.columns.iter().position(|column| column.name == item.column_name).unwrap_or(item.column)
            } else {
                self.visible_columns().first().copied().unwrap_or(0)
            };
            cells.push((row, column));
        }
        cells.sort_unstable();
        cells.dedup();
        let focus = self.focus_cell();
        if let Some(focus) = focus {
            if let Some(next) = cells.iter().copied().find(|cell| *cell > focus) {
                return Some(next);
            }
        }
        cells.first().copied()
    }

    /// 按焦点行生成 `SELECT * ... WHERE`。条件不完整或还是预览时为空，不把信封写进语句。
    pub fn select_statement(&self) -> String {
        let where_sql = self.where_text(CopyScope::Row);
        if where_sql.is_empty() || where_sql.contains('\u{1}') {
            return String::new();
        }
        format!("SELECT * FROM {} {where_sql}", self.statement_table())
    }

    /// 按焦点行生成 `UPDATE ... SET ... WHERE`。有暂存修改时 SET 用暂存值，否则用焦点格当前值。
    pub fn update_statement(&self) -> String {
        let Some((row, column)) = self.focus_cell() else {
            return String::new();
        };
        let where_sql = self.where_text(CopyScope::Row);
        if where_sql.is_empty() || where_sql.contains('\u{1}') {
            return String::new();
        }
        let row_id = self.rows.get(row).map(|item| item.id.clone()).unwrap_or_default();
        let engine = crate::adapters::registry::grid_engine(&self.target.engine);
        let mut sets = Vec::new();
        for item in &self.overlays {
            if item.kind != "update" || item.row_id != row_id || item.gate != Gate::Writable || item.column_name.is_empty() {
                continue;
            }
            if item.value.as_deref().is_some_and(|text| text.contains('\u{1}')) {
                return String::new();
            }
            let index = self.columns.iter().position(|column| column.name == item.column_name);
            let literal = self.literal(index.and_then(|index| self.columns.get(index)), item.value.clone());
            sets.push(format!("{} = {literal}", quote_ident(engine, &item.column_name)));
        }
        if sets.is_empty() {
            if self.needs_full(row, column) {
                return String::new();
            }
            let value = self.value_at(row, column).unwrap_or(None);
            if value.as_deref().is_some_and(|text| text.contains('\u{1}')) {
                return String::new();
            }
            let name = self.columns.get(column).map(|item| item.name.clone()).unwrap_or_default();
            let literal = self.literal(self.columns.get(column), value);
            sets.push(format!("{} = {literal}", quote_ident(engine, &name)));
        }
        format!("UPDATE {} SET {} {where_sql}", self.statement_table(), sets.join(", "))
    }

    fn statement_table(&self) -> String {
        if let Some(schema) = &self.schema {
            return qualified_name(schema);
        }
        let engine = crate::adapters::registry::grid_engine(&self.target.engine);
        if self.target.table.is_empty() {
            quote_ident(engine, PLACEHOLDER_TABLE)
        } else if self.target.schema.is_empty() {
            quote_ident(engine, &self.target.table)
        } else {
            format!("{}.{}", quote_ident(engine, &self.target.schema), quote_ident(engine, &self.target.table))
        }
    }

    /// 这一格还能不能按主键把预览读成原值。
    pub fn can_reread(&self, row: usize) -> bool {
        self.rows.get(row).is_some_and(|item| !item.inserted && item.located && !item.locator.is_empty())
    }

    /// 预览信封声明的原字节数。不是信封时为空。
    pub fn preview_total(&self, row: usize, column: usize) -> Option<u64> {
        let text = self.value_at(row, column).flatten()?;
        let type_name = self.column_type(column).unwrap_or("");
        match crate::grid::preview_envelope(&text, type_name, self.sheet_preview_bytes)? {
            crate::grid::PreviewValue::Binary { bytes } | crate::grid::PreviewValue::Text { bytes, .. } => Some(bytes),
        }
    }
}

/// 新增、修改、删除分开的暂存计数。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StagedSummary {
    pub inserts: usize,
    pub updates: usize,
    pub deletes: usize,
    /// 被校验拦下、还不能进预览的已有行修改。
    pub blocked: usize,
    /// 上次写入被数据库拒绝、等待修正或重试的暂存。
    pub failed: usize,
    /// “预览并提交”时发现、尚未修正的校验问题。
    pub invalid: usize,
}

impl StagedSummary {
    /// 未提交改动的总数：与 `SharedGrid::uncommitted` 同一判定，改动条与标签的待提交标记同时出现、同时消失。
    pub fn total(&self) -> usize {
        self.inserts + self.updates + self.deletes + self.blocked
    }
}

/// 仍在等待写入的暂存：可写的，或上次写入失败、保留下来可重试的。
fn pending_change(item: &Overlay) -> bool {
    item.change_id.is_some() && matches!(item.gate, Gate::Writable | Gate::Execution)
}

/// 声明长度与精度校验：char/varchar 按字符数，binary/varbinary 按字节数，decimal(p,s) 的整数位不超过 p-s。
/// 小数位超出时数据库按规则舍入，不当作错误。
pub fn check_declared_size(locale: Locale, type_name: &str, text: &str) -> Option<(ProblemKind, String)> {
    let lower = type_name.trim().to_ascii_lowercase();
    let open = lower.find('(')?;
    let close = lower[open..].find(')').map(|at| open + at)?;
    let base = lower[..open].trim().trim_start_matches("national ").trim();
    let args: Vec<&str> = lower[open + 1..close].split(',').map(str::trim).collect();
    let first = args.first().and_then(|value| value.parse::<usize>().ok())?;
    match base {
        "char" | "varchar" | "character" | "character varying" | "nchar" | "nvarchar" | "varchar2" | "nvarchar2" | "bpchar" | "char varying" => {
            let length = text.chars().count();
            (length > first).then(|| {
                let message = i18n::fill(&i18n::text(locale, "grid.check.tooLong"), &[("max", &first.to_string()), ("length", &length.to_string())]);
                (ProblemKind::Length, message)
            })
        }
        "binary" | "varbinary" => {
            let trimmed = text.trim();
            let hex = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")).or_else(|| trimmed.strip_prefix("\\x"));
            let bytes = match hex {
                Some(digits) => digits.len().div_ceil(2),
                None => trimmed.len(),
            };
            (bytes > first).then(|| {
                let message = i18n::fill(&i18n::text(locale, "grid.check.tooLongBytes"), &[("max", &first.to_string()), ("length", &bytes.to_string())]);
                (ProblemKind::Length, message)
            })
        }
        "decimal" | "numeric" | "dec" | "number" => {
            let scale = args.get(1).and_then(|value| value.parse::<usize>().ok()).unwrap_or(0);
            let trimmed = text.trim().trim_start_matches(['+', '-']);
            if trimmed.contains(['e', 'E']) || !crate::grid::decimal_text(text.trim()) {
                return None;
            }
            let integer = trimmed.split('.').next().unwrap_or("").trim_start_matches('0');
            let allowed = first.saturating_sub(scale);
            (integer.len() > allowed).then(|| {
                let message = i18n::fill(
                    &i18n::text(locale, "grid.check.precision"),
                    &[("precision", &first.to_string()), ("scale", &scale.to_string()), ("digits", &allowed.to_string())],
                );
                (ProblemKind::Precision, message)
            })
        }
        _ => None,
    }
}

/// 格子相对已读取原值的暂存标记。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellDirty {
    Clean,
    Inserted,
    Updated,
    Deleted,
}

/// 表头要画的类型缩写、主键和外键。缩写是固定短码，不进词典。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnHeader {
    pub abbr: String,
    pub primary: bool,
    pub foreign: bool,
    /// 数字列：值右对齐，位数一眼可比。
    pub numeric: bool,
    /// JSON / JSONB 列：单元格显示紧凑 `{ }` 标识以便快捷在记录抽屉检视。
    pub json: bool,
}

pub fn json_type(type_name: &str) -> bool {
    type_name.to_ascii_lowercase().contains("json")
}

/// 判断单元格内容是否应显示紧凑 JSON `{ }` 标识：
/// - JSON/JSONB 列中以 `{` 或 `[` 开头的非空文本（含长值截断预览）直接识别；
/// - 普通文本列中完整合法的 JSON 对象或数组（`{...}` / `[...]`）同样识别，避免 `[info]` 之类普通日志误判。
pub fn is_json_value(json_column: bool, text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if json_column {
        return trimmed.starts_with('{') || trimmed.starts_with('[');
    }
    let shaped = (trimmed.starts_with('{') && trimmed.ends_with('}')) || (trimmed.starts_with('[') && trimmed.ends_with(']'));
    shaped && trimmed.len() <= 16_384 && serde_json::from_str::<serde_json::Value>(trimmed).is_ok()
}

impl SharedGrid {
    pub fn column_header(&self, column: usize) -> Option<ColumnHeader> {
        let item = self.columns.get(column)?;
        let known_type = !item.type_name.trim().is_empty() && item.type_name.trim() != "类型未知";
        Some(ColumnHeader {
            // 查询结果只有在驱动报告了真实类型（或单表定位拿到表结构）时才标出类型徽标。
            abbr: if known_type { type_abbr(&item.type_name) } else { String::new() },
            primary: item.primary,
            foreign: self.foreign_key_for(&item.name).is_some(),
            numeric: if known_type {
                numeric_type(&item.type_name) || (self.mode == GridMode::Query && self.values_look_numeric(column))
            } else {
                self.values_look_numeric(column)
            },
            json: known_type && json_type(&item.type_name),
        })
    }

    /// 查询结果没有可靠的列类型：首屏非空值全是数字时按数字列对齐。
    fn values_look_numeric(&self, column: usize) -> bool {
        let mut seen = false;
        for row in self.rows.iter().take(COLUMN_SAMPLE_ROWS) {
            match row.values.get(column).and_then(|value| value.as_deref()) {
                None => continue,
                Some(text) if looks_numeric(text) => seen = true,
                Some(_) => return false,
            }
        }
        seen
    }
}

/// 数字类型（整数、定点、浮点、货币）。布尔、日期不算：它们不按位数比较。
pub fn numeric_type(type_name: &str) -> bool {
    let lower = type_name.trim().to_ascii_lowercase();
    let base = lower.split(['(', ' ']).next().unwrap_or("");
    matches!(
        base,
        "int" | "integer" | "int2" | "int4" | "int8" | "bigint" | "smallint" | "tinyint" | "mediumint" | "serial" | "bigserial" | "smallserial"
            | "numeric" | "decimal" | "dec" | "number" | "real" | "float" | "float4" | "float8" | "double" | "money" | "smallmoney"
    )
}

/// 一段文本是否是普通的十进制数字（可带符号、小数点、指数）。前导零的编号（如 007）不算。
fn looks_numeric(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 40 {
        return false;
    }
    let digits = trimmed.trim_start_matches(['-', '+']);
    if digits.len() > 1 && digits.starts_with('0') && !digits.starts_with("0.") {
        return false;
    }
    trimmed.parse::<f64>().is_ok_and(f64::is_finite) && trimmed.chars().all(|ch| ch.is_ascii_digit() || matches!(ch, '-' | '+' | '.' | 'e' | 'E'))
}

/// 字段类型缩成表头和记录徽标用的短码，保留真实 SQL 类型语义（区分 VARCHAR / CHAR / TEXT 等）。
pub fn type_abbr(type_name: &str) -> String {
    let lower = type_name.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "类型未知" || lower == "null" {
        return String::new();
    }
    if lower.starts_with("character varying") {
        return "VARCHAR".to_owned();
    }
    if lower.starts_with("timestamp") {
        return "TS".to_owned();
    }
    if lower.starts_with("double precision") {
        return "DOUBLE".to_owned();
    }
    let base = lower.split(['(', ' ', '[']).next().unwrap_or("");
    match base {
        "bigint" | "int8" | "bigserial" => "BIGINT",
        "tinyint" => "TINYINT",
        "smallint" | "int2" | "smallserial" => "SMALLINT",
        "int" | "integer" | "int4" | "serial" | "mediumint" => "INT",
        "year" => "YEAR",
        "json" | "jsonb" => "JSON",
        "xml" => "XML",
        "bool" | "boolean" | "bit" => "BOOL",
        "blob" | "tinyblob" | "mediumblob" | "longblob" | "bytea" | "image" | "raw" | "byte" => "BLOB",
        "binary" => "BINARY",
        "varbinary" => "VARBIN",
        "datetime" | "datetime2" | "datetimeoffset" | "smalldatetime" => "DATETIME",
        "timestamptz" => "TS",
        "date" => "DATE",
        "time" | "timetz" => "TIME",
        "varchar" | "varchar2" | "varying" => "VARCHAR",
        "nvarchar" | "nvarchar2" => "NVARCHAR",
        "char" | "bpchar" | "character" => "CHAR",
        "nchar" => "NCHAR",
        "uuid" | "uniqueidentifier" => "UUID",
        "enum" => "ENUM",
        "set" => "SET",
        "text" | "clob" | "string" | "citext" | "tinytext" | "mediumtext" | "longtext" | "ntext" | "name" => "TEXT",
        "double" | "float8" => "DOUBLE",
        "float" | "float4" | "real" => "FLOAT",
        "decimal" | "dec" => "DECIMAL",
        "numeric" | "number" => "NUMERIC",
        "money" | "smallmoney" => "MONEY",
        "" => "",
        other => {
            let short: String = other.chars().filter(|ch| ch.is_ascii_alphanumeric()).take(7).collect();
            return short.to_ascii_uppercase();
        }
    }
    .to_owned()
}

/// 把 TSV 文本拆成行列。引号包住的字段可以含制表符和换行，两个引号是一个引号；
/// 没加引号、正好等于 NULL 复制标记（非空时）的字段是数据库 NULL——和本网格复制出的 TSV 互为逆。
/// 行尾的 \r 去掉，末尾一个换行不算新的一行。
fn parse_tsv(text: &str, null_token: &str) -> Vec<Vec<Option<String>>> {
    let text = text.strip_suffix('\n').map(|rest| rest.strip_suffix('\r').unwrap_or(rest)).unwrap_or(text);
    let mut lines: Vec<Vec<Option<String>>> = Vec::new();
    let mut line: Vec<Option<String>> = Vec::new();
    let mut chars = text.chars().peekable();
    loop {
        // 一个字段。
        let mut field = String::new();
        let quoted = chars.peek() == Some(&'"');
        if quoted {
            chars.next();
            while let Some(ch) = chars.next() {
                if ch == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        field.push('"');
                    } else {
                        break;
                    }
                } else {
                    field.push(ch);
                }
            }
            // 引号后面到分隔符之前的内容原样接上，不丢字。
            while let Some(ch) = chars.peek().copied() {
                if ch == '\t' || ch == '\n' {
                    break;
                }
                chars.next();
                if ch != '\r' {
                    field.push(ch);
                }
            }
        } else {
            while let Some(ch) = chars.peek().copied() {
                if ch == '\t' || ch == '\n' {
                    break;
                }
                chars.next();
                field.push(ch);
            }
            if field.ends_with('\r') {
                field.pop();
            }
        }
        let value = if !quoted && !null_token.is_empty() && field == null_token { None } else { Some(field) };
        line.push(value);
        match chars.next() {
            Some('\t') => continue,
            Some('\n') => lines.push(std::mem::take(&mut line)),
            _ => {
                lines.push(line);
                break;
            }
        }
    }
    lines
}

pub fn operation_banner(target: &GridTarget) -> String {
    let object = if target.schema.is_empty() {
        format!("{}.{}", target.database, target.table)
    } else {
        format!("{}.{}.{}", target.database, target.schema, target.table)
    };
    format!("{} · {} · {} · {}", target.connection_name, target.environment, object, target.engine)
}

/// 给人看的来源说明：环境与引擎换成当前语言的显示名（“本地”“SQLite”），
/// 不把 local、sqlite 这类内部 id 直接摆在标题下。`operation_banner` 保留原样给日志与确认层比对。
pub fn display_banner(target: &GridTarget, locale: Locale) -> String {
    let object = if target.schema.is_empty() {
        format!("{}.{}", target.database, target.table)
    } else {
        format!("{}.{}.{}", target.database, target.schema, target.table)
    };
    let env_key = format!("ui.conn.env.{}", target.environment);
    let env = i18n::text(locale, &env_key);
    let env = if env == env_key { target.environment.clone() } else { env };
    let engine = crate::ui::kit::engine_label(&target.engine);
    let engine = if engine == "Database" { target.engine.as_str() } else { engine };
    [target.connection_name.as_str(), env.as_str(), object.as_str(), engine]
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// 单表 SELECT 的结构证明。拒绝时返回具体原因键：联接、聚合、多语句、括号（子查询/派生表）
/// 和多表各有各的说法，界面直接显示这一条，而不是笼统的"只读"。
pub fn prove_single_table(engine: &str, sql: &str) -> Result<TableProof, &'static str> {
    let report = split_sql(engine, sql);
    if report.refusal.is_some() {
        return Err("grid.readonly.unparsed");
    }
    // 字符串里的反斜杠在其他会话设置（MySQL NO_BACKSLASH_ESCAPES/ANSI_QUOTES、PG E'…'）下可能改变引号边界，
    // 按默认读法证明的单表可能并不是服务器看到的语句：保守拒绝。
    if crate::query::split::has_mode_dependent_escape(engine, sql) {
        return Err("grid.readonly.ambiguousEscape");
    }
    // 证明只看代码：注释（行尾 `-- a, b`、`/* (x) */`）里的逗号、括号和关键字不算，
    // 引号外的换行与多个空白折成一个空格，`SELECT id\nFROM t` 与单行写法同样能证明；
    // 引号标识符与字符串里的空白原样保留，注释的词法（`#`、反斜杠、dollar-quote）按引擎。
    let pieces = report
        .pieces
        .into_iter()
        .map(|piece| crate::query::normalize_sql_code(engine, &piece.text))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>();
    if pieces.len() != 1 {
        return Err("grid.readonly.multiStatement");
    }
    let statement = pieces[0].trim().trim_end_matches(';').trim();
    let upper = statement.to_ascii_uppercase();
    if !upper.starts_with("SELECT") {
        return Err("grid.readonly.notSelect");
    }
    let padded = format!(" {} ", upper);
    if padded.contains(" JOIN ") {
        return Err("grid.readonly.join");
    }
    if padded.contains(" UNION ") || padded.contains(" INTERSECT ") || padded.contains(" EXCEPT ") {
        return Err("grid.readonly.setOperation");
    }
    // 聚合：显式分组，或结果里直接有聚合函数。括号里只有函数调用，不该被当成子查询。
    let aggregating = padded.contains(" GROUP ") || padded.contains(" HAVING ") || padded.contains(" WINDOW ") || has_aggregate_call(&upper);
    if aggregating {
        return Err("grid.readonly.aggregate");
    }
    if padded.contains(" INTO ") {
        return Err("grid.readonly.notSelect");
    }
    if statement.contains('(') {
        return Err("grid.readonly.parentheses");
    }
    let marker = match upper.find(" FROM ") {
        Some(index) => index,
        None => return Err("grid.readonly.notSelect"),
    };
    // FROM 之后、下一个子句之前出现逗号就是多表（隐式联接），不是一张表的定位范围。
    let tail = &upper[marker + " FROM ".len()..];
    let cut = [" WHERE ", " GROUP ", " HAVING ", " ORDER ", " LIMIT ", " OFFSET ", " FOR ", " UNION ", " WINDOW "]
        .iter()
        .filter_map(|word| tail.find(word))
        .min()
        .unwrap_or(tail.len());
    if tail[..cut].contains(',') {
        return Err("grid.readonly.multiTable");
    }
    let after = statement[marker + " FROM ".len()..].trim_start();
    let mut parts = Vec::new();
    let mut current = String::new();
    // 引号标识符整体读入（可含空格、点与逗号），`""`、`]]` 这类双写还原成一个；引号外遇到空白或逗号即结束。
    let mut chars = after.chars().peekable();
    while let Some(ch) = chars.next() {
        if crate::adapters::query::is_identifier_quote(ch) {
            let close = if ch == '[' { ']' } else { ch };
            while let Some(inner) = chars.next() {
                if inner == close {
                    if chars.peek() == Some(&close) {
                        chars.next();
                        current.push(close);
                        continue;
                    }
                    break;
                }
                current.push(inner);
            }
            continue;
        }
        if ch.is_whitespace() || ch == ',' {
            break;
        }
        if ch == '.' {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
            continue;
        }
        current.push(ch);
    }
    if !current.is_empty() {
        parts.push(current);
    }
    match parts.as_slice() {
        [table] => Ok(TableProof { schema: None, table: table.clone() }),
        [schema, table] => Ok(TableProof { schema: Some(schema.clone()), table: table.clone() }),
        _ => Err("grid.readonly.multiTable"),
    }
}

/// 结果里直接调用聚合函数：COUNT/SUM/AVG/MIN/MAX 后面紧跟括号，且前面不是标识符的一部分。
fn has_aggregate_call(upper: &str) -> bool {
    ["COUNT", "SUM", "AVG", "MIN", "MAX"].iter().any(|name| {
        let mut rest = upper;
        while let Some(index) = rest.find(name) {
            let before = rest[..index].chars().next_back();
            let after = rest[index + name.len()..].trim_start();
            if !before.is_some_and(|ch| ch.is_alphanumeric() || ch == '_') && after.starts_with('(') {
                return true;
            }
            rest = &rest[index + name.len()..];
        }
        false
    })
}

pub fn schema_from_parts(engine: &str, schema: &str, name: &str, kind: &str, columns: Vec<Column>, key: Vec<String>) -> Result<TableSchema, String> {
    let kind = if kind == "view" { "view" } else { "table" };
    Ok(TableSchema { engine: Engine::parse(engine)?, schema: schema.to_owned(), name: name.to_owned(), kind, columns, key })
}

pub fn schema_from_dto(dto: &SchemaDto) -> Result<TableSchema, String> {
    schema_from_parts(
        &dto.engine,
        &dto.schema,
        &dto.name,
        &dto.kind,
        dto.columns.iter().map(column_from_dto).collect(),
        dto.key.clone(),
    )
}

fn column_from_dto(column: &ColumnDto) -> Column {
    Column {
        name: column.name.clone(),
        type_name: column.type_name.clone(),
        nullable: column.nullable,
        primary: column.primary,
        unique: column.unique,
        auto: column.auto,
        default: column.default.clone(),
        generated: column.generated,
        choices: column.choices.clone(),
    }
}

pub fn columns_from_schema(schema: &TableSchema, editable: bool) -> Vec<GridColumn> {
    schema
        .columns
        .iter()
        .map(|column| GridColumn {
            name: column.name.clone(),
            type_name: column.type_name.clone(),
            nullable: column.nullable,
            primary: column.primary,
            unique: column.unique,
            auto: column.auto,
            width: 140.0,
            editable: editable && schema.kind == "table",
            default: column.default.clone(),
            generated: column.generated,
            choices: column.choices.clone(),
        })
        .collect()
}

/// 消费式转换分页结果：直接移交单元格与定位字符串所有权，避免开表/翻页时整页二次深拷贝。
pub fn rows_into_page(columns: &[GridColumn], page: PageDto) -> Vec<GridRow> {
    let mut out = Vec::with_capacity(page.rows.len());
    for mut row in page.rows {
        let mut values = Vec::with_capacity(columns.len());
        for column in columns {
            values.push(row.cells.remove(&column.name).flatten());
        }
        let locator = row.locator_columns.into_iter().zip(row.locator_values).collect();
        out.push(GridRow {
            id: row.id,
            values,
            located: row.located,
            locator,
            inserted: false,
        });
    }
    out
}

#[allow(dead_code)]
pub fn rows_from_page(columns: &[GridColumn], page: &PageDto) -> Vec<GridRow> {
    page.rows
        .iter()
        .map(|row| GridRow {
            id: row.id.clone(),
            values: columns.iter().map(|column| row.cells.get(&column.name).cloned().unwrap_or(None)).collect(),
            located: row.located,
            locator: row.locator_columns.iter().cloned().zip(row.locator_values.iter().cloned()).collect(),
            inserted: false,
        })
        .collect()
}

#[allow(dead_code)]
pub fn column_of(name: &str, type_name: &str, primary: bool) -> Column {
    Column { name: name.to_owned(), type_name: type_name.to_owned(), nullable: !primary, primary, unique: primary, auto: primary, ..Column::default() }
}

#[allow(dead_code)]
pub fn classify(locale: Locale, value: Option<Option<String>>, type_name: &str, opened: bool) -> ShownCell {
    classify_with_limit(locale, value, type_name, opened, 1024)
}

/// 与 classify 相同，但用设置里的预览上限判断“大字段”；默认仍是 1024 字节。
pub fn classify_with_limit(
    locale: Locale,
    value: Option<Option<String>>,
    type_name: &str,
    opened: bool,
    preview_bytes: usize,
) -> ShownCell {
    let Some(value) = value else {
        return ShownCell { kind: CellKind::Unset, label: i18n::text(locale, "grid.value.unsetLabel"), body: String::new(), preview: false };
    };
    let Some(text) = value else {
        return ShownCell { kind: CellKind::Null, label: "NULL".to_owned(), body: String::new(), preview: false };
    };
    if text.is_empty() {
        return ShownCell { kind: CellKind::Empty, label: i18n::text(locale, "grid.value.emptyLabel"), body: String::new(), preview: false };
    }
    // 只有按列类型与预览上限真的会被截断的形态才算信封；形状相同的普通文本仍是原值。
    if let Some(envelope) = crate::grid::preview_envelope(&text, type_name, preview_bytes) {
        return match envelope {
            crate::grid::PreviewValue::Binary { bytes } => ShownCell {
                kind: CellKind::Binary,
                label: format!("{} {bytes}", i18n::text(locale, "grid.value.binaryLabel")),
                body: String::new(),
                preview: true,
            },
            // 大字段显示开头一段（单行）加省略号：看得出是什么内容；大小写在悬停提示里。
            crate::grid::PreviewValue::Text { bytes: _, preview } => ShownCell {
                kind: CellKind::Large,
                label: large_label(&preview),
                body: if opened { preview } else { String::new() },
                preview: true,
            },
        };
    }
    if matches!(value_family(type_name), ValueFamily::Binary) {
        return ShownCell {
            kind: CellKind::Binary,
            label: format!("{} {}", i18n::text(locale, "grid.value.binaryLabel"), text.len() / 2),
            body: if opened { text } else { String::new() },
            preview: false,
        };
    }
    if text.len() > preview_bytes.max(1) && !opened {
        return ShownCell {
            kind: CellKind::Large,
            label: large_label(&text),
            body: String::new(),
            preview: false,
        };
    }
    ShownCell { kind: CellKind::Text, label: text.clone(), body: text, preview: false }
}

/// 大字段在格子里的样子：前 120 个字符压成一行，末尾加省略号。
fn large_label(text: &str) -> String {
    let flat: String = text.chars().take(120).map(|ch| if ch.is_control() { ' ' } else { ch }).collect();
    format!("{}…", flat.trim_end())
}

/// 结果里哪些列名不能证明就是来源表的同名原列。`names` 是结果的列名，按出现顺序。
/// 只认 `*`、`表.*`、`列`、`表.列`，以及别名与原名相同的写法；其余一律当成算出来的。
fn derived_columns(engine: &str, sql: &str, names: &[String]) -> HashSet<String> {
    let all = || names.iter().cloned().collect::<HashSet<_>>();
    if prove_single_table(engine, sql).is_err() {
        return all();
    }
    let code = crate::query::normalize_sql_code(engine, sql);
    let Some(items) = select_items(engine, &code) else { return all() };
    let stars = items.iter().filter(|item| item.is_star()).count();
    let plain = items.len() - stars;
    if stars > 1 || (stars == 0 && plain != names.len()) || plain > names.len() {
        return all();
    }
    let starred = names.len() - plain;
    let mut derived = HashSet::new();
    let mut index = 0;
    for item in &items {
        if item.is_star() {
            index += starred;
            continue;
        }
        if !item.is_column(&names[index]) {
            derived.insert(names[index].clone());
        }
        index += 1;
    }
    derived
}

/// SELECT 列表里的一项，切成标识符与符号；引号标识符记下是否带引号。
#[derive(Debug, Default)]
struct SelectItem(Vec<SelectToken>);

#[derive(Debug, PartialEq, Eq)]
enum SelectToken {
    Name { text: String, quoted: bool },
    Dot,
    Star,
    Other,
}

impl SelectItem {
    fn is_star(&self) -> bool {
        use SelectToken::*;
        matches!(self.0.as_slice(), [Star] | [Name { .. }, Dot, Star] | [Name { .. }, Dot, Name { .. }, Dot, Star])
    }

    /// 这一项就是名为 `name` 的原列，没有计算也没有改名。
    fn is_column(&self, name: &str) -> bool {
        use SelectToken::*;
        let mut rest = self.0.as_slice();
        while let [Name { .. }, Dot, tail @ ..] = rest {
            rest = tail;
        }
        let same = |token: &SelectToken| match token {
            Name { text, quoted: true } => text == name,
            Name { text, quoted: false } => text.eq_ignore_ascii_case(name),
            _ => false,
        };
        match rest {
            [column] => same(column),
            [column, alias] => same(column) && same(alias),
            [column, Name { text, quoted: false }, alias] => text.eq_ignore_ascii_case("AS") && same(column) && same(alias),
            _ => false,
        }
    }
}

/// 切开已规整的单表 SELECT 的列表部分；引号没配对或找不到 FROM 时返回 None。
fn select_items(engine: &str, code: &str) -> Option<Vec<SelectItem>> {
    let mut items = vec![SelectItem::default()];
    // DISTINCT、行数上限和修饰词不是列项的一部分，写法随方言不同。
    let list = crate::adapters::query::select_items_text(engine, code.trim().get("SELECT".len()..)?);
    let mut chars = list.chars().peekable();
    while let Some(ch) = chars.next() {
        let token = if ch.is_whitespace() {
            continue;
        } else if ch == ',' {
            items.push(SelectItem::default());
            continue;
        } else if ch == '.' {
            SelectToken::Dot
        } else if ch == '*' {
            SelectToken::Star
        } else if ch == '\'' {
            // 字符串常量：整体跳过，里面的逗号不分项。
            loop {
                if chars.next()? == '\'' && chars.next_if_eq(&'\'').is_none() {
                    break;
                }
            }
            SelectToken::Other
        } else if crate::adapters::query::is_identifier_quote(ch) {
            let close = if ch == '[' { ']' } else { ch };
            let mut text = String::new();
            loop {
                let inner = chars.next()?;
                if inner == close && chars.next_if_eq(&close).is_none() {
                    break;
                }
                text.push(inner);
            }
            SelectToken::Name { text, quoted: true }
        } else if ch.is_alphanumeric() || matches!(ch, '_' | '$' | '#') {
            let mut text = String::from(ch);
            while let Some(next) = chars.next_if(|next| next.is_alphanumeric() || matches!(next, '_' | '$' | '#')) {
                text.push(next);
            }
            if text.eq_ignore_ascii_case("FROM") {
                return Some(items);
            }
            SelectToken::Name { text, quoted: false }
        } else {
            SelectToken::Other
        };
        items.last_mut()?.0.push(token);
    }
    None
}

fn editable_names(schema: &TableSchema, columns: &[String], proof: &TableProof) -> Vec<String> {
    let _ = proof;
    columns.iter().filter(|name| schema.columns.iter().any(|column| column.name == name.as_str())).cloned().collect()
}

/// 本地在已读取行上复算同一条条件（查询结果，或连接断开后新加的条件）；NULL 不参与相等、范围和集合的命中，与 SQL 语义一致。
fn draft_matches(value: Option<&str>, column: Option<&GridColumn>, draft: &FilterDraft) -> bool {
    let numeric = column.is_some_and(|item| matches!(value_family(&item.type_name), ValueFamily::Integer | ValueFamily::Decimal | ValueFamily::Float));
    match draft.op.as_str() {
        "null" => value.is_none(),
        "notnull" => value.is_some(),
        "empty" => value == Some(""),
        "contains" => value.is_some_and(|text| text.to_lowercase().contains(&draft.value.to_lowercase())),
        "starts" => value.is_some_and(|text| text.to_lowercase().starts_with(&draft.value.to_lowercase())),
        "eq" => value == Some(draft.value.as_str()),
        // SQL 里 NULL <> 值 不成立，因此 NULL 不算命中"不等于"。
        "ne" => value.is_some() && value != Some(draft.value.as_str()),
        "gt" | "lt" => {
            let Some(text) = value else {
                return false;
            };
            let order = compare_cell(Some(text), Some(draft.value.as_str()), numeric);
            if draft.op == "gt" {
                order.is_gt()
            } else {
                order.is_lt()
            }
        }
        "between" => {
            let Some(text) = value else {
                return false;
            };
            compare_cell(Some(text), Some(draft.value.as_str()), numeric).is_ge()
                && compare_cell(Some(text), Some(draft.second.as_str()), numeric).is_le()
        }
        "in" => match value {
            Some(text) => SharedGrid::filter_values(draft).iter().any(|item| item == text),
            None => false,
        },
        _ => true,
    }
}

fn compare_cell(left: Option<&str>, right: Option<&str>, numeric: bool) -> Ordering {
    match (left, right) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(left), Some(right)) if numeric => {
            let a = left.parse::<f64>().ok();
            let b = right.parse::<f64>().ok();
            match (a, b) {
                (Some(a), Some(b)) => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
                _ => left.cmp(right),
            }
        }
        (Some(left), Some(right)) => left.cmp(right),
    }
}

fn quote_tsv(value: &str, force: bool) -> String {
    if force || value.contains('\t') || value.contains('\n') || value.contains('\r') || value.contains('"') {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

/// 列宽跟着列名保留，翻页或重新读取时不会回到默认宽度。
/// 第一次出现的列按列名、类型与首屏数据估一个合适的宽度：短的数字列不占 140，
/// 邮箱、时间戳这类列不一上来就被截断。用户拖过的宽度按列名保留，不被覆盖。
fn merge_widths(previous: &[GridColumn], mut columns: Vec<GridColumn>, rows: &[GridRow]) -> Vec<GridColumn> {
    for (index, column) in columns.iter_mut().enumerate() {
        if let Some(width) = previous.iter().find(|item| item.name == column.name).map(|item| item.width) {
            column.width = width;
        } else {
            column.width = estimate_width(column, rows.iter().map(|row| row.values.get(index).and_then(|value| value.as_deref())));
        }
    }
    columns
}

/// 初始列宽的上限：再宽的列也先让出屏幕，需要时双击表头边界自适应或拖宽。
const COLUMN_AUTO_MAX_WIDTH: f32 = 320.0;
/// 估宽时最多看的行数：首屏足够代表这一列，长结果不为估宽遍历全部行。
const COLUMN_SAMPLE_ROWS: usize = 200;

/// 一段文字在网格正文字号下的大致宽度：全角字符按一个字宽，其余按半个字宽。
pub(crate) fn text_width_estimate(text: &str, half: f32) -> f32 {
    text.lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(80)
        .map(|ch| if ch.len_utf8() >= 3 { half * 1.8 } else { half })
        .sum()
}

pub(crate) fn estimate_width<'a>(column: &GridColumn, values: impl Iterator<Item = Option<&'a str>>) -> f32 {
    // 表头按实际渲染的缩写（type_abbr）计算：单元格内边距 + 列名 + 类型徽标 + 主键图标，既不虚宽也不裁切类型字形。
    // 列名多是小写字母，半粗实测约 7.3px 一字；估宽了首屏就会少放半列。
    let mut header = text_width_estimate(&column.name, 7.4) + 28.0;
    let abbr = type_abbr(&column.type_name);
    if !abbr.is_empty() {
        header += text_width_estimate(&abbr, 6.8) + 16.0;
    }
    if column.primary {
        header += 16.0;
    }
    let body = values
        .take(COLUMN_SAMPLE_ROWS)
        .map(|value| text_width_estimate(value.unwrap_or("NULL"), 8.0))
        .fold(0.0_f32, f32::max)
        + 26.0;
    header.max(body).clamp(64.0, COLUMN_AUTO_MAX_WIDTH).round()
}

fn domain_column(column: &GridColumn) -> Column {
    Column {
        name: column.name.clone(),
        type_name: column.type_name.clone(),
        nullable: column.nullable,
        primary: column.primary,
        unique: column.unique,
        auto: column.auto,
        default: column.default.clone(),
        generated: column.generated,
        choices: column.choices.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn overlay(
    row: usize,
    row_id: String,
    column: usize,
    column_name: String,
    value: Option<String>,
    gate: Gate,
    message: String,
    change_id: Option<String>,
    kind: &'static str,
) -> Overlay {
    Overlay { row, row_id, column, column_name, value, gate, message, change_id, kind, batch: None }
}

pub(crate) fn cell_of(value: Option<String>) -> Cell {
    match value {
        Some(text) => Cell::Text(text),
        None => Cell::Null,
    }
}

fn pairs(locator: &[(String, Option<String>)]) -> Vec<(String, Cell)> {
    locator.iter().map(|(name, value)| (name.clone(), cell_of(value.clone()))).collect()
}

fn value_args(locator: &[(String, Option<String>)]) -> Vec<ValueArg> {
    locator.iter().map(|(name, value)| ValueArg { column: name.clone(), value: value.clone(), resolved: true }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_column(name: &str) -> GridColumn {
        GridColumn {
            name: name.to_owned(),
            type_name: "text".to_owned(),
            nullable: true,
            primary: name == "id",
            unique: name == "id",
            auto: name == "id",
            width: 120.0,
            editable: true,
            ..GridColumn::default()
        }
    }

    fn row(id: &str, values: Vec<Option<&str>>, located: bool) -> GridRow {
        GridRow {
            id: id.to_owned(),
            values: values.into_iter().map(|value| value.map(str::to_owned)).collect(),
            located,
            locator: if located { vec![("id".to_owned(), Some(id.to_owned()))] } else { Vec::new() },
            inserted: false,
        }
    }

    fn int_column(name: &str) -> GridColumn {
        GridColumn { type_name: "integer".to_owned(), ..text_column(name) }
    }

    fn schema() -> TableSchema {
        schema_from_parts("sqlite", "", "customers", "table", vec![column_of("id", "integer", true), column_of("name", "text", false)], vec!["id".to_owned()]).unwrap()
    }

    // 旧统计路径用于语义对照和显式基准：按 id 找行，并复制值/完整值及未读行 id。
    fn legacy_unresolved_source_cells(grid: &SharedGrid) -> Vec<(String, usize)> {
        let mut cells = Vec::new();
        for row in grid.source.iter().filter(|row| !row.inserted) {
            for (column, origin) in grid.columns.iter().enumerate() {
                let value = grid.overlays.iter()
                    .find(|item| item.row_id == row.id && item.column_name == origin.name && item.kind == "update")
                    .map(|item| item.value.clone())
                    .or_else(|| grid.any_row(&row.id).and_then(|item| item.values.get(column).cloned()));
                if value.flatten().is_some_and(|text| crate::grid::preview_envelope(&text, &origin.type_name, grid.sheet_preview_bytes).is_some())
                    && grid.full_text_of(&row.id, column).is_none()
                {
                    cells.push((row.id.clone(), column));
                }
            }
        }
        cells
    }

    #[test]
    fn end_of_page_stops_continuation_even_when_a_cached_count_is_stale() {
        let mut grid = SharedGrid::new();
        grid.load_local(vec![text_column("id")], vec![row("1", vec![Some("1")], true)], Some(1000), None);
        assert!(grid.has_more_rows());
        grid.append_page(Vec::new(), None, false);
        assert!(!grid.has_more_rows(), "空的终页不能因旧计数继续自动请求同一页");
    }

    #[test]
    fn preview_scan_matches_original_with_overlays_hidden_rows_and_ready_null() {
        let envelope = "\u{1}t:3000:preview";
        let mut grid = SharedGrid::new();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            (1..=5).map(|id| row(&id.to_string(), vec![Some(&id.to_string()), Some(envelope)], true)).collect(),
            Some(5), Some(schema()),
        );
        let reads = grid.begin_unresolved_full();
        assert_eq!(reads.len(), 5);
        assert!(grid.apply_full(&reads[0], None), "缓存的数据库 NULL 是完整值");
        assert!(grid.apply_full(&reads[1], Some("完整值".repeat(10_000))));
        assert!(grid.fail_full(&reads[2], "retry"));
        assert_eq!(grid.stage_text(3, 1, Some("替换值".to_owned())), Gate::Writable);
        assert_eq!(grid.stage_insert(), Gate::Writable);
        grid.set_search("1");
        let expected = legacy_unresolved_source_cells(&grid);
        assert_eq!(expected, vec![("3".to_owned(), 1), ("5".to_owned(), 1)]);
        assert_eq!(grid.unresolved_source_cells(), expected);
        assert_eq!(grid.unresolved_previews(), expected.len());
        assert_eq!(grid.full_text_of("1", 1), Some(None));
        grid.revert_cell("4", 1);
        assert_eq!(grid.unresolved_source_cells(), legacy_unresolved_source_cells(&grid));
        assert_eq!(grid.unresolved_previews(), 3);
    }

    /// 测试用：在本地应用一条“列 = 值”的可视化筛选（查找不再筛行，需要隐藏行时用筛选）。
    fn narrow(grid: &mut SharedGrid, column: &str, value: &str) {
        let index = grid.add_filter(column);
        assert!(grid.set_filter_op(index, "eq") || grid.filters()[index].op == "eq");
        assert!(grid.update_filter_text(index, true, value));
        assert!(grid.apply_filters(false).is_ok());
    }

    #[test]
    fn fit_candidates_match_stable_unicode_sort_and_keep_staged_values() {
        let mut grid = SharedGrid::new();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            (0..150).map(|id| {
                let value = if id % 3 == 0 { format!("中文{id:03}") } else { format!("ascii{id:03}") };
                row(&id.to_string(), vec![Some(&id.to_string()), Some(&value)], true)
            }).collect(),
            Some(150), Some(schema()),
        );
        assert_eq!(grid.stage_text(149, 1, Some("最长的暂存内容".repeat(40))), Gate::Writable);
        let mut expected: Vec<String> = (0..grid.loaded_len()).map(|row| grid.cell_label(row, 1)).collect();
        expected.sort_by_key(|text| std::cmp::Reverse(text.chars().count()));
        expected.truncate(64);
        assert_eq!(grid.fit_column_labels(1), expected, "包含同长度项的稳定顺序");
        assert!(grid.fit_column_labels(2).is_empty());
        narrow(&mut grid, "name", "missing");
        assert!(grid.fit_column_labels(1).is_empty());
    }

    /// Run with --ignored --nocapture. Compares display/mark/preview preparation only;
    /// it does not measure TableState refresh, frame rendering, database I/O or process RSS.
    #[test]
    #[ignore = "manual grid preparation benchmark"]
    fn benchmark_grid_display_preparation() {
        use std::hint::black_box;
        use std::time::Instant;
        let mut grid = SharedGrid::new();
        let row_count = 3_000;
        let column_count = 8;
        let visible_rows = 30;
        let text = "x".repeat(128);
        let columns = (0..column_count).map(|column| text_column(&format!("c{column}"))).collect();
        let rows = (0..row_count).map(|id| row(&id.to_string(), vec![Some(&text); column_count], false)).collect();
        grid.load_local(columns, rows, Some(row_count as i64), None);
        grid.set_viewport(visible_rows);
        // Shared formatter keeps this comparison conservative: the legacy preparation also
        // benefits from the optimized direct-row preview check, but still materializes all cells.
        let legacy = || {
            let labels: Vec<Vec<String>> = (0..grid.loaded_len()).map(|row| grid.sheet_line(row)).collect();
            let marks: Vec<Vec<CellDirty>> = (0..grid.loaded_len())
                .map(|row| (0..column_count).map(|column| grid.cell_dirty_state(row, column)).collect()).collect();
            let unresolved = legacy_unresolved_source_cells(&grid);
            (labels, marks, unresolved)
        };
        let current = || {
            let labels = grid.rendered_labels();
            let marks: Vec<Vec<CellDirty>> = (0..visible_rows)
                .map(|row| (0..column_count).map(|column| grid.cell_dirty_state(row, column)).collect()).collect();
            (labels, marks, grid.unresolved_previews())
        };
        let baseline = legacy();
        let optimized = current();
        assert_eq!(baseline.0[..visible_rows], optimized.0);
        assert_eq!(baseline.1[..visible_rows], optimized.1);
        assert_eq!(baseline.2.len(), optimized.2);
        let payload_bytes: usize = baseline.0.iter().flatten().map(String::len).sum();
        let capacity_bytes: usize = baseline.0.iter().flatten().map(String::capacity).sum();
        let visible_payload: usize = optimized.0.iter().flatten().map(String::len).sum();
        drop((baseline, optimized));
        let rounds = 3;
        let started = Instant::now();
        for _ in 0..rounds { black_box(legacy()); }
        let legacy_elapsed = started.elapsed();
        let started = Instant::now();
        for _ in 0..rounds { black_box(current()); }
        let current_elapsed = started.elapsed();
        eprintln!("grid-preparation rows={row_count} columns={column_count} visible_rows={visible_rows} rounds={rounds} legacy_us={} current_us={} legacy_display_payload_bytes={payload_bytes} legacy_display_string_capacity_bytes={capacity_bytes} current_delegate_retained_display_bytes=0 visible_temporary_payload_bytes={visible_payload}", legacy_elapsed.as_micros(), current_elapsed.as_micros());
    }

    #[test]
    fn views_share_rows_across_sort_filter_and_retention_and_writes_are_isolated() {
        let mut grid = SharedGrid::new();
        grid.load_local(vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some("alpha")], true), row("2", vec![Some("2"), Some("beta")], true)], Some(2), Some(schema()));
        assert!(Arc::ptr_eq(&grid.source[0], &grid.rows[0]));
        let original = Arc::clone(&grid.source[0]);
        grid.sort = Some(("name".into(), true));
        grid.recompute();
        assert_eq!(grid.rows[0].id, "2");
        assert!(Arc::ptr_eq(&grid.source[1], &grid.rows[0]));
        narrow(&mut grid, "name", "alpha");
        assert_eq!(grid.rows.len(), 1);
        assert!(Arc::ptr_eq(&original, &grid.rows[0]));
        assert_eq!(grid.stage_text_by_id("1", 1, Some("staged".into())), Gate::Writable);
        grid.retain_staged_rows();
        assert!(Arc::ptr_eq(&original, &grid.retained[0]));
        grid.set_row_value("1", "name", Some("committed".into()));
        assert_eq!(original.values[1].as_deref(), Some("alpha"), "共享的旧快照不被写回修改");
        assert_eq!(grid.retained[0].values[1].as_deref(), Some("committed"));
        grid.clear_filters();
        for view in &grid.rows {
            let source = grid.source.iter().find(|row| row.id == view.id).unwrap();
            assert!(Arc::ptr_eq(source, view));
        }
    }

    #[test]
    fn indexed_full_cache_keeps_columns_independent_and_prunes_absent_rows() {
        let mut grid = SharedGrid::new();
        grid.load_local(vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some("alpha")], true), row("2", vec![Some("2"), Some("beta")], true)], Some(2), Some(schema()));
        grid.store_full("1", "id", FullState::Ready(None), CellPhase::Full, String::new());
        grid.store_full("1", "name", FullState::Ready(Some("full".into())), CellPhase::Full, String::new());
        grid.store_full("2", "name", FullState::Failed("retry".into()), CellPhase::Error, "retry".into());
        grid.set_search("alpha");
        assert_eq!(grid.full_state("1", "id"), Some(&FullState::Ready(None)));
        assert_eq!(grid.full_text_of("1", 1), Some(Some("full".into())));
        assert_eq!(grid.full_state("2", "name"), Some(&FullState::Failed("retry".into())), "隐藏来源行仍保留缓存");
        grid.source.retain(|row| row.id != "2");
        grid.recompute();
        assert!(!grid.full.contains_key("2"));
        grid.drop_stale_sheet();
        assert!(grid.full.is_empty());
    }

    #[test]
    #[ignore = "manual shared row allocation benchmark"]
    fn benchmark_grid_shared_rows() {
        use std::hint::black_box;
        use std::time::Instant;
        let mut grid = SharedGrid::new();
        let columns = (0..8).map(|i| text_column(&format!("c{i}"))).collect();
        let rows = (0..10_000).map(|i| GridRow {
            id: i.to_string(), values: (0..8).map(|_| Some("x".repeat(128))).collect(),
            located: false, locator: Vec::new(), inserted: false,
        }).collect();
        grid.load_local(columns, rows, Some(10_000), None);
        let payload: usize = grid.source.iter().flat_map(|r| &r.values).flatten().map(String::len).sum();
        for trial in 1..=3 {
            let start = Instant::now();
            let legacy: Vec<GridRow> = grid.source.iter().map(|r| r.as_ref().clone()).collect();
            black_box(&legacy);
            let clone_us = start.elapsed().as_micros();
            let start = Instant::now();
            grid.recompute();
            black_box(&grid.rows);
            let shared_us = start.elapsed().as_micros();
            assert!(legacy.iter().zip(&grid.rows).all(|(left, right)| left == right.as_ref()));
            assert!(grid.rows.iter().zip(&grid.source).all(|(left, right)| Arc::ptr_eq(left, right)));
            eprintln!("shared-rows trial={trial} rows=10000 columns=8 bytes_per_cell=128 legacy_clone_us={clone_us} shared_recompute_us={shared_us} avoided_view_cell_bytes={payload}");
        }
    }

    #[test]
    fn window_selection_and_tsv_do_not_use_the_full_count() {
        let mut grid = SharedGrid::new();
        let rows = (0..100).map(|index| row(&index.to_string(), vec![Some(&index.to_string()), Some("甲")], true)).collect();
        grid.load_local(vec![text_column("id"), text_column("name")], rows, Some(1000), Some(schema()));
        grid.set_viewport(8);
        grid.scroll_to(40);
        assert_eq!(grid.rendered_len(), 8);
        assert_eq!(grid.loaded_len(), 100);
        assert_eq!(grid.full_count(), Some(1000));
        // 行数摘要写已读取的行区间和完整行数，不随滚动窗口变化，数字带千分位。
        assert_eq!(grid.range_text(), "1–100 / 1,000 行");
        assert_eq!(group_digits(1234567), "1,234,567");
        assert_eq!(group_digits(-1000), "-1,000");
        assert_eq!(group_digits(999), "999");

        // 总数未知但已知还有下一页的表数据：第 1 页写“1–100 行”而不是“100 行”，避免被误读为整表只有 100 行。
        let mut paged = SharedGrid::new();
        let page_rows = (0..100).map(|index| row(&index.to_string(), vec![Some(&index.to_string()), Some("甲")], true)).collect();
        paged.replace_fetched(vec![text_column("id"), text_column("name")], page_rows, 0, None, true, Some(schema()));
        assert_eq!(paged.range_text(), "1–100 行");
        let complete_rows = (0..42).map(|index| row(&index.to_string(), vec![Some(&index.to_string()), Some("甲")], true)).collect();
        paged.replace_fetched(vec![text_column("id"), text_column("name")], complete_rows, 0, None, false, Some(schema()));
        assert_eq!(paged.range_text(), "42 行");
        grid.select_all_loaded();
        assert_eq!(grid.selection_count(), 200);
        assert!(grid.selection_within_loaded());
        grid.select(0, 0, false);
        grid.select(1, 1, true);
        let tsv = grid.tsv();
        assert!(tsv.contains("NULL") || tsv.contains('0'));
        assert!(!tsv.lines().any(|line| line.split('\t').count() > 2));
        narrow(&mut grid, "name", "甲");
        assert_eq!(grid.scope(), RangeScope::LoadedSubset);
        grid.select_all_loaded();
        assert_eq!(grid.selection_count(), 200);
        assert_ne!(grid.selection_count() as i64, grid.full_count().unwrap());
        grid.clear_filters();
        narrow(&mut grid, "name", "没有");
        grid.select_all_loaded();
        assert_eq!(grid.selection_count(), 0);
        assert_eq!(grid.full_count(), Some(1000));
    }

    /// 导出扫描和 exchange_sheet 的范围必须一致：还没写库的新增行不在导出行里，
    /// 它上面的预览形状也就不能算进"还有多少预览要读"。
    #[test]
    fn unresolved_preview_scan_matches_the_exported_rows() {
        let envelope = format!("\u{1}t:3000:{}", "a".repeat(16));
        let mut grid = SharedGrid::new();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some(envelope.as_str())], true)],
            Some(1),
            Some(schema()),
        );
        assert!(grid.writable());
        // 新增行也带一个预览形状的值：它还没写库，导出根本不会写它。
        // 暂存会拒绝把信封写进编辑（见 preview 校验），这里直接把值放进新增行验证扫描范围。
        assert_eq!(grid.stage_insert(), Gate::Writable);
        assert!(grid.rows.iter().any(|item| item.inserted), "新增行");
        for item in grid.source.iter_mut().filter(|item| item.inserted) {
            Arc::make_mut(item).values[1] = Some(envelope.clone());
        }
        grid.recompute();
        assert_eq!(grid.unresolved_previews(), 1, "只算真正会被导出的那一格");
        let (_, _, rows, _) = grid.exchange_sheet();
        assert_eq!(rows.len(), 1, "导出行里没有未写入的新增行");
        assert!(rows[0][1].as_deref().is_some_and(|value| value.starts_with('\u{1}')));
    }

    /// 导出扫描和 exchange_sheet 的来源行一致：被本地查找/筛选隐藏的预览行也要算进未读预览，
    /// 并且能按它自己的定位读到原值——否则导出被挡，网格却没有能读到那一行的入口。
    #[test]
    fn unresolved_previews_cover_rows_hidden_by_local_search_and_filter() {
        let envelope = format!("\u{1}t:3000:{}", "a".repeat(16));
        let mut grid = SharedGrid::new();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![
                row("1", vec![Some("1"), Some(envelope.as_str())], true),
                row("2", vec![Some("2"), Some(envelope.as_str())], true),
            ],
            Some(2),
            Some(schema()),
        );
        narrow(&mut grid, "id", "1");
        assert_eq!(grid.loaded_len(), 1, "本地筛选只显示匹配行");
        assert_eq!(grid.unresolved_previews(), 2, "被隐藏的 id=2 也会被导出写出");
        assert_eq!(grid.unresolved_cells(), vec![(0, 1)], "视图里只看得到一行");
        let reads = grid.begin_unresolved_full();
        assert_eq!(reads.len(), 2, "隐藏行同样按定位发起读取");
        assert!(reads.iter().any(|read| read.row_id == "2"), "隐藏行有读取请求");
        for read in &reads {
            assert!(grid.apply_full(read, Some("正文".to_owned())), "同一目标同一代次采纳");
        }
        assert_eq!(grid.unresolved_previews(), 0);
        assert!(grid.unresolved_block().is_none(), "读到原值后不再挡导出");
        let (_, _, rows, _) = grid.exchange_sheet();
        assert_eq!(rows.len(), 2, "导出行仍包含被查找隐藏的那一行");
        assert!(rows.iter().all(|row| row[1].as_deref() == Some("正文")), "导出拿到原值而不是信封");
    }

    /// 迟到的完整值读取不能落到换了目标的同一格上：请求带着目标和快照代次回来对账。
    #[test]
    fn late_full_reads_are_discarded_after_the_target_changes() {
        let envelope = format!("\u{1}t:3000:{}", "a".repeat(16));
        let mut grid = SharedGrid::new();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some(envelope.as_str())], true)],
            Some(1),
            Some(schema()),
        );
        let read = grid.pending_read(0, 1).expect("预览格需要按定位读取");
        assert_eq!(read.target.connection_id, grid.target.connection_id);
        assert_eq!(read.token, grid.sheet_serial());

        // 换到另一张表后再按新快照载入同一行 id：旧的读取批次必须被丢弃。
        let other = GridTarget { connection_id: "other".to_owned(), table: "docs".to_owned(), ..GridTarget::default() };
        grid.switch_target(other);
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some(envelope.as_str())], true)],
            Some(1),
            Some(schema()),
        );
        assert!(!grid.apply_full(&read, Some("旧表的值".to_owned())), "过期读取不采纳");
        assert!(grid.full_text_at(0, 1).is_none(), "新表这一格没有被写入旧值");
        assert!(!grid.fail_full(&read, "旧表的失败"), "过期失败也不记到新表上");
        assert!(grid.cell_read(0, 1) != CellRead::Ready(Some("旧表的值".to_owned())));
    }

    /// 预览上限从 1 KB 变到 4 KB/64 KB：快照记住读出时的上限，旧行列仍按旧上限解释；
    /// 改上限会关掉查看面板并清空按定位读到的原值，按新上限重读后同一段文本就是原值。
    #[test]
    fn preview_limit_changes_reload_rows_and_close_the_viewer() {
        // 页查询在超过上限时发出的信封：声明 2048 字节，预览只有一段。
        let envelope = format!("\u{1}t:2048:{}", "a".repeat(64));
        let full = "a".repeat(2048);
        let mut grid = SharedGrid::new();
        let load = |grid: &mut SharedGrid, value: &str| {
            grid.load_local(
                vec![text_column("id"), text_column("note")],
                vec![row("1", vec![Some("1"), Some(value)], true)],
                Some(1),
                Some(schema()),
            );
        };
        load(&mut grid, &envelope);
        // 大字段显示开头一段加省略号（不再只写“大值 2048”）。
        let large = format!("{}…", "a".repeat(64));
        assert_eq!(grid.sheet_preview_bytes(), 1024, "快照记住读出时的上限");
        assert_eq!(grid.cell_label(0, 1), large, "默认 1 KB 上限下显示大字段");
        assert!(grid.needs_full(0, 1), "信封不是原值");
        // 打开查看面板并读到一个原值，改上限后这些派生状态都要作废。
        grid.open_value(0, 1);
        let read = grid.pending_read(0, 1).expect("预览格需要按定位读取");
        assert!(grid.apply_full(&read, Some(full.clone())));
        assert_eq!(grid.viewer_state().map(|state| state.phase), Some(CellPhase::Full));

        assert!(grid.set_preview_bytes(4 * 1024), "上限真的变了");
        assert_eq!(grid.page_request().unwrap().preview_bytes, 4096, "下一次读取用新上限");
        assert!(grid.viewer().is_none(), "改上限后查看面板关闭");
        assert!(grid.full_text_at(0, 1).is_none(), "旧原值缓存清空");
        assert!(grid.needs_full(0, 1), "旧行列仍按 1 KB 上限判断成预览");
        assert!(grid.pending_read(0, 1).is_some(), "旧信封不会被新上限重新解释");

        // 按新上限重读后，同一段文本不再是信封：查看、复制、编辑都直接用它。
        load(&mut grid, &full);
        assert_eq!(grid.sheet_preview_bytes(), 4096);
        assert!(!grid.needs_full(0, 1), "4 KB 上限下 2048 字节是原值");
        assert_eq!(grid.cell_label(0, 1), full, "4 KB 上限下同一值直接显示");

        // 64 KB 上限下协议形状但没超过上限的文本仍是原值；超过 4 KB 的在 4 KB 上限下才是信封。
        let protocol_shaped = format!("\u{1}t:3000:{}", "b".repeat(16));
        load(&mut grid, &protocol_shaped);
        assert!(!grid.needs_full(0, 1), "4 KB 上限下 3000 字节没被截断，是原值");
        grid.select(0, 1, false);
        assert_eq!(grid.copy_cell(), protocol_shaped, "协议形状的普通文本按原值复制");
        // WHERE 也按原值生成条件，而不是拿信封当字面量。
        let where_sql = grid.where_text(CopyScope::Cell);
        assert!(where_sql.contains(&protocol_shaped), "{where_sql}");
        assert!(grid.set_preview_bytes(64 * 1024));
        load(&mut grid, &protocol_shaped);
        assert_eq!(grid.sheet_preview_bytes(), 64 * 1024);
        assert!(!grid.needs_full(0, 1), "64 KB 上限下 3000 字节是原值");
        load(&mut grid, &format!("\u{1}t:70000:{}", "c".repeat(16)));
        assert!(grid.needs_full(0, 1), "64 KB 上限下 70000 字节仍是信封");
    }

    /// 编辑暂存与复制/WHERE/导出/commit 比较同一个上限：4 KB 上限下 3000 字节的协议形状文本
    /// 没被截断，是原值，能复制也能保存；真的超过上限的信封仍被挡在暂存外，不会写进数据库。
    #[test]
    fn staging_edit_compares_protocol_shaped_text_against_the_sheet_limit() {
        let shaped = format!("\u{1}t:3000:{}", "b".repeat(16));
        let mut grid = SharedGrid::new();
        grid.set_preview_bytes(4 * 1024);
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some(shaped.as_str())], true)],
            Some(1),
            Some(schema()),
        );
        assert_eq!(grid.sheet_preview_bytes(), 4096, "快照记住读出时的上限");
        assert!(!grid.needs_full(0, 1), "4 KB 上限下这段文本没被截断");
        grid.select(0, 1, false);
        assert_eq!(grid.copy_cell(), shaped, "复制拿到原值");
        // 暂存用同一个上限判断：同样形状的协议文本能保存，不会被当成预览挡下。
        // （改回一模一样的原值等于撤销，不产生修改，所以这里换一段同形状的文本。）
        let edited = format!("\u{1}t:3000:{}", "b".repeat(17));
        assert_eq!(grid.stage_text(0, 1, Some(edited.clone())), Gate::Writable, "4 KB 上限下协议形状文本可编辑");
        assert_eq!(grid.overlay_message(0, 1), "");
        // 提交请求带着读出这份行列时的上限，写回前判断与暂存一致。
        let sql = grid.open_preview().expect("暂存的修改可以预览");
        assert!(sql.iter().any(|line| line.contains(&edited)), "{sql:?}");
        let request = grid.confirm_request().expect("暂存的修改可以提交");
        assert_eq!(request.preview_bytes, 4096);
        assert_eq!(request.changes[0].sets[0].value.as_deref(), Some(edited.as_str()), "写回的是输入的文本");

        // 真的超过 4 KB 的预览信封仍不能暂存：信封不会写进数据库。
        let envelope = format!("\u{1}t:5000:{}", "c".repeat(16));
        assert_eq!(grid.stage_text(0, 1, Some(envelope)), Gate::Validation);
        assert_eq!(grid.overlay_message(0, 1), "预览内容不能写回");
        assert!(grid.open_preview().is_err(), "被挡下的信封不进提交预览");
    }

    #[test]
    fn null_empty_binary_large_and_unlocated_stay_distinct() {
        let null_cell = classify(Locale::ZhCn, Some(None), "text", false);
        let empty = classify(Locale::ZhCn, Some(Some(String::new())), "text", false);
        let binary = classify(Locale::ZhCn, Some(Some("\u{1}b:4".to_owned())), "blob", false);
        let large = classify(Locale::ZhCn, Some(Some(format!("\u{1}t:2048:{}", "甲".repeat(10)))), "text", false);
        let opened = classify(Locale::En, Some(Some(format!("\u{1}t:2048:{}", "甲".repeat(10)))), "text", true);
        assert_eq!(null_cell.kind, CellKind::Null);
        assert_eq!(empty.kind, CellKind::Empty);
        assert_ne!(null_cell.label, empty.label);
        assert_eq!(binary.kind, CellKind::Binary);
        assert!(binary.body.is_empty());
        assert_eq!(large.kind, CellKind::Large);
        assert!(opened.body.contains('甲'));
        assert_ne!(i18n::text(Locale::En, "grid.value.emptyLabel"), i18n::text(Locale::En, "grid.value.null"));
        let mut grid = SharedGrid::new();
        grid.load_local(
            vec![text_column("label"), text_column("note")],
            vec![GridRow { id: "a".into(), values: vec![Some("重复".into()), None], located: false, locator: Vec::new(), inserted: false }],
            Some(1),
            Some(schema_from_parts("sqlite", "", "notes", "table", vec![column_of("label", "text", false), column_of("note", "text", false)], Vec::new()).unwrap()),
        );
        assert!(grid.row_unlocated(0));
        // 语义变化：无法定位的行不再把输入值画成“已修改”，而是拒绝暂存并给出原因。
        assert_eq!(grid.stage_text(0, 1, Some("改".into())), Gate::Unlocated);
        assert_eq!(grid.cell_label(0, 1), "NULL");
        assert!(!grid.uncommitted(), "无法定位的编辑不应把网格标成未提交");
        assert_eq!(grid.gate_text(Gate::Unlocated), i18n::text(Locale::ZhCn, "grid.status.unlocated"));
        assert!(!grid.gate_text(Gate::Unlocated).is_empty());
        assert!(grid.confirm_request().is_err());
        // 复制仍然可用，且拿到的是数据库里的真实值。
        grid.select(0, 1, false);
        assert_eq!(grid.tsv(), "NULL");
    }

    #[test]
    fn query_sheet_opens_edits_only_after_a_current_locate() {
        let mut grid = SharedGrid::new();
        grid.target.engine = "sqlite".into();
        grid.target.connection_name = "笔记".into();
        grid.target.environment = "dev".into();
        grid.target.database = "main".into();
        let stale = grid.show_query_sheet("select * from customers", vec!["id".into(), "name".into()], vec![vec![Some("1".into()), Some("甲".into())]], false, Some(1));
        assert!(!grid.writable());
        grid.show_query_sheet("select count(*)", vec!["n".into()], vec![vec![Some("1".into())]], false, Some(1));
        assert!(!grid.finish_locate(stale, schema()) || !grid.writable());
        let current = grid.show_query_sheet("select id, name from customers", vec!["id".into(), "name".into()], vec![vec![Some("1".into()), Some("甲".into())]], false, Some(1));
        // 后台读到唯一键：行已定位，但写入仍锁着（R17）。
        assert!(!grid.finish_locate(current, schema()));
        assert!(!grid.writable());
        assert!(grid.unlockable());
        assert!(grid.rows.iter().all(|row| row.located), "外键与完整值读取靠定位，不必等解锁");
        assert_eq!(grid.stage_text(0, 1, Some("乙".into())), Gate::Readonly);
        // 点“解锁编辑”：已读到的结构直接生效。
        assert!(grid.begin_unlock(true).is_ok());
        assert!(grid.complete_unlock());
        assert!(grid.writable());
        assert!(grid.banner().contains("笔记"), "{}", grid.banner());
        assert!(grid.banner().contains("dev"), "{}", grid.banner());
        assert!(grid.banner().contains("customers"), "{}", grid.banner());
        assert!(grid.banner().contains("sqlite"), "{}", grid.banner());
        assert_eq!(grid.stage_text(0, 1, Some("乙".into())), Gate::Writable);
        let sql = grid.open_preview().unwrap();
        assert!(sql[0].contains("乙"), "{}", sql[0]);
        assert!(grid.banner().contains("customers") || grid.target.table.is_empty());
        grid.cancel_preview();
        assert!(!grid.preview_open());
        assert!(grid.confirm_request().is_err());
        assert_eq!(grid.cell_label(0, 1), "乙");
        assert_eq!(grid.stage_insert(), Gate::Readonly);
    }

    #[test]
    fn keyboard_widths_and_filters_stay_on_the_loaded_page() {
        let mut grid = SharedGrid::new();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some("甲")], true), row("2", vec![Some("2"), None], true)],
            Some(2),
            Some(schema()),
        );
        grid.move_key("right", true);
        assert!(grid.selection_count() >= 1);
        grid.set_column_width(1, 320.0);
        assert_eq!(grid.column_width(1), 320.0);
        grid.set_filter("name", "null", "");
        assert_eq!(grid.loaded_len(), 1);
        assert_eq!(grid.cell_label(0, 0), "2");
        grid.clear_filters();
        grid.set_sort("id", true);
        assert_eq!(grid.cell_label(0, 0), "2");
        grid.open_value(0, 1);
        let shown = grid.viewer().unwrap();
        assert_eq!(shown.kind, CellKind::Null);
        let blob = schema_from_parts("sqlite", "", "files", "table", vec![column_of("id", "integer", true), column_of("blob", "blob", false)], vec!["id".to_owned()]).unwrap();
        let mut bad = SharedGrid::new();
        bad.load_local(
            vec![
                text_column("id"),
                GridColumn { name: "blob".into(), type_name: "blob".into(), nullable: true, primary: false, unique: false, auto: false, width: 80.0, editable: true, ..GridColumn::default() },
            ],
            vec![row("1", vec![Some("1"), Some("abcd")], true)],
            Some(1),
            Some(blob),
        );
        assert_eq!(bad.stage_text(0, 1, Some("zz".into())), Gate::Validation);
        assert_eq!(bad.cell_label(0, 1), "zz");
        assert_eq!(bad.gate_at(0, 1), Some(Gate::Validation));
        assert!(bad.confirm_request().is_err());
    }

    /// R2：写入失败后把格子改回数据库原值，等于撤销这一格：不再留待提交、失败说明与预览一起清掉，
    /// 不会发出一条“影响 0 行”的 UPDATE。新增行不受影响。
    #[test]
    fn editing_back_to_the_original_value_drops_the_staged_change() {
        let mut grid = SharedGrid::new();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("10", vec![Some("10"), Some("甲")], true), row("11", vec![Some("11"), Some("乙")], true)],
            Some(2),
            Some(schema()),
        );
        assert_eq!(grid.stage_text(0, 1, Some("乙".into())), Gate::Writable);
        assert!(grid.uncommitted());
        assert!(grid.open_preview().is_ok());
        grid.keep_failure("Duplicate entry");
        assert!(grid.commit_error().is_some());
        // 改回原值：暂存、预览与失败说明都消失，格子显示原值。
        assert_eq!(grid.stage_text(0, 1, Some("甲".into())), Gate::Writable);
        assert!(!grid.uncommitted(), "改回原值不留待提交");
        assert!(!grid.preview_open());
        assert!(grid.commit_error().is_none());
        assert_eq!(grid.cell_label(0, 1), "甲");
        assert!(grid.open_preview().is_err() || grid.preview_sql().is_empty(), "没有要写的语句");
        // 原值是 NULL 时显式设回 NULL 同样算撤销；改成其它值仍是一条修改。
        let mut nulls = SharedGrid::new();
        nulls.load_local(vec![text_column("id"), text_column("name")], vec![row("10", vec![Some("10"), None], true)], Some(1), Some(schema()));
        assert_eq!(nulls.stage_text(0, 1, Some("丙".into())), Gate::Writable);
        assert_eq!(nulls.stage_text(0, 1, None), Gate::Writable);
        assert!(!nulls.uncommitted());
        assert_eq!(nulls.stage_text(0, 1, Some(String::new())), Gate::Writable);
        assert!(nulls.uncommitted(), "空串不是 NULL，仍是修改");
    }

    #[test]
    fn display_targets_follow_row_ids_across_sort_filter_page_and_append() {
        let mut grid = SharedGrid::new();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("10", vec![Some("10"), Some("甲")], true), row("11", vec![Some("11"), Some("乙")], true), row("12", vec![Some("12"), Some("丙")], true)],
            Some(3),
            Some(schema()),
        );
        grid.set_viewport(2);
        grid.select(1, 1, false);
        assert_eq!(grid.focused_row_id(), Some("11"));

        // 排序后焦点行号变了，但身份和查看目标不变。
        grid.set_sort("id", true);
        assert_eq!(grid.cell_label(0, 0), "12");
        assert_eq!(grid.focused_row_id(), Some("11"));
        let (display_row, column) = grid.focus_cell().expect("focus");
        assert_eq!(SharedGrid::row_id(&grid, display_row), Some("11"));
        assert_eq!(grid.cell_label(display_row, column), "乙");

        // 编辑目标由显示行号解析成行 id：降序显示第 0 行是 id 12，不是旧的焦点行。
        assert_eq!(grid.stage_text(0, 1, Some("改".into())), Gate::Writable);
        let sql = grid.open_preview().unwrap();
        assert!(sql[0].contains("id = 12"), "{sql:?}");
        assert!(!sql[0].contains("id = 11"), "{sql:?}");
        assert_eq!(grid.confirm_request().unwrap().changes[0].locator[0].value.as_deref(), Some("12"));

        // 完整值查看同样按行 id，重新排序后仍读同一行。
        grid.open_value(display_row, column);
        grid.set_sort("id", false);
        assert_eq!(grid.viewer().map(|shown| shown.label), Some("乙".to_owned()), "完整值查看应跟随行 id");

        // 筛选把焦点行排除后选择清空，而不是落到另一行。
        let mut filtered = SharedGrid::new();
        filtered.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("10", vec![Some("10"), Some("甲")], true), row("11", vec![Some("11"), Some("乙")], true)],
            Some(2),
            Some(schema()),
        );
        filtered.select(1, 1, false);
        filtered.set_filter("name", "eq", "甲");
        assert_eq!(filtered.loaded_len(), 1);
        assert!(filtered.focused_row_id().is_none());
        assert!(filtered.focus_cell().is_none());
        filtered.clear_filters();
        assert_eq!(filtered.loaded_len(), 2);
        filtered.select(1, 1, false);
        filtered.set_filter("name", "eq", "乙");
        assert_eq!(filtered.focused_row_id(), Some("11"), "筛掉其他行后焦点仍指向同一行");
        assert_eq!(filtered.focus_cell().map(|(row, _)| row), Some(0));

        // 追加读取不动选择，翻页替换窗口后暂存仍按原行 id 预览和提交。
        let mut paged = SharedGrid::new();
        paged.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("20", vec![Some("20"), Some("甲")], true), row("21", vec![Some("21"), Some("乙")], true)],
            Some(4),
            Some(schema()),
        );
        paged.set_viewport(2);
        paged.set_column_width(1, 320.0);
        paged.select(0, 1, false);
        assert_eq!(paged.stage_text(0, 1, Some("改".into())), Gate::Writable);
        let columns = vec![text_column("id"), text_column("name")];
        paged.append_page(
            vec![row("30", vec![Some("30"), Some("丙")], true), row("31", vec![Some("31"), Some("丁")], true)],
            Some(4),
            false,
        );
        assert_eq!(paged.loaded_len(), 4);
        assert_eq!(paged.focused_row_id(), Some("20"), "追加读取后选择仍指向原来那一行");
        paged.replace_fetched(
            columns,
            vec![row("40", vec![Some("40"), Some("戊")], true), row("41", vec![Some("41"), Some("己")], true)],
            2,
            Some(4),
            true,
            Some(schema()),
        );
        assert_eq!(paged.cell_label(0, 0), "40");
        assert!(paged.uncommitted(), "翻页不应丢掉上一页的暂存");
        assert_eq!(paged.column_width(1), 320.0, "列宽按列名在翻页后保留");
        let sql = paged.open_preview().unwrap();
        assert!(sql[0].contains("id = 20"), "{sql:?}");
        assert_eq!(paged.confirm_request().unwrap().changes[0].locator[0].value.as_deref(), Some("20"));
    }

    #[test]
    fn explicit_null_and_text_null_stay_apart_in_preview_and_copy() {
        let mut grid = SharedGrid::new();
        grid.target.engine = "sqlite".into();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some("NULL")], true), row("2", vec![Some("2"), None], true)],
            Some(2),
            Some(schema()),
        );
        // 字符串 "NULL" 改成数据库 NULL；数据库 NULL 改成字符串 "NULL"。
        assert_eq!(grid.stage_text(0, 1, None), Gate::Writable);
        assert_eq!(grid.stage_text(1, 1, Some("NULL".into())), Gate::Writable);
        let sql = grid.open_preview().unwrap();
        assert_eq!(sql.len(), 2);
        assert!(sql[0].contains("= NULL"), "{sql:?}");
        assert!(!sql[0].contains("'NULL'"), "{sql:?}");
        assert!(sql[1].contains("'NULL'"), "{sql:?}");
        assert!(!sql[1].contains("= NULL"), "{sql:?}");
        assert_eq!(grid.cell_label(0, 1), "NULL");
        assert_eq!(grid.show_cell(0, 1, false).kind, CellKind::Null);
        assert_eq!(grid.show_cell(1, 1, false).kind, CellKind::Text);

        // 复制时 NULL、字符串 "NULL" 和空字符串三种写法可区分。
        let mut copy = SharedGrid::new();
        copy.target.engine = "sqlite".into();
        copy.load_local(
            vec![text_column("name")],
            vec![
                GridRow { id: "a".into(), values: vec![Some("NULL".into())], located: false, locator: Vec::new(), inserted: false },
                GridRow { id: "b".into(), values: vec![None], located: false, locator: Vec::new(), inserted: false },
                GridRow { id: "c".into(), values: vec![Some(String::new())], located: false, locator: Vec::new(), inserted: false },
            ],
            Some(3),
            None,
        );
        copy.select_all_loaded();
        // split 保留末尾空字段，证明空字符串和 NULL 不会在最后一行被混同。
        assert_eq!(copy.tsv().split('\n').collect::<Vec<_>>(), vec!["\"NULL\"", "NULL", ""]);
        assert_eq!(copy.sql_values().split('\n').collect::<Vec<_>>(), vec!["'NULL'", "NULL", "''"]);
    }

    #[test]
    fn exchange_and_export_never_see_staged_rows_or_values() {
        let mut grid = SharedGrid::new();
        grid.target.connection_id = "notes".into();
        grid.target.table = "customers".into();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some("甲")], true)],
            Some(1),
            Some(schema()),
        );
        assert_eq!(grid.stage_text(0, 1, Some("改".into())), Gate::Writable);
        assert_eq!(grid.stage_insert(), Gate::Writable);
        let (table, columns, rows, _) = grid.exchange_sheet();
        assert!(table.is_some());
        assert_eq!(columns, vec!["id".to_owned(), "name".to_owned()]);
        assert_eq!(rows.len(), 1, "未提交的新增行不能进入交换或导出");
        assert_eq!(rows[0][1].as_deref(), Some("甲"), "未提交的修改不能进入交换或导出");
    }

    #[test]
    fn multi_cell_selection_copies_the_same_rectangle_after_scrolling() {
        let mut grid = SharedGrid::new();
        let rows = (0..50)
            .map(|index| row(&index.to_string(), vec![Some(&index.to_string()), Some(if index % 2 == 0 { "偶" } else { "奇" })], true))
            .collect();
        grid.load_local(vec![text_column("id"), text_column("name")], rows, Some(50), Some(schema()));
        grid.set_viewport(5);
        grid.select(2, 0, false);
        grid.move_key("down", true);
        grid.move_key("right", true);
        assert_eq!(grid.selection_count(), 4);
        let before = grid.tsv();
        assert_eq!(before.lines().count(), 2);
        assert!(before.lines().all(|line| line.split('\t').count() == 2));
        grid.scroll_to(40);
        assert_eq!(grid.tsv(), before, "虚拟滚动只改变呈现，不改变选择");
        grid.set_column_width(0, 260.0);
        grid.scroll_to(0);
        assert_eq!(grid.column_width(0), 260.0);
    }

    #[test]
    fn undo_drops_the_last_staged_change() {
        let mut grid = SharedGrid::new();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some("甲")], true), row("2", vec![Some("2"), Some("乙")], true)],
            Some(2),
            Some(schema()),
        );
        assert!(!grid.undo_last_stage());
        assert_eq!(grid.stage_text(0, 1, Some("改".into())), Gate::Writable);
        assert_eq!(grid.cell_label(0, 1), "改");
        assert!(grid.undo_last_stage());
        assert_eq!(grid.cell_label(0, 1), "甲");
        assert!(!grid.uncommitted());
        let before = grid.rendered_len();
        assert_eq!(grid.stage_insert(), Gate::Writable);
        assert_eq!(grid.rendered_len(), before + 1);
        assert!(grid.undo_last_stage());
        assert_eq!(grid.rendered_len(), before);
        assert!(!grid.uncommitted());
    }

    #[test]
    fn staged_edit_keeps_the_original_key_after_sort_or_filter() {
        let mut grid = SharedGrid::new();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some("甲")], true), row("2", vec![Some("2"), Some("乙")], true)],
            Some(2),
            Some(schema()),
        );
        assert_eq!(grid.stage_text(0, 1, Some("改".into())), Gate::Writable);
        grid.set_sort("id", true);
        assert_eq!(grid.cell_label(0, 0), "2");
        assert_eq!(grid.cell_label(1, 1), "改");
        let sql = grid.open_preview().unwrap();
        assert!(sql[0].contains("改"), "{sql:?}");
        assert!(sql[0].contains("id = 1"), "{sql:?}");
        assert!(!sql[0].contains("id = 2"), "{sql:?}");
        let request = grid.confirm_request().unwrap();
        assert_eq!(request.changes[0].locator[0].value.as_deref(), Some("1"));

        let mut filtered = SharedGrid::new();
        filtered.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some("甲")], true), row("2", vec![Some("2"), Some("乙")], true)],
            Some(2),
            Some(schema()),
        );
        assert_eq!(filtered.stage_text(0, 1, Some("改".into())), Gate::Writable);
        filtered.set_filter("name", "eq", "乙");
        assert_eq!(filtered.cell_label(0, 0), "2");
        let sql = filtered.open_preview().unwrap();
        assert!(sql[0].contains("id = 1"), "{sql:?}");
        assert!(!sql[0].contains("id = 2"), "{sql:?}");
        assert_eq!(filtered.confirm_request().unwrap().changes[0].locator[0].value.as_deref(), Some("1"));
    }

    #[test]
    fn failed_refresh_keeps_rows_conditions_selection_scroll_and_staging() {
        let mut grid = SharedGrid::new();
        grid.target.connection_id = "notes".into();
        grid.target.table = "customers".into();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some("甲")], true), row("2", vec![Some("2"), Some("乙")], true), row("3", vec![Some("3"), Some("丙")], true)],
            Some(3),
            Some(schema()),
        );
        grid.set_viewport(2);
        grid.set_column_width(1, 320.0);
        assert_eq!(grid.stage_text(0, 1, Some("改".into())), Gate::Writable);
        // 条件会重排可见行并把滚动拉回顶部，所以选择和滚动在条件之后再定。
        grid.set_filter("name", "ne", "丁");
        grid.select(1, 1, false);
        grid.scroll_to(1);
        // 同一张表的刷新/翻页失败：行列、条件、选择、滚动和暂存都保留，只多一条失败原因。
        grid.keep_after_failure("连接已断开");
        assert_eq!(grid.loaded_len(), 3);
        assert_eq!(grid.column_names(), vec!["id".to_owned(), "name".to_owned()]);
        assert_eq!(grid.column_width(1), 320.0);
        assert!(grid.uncommitted(), "失败不能丢掉暂存");
        assert_eq!(grid.focused_row_id(), Some("2"));
        assert_eq!(grid.scroll, 1);
        assert_eq!(grid.filters().len(), 1);
        assert_eq!(grid.read_failure(), Some("连接已断开"));
        assert_eq!(grid.state_text(false), "连接已断开");
        // 重试成功后失败提示消失，其他内容不动。
        grid.clear_read_failure();
        assert!(grid.read_failure().is_none());
        assert_eq!(grid.loaded_len(), 3);
        assert!(grid.uncommitted());
    }

    #[test]
    fn failed_read_after_switching_target_drops_the_old_sheet() {
        let mut grid = SharedGrid::new();
        grid.target.connection_id = "notes".into();
        grid.target.table = "customers".into();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some("甲")], true)],
            Some(1),
            Some(schema()),
        );
        let changed = grid.switch_target(GridTarget { connection_id: "notes".into(), table: "people".into(), ..Default::default() });
        assert!(changed);
        assert!(grid.stale_target(), "换表后快照属于旧表");
        grid.drop_stale_sheet();
        assert_eq!(grid.loaded_len(), 0, "旧表行不能继续展示");
        assert_eq!(grid.exchange_sheet().1.len(), 0, "旧列不能进入交换来源");
        assert!(!grid.has_more_rows());
        assert!(!grid.stale_target());
        // 同一张表再次打开不算换表，读取失败就不会丢快照。
        let mut same = SharedGrid::new();
        same.target.connection_id = "notes".into();
        same.target.table = "customers".into();
        same.load_local(vec![text_column("id")], vec![row("1", vec![Some("1")], true)], Some(1), Some(schema()));
        assert!(!same.switch_target(same.target.clone()));
        assert!(!same.stale_target());
    }

    #[test]
    fn find_scope_separates_loaded_rows_from_the_server_keyword() {
        let mut grid = SharedGrid::new();
        grid.target.connection_id = "notes".into();
        grid.target.table = "customers".into();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some("甲")], true), row("2", vec![Some("2"), Some("乙")], true)],
            Some(2),
            Some(schema()),
        );
        // 默认查找只高亮已读取行（R4）：行全部保留，不下发关键字。
        grid.set_search("乙");
        assert_eq!(grid.find_scope(), FindScope::Loaded);
        assert_eq!(grid.loaded_len(), 2);
        assert_eq!(grid.scope(), RangeScope::Fetched);
        assert_eq!(grid.find_status(), (Some(1), 1));
        assert_eq!(grid.page_request().unwrap().search, None);
        // 无命中也不改行：网格不是空的。
        grid.set_search("没有");
        assert_eq!(grid.find_status(), (None, 0));
        assert_eq!(grid.emptiness(), SheetEmptiness::Rows);
        // 筛选无命中不是表为空。
        narrow(&mut grid, "name", "没有");
        assert_eq!(grid.emptiness(), SheetEmptiness::NoMatch);
        assert_eq!(grid.state_text(false), i18n::text(Locale::ZhCn, "grid.state.noMatch"));
        grid.clear_filters();
        let mut empty = SharedGrid::new();
        empty.load_local(vec![text_column("id")], Vec::new(), Some(0), Some(schema()));
        assert_eq!(empty.emptiness(), SheetEmptiness::TableEmpty);
        assert_eq!(empty.state_text(false), i18n::text(Locale::ZhCn, "grid.state.tableEmpty"));
        // 切到整表筛选：关键字随请求下发，本地不再重复筛同一段文本。
        grid.set_search("乙");
        assert!(grid.set_find_scope(FindScope::Server).is_ok());
        assert_eq!(grid.page_request().unwrap().search.as_deref(), Some("乙"));
        assert_eq!(grid.loaded_len(), 2, "服务器范围的行已经是服务器筛过的");
        // 切回来又变成本地查找：只高亮，行全部保留。
        assert!(grid.set_find_scope(FindScope::Loaded).is_ok());
        assert_eq!(grid.page_request().unwrap().search, None);
        assert_eq!(grid.loaded_len(), 2);
        assert_eq!(grid.find_hit_cells(), vec![(1, 1)]);
        // 清除筛选把整表筛选退回已读取范围，但不清空查找文本。
        assert!(grid.set_find_scope(FindScope::Server).is_ok());
        grid.clear_filters();
        assert_eq!(grid.find_scope(), FindScope::Loaded);
        assert_eq!(grid.find_text(), "乙");
        assert_eq!(grid.page_request().unwrap().search, None);
    }

    #[test]
    fn find_highlights_matches_including_staged_values_and_navigates() {
        let mut grid = SharedGrid::new();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![
                row("1", vec![Some("1"), Some("alpha")], true),
                row("2", vec![Some("2"), Some("beta")], true),
                row("3", vec![Some("3"), Some("Alpine")], true),
                row("4", vec![Some("4"), None], true),
            ],
            Some(4),
            Some(schema()),
        );
        grid.set_viewport(2);
        grid.scroll_to(2);
        // 不区分大小写，行全部保留，滚动位置不变；当前命中从第一处开始。
        grid.set_search("alp");
        assert_eq!(grid.loaded_len(), 4);
        assert_eq!(grid.visible_bounds().0, 2, "查找不重置滚动");
        assert_eq!(grid.find_hit_cells(), vec![(0, 1), (2, 1)]);
        assert_eq!(grid.find_status(), (Some(1), 2));
        // 下一处 / 上一处首尾相接。
        assert_eq!(grid.find_step(true), Some((2, 1)));
        assert_eq!(grid.find_status(), (Some(2), 2));
        assert_eq!(grid.find_step(true), Some((0, 1)));
        assert_eq!(grid.find_step(false), Some((2, 1)));
        // 暂存的新值参与匹配，旧值不再算命中；数据没变时只比指纹不重算。
        assert_eq!(grid.stage_text(1, 1, Some("ALPS".to_owned())), Gate::Writable);
        assert_eq!(grid.stage_text(0, 1, Some("gamma".to_owned())), Gate::Writable);
        grid.sync_find();
        assert_eq!(grid.find_hit_cells(), vec![(1, 1), (2, 1)]);
        assert_eq!(grid.find_current_cell(), Some((2, 1)), "当前命中仍停在原来那一格");
        // NULL 不按 "NULL" 字样命中；数字列按显示文本命中。
        grid.set_search("null");
        assert_eq!(grid.find_status(), (None, 0));
        assert_eq!(grid.find_step(true), None);
        grid.set_search("3");
        assert_eq!(grid.find_hit_cells(), vec![(2, 0)]);
        // 隐藏列不参与查找；排序后命中跟着新的显示行。
        grid.set_search("a");
        grid.sort = Some(("id".into(), true));
        grid.recompute();
        assert_eq!(grid.find_hit_cells().first(), Some(&(1, 1)), "id=3 排到第 1 行（倒序），Alpine 命中");
        grid.set_search("");
        assert!(grid.find_hit_cells().is_empty());
        assert_eq!(grid.find_status(), (None, 0));
    }

    #[test]
    fn any_column_sorts_ascending_descending_and_back_to_none() {
        let mut grid = SharedGrid::new();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some("c")], true), row("2", vec![Some("2"), Some("a")], true), row("3", vec![Some("3"), Some("b")], true)],
            Some(3),
            Some(schema()),
        );
        let names = |grid: &SharedGrid| (0..grid.loaded_len()).map(|row| grid.cell_label(row, 1)).collect::<Vec<_>>();
        assert_eq!(grid.sort_state(), None);
        // 非首列升序 → 降序 → 取消，取消后回到原始顺序而不是停在最后一次视觉位置。
        assert_eq!(grid.toggle_sort("name"), Some(false));
        assert_eq!(names(&grid), vec!["a", "b", "c"]);
        assert_eq!(grid.toggle_sort("name"), Some(true));
        assert_eq!(names(&grid), vec!["c", "b", "a"]);
        assert_eq!(grid.toggle_sort("name"), None);
        assert_eq!(grid.sort_state(), None);
        assert_eq!(names(&grid), vec!["c", "a", "b"]);
        // 不存在的列不能排。
        assert_eq!(grid.toggle_sort("missing"), None);
        // 请求里的排序列与方向跟着当前列走。
        grid.set_sort("id", true);
        let request = grid.page_request().unwrap();
        assert_eq!(request.sort.map(|sort| (sort.column, sort.direction)), Some(("id".to_owned(), "desc".to_owned())));
        grid.clear_sort();
        assert!(grid.page_request().unwrap().sort.is_none());
    }

    #[test]
    fn filters_cover_range_set_null_and_keep_invalid_input_out_of_the_query() {
        let mut grid = SharedGrid::new();
        grid.target.connection_id = "notes".into();
        grid.target.table = "customers".into();
        grid.load_local(
            vec![int_column("id"), text_column("name")],
            vec![
                row("1", vec![Some("1"), Some("甲")], true),
                row("2", vec![Some("2"), None], true),
                row("3", vec![Some("3"), Some("丙")], true),
                row("4", vec![Some("4"), Some("")], true),
            ],
            Some(4),
            Some(schema()),
        );
        // 数字列给范围，文本列给包含与空串。
        assert!(grid.filter_ops_for("id").contains(&"between"));
        assert!(!grid.filter_ops_for("id").contains(&"contains"));
        assert!(grid.filter_ops_for("name").contains(&"contains"));
        assert!(grid.filter_ops_for("name").contains(&"empty"));
        // 范围。
        grid.set_filter_full("id", "between", "2", "3", "");
        assert_eq!(grid.loaded_len(), 2);
        let request = grid.page_request().unwrap();
        assert_eq!(request.filters[0].op, "between");
        assert_eq!(request.filters[0].value.as_deref(), Some("2"));
        assert_eq!(request.filters[0].second.as_deref(), Some("3"));
        // 集合。
        grid.set_filter_full("id", "in", "", "", "1, 4");
        assert_eq!(grid.loaded_len(), 2);
        let request = grid.page_request().unwrap();
        assert_eq!(request.filters[0].values, vec!["1".to_owned(), "4".to_owned()]);
        // NULL 与非空。
        grid.clear_filters();
        grid.set_filter("name", "null", "");
        assert_eq!(grid.loaded_len(), 1);
        grid.set_filter("name", "notnull", "");
        assert_eq!(grid.loaded_len(), 3);
        grid.set_filter("name", "empty", "");
        assert_eq!(grid.loaded_len(), 1);
        // 不完整的条件（R3）：不进请求，也不改已有结果。
        grid.clear_filters();
        grid.set_filter_full("id", "between", "2", "", "");
        assert_eq!(grid.loaded_len(), 4, "缺上界的条件不能让表变空");
        assert!(grid.page_request().unwrap().filters.is_empty());
        grid.set_filter_full("id", "in", "", "", " , ");
        assert!(grid.page_request().unwrap().filters.is_empty());
        grid.set_filter_full("id", "gt", "  ", "", "");
        assert!(grid.page_request().unwrap().filters.is_empty());
        assert_eq!(grid.loaded_len(), 4);
        // 还在编辑的草稿同样不发查询。
        grid.clear_filters();
        let index = grid.add_filter("name");
        assert!(grid.update_filter_text(index, true, "甲"));
        assert_eq!(grid.loaded_len(), 4, "未应用的草稿不改变可见行");
        assert!(grid.page_request().unwrap().filters.is_empty());
        assert!(grid.apply_filters(false).is_ok());
        assert_eq!(grid.loaded_len(), 1);
        // 清空值后条件不完整：应用时被跳过并说明，条件草稿还在，可以改好再应用。
        assert!(grid.update_filter_text(index, true, ""));
        assert!(grid.unapplied_filters(), "已应用的条件被清空：应用后结果会变");
        assert_eq!(grid.loaded_len(), 1, "应用前结果不变");
        assert!(grid.apply_filters(false).is_ok());
        assert_eq!(grid.filter_error(), None);
        assert_eq!(grid.filter_hint(), Some(i18n::fill(&i18n::text(Locale::ZhCn, "grid.filter.incompleteIgnored"), &[("count", "1")]).as_str()));
        assert_eq!(grid.loaded_len(), 4);
        assert_eq!(grid.filters().len(), 1, "草稿保留");
        // 非法条件（未知运算符）仍被拒绝：不发查询，保留原因和上一次结果。
        assert!(grid.update_filter(index, "bogus", "甲", "", ""));
        let reason = i18n::text(Locale::ZhCn, "grid.filter.unknownOp");
        assert_eq!(grid.apply_filters(false).unwrap_err(), reason);
        assert_eq!(grid.filter_error(), Some(reason.as_str()));
        assert!(grid.unapplied_filters());
        assert_eq!(grid.loaded_len(), 4);
        // 单删与全清。
        assert!(grid.remove_filter(index));
        assert!(grid.filters().is_empty());
        assert_eq!(grid.loaded_len(), 4);
        grid.set_filter("name", "eq", "甲");
        grid.clear_filters();
        assert!(grid.filters().is_empty());
        assert_eq!(grid.loaded_len(), 4);
    }

    /// R3：添加条件总是追加；同一列可以有多条；"未应用"按规范化后的条件与已应用的比较；
    /// 不完整的条件不参与查询，也不算未应用。
    #[test]
    fn add_filter_appends_and_unapplied_compares_normalized_conditions() {
        let mut grid = SharedGrid::new();
        grid.target.connection_id = "notes".into();
        grid.target.table = "customers".into();
        grid.load_local(
            vec![int_column("id"), text_column("name")],
            vec![
                row("1", vec![Some("1"), Some("甲")], true),
                row("2", vec![Some("2"), None], true),
                row("3", vec![Some("3"), Some("丙")], true),
                row("4", vec![Some("4"), Some("")], true),
            ],
            Some(4),
            Some(schema()),
        );
        // 应用一条 id > 1。
        let first = grid.add_filter("id");
        assert!(grid.set_filter_op(first, "gt"));
        assert!(grid.update_filter_text(first, true, "1"));
        assert!(grid.unapplied_filters());
        grid.apply_filters(false).unwrap();
        assert_eq!(grid.loaded_len(), 3);
        assert!(!grid.unapplied_filters());
        // 追加：第二条空条件，不是去编辑已有的那条；结果行数不变，不算未应用。
        let second = grid.add_filter("id");
        assert_eq!(second, 1, "总是新增一条");
        assert_eq!(grid.filters().len(), 2);
        assert_eq!(grid.filters()[0].value, "1", "已有条件不受影响");
        assert!(grid.filters()[1].value.is_empty());
        assert_eq!(grid.loaded_len(), 3, "空条件不改变结果");
        assert!(!grid.unapplied_filters(), "不完整的条件不算未应用");
        assert!(!grid.filter_draft_unapplied(second));
        assert_eq!(grid.incomplete_filters(), 1);
        // 同一列的第二条条件：id < 4，两条一起生效。
        assert!(grid.set_filter_op(second, "lt"));
        assert!(grid.update_filter_text(second, true, "4"));
        assert!(grid.unapplied_filters());
        assert!(grid.filter_draft_unapplied(second) && !grid.filter_draft_unapplied(first));
        grid.apply_filters(false).unwrap();
        assert_eq!(grid.loaded_len(), 2, "id > 1 且 id < 4");
        let request = grid.page_request().unwrap();
        assert_eq!(request.filters.len(), 2);
        assert!(request.filters.iter().all(|arg| arg.column == "id"));
        // 再给同一列加一条，同样是新增。
        assert_eq!(grid.add_filter("id"), 2);
        assert_eq!(grid.filters().len(), 3);
        assert_eq!(grid.page_request().unwrap().filters.len(), 2, "空条件不进请求");
        // 改了又改回原值：规范化后与已应用的相同，不算未应用。
        assert!(grid.update_filter_text(first, true, "2"));
        assert!(grid.unapplied_filters());
        assert!(grid.update_filter_text(first, true, "1"));
        assert!(!grid.unapplied_filters(), "改回原值就不是未应用");
        // 与运算符无关的残留输入不影响比较；集合按逗号或换行规范化。
        assert!(grid.update_filter(first, "gt", "1", "残留", ""));
        assert!(!grid.unapplied_filters(), "between 以外的上界不参与比较");
        assert!(grid.update_filter(first, "in", "", "", "2, 3"));
        grid.apply_filters(false).unwrap();
        assert!(grid.update_filter(first, "in", "", "", " 2 ,\n3 "));
        assert!(!grid.unapplied_filters(), "集合写法不同但内容相同");
        // 删掉空条件不改变已应用的条件。
        assert!(grid.remove_filter(2));
        assert!(!grid.unapplied_filters());
        assert_eq!(grid.page_request().unwrap().filters.len(), 2);
        // 把一条清空成不完整：不算未应用；应用后它不参与查询。
        assert!(grid.update_filter_text(second, true, ""));
        assert!(grid.unapplied_filters(), "已应用的条件变得不完整，应用后结果会变");
        grid.apply_filters(false).unwrap();
        assert_eq!(grid.page_request().unwrap().filters.len(), 1);
        assert!(!grid.unapplied_filters());
        assert_eq!(grid.loaded_len(), 2, "只剩 id in (2, 3)");
    }

    fn four_customers() -> SharedGrid {
        let mut grid = SharedGrid::new();
        grid.target.connection_id = "notes".into();
        grid.target.table = "customers".into();
        grid.load_local(
            vec![int_column("id"), text_column("name")],
            vec![
                row("1", vec![Some("1"), Some("甲")], true),
                row("2", vec![Some("2"), None], true),
                row("3", vec![Some("3"), Some("丙")], true),
                row("4", vec![Some("4"), Some("")], true),
            ],
            Some(4),
            Some(schema()),
        );
        grid
    }

    /// 快速筛选替换的不是最后一条条件时，已应用条件的顺序不能让"未应用"误报。
    #[test]
    fn quick_filter_on_earlier_condition_keeps_everything_applied() {
        let mut grid = four_customers();
        let first = grid.add_filter("id");
        assert!(grid.update_filter(first, "gt", "1", "", ""));
        let second = grid.add_filter("name");
        assert!(grid.set_filter_op(second, "notnull"));
        grid.apply_filters(false).unwrap();
        assert!(!grid.unapplied_filters());
        grid.set_filter("id", "eq", "3");
        assert!(!grid.unapplied_filters(), "全部条件都已生效");
        assert!(!grid.filter_draft_unapplied(first) && !grid.filter_draft_unapplied(second));
        assert_eq!(grid.filters().len(), 2);
        let request = grid.page_request().unwrap();
        assert_eq!(request.filters.len(), 2);
        assert_eq!(request.filters[0].column, "id", "已应用条件按草稿顺序");
        assert_eq!(request.filters[0].value.as_deref(), Some("3"));
        assert_eq!(grid.loaded_len(), 1);
        // 顺序不同但内容相同的条件不算未应用。
        let a = FilterDraft { column: "id".into(), op: "gt".into(), ..FilterDraft::default() };
        let b = FilterDraft { column: "name".into(), op: "notnull".into(), ..FilterDraft::default() };
        assert!(SharedGrid::same_conditions(&[a.clone(), b.clone()], &[b.clone(), a.clone()]));
        assert!(!SharedGrid::same_conditions(&[a.clone(), a.clone()], &[a.clone(), b]));
    }

    /// 被替换的草稿改过而没应用时，它原来生效的条件不能藏在请求里：可见条件与结果一致。
    #[test]
    fn quick_filter_replaces_hidden_applied_condition_of_edited_draft() {
        let mut grid = four_customers();
        let index = grid.add_filter("id");
        assert!(grid.update_filter(index, "gt", "3", "", ""));
        grid.apply_filters(false).unwrap();
        assert_eq!(grid.loaded_len(), 1);
        // 改成 0 但不应用：已应用的 id > 3 暂时没有草稿显示它。
        assert!(grid.update_filter_text(index, true, "0"));
        assert!(grid.unapplied_filters());
        grid.set_filter("id", "eq", "2");
        assert_eq!(grid.filters().len(), 1);
        assert_eq!(grid.filters()[0].value, "2");
        let request = grid.page_request().unwrap();
        assert_eq!(request.filters.len(), 1, "旧的 id > 3 不再藏在请求里");
        assert_eq!(request.filters[0].op, "eq");
        assert_eq!(grid.loaded_len(), 1);
        assert!(!grid.unapplied_filters());
        // 其他列改过而没应用的草稿：快速筛选之后它仍标为未应用，结果只含可见、已应用的条件。
        let name = grid.add_filter("name");
        assert!(grid.set_filter_op(name, "notnull"));
        grid.apply_filters(false).unwrap();
        assert!(grid.set_filter_op(name, "null"));
        grid.set_filter("id", "gt", "1");
        assert!(grid.filter_draft_unapplied(name), "没应用的改动仍然可见");
        assert!(!grid.filter_draft_unapplied(0));
        let request = grid.page_request().unwrap();
        assert_eq!(request.filters.len(), 1, "只剩可见且已应用的 id > 1");
        assert_eq!(grid.loaded_len(), 3);
    }

    /// 删除一条没应用的重复条件，不会误删另一条相同条件的生效份。
    #[test]
    fn removing_unapplied_duplicate_keeps_the_applied_one() {
        let mut grid = four_customers();
        let first = grid.add_filter("id");
        assert!(grid.update_filter(first, "gt", "1", "", ""));
        grid.apply_filters(false).unwrap();
        let second = grid.add_filter("id");
        assert!(grid.update_filter(second, "gt", "1", "", ""));
        assert!(grid.filter_draft_unapplied(second) && !grid.filter_draft_unapplied(first));
        assert!(grid.remove_filter(second));
        assert!(!grid.unapplied_filters());
        assert_eq!(grid.page_request().unwrap().filters.len(), 1);
        assert_eq!(grid.loaded_len(), 3);
    }

    /// 可视化应用还在等读取时做快速筛选：等着落地的条件并入已应用，不会被之后的提交覆盖。
    #[test]
    fn quick_filter_during_pending_apply_is_not_overwritten() {
        let mut grid = four_customers();
        let index = grid.add_filter("id");
        assert!(grid.update_filter(index, "gt", "1", "", ""));
        grid.apply_filters(true).unwrap();
        assert!(grid.has_pending_filter());
        grid.set_filter("name", "notnull", "");
        assert!(!grid.has_pending_filter(), "pending 已并入");
        grid.commit_applied_filter();
        let request = grid.page_request().unwrap();
        assert_eq!(request.filters.len(), 2, "id > 1 与 name 非空都在");
        assert!(!grid.unapplied_filters());
        assert_eq!(grid.loaded_len(), 2);
        // 直接表达式还在等读取时做快速筛选：可视化条件取代它，请求不再带表达式。
        grid.target_live = true;
        assert!(grid.switch_filter_mode(FilterMode::Sql).is_ok());
        grid.set_filter_sql("\"id\" = 4");
        assert!(grid.apply_filters(true).is_ok());
        grid.set_filter("id", "eq", "2");
        assert!(!grid.has_pending_filter());
        let request = grid.page_request().unwrap();
        assert!(request.filter_expression.is_none());
        assert_eq!(request.filters.len(), 2);
    }

    #[test]
    fn append_skips_rows_already_read_and_query_results_never_replay() {
        let mut grid = SharedGrid::new();
        grid.target.connection_id = "notes".into();
        grid.target.table = "customers".into();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some("甲")], true), row("2", vec![Some("2"), Some("乙")], true)],
            Some(4),
            Some(schema()),
        );
        assert_eq!(grid.continuation(false), Continuation::More);
        let added = grid.append_page(vec![row("2", vec![Some("2"), Some("乙")], true), row("3", vec![Some("3"), Some("丙")], true)], Some(4), true);
        assert_eq!(added, 1, "已读过的稳定行不再追加第二份");
        assert_eq!(grid.loaded_len(), 3);
        assert_eq!(grid.continuation(true), Continuation::Loading);
        assert_eq!(grid.continuation(false), Continuation::More);
        grid.append_page(vec![row("4", vec![Some("4"), Some("丁")], true)], Some(4), false);
        assert_eq!(grid.continuation(false), Continuation::Complete);
        // 查询结果不在这里延续：网格从不重新执行语句。
        let mut query = SharedGrid::new();
        query.target.engine = "sqlite".into();
        query.show_query_sheet("select id from customers", vec!["id".into()], vec![vec![Some("1".into())]], false, Some(1));
        assert_eq!(query.continuation(false), Continuation::Complete);
        assert_eq!(query.append_page(vec![row("q9", vec![Some("9")], false)], None, true), 0);
        assert_eq!(query.loaded_len(), 1);
    }

    #[test]
    fn insert_stays_bound_to_its_own_row_when_filter_hides_it() {
        let mut grid = SharedGrid::new();
        grid.target.connection_id = "notes".into();
        grid.target.table = "customers".into();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some("甲")], true), row("2", vec![Some("2"), Some("乙")], true)],
            Some(2),
            Some(schema()),
        );
        grid.set_filter("name", "eq", "甲");
        assert_eq!(grid.loaded_len(), 1, "筛选后只剩一行可见");
        assert_eq!(grid.stage_insert(), Gate::Writable);
        assert_eq!(grid.loaded_len(), 1, "新增行被筛选隐藏，不能顶替可见行");

        let sql = grid.open_preview().expect("新增行应能预览");
        assert!(sql[0].to_uppercase().starts_with("INSERT"), "{sql:?}");
        assert!(!sql[0].contains("甲") && !sql[0].contains("乙"), "不得复制可见行作为新增内容：{sql:?}");
    }

    #[test]
    fn rejected_insert_keeps_the_typed_value_without_writing_it() {
        let blob = schema_from_parts("sqlite", "", "files", "table", vec![column_of("id", "integer", true), column_of("payload", "blob", false)], vec!["id".to_owned()]).unwrap();
        let mut grid = SharedGrid::new();
        grid.load_local(
            vec![
                text_column("id"),
                GridColumn { name: "payload".into(), type_name: "blob".into(), nullable: true, primary: false, unique: false, auto: false, width: 80.0, editable: true, ..GridColumn::default() },
            ],
            vec![row("1", vec![Some("1"), Some("abcd")], true)],
            Some(1),
            Some(blob),
        );
        assert_eq!(grid.stage_insert(), Gate::Writable);
        let inserted = grid.loaded_len() - 1;
        assert_eq!(grid.stage_text(inserted, 1, Some("zz".into())), Gate::Validation);
        assert_eq!(grid.cell_label(inserted, 1), "zz");
        assert_eq!(grid.gate_at(inserted, 1), Some(Gate::Validation));
        assert!(grid.rejected_visible());
        assert!(!grid.overlay_message(inserted, 1).is_empty());
        if let Ok(sql) = grid.open_preview() { assert!(sql.iter().all(|item| !item.contains("zz")), "{sql:?}") }
        if let Ok(request) = grid.confirm_request() {
            assert!(request.changes.iter().all(|change| {
                change.sets.iter().all(|item| item.value.as_deref() != Some("zz")) && change.values.iter().all(|item| item.value.as_deref() != Some("zz"))
            }));
        }
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rillsql-grid-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn names(path: &std::path::Path) -> Vec<(i64, String)> {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(path).read_only(true))
            .await
            .unwrap();
        let rows: Vec<(i64, String)> = sqlx::query_as("SELECT id, name FROM customers ORDER BY id").fetch_all(&pool).await.unwrap();
        pool.close().await;
        rows
    }

    #[tokio::test]
    async fn sqlite_preview_confirm_writes_and_cancel_or_reject_does_not() {
        let dir = temp_dir("write");
        let database = dir.join("notes.sqlite");
        let setup = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
            .await
            .unwrap();
        sqlx::query("CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT)").execute(&setup).await.unwrap();
        sqlx::query("INSERT INTO customers (id, name) VALUES (1, '甲')").execute(&setup).await.unwrap();
        sqlx::query("CREATE TABLE people (id INTEGER PRIMARY KEY, email TEXT UNIQUE)").execute(&setup).await.unwrap();
        sqlx::query("INSERT INTO people (id, email) VALUES (1, 'a@x'), (2, 'b@x')").execute(&setup).await.unwrap();
        sqlx::query("CREATE TABLE loose (label TEXT)").execute(&setup).await.unwrap();
        sqlx::query("INSERT INTO loose (label) VALUES ('原')").execute(&setup).await.unwrap();
        setup.close().await;
        let before = std::fs::read(&database).unwrap();
        let service = std::sync::Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")));
        service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();

        let table = crate::grid::commands::TableRef {
            connection_id: "notes".into(),
            database: "main".into(),
            schema: String::new(),
            table: "customers".into(),
            engine: "sqlite".into(),
            include_foreign_keys: false,
        };
        let schema = schema_from_dto(&crate::application::grid::describe(&service, &table).await.unwrap()).unwrap();
        let page = crate::application::grid::page(
            &service,
            &crate::grid::commands::PageRequest { table, filters: Vec::new(), sort: None, offset: 0, limit: 24, preview_bytes: 1024, search: None, filter_expression: None },
        )
        .await
        .unwrap();
        let mut grid = SharedGrid::new();
        grid.target = GridTarget {
            connection_id: "notes".into(),
            connection_name: "笔记".into(),
            database: "main".into(),
            schema: String::new(),
            table: "customers".into(),
            engine: "sqlite".into(),
            environment: "dev".into(),
        };
        let columns = columns_from_schema(&schema, true);
        grid.replace_fetched(columns, rows_from_page(&columns_from_schema(&schema, true), &page), 0, Some(1), false, Some(schema));
        assert!(grid.writable());
        assert!(grid.banner().contains("笔记") && grid.banner().contains("dev") && grid.banner().contains("customers") && grid.banner().contains("sqlite"));
        assert_eq!(grid.stage_text(0, 1, Some("乙".into())), Gate::Writable);
        let sql = grid.open_preview().unwrap();
        assert!(sql.iter().any(|item| item.contains("乙")), "{sql:?}");
        grid.cancel_preview();
        assert!(grid.confirm_request().is_err());
        assert_eq!(names(&database).await, vec![(1, "甲".into())]);
        let request = {
            grid.open_preview().unwrap();
            grid.confirm_request().unwrap()
        };
        let refused = match crate::application::grid::commit(&service, &request, false).await {
            Err(message) => message,
            Ok(_) => panic!("未确认的提交应当被拒绝"),
        };
        assert!(refused.contains("确认"), "{refused}");
        assert_eq!(names(&database).await, vec![(1, "甲".into())]);
        assert!(grid.uncommitted());
        assert_eq!(grid.cell_label(0, 1), "乙");
        let committed = crate::application::grid::commit(&service, &request, true).await.unwrap();
        assert!(committed.failed.is_none(), "{}", committed.failed.as_ref().map(|item| item.message.clone()).unwrap_or_default());
        grid.apply_commit(&committed);
        assert!(!grid.uncommitted());
        // 提交成功后显示的是新值，而不是暂存移除后回退到旧值。
        assert_eq!(grid.cell_label(0, 1), "乙");
        assert_eq!(names(&database).await, vec![(1, "乙".into())]);

        let mut query = SharedGrid::new();
        query.target.engine = "sqlite".into();
        query.target.connection_id = "notes".into();
        query.show_query_sheet("select * from customers join people", vec!["name".into()], vec![vec![Some("乙".into())]], false, Some(1));
        // 语义变化：只读结果的写尝试被拒绝并说明原因，格子继续显示数据库里的原值。
        assert_eq!(query.stage_text(0, 0, Some("改".into())), Gate::Readonly);
        assert_eq!(query.cell_label(0, 0), "乙");
        assert!(!query.uncommitted());
        assert_eq!(query.gate_text(Gate::Readonly), i18n::text(Locale::ZhCn, "grid.readonly.join"));
        assert!(query.confirm_request().is_err());
        // 只读时仍可选择、复制和查看完整值。
        query.select(0, 0, false);
        assert_eq!(query.tsv(), "乙");
        query.open_value(0, 0);
        assert_eq!(query.viewer().map(|shown| shown.label), Some("乙".to_owned()));
        assert_eq!(names(&database).await, vec![(1, "乙".into())]);

        let loose_ref = crate::grid::commands::TableRef {
            connection_id: "notes".into(),
            database: "main".into(),
            schema: String::new(),
            table: "loose".into(),
            engine: "sqlite".into(),
            include_foreign_keys: false,
        };
        let loose_schema = schema_from_dto(&crate::application::grid::describe(&service, &loose_ref).await.unwrap()).unwrap();
        let loose_page = crate::application::grid::page(
            &service,
            &crate::grid::commands::PageRequest { table: loose_ref, filters: Vec::new(), sort: None, offset: 0, limit: 10, preview_bytes: 1024, search: None, filter_expression: None },
        )
        .await
        .unwrap();
        let mut loose = SharedGrid::new();
        loose.target.engine = "sqlite".into();
        loose.target.table = "loose".into();
        loose.replace_fetched(columns_from_schema(&loose_schema, true), rows_from_page(&columns_from_schema(&loose_schema, true), &loose_page), 0, Some(1), false, Some(loose_schema));
        assert_eq!(loose.stage_text(0, 0, Some("改".into())), Gate::Unlocated);
        assert_eq!(loose.cell_label(0, 0), "原");
        assert!(!loose.uncommitted());
        assert_eq!(loose.gate_text(Gate::Unlocated), i18n::text(Locale::ZhCn, "grid.status.unlocated"));
        assert!(loose.confirm_request().is_err());

        let people = crate::grid::commands::TableRef {
            connection_id: "notes".into(),
            database: "main".into(),
            schema: String::new(),
            table: "people".into(),
            engine: "sqlite".into(),
            include_foreign_keys: false,
        };
        let people_schema = schema_from_dto(&crate::application::grid::describe(&service, &people).await.unwrap()).unwrap();
        let people_page = crate::application::grid::page(
            &service,
            &crate::grid::commands::PageRequest {
                table: crate::grid::commands::TableRef {
                    connection_id: "notes".into(),
                    database: "main".into(),
                    schema: String::new(),
                    table: "people".into(),
                    engine: "sqlite".into(),
                    include_foreign_keys: false,
                },
                filters: Vec::new(),
                sort: None,
                offset: 0,
                limit: 10,
                preview_bytes: 1024,
                search: None,
                filter_expression: None,
            },
        )
        .await
        .unwrap();
        let mut clash = SharedGrid::new();
        clash.target = GridTarget {
            connection_id: "notes".into(),
            connection_name: "笔记".into(),
            database: "main".into(),
            table: "people".into(),
            engine: "sqlite".into(),
            environment: "dev".into(),
            ..GridTarget::default()
        };
        clash.replace_fetched(
            columns_from_schema(&people_schema, true),
            rows_from_page(&columns_from_schema(&people_schema, true), &people_page),
            0,
            Some(2),
            false,
            Some(people_schema),
        );
        let email_row = clash.rows.iter().position(|row| row.values.get(1).and_then(|value| value.as_deref()) == Some("b@x")).unwrap();
        assert_eq!(clash.stage_text(email_row, 1, Some("a@x".into())), Gate::Writable);
        clash.open_preview().unwrap();
        let clash_request = clash.confirm_request().unwrap();
        let report = crate::application::grid::commit(&service, &clash_request, true).await.unwrap();
        assert!(report.failed.is_some(), "唯一约束应当失败并留下暂存");
        clash.apply_commit(&report);
        assert_eq!(clash.gate_at(email_row, 1), Some(Gate::Execution));
        assert_eq!(clash.cell_label(email_row, 1), "a@x");
        assert!(clash.rejected_visible());
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).read_only(true))
            .await
            .unwrap();
        let email: String = sqlx::query_scalar("SELECT email FROM people WHERE id = 2").fetch_one(&pool).await.unwrap();
        pool.close().await;
        assert_eq!(email, "b@x");
        let _ = before;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sqlite_writes_database_null_and_the_text_null_separately() {
        let dir = temp_dir("marks");
        let database = dir.join("marks.sqlite");
        let setup = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
            .await
            .unwrap();
        sqlx::query("CREATE TABLE marks (id INTEGER PRIMARY KEY, note TEXT)").execute(&setup).await.unwrap();
        sqlx::query("INSERT INTO marks (id, note) VALUES (1, 'NULL'), (2, NULL)").execute(&setup).await.unwrap();
        setup.close().await;
        let service = std::sync::Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")));
        service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
        let table = crate::grid::commands::TableRef {
            connection_id: "notes".into(),
            database: "main".into(),
            schema: String::new(),
            table: "marks".into(),
            engine: "sqlite".into(),
            include_foreign_keys: false,
        };
        let schema = schema_from_dto(&crate::application::grid::describe(&service, &table).await.unwrap()).unwrap();
        let page = crate::application::grid::page(
            &service,
            &crate::grid::commands::PageRequest { table, filters: Vec::new(), sort: None, offset: 0, limit: 10, preview_bytes: 1024, search: None, filter_expression: None },
        )
        .await
        .unwrap();
        let columns = columns_from_schema(&schema, true);
        let mut grid = SharedGrid::new();
        grid.target = GridTarget {
            connection_id: "notes".into(),
            connection_name: "笔记".into(),
            database: "main".into(),
            schema: String::new(),
            table: "marks".into(),
            engine: "sqlite".into(),
            environment: "dev".into(),
        };
        grid.load_local(columns_from_schema(&schema, true), rows_from_page(&columns, &page), Some(2), Some(schema));
        let first = grid.rows.iter().position(|row| row.values.first().and_then(|value| value.as_deref()) == Some("1")).expect("row 1");
        let second = grid.rows.iter().position(|row| row.values.first().and_then(|value| value.as_deref()) == Some("2")).expect("row 2");
        // 字符串 "NULL" 显式改成数据库 NULL；数据库 NULL 改成同样的字符串 "NULL"。
        assert_eq!(grid.stage_text(first, 1, None), Gate::Writable);
        assert_eq!(grid.stage_text(second, 1, Some("NULL".into())), Gate::Writable);
        let sql = grid.open_preview().unwrap();
        assert!(sql.iter().any(|item| item.contains("= NULL") && !item.contains("'NULL'")), "{sql:?}");
        assert!(sql.iter().any(|item| item.contains("= 'NULL'")), "{sql:?}");
        let report = crate::application::grid::commit(&service, &grid.confirm_request().unwrap(), true).await.unwrap();
        assert!(report.failed.is_none(), "{}", report.failed.as_ref().map(|item| item.message.clone()).unwrap_or_default());
        grid.apply_commit(&report);
        assert_eq!(grid.show_cell(first, 1, false).kind, CellKind::Null);
        assert_eq!(grid.show_cell(second, 1, false).kind, CellKind::Text);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).read_only(true))
            .await
            .unwrap();
        let first_is_null: i64 = sqlx::query_scalar("SELECT note IS NULL FROM marks WHERE id = 1").fetch_one(&pool).await.unwrap();
        let second_value: Option<String> = sqlx::query_scalar("SELECT note FROM marks WHERE id = 2").fetch_one(&pool).await.unwrap();
        pool.close().await;
        assert_eq!(first_is_null, 1, "第一行应写入数据库 NULL");
        assert_eq!(second_value.as_deref(), Some("NULL"), "第二行应写入字符串 NULL");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sqlite_pages_keep_null_empty_binary_large_insert_and_delete_apart() {
        let dir = temp_dir("kinds");
        let database = dir.join("kinds.sqlite");
        let setup = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
            .await
            .unwrap();
        sqlx::query("CREATE TABLE bag (id INTEGER PRIMARY KEY, note TEXT, blob BLOB)").execute(&setup).await.unwrap();
        let long = "甲".repeat(3000);
        sqlx::query("INSERT INTO bag (id, note, blob) VALUES (1, NULL, NULL), (2, '', x'abcd')").execute(&setup).await.unwrap();
        sqlx::query("INSERT INTO bag (id, note, blob) VALUES (3, ?, NULL)").bind(&long).execute(&setup).await.unwrap();
        setup.close().await;
        let service = std::sync::Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")));
        service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
        let table = crate::grid::commands::TableRef {
            connection_id: "notes".into(),
            database: "main".into(),
            schema: String::new(),
            table: "bag".into(),
            engine: "sqlite".into(),
            include_foreign_keys: false,
        };
        let schema = schema_from_dto(&crate::application::grid::describe(&service, &table).await.unwrap()).unwrap();
        let page = crate::application::grid::page(
            &service,
            &crate::grid::commands::PageRequest { table, filters: Vec::new(), sort: None, offset: 0, limit: 10, preview_bytes: 1024, search: None, filter_expression: None },
        )
        .await
        .unwrap();
        let columns = columns_from_schema(&schema, true);
        let rows = rows_from_page(&columns, &page);
        let mut grid = SharedGrid::new();
        grid.target = GridTarget {
            connection_id: "notes".into(),
            connection_name: "笔记".into(),
            database: "main".into(),
            schema: String::new(),
            table: "bag".into(),
            engine: "sqlite".into(),
            environment: "dev".into(),
        };
        grid.load_local(columns, rows, Some(3), Some(schema));
        let null_note = grid.show_cell(0, 1, false);
        let empty_note = grid.show_cell(1, 1, false);
        let binary = grid.show_cell(1, 2, true);
        let large = grid.show_cell(2, 1, false);
        assert_eq!(null_note.kind, CellKind::Null, "{}", null_note.label);
        assert_eq!(empty_note.kind, CellKind::Empty, "{}", empty_note.label);
        assert_ne!(null_note.label, empty_note.label);
        assert_eq!(binary.kind, CellKind::Binary, "{}", binary.label);
        assert!(matches!(large.kind, CellKind::Large), "{:?}", large);
        assert_eq!(grid.stage_insert(), Gate::Writable);
        let inserted = grid.rows.len() - 1;
        assert_eq!(grid.stage_text(inserted, 1, Some("新".into())), Gate::Writable);
        let insert_sql = grid.open_preview().unwrap();
        assert!(insert_sql.iter().any(|item| item.to_ascii_uppercase().contains("INSERT")), "{insert_sql:?}");
        let added = crate::application::grid::commit(&service, &grid.confirm_request().unwrap(), true).await.unwrap();
        assert!(added.failed.is_none(), "{}", added.failed.as_ref().map(|item| item.message.clone()).unwrap_or_default());
        grid.apply_commit(&added);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).read_only(true))
            .await
            .unwrap();
        let created: i64 = sqlx::query_scalar("SELECT count(*) FROM bag WHERE note = '新'").fetch_one(&pool).await.unwrap();
        assert_eq!(created, 1);
        pool.close().await;

        let fresh = crate::application::grid::page(
            &service,
            &crate::grid::commands::PageRequest {
                table: crate::grid::commands::TableRef {
                    connection_id: "notes".into(),
                    database: "main".into(),
                    schema: String::new(),
                    table: "bag".into(),
                    engine: "sqlite".into(),
                    include_foreign_keys: false,
                },
                filters: Vec::new(),
                sort: None,
                offset: 0,
                limit: 10,
                preview_bytes: 1024,
                search: None,
                filter_expression: None,
            },
        )
        .await
        .unwrap();
        let schema = grid.schema.clone().unwrap();
        let columns = columns_from_schema(&schema, true);
        grid.replace_fetched(columns, rows_from_page(&columns_from_schema(&schema, true), &fresh), 0, Some(4), false, Some(schema));
        let row = grid.rows.iter().position(|row| row.values.get(1).and_then(|value| value.as_deref()) == Some("新")).unwrap();
        let before_delete = {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).read_only(true))
                .await
                .unwrap();
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM bag").fetch_one(&pool).await.unwrap();
            pool.close().await;
            count
        };
        assert_eq!(grid.stage_delete(row), Gate::Writable);
        let delete_sql = grid.open_preview().unwrap();
        assert!(delete_sql.iter().any(|item| item.to_ascii_uppercase().contains("DELETE")), "{delete_sql:?}");
        assert!(grid.banner().contains("bag") || grid.target.table == "bag" || grid.target.table.is_empty());
        grid.cancel_preview();
        let still = {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).read_only(true))
                .await
                .unwrap();
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM bag").fetch_one(&pool).await.unwrap();
            pool.close().await;
            count
        };
        assert_eq!(still, before_delete);
        grid.open_preview().unwrap();
        let removed = crate::application::grid::commit(&service, &grid.confirm_request().unwrap(), true).await.unwrap();
        assert!(removed.failed.is_none(), "{}", removed.failed.as_ref().map(|item| item.message.clone()).unwrap_or_default());
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).read_only(true))
            .await
            .unwrap();
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM bag WHERE note = '新'").fetch_one(&pool).await.unwrap();
        pool.close().await;
        assert_eq!(left, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn identity_grid() -> SharedGrid {
        let schema = schema_from_parts(
            "sqlite",
            "",
            "customers",
            "table",
            vec![column_of("id", "integer", true), column_of("name", "text", false), column_of("amount", "integer", false)],
            vec!["id".to_owned()],
        )
        .unwrap();
        let mut grid = SharedGrid::new();
        grid.target.engine = "sqlite".into();
        grid.target.table = "customers".into();
        grid.target.database = "main".into();
        grid.load_local(
            vec![int_column("id"), text_column("name"), int_column("amount")],
            vec![
                row("1", vec![Some("1"), Some("甲"), Some("10")], true),
                row("2", vec![Some("2"), Some("乙"), Some("20")], true),
                row("3", vec![Some("3"), Some("丙"), Some("30")], true),
            ],
            Some(3),
            Some(schema),
        );
        grid
    }

    #[test]
    fn copies_keep_row_and_column_identity_when_visual_order_changes() {
        let mut grid = identity_grid();
        // 视觉顺序改成 3,2,1；焦点行仍是 id=2。
        grid.set_sort("id", true);
        assert_eq!(grid.cell_label(0, 0), "3");
        grid.select(1, 1, false);
        assert_eq!(grid.focused_row_id(), Some("2"));
        assert_eq!(grid.copy_row(), "2\t乙\t20");
        assert_eq!(grid.copy_row_sql(), "2, '乙', 20");
        assert_eq!(grid.copy_column(), "丙\n乙\n甲");
        assert_eq!(grid.copy_column_sql(), "'丙'\n'乙'\n'甲'");
        assert_eq!(grid.copy_cell(), "乙");
        // 复制不改变选择：下一步的复制仍从同一格出发。
        assert_eq!(grid.focus_cell(), Some((1, 1)));

        assert_eq!(grid.where_text(CopyScope::Cell), "WHERE customers.name = '乙'");
        assert_eq!(grid.where_text(CopyScope::Row), "WHERE customers.id = 2");
        assert_eq!(grid.where_text(CopyScope::Column), "WHERE customers.name IN ('乙')");

        // 筛选后同一行仍被找到，复制内容不漂移；筛掉后选择为空，不复制别行。
        grid.set_filter("name", "contains", "乙");
        assert_eq!(grid.focused_row_id(), Some("2"));
        assert_eq!(grid.copy_row(), "2\t乙\t20");
        assert_eq!(grid.copy_row_sql(), "2, '乙', 20");
        assert_eq!(grid.copy_column(), "乙");
        grid.clear_filters();
        grid.set_filter("name", "contains", "丙");
        assert_eq!(grid.focused_row_id(), None);
        assert_eq!(grid.copy_row(), "");
        assert_eq!(grid.where_text(CopyScope::Row), "");
    }

    #[test]
    fn where_copies_keep_null_and_staged_values_distinguishable() {
        let mut grid = identity_grid();
        grid.select(0, 1, false);
        assert_eq!(grid.where_text(CopyScope::Cell), "WHERE customers.name = '甲'");
        assert_eq!(grid.stage_text(0, 1, None), Gate::Writable);
        assert_eq!(grid.where_text(CopyScope::Cell), "WHERE customers.name IS NULL");
        assert_eq!(grid.stage_text(0, 1, Some("乙".into())), Gate::Writable);
        assert_eq!(grid.where_text(CopyScope::Cell), "WHERE customers.name = '乙'");
        // 整列条件按选中行的去重值集合生成，NULL 单独写 IS NULL。
        grid.select(0, 1, false);
        grid.select(2, 1, true);
        let column = grid.where_text(CopyScope::Column);
        assert!(column.contains("IN (") && column.contains("'乙'") && column.contains("'丙'"), "{column}");
        assert!(!column.contains("'甲'"), "{column}");
        assert!(!column.contains("IS NULL"), "{column}");
    }

    /// 建库并执行建表/插入语句；返回目录与已打开会话的服务。
    async fn sqlite_fixture(name: &str, statements: &[&str]) -> (std::path::PathBuf, std::sync::Arc<crate::connections::Service>) {
        let dir = temp_dir(name);
        let database = dir.join("notes.sqlite");
        let setup = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
            .await
            .unwrap();
        for statement in statements {
            // 语句由测试自己给出，这里只是执行建表/插入，不接收用户输入。
            sqlx::query(sqlx::AssertSqlSafe((*statement).to_owned())).execute(&setup).await.unwrap();
        }
        setup.close().await;
        let service = std::sync::Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")));
        service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
        (dir, service)
    }

    /// 按真实结构读一页到网格；外键同样来自这次 describe。
    async fn load_table(service: &crate::connections::Service, table: &str, preview_bytes: u64) -> SharedGrid {
        let request = crate::grid::commands::TableRef {
            connection_id: "notes".into(),
            database: "main".into(),
            schema: String::new(),
            table: table.into(),
            engine: "sqlite".into(),
            include_foreign_keys: true,
        };
        let dto = crate::application::grid::describe(service, &request).await.unwrap();
        let schema = schema_from_dto(&dto).unwrap();
        let page = crate::application::grid::page(
            service,
            &crate::grid::commands::PageRequest { table: request, filters: Vec::new(), sort: None, offset: 0, limit: 20, preview_bytes, search: None, filter_expression: None },
        )
        .await
        .unwrap();
        let columns = columns_from_schema(&schema, true);
        let mut grid = SharedGrid::new();
        grid.target = GridTarget {
            connection_id: "notes".into(),
            connection_name: "笔记".into(),
            database: "main".into(),
            schema: String::new(),
            table: table.into(),
            engine: "sqlite".into(),
            environment: "dev".into(),
        };
        grid.set_preview_bytes(preview_bytes as usize);
        grid.set_foreign_keys(crate::app::views::grid::foreign_keys_of(&dto));
        grid.replace_fetched(columns_from_schema(&schema, true), rows_from_page(&columns, &page), 0, Some(1), false, Some(schema));
        grid
    }

    fn locator_of(read: &FullRead) -> Vec<(String, Cell)> {
        read.locator.iter().map(|(name, value)| (name.clone(), cell_of(value.clone()))).collect()
    }

    #[tokio::test]
    async fn full_value_is_read_once_and_shared_by_view_copy_edit_export_and_where() {
        let group = "replace(hex(zeroblob(300)), '0', 'a')";
        let insert = format!("INSERT INTO docs (id, body) VALUES (1, {group}), (2, '短文本')");
        let (dir, service) = sqlite_fixture(
            "full-once",
            &["CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT)", insert.as_str()],
        )
        .await;
        let mut grid = load_table(&service, "docs", 64).await;
        assert!(grid.needs_full(0, 1), "600 字符的文本按 64 字节读了预览");
        let read = grid.begin_full(0, 1).expect("需要按定位读取完整值");
        assert_eq!(read.row_id, "k:1");
        assert_eq!(read.column_name, "body");
        // 同一定位只发起一次读取：再要不会产生第二个请求。
        assert!(grid.begin_full(0, 1).is_none(), "同一定位不能重复读取");

        let session = service.catalog_session("notes").unwrap();
        let schema = grid.schema().cloned().unwrap();
        let cell = crate::grid::read_full_cell(&session, &schema, &locator_of(&read), "body").await.unwrap();
        let full = match cell {
            Cell::Text(text) => text,
            Cell::Null => panic!("完整值不应是 NULL"),
        };
        assert_eq!(full.chars().count(), 600);
        grid.apply_full(&read, Some(full.clone()));

        // 查看、复制、编辑、导出和 WHERE 共用同一个原值，并且不再读第二次。
        grid.select(0, 1, false);
        grid.open_value(0, 1);
        assert_eq!(grid.viewer_state().map(|state| state.phase), Some(CellPhase::Full));
        assert_eq!(grid.viewer().map(|shown| shown.body), Some(full.clone()));
        assert!(!grid.viewer().unwrap().preview, "读到原值后不再标成预览");
        assert_eq!(grid.copy_cell(), full);
        assert_eq!(grid.edit_text(0, 1), full);
        assert!(grid.where_text(CopyScope::Cell).contains(&full), "WHERE 用的是原值");
        let (_, _, rows, _) = grid.exchange_sheet();
        assert_eq!(rows[0][1].as_deref(), Some(full.as_str()), "导出拿到的是原值");
        assert!(grid.begin_full(0, 1).is_none(), "已经读到原值后不再发起读取");
        assert!(grid.copy_row().contains(&full), "整行复制同样是原值");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn full_value_failure_keeps_the_preview_and_can_be_retried() {
        let body = "replace(hex(zeroblob(200)), '0', 'b')";
        let insert = format!("INSERT INTO notes (id, body) VALUES (1, {body})");
        let (dir, service) = sqlite_fixture(
            "full-fail",
            &["CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)", insert.as_str()],
        )
        .await;
        let mut grid = load_table(&service, "notes", 32).await;
        let read = grid.begin_full(0, 1).expect("需要读取完整值");
        let session = service.catalog_session("notes").unwrap();
        let schema = grid.schema().cloned().unwrap();
        // 定位到不存在的行：读取失败，预览仍然可见但不能当原值使用。
        let missing = vec![("id".to_owned(), Cell::Text("999".to_owned()))];
        let error = crate::grid::read_full_cell(&session, &schema, &missing, "body").await.unwrap_err();
        assert!(error.contains("找不到"), "{error}");
        grid.fail_full(&read, &error);
        grid.select(0, 1, false);
        assert_eq!(grid.copy_cell(), "", "失败时不复制预览");
        assert_eq!(grid.where_text(CopyScope::Cell), "", "失败时不生成 WHERE");
        let (_, _, rows, _) = grid.exchange_sheet();
        assert!(rows[0][1].as_deref().is_some_and(|value| value.starts_with('\u{1}')), "预览仍是预览");
        grid.open_value(0, 1);
        assert_eq!(grid.viewer_state().map(|state| state.phase), Some(CellPhase::Error));
        assert!(grid.viewer().unwrap().preview, "失败后显示的仍是预览");
        assert!(grid.viewer_state().is_some_and(|state| !state.message.is_empty()));
        // 重试：失败过的格子可以再发起一次，读到原值后各入口恢复。
        let retry = grid.begin_full(0, 1).expect("失败后可以重试");
        let cell = crate::grid::read_full_cell(&session, &schema, &locator_of(&retry), "body").await.unwrap();
        let full = match cell {
            Cell::Text(text) => text,
            Cell::Null => panic!("完整值不应是 NULL"),
        };
        grid.apply_full(&retry, Some(full.clone()));
        assert_eq!(grid.viewer_state().map(|state| state.phase), Some(CellPhase::Full));
        assert_eq!(grid.copy_cell(), full);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn binary_null_and_protocol_shaped_text_keep_their_own_values() {
        let (dir, service) = sqlite_fixture(
            "value-shapes",
            &[
                "CREATE TABLE marks (id INTEGER PRIMARY KEY, note TEXT, blob BLOB)",
                "INSERT INTO marks (id, note, blob) VALUES (1, char(1) || 't:3:abc', x'00ff'), (2, NULL, NULL)",
            ],
        )
        .await;
        let mut grid = load_table(&service, "marks", 1024).await;
        // 协议形状的普通短文本保持原值：不当作预览，也不需要读取。
        assert!(!grid.needs_full(0, 1));
        grid.select(0, 1, false);
        assert_eq!(grid.copy_cell(), "\u{1}t:3:abc");
        assert_eq!(grid.cell_label(0, 1), "\u{1}t:3:abc");
        assert!(grid.begin_full(0, 1).is_none(), "普通文本不发起完整值读取");
        // 二进制只有长度信封：需要按定位读取，读到的是十六进制原值。
        assert!(grid.needs_full(0, 2));
        assert_eq!(grid.show_cell(0, 2, false).kind, CellKind::Binary);
        let read = grid.begin_full(0, 2).expect("二进制需要读取原值");
        let session = service.catalog_session("notes").unwrap();
        let schema = grid.schema().cloned().unwrap();
        let cell = crate::grid::read_full_cell(&session, &schema, &locator_of(&read), "blob").await.unwrap();
        grid.apply_full(&read, Some(match cell {
            Cell::Text(text) => text,
            Cell::Null => panic!("二进制不应是 NULL"),
        }));
        grid.select(0, 2, false);
        assert_eq!(grid.copy_cell(), "00ff");
        // 数据库 NULL 与文本 NULL 仍然分开。
        grid.select(1, 1, false);
        assert_eq!(grid.copy_cell(), grid.null_copy().to_owned());
        assert_eq!(grid.sql_values(), "NULL");
        grid.select(1, 2, false);
        assert!(!grid.needs_full(1, 2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn real_schema_foreign_keys_navigate_single_and_composite_rows() {
        let (dir, service) = sqlite_fixture(
            "foreign-keys",
            &[
                "CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT)",
                "CREATE TABLE books (id INTEGER PRIMARY KEY, author_id INTEGER, title TEXT, FOREIGN KEY (author_id) REFERENCES authors(id))",
                "CREATE TABLE regions (country TEXT NOT NULL, city TEXT NOT NULL, PRIMARY KEY (country, city))",
                "CREATE TABLE shops (id INTEGER PRIMARY KEY, country TEXT, city TEXT, FOREIGN KEY (country, city) REFERENCES regions(country, city))",
                "INSERT INTO authors VALUES (1, '甲')",
                "INSERT INTO books VALUES (1, 1, '书')",
                "INSERT INTO regions VALUES ('CN', '北京')",
                "INSERT INTO shops VALUES (1, 'CN', '北京'), (2, NULL, '北京')",
            ],
        )
        .await;
        let mut books = load_table(&service, "books", 1024).await;
        assert_eq!(books.foreign_keys().len(), 1, "外键来自真实结构");
        books.select(0, 1, false);
        assert!(books.has_reference(), "焦点在外键列上时适用导航");
        let jump = books.reference(0, 1).expect("单列外键可以跳转");
        assert_eq!(jump.connection_id, "notes");
        assert_eq!(jump.database, "main");
        assert_eq!(jump.table, "authors");
        assert_eq!(jump.columns, vec!["id".to_owned()]);
        assert_eq!(jump.values, vec![Some("1".to_owned())]);
        assert_eq!(jump.sql, "SELECT id FROM main.authors WHERE id = 1");
        // 不是外键列时不给目标。
        assert!(books.reference(0, 2).is_err());

        let shops = load_table(&service, "shops", 1024).await;
        let composite = shops.reference(0, 1).expect("复合外键列齐时可以生成条件");
        assert_eq!(composite.columns, vec!["country".to_owned(), "city".to_owned()]);
        assert_eq!(composite.values, vec![Some("CN".to_owned()), Some("北京".to_owned())]);
        assert!(composite.sql.contains("country = 'CN'"), "{}", composite.sql);
        assert!(composite.sql.contains("city = '北京'"), "{}", composite.sql);
        // 复合外键里有一个 NULL：拒绝生成不完整的条件。
        assert_eq!(shops.reference(1, 1), Err("grid.fk.null"));
        // 缺一列同样拒绝。
        let mut partial = load_table(&service, "shops", 1024).await;
        partial.columns.retain(|column| column.name != "city");
        assert_eq!(partial.reference(0, 1), Err("grid.fk.missingColumn"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn foreign_key_previews_and_other_schema_targets_are_not_taken_as_values() {
        let code = "replace(hex(zeroblob(20)), '0', 'c')";
        let vendor = format!("INSERT INTO vendors VALUES ({code}, '供应商')");
        let bill = format!("INSERT INTO bills VALUES (1, {code})");
        let (dir, service) = sqlite_fixture(
            "fk-preview",
            &[
                "CREATE TABLE vendors (code TEXT PRIMARY KEY, label TEXT)",
                "CREATE TABLE bills (id INTEGER PRIMARY KEY, vendor TEXT, FOREIGN KEY (vendor) REFERENCES vendors(code))",
                vendor.as_str(),
                bill.as_str(),
            ],
        )
        .await;
        let mut grid = load_table(&service, "bills", 8).await;
        assert!(grid.needs_full(0, 1), "外键值也走同一套预览");
        // 预览值不能当外键条件。
        assert_eq!(grid.reference(0, 1), Err("grid.fk.preview"));
        let read = grid.begin_full(0, 1).expect("外键值需要读原值");
        let session = service.catalog_session("notes").unwrap();
        let schema = grid.schema().cloned().unwrap();
        let cell = crate::grid::read_full_cell(&session, &schema, &locator_of(&read), "vendor").await.unwrap();
        let value = match cell {
            Cell::Text(text) => text,
            Cell::Null => panic!("外键值不应是 NULL"),
        };
        grid.apply_full(&read, Some(value.clone()));
        let jump = grid.reference(0, 1).expect("读到原值后可以生成条件");
        assert!(jump.sql.contains(&value), "{}", jump.sql);
        assert!(jump.sql.contains("vendors"), "{}", jump.sql);

        // 同名表在另一个模式里：引用的是外键声明的模式，不是当前表的模式。
        let mut other = load_table(&service, "bills", 1024).await;
        other.set_foreign_keys(vec![ForeignKeyInfo {
            name: "fk_customers".to_owned(),
            columns: vec!["vendor".to_owned()],
            ref_schema: "other".to_owned(),
            ref_table: "bills".to_owned(),
            ref_columns: vec!["code".to_owned()],
        }]);
        let target = other.reference(0, 1).expect("外键目标按声明的模式");
        assert_eq!(target.schema, "other");
        assert_eq!(target.table, "bills");
        assert_eq!(target.connection_id, "notes");
        assert_eq!(target.database, "main");
        assert!(target.sql.contains("other.bills"), "{}", target.sql);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn readonly_reasons_explain_views_no_key_joins_aggregates_and_multi_statements() {
        let (dir, service) = sqlite_fixture(
            "readonly",
            &[
                "CREATE TABLE plain (label TEXT)",
                "INSERT INTO plain VALUES ('原')",
                "CREATE VIEW recent AS SELECT label FROM plain",
                "CREATE TABLE keyed (id INTEGER PRIMARY KEY, name TEXT)",
                "INSERT INTO keyed VALUES (1, '甲')",
            ],
        )
        .await;
        let view = load_table(&service, "recent", 1024).await;
        assert!(!view.writable());
        assert_eq!(view.readonly_reason(), "grid.errors.viewReadonly");
        let loose = load_table(&service, "plain", 1024).await;
        assert!(!loose.writable());
        assert_eq!(loose.readonly_reason(), "grid.status.unlocated");
        let keyed = load_table(&service, "keyed", 1024).await;
        assert!(keyed.writable());
        // 每种只读形态给出各自的原因键，界面把它们原样显示出来。
        for (sql, reason) in [
            ("select keyed.name from keyed join plain on 1 = 1", "grid.readonly.join"),
            ("select count(*) from keyed", "grid.readonly.aggregate"),
            ("select name, count(*) from keyed group by name", "grid.readonly.aggregate"),
            ("select * from keyed; select * from plain", "grid.readonly.multiStatement"),
            ("select * from (select * from keyed) as inner_keyed", "grid.readonly.parentheses"),
            ("select upper(name) from keyed", "grid.readonly.parentheses"),
            ("select * from keyed, plain", "grid.readonly.multiTable"),
            ("select * from keyed union select * from keyed", "grid.readonly.setOperation"),
            ("delete from keyed where id = 1", "grid.readonly.notSelect"),
        ] {
            let mut grid = SharedGrid::new();
            grid.target.engine = "sqlite".into();
            grid.target.connection_id = "notes".into();
            grid.show_query_sheet(sql, vec!["name".into()], vec![vec![Some("甲".into())]], false, Some(1));
            assert!(!grid.writable(), "{sql} 应当只读");
            assert_eq!(grid.readonly_reason(), reason, "{sql}");
            // 原因不是键本身：两个语言都必须有这句说明。
            for locale in [Locale::ZhCn, Locale::En] {
                assert_ne!(i18n::text(locale, reason), reason, "{reason} 缺少文案");
            }
        }
        // 单表 SELECT 默认只读并可以“解锁编辑”（R17）；点了以后在确认唯一键前给出专门原因，而不是笼统的"只读"。
        let mut pending = SharedGrid::new();
        pending.target.engine = "sqlite".into();
        pending.target.connection_id = "notes".into();
        pending.show_query_sheet("select name from keyed", vec!["name".into()], vec![vec![Some("甲".into())]], false, Some(1));
        assert_eq!(pending.readonly_reason(), "grid.readonly.locked");
        assert!(pending.unlockable());
        assert_eq!(pending.begin_unlock(false), Err("grid.readonly.offline"), "连接没打开时说明原因");
        // 离线时只提示，不把结果卡在不可解锁：重新连接后直接再点，无须重跑查询。
        assert!(pending.unlockable());
        assert_eq!(pending.readonly_reason(), "grid.readonly.locked");
        assert!(pending.begin_unlock(true).is_ok());
        assert_eq!(pending.readonly_reason(), "grid.readonly.locatePending");
        assert!(pending.unlock_pending());
        assert!(!pending.unlockable(), "正在确认时不再给第二个解锁入口");
        assert!(!pending.complete_unlock(), "还没读到结构时不能直接解锁");
        assert!(pending.relock());
        assert!(pending.unlockable(), "读主键失败后可以再试");
        assert!(!pending.relock(), "不在等解锁时不算失败");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R1：连接开了只读时，网格的只读来源是连接本身（优先于表结构与查询结果的原因），
    /// 不能暂存、不能提交、也不能“解锁编辑”；已经暂存的修改不丢。
    #[test]
    fn a_read_only_connection_is_its_own_readonly_source() {
        let mut grid = defaults_grid(vec![row("1", vec![Some("1"), None, None, Some("甲"), None, None, None], true)]);
        assert!(grid.writable());
        assert_eq!(grid.readonly_reason(), "");
        // 先暂存一条修改，再把连接标成只读：暂存保留，提交被拒。
        let row_id = grid.row_id(0).unwrap().to_owned();
        assert_eq!(grid.stage_text_by_id(&row_id, 3, Some("乙".into())), Gate::Writable);
        assert!(grid.uncommitted());
        grid.set_connection_read_only(true);
        assert!(grid.connection_read_only());
        assert!(!grid.writable());
        assert_eq!(grid.readonly_reason(), "grid.readonly.connection");
        assert!(grid.uncommitted(), "被拦下时已暂存的编辑保留");
        assert_eq!(grid.gate_text(Gate::Readonly), i18n::text(Locale::ZhCn, "grid.readonly.connection"));
        assert_ne!(i18n::text(Locale::En, "grid.readonly.connection"), "grid.readonly.connection", "英文界面也要有这句原因");
        assert_eq!(grid.stage_insert(), Gate::Readonly, "只读连接上不再新增暂存行");
        assert!(grid.uncommitted());

        // 查询结果在只读连接上同样不能解锁。
        let mut query = SharedGrid::new();
        query.target.engine = "mysql".into();
        query.target.connection_id = "shop".into();
        query.show_query_sheet("select note from orders", vec!["note".into()], vec![vec![Some("甲".into())]], false, Some(1));
        query.set_connection_read_only(true);
        assert!(!query.unlockable());
        assert_eq!(query.begin_unlock(true), Err("grid.readonly.connection"));
        assert_eq!(query.readonly_reason(), "grid.readonly.connection");

        // 关闭开关后恢复可写。
        grid.set_connection_read_only(false);
        assert!(grid.writable());
        assert_eq!(grid.readonly_reason(), "");
    }

    fn defaults_schema() -> TableSchema {
        let col = |name: &str, type_name: &str, nullable: bool| Column { name: name.to_owned(), type_name: type_name.to_owned(), nullable, ..Column::default() };
        let columns = vec![
            Column { primary: true, unique: true, auto: true, ..col("id", "bigint", false) },
            Column { default: Some("CURRENT_TIMESTAMP".to_owned()), ..col("created_time", "datetime", false) },
            Column { default: Some("active".to_owned()), ..col("status", "varchar(20)", false) },
            col("note", "varchar(200)", true),
            col("qty", "int", true),
            Column { generated: true, ..col("total", "int", true) },
            Column { choices: vec!["draft".to_owned(), "done".to_owned()], ..col("state", "enum('draft','done')", true) },
        ];
        schema_from_parts("mysql", "shop", "orders", "table", columns, vec!["id".to_owned()]).unwrap()
    }

    fn defaults_grid(rows: Vec<GridRow>) -> SharedGrid {
        let schema = defaults_schema();
        let mut grid = SharedGrid::new();
        grid.target.engine = "mysql".into();
        grid.target.connection_id = "shop".into();
        grid.target.database = "shop".into();
        grid.target.table = "orders".into();
        let count = rows.len() as i64;
        grid.load_local(columns_from_schema(&schema, true), rows, Some(count), Some(schema));
        grid
    }

    /// 新增行里还交给数据库的格子没有值：复制为空文本，不是 NULL 文本，也不是界面上的“默认/自动生成”标签。
    #[test]
    fn copying_pending_default_cells_gives_empty_text() {
        let mut grid = defaults_grid(Vec::new());
        assert_eq!(grid.stage_insert(), Gate::Writable);
        let (id, created, note) = (0, 1, 3);
        for column in [id, created] {
            grid.select(0, column, false);
            assert_eq!(grid.tsv(), "", "列 {column}");
            assert_eq!(grid.copy_text(), "", "列 {column}");
        }
        // 没有默认值的可空列确实是 NULL，照旧复制 NULL 文本。
        grid.select(0, note, false);
        assert_eq!(grid.tsv(), "NULL");
        // 用户改过以后就是普通值。
        let row_id = grid.row_id(0).unwrap().to_owned();
        assert_eq!(grid.stage_text_by_id(&row_id, created, Some("2026-01-02 03:04:05".into())), Gate::Writable);
        grid.select(0, created, false);
        assert_eq!(grid.tsv(), "2026-01-02 03:04:05");
    }

    /// 默认值是空字符串的列，新增行里写“默认: 空”（R20 的空字符串标记），而不是只剩一个“默认:”。
    #[test]
    fn an_empty_string_default_reads_as_empty_in_new_rows() {
        let col = |name: &str, type_name: &str, nullable: bool| Column { name: name.to_owned(), type_name: type_name.to_owned(), nullable, ..Column::default() };
        let columns = vec![
            Column { primary: true, unique: true, auto: true, ..col("id", "integer", false) },
            Column { default: Some("''::text".to_owned()), ..col("note", "text", true) },
            Column { default: Some("'open'::text".to_owned()), ..col("status", "text", false) },
        ];
        let schema = schema_from_parts("postgres", "app", "tickets", "table", columns, vec!["id".to_owned()]).unwrap();
        let mut grid = SharedGrid::new();
        grid.target.engine = "postgres".into();
        grid.target.connection_id = "app".into();
        grid.target.database = "app".into();
        grid.target.schema = "public".into();
        grid.target.table = "tickets".into();
        grid.load_local(columns_from_schema(&schema, true), Vec::new(), Some(0), Some(schema));
        assert_eq!(grid.stage_insert(), Gate::Writable);
        assert_eq!(grid.cell_kind_at(0, 1), CellKind::Default);
        assert_eq!(grid.cell_label(0, 1), format!("默认: {}", i18n::text(Locale::ZhCn, "grid.value.emptyLabel")));
        assert_eq!(grid.cell_label(0, 2), "默认: open");
    }

    fn insert_statement(grid: &mut SharedGrid) -> String {
        let sql = grid.open_preview().expect("有可预览的新增行");
        grid.close_preview();
        sql.into_iter().find(|statement| statement.starts_with("INSERT")).expect("INSERT 语句")
    }

    /// R7：新增行里有默认值的列显示“默认”、自增与生成列显示“自动生成”，提交的 INSERT 不写这些没动过的列；
    /// 改过、明确设为 NULL 的列照写；“恢复默认”再交还给数据库。INT 列输入 abc 就地报错、不进 INSERT。
    #[test]
    fn new_rows_leave_defaults_auto_and_generated_columns_to_the_database() {
        let mut grid = defaults_grid(Vec::new());
        assert_eq!(grid.stage_insert(), Gate::Writable);
        let (id, created, status, note, qty, total) = (0, 1, 2, 3, 4, 5);
        assert_eq!(grid.cell_kind_at(0, id), CellKind::Auto);
        assert_eq!(grid.cell_label(0, id), i18n::text(Locale::ZhCn, "grid.value.autoLabel"));
        assert_eq!(grid.cell_kind_at(0, created), CellKind::Default);
        assert_eq!(grid.cell_label(0, created), "默认: CURRENT_TIMESTAMP");
        assert_eq!(grid.cell_label(0, status), "默认: active");
        assert_eq!(grid.cell_kind_at(0, total), CellKind::Auto, "生成列由数据库算出");
        assert_eq!(grid.cell_kind_at(0, note), CellKind::Null, "没有默认值的可空列是 NULL");
        let sql = insert_statement(&mut grid);
        // 没碰过的列（包括没有默认值的可空列）一律省略，交给数据库处理。
        for column in ["id", "created_time", "status", "total", "note"] {
            assert!(!sql.contains(column), "INSERT 不应写 {column}：{sql}");
        }

        // INT 列输入 abc：就地给出类型错误，不进入暂存（INSERT 不变）。
        let row_id = grid.row_id(0).unwrap().to_owned();
        let problem = grid.edit_problem(qty, Some("abc")).expect("abc 不是整数");
        assert!(problem.contains("abc"), "{problem}");
        assert_eq!(grid.stage_text_by_id(&row_id, qty, Some("abc".into())), Gate::Validation);
        assert!(!insert_statement(&mut grid).contains("abc"));
        assert_eq!(grid.stage_text_by_id(&row_id, qty, Some("12".into())), Gate::Writable);
        assert!(insert_statement(&mut grid).contains("12"));

        // 改过的默认列照写；恢复默认后再次交给数据库。
        assert_eq!(grid.stage_text_by_id(&row_id, status, Some("vip".into())), Gate::Writable);
        assert_eq!(grid.cell_kind_at(0, status), CellKind::Text);
        assert!(insert_statement(&mut grid).contains("'vip'"));
        assert_eq!(grid.stage_default_by_id(&row_id, status), Ok(Gate::Writable));
        assert_eq!(grid.cell_kind_at(0, status), CellKind::Default);
        assert!(!insert_statement(&mut grid).contains("status"));

        // 明确设为 NULL 是用户的选择：写进 INSERT，而不是悄悄换回默认值。
        assert_eq!(grid.stage_text_by_id(&row_id, created, None), Gate::Writable);
        assert_eq!(grid.cell_kind_at(0, created), CellKind::Null);
        assert!(insert_statement(&mut grid).contains("created_time"));

        // 生成列不能写，原因具体。
        assert_eq!(grid.stage_text_by_id(&row_id, total, Some("1".into())), Gate::Readonly);
        assert_eq!(grid.write_reason(0, total), i18n::text(Locale::ZhCn, "grid.readonly.generated"));
        assert_eq!(grid.column_choices(6), ["draft".to_owned(), "done".to_owned()]);
    }

    /// R7：已有行“恢复默认”——字面量默认值按普通修改暂存；表达式默认值只能在新增行交给数据库，说明原因。
    #[test]
    fn restoring_a_default_on_an_existing_row_stages_literals_and_explains_expressions() {
        let values = vec![Some("1"), Some("2024-01-01 00:00:00"), Some("vip"), None, Some("3"), Some("9"), Some("done")];
        let mut grid = defaults_grid(vec![row("1", values, true)]);
        assert!(grid.writable());
        assert_eq!(grid.stage_default_by_id("1", 2), Ok(Gate::Writable));
        assert_eq!(grid.cell_label(0, 2), "active");
        assert_eq!(grid.stage_default_by_id("1", 1), Err("grid.default.expression"));
        assert_eq!(grid.stage_default_by_id("1", 3), Err("grid.default.none"));
        assert_eq!(grid.stage_default_by_id("1", 5), Err("grid.readonly.generated"));
        assert_eq!(grid.stage_text(0, 5, Some("1".into())), Gate::Readonly, "生成列在已有行上同样不能改");
    }

    /// R20：空字符串与 NULL 分开分类；设置为留空时只是不画提示，复制仍是空文本，编辑框为空；清空提交是空字符串。
    #[test]
    fn empty_strings_stay_distinct_from_null_in_display_copy_and_edit() {
        let mut grid = SharedGrid::new();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![row("1", vec![Some("1"), Some("")], true), row("2", vec![Some("2"), None], true)],
            Some(2),
            Some(schema()),
        );
        assert_eq!(grid.cell_kind_at(0, 1), CellKind::Empty);
        assert_eq!(grid.cell_kind_at(1, 1), CellKind::Null);
        assert_eq!(grid.cell_label(0, 1), i18n::text(Locale::ZhCn, "grid.value.emptyLabel"));
        assert_ne!(grid.cell_label(0, 1), grid.cell_label(1, 1));
        assert!(grid.set_empty_hint(false));
        assert_eq!(grid.cell_label(0, 1), "", "设置为留空");
        assert_eq!(grid.cell_kind_at(0, 1), CellKind::Empty, "留空只改画法，不改语义");
        grid.select(0, 1, false);
        assert_eq!(grid.copy_cell(), "", "复制空字符串得到空文本");
        assert_eq!(grid.edit_text(0, 1), "", "编辑空字符串时输入框为空");
        assert_eq!(grid.raw_value(0, 1), Some(Some(String::new())), "原值是空字符串，不是 NULL");
        assert_eq!(grid.stage_text(0, 1, Some("abc".into())), Gate::Writable);
        assert_eq!(grid.cell_label(0, 1), "abc");
        assert_eq!(grid.stage_text(1, 1, Some(String::new())), Gate::Writable, "清空提交为空字符串");
        assert_eq!(grid.cell_kind_at(1, 1), CellKind::Empty);
    }

    /// R17 复现：带注释的单条 SELECT 曾被判成多表、括号或不是 SELECT（注释里的逗号、括号、换行后的 FROM），
    /// 结果只读且没有解锁入口。切分本身给出一条语句；证明改为只看去掉注释、折叠空白后的代码。
    #[test]
    fn commented_single_selects_prove_as_one_table_and_joins_stay_readonly() {
        for engine in ["mysql", "postgres", "sqlite", "sqlserver"] {
            for sql in [
                "SELECT * FROM orders -- a, b",
                "SELECT * FROM orders\n-- trailing (comment)",
                "SELECT id, name -- the name; really\nFROM orders",
                "/* list (all) */ SELECT * FROM orders WHERE id > 1",
                "-- 订单\nSELECT id,\n       name\nFROM orders\nWHERE id = 1;",
            ] {
                let report = crate::query::split_sql(engine, sql);
                assert_eq!(report.pieces.len(), 1, "{engine}: {sql:?} 应当是一条语句");
                let proof = prove_single_table(engine, sql).unwrap_or_else(|reason| panic!("{engine}: {sql:?} -> {reason}"));
                assert_eq!(proof.table, "orders", "{engine}: {sql:?}");
            }
            // 注释不能把真正的联接、聚合藏起来，也不能把多语句并成一条。
            assert_eq!(prove_single_table(engine, "SELECT * FROM a -- note\nJOIN b ON a.id = b.id"), Err("grid.readonly.join"));
            assert_eq!(prove_single_table(engine, "SELECT * FROM a; -- x\nSELECT * FROM b"), Err("grid.readonly.multiStatement"));
        }
        // 多语句脚本里每个结果页签只拿到它自己的语句：两条单表 SELECT 各自可以解锁，JOIN 那页保持只读并说明原因。
        let script = "-- 第一段\nSELECT * FROM orders;\n/* 第二段 */ SELECT * FROM items;\nSELECT * FROM orders o JOIN items i ON i.order_id = o.id";
        let pieces = crate::query::split_sql("mysql", script).pieces;
        assert_eq!(pieces.len(), 3);
        let unlockable = pieces
            .iter()
            .map(|piece| {
                let mut grid = SharedGrid::new();
                grid.target.engine = "mysql".into();
                grid.show_query_sheet(&piece.text, vec!["id".into()], vec![vec![Some("1".into())]], false, Some(1));
                (grid.unlockable(), grid.readonly_reason().to_owned())
            })
            .collect::<Vec<_>>();
        assert_eq!(unlockable[0], (true, "grid.readonly.locked".to_owned()));
        assert_eq!(unlockable[1], (true, "grid.readonly.locked".to_owned()));
        assert_eq!(unlockable[2], (false, "grid.readonly.join".to_owned()));
    }

    #[tokio::test]
    async fn reference_and_cancelled_edit_keep_selection_scroll_staging_and_viewer() {
        let (dir, service) = sqlite_fixture(
            "state-keep",
            &[
                "CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT)",
                "CREATE TABLE books (id INTEGER PRIMARY KEY, author_id INTEGER, title TEXT, FOREIGN KEY (author_id) REFERENCES authors(id))",
                "INSERT INTO authors VALUES (1, '甲'), (2, '乙')",
                "INSERT INTO books VALUES (1, 1, '书'), (2, 2, '册')",
            ],
        )
        .await;
        let mut grid = load_table(&service, "books", 1024).await;
        grid.select(1, 1, false);
        let selected = grid.selection_ids().map(|(anchor, focus)| (anchor.to_owned(), focus.to_owned()));
        assert!(selected.is_some());
        let scroll = grid.visible_bounds().0;
        assert_eq!(grid.stage_text(0, 2, Some("改名".into())), Gate::Writable);
        grid.open_value(1, 1);
        let viewer = grid.viewer_state().cloned();
        // 外键导航只读目标，不动选择、滚动、暂存和查看目标。
        let jump = grid.reference(1, 1).expect("单列外键");
        assert_eq!(jump.values, vec![Some("2".to_owned())]);
        assert_eq!(grid.selection_ids().map(|(anchor, focus)| (anchor.to_owned(), focus.to_owned())), selected);
        assert_eq!(grid.visible_bounds().0, scroll);
        assert!(grid.uncommitted(), "暂存仍然保留");
        assert_eq!(grid.viewer_state().cloned(), viewer);
        // 取消编辑（撤销暂存）同样保留选择与查看目标。
        assert!(grid.undo_last_stage());
        assert!(!grid.uncommitted());
        assert_eq!(grid.selection_ids().map(|(anchor, focus)| (anchor.to_owned(), focus.to_owned())), selected);
        assert_eq!(grid.viewer_state().cloned(), viewer);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 键盘移动：PageDown/PageUp 按可视行数走，Tab/Shift+Tab 逐格走，越界时 Tab 报告“没动”，
    /// 让调用方放行焦点离开网格；滚动始终跟在焦点后面。
    #[test]
    fn paging_and_tab_move_the_focus_and_keep_the_scroll_following_it() {
        let mut grid = SharedGrid::new();
        let columns = vec![text_column("id"), text_column("name"), text_column("note")];
        let rows = (0..30).map(|index| row(&index.to_string(), vec![Some("1"), Some("name"), Some("note")], true)).collect::<Vec<_>>();
        grid.load_local(columns, rows, Some(30), None);
        grid.set_viewport(5);
        grid.select(0, 0, false);
        assert_eq!(grid.viewport_rows(), 5);
        grid.move_key("pagedown", false);
        assert_eq!(grid.focus_cell(), Some((5, 0)), "PageDown 走一屏");
        assert_eq!(grid.visible_bounds().0, 1, "滚动跟着焦点走到窗口最下一行");
        grid.move_key("pagedown", false);
        assert_eq!(grid.focus_cell(), Some((10, 0)));
        assert_eq!(grid.visible_bounds().0, 6);
        grid.move_key("pageup", false);
        assert_eq!(grid.focus_cell(), Some((5, 0)), "PageUp 回退一屏");
        assert_eq!(grid.visible_bounds().0, 5, "向上翻页时焦点落在窗口第一行");
        grid.move_key("pageup", false);
        assert_eq!(grid.focus_cell(), Some((0, 0)));
        assert_eq!(grid.visible_bounds().0, 0, "焦点到顶时滚动也到顶");
        // Tab 在可见列之间逐格走，行尾换行；隐藏列不接住 Tab。
        assert!(grid.hide_column(2), "第三列可隐藏");
        assert!(grid.move_tab(true));
        assert_eq!(grid.focus_cell(), Some((0, 1)));
        assert!(grid.move_tab(true));
        assert_eq!(grid.focus_cell(), Some((1, 0)), "隐藏列被跳过，行尾换到下一行首格");
        assert!(grid.move_tab(false));
        assert_eq!(grid.focus_cell(), Some((0, 1)), "Shift+Tab 回到上一行末个可见列");
        grid.select(29, 1, false);
        assert!(!grid.move_tab(true), "末格处 Tab 不再拦，焦点可以离开网格");
        assert_eq!(grid.focus_cell(), Some((29, 1)));
        grid.select(0, 0, false);
        assert!(!grid.move_tab(false), "首格处 Shift+Tab 同样放行");
    }

    /// NULL、空字符串和真的存着 "NULL" 的文本是三种语义：界面按语义画，不按显示文本猜。
    #[test]
    fn cell_kind_separates_null_empty_and_the_text_null() {
        let mut grid = SharedGrid::new();
        grid.load_local(
            vec![text_column("id"), text_column("name")],
            vec![
                row("1", vec![Some("1"), None], true),
                row("2", vec![Some("2"), Some("")], true),
                row("3", vec![Some("3"), Some("NULL")], true),
            ],
            Some(3),
            None,
        );
        assert_eq!(grid.cell_kind_at(0, 1), CellKind::Null);
        assert_eq!(grid.cell_kind_at(1, 1), CellKind::Empty);
        assert_eq!(grid.cell_kind_at(2, 1), CellKind::Text, "存着 NULL 的字符串是普通文本");
        assert_eq!(grid.cell_label(2, 1), "NULL", "文本 NULL 原样显示");
        assert_ne!(grid.cell_label(1, 1), grid.cell_label(0, 1), "空字符串与 NULL 的显示不同");
    }
}

/// 多格式复制、列显示和批量写入（R2/R3/R4）。
#[cfg(test)]
mod batch_tests {
    use super::*;

    fn column(name: &str, type_name: &str, primary: bool, auto: bool) -> GridColumn {
        GridColumn { name: name.to_owned(), type_name: type_name.to_owned(), nullable: !primary, primary, unique: primary, auto, width: 120.0, editable: true, ..GridColumn::default() }
    }

    fn people_schema(engine: &str, note_type: &str) -> TableSchema {
        schema_from_parts(
            engine,
            "",
            "people",
            "table",
            vec![column_of("id", "integer", true), column_of("name", "text", false), column_of("note", note_type, false)],
            vec!["id".to_owned()],
        )
        .unwrap()
    }

    fn people_row(id: &str, name: Option<&str>, note: Option<&str>) -> GridRow {
        GridRow {
            id: id.to_owned(),
            values: vec![Some(id.to_owned()), name.map(str::to_owned), note.map(str::to_owned)],
            located: true,
            locator: vec![("id".to_owned(), Some(id.to_owned()))],
            inserted: false,
        }
    }

    fn people_columns(note_type: &str) -> Vec<GridColumn> {
        vec![column("id", "integer", true, false), column("name", "text", false, false), column("note", note_type, false, false)]
    }

    fn people_target(engine: &str) -> GridTarget {
        GridTarget { connection_id: "notes".into(), database: "main".into(), table: "people".into(), engine: engine.into(), ..GridTarget::default() }
    }

    /// 可写的 people 表：id 是主键（非自增），name/note 是文本。
    fn people(engine: &str, rows: usize) -> SharedGrid {
        let mut grid = SharedGrid::new();
        grid.target = people_target(engine);
        let rows = (1..=rows).map(|index| people_row(&index.to_string(), Some(&format!("名{index}")), Some("备注"))).collect::<Vec<_>>();
        let count = rows.len() as i64;
        grid.load_local(people_columns("text"), rows, Some(count), Some(people_schema(engine, "text")));
        grid
    }

    /// 2 行 × 3 列，含一个 NULL 和一个带逗号与引号的文本。
    fn copy_sheet(engine: &str) -> SharedGrid {
        let mut grid = SharedGrid::new();
        grid.target = people_target(engine);
        grid.load_local(
            people_columns("text"),
            vec![people_row("1", Some("a,\"b\""), None), people_row("2", Some("乙"), Some("x"))],
            Some(2),
            Some(people_schema(engine, "text")),
        );
        grid.select(0, 0, false);
        grid.select(1, 2, true);
        grid
    }

    fn copied(grid: &SharedGrid, format: CopyFormat) -> String {
        grid.copy_as(format).expect("可以复制").text
    }

    #[test]
    fn copy_as_each_format_matches_the_expected_text_byte_for_byte() {
        let grid = copy_sheet("sqlite");
        assert_eq!(copied(&grid, CopyFormat::TsvHeader), "id\tname\tnote\n1\t\"a,\"\"b\"\"\"\tNULL\n2\t乙\tx");
        assert_eq!(copied(&grid, CopyFormat::Csv), "\"id\",\"name\",\"note\"\r\n\"1\",\"a,\"\"b\"\"\",NULL\r\n\"2\",\"乙\",\"x\"");
        assert_eq!(copied(&grid, CopyFormat::Json), "[{\"id\":\"1\",\"name\":\"a,\\\"b\\\"\",\"note\":null},{\"id\":\"2\",\"name\":\"乙\",\"note\":\"x\"}]");
        assert_eq!(copied(&grid, CopyFormat::Markdown), "| id | name | note |\r\n| --- | --- | --- |\r\n| 1 | a,\"b\" | NULL |\r\n| 2 | 乙 | x |");
        // NULL 复制标记来自设置：TSV/CSV 跟着变，JSON 仍是 null。
        let mut token = copy_sheet("sqlite");
        token.set_null_copy("(null)");
        assert_eq!(copied(&token, CopyFormat::TsvHeader).lines().nth(1), Some("1\t\"a,\"\"b\"\"\"\t(null)"));
        assert!(copied(&token, CopyFormat::Csv).contains(",(null)\r\n"));
        assert!(copied(&token, CopyFormat::Json).contains("\"note\":null"));

        let mysql = copy_sheet("mysql");
        let insert = mysql.copy_as(CopyFormat::Insert).unwrap();
        assert!(!insert.placeholder);
        assert_eq!(
            insert.text,
            "INSERT INTO people (id, name, note) VALUES (1, 'a,\"b\"', NULL);\r\nINSERT INTO people (id, name, note) VALUES (2, '乙', 'x');"
        );
        assert_eq!(insert.text.matches("INSERT INTO").count(), 2);
        let postgres = copy_sheet("postgres");
        assert!(copied(&postgres, CopyFormat::Insert).starts_with("INSERT INTO people (id, name, note) VALUES (1, "));
    }

    #[test]
    fn copy_as_insert_uses_a_placeholder_for_unlocated_results_and_blocks_missing_values() {
        let mut query = SharedGrid::new();
        query.target.engine = "sqlite".into();
        query.show_query_sheet("select a.name from a join b on a.id = b.id", vec!["name".into()], vec![vec![Some("甲".into())]], false, Some(1));
        assert_eq!(query.copy_as(CopyFormat::Insert), Err(CopyBlock::Empty), "空选区不能复制");
        assert_eq!(query.copy_as(CopyFormat::Csv), Err(CopyBlock::Empty));
        query.select(0, 0, false);
        let insert = query.copy_as(CopyFormat::Insert).unwrap();
        assert!(insert.placeholder, "没有定位到表时要提示占位表名");
        assert_eq!(insert.text, format!("INSERT INTO {PLACEHOLDER_TABLE} (name) VALUES ('甲');"));

        // 选区里有只读到预览、还没读到原值的格子：任何格式都停下，不拿预览信封充当原值。
        let envelope = format!("\u{1}t:3000:{}", "a".repeat(16));
        let mut grid = SharedGrid::new();
        grid.target = people_target("sqlite");
        grid.load_local(people_columns("text"), vec![people_row("1", Some(envelope.as_str()), None)], Some(1), Some(people_schema("sqlite", "text")));
        grid.select_all_loaded();
        for format in CopyFormat::ALL {
            assert_eq!(grid.copy_as(format), Err(CopyBlock::Missing), "{format:?}");
        }
    }

    #[test]
    fn hiding_and_freezing_change_only_the_display() {
        let mut grid = people("sqlite", 3);
        assert_eq!(grid.visible_columns(), vec![0, 1, 2]);
        grid.select(0, 1, false);
        assert!(grid.hide_column(1));
        assert_eq!(grid.visible_columns(), vec![0, 2]);
        assert_eq!(grid.display_to_logical(1), Some(2));
        assert_eq!(grid.logical_to_display(1), None);
        assert_eq!(grid.hidden_columns(), vec![(1, "name".to_owned())]);
        // 焦点不会停在被藏起来的列上。
        assert_eq!(grid.focus_cell(), Some((0, 2)));
        // 复制整行仍包含隐藏列；导出看到的列也不变。
        assert_eq!(grid.copy_row(), "1\t名1\t备注");
        assert_eq!(grid.exchange_sheet().1, vec!["id".to_owned(), "name".to_owned(), "note".to_owned()]);
        // 方向键跳过隐藏列。
        grid.select(0, 0, false);
        grid.move_key("right", false);
        assert_eq!(grid.focus_cell(), Some((0, 2)));
        grid.move_key("left", false);
        assert_eq!(grid.focus_cell(), Some((0, 0)));
        // 只剩一列可见时不能再藏。
        assert!(grid.hide_column(2));
        assert!(!grid.can_hide(0));
        assert!(!grid.hide_column(0));
        assert_eq!(grid.visible_columns(), vec![0]);
        assert!(grid.show_column(1));
        assert_eq!(grid.visible_columns(), vec![0, 1]);
        assert!(grid.show_all_columns());
        assert_eq!(grid.visible_columns(), vec![0, 1, 2]);
        // 冻结到第 2 列：前两个可见列固定在左侧；排序不改变它。
        assert!(grid.freeze_to(1));
        assert_eq!(grid.frozen_count(), 2);
        grid.toggle_sort("note");
        assert_eq!(grid.frozen_count(), 2);
        assert!(grid.unfreeze());
        assert_eq!(grid.frozen_count(), 0);
        // 换到另一张表时隐藏和冻结都不带过去。
        assert!(grid.hide_column(2));
        assert!(grid.freeze_to(1));
        let other = GridTarget { table: "other".into(), ..grid.target.clone() };
        grid.switch_target(other);
        assert!(grid.hidden_columns().is_empty());
        assert_eq!(grid.frozen_column(), None);
    }

    #[test]
    fn pasting_two_by_two_tsv_stages_exactly_four_changes() {
        let mut grid = people("sqlite", 3);
        grid.select(0, 1, false);
        assert_eq!(grid.paste_tsv(Some("甲\t一\r\n乙\t二\r\n")), Ok(4));
        assert_eq!(grid.staged_count(), 4);
        let sql = grid.open_preview().unwrap();
        assert_eq!(sql.len(), 4, "{sql:?}");
        assert_eq!(grid.cell_label(0, 1), "甲");
        assert_eq!(grid.cell_label(1, 2), "二");
        // 一次撤销回退整批。
        grid.cancel_preview();
        assert!(grid.undo_last_stage());
        assert_eq!(grid.staged_count(), 0);
        assert!(!grid.uncommitted());
        assert_eq!(grid.cell_label(0, 1), "名1");
    }

    #[test]
    fn rejected_pastes_leave_staging_and_overlays_untouched() {
        let mut grid = people("sqlite", 3);
        assert_eq!(grid.stage_text(2, 2, Some("已有".into())), Gate::Writable);
        let before = (grid.staged_count(), grid.cell_label(2, 2), grid.cell_label(0, 1));
        // 焦点在最后一列：粘贴内容的第二列没有目标列，说出是第几列、最后一列是哪一列。
        grid.select(2, 2, false);
        assert_eq!(grid.paste_tsv(Some("a\tb")), Err(BatchReject::ExtraColumn { position: 2, last: "note".into() }));
        // 越界的行会变成新增行；但其中一格不合法时整次拒绝，刚放进来的新增行一起去掉。
        grid.select(2, 0, false);
        assert_eq!(grid.paste_tsv(Some("3\nabc")), Err(BatchReject::KeyColumn("id".into())));
        assert_eq!(grid.loaded_len(), 3);
        // 目标含主键列。
        grid.select(0, 0, false);
        assert_eq!(grid.paste_tsv(Some("9\tx")), Err(BatchReject::KeyColumn("id".into())));
        // 剪贴板为空或不是文本。
        grid.select(0, 1, false);
        assert_eq!(grid.paste_tsv(Some("")), Err(BatchReject::Empty));
        assert_eq!(grid.paste_tsv(Some("\r\n")), Err(BatchReject::Empty));
        assert_eq!(grid.paste_tsv(None), Err(BatchReject::Empty));
        // 隐藏列不算在可铺开的列里。
        assert!(grid.hide_column(2));
        grid.select(0, 1, false);
        assert_eq!(grid.paste_tsv(Some("a\tb")), Err(BatchReject::ExtraColumn { position: 2, last: "name".into() }));
        assert_eq!((grid.staged_count(), grid.cell_label(2, 2), grid.cell_label(0, 1)), before);
        assert_eq!(grid.loaded_len(), 3, "被拒绝的粘贴不留下新增行");
        for reject in [
            BatchReject::Empty,
            BatchReject::OutOfRange,
            BatchReject::KeyColumn("id".into()),
            BatchReject::ExtraColumn { position: 2, last: "note".into() },
            BatchReject::MissingColumn { position: 3, column: "note".into(), pasted: 2 },
        ] {
            assert!(!reject.message(Locale::En).is_empty());
            assert_ne!(reject.message(Locale::ZhCn), reject.message(Locale::En));
        }
    }

    #[test]
    fn readonly_results_reject_every_batch_with_the_existing_reason() {
        let mut query = SharedGrid::new();
        query.target.engine = "sqlite".into();
        query.show_query_sheet("select * from a join b on a.id = b.id", vec!["name".into()], vec![vec![Some("甲".into())]], false, Some(1));
        query.select(0, 0, false);
        let reason = query.gate_text(Gate::Readonly);
        assert_eq!(reason, i18n::text(Locale::ZhCn, "grid.readonly.join"));
        assert_eq!(query.paste_tsv(Some("x")), Err(BatchReject::Readonly(reason.clone())));
        assert_eq!(query.stage_selection(None), Err(BatchReject::Readonly(reason.clone())));
        assert_eq!(query.stage_clone(), Err(reason));
        assert!(!query.uncommitted());
    }

    #[test]
    fn tsv_paste_reads_quotes_and_the_null_copy_token() {
        assert_eq!(parse_tsv("a\tb\nc\td\n", "NULL"), vec![vec![Some("a".into()), Some("b".into())], vec![Some("c".into()), Some("d".into())]]);
        assert_eq!(parse_tsv("NULL\t\"NULL\"\t", "NULL"), vec![vec![None, Some("NULL".into()), Some(String::new())]]);
        assert_eq!(parse_tsv("\"x\ty\"\t\"多\n行\"\t\"a\"\"b\"", "NULL"), vec![vec![Some("x\ty".into()), Some("多\n行".into()), Some("a\"b".into())]]);
        // NULL 复制标记为空时，空字段是空字符串而不是 NULL。
        assert_eq!(parse_tsv("\t", ""), vec![vec![Some(String::new()), Some(String::new())]]);
        // 本网格复制出来的 TSV 粘贴回去得到同样的值。
        let grid = copy_sheet("sqlite");
        let tsv = grid.tsv();
        assert_eq!(
            parse_tsv(&tsv, grid.null_copy()),
            vec![vec![Some("1".into()), Some("a,\"b\"".into()), None], vec![Some("2".into()), Some("乙".into()), Some("x".into())]]
        );
    }

    #[test]
    fn undoing_a_batch_restores_replaced_changes_in_original_order() {
        let mut grid = people("sqlite", 3);
        // A = (0, name)，B = (0, note)，C = (1, name)。
        assert_eq!(grid.stage_text(0, 1, Some("改A".into())), Gate::Writable);
        assert_eq!(grid.stage_text(0, 2, Some("改B".into())), Gate::Writable);
        grid.select(0, 1, false);
        grid.select(1, 1, true);
        assert_eq!(grid.stage_selection(Some("批".into())), Ok(2));
        assert_eq!(grid.cell_label(0, 1), "批");
        assert_eq!(grid.cell_label(1, 1), "批");
        // 撤销整批：A 回到批量前的暂存值，C 回到原值，B 不动。
        assert!(grid.undo_last_stage());
        assert_eq!(grid.staged_count(), 2);
        assert_eq!(grid.cell_label(0, 1), "改A");
        assert_eq!(grid.cell_label(0, 2), "改B");
        assert_eq!(grid.cell_label(1, 1), "名2");
        // 下一次撤销按原暂存顺序先撤 B，A 保持。
        assert!(grid.undo_last_stage());
        assert_eq!(grid.staged_count(), 1);
        assert_eq!(grid.cell_label(0, 1), "改A");
        assert_eq!(grid.cell_label(0, 2), "备注");
        // 再撤销才轮到 A。
        assert!(grid.undo_last_stage());
        assert_eq!(grid.staged_count(), 0);
        assert_eq!(grid.cell_label(0, 1), "名1");
        assert!(!grid.undo_last_stage());
    }

    #[test]
    fn setting_selected_cells_to_null_is_one_batch_and_undoes_as_one() {
        let mut grid = people("sqlite", 3);
        // 先有一条单独的修改：整批撤销后它要回来。
        assert_eq!(grid.stage_text(0, 1, Some("先改".into())), Gate::Writable);
        grid.select(0, 1, false);
        grid.select(2, 1, true);
        assert_eq!(grid.stage_selection(None), Ok(3));
        assert_eq!(grid.staged_count(), 3, "同一格的旧修改被这一批替换");
        let sql = grid.open_preview().unwrap();
        assert_eq!(sql.len(), 3);
        assert!(sql.iter().all(|item| item.contains("= NULL")), "{sql:?}");
        grid.cancel_preview();
        assert!(grid.undo_last_stage());
        assert_eq!(grid.staged_count(), 1, "整批撤销，原来的单独修改放回来");
        assert_eq!(grid.cell_label(0, 1), "先改");
        assert_eq!(grid.cell_label(1, 1), "名2");
        // 选区含主键：整批拒绝，暂存不变。
        grid.select(0, 0, false);
        grid.select(1, 1, true);
        assert_eq!(grid.stage_selection(Some("x".into())), Err(BatchReject::KeyColumn("id".into())));
        assert_eq!(grid.staged_count(), 1);
        assert_eq!(grid.cell_label(1, 1), "名2");
        // 校验失败的格子也让整批不生效。
        let mut typed = SharedGrid::new();
        typed.target = people_target("sqlite");
        typed.load_local(
            people_columns("geometry"),
            vec![people_row("1", Some("甲"), None), people_row("2", Some("乙"), None)],
            Some(2),
            Some(people_schema("sqlite", "geometry")),
        );
        typed.select(0, 1, false);
        typed.select(1, 2, true);
        assert!(matches!(typed.stage_selection(Some("v".into())), Err(BatchReject::Blocked { .. })));
        assert!(!typed.uncommitted());
    }

    #[test]
    fn cloning_a_row_leaves_key_columns_unassigned_and_copies_the_rest() {
        let mut grid = people("sqlite", 2);
        grid.select(1, 2, false);
        assert_eq!(grid.stage_clone(), Ok(()));
        assert_eq!(grid.loaded_len(), 3);
        let sql = grid.open_preview().unwrap();
        assert_eq!(sql, vec!["INSERT INTO people (name, note) VALUES ('名2', '备注')".to_owned()]);
        let request = grid.confirm_request().unwrap();
        assert_eq!(request.changes.len(), 1);
        assert_eq!(request.changes[0].kind, "insert");
        assert!(request.changes[0].values.iter().all(|value| value.column != "id"));
        // 撤销一次就去掉这条新行。
        grid.cancel_preview();
        assert!(grid.undo_last_stage());
        assert_eq!(grid.loaded_len(), 2);
        assert!(!grid.uncommitted());
        // 新行里再粘贴：值跟着那条 INSERT 走，撤销这一批后回到复制来的值。
        grid.select(1, 1, false);
        assert_eq!(grid.stage_clone(), Ok(()));
        let inserted = grid.rows.iter().position(|row| row.inserted).unwrap();
        grid.select(inserted, 1, false);
        assert_eq!(grid.paste_tsv(Some("新名")), Ok(1));
        let sql = grid.open_preview().unwrap();
        assert_eq!(sql, vec!["INSERT INTO people (name, note) VALUES ('新名', '备注')".to_owned()]);
        grid.cancel_preview();
        assert!(grid.undo_last_stage());
        assert_eq!(grid.open_preview().unwrap(), vec!["INSERT INTO people (name, note) VALUES ('名2', '备注')".to_owned()]);
    }

    async fn item_rows(path: &std::path::Path) -> Vec<(i64, String, Option<i64>)> {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(path).read_only(true))
            .await
            .unwrap();
        let rows: Vec<(i64, String, Option<i64>)> = sqlx::query_as("SELECT id, name, qty FROM items ORDER BY id").fetch_all(&pool).await.unwrap();
        pool.close().await;
        rows
    }

    /// 真实 SQLite：复制为新行后取消预览，库里不变；确认后多一行，主键由库分配，其余列与原行一致。
    #[tokio::test]
    async fn sqlite_clone_cancel_leaves_the_database_and_confirm_inserts_one_row() {
        let dir = std::env::temp_dir().join(format!("rillsql-grid-clone-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("notes.sqlite");
        let setup = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
            .await
            .unwrap();
        sqlx::query("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT, qty INTEGER)").execute(&setup).await.unwrap();
        sqlx::query("INSERT INTO items (id, name, qty) VALUES (1, '甲', 3), (2, '乙', NULL)").execute(&setup).await.unwrap();
        setup.close().await;
        let service = std::sync::Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")));
        service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
        let table = TableRef { connection_id: "notes".into(), database: "main".into(), schema: String::new(), table: "items".into(), engine: "sqlite".into(), include_foreign_keys: false };
        let schema = schema_from_dto(&crate::application::grid::describe(&service, &table).await.unwrap()).unwrap();
        let page = crate::application::grid::page(
            &service,
            &PageRequest { table, filters: Vec::new(), sort: None, offset: 0, limit: 10, preview_bytes: 1024, search: None, filter_expression: None },
        )
        .await
        .unwrap();
        let mut grid = SharedGrid::new();
        grid.target = GridTarget { connection_id: "notes".into(), database: "main".into(), table: "items".into(), engine: "sqlite".into(), ..GridTarget::default() };
        let columns = columns_from_schema(&schema, true);
        grid.replace_fetched(columns.clone(), rows_from_page(&columns, &page), 0, Some(2), false, Some(schema));
        assert!(grid.writable());
        grid.select(0, 1, false);
        assert_eq!(grid.stage_clone(), Ok(()));
        let preview = grid.open_preview().unwrap();
        assert_eq!(preview.len(), 1);
        assert!(!preview[0].contains("\"id\""), "{preview:?}");
        grid.cancel_preview();
        grid.close_preview();
        let original = vec![(1, "甲".to_owned(), Some(3)), (2, "乙".to_owned(), None)];
        assert_eq!(item_rows(&database).await, original, "取消预览后库里不变");
        grid.open_preview().unwrap();
        let request = grid.confirm_request().unwrap();
        let report = crate::application::grid::commit(&service, &request, true).await.unwrap();
        assert!(report.failed.is_none(), "{:?}", report.failed.as_ref().map(|item| item.message.clone()));
        grid.apply_commit(&report);
        assert!(!grid.uncommitted());
        assert_eq!(item_rows(&database).await, vec![(1, "甲".to_owned(), Some(3)), (2, "乙".to_owned(), None), (3, "甲".to_owned(), Some(3))]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staged_counts_revert_one_cell_or_row_and_sql_stays_off_previews() {
        let mut grid = people("sqlite", 2);
        assert_eq!(grid.stage_text(0, 1, Some("改".into())), Gate::Writable);
        // 没有选中行：新增行插在顶部，原来的两行各往下挪一格。
        assert_eq!(grid.stage_insert(), Gate::Writable);
        assert_eq!(grid.rows.iter().position(|row| row.inserted), Some(0));
        assert_eq!(grid.stage_delete(2), Gate::Writable);
        let summary = grid.staged_summary();
        assert_eq!((summary.inserts, summary.updates, summary.deletes), (1, 1, 1));
        assert_eq!(grid.cell_dirty_state(1, 1), CellDirty::Updated);
        assert_eq!(grid.cell_dirty_state(2, 0), CellDirty::Deleted);
        let inserted = grid.rows.iter().position(|row| row.inserted).expect("新增行");
        assert_eq!(grid.cell_dirty_state(inserted, 1), CellDirty::Inserted);
        let id = SharedGrid::row_id(&grid, 1).unwrap().to_owned();
        assert!(grid.revert_cell(&id, 1));
        assert_eq!(grid.cell_label(1, 1), "名1");
        assert_eq!(grid.staged_summary().updates, 0);
        assert!(!grid.revert_cell(&id, 1));
        let next = grid.next_staged_cell().expect("还有暂存");
        grid.select(next.0, next.1, false);
        let row_id = SharedGrid::row_id(&grid, next.0).unwrap().to_owned();
        assert!(grid.revert_row(&row_id));
        grid.discard_all_staged();
        assert_eq!(grid.staged_count(), 0);
        assert!(grid.next_staged_cell().is_none());

        let mut grid = people("sqlite", 1);
        grid.select(0, 1, false);
        let select_sql = grid.select_statement();
        assert!(select_sql.starts_with("SELECT * FROM people WHERE "), "{select_sql}");
        assert!(select_sql.contains("id = 1"), "{select_sql}");
        let update_sql = grid.update_statement();
        assert!(update_sql.starts_with("UPDATE people SET name = "), "{update_sql}");
        assert!(update_sql.contains("WHERE "), "{update_sql}");
        assert!(!select_sql.contains('\u{1}') && !update_sql.contains('\u{1}'));
        assert_eq!(grid.stage_text(0, 1, Some("改".into())), Gate::Writable);
        let staged = grid.update_statement();
        assert!(staged.contains("name = '改'"), "{staged}");

        let envelope = format!("\u{1}t:5000:{}", "z".repeat(8));
        let mut wide = SharedGrid::new();
        wide.load_local(
            vec![column("id", "integer", true, false), column("body", "text", false, false)],
            vec![GridRow {
                id: "1".into(),
                values: vec![Some("1".into()), Some(envelope.clone())],
                located: true,
                locator: vec![("id".into(), Some("1".into()))],
                inserted: false,
            }],
            Some(1),
            Some(schema_from_parts("sqlite", "", "notes", "table", vec![column_of("id", "integer", true), column_of("body", "text", false)], vec!["id".to_owned()]).unwrap()),
        );
        wide.select(0, 1, false);
        assert!(wide.needs_full(0, 1));
        assert!(wide.select_statement().is_empty(), "预览不能写进 SELECT");
        assert!(wide.update_statement().is_empty(), "预览不能写进 UPDATE");

        let mut json_grid = SharedGrid::new();
        json_grid.load_local(
            vec![column("id", "integer", true, false), column("payload", "jsonb", false, false)],
            vec![GridRow {
                id: "1".into(),
                values: vec![Some("1".into()), Some("{\"ok\":true}".into())],
                located: true,
                locator: vec![("id".into(), Some("1".into()))],
                inserted: false,
            }],
            Some(1),
            Some(schema_from_parts("sqlite", "", "docs", "table", vec![column_of("id", "integer", true), column_of("payload", "jsonb", false)], vec!["id".to_owned()]).unwrap()),
        );
        assert_eq!(json_grid.stage_text(0, 1, Some("{".into())), Gate::Validation);
        assert_eq!(json_grid.overlay_message(0, 1), "JSON 不合法，不能写回");
        assert!(json_grid.open_preview().is_err(), "非法 JSON 不进预览");
        assert_eq!(type_abbr("jsonb"), "JSON");
        assert_eq!(type_abbr("timestamp"), "TS");
        assert_eq!(type_abbr("bytea"), "BLOB");
        json_grid.set_foreign_keys(vec![ForeignKeyInfo {
            name: "fk".into(),
            columns: vec!["payload".into()],
            ref_schema: String::new(),
            ref_table: "other".into(),
            ref_columns: vec!["id".into()],
        }]);
        let header = json_grid.column_header(1).unwrap();
        assert!(header.foreign && header.abbr == "JSON");
        assert!(json_grid.column_header(0).unwrap().primary);
    }
}

/// 千分位分组：12345 → "12,345"。
pub fn group_digits(value: i64) -> String {
    let digits = value.unsigned_abs().to_string();
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if value < 0 { format!("-{out}") } else { out }
}

#[cfg(test)]
mod width_estimate_tests {
    use super::*;

    fn column(name: &str, type_name: &str, primary: bool) -> GridColumn {
        GridColumn { name: name.to_owned(), type_name: type_name.to_owned(), nullable: true, primary, unique: false, auto: false, width: 140.0, editable: false, ..GridColumn::default() }
    }

    /// 首屏估宽：短数字列收窄，邮箱/时间戳放得下，超长文本封顶，NULL 按字面宽度算。
    #[test]
    fn first_widths_follow_content_within_bounds() {
        let flag = estimate_width(&column("vip", "INTEGER", false), [Some("0"), Some("1")].into_iter());
        assert!(flag < 100.0, "短数字列不占默认宽度：{flag}");
        let email = estimate_width(&column("email", "TEXT", false), [Some("user1200@example.com")].into_iter());
        assert!(email >= 20.0 * 7.4, "邮箱整段放得下：{email}");
        let huge = estimate_width(&column("note", "TEXT", false), [Some("x".repeat(500).as_str())].into_iter());
        assert_eq!(huge, COLUMN_AUTO_MAX_WIDTH);
        let empty = estimate_width(&column("c", "", false), std::iter::empty());
        assert_eq!(empty, 64.0, "没有数据时不小于最小宽度");
        let cjk = estimate_width(&column("city", "TEXT", false), [Some("上海市浦东新区张江高科")].into_iter());
        let ascii = estimate_width(&column("city", "TEXT", false), [Some("abcdefghijk")].into_iter());
        assert!(cjk > ascii, "全角字符按一个字宽：{cjk} vs {ascii}");
    }

    /// 用户调过的列宽按列名保留，不被估宽覆盖；新出现的列才估宽。
    #[test]
    fn merged_widths_keep_user_sizes() {
        let previous = vec![GridColumn { width: 333.0, ..column("email", "TEXT", false) }];
        let rows = vec![GridRow { id: "1".into(), values: vec![Some("a@b.c".into()), Some("1".into())], located: false, locator: Vec::new(), inserted: false }];
        let merged = merge_widths(&previous, vec![column("email", "TEXT", false), column("id", "INTEGER", true)], &rows);
        assert_eq!(merged[0].width, 333.0);
        assert!(merged[1].width < 140.0);
    }

    #[test]
    fn query_columns_with_number_values_align_right() {
        let mut grid = SharedGrid::new();
        grid.show_query_sheet(
            "select city, count(*) as orders, sum(amount) as total from orders group by city",
            vec!["city".into(), "orders".into(), "total".into()],
            vec![
                vec![Some("Paris".into()), Some("4000".into()), Some("2047243.12".into())],
                vec![None, Some("4000".into()), Some("2006277.07".into())],
            ],
            false,
            Some(2),
        );
        let numeric: Vec<bool> = (0..3).map(|column| grid.column_header(column).unwrap().numeric).collect();
        assert_eq!(numeric, vec![false, true, true]);
    }

    #[test]
    fn numeric_detection_is_conservative() {
        assert!(numeric_type("numeric(10,2)"));
        assert!(numeric_type("BIGINT"));
        assert!(!numeric_type("boolean"));
        assert!(!numeric_type("varchar(20)"));
        assert!(looks_numeric("-12.5"));
        assert!(looks_numeric("0.25"));
        assert!(!looks_numeric("007"), "前导零的编号按文本处理");
        assert!(!looks_numeric("12 apples"));
        assert!(!looks_numeric("inf"));
    }
}


/// 筛选来源模型（R13）：可视化草稿、SQL 草稿、各自 dirty 与唯一已应用来源。
#[cfg(test)]
mod filter_model_tests {
    use super::*;

    fn row_of(id: &str, values: Vec<Option<&str>>) -> GridRow {
        GridRow {
            id: id.to_owned(),
            values: values.into_iter().map(|value| value.map(str::to_owned)).collect(),
            located: true,
            locator: vec![("id".to_owned(), Some(id.to_owned()))],
            inserted: false,
        }
    }

    fn customers() -> SharedGrid {
        let schema = schema_from_parts(
            "postgres",
            "public",
            "customers",
            "table",
            vec![column_of("id", "integer", true), column_of("name", "text", false)],
            vec!["id".to_owned()],
        )
        .unwrap();
        let mut grid = SharedGrid::new();
        let columns = columns_from_schema(&schema, true);
        let rows = vec![
            row_of("1", vec![Some("1"), Some("甲")]),
            row_of("2", vec![Some("2"), Some("乙")]),
            row_of("3", vec![Some("3"), Some("丙")]),
        ];
        grid.load_local(columns, rows, Some(3), Some(schema));
        grid.target = GridTarget {
            connection_id: "conn".into(),
            connection_name: "本地".into(),
            database: "db".into(),
            schema: "public".into(),
            table: "customers".into(),
            engine: "postgres".into(),
            environment: "dev".into(),
        };
        grid.set_target_live(true);
        grid
    }

    #[test]
    fn switching_modes_generates_sql_and_keeps_both_drafts() {
        let mut grid = customers();
        grid.set_filter_full("id", "gt", "1", "", "");
        assert_eq!(grid.filters().len(), 1);
        assert_eq!(grid.applied_source(), FilterSource::Visual);
        // 切到 SQL：用 compile_where 生成可审阅表达式，切换本身不读取也不改来源。
        assert!(grid.switch_filter_mode(FilterMode::Sql).is_ok());
        assert_eq!(grid.filter_mode(), FilterMode::Sql);
        assert_eq!(grid.filter_sql(), "id > 1");
        assert_eq!(grid.applied_source(), FilterSource::Visual, "切换不应用");
        assert_eq!(grid.filters().len(), 1, "可视化草稿还在");
        // 未改过的生成结果可以回可视化。
        assert!(grid.switch_filter_mode(FilterMode::Visual).is_ok());
        assert_eq!(grid.filter_mode(), FilterMode::Visual);
        assert_eq!(grid.filter_sql(), "id > 1", "SQL 草稿不被清空");
        // 手写 SQL 无法反向映射：保留文本并说明原因。
        assert!(grid.switch_filter_mode(FilterMode::Sql).is_ok());
        grid.set_filter_sql("id > 1 AND name IS NOT NULL");
        let refused = grid.switch_filter_mode(FilterMode::Visual).unwrap_err();
        assert_eq!(refused, i18n::text(Locale::ZhCn, "grid.filter.sqlUnmapped"));
        assert_eq!(grid.filter_mode(), FilterMode::Sql, "仍是 SQL 形态");
        assert_eq!(grid.filter_sql(), "id > 1 AND name IS NOT NULL");
        assert_eq!(grid.filter_hint().map(str::to_owned), Some(refused));
        // 清空表达式之后可以回到可视化。
        grid.set_filter_sql("");
        assert!(grid.switch_filter_mode(FilterMode::Visual).is_ok());
    }

    #[test]
    fn pending_sql_replaces_the_source_only_after_a_successful_read() {
        let mut grid = customers();
        assert!(grid.switch_filter_mode(FilterMode::Sql).is_ok());
        grid.set_filter_sql("id > 1");
        assert!(grid.apply_filters(true).is_ok());
        // 还没落地：请求用 pending，来源仍是可视化。
        assert!(grid.has_pending_filter());
        assert!(grid.unapplied_filters());
        let request = grid.page_request().unwrap();
        assert!(request.filters.is_empty(), "同一时刻只有一种来源");
        assert_eq!(request.filter_expression.as_deref(), Some("id > 1"));
        assert_eq!(grid.applied_source(), FilterSource::Visual);
        // 读取成功才替换来源并清 dirty。
        grid.commit_applied_filter();
        assert_eq!(grid.applied_source(), FilterSource::Sql);
        assert_eq!(grid.applied_expression().as_deref(), Some("id > 1"));
        assert!(!grid.unapplied_filters());
        assert!(!grid.has_pending_filter());
        // 读取失败：丢掉 pending，草稿和来源都保留，可以再试。
        grid.set_filter_sql("id > 2");
        assert!(grid.apply_filters(true).is_ok());
        grid.discard_pending_filter();
        assert_eq!(grid.applied_source(), FilterSource::Sql);
        assert_eq!(grid.applied_expression().as_deref(), Some("id > 1"), "上次条件还在");
        assert_eq!(grid.filter_sql(), "id > 2", "草稿还在");
        assert!(grid.unapplied_filters(), "改动仍是未应用");
    }

    #[test]
    fn applied_condition_has_exactly_one_source() {
        let mut grid = customers();
        grid.set_filter_full("id", "gt", "1", "", "");
        let (filters, expression) = grid.applied_condition().unwrap();
        assert_eq!(filters.len(), 1);
        assert!(expression.is_none());
        // 切到 SQL 只换编辑形态：来源仍是可视化条件集。
        assert!(grid.switch_filter_mode(FilterMode::Sql).is_ok());
        grid.set_filter_sql("\"name\" = '甲'");
        assert!(grid.apply_filters(true).is_ok());
        // pending 期间屏幕上的行仍是上一次已应用条件的结果，导出也取这一份。
        let (filters, expression) = grid.applied_condition().unwrap();
        assert_eq!(filters.len(), 1, "pending 不改变已应用来源");
        assert!(expression.is_none());
        grid.commit_applied_filter();
        let (filters, expression) = grid.applied_condition().unwrap();
        assert!(filters.is_empty(), "SQL 来源不再带可视化条件");
        assert_eq!(expression.as_deref(), Some("\"name\" = '甲'"));
        // 与分页请求逐项一致：两者不能各算一套。
        let request = grid.page_request().unwrap();
        assert_eq!((filters, expression), (request.filters, request.filter_expression));
    }

    #[test]
    fn refused_or_unavailable_sql_keeps_the_input_and_the_old_source() {
        let mut grid = customers();
        grid.set_filter_full("id", "gt", "1", "", "");
        assert_eq!(grid.loaded_len(), 2);
        assert!(grid.switch_filter_mode(FilterMode::Sql).is_ok());
        grid.set_filter_sql("id = 1; DROP TABLE customers");
        let refused = grid.apply_filters(true).unwrap_err();
        assert!(refused.contains("分号"), "{refused}");
        assert_eq!(grid.filter_error(), Some(refused.as_str()));
        assert_eq!(grid.filter_sql(), "id = 1; DROP TABLE customers", "草稿不被清掉");
        assert_eq!(grid.applied_source(), FilterSource::Visual);
        assert_eq!(grid.loaded_len(), 2, "旧结果还在");
        let request = grid.page_request().unwrap();
        assert_eq!(request.filters.len(), 1, "上一次应用的可视化条件仍是来源");
        assert!(request.filter_expression.is_none());

        // 没有可重读的表时直接拒绝，不假装筛过。
        let mut offline = customers();
        offline.set_target_live(false);
        assert!(offline.switch_filter_mode(FilterMode::Sql).is_err());
        assert_eq!(offline.filter_mode(), FilterMode::Visual);
        offline.set_target_live(true);
        assert!(offline.switch_filter_mode(FilterMode::Sql).is_ok());
        offline.set_target_live(false);
        offline.set_filter_sql("id > 1");
        assert_eq!(offline.apply_filters(false).unwrap_err(), i18n::text(Locale::ZhCn, "grid.filter.sqlOffline"));
    }

    #[test]
    fn query_results_refuse_server_side_sql_filtering_with_a_reason() {
        let mut grid = customers();
        grid.mode = GridMode::Query;
        assert_eq!(grid.sql_block(), Some("grid.filter.sqlQueryOnly"));
        let reason = grid.switch_filter_mode(FilterMode::Sql).unwrap_err();
        assert_eq!(reason, i18n::text(Locale::ZhCn, "grid.filter.sqlQueryOnly"));
        assert_eq!(grid.filter_mode(), FilterMode::Visual);
        // 已读取行的本地筛选照旧：结构化条件仍然能在本页生效。
        grid.set_filter_full("name", "eq", "乙", "", "");
        assert_eq!(grid.loaded_len(), 1);
        assert_eq!(grid.applied_source(), FilterSource::Visual);
    }

    #[test]
    fn applied_expression_decides_emptiness_and_local_filtering() {
        let mut grid = customers();
        assert!(grid.switch_filter_mode(FilterMode::Sql).is_ok());
        grid.set_filter_sql("id > 9");
        assert!(grid.apply_filters(true).is_ok());
        grid.commit_applied_filter();
        // 服务器已经按表达式筛过：本地不再套用可视化条件，行集合不动。
        assert_eq!(grid.loaded_len(), 3);
        grid.clear_filters();
        assert_eq!(grid.applied_source(), FilterSource::Visual);
        assert!(grid.applied_expression().is_none());
        assert_eq!(grid.filter_sql(), "");
        assert_eq!(grid.loaded_len(), 3);
    }

    /// 只有读取真的带着的条件才免去本地筛选：读取途中新加的、断开后新加的、续读时才带上的都不算。
    #[test]
    fn only_conditions_the_read_carried_skip_the_local_filter() {
        let ids = |grid: &SharedGrid| grid.rows.iter().map(|row| row.id.clone()).collect::<Vec<_>>();
        let land = |grid: &mut SharedGrid| {
            let rows = vec![row_of("1", vec![Some("1"), Some("Ann")]), row_of("2", vec![Some("2"), Some("ANN")])];
            let (columns, schema) = (grid.columns.clone(), grid.schema.clone());
            grid.commit_applied_filter();
            grid.replace_fetched(columns, rows, 0, None, true, schema);
        };
        let mut grid = customers();
        grid.set_filter("name", "eq", "ann");
        grid.apply_filters(true).unwrap();
        grid.note_read();
        land(&mut grid);
        assert_eq!(ids(&grid), ["1", "2"], "数据库认定相等的行都在");
        // 断开后再加一条：只能本地筛，且只筛这一条。
        grid.set_filter("id", "eq", "2");
        grid.apply_filters(false).unwrap();
        assert_eq!(ids(&grid), ["2"]);
        // 重新连上后续读带着两条，先前那批行仍没按第二条筛过。
        grid.note_read();
        grid.append_page(vec![row_of("5", vec![Some("5"), Some("ann")])], None, false);
        assert_eq!(ids(&grid), ["2"]);

        // 读取发出以后、落地之前条件变了：落地的行没有按新条件筛过。
        let mut grid = customers();
        grid.note_read();
        grid.set_filter("name", "eq", "ANN");
        land(&mut grid);
        assert_eq!(ids(&grid), ["2"]);
        // 查询结果只在本地筛：规则不变。
        grid.show_query_sheet("SELECT name FROM customers", vec!["name".into()], vec![vec![Some("Ann".into())], vec![Some("ANN".into())]], false, None);
        grid.set_filter("name", "eq", "ANN");
        grid.apply_filters(false).unwrap();
        assert_eq!(grid.loaded_len(), 1);
    }

    /// SQL 条件的读取还没回来就换回等价的可视化条件：整页替换和续读落地的行都是数据库筛好的，不在本地重筛。
    #[test]
    fn switching_back_during_a_sql_read_keeps_the_rows_the_database_chose() {
        let ids = |grid: &SharedGrid| grid.rows.iter().map(|row| row.id.clone()).collect::<Vec<_>>();
        let land = |grid: &mut SharedGrid| {
            let rows = vec![row_of("1", vec![Some("1"), Some("Ann")]), row_of("2", vec![Some("2"), Some("ANN")])];
            let (columns, schema) = (grid.columns.clone(), grid.schema.clone());
            grid.commit_applied_filter();
            grid.replace_fetched(columns, rows, 0, None, true, schema);
        };
        let start = || {
            let mut grid = customers();
            grid.set_filter("name", "eq", "ann");
            grid.apply_filters(true).unwrap();
            grid.note_read();
            land(&mut grid);
            grid.switch_filter_mode(FilterMode::Sql).unwrap();
            grid.apply_filters(true).unwrap();
            grid.note_read();
            grid
        };
        // 第一次按 SQL 读取的途中换回。
        let mut grid = start();
        grid.switch_filter_mode(FilterMode::Visual).unwrap();
        land(&mut grid);
        assert_eq!((ids(&grid), grid.applied_source()), (vec!["1".to_owned(), "2".to_owned()], FilterSource::Visual));

        // SQL 已生效，刷新的途中换回；随后续读。
        let mut grid = start();
        land(&mut grid);
        assert_eq!(grid.applied_source(), FilterSource::Sql);
        grid.note_read();
        grid.switch_filter_mode(FilterMode::Visual).unwrap();
        land(&mut grid);
        assert_eq!(ids(&grid), ["1", "2"]);
        grid.switch_filter_mode(FilterMode::Sql).unwrap();
        grid.apply_filters(true).unwrap();
        grid.note_read();
        land(&mut grid);
        grid.note_read();
        grid.switch_filter_mode(FilterMode::Visual).unwrap();
        grid.append_page(vec![row_of("5", vec![Some("5"), Some("aNN")])], None, false);
        assert_eq!(ids(&grid), ["1", "2", "5"]);

        // 手写的表达式不等价：不能当成按可视化条件筛过。
        let mut grid = start();
        land(&mut grid);
        grid.set_filter_sql("id > 0");
        grid.apply_filters(true).unwrap();
        grid.note_read();
        land(&mut grid);
        assert_eq!(grid.applied_source(), FilterSource::Sql);
        grid.set_filter_sql("");
        grid.switch_filter_mode(FilterMode::Visual).unwrap();
        grid.apply_filters(false).unwrap();
        assert!(ids(&grid).is_empty(), "只剩本地判断，没有与 ann 逐字相同的行");
    }

    #[test]
    fn type_abbr_distinguishes_varchar_from_text_and_query_results_keep_driver_types() {
        assert_eq!(type_abbr("varchar(64)"), "VARCHAR");
        assert_eq!(type_abbr("character varying(128)"), "VARCHAR");
        assert_eq!(type_abbr("nvarchar(50)"), "NVARCHAR");
        assert_eq!(type_abbr("char(8)"), "CHAR");
        assert_eq!(type_abbr("longtext"), "TEXT");
        assert_eq!(type_abbr("bigint unsigned"), "BIGINT");
        assert_eq!(type_abbr("decimal(10,2)"), "DECIMAL");
        assert_eq!(type_abbr("datetime"), "DATETIME");
        assert_eq!(type_abbr("timestamp with time zone"), "TS");

        let mut grid = SharedGrid::new();
        grid.show_query_sheet_typed(
            "SELECT id, driver_name, score FROM workshop_driver_ranking",
            vec!["id".into(), "driver_name".into(), "score".into()],
            vec!["bigint".into(), "varchar(64)".into(), "decimal(10,2)".into()],
            vec![vec![Some("1".into()), Some("张三".into()), Some("98.50".into())]],
            false,
            None,
        );
        let cols: Vec<_> = grid.columns.iter().map(|c| c.type_name.as_str()).collect();
        assert_eq!(cols, vec!["bigint", "varchar(64)", "decimal(10,2)"]);
    }

    #[test]
    fn column_order_reorders_visible_columns_tracks_frozen_and_resets() {
        let schema = schema_from_parts(
            "sqlite",
            "",
            "people",
            "table",
            vec![column_of("id", "integer", true), column_of("name", "text", false), column_of("note", "text", false)],
            vec!["id".to_owned()],
        )
        .unwrap();
        let columns = columns_from_schema(&schema, true);
        let rows = vec![
            GridRow {
                id: "1".into(),
                values: vec![Some("1".into()), Some("甲".into()), Some("a".into())],
                located: true,
                locator: vec![("id".into(), Some("1".into()))],
                inserted: false,
            },
            GridRow {
                id: "2".into(),
                values: vec![Some("2".into()), Some("乙".into()), Some("b".into())],
                located: true,
                locator: vec![("id".into(), Some("2".into()))],
                inserted: false,
            },
        ];
        let mut grid = SharedGrid::new();
        grid.load_local(columns, rows, Some(2), Some(schema));
        assert_eq!(grid.visible_columns(), vec![0, 1, 2]);
        assert!(!grid.has_custom_column_order());
        assert!(!grid.can_move_column(0, -1));
        assert!(grid.can_move_column(0, 1));
        assert!(grid.move_column(2, -1));
        assert_eq!(grid.visible_columns(), vec![0, 2, 1]);
        assert!(grid.has_custom_column_order());

        // 键盘左右移动按重排后的可见列顺序走。
        grid.select(0, 0, false);
        grid.move_key("right", false);
        assert_eq!(grid.focus_cell(), Some((0, 2)));
        grid.move_key("right", false);
        assert_eq!(grid.focus_cell(), Some((0, 1)));
        grid.move_key("left", false);
        assert_eq!(grid.focus_cell(), Some((0, 2)));

        // 冻结边界按显示位置计算。
        assert!(grid.freeze_to(2));
        assert_eq!(grid.frozen_count(), 2);
        // 隐藏冻结边界列时，边界退到重排后左边最近的可见列（0）。
        assert!(grid.hide_column(2));
        assert_eq!(grid.frozen_column(), Some(0));
        assert_eq!(grid.frozen_count(), 1);
        assert!(grid.show_all_columns());
        assert!(grid.reset_column_order());
        assert_eq!(grid.visible_columns(), vec![0, 1, 2]);
        assert!(!grid.has_custom_column_order());

        // 撤销格/行可用态判定。
        assert!(!grid.can_revert_cell("1", 1));
        assert!(!grid.can_revert_row("1"));
        assert_eq!(grid.stage_text_by_id("1", 1, Some("新值".into())), Gate::Writable);
        assert!(grid.can_revert_cell("1", 1));
        assert!(!grid.can_revert_cell("1", 2));
        assert!(grid.can_revert_row("1"));
        assert!(!grid.can_revert_row("2"));
    }
}

#[cfg(test)]
mod selection_performance_tests {
    use super::*;

    #[test]
    fn rectangle_counts_match_cell_enumeration_with_overlaps_holes_and_clipping() {
        let mut seed = 7u64;
        let mut next = || { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1); (seed >> 32) as usize % 12 };
        for _ in 0..200 {
            let regions: Vec<_> = (0..4).map(|_| rect_of((next(), next()), (next(), next()))).collect();
            let holes: Vec<_> = (0..3).map(|_| rect_of((next(), next()), (next(), next()))).collect();
            let expected = (0..9).flat_map(|r| (0..7).map(move |c| (r, c)))
                .filter(|&(r, c)| regions.iter().any(|rect| rect_has(*rect, r, c)) && !holes.iter().any(|rect| rect_has(*rect, r, c))).count();
            assert_eq!(selected_cell_count(&regions, &holes, 9, 7), expected, "{regions:?} / {holes:?}");
        }
    }

    #[test]
    fn billion_cell_selection_counts_without_allocating_per_cell() {
        assert_eq!(selected_cell_count(&[(0, 0, 999_999, 999)], &[], 1_000_000, 1000), 1_000_000_000);
        assert_eq!(selected_cell_count(&[(0, 0, 999_999, 999)], &[(0, 0, 499_999, 499)], 1_000_000, 1000), 750_000_000);
    }
}

/// R1–R3：新增行与修改行同走覆盖层、INSERT 只含显式赋值的列、提交前校验、写入失败可重试、
/// 改动条与标签的待提交判定一致。
#[cfg(test)]
mod submit_tests {
    use super::*;
    use crate::grid::commands::{FailedDto, StepDto};

    fn col(name: &str, type_name: &str, nullable: bool) -> Column {
        Column { name: name.to_owned(), type_name: type_name.to_owned(), nullable, ..Column::default() }
    }

    fn accounts() -> SharedGrid {
        let columns = vec![
            Column { primary: true, unique: true, auto: true, ..col("id", "int", false) },
            col("code", "varchar(4)", false),
            col("name", "varchar(10)", true),
            Column { default: Some("0".to_owned()), ..col("qty", "int", false) },
            col("born", "datetime", true),
            col("price", "decimal(5,2)", true),
        ];
        let schema = schema_from_parts("mysql", "", "accounts", "table", columns, vec!["id".to_owned()]).unwrap();
        let mut grid = SharedGrid::new();
        grid.target.engine = "mysql".into();
        grid.target.connection_id = "shop".into();
        grid.target.database = "shop".into();
        grid.target.table = "accounts".into();
        let row = GridRow {
            id: "1".into(),
            values: vec![Some("1".into()), Some("A1".into()), Some("甲".into()), Some("3".into()), None, Some("1.00".into())],
            located: true,
            locator: vec![("id".into(), Some("1".into()))],
            inserted: false,
        };
        grid.load_local(columns_from_schema(&schema, true), vec![row], Some(1), Some(schema));
        grid
    }

    fn report(applied: &[&str], failed: Option<(&str, &str)>) -> CommitDto {
        CommitDto {
            applied: applied
                .iter()
                .map(|id| StepDto { id: (*id).to_owned(), sql: String::new(), label: String::new(), affected: Some(1) })
                .collect(),
            affected_rows: applied.len() as u64,
            failed: failed.map(|(id, message)| FailedDto {
                id: id.to_owned(),
                sql: "INSERT INTO accounts (code) VALUES ('A1')".into(),
                label: String::new(),
                message: message.to_owned(),
                error: crate::grid::database_failure_info("INSERT INTO accounts (code) VALUES ('A1')", message),
            }),
            pending_ids: Vec::new(),
            rolled_back: false,
            rule: String::new(),
            effect: crate::transaction::TransactionEffect::Unchanged,
            transaction: None,
            applied_not_committed: false,
            committed: true,
        }
    }

    fn consistent(grid: &SharedGrid) {
        assert_eq!(grid.staged_summary().total() > 0, grid.uncommitted(), "改动条与标签的待提交标记必须同一判定");
    }

    fn new_row(grid: &mut SharedGrid) -> String {
        assert_eq!(grid.stage_insert(), Gate::Writable);
        grid.rows.iter().find(|row| row.inserted).map(|row| row.id.clone()).unwrap()
    }

    #[test]
    fn new_row_cells_show_what_was_typed_and_insert_only_assigned_columns() {
        let mut grid = accounts();
        let row_id = new_row(&mut grid);
        let row = grid.row_index(&row_id).unwrap();
        assert_eq!(grid.stage_text_by_id(&row_id, 1, Some("B2".into())), Gate::Writable);
        assert_eq!(grid.stage_text_by_id(&row_id, 4, None), Gate::Writable, "显式 NULL 也算赋值");
        // 单元格显示的就是输入的值，而不是 NULL。
        assert_eq!(grid.cell_label(row, 1), "B2");
        assert_eq!(grid.cell_kind_at(row, 4), CellKind::Null);
        assert_eq!(grid.cell_label(row, 3), "默认: 0", "没碰过的默认列仍交给数据库");
        let sql = grid.open_preview().unwrap();
        assert_eq!(sql, vec!["INSERT INTO accounts (code, born) VALUES ('B2', NULL)".to_owned()]);
        // 提交集合与预览同源：只带显式赋值的两列。
        let request = grid.confirm_request().unwrap();
        let columns: Vec<&str> = request.changes[0].values.iter().map(|value| value.column.as_str()).collect();
        assert_eq!(columns, vec!["code", "born"]);
        // 撤销最后一步：born 回到未赋值，INSERT 里随之消失。
        assert!(grid.undo_last_stage());
        let sql = grid.open_preview().unwrap();
        assert_eq!(sql, vec!["INSERT INTO accounts (code) VALUES ('B2')".to_owned()]);
        consistent(&grid);
    }

    #[test]
    fn required_columns_block_the_preview_until_filled() {
        let mut grid = accounts();
        let row_id = new_row(&mut grid);
        let problems = grid.submit_problems();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].kind, ProblemKind::Required);
        assert_eq!(problems[0].column, 1);
        assert!(problems[0].message.contains("code"), "{}", problems[0].message);
        assert_eq!(grid.check_submit(), 1);
        assert_eq!(grid.staged_summary().invalid, 1);
        let row = grid.row_index(&row_id).unwrap();
        assert!(grid.cell_issue(row, Some(1)).is_some(), "必填格画红框并给出原因");
        grid.select(row, 0, false);
        assert_eq!(grid.next_problem_cell(), Some((row, 1)), "可以定位到问题格");
        // 填上之后问题自动消失，改动条不再显示问题数。
        assert_eq!(grid.stage_text_by_id(&row_id, 1, Some("C3".into())), Gate::Writable);
        assert_eq!(grid.staged_summary().invalid, 0);
        assert!(grid.cell_issue(row, Some(1)).is_none());
        assert!(grid.problems().is_empty());
        consistent(&grid);
    }

    #[test]
    fn explicit_null_types_length_and_precision_are_checked_before_submit() {
        let mut grid = accounts();
        // 修改行：把 NOT NULL 列显式设为 NULL。
        assert_eq!(grid.stage_text_by_id("1", 1, None), Gate::Writable);
        // VARCHAR(10) 超长、DATETIME 非法、DECIMAL(5,2) 整数位超出。
        assert_eq!(grid.stage_text_by_id("1", 2, Some("一二三四五六七八九十一".into())), Gate::Writable);
        assert_eq!(grid.stage_text_by_id("1", 4, Some("2024-13-45 99:00".into())), Gate::Writable);
        assert_eq!(grid.stage_text_by_id("1", 5, Some("1234.5".into())), Gate::Writable);
        // INT 列非数字在暂存时就被拦下，也算一处问题。
        assert_eq!(grid.stage_text_by_id("1", 3, Some("abc".into())), Gate::Validation);
        let problems = grid.submit_problems();
        let kinds: Vec<(usize, ProblemKind)> = problems.iter().map(|item| (item.column, item.kind)).collect();
        assert_eq!(
            kinds,
            vec![(1, ProblemKind::NotNull), (2, ProblemKind::Length), (3, ProblemKind::Invalid), (4, ProblemKind::Temporal), (5, ProblemKind::Precision)]
        );
        assert!(problems[1].message.contains("10"), "{}", problems[1].message);
        assert!(problems[3].message.contains("2024-13-45"), "{}", problems[3].message);
        // 被拦下的修改仍算未提交：改动条与标签一致。
        consistent(&grid);
        assert_eq!(grid.staged_summary().blocked, 1);
        // 合法写法都通过：长度正好、日期规整、精度内。
        assert_eq!(grid.stage_text_by_id("1", 1, Some("ABCD".into())), Gate::Writable);
        assert_eq!(grid.stage_text_by_id("1", 2, Some("一二三四五六七八九十".into())), Gate::Writable);
        assert_eq!(grid.stage_text_by_id("1", 4, Some("2024-02-29 10:00:00".into())), Gate::Writable);
        assert_eq!(grid.stage_text_by_id("1", 5, Some("-999.999".into())), Gate::Writable);
        assert_eq!(grid.stage_text_by_id("1", 3, Some("7".into())), Gate::Writable);
        assert!(grid.submit_problems().is_empty(), "{:?}", grid.submit_problems());
    }

    #[test]
    fn declared_sizes_cover_char_binary_and_decimal() {
        let zh = Locale::ZhCn;
        assert_eq!(check_declared_size(zh, "char(2)", "abc").map(|item| item.0), Some(ProblemKind::Length));
        assert!(check_declared_size(zh, "character varying(3)", "汉字三").is_none());
        assert_eq!(check_declared_size(zh, "varbinary(2)", "0x010203").map(|item| item.0), Some(ProblemKind::Length));
        assert!(check_declared_size(zh, "binary(2)", "0x0102").is_none());
        assert_eq!(check_declared_size(zh, "decimal(4,2)", "123").map(|item| item.0), Some(ProblemKind::Precision));
        assert!(check_declared_size(zh, "numeric(4,2)", "12.345").is_none(), "小数位由数据库舍入");
        assert!(check_declared_size(zh, "decimal(10)", "0001234567890").is_none(), "前导零不计");
        assert!(check_declared_size(zh, "varchar(max)", "x").is_none());
        assert!(check_declared_size(zh, "text", "x").is_none());
    }

    #[test]
    fn a_rejected_insert_stays_retryable_and_the_preview_explains_the_failure() {
        let mut grid = accounts();
        assert_eq!(grid.stage_text_by_id("1", 2, Some("乙".into())), Gate::Writable);
        let row_id = new_row(&mut grid);
        assert_eq!(grid.stage_text_by_id(&row_id, 1, Some("A1".into())), Gate::Writable);
        grid.open_preview().unwrap();
        let request = grid.confirm_request().unwrap();
        let ids: Vec<String> = request.changes.iter().map(|change| change.id.clone()).collect();
        assert_eq!(ids.len(), 2);
        let (update_id, insert_id) = (ids[0].clone(), ids[1].clone());
        // 修改成功、新增违反唯一约束：成功部分移出，失败的留着、标红，预览保持打开并写明语句与错误。
        grid.apply_commit(&report(&[&update_id], Some((&insert_id, "Duplicate entry 'A1' for key 'code'"))));
        assert!(grid.preview_open(), "失败时预览保持打开");
        let failure = grid.commit_error().cloned().expect("失败说明");
        assert!(failure.message.contains("Duplicate"));
        assert!(failure.statement.as_deref().is_some_and(|sql| sql.starts_with("INSERT")));
        assert!(!failure.nothing_written());
        assert_eq!(grid.preview_sql().len(), 1, "已成功的修改不再出现在预览里");
        assert!(grid.preview_sql()[0].starts_with("INSERT"));
        let row = grid.row_index(&row_id).unwrap();
        assert!(grid.cell_issue(row, Some(1)).is_some_and(|text| text.contains("Duplicate")), "失败行标红并给出原因");
        let summary = grid.staged_summary();
        assert_eq!((summary.inserts, summary.updates, summary.failed), (1, 0, 1));
        consistent(&grid);
        // 修正后再提交：失败标记清除，同一条 INSERT 带新值。
        assert_eq!(grid.stage_text_by_id(&row_id, 1, Some("Z9".into())), Gate::Writable);
        assert!(!grid.preview_open() && grid.commit_error().is_none(), "修改后预览按新暂存重建");
        assert_eq!(grid.staged_summary().failed, 0);
        assert_eq!(grid.open_preview().unwrap(), vec!["INSERT INTO accounts (code) VALUES ('Z9')".to_owned()]);
        let retry = grid.confirm_request().unwrap();
        grid.apply_commit(&report(&[&retry.changes[0].id], None));
        assert!(!grid.preview_open());
        assert!(!grid.uncommitted(), "全部写入后不再有待提交修改");
        assert_eq!(grid.staged_summary().total(), 0);
        consistent(&grid);
    }

    #[test]
    fn a_written_insert_stays_visible_as_a_plain_row_until_the_page_is_reread() {
        let mut grid = accounts();
        let before = grid.loaded_len();
        let row_id = new_row(&mut grid);
        assert_eq!(grid.stage_text_by_id(&row_id, 1, Some("N1".into())), Gate::Writable);
        assert_eq!(grid.stage_text_by_id(&row_id, 2, Some("新人".into())), Gate::Writable);
        grid.open_preview().unwrap();
        let request = grid.confirm_request().unwrap();
        grid.apply_commit(&report(&[&request.changes[0].id], None));
        // 写入成功后这一行不能从网格里消失：它以普通行显示用户赋的值，不再算待提交。
        assert_eq!(grid.loaded_len(), before + 1, "新增的行写入后仍在网格里");
        let row = grid.row_index(&row_id).expect("写入的行仍可定位到显示位置");
        assert_eq!(grid.cell_label(row, 1), "N1");
        assert_eq!(grid.cell_label(row, 2), "新人");
        assert!(!grid.rows[row].inserted, "不再是待提交的新增");
        assert!(!grid.uncommitted());
        assert_eq!(grid.staged_summary().total(), 0);
        consistent(&grid);
        // 表模式随后的重读用数据库里的真实行换掉它。
        let columns = grid.columns.clone();
        let schema = grid.schema.clone();
        let reread = vec![GridRow { id: "9".into(), values: vec![Some("9".into()), Some("N1".into()), Some("新人".into()), Some("0".into()), None, None], located: true, locator: vec![("id".into(), Some("9".into()))], inserted: false }];
        grid.replace_fetched(columns, reread, 0, Some(1), false, schema);
        assert!(grid.row_index(&row_id).is_none(), "重读后由数据库里的行取代");
        assert_eq!(grid.cell_label(0, 3), "0", "默认值是数据库给的");
    }

    #[test]
    fn a_partial_failure_says_where_the_earlier_statements_landed() {
        let partial = |not_committed: bool, committed: bool| {
            let mut grid = accounts();
            assert_eq!(grid.stage_text_by_id("1", 2, Some("乙".into())), Gate::Writable);
            let row_id = new_row(&mut grid);
            assert_eq!(grid.stage_text_by_id(&row_id, 1, Some("A1".into())), Gate::Writable);
            grid.open_preview().unwrap();
            let ids: Vec<String> = grid.confirm_request().unwrap().changes.iter().map(|change| change.id.clone()).collect();
            let mut dto = report(&[&ids[0]], Some((&ids[1], "Duplicate entry")));
            dto.applied_not_committed = not_committed;
            dto.committed = committed;
            grid.apply_commit(&dto);
            grid.commit_error().cloned().expect("失败说明").written
        };
        // 手动事务：已执行的语句还在事务里，文案提醒提交事务。
        let manual = partial(true, false);
        assert_eq!(manual, WrittenScope::InTransaction(1));
        assert_eq!(manual.text_key().0, "grid.preview.partlyInTransaction");
        assert!(i18n::text(Locale::ZhCn, manual.text_key().0).contains("提交事务"));
        // 自动提交：已写入并生效。
        assert_eq!(partial(false, true), WrittenScope::Committed(1));
        // 事务状态无法确认：不假装已提交或仍在事务中。
        assert_eq!(partial(false, false), WrittenScope::Unconfirmed(1));
        let keys = crate::i18n::catalog_keys();
        for key in ["grid.preview.nothingWritten", "grid.preview.partlyCommitted", "grid.preview.partlyInTransaction", "grid.preview.partlyUnconfirmed"] {
            assert!(keys.contains(&key), "{key}");
        }
    }

    #[test]
    fn a_first_write_with_unknown_outcome_is_not_reported_as_nothing_written() {
        for message in [
            "connection closed",
            "An established connection was aborted by the software in your host machine. (os error 10053)",
            "unexpected end of input",
        ] {
            let mut grid = accounts();
            assert_eq!(grid.stage_text_by_id("1", 2, Some("乙".into())), Gate::Writable);
            grid.open_preview().unwrap();
            let id = grid.confirm_request().unwrap().changes[0].id.clone();
            let mut dto = report(&[], Some((&id, message)));
            dto.committed = false;
            grid.apply_commit(&dto);
            let failure = grid.commit_error().cloned().expect("失败说明");
            assert_eq!(
                failure.written,
                WrittenScope::Unconfirmed(0),
                "首条写入在连接中断/未识别传输错误后结果未知，不能按 applied 为空推断未写入：{message}"
            );
            assert!(!failure.nothing_written());
            assert_eq!(failure.row_id.as_deref(), Some("1"), "失败关联到暂存行");
            assert_eq!(failure.column.as_deref(), Some("name"), "一次列修改失败关联到具体列");
            assert_eq!(
                failure.error.as_ref().map(|error| error.write_outcome),
                Some(crate::error_info::WriteOutcome::Unknown),
                "{message}"
            );
            assert!(grid.preview_open(), "未知结果保留暂存与预览，等待核对而不是盲目重试");
            assert_eq!(grid.staged_summary().failed, 1);
        }
    }

    #[test]
    fn a_transaction_level_rejection_keeps_every_edit_and_the_preview_open() {
        let mut grid = accounts();
        assert_eq!(grid.stage_text_by_id("1", 2, Some("乙".into())), Gate::Writable);
        grid.open_preview().unwrap();
        grid.keep_failure("事务已中止");
        assert!(grid.preview_open());
        assert_eq!(grid.commit_error().map(|failure| failure.nothing_written()), Some(true));
        assert_eq!(grid.gate_at(0, 2), Some(Gate::Writable), "未写入任何数据：修改原样可重试");
        assert!(grid.confirm_request().is_ok(), "直接再次确认即可重试");
        grid.cancel_preview();
        assert!(grid.commit_error().is_none());
        consistent(&grid);
    }
    /// docker/compose.yaml 的 MySQL：只填必填列的新增行能写入（其余列交给默认值），
    /// 违反唯一约束时修改保留、预览说明原因，修正后再次提交成功。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires the MySQL service in docker/compose.yaml"]
    async fn mysql_live_required_only_insert_and_retry_after_unique_violation() {
        use crate::connections::model::{ConnectionDraft, Engine as ConnEngine, Secret, SecretInput, TlsMode};
        use mysql_async::prelude::Queryable;

        let port: u16 = std::env::var("RILLSQL_MYSQL_PORT").ok().and_then(|value| value.parse().ok()).unwrap_or(3306);
        let table = format!("grid_t1_{}", uuid::Uuid::new_v4().simple());
        let opts = mysql_async::OptsBuilder::default()
            .ip_or_hostname("127.0.0.1")
            .tcp_port(port)
            .user(Some("rillsql"))
            .pass(Some("rillsql"))
            .db_name(Some("rillsql"));
        let mut admin = mysql_async::Conn::new(opts).await.unwrap_or_else(|error| panic!("MySQL 夹具不可用（端口 {port}）: {error}"));
        admin
            .query_drop(format!(
                "CREATE TABLE `{table}` (id INT AUTO_INCREMENT PRIMARY KEY, code VARCHAR(8) NOT NULL UNIQUE, note VARCHAR(20) NULL, \
                 qty INT NOT NULL DEFAULT 0, created DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP)"
            ))
            .await
            .unwrap();

        let dir = std::env::temp_dir().join(format!("rillsql-grid-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let service = crate::connections::Service::new_for_test(dir.join("connections.sqlite"));
        let mut draft = ConnectionDraft::blank(ConnEngine::Mysql);
        draft.id = Some("mysql".into());
        draft.name = "mysql".into();
        draft.host = "127.0.0.1".into();
        draft.port = port.to_string();
        draft.tls_mode = TlsMode::Off;
        draft.save_password = false;
        draft.username = "rillsql".into();
        draft.database = "rillsql".into();
        service.save(draft, SecretInput::default()).await.unwrap();
        let opened = service.open("mysql", SecretInput { password: Some(Secret::new("rillsql")), ..Default::default() }).await.unwrap();
        assert!(opened.connected, "{:?}", opened.report);

        let reference = TableRef {
            connection_id: "mysql".into(),
            database: "rillsql".into(),
            schema: String::new(),
            table: table.clone(),
            engine: "mysql".into(),
            include_foreign_keys: false,
        };
        let schema = schema_from_dto(&crate::application::grid::describe(&service, &reference).await.unwrap()).unwrap();
        let mut grid = SharedGrid::new();
        grid.target = GridTarget {
            connection_id: "mysql".into(),
            connection_name: "mysql".into(),
            database: "rillsql".into(),
            table: table.clone(),
            engine: "mysql".into(),
            environment: "dev".into(),
            ..GridTarget::default()
        };
        grid.load_local(columns_from_schema(&schema, true), Vec::new(), Some(0), Some(schema));
        let code = grid.column_names().iter().position(|name| name == "code").unwrap();

        // 只填必填列：校验通过，INSERT 只含 code，默认值列交给数据库。
        let first = new_row(&mut grid);
        assert_eq!(grid.check_submit(), 1, "code 必填");
        assert_eq!(grid.stage_text_by_id(&first, code, Some("A1".into())), Gate::Writable);
        assert_eq!(grid.check_submit(), 0);
        let sql = grid.open_preview().unwrap();
        assert_eq!(sql.len(), 1);
        assert!(sql[0].contains("(code) VALUES ('A1')"), "{sql:?}");
        let commit = crate::application::grid::commit(&service, &grid.confirm_request().unwrap(), true).await.unwrap();
        assert!(commit.failed.is_none(), "{:?}", commit.failed.as_ref().map(|failed| failed.message.clone()));
        grid.apply_commit(&commit);
        assert!(!grid.uncommitted() && !grid.preview_open());

        // 同一个 code 再插一次：唯一约束拒绝，修改保留、预览保持打开并说明原因。
        let second = new_row(&mut grid);
        assert_eq!(grid.stage_text_by_id(&second, code, Some("A1".into())), Gate::Writable);
        grid.open_preview().unwrap();
        let rejected = crate::application::grid::commit(&service, &grid.confirm_request().unwrap(), true).await.unwrap();
        assert!(rejected.failed.is_some(), "唯一约束应当拒绝");
        grid.apply_commit(&rejected);
        assert!(grid.preview_open());
        assert!(grid.commit_error().is_some_and(|failure| failure.message.contains("Duplicate")), "{:?}", grid.commit_error());
        assert!(grid.uncommitted());
        consistent(&grid);
        // 修正后再提交成功。
        assert_eq!(grid.stage_text_by_id(&second, code, Some("A2".into())), Gate::Writable);
        grid.open_preview().unwrap();
        let retried = crate::application::grid::commit(&service, &grid.confirm_request().unwrap(), true).await.unwrap();
        assert!(retried.failed.is_none(), "{:?}", retried.failed.as_ref().map(|failed| failed.message.clone()));
        grid.apply_commit(&retried);
        assert!(!grid.uncommitted() && !grid.preview_open());

        let rows: Vec<(String, i32)> = admin.query(format!("SELECT code, qty FROM `{table}` ORDER BY code")).await.unwrap();
        assert_eq!(rows, vec![("A1".to_owned(), 0), ("A2".to_owned(), 0)], "默认值由数据库填入");

        // 与库中相等但写法不同的值（qty 0 写成 "00"、DECIMAL 12.50 写成 "12.5"）：MySQL 报告 0 行改变，
        // 行已由 expect_one 确认命中，不能当成“影响 0 行”失败。
        admin.query_drop(format!("ALTER TABLE `{table}` ADD COLUMN amount DECIMAL(10,2) NOT NULL DEFAULT 12.50")).await.unwrap();
        let id: i64 = admin.query_first(format!("SELECT id FROM `{table}` WHERE code = 'A1'")).await.unwrap().unwrap();
        let value = |column: &str, value: &str| ValueArg { column: column.into(), value: Some(value.into()), resolved: false };
        let unchanged = crate::grid::commands::CommitRequest {
            table: reference.clone(),
            changes: vec![ChangeArg {
                id: format!("u:{id}"),
                kind: "update".into(),
                sets: vec![value("qty", "00"), value("amount", "12.5")],
                locator: vec![value("id", &id.to_string())],
                values: Vec::new(),
            }],
            preview_bytes: crate::grid::DEFAULT_PREVIEW_BYTES as u64,
        };
        let same = crate::application::grid::commit(&service, &unchanged, true).await.unwrap();
        assert!(same.failed.is_none(), "{:?}", same.failed.as_ref().map(|failed| failed.message.clone()));
        assert_eq!(same.applied.len(), 1);
        admin.query_drop(format!("DROP TABLE `{table}`")).await.unwrap();
        let _ = admin.disconnect().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
