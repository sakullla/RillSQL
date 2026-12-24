//! 查询标签的生命周期。执行、补全和 lint 都带任务 id / 代次；载入只替换草稿。

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::application::tasks::{TaskBoard, TaskOutcome, TaskToken};
use crate::i18n::Locale;
use crate::catalog::{ConnectionBody, ObjectKind};
use crate::connections::model::Engine;
use crate::connections::Service;

use super::assist::{
    self, CatalogObject, ColumnMeta, CompletionEntry, CompletionSource, LintFinding, MetadataState, OutlineItem, RunPick, RunScope, TextResult,
    TreeObject, VariableInput,
};
use super::complete;
use super::cancel::CancelPhase;
use super::commands::{self, BatchState, RunDto, StartRequest, StatementState};
use super::exec::{AutoRewrite, ErrorAt, LiveDriver, StatementDriver};
use super::title;

/// 词频表上限；超出时按次数与名称稳定截断。
const FREQUENCY_LIMIT: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub tab_id: String,
    pub token: TaskToken,
    pub version: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub connection_id: String,
    pub connection_name: String,
    pub database: String,
    pub engine: String,
    pub schema: String,
    pub environment: String,
    /// 连接时读到的服务器版本说明；执行计划据此选择格式。未连接或没有读到时为 None。
    pub server_version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatementView {
    pub sql: String,
    /// 驱动实际发出的语句（带读取上限的改写文本）。没有改写或没有执行时为 None。
    /// 它只用于展示"实际执行了什么"，定位和错误标记始终换算回草稿里的 sql。
    pub sent_sql: Option<String>,
    /// 执行前对这条语句做的自动改写（读取上限）；用户手写 LIMIT 且不超过上限时为 None。
    pub rewrite: Option<AutoRewrite>,
    /// 自动插入/替换的位置在草稿里的字节偏移；草稿对不上时为 None，不伪造位置。
    /// 它只是"改写发生在哪"的说明性元数据，不参与定位：失败语句的位置与标记仍由 error_mark 决定。
    pub rewrite_anchor: Option<usize>,
    pub status: String,
    pub message: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    /// 结果因为读取上限被截断；查询结果据此提供“加载更多”。
    pub truncated: bool,
    pub affected: Option<u64>,
    /// 这一条语句自己的耗时（毫秒）；执行中、被取消或没有执行时为 None。
    pub elapsed_ms: Option<u64>,
    /// 驱动报出的错误位置，相对这一条语句。
    pub error_at: Option<ErrorAt>,
    /// 驱动给出的结构化错误码（如 PostgreSQL 的 SQLSTATE）；没有时为 None。
    pub error_code: Option<String>,
    /// 失败语句的共享诊断材料（来源/类别/原始消息/码/位置/detail/hint/写入结果）；
    /// 成功、等待或纯本地原因时为 None。界面优先使用这一份结构化诊断。
    pub error: Option<crate::error_info::ErrorInfo>,
    /// 这条语句在发起执行时草稿里的字节范围；对不上草稿时为 None，不猜位置。
    pub range: Option<(usize, usize)>,
    /// 失败语句在草稿里的错误标记：有驱动位置时给偏移或行，没有时整条语句标错。
    pub error_mark: Option<ErrorMark>,
    /// 同一条语句返回的第几个结果集（从 0 起）/ 共几个；只有多结果集（存储过程）时有值。
    /// 序号大于 0 的是同一条语句的后续结果集：与前一个共享草稿范围，不占新的语句位置。
    pub result_set: Option<(usize, usize)>,
}

impl StatementView {
    /// 结果状态统一在界面/Desk 边界解析成类型化枚举；未知字符串归入 `Unrecognized`，
    /// 不会被任何 `== Ok` 的成功分支误判。
    pub fn state(&self) -> StatementState {
        StatementState::from_wire(&self.status)
    }
}

/// 失败语句在草稿里的位置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorMark {
    /// 草稿里的字节偏移（驱动给的是字符位置，已换算）。
    Offset(usize),
    /// 草稿里从 0 开始的行号。
    Line(usize),
    /// 驱动没有给位置（如 SQLite）：整条语句的 range 标错。
    Statement,
}

/// 消息页里的一条执行记录：按执行顺序，每条语句一条；整次执行失败或被取消时补一条整体记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    /// 这条记录对应的稳定语句序号（从 0 开始，按语句而不是物理结果页计数）；
    /// 整次执行的失败/取消记录为 None。
    pub statement: Option<usize>,
    /// 这条语句的第几个结果集 / 共几个；单结果集语句为 None。
    pub result_set: Option<(usize, usize)>,
    /// 物理结果页索引（与 `StatementView` 页签一一对应）；整次运行记录为 None。
    pub page: Option<usize>,
    pub sql: String,
    /// 实际执行过的语句（被自动改写时与 sql 不同）；消息页据此展示改写后的语句。
    pub sent_sql: Option<String>,
    /// 执行前的自动改写；没有改写时为 None，消息页不附加说明。
    pub rewrite: Option<AutoRewrite>,
    /// ok / error / skipped / cancelled / unknown，与结果状态同一套写法。
    pub status: String,
    /// 有结果集时读取到的行数。
    pub rows: Option<usize>,
    pub affected: Option<u64>,
    pub elapsed_ms: Option<u64>,
    /// 错误或说明文本；成功语句为空。
    pub message: String,
}

impl LogEntry {
    pub fn state(&self) -> StatementState {
        StatementState::from_wire(&self.status)
    }

    pub fn failed(&self) -> bool {
        self.state() == StatementState::Error
    }

    pub fn is_unknown(&self) -> bool {
        self.state().is_unknown()
    }
}

/// 一次批次取消请求的持久摘要：批次进入取消请求或终态后保留，供界面显示
/// 服务器确认、失败原因、当前语句已完成与后续未发送；不提前覆盖批次终态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CancelSummary {
    /// 是否由本地发出过取消请求（含尚未拿到运行 id 的早期请求）。
    pub requested: bool,
    pub phase: CancelPhase,
    pub message: String,
    pub via_ssh: bool,
    pub fresh_channel: bool,
    /// 批次终态；仍在执行/取消中时为 None。
    pub terminal: Option<BatchState>,
    /// 未发送的后续语句数（按语句计数，不把多结果集页误算成多条）。
    pub not_sent: usize,
    /// 取消请求到达时当前语句已经完成（终态保留成功，后续语句未执行）。
    pub current_completed: bool,
}

impl CancelSummary {
    pub fn from_parts(
        local_requested: bool,
        phase: CancelPhase,
        message: String,
        via_ssh: bool,
        fresh_channel: bool,
        batch: BatchState,
        results: &[StatementView],
    ) -> Option<Self> {
        let active = local_requested || phase.is_active() || batch == BatchState::Cancelled;
        if !active {
            return None;
        }
        let logical: Vec<&StatementView> = results
            .iter()
            .filter(|view| view.result_set.is_none_or(|(at, _)| at == 0))
            .collect();
        let not_sent = logical.iter().filter(|view| view.state() == StatementState::Skipped).count();
        let interrupted = logical.iter().any(|view| {
            matches!(view.state(), StatementState::Cancelled | StatementState::Error | StatementState::Unknown | StatementState::Unrecognized)
        });
        let terminal = batch.is_terminal().then_some(batch);
        let current_completed = local_requested && batch == BatchState::Done && phase != CancelPhase::Failed && !interrupted;
        Some(Self {
            requested: local_requested || phase.is_active(),
            phase,
            message,
            via_ssh,
            fresh_channel,
            terminal,
            not_sent,
            current_completed,
        })
    }

    pub fn confirmed(&self) -> bool {
        self.phase.is_confirmed()
    }

    pub fn failed(&self) -> bool {
        self.phase.is_failed()
    }

    pub fn pending(&self) -> bool {
        self.terminal.is_none()
    }
}

/// 右侧对象面板的内容：光标处标识符解析出的目录对象及其列。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectInfo {
    pub schema: String,
    pub name: String,
    pub kind: String,
    pub comment: String,
    pub columns: Vec<ColumnMeta>,
    /// 光标落在某一列上时是这一列的名字。
    pub column: Option<String>,
}

/// 被固定的结果：自己保留一份结果快照，之后的执行不替换它，只能手动关闭。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedResult {
    pub id: u64,
    /// 固定时它是第几次执行（标签内从 1 开始）的第几条结果（从 0 开始）。
    pub run: u64,
    /// 这条固定结果所属的逻辑语句序号（多结果集页共享同一个语句号）。
    pub statement: usize,
    /// 固定时它在物理结果页里的下标（用于同批去重与上下文，不当作语句号展示）。
    pub page: usize,
    pub view: StatementView,
    /// 固定时草稿里这条语句的原文。变量替换对齐时 `view.sql` 是替换后的发送文本，
    /// 而 `view.range` 指向草稿原位；固定结果动作据此确认范围仍对应同一条草稿语句。
    pub draft_sql: Option<String>,
    pub column_types: Vec<String>,
    /// 产生这份结果的那次执行用的目标（连接/库/模式）。显示固定结果时按它绑定表格，
    /// 不跟着标签之后切换的库走；来源无法证明（外部写入的结果）时为 None，表格按未定位只读处理。
    pub target: Option<Target>,
    /// 固定时这条语句在同一批结果里的自动标题（同批重名带语句序号）。
    /// 它是执行时快照的一部分，之后的编辑或新执行都不会改写；自定义标题清空后回到它。
    pub auto_title: Option<String>,
    /// 用户给这个固定页签起的名字；没有时用上面那份自动标题，识别不出操作时才是“固定 n · 结果 m”。
    pub custom_title: Option<String>,
}

impl PinnedResult {
    /// 当前草稿在固定快照的语句范围上仍是固定时那条原文（含变量占位符的草稿侧原文）。
    pub fn range_matches_draft(&self, text: &str) -> bool {
        let Some((start, end)) = self.view.range else {
            return false;
        };
        let Some(expected) = self.draft_sql.as_deref() else {
            return false;
        };
        start < end && end <= text.len() && text.get(start..end) == Some(expected)
    }
}

/// 结果区当前显示的是哪一页：当前结果、某个固定结果，或消息页。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResultView {
    #[default]
    Current,
    Pinned(u64),
    Messages,
}

/// 物理结果页下标对应的逻辑语句序号（多结果集页沿用同一逻辑语句号）。
pub fn logical_statement_index(results: &[StatementView], page: usize) -> Option<usize> {
    if page >= results.len() {
        return None;
    }
    let mut next_statement = 0usize;
    let mut current_statement = 0usize;
    for (index, view) in results.iter().enumerate() {
        let continuation = view.result_set.is_some_and(|(at, _)| at > 0);
        let statement = if continuation {
            current_statement
        } else {
            let logical = next_statement;
            next_statement = next_statement.saturating_add(1);
            current_statement = logical;
            logical
        };
        if index == page {
            return Some(statement);
        }
    }
    None
}

/// 一批最终结果对应的消息记录。语句序号按逻辑语句计数；同一语句的后续结果集
/// 沿用同一条语句序号并带上 `result_set`，同时保留物理结果页索引供 UI 定位。
pub fn log_entries(results: &[StatementView]) -> Vec<LogEntry> {
    let mut out = Vec::with_capacity(results.len());
    let mut next_statement = 0usize;
    let mut current_statement = 0usize;
    for (page, view) in results.iter().enumerate() {
        let continuation = view.result_set.is_some_and(|(at, _)| at > 0);
        let statement = if continuation {
            current_statement
        } else {
            let index = next_statement;
            next_statement = next_statement.saturating_add(1);
            current_statement = index;
            index
        };
        out.push(statement_log(statement, page, view));
    }
    out
}

/// 只保留已经到达终态的语句/结果页记录，供运行中消息页展示已完成的部分。
fn finished_log_entries(results: &[StatementView]) -> Vec<LogEntry> {
    log_entries(results)
        .into_iter()
        .filter(|entry| entry.state().is_terminal())
        .collect()
}

fn statement_log(statement: usize, page: usize, view: &StatementView) -> LogEntry {
    LogEntry {
        statement: Some(statement),
        result_set: view.result_set,
        page: Some(page),
        sql: view.sql.clone(),
        sent_sql: view.sent_sql.clone(),
        rewrite: view.rewrite.clone(),
        status: view.status.clone(),
        rows: (!view.columns.is_empty()).then_some(view.rows.len()),
        affected: view.affected,
        elapsed_ms: view.elapsed_ms,
        message: view.message.clone(),
    }
}

/// 发起执行时这批 SQL 在草稿里的位置：from 是 pick 在草稿里的起点，sql 是实际送出的文本。
#[derive(Clone, Debug, PartialEq, Eq)]
struct RunOrigin {
    /// 草稿里这次执行对应的文本及其起点。
    from: usize,
    sql: String,
    /// 实际送出的文本；变量替换后与 sql 不同。
    sent: String,
    engine: String,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
struct PendingSend {
    sql: String,
    pick: RunPick,
    /// confirm_variables 替换后的文本；随后按它发起的执行仍对应原来的 pick。
    confirmed: Option<String>,
}

/// 等待风险确认的这批 SQL；确认过的那一次执行按 confirmed 里的文本放行。
#[derive(Clone, Debug)]
struct PendingRisk {
    /// 原样的待执行 SQL（变量替换后）。
    prompt: RiskPrompt,
    sql: String,
    pick: RunPick,
    /// 用户确认要执行的文本；与本次 pick 相同就跳过再次确认。
    confirmed: Option<String>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
struct TabState {
    id: String,
    title: String,
    draft: String,
    selection: (usize, usize),
    head: usize,
    version: u64,
    target: Option<Target>,
    running: bool,
    cancelled: bool,
    executed: bool,
    /// 最近一次成功送达的 SQL。关闭守卫据此判断草稿是否“已执行”。
    executed_sql: Option<String>,
    running_draft: Option<String>,
    token: Option<TaskToken>,
    run_id: Option<String>,
    results: Vec<StatementView>,
    result_column_types: Vec<Vec<String>>,
    status: String,
    lint: Vec<LintFinding>,
    completions: Vec<CompletionEntry>,
    outline: Vec<OutlineItem>,
    outline_stamp: Option<(u64, u64, String)>,
    pending: Option<PendingSend>,
    /// 执行前风险确认：有值时执行停在这里，等用户确认或取消。
    pending_risk: Option<PendingRisk>,
    provider: bool,
    note: String,
    statement: usize,
    /// 最近一次发起执行的位置；结果回来时据此把错误位置换算到草稿。
    run_origin: Option<RunOrigin>,
    /// 最近一次发起执行时的目标；结果写进 results 时随之记到 results_target。
    run_target: Option<Target>,
    /// 当前 results 来自哪个目标。外部写入或已清空时为 None（来源无法证明）。
    results_target: Option<Target>,
    /// results 是否来自最近一次发起的执行；发起时置假，收到它的快照后置真。
    results_fresh: bool,
    /// 已接收过终态快照的票据；同一票据的迟到/重复快照不能覆盖终态，新批次清除。
    terminal_token: Option<TaskToken>,
    /// 最近一次取消请求的摘要；新批次清除。
    cancel_summary: Option<CancelSummary>,
    /// 固定的结果；之后的执行不替换，只能手动关闭。
    pinned: Vec<PinnedResult>,
    /// 最近一次执行的消息记录；每次发起执行时清空，只保留当前这一批。
    log: Vec<LogEntry>,
    /// 这一批消息之前清空过几次（即这是第几次执行的记录）。
    log_batch: u64,
    result_view: ResultView,
    /// 已完成的执行次数；固定结果记下自己来自哪一次。
    run_seq: u64,
    pin_seq: u64,
}

/// 从一个查询台取出、准备放进另一个的标签：草稿、选区、结果、固定结果与消息都在里面。
pub struct DetachedTab(TabState);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenLink {
    pub id: String,
    pub name: String,
    pub engine: String,
    pub databases: Vec<String>,
    pub environment: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftLink {
    pub applied: String,
    pub editor: String,
    pub dirty: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DraftSync {
    Pull,
    Push(String),
    Same,
}

#[allow(dead_code)]
pub struct Desk {
    tabs: Vec<TabState>,
    active: Option<String>,
    seq: u64,
    objects: Vec<TreeObject>,
    /// 补全专用的完整对象清单（按连接+库整库读取，不受资源管理器分页影响）。
    known_objects: HashMap<(String, String), Vec<TreeObject>>,
    known_order: std::collections::VecDeque<(String, String)>,
    completion_revision: u64,
    catalog_revision: u64,
    /// 按连接/库/模式/表记住的列及其元数据；同一个表名在不同模式里不互相覆盖。
    columns: HashMap<String, Vec<ColumnMeta>>,
    /// 按连接/库/模式/表记住的对象注释；读不到注释的对象不在表里。
    comments: HashMap<String, String>,
    /// 已读到的真实外键，带连接/库/模式身份。
    foreign_keys: Vec<assist::ForeignKey>,
    /// 本地标识符词频：只参与同分排序，不保存 SQL 文本。
    frequency: HashMap<String, u32>,
    databases: Vec<String>,
    links: Vec<OpenLink>,
    environments: HashMap<String, String>,
    executions: u32,
    loads: u32,
    view_gen: u64,
    idle_note: String,
    tree_error: String,
    /// 每次执行读取的行数上限；来自设置 page_size，默认 100。
    page_size: u64,
}

#[allow(dead_code)]
impl Desk {
    pub fn new() -> Self {
        Self {
            tabs: Vec::new(),
            active: None,
            seq: 0,
            objects: Vec::new(),
            known_objects: HashMap::new(),
            known_order: std::collections::VecDeque::new(),
            completion_revision: 0,
            catalog_revision: 0,
            columns: HashMap::new(),
            comments: HashMap::new(),
            foreign_keys: Vec::new(),
            frequency: HashMap::new(),
            databases: Vec::new(),
            links: Vec::new(),
            environments: HashMap::new(),
            executions: 0,
            loads: 0,
            view_gen: 0,
            idle_note: String::new(),
            tree_error: String::new(),
            page_size: 100,
        }
    }

    /// 查询结果读取的行数上限；设置 page_size 下发到这里。
    pub fn page_size(&self) -> u64 {
        self.page_size
    }

    pub fn set_page_size(&mut self, size: u64) {
        self.page_size = size.max(1);
    }

    pub fn executions(&self) -> u32 {
        self.executions
    }

    pub fn loads(&self) -> u32 {
        self.loads
    }

    pub fn active_id(&self) -> Option<&str> {
        self.active.as_deref()
    }

    pub fn draft(&self) -> String {
        self.active_tab().map(|tab| tab.draft.clone()).unwrap_or_default()
    }

    pub fn version(&self) -> u64 {
        self.active_tab().map(|tab| tab.version).unwrap_or(0)
    }

    pub fn executed(&self) -> bool {
        self.active_tab().is_some_and(|tab| tab.executed)
    }

    pub fn running_ids(&self) -> Vec<String> {
        self.tabs.iter().filter(|tab| tab.running).map(|tab| tab.id.clone()).collect()
    }

    pub fn active_running(&self) -> bool {
        self.active_tab().is_some_and(|tab| tab.running)
    }

    /// 只读展示借用当前结果，刷新标题和状态时不复制整份单元格数据。
    pub fn results(&self) -> &[StatementView] {
        self.active_tab().map(|tab| tab.results.as_slice()).unwrap_or_default()
    }

    pub fn status(&self) -> String {
        self.active_tab().map(|tab| tab.status.clone()).unwrap_or_default()
    }

    /// 当前标签的类型化批次状态；没有活动标签或空闲时按未识别处理，
    /// 不落入成功/完成分支。
    pub fn batch_state(&self) -> BatchState {
        self.active_tab().map(|tab| BatchState::from_wire(&tab.status)).unwrap_or(BatchState::Unrecognized)
    }

    pub fn cancel_summary(&self) -> Option<CancelSummary> {
        self.active_tab().and_then(|tab| tab.cancel_summary.clone())
    }

    pub fn cancel_summary_of(&self, id: &str) -> Option<CancelSummary> {
        self.tabs.iter().find(|tab| tab.id == id).and_then(|tab| tab.cancel_summary.clone())
    }

    /// 票据是否仍是这个标签当前绑定的运行（token + 标签存在）。
    pub fn ticket_current(&self, id: &str, token: TaskToken) -> bool {
        self.tabs.iter().any(|tab| tab.id == id && tab.token == Some(token) && tab.terminal_token != Some(token))
    }

    pub fn objects(&self) -> &[TreeObject] {
        &self.objects
    }

    pub fn databases(&self) -> &[String] {
        &self.databases
    }

    pub fn target(&self) -> Option<Target> {
        self.active_tab().and_then(|tab| tab.target.clone())
    }

    pub fn outline(&self) -> Vec<OutlineItem> {
        self.active_tab().map(|tab| tab.outline.clone()).unwrap_or_default()
    }

    pub fn completions(&self) -> Vec<CompletionEntry> {
        self.active_tab().map(|tab| tab.completions.clone()).unwrap_or_default()
    }

    pub fn lint(&self) -> Vec<LintFinding> {
        self.active_tab().map(|tab| tab.lint.clone()).unwrap_or_default()
    }

    pub fn variables(&self) -> Vec<VariableInput> {
        self.active_tab()
            .and_then(|tab| tab.pending.as_ref())
            .map(|pending| assist::find_variables(&pending.sql))
            .unwrap_or_default()
    }

    /// 当前标签等待确认的风险语句；没有等待确认时为 None。
    pub fn pending_risks(&self) -> Option<RiskPrompt> {
        self.active_tab()
            .and_then(|tab| tab.pending_risk.as_ref())
            .map(|pending| pending.prompt.clone())
    }

    /// 某个标签是否在等待风险确认（不论是否为当前标签）：标签栏与标签列表据此标出。
    pub fn tab_awaits_risk(&self, id: &str) -> bool {
        self.tabs.iter().any(|tab| tab.id == id && tab.pending_risk.is_some())
    }

    pub fn tab_awaits_batch_decision(&self, id: &str) -> bool {
        self.tabs.iter().any(|tab| tab.id == id && BatchState::from_wire(&tab.status) == BatchState::AwaitingDecision)
    }

    /// 这个标签最近一次执行停在需要人看或人决定的地方：批次暂停、失败、取消、跳过或结果未知。
    pub fn tab_needs_attention(&self, id: &str) -> bool {
        self.tabs.iter().find(|tab| tab.id == id).is_some_and(|tab| {
            let batch = BatchState::from_wire(&tab.status);
            batch == BatchState::AwaitingDecision
                || (!tab.running
                    && (batch.is_failed()
                        || tab.cancelled
                        || tab.cancel_summary.is_some()
                        || tab.results.iter().any(|view| view.state() != StatementState::Ok)))
        })
    }

    pub fn has_tab(&self, id: &str) -> bool {
        self.tabs.iter().any(|tab| tab.id == id)
    }

    pub fn tab_ids(&self) -> Vec<String> {
        self.tabs.iter().map(|tab| tab.id.clone()).collect()
    }

    /// 外壳改了已有查询标签的连接或库（从首页/对象树/历史再次打开、续接动作补上库）：
    /// 编辑器跟上外壳，不再停在旧库上。外壳没给出连接、或给的库为空时不动现有目标。
    pub fn follow_target(&mut self, id: &str, target: Option<Target>) -> bool {
        let Some(next) = target.filter(|target| !target.connection_id.is_empty()) else {
            return false;
        };
        let Some(tab) = self.tab_mut(id) else {
            return false;
        };
        let changed = match tab.target.as_ref() {
            None => true,
            Some(current) => {
                current.connection_id != next.connection_id
                    || (!next.database.is_empty() && current.database != next.database)
            }
        };
        if !changed {
            return false;
        }
        let same = tab.target.as_ref().filter(|current| current.connection_id == next.connection_id);
        let environment = same.map(|current| current.environment.clone()).unwrap_or_default();
        let server_version = same.and_then(|current| current.server_version.clone());
        let database = next.database.clone();
        tab.target = Some(Target { environment, schema: String::new(), server_version, ..next });
        if tab.target.as_ref().is_some_and(|target| target.environment.is_empty()) {
            let connection = tab.target.as_ref().map(|target| target.connection_id.clone()).unwrap_or_default();
            let environment = self.environment_of(&connection);
            if let Some(target) = self.tab_mut(id).and_then(|tab| tab.target.as_mut()) {
                target.environment = environment;
            }
        }
        self.remember_database(&database);
        self.view_gen = self.view_gen.saturating_add(1);
        true
    }

    pub fn import_tab(&mut self, id: &str, draft: &str, target: Option<Target>) {
        if self.has_tab(id) {
            if let Some(tab) = self.tab_mut(id) {
                if tab.target.is_none() {
                    tab.target = target;
                }
            }
            return;
        }
        self.tabs.push(TabState {
            id: id.to_owned(),
            title: id.to_owned(),
            draft: draft.to_owned(),
            selection: (0, 0),
            head: 0,
            version: 1,
            target,
            running: false,
            cancelled: false,
            executed: false,
            executed_sql: None,
            running_draft: None,
            token: None,
            run_id: None,
            results: Vec::new(),
            result_column_types: Vec::new(),
            status: String::new(),
            lint: Vec::new(),
            completions: Vec::new(),
            outline: Vec::new(),
            outline_stamp: None,
            pending: None,
            pending_risk: None,
            provider: true,
            note: String::new(),
            statement: 0,
            run_origin: None,
            run_target: None,
            results_target: None,
            results_fresh: false,
            terminal_token: None,
            cancel_summary: None,
            pinned: Vec::new(),
            log: Vec::new(),
            log_batch: 0,
            result_view: ResultView::Current,
            run_seq: 0,
            pin_seq: 0,
        });
        if self.active.is_none() {
            self.active = Some(id.to_owned());
        }
    }

    /// 取出一个标签，状态原样带走；执行中的不能取。
    pub fn detach_tab(&mut self, id: &str) -> Option<DetachedTab> {
        let index = self.tabs.iter().position(|tab| tab.id == id && !tab.running)?;
        let tab = self.tabs.remove(index);
        if self.active.as_deref() == Some(id) {
            self.active = self.tabs.last().map(|tab| tab.id.clone());
        }
        self.view_gen = self.view_gen.saturating_add(1);
        Some(DetachedTab(tab))
    }

    /// 放进从另一个查询台取出的标签。
    pub fn attach_tab(&mut self, tab: DetachedTab) {
        self.tabs.retain(|own| own.id != tab.0.id);
        self.tabs.push(tab.0);
        self.view_gen = self.view_gen.saturating_add(1);
    }

    pub fn focus_tab(&mut self, id: Option<&str>) {
        if let Some(id) = id {
            if self.has_tab(id) {
                self.active = Some(id.to_owned());
            }
        }
    }

    pub fn retain_tabs(&mut self, ids: &[String], tasks: &TaskBoard) {
        let remove: Vec<String> = self.tabs.iter().filter(|tab| !ids.iter().any(|id| id == &tab.id)).map(|tab| tab.id.clone()).collect();
        for id in remove {
            self.close_tab(&id, tasks);
        }
    }

    pub fn replace_draft(&mut self, id: &str, sql: &str, tasks: &TaskBoard) {
        tasks.supersede(&owner(id));
        let Some(tab) = self.tab_mut(id) else {
            return;
        };
        tab.draft = sql.to_owned();
        tab.version = tab.version.saturating_add(1);
        tab.executed = false;
        tab.running = false;
        tab.cancelled = false;
        tab.results.clear();
        tab.result_column_types.clear();
        tab.results_target = None;
        tab.results_fresh = false;
        tab.terminal_token = None;
        tab.cancel_summary = None;
        tab.log.clear();
        if tab.result_view == ResultView::Messages {
            tab.result_view = ResultView::Current;
        }
        tab.note.clear();
        tab.statement = 0;
        tab.token = None;
        tab.run_id = None;
        tab.pending = None;
        tab.pending_risk = None;
        tab.status.clear();
        self.loads += 1;
        self.view_gen = self.view_gen.saturating_add(1);
    }

    pub fn set_tab_draft(&mut self, id: &str, sql: &str) {
        let Some(tab) = self.tab_mut(id) else {
            return;
        };
        if tab.draft != sql {
            tab.draft = sql.to_owned();
            tab.version = tab.version.saturating_add(1);
        }
    }

    pub fn executed_sql(&self, id: &str) -> Option<String> {
        self.tabs.iter().find(|tab| tab.id == id).and_then(|tab| tab.executed_sql.clone())
    }

    pub fn error_draft_matches(&self, text: &str) -> bool {
        self.active_tab().is_some_and(|tab| {
            let source = if BatchState::from_wire(&tab.status) == BatchState::AwaitingDecision
                && !matches!(tab.result_view, ResultView::Pinned(_))
            {
                &tab.running_draft
            } else {
                &tab.executed_sql
            };
            source.as_deref() == Some(text)
        })
    }

    pub fn tab_draft(&self, id: &str) -> Option<String> {
        self.tabs.iter().find(|tab| tab.id == id).map(|tab| tab.draft.clone())
    }

    pub fn cancelled(&self, id: &str) -> bool {
        self.tabs.iter().find(|tab| tab.id == id).is_some_and(|tab| tab.cancelled)
    }

    pub fn new_query(&mut self) -> String {
        self.push(String::new(), None, true)
    }

    pub fn open_database(&mut self, connection_id: &str, connection_name: &str, engine: &str, database: &str) -> String {
        let environment = self.environment_of(connection_id);
        self.push(
            String::new(),
            Some(Target {
                connection_id: connection_id.to_owned(),
                connection_name: connection_name.to_owned(),
                database: database.to_owned(),
                engine: engine.to_owned(),
                schema: String::new(),
                environment,
                server_version: None,
            }),
            false,
        )
    }

    pub fn open_object(&mut self, object: &TreeObject) -> String {
        let sql = assist::browse_sql(&object.engine, &object.schema, &object.name);
        let environment = self.environment_of(&object.connection_id);
        self.push(
            sql,
            Some(Target {
                connection_id: object.connection_id.clone(),
                connection_name: object.connection_name.clone(),
                database: object.database.clone(),
                engine: object.engine.clone(),
                schema: object.schema.clone(),
                environment,
                server_version: None,
            }),
            false,
        )
    }

    pub fn select_database(&mut self, database: &str) -> bool {
        if database.is_empty() || self.active.is_none() {
            return false;
        }
        let bound = self.active_tab().and_then(|tab| tab.target.as_ref()).is_some_and(|target| !target.connection_id.is_empty());
        if bound {
            if let Some(target) = self.active_mut().and_then(|tab| tab.target.as_mut()) {
                target.database = database.to_owned();
            }
            self.remember_database(database);
            return true;
        }
        let Some(link) = self.link_for_database(database) else {
            return false;
        };
        self.bind_link(&link, database)
    }

    /// 给还没有目标的活动查询选一条已打开的连接。
    pub fn select_connection(&mut self, id: &str) -> bool {
        let Some(link) = self.links.iter().find(|link| link.id == id).cloned() else {
            return false;
        };
        let database = link
            .databases
            .iter()
            .find(|name| !name.is_empty())
            .cloned()
            .unwrap_or_else(|| crate::adapters::query::syntax_named(&link.engine).and_then(|syntax| syntax.fixed_database()).unwrap_or_default().to_owned());
        if database.is_empty() {
            return false;
        }
        self.bind_link(&link, &database)
    }

    pub fn set_links(&mut self, links: Vec<OpenLink>) {
        self.completion_revision = self.completion_revision.wrapping_add(1);
        for link in &links {
            if !link.environment.is_empty() {
                self.environments.insert(link.id.clone(), link.environment.clone());
            }
        }
        self.links = links;
    }

    pub fn remember_environments(&mut self, pairs: impl IntoIterator<Item = (String, String)>) {
        for (id, environment) in pairs {
            if !id.is_empty() && !environment.is_empty() {
                self.environments.insert(id, environment);
            }
        }
    }

    pub fn environment_of(&self, connection_id: &str) -> String {
        if let Some(link) = self.links.iter().find(|link| link.id == connection_id) {
            if !link.environment.is_empty() {
                return link.environment.clone();
            }
        }
        self.environments.get(connection_id).cloned().filter(|value| !value.is_empty()).unwrap_or_else(|| "none".to_owned())
    }

    pub fn links(&self) -> &[OpenLink] {
        &self.links
    }

    pub fn view_gen(&self) -> u64 {
        self.view_gen
    }

    pub fn active_note(&self) -> String {
        self.active_tab().map(|tab| tab.note.clone()).unwrap_or_else(|| self.idle_note.clone())
    }

    pub fn note_of(&self, id: &str) -> String {
        self.tabs.iter().find(|tab| tab.id == id).map(|tab| tab.note.clone()).unwrap_or_default()
    }

    pub fn set_note(&mut self, id: &str, text: &str) {
        let found = self.tabs.iter_mut().find(|tab| tab.id == id).map(|tab| {
            tab.note = text.to_owned();
        });
        if found.is_some() {
            self.view_gen = self.view_gen.saturating_add(1);
        }
    }

    pub fn set_active_note(&mut self, text: &str) {
        if let Some(id) = self.active.clone() {
            self.set_note(&id, text);
        } else {
            self.idle_note = text.to_owned();
        }
    }

    pub fn statement(&self) -> usize {
        self.active_tab().map(|tab| tab.statement).unwrap_or(0)
    }

    pub fn set_statement(&mut self, index: usize) {
        if self.active_mut().is_some_and(|tab| {
            tab.statement = index;
            true
        }) {
            self.view_gen = self.view_gen.saturating_add(1);
        }
    }

    /// 测试或外部结果直接写到活动标签，不记成已执行。
    pub fn set_active_sheet(&mut self, columns: Vec<String>, rows: Vec<Vec<Option<String>>>) {
        let wrote = self.active_mut().map(|tab| {
            tab.results = vec![StatementView {
                sql: String::new(),
                sent_sql: None,
                rewrite: None,
                rewrite_anchor: None,
                status: "ok".to_owned(),
                message: String::new(),
                columns,
                rows,
                truncated: false,
                affected: None,
                elapsed_ms: None,
                error_at: None,
                error_code: None,
                error: None,
                range: None,
                error_mark: None,
                result_set: None,
            }];
            // 外部写入的结果说不清来自哪个库：固定后按未定位只读处理。
            tab.results_target = None;
            tab.results_fresh = false;
            tab.cancel_summary = None;
            tab.statement = 0;
        });
        if wrote.is_some() {
            self.view_gen = self.view_gen.saturating_add(1);
        }
    }

    /// 测试用：把当前草稿记成“刚执行过的文本”，错误定位才认这段位置。
    #[cfg(test)]
    pub fn remember_executed_draft(&mut self) {
        if let Some(tab) = self.active_mut() {
            tab.executed_sql = Some(tab.draft.clone());
        }
    }

    /// 测试用：把一批最终结果当作一次完成的执行写到活动标签（结果、消息、执行次数）。
    #[cfg(test)]
    pub fn plant_run(&mut self, results: Vec<StatementView>) {
        let wrote = self.active_mut().map(|tab| {
            tab.log = log_entries(&results);
            tab.log_batch = tab.log_batch.saturating_add(1);
            tab.results = results;
            tab.results_target = tab.target.clone();
            tab.results_fresh = true;
            tab.cancel_summary = None;
            tab.statement = 0;
            tab.run_seq = tab.run_seq.saturating_add(1);
            tab.result_view = ResultView::Current;
        });
        if wrote.is_some() {
            self.view_gen = self.view_gen.saturating_add(1);
        }
    }

    /// 活动标签最近一次执行的消息记录。
    pub fn log(&self) -> &[LogEntry] {
        self.active_tab().map(|tab| tab.log.as_slice()).unwrap_or_default()
    }

    /// 消息记录是第几次执行的；从未执行过为 0。
    pub fn log_batch(&self) -> u64 {
        self.active_tab().map(|tab| tab.log_batch).unwrap_or(0)
    }

    /// 一个查询页签的全部结果上下文键前缀（当前批次与固定结果都在其下）。
    pub fn tab_context_prefix(tab_id: &str) -> String {
        format!("q:{tab_id}:")
    }

    /// 一个查询页签“当前批次”结果上下文键前缀（新批次开始时按它清理旧当前快照，固定结果保留）。
    pub fn current_context_prefix(tab_id: &str) -> String {
        format!("q:{tab_id}:current:")
    }

    /// 一个固定结果的上下文键：按固定结果 id 独立索引。
    pub fn pinned_context_key(tab_id: &str, pin_id: u64) -> String {
        format!("q:{tab_id}:pin:{pin_id}")
    }

    /// 活动页签此刻显示结果对应的上下文键：固定结果用固定 id；当前结果按
    /// “页签 + 当前批次 + 结果页 + 结果集序号”索引；没有结果时为 None。
    pub fn active_result_key(&self) -> Option<String> {
        let tab = self.active_tab()?;
        if let ResultView::Pinned(id) = tab.result_view {
            if tab.pinned.iter().any(|pinned| pinned.id == id) {
                return Some(Self::pinned_context_key(&tab.id, id));
            }
        }
        if tab.results.is_empty() {
            return None;
        }
        let page = tab.statement.min(tab.results.len() - 1);
        let view = tab.results.get(page)?;
        let result_set = view.result_set.map(|(at, _)| at).unwrap_or(0);
        Some(format!("q:{}:current:{}:{}:{}", tab.id, tab.log_batch, page, result_set))
    }

    pub fn pinned(&self) -> &[PinnedResult] {
        self.active_tab().map(|tab| tab.pinned.as_slice()).unwrap_or_default()
    }

    pub fn result_view(&self) -> ResultView {
        self.active_tab().map(|tab| tab.result_view).unwrap_or_default()
    }

    /// 切换结果区页签。固定结果已经关闭时不切换。
    /// 消息页与当前结果共用同一份表格内容，它们之间切换不算结果变化（表格里的暂存和选区保留）；
    /// 只有切到或切离固定结果才让表格重新绑定。
    pub fn set_result_view(&mut self, view: ResultView) -> bool {
        let Some(tab) = self.active_mut() else {
            return false;
        };
        if let ResultView::Pinned(id) = view {
            if !tab.pinned.iter().any(|pinned| pinned.id == id) {
                return false;
            }
        }
        let shown = |view: ResultView| match view {
            ResultView::Pinned(id) => Some(id),
            ResultView::Current | ResultView::Messages => None,
        };
        let rebind = shown(tab.result_view) != shown(view);
        tab.result_view = view;
        if rebind {
            self.view_gen = self.view_gen.saturating_add(1);
        }
        true
    }

    /// 当前结果里正在看的那一条能否固定：已经执行完、有结果，且这条还没固定过。
    pub fn can_pin(&self) -> bool {
        let Some(tab) = self.active_tab() else {
            return false;
        };
        if tab.running || tab.result_view != ResultView::Current || tab.results.is_empty() {
            return false;
        }
        let page = tab.statement.min(tab.results.len() - 1);
        !tab.pinned.iter().any(|pinned| pinned.run == tab.run_seq && pinned.page == page)
    }

    /// 把当前正在看的结果固定成自己的页签（保留一份快照），并切到它。
    pub fn pin_current(&mut self) -> Option<u64> {
        if !self.can_pin() {
            return None;
        }
        let tab = self.active_mut()?;
        let page = tab.statement.min(tab.results.len() - 1);
        let statement = logical_statement_index(&tab.results, page).unwrap_or(page);
        tab.pin_seq = tab.pin_seq.saturating_add(1);
        let id = tab.pin_seq;
        let target = tab.results_target.clone();
        // 固定前页签上显示的就是这条语句在本批结果里的自动标题（同批重名带序号），
        // 固定后必须逐字保持一致，不能拿单条语句重算。
        let auto_title = Self::batch_titles(tab).into_iter().nth(page).flatten();
        let column_types = tab.result_column_types.get(page).cloned().unwrap_or_default();
        let view = tab.results[page].clone();
        let draft_sql = view.range.and_then(|(start, end)| tab.draft.get(start..end).map(str::to_owned));
        tab.pinned.push(PinnedResult { id, run: tab.run_seq, statement, page, view, draft_sql, column_types, target, auto_title, custom_title: None });
        tab.result_view = ResultView::Pinned(id);
        self.view_gen = self.view_gen.saturating_add(1);
        Some(id)
    }

    /// 关掉一个固定结果；正在看它时回到当前结果。
    pub fn unpin(&mut self, id: u64) -> bool {
        let Some(tab) = self.active_mut() else {
            return false;
        };
        let before = tab.pinned.len();
        tab.pinned.retain(|pinned| pinned.id != id);
        if tab.pinned.len() == before {
            return false;
        }
        if tab.result_view == ResultView::Pinned(id) {
            tab.result_view = ResultView::Current;
        }
        self.view_gen = self.view_gen.saturating_add(1);
        true
    }

    /// 给固定页签一个名字。空白恢复成默认标题。不存在的 id 不改。
    pub fn rename_pin(&mut self, id: u64, title: &str) -> bool {
        let Some(pin) = self.active_mut().and_then(|tab| tab.pinned.iter_mut().find(|pin| pin.id == id)) else {
            return false;
        };
        let trimmed = title.trim();
        pin.custom_title = if trimmed.is_empty() { None } else { Some(trimmed.to_owned()) };
        true
    }

    /// 一批结果的自动标题，与结果一一对应；引擎取产生这批结果的目标。
    /// 标题只来自执行时的语句快照，之后的草稿编辑不会改写它。
    fn batch_titles(tab: &TabState) -> Vec<Option<String>> {
        let engine = tab
            .results_target
            .as_ref()
            .or(tab.target.as_ref())
            .map(|target| target.engine.clone())
            .unwrap_or_default();
        let statements: Vec<&str> = tab.results.iter().map(|result| result.sql.as_str()).collect();
        title::titles(&engine, &statements)
    }

    /// 当前结果的自动标题，与结果一一对应。
    pub fn result_titles(&self) -> Vec<Option<String>> {
        let Some(tab) = self.active_tab() else {
            return Vec::new();
        };
        Self::batch_titles(tab)
    }

    /// 一个固定结果的默认标题：固定时存下的那份批内自动标题，
    /// 既不跟之后的编辑走，也不会因为单条重算丢掉同批序号。
    pub fn pin_auto_title(&self, pin: &PinnedResult) -> Option<String> {
        pin.auto_title.clone()
    }

    /// 结果表格要显示的那一条：看固定结果时是它的快照，否则是当前结果里选中的语句。
    pub fn shown_result(&self) -> Option<&StatementView> {
        let tab = self.active_tab()?;
        if let ResultView::Pinned(id) = tab.result_view {
            if let Some(pinned) = tab.pinned.iter().find(|pinned| pinned.id == id) {
                return Some(&pinned.view);
            }
        }
        if tab.results.is_empty() {
            return None;
        }
        tab.results.get(tab.statement.min(tab.results.len() - 1))
    }

    /// 当前展示结果对应的驱动真实列类型（没有结果或未知时返回空切片）。
    pub fn shown_column_types(&self) -> &[String] {
        let Some(tab) = self.active_tab() else { return &[] };
        if let ResultView::Pinned(id) = tab.result_view {
            if let Some(pinned) = tab.pinned.iter().find(|pinned| pinned.id == id) {
                return &pinned.column_types;
            }
        }
        if tab.results.is_empty() {
            return &[];
        }
        tab.result_column_types
            .get(tab.statement.min(tab.results.len() - 1))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// 正在看固定结果时它自己的来源目标：Some(Some) 是产生它的那次执行的目标，Some(None) 是来源无法证明；
    /// 不在看固定结果时为 None（表格按标签当前目标绑定）。
    /// 当前结果来自哪个目标；外部写入或尚无执行结果时为 None。
    pub fn results_target(&self) -> Option<Target> {
        self.active_tab().and_then(|tab| tab.results_target.clone())
    }

    pub fn shown_pinned_target(&self) -> Option<Option<Target>> {
        let tab = self.active_tab()?;
        let ResultView::Pinned(id) = tab.result_view else {
            return None;
        };
        tab.pinned.iter().find(|pinned| pinned.id == id).map(|pinned| pinned.target.clone())
    }

    /// 光标处标识符对应的对象说明（右侧对象面板）。列也解析到它所在的对象，并记下是哪一列。
    pub fn object_info_at(&self, text: &str, offset: usize) -> Option<ObjectInfo> {
        let found = self.resolve_at(text, offset)?;
        let target = self.target()?;
        let mut info = match found.target {
            complete::Resolved::Object { schema, name, kind, comment, columns } => {
                ObjectInfo { schema, name, kind, comment, columns, column: None }
            }
            complete::Resolved::Column { schema, table, column, .. } => {
                let object = self.objects.iter().find(|object| {
                    object.connection_id == target.connection_id
                        && object.database == target.database
                        && object.schema.eq_ignore_ascii_case(&schema)
                        && object.name.eq_ignore_ascii_case(&table)
                })?;
                let key = column_key(&object.connection_id, &object.database, &object.schema, &object.name);
                ObjectInfo {
                    schema: object.schema.clone(),
                    name: object.name.clone(),
                    kind: object.kind.clone(),
                    comment: self.comments.get(&key).cloned().unwrap_or_default(),
                    columns: self.columns.get(&key).cloned().unwrap_or_default(),
                    column: Some(column.name),
                }
            }
        };
        // 主键留在列元数据里；外键按已读到的清单标到这一张表的列上。
        for column in &mut info.columns {
            column.foreign_key = self.column_is_fk(&target.connection_id, &target.database, &info.schema, &info.name, &column.name);
        }
        Some(info)
    }

    pub fn has_token(&self, id: &str, token: TaskToken) -> bool {
        self.tabs.iter().any(|tab| tab.id == id && tab.token == Some(token))
    }

    /// 只结束仍持有该 token 的那次执行。更新的 begin 不受旧错误影响。
    pub fn stop_run(&mut self, id: &str, token: TaskToken, note: &str) -> bool {
        let applied = self.tab_mut(id).is_some_and(|tab| {
            if tab.token != Some(token) || tab.terminal_token == Some(token) {
                return false;
            }
            tab.running = false;
            tab.terminal_token = Some(token);
            tab.status = BatchState::Error.as_str().to_owned();
            tab.note = note.to_owned();
            // 已经流式到达的语句先按顺序记进消息页，再记整次执行的失败。
            fill_partial_log(tab);
            // 整次执行没有结果就失败（连接中断等）：消息页也要有这一条。
            push_run_log(
                tab,
                LogEntry {
                    statement: None,
                    result_set: None,
                    page: None,
                    sql: tab.run_origin.as_ref().map(|origin| origin.sent.clone()).unwrap_or_default(),
                    sent_sql: None,
                    rewrite: None,
                    status: StatementState::Error.as_str().to_owned(),
                    rows: None,
                    affected: None,
                    elapsed_ms: None,
                    message: note.to_owned(),
                },
            );
            if let Some(summary) = tab.cancel_summary.as_mut() {
                summary.terminal = Some(BatchState::Error);
                summary.current_completed = false;
            } else if tab.cancelled {
                tab.cancel_summary = CancelSummary::from_parts(
                    true,
                    CancelPhase::Requested,
                    String::new(),
                    false,
                    false,
                    BatchState::Error,
                    &tab.results,
                );
            }
            true
        });
        if applied {
            self.view_gen = self.view_gen.saturating_add(1);
        }
        applied
    }

    /// 轮询的终态。旧票的成功、取消和错误都不改写更新 token 的运行状态、说明或结果。
    /// 返回这次快照是否落到了这个标签上（用于避免过期运行的附加状态污染新批次）。
    pub fn finish_polled(&mut self, tasks: &TaskBoard, ticket: &Ticket, result: Result<RunDto, String>, _cancel_text: &str) -> bool {
        match result {
            Ok(run) => {
                let accepted = self.accept_run(tasks, ticket, run);
                if accepted {
                    self.set_note(&ticket.tab_id, "");
                }
                accepted
            }
            Err(error) => self.stop_run(&ticket.tab_id, ticket.token, &error),
        }
    }

    fn remember_database(&mut self, database: &str) {
        if !database.is_empty() && !self.databases.iter().any(|name| name == database) {
            self.databases.push(database.to_owned());
        }
    }

    fn link_for_database(&self, database: &str) -> Option<OpenLink> {
        let matches: Vec<&OpenLink> = self.links.iter().filter(|link| link.databases.iter().any(|name| name == database)).collect();
        if matches.len() == 1 {
            return Some(matches[0].clone());
        }
        if self.links.len() == 1 {
            return Some(self.links[0].clone());
        }
        None
    }

    fn bind_link(&mut self, link: &OpenLink, database: &str) -> bool {
        let environment = if link.environment.is_empty() { self.environment_of(&link.id) } else { link.environment.clone() };
        let Some(tab) = self.active_mut() else {
            return false;
        };
        tab.target = Some(Target {
            connection_id: link.id.clone(),
            connection_name: link.name.clone(),
            database: database.to_owned(),
            engine: link.engine.clone(),
            schema: String::new(),
            environment,
            server_version: None,
        });
        self.remember_database(database);
        true
    }

    pub fn set_draft(&mut self, sql: &str) {
        let Some(tab) = self.active_mut() else {
            return;
        };
        if tab.draft != sql {
            tab.draft = sql.to_owned();
            tab.version = tab.version.saturating_add(1);
        }
    }

    pub fn set_selection(&mut self, from: usize, to: usize, head: usize) {
        if let Some(tab) = self.active_mut() {
            tab.selection = (from, to);
            tab.head = head;
        }
    }

    pub fn set_provider(&mut self, provider: bool) {
        if let Some(tab) = self.active_mut() {
            tab.provider = provider;
        }
    }

    pub fn close_tab(&mut self, id: &str, tasks: &TaskBoard) {
        tasks.supersede(&owner(id));
        self.tabs.retain(|tab| tab.id != id);
        if self.active.as_deref() == Some(id) {
            self.active = self.tabs.last().map(|tab| tab.id.clone());
        }
    }

    pub fn switch_to(&mut self, id: &str) -> bool {
        if self.tabs.iter().any(|tab| tab.id == id) {
            self.active = Some(id.to_owned());
            true
        } else {
            false
        }
    }

    /// 历史、保存查询、文件和会话恢复都走这里：只换草稿，不执行。
    pub fn load_draft(&mut self, sql: impl Into<String>, target: Option<Target>, tasks: &TaskBoard) -> bool {
        let Some(id) = self.active.clone() else {
            return false;
        };
        tasks.supersede(&owner(&id));
        let Some(tab) = self.tab_mut(&id) else {
            return false;
        };
        tab.draft = sql.into();
        tab.version = tab.version.saturating_add(1);
        tab.selection = (0, 0);
        tab.head = 0;
        tab.running = false;
        tab.cancelled = false;
        tab.executed = false;
        tab.token = None;
        tab.run_id = None;
        tab.results.clear();
        tab.result_column_types.clear();
        tab.results_target = None;
        tab.results_fresh = false;
        tab.terminal_token = None;
        tab.cancel_summary = None;
        tab.log.clear();
        if tab.result_view == ResultView::Messages {
            tab.result_view = ResultView::Current;
        }
        tab.note.clear();
        tab.statement = 0;
        tab.pending = None;
        tab.pending_risk = None;
        tab.status = String::new();
        tab.lint.clear();
        tab.completions.clear();
        if target.is_some() {
            tab.target = target;
        }
        self.loads += 1;
        self.view_gen = self.view_gen.saturating_add(1);
        self.refresh_outline();
        true
    }

    pub fn restore(&mut self, drafts: Vec<(String, Option<Target>)>, tasks: &TaskBoard) {
        for tab in &self.tabs {
            tasks.supersede(&owner(&tab.id));
        }
        self.tabs.clear();
        self.active = None;
        for (sql, target) in drafts {
            let id = self.push(sql, target, false);
            let _ = id;
        }
        self.loads += 1;
        for tab in &self.tabs {
            debug_assert!(!tab.executed);
            debug_assert!(!tab.running);
        }
    }

    pub fn format_active(&mut self) -> TextResult {
        let Some(tab) = self.active_tab() else {
            return TextResult { ok: false, sql: String::new(), reason_key: Some("query.errors.needTarget"), position: None };
        };
        let engine = tab.target.as_ref().map(|target| target.engine.as_str()).unwrap_or("");
        if let Some(blocked) = assist::guard_rewrite(engine, true, &tab.draft) {
            return blocked;
        }
        let (from, to) = tab.selection;
        let formatted = if from == to { assist::format_sql(&tab.draft) } else { assist::format_document(&tab.draft, from, to) };
        if formatted.ok {
            self.set_draft(&formatted.sql);
        }
        formatted
    }

    pub fn expand_active(&mut self) -> TextResult {
        let Some(tab) = self.active_tab() else {
            return TextResult { ok: false, sql: String::new(), reason_key: Some("query.errors.needTarget"), position: None };
        };
        let engine = tab.target.as_ref().map(|target| target.engine.as_str()).unwrap_or("");
        let sources = self.sources_for(tab.target.as_ref());
        let expanded = assist::expand_star(engine, &tab.draft, &sources, tab.provider);
        if expanded.ok {
            self.set_draft(&expanded.sql);
        }
        expanded
    }

    /// 记下连接的服务器版本（来自连接阶段的说明）；所有绑定这条连接的标签同步更新。
    pub fn set_server_version(&mut self, connection_id: &str, version: Option<String>) {
        for tab in &mut self.tabs {
            if let Some(target) = tab.target.as_mut().filter(|target| target.connection_id == connection_id) {
                target.server_version = version.clone();
            }
        }
    }

    /// 当前语句的执行计划语句：`mode` 为实际执行分析时由适配器给出实际分析语句，
    /// 不支持的引擎与版本在这里就拒绝，不发送任何语句。
    pub fn explain_active(&mut self, mode: assist::ExplainMode) -> Result<String, String> {
        let Some(tab) = self.active_tab() else {
            return Err(assist_text("query.errors.needTarget"));
        };
        let engine = tab.target.as_ref().map(|target| target.engine.as_str()).unwrap_or("");
        let (statement, _, _) = assist::plan_statement(&tab.draft, tab.selection.0, tab.selection.1, tab.head, engine)?;
        let version = tab.target.as_ref().and_then(|target| target.server_version.as_deref());
        let sql = assist::explain_sql_for(engine, &statement, version, mode)?;
        if self.active_tab().map(|tab| tab.draft.as_str()) != Some(tab.draft.as_str()) {
            return Err(assist_text("query.errors.unknownDialect"));
        }
        Ok(sql)
    }

    pub fn refresh_outline(&mut self) {
        let view_gen = self.view_gen;
        let Some(tab) = self.active_mut() else { return };
        let engine = crate::adapters::query::sql_dialect_id(tab.target.as_ref().map(|target| target.engine.as_str()).unwrap_or_default());
        let stamp = (tab.version, view_gen, engine.to_owned());
        if tab.outline_stamp.as_ref() == Some(&stamp) { return; }
        let list = assist::outline_statements(&tab.draft, engine);
        let previous: Vec<_> = tab.results.iter()
            .map(|item| (item.sql.clone(), item.status.clone(), if item.columns.is_empty() { 0 } else { item.rows.len() }, item.affected))
            .collect();
        tab.outline = assist::merge_outline(list, &previous);
        tab.outline_stamp = Some(stamp);
    }

    pub fn issue(&mut self, tasks: &TaskBoard) -> Option<Ticket> {
        let tab = self.active_tab()?;
        let running = tab.running;
        let token = tasks.begin(&owner(&tab.id));
        let ticket = Ticket { tab_id: tab.id.clone(), token, version: tab.version };
        if !running {
            if let Some(tab) = self.active_mut() {
                tab.token = Some(ticket.token);
            }
        }
        Some(ticket)
    }

    pub fn accept_lint(&mut self, tasks: &TaskBoard, ticket: &Ticket, findings: Vec<LintFinding>) -> bool {
        self.accept_assist(tasks, ticket, |tab| tab.lint = findings)
    }

    pub fn accept_completion(&mut self, tasks: &TaskBoard, ticket: &Ticket, items: Vec<CompletionEntry>) -> bool {
        self.accept_assist(tasks, ticket, |tab| tab.completions = items)
    }

    /// 收到一次执行快照。分批读取时先到的是中间快照，只有终态才算执行结束：
    /// 中间快照更新结果、状态和 run_id，但不写 executed，也不放开第二次执行。
    /// 取消请求后的终态始终被接收，逐语句状态与取消摘要都保留；旧票据与重复终态按
    /// token 拒绝，不能覆盖新批次。
    pub fn accept_run(&mut self, tasks: &TaskBoard, ticket: &Ticket, run: RunDto) -> bool {
        if !self.tabs.iter().any(|tab| tab.id == ticket.tab_id) {
            return false;
        }
        let outcome = tasks.accept(&owner(&ticket.tab_id), ticket.token, ());
        let Some(tab) = self.tab_mut(&ticket.tab_id) else {
            return false;
        };
        if tab.token != Some(ticket.token) || tab.terminal_token == Some(ticket.token) {
            return false;
        }
        let accept_cancelled_task = matches!(outcome, TaskOutcome::Cancelled { .. }) && tab.cancelled;
        if !matches!(outcome, TaskOutcome::Current { .. }) && !accept_cancelled_task {
            if matches!(outcome, TaskOutcome::Cancelled { .. }) {
                tab.running = false;
            }
            return false;
        }
        let batch = run.batch_state();
        let terminal = batch.is_terminal();
        let local_cancel = tab.cancelled;
        let cancel_phase = run.cancel_phase();
        // 本地已请求取消、服务器快照还没带回取消字段时，保持“已请求”阶段，不退回 None。
        let effective_phase = if local_cancel && cancel_phase == CancelPhase::None {
            CancelPhase::Requested
        } else {
            cancel_phase
        };
        let run_status = run.status.clone();
        let col_types: Vec<Vec<String>> = run.statements.iter().map(|stmt| stmt.column_types.clone()).collect();
        let mut results: Vec<StatementView> = run.statements.into_iter().map(statement_view).collect();
        if let Some(origin) = tab.run_origin.as_ref() {
            place_statements(&tab.draft, origin, &mut results);
        }
        let summary = CancelSummary::from_parts(
            local_cancel,
            effective_phase,
            run.cancel_message,
            run.via_ssh,
            run.fresh_channel,
            batch,
            &results,
        );
        tab.results = results;
        tab.result_column_types = col_types;
        tab.results_target = tab.run_target.clone();
        tab.results_fresh = true;
        tab.run_id = Some(run.id);
        tab.cancel_summary = summary;
        if batch == BatchState::AwaitingDecision {
            if let Some(failed) = tab.results.iter().rposition(|view| view.state() == StatementState::Error) {
                tab.statement = failed;
            }
        }
        if terminal {
            tab.running = false;
            tab.status = run_status;
            tab.terminal_token = Some(ticket.token);
            tab.executed = true;
            tab.executed_sql = tab.running_draft.take();
            tab.statement = tab.results.iter().enumerate()
                .filter(|(_, view)| view.result_set.is_none_or(|(at, _)| at == 0))
                .nth(tab.statement).map_or(0, |(index, _)| index);
            tab.run_seq = tab.run_seq.saturating_add(1);
            tab.log = log_entries(&tab.results);
        } else {
            tab.running = true;
            if local_cancel {
                let phase = tab.cancel_summary.as_ref().map(|summary| summary.phase).unwrap_or(CancelPhase::Requested);
                // 取消投递失败后查询仍在运行：不把页签停在“取消中”，失败原因留在摘要里。
                tab.status = if phase == CancelPhase::Failed {
                    run_status
                } else {
                    BatchState::CancelRequested.as_str().to_owned()
                };
            } else {
                tab.status = run_status;
            }
            tab.log = finished_log_entries(&tab.results);
        }
        self.view_gen = self.view_gen.saturating_add(1);
        true
    }

    /// 这次执行是否已经记到标签上；轮询拿到同一批快照时不重复发起取消。
    pub fn run_noted(&self, id: &str, run_id: &str) -> bool {
        self.tabs.iter().any(|tab| tab.id == id && tab.run_id.as_deref() == Some(run_id))
    }

    /// 记录一次取消请求：页签进入取消中，但不把运行提前置为最终完成，也不丢弃
    /// 最终快照里的逐语句状态。服务器确认/失败与终态随之后的快照进入 `cancel_summary`。
    pub fn cancel(&mut self, _tasks: &TaskBoard) -> Option<String> {
        let id = self.active.clone()?;
        let tab = self.tab_mut(&id)?;
        if !tab.running {
            return None;
        }
        tab.cancelled = true;
        tab.status = BatchState::CancelRequested.as_str().to_owned();
        match tab.cancel_summary.as_mut() {
            Some(summary) => {
                summary.requested = true;
                summary.phase = CancelPhase::Requested;
                summary.message.clear();
                summary.terminal = None;
                summary.current_completed = false;
            }
            None => {
                tab.cancel_summary = Some(CancelSummary {
                    requested: true,
                    phase: CancelPhase::Requested,
                    message: String::new(),
                    via_ssh: false,
                    fresh_channel: false,
                    terminal: None,
                    not_sent: 0,
                    current_completed: false,
                });
            }
        }
        let run_id = tab.run_id.clone();
        self.view_gen = self.view_gen.saturating_add(1);
        run_id
    }

    pub fn begin_run(&mut self, tasks: &TaskBoard, scope: RunScope, override_sql: Option<String>) -> BeginRun {
        let limit = self.page_size.max(1);
        self.begin_run_limited(tasks, scope, override_sql, limit)
    }

    pub fn begin_run_checked(
        &mut self,
        tasks: &TaskBoard,
        scope: RunScope,
        override_sql: Option<String>,
        guard: impl FnOnce(&str, &Target) -> Option<String>,
    ) -> BeginRun {
        let limit = self.page_size.max(1);
        self.begin_run_limited_checked(tasks, scope, override_sql, limit, guard)
    }

    /// 与 begin_run 相同，但显式指定本次读取上限；查询结果的“加载更多”用它放大窗口。
    pub fn begin_run_limited(
        &mut self,
        tasks: &TaskBoard,
        scope: RunScope,
        override_sql: Option<String>,
        limit: u64,
    ) -> BeginRun {
        self.begin_run_limited_checked(tasks, scope, override_sql, limit, |_, _| None)
    }

    /// 在本地守卫/风险/变量决定之后才真正开始新批次：`guard` 拒绝时保留旧结果与消息，
    /// 不占用执行次数，也不清空当前批次；通过后才清空未固定结果和消息，固定结果保留。
    pub fn begin_run_limited_checked(
        &mut self,
        tasks: &TaskBoard,
        scope: RunScope,
        override_sql: Option<String>,
        limit: u64,
        guard: impl FnOnce(&str, &Target) -> Option<String>,
    ) -> BeginRun {
        let Some(tab) = self.active_tab() else {
            return BeginRun::Rejected(assist_text("query.errors.needTarget"));
        };
        if tab.running {
            return BeginRun::Rejected("这个连接已有正在执行的查询。可以切换到其他标签继续编辑。".to_owned());
        }
        let Some(target) = tab.target.clone() else {
            return BeginRun::Rejected(assist_text("query.errors.needTarget"));
        };
        if target.connection_id.is_empty() || target.database.is_empty() {
            return BeginRun::Rejected(assist_text("query.errors.needTarget"));
        }
        let original = tab.draft.clone();
        let pick = if let Some(sql) = override_sql.clone() {
            RunPick { sql, mode: "selection", from: tab.selection.0, to: tab.selection.1 }
        } else {
            assist::sql_to_run(&tab.draft, tab.selection.0, tab.selection.1, tab.head, scope, &target.engine)
        };
        if override_sql.is_none() {
            if let Err(reason) = assist::prepare_send(&original, &pick, &target.engine) {
                return BeginRun::Rejected(reason);
            }
        }
        // Redis 查询台执行的是命令，不做 SQL 变量替换。
        if override_sql.is_none() && crate::adapters::query::workbench_named(&target.engine) != Some(crate::adapters::Workbench::Redis) {
            let variables = assist::find_variables(&pick.sql);
            if !variables.is_empty() {
                if let Some(tab) = self.active_mut() {
                    tab.pending = Some(PendingSend { sql: pick.sql.clone(), pick: pick.clone(), confirmed: None });
                }
                return BeginRun::Variables(variables);
            }
        }
        // 执行前风险确认：同一批里只有实际有后果的语句会拦下整批，确认前一条都不发送。
        let confirmed_risk = tab.pending_risk.as_ref().and_then(|pending| pending.confirmed.clone());
        if confirmed_risk.as_deref() != Some(pick.sql.as_str()) {
            if let Some(prompt) = risk_prompt(&target, &pick.sql) {
                if let Some(tab) = self.active_mut() {
                    tab.pending_risk = Some(PendingRisk { prompt: prompt.clone(), sql: pick.sql.clone(), pick: pick.clone(), confirmed: None });
                }
                return BeginRun::Risks(Box::new(prompt));
            }
        }
        if let Some(reason) = guard(&pick.sql, &target) {
            if let Some(tab) = self.active_mut() {
                tab.pending = None;
                tab.pending_risk = None;
            }
            return BeginRun::Rejected(reason);
        }
        let tab_id = tab.id.clone();
        let version = tab.version;
        let token = tasks.begin(&owner(&tab_id));
        let origin = run_origin(tab, &pick, override_sql.is_some(), &target.engine);
        if let Some(tab) = self.active_mut() {
            tab.running = true;
            tab.statement = 0;
            tab.cancelled = false;
            tab.token = Some(token);
            tab.terminal_token = None;
            tab.cancel_summary = None;
            tab.status = BatchState::Running.as_str().to_owned();
            tab.pending = None;
            tab.pending_risk = None;
            tab.running_draft = Some(original);
            tab.run_origin = Some(origin);
            tab.run_target = Some(target.clone());
            tab.run_id = None;
            tab.executed = false;
            tab.executed_sql = None;
            tab.results_fresh = false;
            // 新批次从当前结果和当前消息开始；固定结果保留不动。
            tab.results.clear();
            tab.result_column_types.clear();
            tab.results_target = None;
            tab.log.clear();
            tab.log_batch = tab.log_batch.saturating_add(1);
            // 新结果落在“当前结果”页；固定的结果不动。
            tab.result_view = ResultView::Current;
        }
        self.view_gen = self.view_gen.saturating_add(1);
        self.executions += 1;
        self.record_frequency(&pick.sql);
        BeginRun::Ready(PreparedRun {
            tab_id,
            token,
            version,
            sql: pick.sql,
            connection_id: target.connection_id,
            connection_name: target.connection_name,
            database: target.database,
            engine: target.engine,
            limit: limit.max(1),
            guarded: None,
        })
    }

    pub fn confirm_variables(&mut self, values: &HashMap<String, String>) -> Option<String> {
        let pending = self.active_mut()?.pending.as_mut()?;
        let sql = assist::substitute_variables(&pending.sql, values);
        pending.confirmed = Some(sql.clone());
        Some(sql)
    }

    pub fn cancel_variables(&mut self) {
        if let Some(tab) = self.active_mut() {
            tab.pending = None;
        }
    }

    /// 用户确认风险后要执行的文本：原样返回，不走第二套执行链。
    pub fn confirm_risks(&mut self) -> Option<String> {
        let pending = self.active_mut()?.pending_risk.as_mut()?;
        let sql = pending.sql.clone();
        pending.confirmed = Some(sql.clone());
        Some(sql)
    }

    /// 取消风险确认：一条语句都不发送，草稿保持原样。
    pub fn cancel_risks(&mut self) {
        if let Some(tab) = self.active_mut() {
            tab.pending_risk = None;
        }
    }

    pub fn note_run(&mut self, tab_id: &str, run_id: &str) {
        if let Some(tab) = self.tab_mut(tab_id) {
            tab.run_id = Some(run_id.to_owned());
        }
    }

    pub fn remember_table_columns(
        &mut self,
        connection_id: &str,
        database: &str,
        schema: &str,
        table: &str,
        columns: Vec<ColumnMeta>,
    ) {
        self.completion_revision = self.completion_revision.wrapping_add(1);
        self.columns.insert(column_key(connection_id, database, schema, table), columns);
    }

    /// 只有库和表、没有模式的引擎（SQLite/MySQL）用它；只知道列名，类型和注释留空。
    pub fn remember_columns(&mut self, connection_id: &str, database: &str, table: &str, columns: Vec<String>) {
        self.remember_table_columns(connection_id, database, "", table, columns.into_iter().map(ColumnMeta::named).collect());
    }

    pub fn remember_table_comment(&mut self, connection: &str, database: &str, schema: &str, table: &str, comment: Option<String>) {
        self.completion_revision = self.completion_revision.wrapping_add(1);
        let key = column_key(connection, database, schema, table);
        if let Some(comment) = comment { self.comments.insert(key, comment); } else { self.comments.remove(&key); }
    }

    /// 对象注释随目录一起替换；键与列相同（连接/库/模式/表）。
    pub fn set_object_comments(&mut self, comments: HashMap<String, String>) {
        self.completion_revision = self.completion_revision.wrapping_add(1);
        self.comments = comments;
    }

    pub fn remember_table_keys(&mut self, connection: &str, database: &str, schema: &str, table: &str, keys: Vec<super::meta::TableKey>) {
        self.completion_revision = self.completion_revision.wrapping_add(1);
        self.foreign_keys.retain(|key| !(key.connection_id == connection && key.database == database && key.from_schema == schema && key.from_table == table));
        collect_keys(&mut self.foreign_keys, connection, database, schema, table, keys);
    }

    /// 真实外键随目录一起替换；空集表示还没读到或引擎没有外键。
    pub fn set_foreign_keys(&mut self, keys: Vec<assist::ForeignKey>) {
        self.completion_revision = self.completion_revision.wrapping_add(1);
        self.foreign_keys = keys;
    }

    /// 记下某个库的完整对象清单。资源管理器只按页读对象，补全不能只认得已经展开的那一页。
    pub fn remember_objects(&mut self, connection_id: &str, database: &str, objects: Vec<TreeObject>) {
        self.completion_revision = self.completion_revision.wrapping_add(1);
        let key = (connection_id.to_owned(), database.to_owned());
        self.known_order.retain(|old| old != &key);
        self.known_order.push_back(key.clone());
        self.known_objects.insert(key, objects);
        // 多库切换不会无限保留每个库的完整补全清单；被淘汰的库下次按需重读。
        while self.known_order.len() > 8 {
            if let Some(old) = self.known_order.pop_front() { self.known_objects.remove(&old); }
        }
    }

    pub fn knows_objects(&self, connection_id: &str, database: &str) -> bool {
        self.known_objects.contains_key(&(connection_id.to_owned(), database.to_owned()))
    }

    /// 连接断开或刷新目录后，整库清单需要重读。
    pub fn forget_objects(&mut self, connection_id: Option<&str>) {
        self.completion_revision = self.completion_revision.wrapping_add(1);
        self.known_order.retain(|(connection, _)| connection_id.is_some_and(|id| connection != id));
        let prefix = connection_id.map(|id| format!("{id}\u{1}"));
        self.columns.retain(|key, _| prefix.as_ref().is_some_and(|prefix| !key.starts_with(prefix)));
        self.comments.retain(|key, _| prefix.as_ref().is_some_and(|prefix| !key.starts_with(prefix)));
        self.foreign_keys.retain(|key| connection_id.is_some_and(|id| key.connection_id != id));
        match connection_id {
            Some(id) => self.known_objects.retain(|(connection, _), _| connection != id),
            None => self.known_objects.clear(),
        }
    }

    pub fn set_objects(&mut self, objects: Vec<TreeObject>, databases: Vec<String>) {
        self.catalog_revision = self.catalog_revision.wrapping_add(1);
        self.completion_revision = self.completion_revision.wrapping_add(1);
        self.databases = databases;
        self.objects = objects;
    }

    pub fn set_tree_error(&mut self, error: &str) {
        self.catalog_revision = self.catalog_revision.wrapping_add(1);
        self.completion_revision = self.completion_revision.wrapping_add(1);
        self.tree_error = error.to_owned();
    }

    pub fn tree_error(&self) -> &str {
        &self.tree_error
    }

    /// 没有任何对象，并且读取本身没有失败。
    pub fn tree_is_empty(&self) -> bool {
        self.objects.is_empty() && self.tree_error.is_empty()
    }

    /// 已保存的列，外键标记按当前 Desk 的外键清单补上。主键留在列元数据里，不在这里推断。
    fn marked_columns(&self, connection_id: &str, database: &str, schema: &str, table: &str) -> Vec<ColumnMeta> {
        let mut columns = self.columns.get(&column_key(connection_id, database, schema, table)).cloned().unwrap_or_default();
        for column in &mut columns {
            column.foreign_key = self.column_is_fk(connection_id, database, schema, table, &column.name);
        }
        columns
    }

    fn column_is_fk(&self, connection_id: &str, database: &str, schema: &str, table: &str, column: &str) -> bool {
        self.foreign_keys.iter().any(|key| {
            key.connection_id == connection_id
                && key.database == database
                && key.from_schema.eq_ignore_ascii_case(schema)
                && key.from_table.eq_ignore_ascii_case(table)
                && key.from_columns.iter().any(|name| name.eq_ignore_ascii_case(column))
        })
    }

    fn sources_for(&self, target: Option<&Target>) -> Vec<CompletionSource> {
        let Some(target) = target else {
            return Vec::new();
        };
        let known = self.known_objects.get(&(target.connection_id.clone(), target.database.clone()));
        let mut seen = std::collections::HashSet::new();
        self.objects.iter().chain(known.into_iter().flatten())
            .filter(|object| object.connection_id == target.connection_id && object.database == target.database)
            .filter(|object| seen.insert((object.schema.as_str(), object.name.as_str())))
            .filter(|object| self.columns.contains_key(&column_key(&object.connection_id, &object.database, &object.schema, &object.name)))
            .map(|object| CompletionSource {
                alias: String::new(),
                label: if object.schema.is_empty() {
                    object.name.clone()
                } else {
                    format!("{}.{}", object.schema, object.name)
                },
                columns: self.marked_columns(&object.connection_id, &object.database, &object.schema, &object.name),
            })
            .collect::<Vec<_>>()
            .into_iter()
            .chain(self.cross_database_sources(target))
            .collect()
    }

    /// 修订 6：名字第一段是库的引擎（MySQL）里，`其他库.表 别名` 的列按需读到后也参与补全，
    /// 标签写成 `库.表`，只认带库名的限定引用，不和当前库的同名表混在一起。
    fn cross_database_sources(&self, target: &Target) -> Vec<CompletionSource> {
        let qualifier_is_database = crate::catalog::Engine::parse(&target.engine)
            .map(|engine| crate::adapters::catalog_of(engine).qualifier_is_database())
            .unwrap_or(false);
        if !qualifier_is_database {
            return Vec::new();
        }
        let mut found: Vec<CompletionSource> = self
            .columns
            .keys()
            .filter_map(|key| {
                let mut parts = key.split('\u{1}');
                let (connection, database, schema, table) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
                if connection != target.connection_id || database == target.database || !schema.is_empty() {
                    return None;
                }
                Some(CompletionSource {
                    alias: String::new(),
                    label: format!("{database}.{table}"),
                    columns: self.marked_columns(connection, database, schema, table),
                })
            })
            .collect();
        found.sort_by(|left, right| left.label.cmp(&right.label));
        found
    }

    /// 一次补全请求：语句全文和光标由编辑器传入，补全计划只读快照。
    pub fn completion_for(&self, text: &str, cursor: usize, locale: Locale) -> Vec<CompletionEntry> {
        self.completion_scope()
            .map(|scope| complete::plan(&scope, text, cursor, locale).entries())
            .unwrap_or_default()
    }

    /// 把全文里的偏移解析成当前目标库里的对象或列（悬停、跳转定义、对象信息共用）。
    /// 解析不到时为 None。
    pub fn resolve_at(&self, text: &str, offset: usize) -> Option<complete::Resolution> {
        let scope = self.completion_scope()?;
        complete::resolve(&scope, text, offset)
    }

    /// 草稿和光标不属于元数据：键入、滚动和结果刷新不重建整库快照。
    /// 用户片段（R4）的代次并进第一项：保存或删除片段后，下一次输入即按新的片段表重建候选。
    /// 两个计数各占 32 位，碰撞需要其中之一超过 42 亿次改动。
    pub fn completion_stamp(&self) -> (u64, Option<Target>, bool) {
        let snippets = crate::state::snippets::global().map(|store| store.revision()).unwrap_or(0);
        let revision = self.completion_revision.wrapping_mul(1 << 32) ^ snippets;
        (revision, self.target(), self.active_tab().is_some_and(|tab| tab.provider))
    }

    pub fn catalog_revision(&self) -> u64 { self.catalog_revision }

    /// 当前标签的补全上下文。编辑器打字时据此给出与 Ctrl+Space 相同的候选。
    pub fn completion_scope(&self) -> Option<assist::CompletionScope> {
        let tab = self.active_tab()?;
        let engine = tab.target.as_ref().map(|target| target.engine.clone()).unwrap_or_default();
        let known = tab
            .target
            .as_ref()
            .and_then(|target| self.known_objects.get(&(target.connection_id.clone(), target.database.clone())));
        let mut seen: std::collections::HashSet<(&str, &str)> = std::collections::HashSet::new();
        let objects: Vec<CatalogObject> = self
            .objects
            .iter()
            .filter(|object| {
                tab.target
                    .as_ref()
                    .is_some_and(|target| target.connection_id == object.connection_id && target.database == object.database)
            })
            .chain(known.into_iter().flatten())
            .filter(|object| seen.insert((object.schema.as_str(), object.name.as_str())))
            .map(|object| CatalogObject {
                name: object.name.clone(),
                schema: object.schema.clone(),
                kind: object.kind.clone(),
                comment: self
                    .comments
                    .get(&column_key(&object.connection_id, &object.database, &object.schema, &object.name))
                    .cloned()
                    .unwrap_or_default(),
            })
            .collect();
        let databases = tab
            .target
            .as_ref()
            .and_then(|target| self.links.iter().find(|link| link.id == target.connection_id))
            .map(|link| link.databases.clone())
            .unwrap_or_default();
        let mut schemas: Vec<String> = Vec::new();
        for object in &objects {
            if !object.schema.is_empty() && !schemas.iter().any(|have| have == &object.schema) {
                schemas.push(object.schema.clone());
            }
        }
        // 目标范围的目录是否真的枚举过：连接里列出了这个库，说明读取覆盖了它，
        // 此时没有对象就是真的空库；覆盖不到才按“可能过期”处理。
        let target_range_known = tab.target.as_ref().is_some_and(|target| {
            self.links
                .iter()
                .any(|link| link.id == target.connection_id && link.databases.iter().any(|name| name == &target.database))
        });
        // 部分范围失败只说明部分失败：已读到的对象和列继续用；完全没有可用元数据才算失败。
        let state = if tab.target.is_none() {
            MetadataState::NoTarget
        } else if !tab.provider {
            MetadataState::NoProvider
        } else if !objects.is_empty() {
            if self.tree_error.is_empty() {
                MetadataState::Ready
            } else {
                MetadataState::Partial(self.tree_error.clone())
            }
        } else if !target_range_known && !self.objects.is_empty() {
            // 树里有别的连接/库的对象，而当前目标范围没有读到过：状态可能过期。
            let scope = tab.target.as_ref().map(|target| format!("{}/{}", target.connection_name, target.database)).unwrap_or_default();
            MetadataState::Stale(scope)
        } else if !self.tree_error.is_empty() {
            MetadataState::Failed(self.tree_error.clone())
        } else {
            MetadataState::Empty
        };
        let foreign_keys = self
            .foreign_keys
            .iter()
            .filter(|key| {
                tab.target
                    .as_ref()
                    .is_some_and(|target| key.connection_id == target.connection_id && key.database == target.database)
            })
            .cloned()
            .collect();
        let mut frequency: Vec<(String, u32)> = self.frequency.iter().map(|(name, count)| (name.clone(), *count)).collect();
        frequency.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
        Some(assist::CompletionScope {
            engine,
            objects,
            sources: self.sources_for(tab.target.as_ref()),
            provider: tab.provider,
            databases,
            schemas,
            frequency,
            state,
            foreign_keys,
        })
    }

    /// 记录一次实际执行的语句里的标识符词频；只用于同分排序。
    pub fn record_frequency(&mut self, sql: &str) {
        self.completion_revision = self.completion_revision.wrapping_add(1);
        for name in complete::identifiers(sql) {
            let slot = self.frequency.entry(name).or_insert(0);
            *slot = slot.saturating_add(1);
        }
        if self.frequency.len() > FREQUENCY_LIMIT {
            let mut entries: Vec<(String, u32)> = self.frequency.iter().map(|(name, count)| (name.clone(), *count)).collect();
            entries.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
            entries.truncate(FREQUENCY_LIMIT);
            self.frequency = entries.into_iter().collect();
        }
    }

    fn accept_assist(&mut self, tasks: &TaskBoard, ticket: &Ticket, apply: impl FnOnce(&mut TabState)) -> bool {
        if !self.tabs.iter().any(|tab| tab.id == ticket.tab_id) {
            return false;
        }
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == ticket.tab_id) else {
            return false;
        };
        if tab.version != ticket.version {
            return false;
        }
        match tasks.accept(&owner(&ticket.tab_id), ticket.token, ()) {
            TaskOutcome::Current { .. } => {
                if let Some(tab) = self.tab_mut(&ticket.tab_id) {
                    if tab.version != ticket.version {
                        return false;
                    }
                    apply(tab);
                }
                true
            }
            TaskOutcome::Cancelled { .. } | TaskOutcome::Stale { .. } => false,
        }
    }

    fn push(&mut self, draft: String, target: Option<Target>, keep_provider: bool) -> String {
        self.seq += 1;
        let id = format!("q{}", self.seq);
        let title_n = self.tabs.len() + 1;
        self.tabs.push(TabState {
            id: id.clone(),
            title: format!("query {title_n}"),
            draft,
            selection: (0, 0),
            head: 0,
            version: 1,
            target,
            running: false,
            cancelled: false,
            executed: false,
            executed_sql: None,
            running_draft: None,
            token: None,
            run_id: None,
            results: Vec::new(),
            result_column_types: Vec::new(),
            status: String::new(),
            lint: Vec::new(),
            completions: Vec::new(),
            outline: Vec::new(),
            outline_stamp: None,
            pending: None,
            pending_risk: None,
            provider: keep_provider,
            note: String::new(),
            statement: 0,
            run_origin: None,
            run_target: None,
            results_target: None,
            results_fresh: false,
            terminal_token: None,
            cancel_summary: None,
            pinned: Vec::new(),
            log: Vec::new(),
            log_batch: 0,
            result_view: ResultView::Current,
            run_seq: 0,
            pin_seq: 0,
        });
        self.active = Some(id.clone());
        self.refresh_outline();
        id
    }

    fn active_tab(&self) -> Option<&TabState> {
        let id = self.active.as_deref()?;
        self.tabs.iter().find(|tab| tab.id == id)
    }

    fn active_mut(&mut self) -> Option<&mut TabState> {
        let id = self.active.clone()?;
        self.tabs.iter_mut().find(|tab| tab.id == id)
    }

    fn tab_mut(&mut self, id: &str) -> Option<&mut TabState> {
        self.tabs.iter_mut().find(|tab| tab.id == id)
    }
}

impl Default for Desk {
    fn default() -> Self {
        Self::new()
    }
}

pub enum BeginRun {
    Ready(PreparedRun),
    Variables(Vec<VariableInput>),
    /// 这批 SQL 里有需要确认的风险语句：确认前一条都不发送。
    Risks(Box<RiskPrompt>),
    Rejected(String),
}

/// 执行前风险确认面板要展示的内容：目标、原 SQL 与每条语句的实际后果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RiskPrompt {
    pub connection_id: String,
    pub connection_name: String,
    pub database: String,
    pub schema: String,
    pub engine: String,
    pub environment: String,
    /// 需要确认的语句（切分后的顺序与原文一致）。
    pub statements: Vec<super::risk::RiskStatement>,
    /// 同一批里直通执行的只读/无风险语句数，用来解释「只拦下这几条」。
    pub passthrough: usize,
    /// 评估说明，例如 MySQL 多步 DDL 的隐式提交。
    pub notices: Vec<String>,
}

impl RiskPrompt {
    /// 这批 SQL 一共切出几条语句。
    pub fn total(&self) -> usize {
        self.statements.len() + self.passthrough
    }
}

pub struct PreparedRun {
    pub tab_id: String,
    pub token: TaskToken,
    pub version: u64,
    pub sql: String,
    pub connection_id: String,
    pub connection_name: String,
    pub database: String,
    pub engine: String,
    pub limit: u64,
    /// 界面线程已经取到的只读守卫快照；执行任务直接使用，避免再次读取配置库。
    pub(crate) guarded: Option<crate::application::guard::State>,
}

#[allow(dead_code)]
pub async fn execute_prepared(service: &Arc<Service>, query: &commands::QueryState, prepared: &PreparedRun) -> Result<RunDto, String> {
    let started = commands::start_run(
        service,
        query,
        StartRequest {
            connection_id: prepared.connection_id.clone(),
            connection_name: prepared.connection_name.clone(),
            database: prepared.database.clone(),
            engine: prepared.engine.clone(),
            sql: prepared.sql.clone(),
            limit: prepared.limit,
            timeout_ms: None,
        },
    )
    .await?;
    for _ in 0..400 {
        let snap = commands::poll_run(query, &started.id, false).await?;
        if !snap.batch_state().is_pending() {
            return Ok(snap);
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    Err("执行没有结束".to_owned())
}

#[allow(dead_code)]
pub async fn cancel_run(service: &Arc<Service>, query: &commands::QueryState, run_id: &str) -> Result<RunDto, String> {
    commands::request_cancel(service, query, run_id).await
}

pub struct TreeLoad {
    pub objects: Vec<TreeObject>,
    pub databases: Vec<String>,
    pub columns: HashMap<String, Vec<ColumnMeta>>,
    /// 对象注释，键与 columns 相同；读不到注释时不出现。
    pub comments: HashMap<String, String>,
    pub foreign_keys: Vec<assist::ForeignKey>,
    pub links: Vec<OpenLink>,
    pub failures: Vec<String>,
}

pub struct CatalogListing {
    pub objects: Vec<TreeObject>,
    pub databases: Vec<String>,
    pub failures: Vec<String>,
}

/// 把已有 catalog 结果收成查询树。只保留表和视图，并带上连接、库和引擎。
/// 连接、库或 schema 的 error 记成失败，不用空列表表示没读到。
pub fn objects_from_catalog(connection_id: &str, connection_name: &str, engine: &str, body: &ConnectionBody) -> CatalogListing {
    let mut objects = Vec::new();
    let mut databases = Vec::new();
    let mut failures = Vec::new();
    if let Some(error) = body.error.as_ref().filter(|error| !error.is_empty()) {
        failures.push(error.clone());
    }
    for database in &body.databases {
        if !database.name.is_empty() && !databases.iter().any(|name| name == &database.name) {
            databases.push(database.name.clone());
        }
        if let Some(error) = database.error.as_ref().filter(|error| !error.is_empty()) {
            let scope = if database.name.is_empty() { "database".to_owned() } else { database.name.clone() };
            failures.push(format!("{scope}: {error}"));
        }
        for schema in &database.schemas {
            if let Some(error) = schema.error.as_ref().filter(|error| !error.is_empty()) {
                let scope = if schema.name.is_empty() { database.name.clone() } else { format!("{}.{}", database.name, schema.name) };
                failures.push(format!("{scope}: {error}"));
            }
            for object in &schema.objects {
                let kind = match object.kind {
                    ObjectKind::Table => "table",
                    ObjectKind::View => "view",
                    _ => continue,
                };
                objects.push(TreeObject {
                    connection_id: connection_id.to_owned(),
                    connection_name: connection_name.to_owned(),
                    engine: engine.to_owned(),
                    database: database.name.clone(),
                    schema: schema.name.clone(),
                    name: object.name.clone(),
                    kind: kind.to_owned(),
                });
            }
        }
    }
    CatalogListing { objects, databases, failures }
}

/// 对象树读取上限来自设置 object_page；默认 100，不把所有对象一次读进来。
pub async fn load_tree(service: &Arc<Service>, page: usize) -> Result<TreeLoad, String> {
    let page = page.max(1);
    let records = service.list().await?;
    let mut objects = Vec::new();
    let mut databases = Vec::new();
    let mut columns = HashMap::new();
    let mut comments = HashMap::new();
    let mut foreign_keys = Vec::new();
    let mut links = Vec::new();
    let mut failures = Vec::new();
    for record in records {
        let Some(session) = service.catalog_session(&record.saved.id) else {
            continue;
        };
        let engine = record.saved.engine.as_str().to_owned();
        let mut db_names = Vec::new();
        if let Some(name) = record.saved.database.clone().filter(|name| !name.is_empty()) {
            db_names.push(name);
        }
        // 经执行通道列对象的引擎（单文件引擎）不走目录读取。
        let listing = crate::adapters::query::syntax_named(&engine).and_then(|syntax| syntax.editor_object_listing());
        if let Some(listing_sql) = listing {
            let parsed = crate::adapters::registry::sql_engine(&engine);
            let main = crate::adapters::query::sql_syntax(parsed).fixed_database().unwrap_or_default();
            if !db_names.iter().any(|name| name == main) {
                db_names.push(main.to_owned());
            }
            let transport = service.cancel_transport(&record.saved.id).unwrap_or_default();
            // 外键读取要另外借用同一个会话，执行器拿走它之前先留一份句柄。
            let key_session = session.clone();
            let driver = LiveDriver::attach(session, &engine, main, transport, None).await?;
            let flag = Arc::new(AtomicBool::new(false));
            let listed = driver.run(listing_sql, page, &flag).await.outcome.map_err(|err| err.to_string())?;
            let _ = driver.finish().await;
            for row in listed.rows {
                let Some(name) = row.first().and_then(|cell| cell.clone()) else {
                    continue;
                };
                let kind = row.get(1).and_then(|cell| cell.clone()).unwrap_or_else(|| "table".to_owned());
                objects.push(TreeObject {
                    connection_id: record.saved.id.clone(),
                    connection_name: record.saved.name.clone(),
                    engine: engine.clone(),
                    database: main.to_owned(),
                    schema: String::new(),
                    name: name.clone(),
                    kind,
                });
                if let Ok(info) = read_columns(service, &record.saved.id, &engine, main, &name).await {
                    columns.insert(column_key(&record.saved.id, main, "", &name), info);
                }
                if let Ok(keys) = super::meta::read_table_keys(&key_session, parsed, main, "", &name).await {
                    collect_keys(&mut foreign_keys, &record.saved.id, main, "", &name, keys);
                }
            }
        } else if let Ok(parsed) = Engine::parse(&engine) {
            let body = crate::catalog::nav_read::metadata_read(crate::catalog::read::read_catalog_outline(parsed, &session)).await?;
            let listing = objects_from_catalog(&record.saved.id, &record.saved.name, &engine, &body);
            // 目录只给对象名；列和外键按对象按需再读，单个对象失败只记原因，不清空兄弟节点。
            for object in &listing.objects {
                match crate::catalog::detail::read_column_meta(&session, parsed, &object.database, &object.schema, &object.name).await {
                    Ok(meta) if !meta.is_empty() => {
                        columns.insert(
                            column_key(&object.connection_id, &object.database, &object.schema, &object.name),
                            meta,
                        );
                    }
                    Ok(_) => {}
                    Err(error) => failures.push(format!("{}: {error}", object_label(object))),
                }
            }
            // 对象注释按库/模式读一次；读不到只是没有注释，不记成失败，也不编造。
            let mut scopes: Vec<(String, String)> = Vec::new();
            for object in &listing.objects {
                let scope = (object.database.clone(), object.schema.clone());
                if !scopes.contains(&scope) {
                    scopes.push(scope);
                }
            }
            for (database, schema) in &scopes {
                if let Ok(found) = crate::catalog::detail::read_table_comments(&session, parsed, database, schema).await {
                    for (name, comment) in found {
                        comments.insert(column_key(&record.saved.id, database, schema, &name), comment);
                    }
                }
            }
            for object in listing.objects.iter().filter(|object| object.kind == "table") {
                let Ok(keys) = super::meta::read_table_keys(&session, parsed, &object.database, &object.schema, &object.name).await else {
                    continue;
                };
                collect_keys(
                    &mut foreign_keys,
                    &object.connection_id,
                    &object.database,
                    &object.schema,
                    &object.name,
                    keys,
                );
            }
            objects.extend(listing.objects);
            failures.extend(listing.failures);
            for name in listing.databases {
                if !name.is_empty() && !db_names.iter().any(|have| have == &name) {
                    db_names.push(name);
                }
            }
        }
        for name in &db_names {
            if !name.is_empty() && !databases.iter().any(|have| have == name) {
                databases.push(name.clone());
            }
        }
        links.push(OpenLink {
            id: record.saved.id.clone(),
            name: record.saved.name.clone(),
            engine,
            databases: db_names,
            environment: record.saved.env.clone(),
        });
    }
    Ok(TreeLoad { objects, databases, columns, comments, foreign_keys, links, failures })
}

async fn read_columns(service: &Arc<Service>, connection_id: &str, engine: &str, database: &str, table: &str) -> Result<Vec<ColumnMeta>, String> {
    let session = service.catalog_session(connection_id).ok_or_else(|| "连接没有打开".to_owned())?;
    let sql = crate::adapters::query::syntax_named(engine)
        .and_then(|syntax| syntax.editor_column_listing(table))
        .ok_or_else(|| "这个引擎不经执行通道读列".to_owned())?;
    let transport = service.cancel_transport(connection_id).unwrap_or_default();
    let driver = LiveDriver::attach(session, engine, database, transport, None).await?;
    let flag = Arc::new(AtomicBool::new(false));
    let info = driver.run(&sql, 200, &flag).await.outcome.map_err(|stop| match stop {
        super::exec::StatementStop::Error { message, .. } | super::exec::StatementStop::Unknown { message } | super::exec::StatementStop::Cancelled { message } => message,
    })?;
    let _ = driver.finish().await;
    Ok(sqlite_column_meta(&info.columns, &info.rows))
}

/// 列清单结果按列名取 name / type / notnull / pk；这类引擎没有列注释。
fn sqlite_column_meta(columns: &[String], rows: &[Vec<Option<String>>]) -> Vec<ColumnMeta> {
    let find = |name: &str| columns.iter().position(|column| column.eq_ignore_ascii_case(name));
    let name_at = find("name").unwrap_or(1);
    let type_at = find("type");
    let notnull_at = find("notnull");
    let pk_at = find("pk");
    rows.iter()
        .filter_map(|row| {
            let name = row.get(name_at).and_then(|cell| cell.clone())?;
            let type_name = type_at.and_then(|at| row.get(at).cloned().flatten()).unwrap_or_default();
            let nullable = notnull_at.and_then(|at| row.get(at).cloned().flatten()).map(|flag| flag.trim() != "1");
            let primary = pk_at.and_then(|at| row.get(at).cloned().flatten()).is_some_and(|flag| {
                let flag = flag.trim();
                !flag.is_empty() && flag != "0"
            });
            Some(ColumnMeta { name, type_name, nullable, comment: String::new(), primary, foreign_key: false })
        })
        .collect()
}

/// 快照是否还表示执行中。只有 running / cancel-requested 会继续等下一批行，
/// 其余状态都是终态（完成、失败、取消、结果未知）。
#[allow(dead_code)] // 兼容旧调用方（导出测试等）的 wire 状态判断；内部使用 BatchState。
pub fn run_pending(status: &str) -> bool {
    BatchState::from_wire(status).is_pending()
}

fn statement_view(statement: commands::StatementDto) -> StatementView {
    StatementView {
        sql: statement.sql,
        sent_sql: statement.sent_sql,
        rewrite: statement.rewrite,
        rewrite_anchor: None,
        status: statement.status,
        message: statement.message,
        columns: statement.columns,
        rows: statement.rows,
        truncated: statement.truncated,
        affected: statement.affected,
        elapsed_ms: statement.elapsed_ms,
        error_at: statement.error_at,
        error_code: statement.error_code,
        error: statement.error,
        range: None,
        error_mark: None,
        result_set: statement.result_set,
    }
}

/// 消息页的一条整次执行记录：同一条长错误只说一次。语句记录里已经写了同样的文本时不再堆一条，
/// 避免结果头、语句记录和整次执行记录里同一段报错重复出现。
fn push_run_log(tab: &mut TabState, entry: LogEntry) {
    let message = entry.message.trim();
    let repeated = !message.is_empty() && tab.log.iter().any(|have| have.message.trim() == message);
    if !repeated {
        tab.log.push(entry);
    }
}

/// 执行被取消或整体失败时：本次执行已经流式到达的语句（不含仍在执行的那条）按顺序补进消息页。
/// 消息页在发起执行时已清空；已经有逐条记录（终态之后）时不重复补。
fn fill_partial_log(tab: &mut TabState) {
    if tab.log.iter().any(|entry| entry.statement.is_some()) {
        return;
    }
    // results 里可能还是上一次执行的结果：只有本次执行的快照写进来过才算数。
    if !tab.results_fresh {
        return;
    }
    tab.log = finished_log_entries(&tab.results);
}

/// 这次执行对应草稿里的哪段文本。普通执行就是 pick；变量确认后的执行对应替换前的 pick；
/// “加载更多”重放上一条结果时对应那条结果在草稿里的范围。都对不上时退回送出的文本本身。
/// 执行前风险确认：只有关系型工作台（五类 SQL 引擎）走这条判定，
/// Redis 命令风险与 MongoDB 写守卫留在各自的应用层，不在这里重复。
fn risk_prompt(target: &Target, sql: &str) -> Option<RiskPrompt> {
    if crate::adapters::query::workbench_named(&target.engine) != Some(crate::adapters::Workbench::Relational) {
        return None;
    }
    let report = super::risk::assess(&target.engine, sql);
    if !report.needs_confirmation() {
        return None;
    }
    Some(RiskPrompt {
        connection_id: target.connection_id.clone(),
        connection_name: target.connection_name.clone(),
        database: target.database.clone(),
        schema: target.schema.clone(),
        engine: target.engine.clone(),
        environment: target.environment.clone(),
        statements: report.statements,
        passthrough: report.passthrough,
        notices: report.notices,
    })
}

fn run_origin(tab: &TabState, pick: &RunPick, overridden: bool, engine: &str) -> RunOrigin {
    let sent = pick.sql.clone();
    let exact = || RunOrigin { from: pick.from, sql: sent.clone(), sent: sent.clone(), engine: engine.to_owned() };
    if !overridden {
        return exact();
    }
    if let Some(pending) = tab.pending.as_ref().filter(|pending| pending.confirmed.as_deref() == Some(sent.as_str())) {
        return RunOrigin { from: pending.pick.from, sql: pending.pick.sql.clone(), sent, engine: engine.to_owned() };
    }
    // 风险确认后的执行：发送的就是确认面板里那份文本，位置沿用原来那次 pick。
    if let Some(pending) = tab.pending_risk.as_ref().filter(|pending| pending.confirmed.as_deref() == Some(sent.as_str())) {
        return RunOrigin { from: pending.pick.from, sql: pending.pick.sql.clone(), sent, engine: engine.to_owned() };
    }
    let replayed = tab.results.iter().filter(|view| view.sql == sent).find_map(|view| {
        let (start, end) = view.range?;
        tab.draft.get(start..end).map(|text| (start, text.to_owned()))
    });
    if let Some((from, sql)) = replayed {
        return RunOrigin { from, sql, sent, engine: engine.to_owned() };
    }
    exact()
}

/// 把这批结果放回草稿：按发起时草稿一侧的切分算出每条语句的范围，再把失败语句的错误位置加上语句起点。
/// 送出的语句与草稿里那条一致时按驱动给的位置标记；不一致（例如变量已替换）但两边切出的条数相同时，
/// 按序号对应，位置不再可信，失败语句整条标错。草稿在这期间改过时不给范围，也不给标记。
fn place_statements(draft: &str, origin: &RunOrigin, results: &mut [StatementView]) {
    let drafted = super::split::split_sql(&origin.engine, &origin.sql).pieces;
    let aligned = origin.sent != origin.sql
        && super::split::split_sql(&origin.engine, &origin.sent).pieces.len() == drafted.len();
    // 同一条语句的后续结果集不占新的语句位置：沿用前一个结果的草稿范围。
    let mut pieces = drafted.iter();
    let mut previous: Option<(usize, usize)> = None;
    for view in results.iter_mut() {
        if view.result_set.is_some_and(|(at, _)| at > 0) {
            view.range = previous;
            continue;
        }
        let Some(piece) = pieces.next() else {
            break;
        };
        previous = None;
        let exact = view.sql == piece.text;
        if !exact && !aligned {
            continue;
        }
        let start = origin.from + piece.start;
        let end = origin.from + piece.end;
        if draft.get(start..end) != Some(piece.text.as_str()) {
            continue;
        }
        view.range = Some((start, end));
        previous = view.range;
        // 自动插入/替换的位置只落到原草稿这一条语句里；越界时停在语句末尾，不外延。
        // 这里只记录"改写发生在哪"给展示与测试用，定位与错误标记始终走下面的 error_mark。
        view.rewrite_anchor = view.rewrite.as_ref().map(|rewrite| start.saturating_add(rewrite.at).min(end));
        if matches!(view.state(), StatementState::Error | StatementState::Unknown | StatementState::Unrecognized) {
            let at = if exact { view.error_at } else { None };
            view.error_mark = Some(error_mark(draft, (start, end), at));
        }
    }
}

/// 语句内的错误位置换算成草稿位置。字符偏移换成字节偏移；行号加上语句起点所在行，
/// 并且不越过语句最后一行。没有位置时整条语句标错。
pub fn error_mark(draft: &str, range: (usize, usize), at: Option<ErrorAt>) -> ErrorMark {
    let (start, end) = range;
    let statement = draft.get(start..end).unwrap_or("");
    match at {
        Some(ErrorAt::Char(offset)) => {
            let byte = statement.char_indices().nth(offset).map(|(byte, _)| byte).unwrap_or(statement.len());
            ErrorMark::Offset(start + byte)
        }
        Some(ErrorAt::Line(line)) => {
            let first = draft.get(..start).unwrap_or("").matches('\n').count();
            let last = first + statement.matches('\n').count();
            ErrorMark::Line((first + line.saturating_sub(1)).min(last))
        }
        None => ErrorMark::Statement,
    }
}

fn owner(id: &str) -> String {
    format!("query-tab-{id}")
}

/// 把一次外键读取的结果并进树，身份取这张表所在的连接/库/模式。
fn collect_keys(
    into: &mut Vec<assist::ForeignKey>,
    connection_id: &str,
    database: &str,
    schema: &str,
    table: &str,
    keys: Vec<super::meta::TableKey>,
) {
    for key in keys {
        into.push(assist::ForeignKey {
            connection_id: connection_id.to_owned(),
            database: database.to_owned(),
            from_schema: schema.to_owned(),
            from_table: table.to_owned(),
            from_columns: key.columns,
            to_schema: key.ref_schema,
            to_table: key.ref_table,
            to_columns: key.ref_columns,
        });
    }
}

/// 失败说明里的对象路径：库.模式.对象，空的部分跳过。
fn object_label(object: &TreeObject) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if !object.database.is_empty() {
        parts.push(&object.database);
    }
    if !object.schema.is_empty() {
        parts.push(&object.schema);
    }
    parts.push(&object.name);
    parts.join(".")
}

fn column_key(connection_id: &str, database: &str, schema: &str, table: &str) -> String {
    format!(
        "{connection_id}\u{1}{database}\u{1}{}\u{1}{}",
        schema.to_ascii_lowercase(),
        table.to_ascii_lowercase()
    )
}

fn assist_text(key: &str) -> String {
    crate::i18n::text(crate::i18n::Locale::ZhCn, key)
}

pub fn sync_draft(link: &mut DraftLink, model_draft: &str) -> DraftSync {
    if model_draft != link.applied {
        if link.dirty && link.editor != link.applied && model_draft == link.editor {
            link.applied = model_draft.to_owned();
            link.dirty = false;
            return DraftSync::Same;
        }
        link.editor = model_draft.to_owned();
        link.applied = model_draft.to_owned();
        link.dirty = false;
        DraftSync::Pull
    } else if link.dirty && link.editor != model_draft {
        let push = link.editor.clone();
        link.applied = push.clone();
        link.dirty = false;
        DraftSync::Push(push)
    } else {
        DraftSync::Same
    }
}

trait StopText {
    fn to_string(&self) -> String;
}

impl StopText for super::exec::StatementStop {
    fn to_string(&self) -> String {
        match self {
            super::exec::StatementStop::Error { message, .. } | super::exec::StatementStop::Unknown { message } | super::exec::StatementStop::Cancelled { message } => message.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::Service;

    #[test]
    fn external_drafts_do_not_execute_and_stale_assist_is_dropped() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        let first = desk.new_query();
        desk.set_draft("SELECT 1");
        let ticket = desk.issue(&tasks).unwrap();
        desk.set_draft("SELECT 2");
        assert!(!desk.accept_lint(&tasks, &ticket, vec![LintFinding { start: 0, end: 1, message_key: "query.split.quoteUnclosed" }]));
        assert!(desk.lint().is_empty());
        assert!(desk.load_draft("SELECT loaded", None, &tasks));
        assert!(!desk.executed());
        assert_eq!(desk.executions(), 0);
        assert_eq!(desk.draft(), "SELECT loaded");
        desk.restore(vec![("SELECT restored".to_owned(), None)], &tasks);
        assert_eq!(desk.draft(), "SELECT restored");
        assert!(!desk.executed());
        assert!(desk.results().is_empty());
        let mut link = DraftLink { applied: String::new(), editor: String::new(), dirty: false };
        assert_eq!(sync_draft(&mut link, "SELECT loaded"), DraftSync::Pull);
        assert!(!desk.executed());
        let _ = first;
    }

    #[test]
    fn closing_or_switching_drops_late_results() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("notes", "笔记", "sqlite", "main");
        desk.set_draft("SELECT 1");
        let ticket = match desk.begin_run(&tasks, RunScope::Script, None) {
            BeginRun::Ready(prepared) => Ticket { tab_id: prepared.tab_id, token: prepared.token, version: prepared.version },
            other => panic!("expected a run, got variables/reject: {}", match other {
                BeginRun::Rejected(reason) => reason,
                BeginRun::Variables(_) => "variables".to_owned(),
                BeginRun::Ready(_) => String::new(),
                BeginRun::Risks(_) => "risks".to_owned(),
            }),
        };
        let other = desk.new_query();
        let late = empty_run("late");
        assert!(desk.accept_run(&tasks, &ticket, late));
        assert!(desk.results().is_empty(), "the new tab must not receive the old run");
        assert!(desk.switch_to(&ticket.tab_id));
        assert_eq!(desk.results().len(), 1);
        desk.close_tab(&ticket.tab_id, &tasks);
        let newer = desk.issue(&tasks);
        assert!(newer.is_some());
        assert!(!desk.accept_run(&tasks, &ticket, empty_run("after-close")));
        assert_eq!(desk.active_id(), Some(other.as_str()));
    }

    #[test]
    fn cancel_beats_a_late_success_and_selection_is_exact() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("notes", "笔记", "sqlite", "main");
        let sql = "SELECT 1;\nSELECT 2;";
        desk.set_draft(sql);
        let from = sql.find("ELECT 2").unwrap();
        desk.set_selection(from, from + "ELECT 2".len(), from);
        let exact = match desk.begin_run(&tasks, RunScope::Auto, None) {
            BeginRun::Ready(prepared) => prepared,
            BeginRun::Rejected(reason) => panic!("{reason}"),
            BeginRun::Variables(_) | BeginRun::Risks(_) => panic!("variables"),
        };
        assert_eq!(exact.sql, "ELECT 2");
        assert_eq!(desk.draft(), sql);
        let exact_ticket = Ticket { tab_id: exact.tab_id.clone(), token: exact.token, version: exact.version };
        let _ = desk.cancel(&tasks);
        assert_eq!(desk.status(), "cancel-requested", "取消请求不提前写成最终已取消");
        assert!(desk.running_ids().contains(&exact.tab_id), "取消请求期间仍等待终态");
        // 取消请求不再立即放开第二次执行：必须先收到原运行的终态。
        assert!(matches!(desk.begin_run(&tasks, RunScope::Current, None), BeginRun::Rejected(_)));
        let mut terminal = empty_run("cancelled-1");
        terminal.status = "cancelled".to_owned();
        terminal.cancel = "confirmed".to_owned();
        terminal.statements[0].status = "cancelled".to_owned();
        assert!(desk.accept_run(&tasks, &exact_ticket, terminal), "取消后的终态快照被接收");
        assert_eq!(desk.status(), "cancelled");
        assert!(!desk.running_ids().contains(&exact.tab_id));
        assert!(desk.results()[0].state() == StatementState::Cancelled, "逐语句终态保留");
        assert!(desk.cancel_summary().is_some_and(|summary| summary.confirmed()));

        desk.set_selection(0, 0, 0);
        let prepared = match desk.begin_run(&tasks, RunScope::Current, None) {
            BeginRun::Ready(prepared) => prepared,
            BeginRun::Rejected(reason) => panic!("{reason}"),
            BeginRun::Variables(_) | BeginRun::Risks(_) => panic!("variables"),
        };
        assert_eq!(prepared.sql.trim(), "SELECT 1;");
        let ticket = Ticket { tab_id: prepared.tab_id, token: prepared.token, version: prepared.version };
        // 旧运行迟到快照按 token 拒绝，不污染新批次。
        assert!(!desk.accept_run(&tasks, &exact_ticket, empty_run("too-late")));
        assert!(desk.running_ids().contains(&ticket.tab_id));
        assert!(desk.results().is_empty(), "新批次清空未固定结果，旧结果不能重新出现");
        assert!(desk.accept_run(&tasks, &ticket, empty_run("accepted")));
        assert_eq!(desk.status(), "ok");
    }

    #[tokio::test]
    async fn object_page_limits_how_many_tree_objects_are_read() {
        let dir = std::env::temp_dir().join(format!("rillsql-desk-page-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("many.sqlite");
        let setup = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
            .await
            .unwrap();
        for statement in [
            "CREATE TABLE alpha (id INTEGER PRIMARY KEY)",
            "CREATE TABLE beta (id INTEGER PRIMARY KEY)",
            "CREATE TABLE gamma (id INTEGER PRIMARY KEY)",
        ] {
            sqlx::query(statement).execute(&setup).await.unwrap();
        }
        setup.close().await;

        let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
        service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
        let limited = load_tree(&service, 2).await.unwrap();
        assert_eq!(limited.objects.len(), 2, "object_page 应限制对象读取数量");
        let all = load_tree(&service, 100).await.unwrap();
        assert_eq!(all.objects.len(), 3);
    }

    #[tokio::test]
    async fn tree_open_runs_a_real_select_and_cancel_does_not_replay() {
        let dir = std::env::temp_dir().join(format!("rillsql-desk-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("items.sqlite");
        let setup = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
            .await
            .unwrap();
        sqlx::query("CREATE TABLE item (id INTEGER PRIMARY KEY, label TEXT)")
            .execute(&setup)
            .await
            .unwrap();
        sqlx::query("INSERT INTO item (id, label) VALUES (1, '真实')")
            .execute(&setup)
            .await
            .unwrap();
        setup.close().await;

        let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
        service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
        let query = commands::QueryState::new(dir.join("query-history.sqlite"));
        let loaded = load_tree(&service, 100).await.unwrap();
        let objects = loaded.objects.clone();
        let databases = loaded.databases.clone();
        let columns = loaded.columns.clone();
        assert!(objects.iter().any(|object| object.name == "item"), "{objects:?}");
        assert!(databases.iter().any(|name| name == "main"));
        assert!(loaded.links.iter().any(|link| link.id == "notes" && link.engine == "sqlite"));

        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.set_objects(objects.clone(), databases);
        for (key, cols) in &columns {
            let mut parts = key.split('\u{1}');
            let _ = parts.next();
            let _ = parts.next();
            let schema = parts.next().unwrap_or("");
            let table = parts.next().unwrap_or("");
            desk.remember_table_columns("notes", "main", schema, table, cols.clone());
        }
        let object = objects.iter().find(|object| object.name == "item").unwrap();
        desk.open_object(object);
        let target = desk.target().unwrap();
        assert_eq!(target.connection_id, "notes");
        assert_eq!(target.database, "main");
        assert!(desk.draft().contains("item"));
        assert!(!desk.executed());
        assert!(desk.select_database("main"));
        desk.set_provider(true);
        let expanded = desk.expand_active();
        assert!(expanded.ok, "{expanded:?}");
        assert!(desk.draft().contains("label"));
        assert!(!desk.executed());

        desk.set_draft("SELECT label FROM item");
        desk.set_selection(0, 0, 0);
        let prepared = match desk.begin_run(&tasks, RunScope::Script, None) {
            BeginRun::Ready(prepared) => prepared,
            BeginRun::Rejected(reason) => panic!("{reason}"),
            BeginRun::Variables(_) | BeginRun::Risks(_) => panic!("variables"),
        };
        assert_eq!(prepared.sql, "SELECT label FROM item");
        let ticket = Ticket { tab_id: prepared.tab_id.clone(), token: prepared.token, version: prepared.version };
        let finished = execute_prepared(&service, &query, &prepared).await.unwrap();
        assert!(desk.accept_run(&tasks, &ticket, finished), "current result should land");
        assert_eq!(desk.results()[0].rows, vec![vec![Some("真实".to_owned())]]);
        assert!(desk.executed());

        desk.set_draft("SELECT 1 AS a;\nSELECT 2 AS b;");
        let multi = match desk.begin_run(&tasks, RunScope::Script, None) {
            BeginRun::Ready(prepared) => prepared,
            BeginRun::Rejected(reason) => panic!("{reason}"),
            BeginRun::Variables(_) | BeginRun::Risks(_) => panic!("variables"),
        };
        let multi_ticket = Ticket { tab_id: multi.tab_id.clone(), token: multi.token, version: multi.version };
        let multi_done = execute_prepared(&service, &query, &multi).await.unwrap();
        assert!(desk.accept_run(&tasks, &multi_ticket, multi_done));
        assert_eq!(desk.results().len(), 2);

        let history = query.history().await.unwrap().list().await.unwrap();
        desk.load_draft(history[0].sql.clone(), None, &tasks);
        assert!(!desk.executed());
        assert!(desk.results().is_empty());
        assert_eq!(desk.executions(), 2);

        desk.set_draft("WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 5000000) SELECT sum(x) FROM c");
        let slow = match desk.begin_run(&tasks, RunScope::Script, None) {
            BeginRun::Ready(prepared) => prepared,
            BeginRun::Rejected(reason) => panic!("{reason}"),
            BeginRun::Variables(_) | BeginRun::Risks(_) => panic!("variables"),
        };
        let started = commands::start_run(
            &service,
            &query,
            StartRequest {
                connection_id: slow.connection_id.clone(),
                connection_name: slow.connection_name.clone(),
                database: slow.database.clone(),
                engine: slow.engine.clone(),
                sql: slow.sql.clone(),
                limit: slow.limit,
                timeout_ms: None,
            },
        )
        .await
        .unwrap();
        desk.note_run(&slow.tab_id, &started.id);
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        let run_id = desk.cancel(&tasks).unwrap();
        assert_eq!(desk.status(), "cancel-requested");
        let _ = cancel_run(&service, &query, &run_id).await.unwrap();
        let ended = execute_prepared_wait(&query, &started.id).await;
        let slow_ticket = Ticket { tab_id: slow.tab_id, token: slow.token, version: slow.version };
        assert!(desk.accept_run(&tasks, &slow_ticket, ended), "取消请求后的终态仍落到结果与消息");
        assert_eq!(desk.status(), "cancelled");
        assert!(desk.results().iter().any(|view| view.state() == StatementState::Cancelled || view.state() == StatementState::Skipped));
        assert!(desk.cancel_summary().is_some(), "取消摘要保留服务器确认与未发送事实");
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn execute_prepared_wait(query: &commands::QueryState, id: &str) -> RunDto {
        for _ in 0..400 {
            let snap = commands::poll_run(query, id, false).await.unwrap();
            if !matches!(snap.status.as_str(), "running" | "cancel-requested") {
                return snap;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("取消后的查询没有结束");
    }

    fn empty_run(id: &str) -> RunDto {
        RunDto {
            id: id.to_owned(),
            connection_id: "notes".to_owned(),
            connection_name: "笔记".to_owned(),
            database: "main".to_owned(),
            engine: "sqlite".to_owned(),
            status: "ok".to_owned(),
            cancel: "none".to_owned(),
            cancel_message: String::new(),
            via_ssh: false,
            fresh_channel: false,
            statements: vec![commands::StatementDto {
                sql: "SELECT 1".to_owned(),
                sent_sql: None,
                rewrite: None,
                status: "ok".to_owned(),
                message: String::new(),
                columns: vec!["n".to_owned()],
                column_types: vec!["integer".to_owned()],
                rows: vec![vec![Some("1".to_owned())]],
                truncated: false,
                affected: None,
                elapsed_ms: None,
                error_at: None,
                error_code: None,
                error: None,
                transaction: None,
                result_set: None,
            }],
            transaction: None,
            started_at: String::new(),
            elapsed_ms: 0,
        }
    }

    #[test]
    fn variables_and_failed_format_leave_the_draft() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("notes", "笔记", "sqlite", "main");
        desk.set_provider(true);
        desk.set_draft("SELECT :name");
        match desk.begin_run(&tasks, RunScope::Script, None) {
            BeginRun::Variables(fields) => assert_eq!(fields[0].key, "name"),
            BeginRun::Ready(_) => panic!("should wait for variables"),
            BeginRun::Risks(_) => panic!("should wait for risk confirmation"),
            BeginRun::Rejected(reason) => panic!("{reason}"),
        }
        assert_eq!(desk.draft(), "SELECT :name");
        let mut values = HashMap::new();
        values.insert("name".to_owned(), "a".to_owned());
        assert_eq!(desk.confirm_variables(&values).as_deref(), Some("SELECT 'a'"));
        assert_eq!(desk.draft(), "SELECT :name");
        desk.cancel_variables();
        desk.set_draft("select 'abc");
        let formatted = desk.format_active();
        assert!(!formatted.ok);
        assert_eq!(desk.draft(), "select 'abc");
        desk.open_database("notes", "笔记", "oracle", "main");
        desk.set_draft("select 1");
        let blocked = desk.format_active();
        assert!(!blocked.ok);
        assert_eq!(desk.draft(), "select 1");
    }

    #[test]
    fn new_query_picks_a_connection_and_reaches_start_run() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.new_query();
        assert!(desk.target().is_none());
        assert!(matches!(desk.begin_run(&tasks, RunScope::Script, None), BeginRun::Rejected(_)));
        desk.set_links(vec![OpenLink {
            id: "notes".to_owned(),
            name: "笔记".to_owned(),
            engine: "sqlite".to_owned(),
            databases: vec!["main".to_owned()],
            environment: "dev".to_owned(),
        }]);
        assert!(desk.select_database("main"));
        let target = desk.target().expect("bound");
        assert_eq!(target.connection_id, "notes");
        assert_eq!(target.database, "main");
        assert_eq!(target.engine, "sqlite");
        assert_eq!(target.environment, "dev");
        desk.set_draft("SELECT 1");
        match desk.begin_run(&tasks, RunScope::Script, None) {
            BeginRun::Ready(prepared) => {
                assert_eq!(prepared.sql, "SELECT 1");
                assert_eq!(prepared.connection_id, "notes");
                assert_eq!(prepared.database, "main");
            }
            BeginRun::Rejected(reason) => panic!("{reason}"),
            BeginRun::Variables(_) | BeginRun::Risks(_) => panic!("variables"),
        }
    }

    #[test]
    fn catalog_body_lists_tables_for_remote_engines() {
        // 没有连接 PostgreSQL、MySQL、MariaDB 或 SQL Server。这里只用 catalog 结构证明对象会进树。
        for (engine, schema) in [("postgres", "public"), ("mysql", ""), ("mariadb", ""), ("sqlserver", "dbo")] {
            let body = crate::catalog::ConnectionBody {
                error: None,
                foreign_keys: None,
                databases: vec![crate::catalog::DatabaseNode {
                    name: "app".to_owned(),
                    schemas: vec![crate::catalog::SchemaNode {
                        name: schema.to_owned(),
                        objects: vec![crate::catalog::ObjectRow::table("orders", None), crate::catalog::ObjectRow::view("orders_v")],
                        total: 2,
                        error: None,
                        kind_reports: Vec::new(),
                    }],
                    error: None,
                }],
            };
            let listing = objects_from_catalog("c1", "应用", engine, &body);
            assert!(listing.failures.is_empty(), "{engine}");
            assert_eq!(listing.databases, vec!["app".to_owned()]);
            let table = listing.objects.iter().find(|object| object.name == "orders").expect(engine);
            assert_eq!(table.kind, "table");
            assert_eq!(table.engine, engine);
            assert_eq!(table.database, "app");
            assert_eq!(table.connection_id, "c1");
            assert_eq!(table.schema, schema);
            let view = listing.objects.iter().find(|object| object.name == "orders_v").expect(engine);
            assert_eq!(view.kind, "view");
            assert_eq!(view.connection_name, "应用");
        }
    }

    #[test]
    fn truncated_result_is_kept_for_load_more() {
        let view = statement_view(commands::StatementDto {
            sql: "SELECT * FROM item".to_owned(),
            sent_sql: None,
            rewrite: None,
            status: "ok".to_owned(),
            message: String::new(),
            columns: vec!["id".to_owned()],
            column_types: vec!["INTEGER".to_owned()],
            rows: vec![vec![Some("1".to_owned())]],
            truncated: true,
            affected: None,
            elapsed_ms: None,
            error_at: None,
            error_code: None,
            error: None,
            transaction: None,
            result_set: None,
        });
        assert!(view.truncated, "截断标记必须跟到界面，才能提供加载更多");
    }

    #[test]
    fn load_more_can_raise_the_read_limit() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.new_query();
        desk.open_database("notes", "笔记", "sqlite", "main");
        desk.set_draft("SELECT * FROM item");
        let prepared = match desk.begin_run_limited(
            &tasks,
            RunScope::Current,
            Some("SELECT * FROM item".to_owned()),
            250,
        ) {
            BeginRun::Ready(prepared) => prepared,
            BeginRun::Rejected(reason) => panic!("{reason}"),
            BeginRun::Variables(_) | BeginRun::Risks(_) => panic!("variables"),
        };
        assert_eq!(prepared.limit, 250);
    }

    fn ready_ticket(desk: &mut Desk, tasks: &TaskBoard, sql: &str) -> Ticket {
        desk.set_draft(sql);
        // 有风险语句时按用户确认后的路径重跑一次：执行本身不变，只是先过确认。
        let begin = match desk.begin_run(tasks, RunScope::Script, None) {
            BeginRun::Risks(_) => {
                let confirmed = desk.confirm_risks().expect("确认风险后要执行的文本");
                desk.begin_run(tasks, RunScope::Script, Some(confirmed))
            }
            other => other,
        };
        match begin {
            BeginRun::Ready(prepared) => Ticket { tab_id: prepared.tab_id, token: prepared.token, version: prepared.version },
            BeginRun::Rejected(reason) => panic!("{reason}"),
            BeginRun::Variables(_) | BeginRun::Risks(_) => panic!("variables"),
        }
    }

    #[test]
    fn a_restarted_run_ignores_the_previous_ticket() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("notes", "笔记", "sqlite", "main");
        let old = ready_ticket(&mut desk, &tasks, "SELECT 1");
        assert!(desk.cancel(&tasks).is_none());
        assert_eq!(desk.status(), "cancel-requested", "取消请求保留终态等待");
        assert!(desk.running_ids().contains(&old.tab_id));
        let mut cancelled = empty_run("old-cancelled");
        cancelled.status = "cancelled".to_owned();
        cancelled.cancel = "confirmed".to_owned();
        cancelled.statements[0].status = "cancelled".to_owned();
        desk.finish_polled(&tasks, &old, Ok(cancelled), "已取消");
        assert_eq!(desk.status(), "cancelled");
        assert!(desk.results().iter().any(|view| view.state() == StatementState::Cancelled));
        assert!(desk.running_ids().is_empty());

        let restarted = ready_ticket(&mut desk, &tasks, "SELECT 2");
        assert!(desk.running_ids().contains(&restarted.tab_id));
        desk.finish_polled(&tasks, &old, Ok(empty_run("old-ok")), "已取消");
        assert!(desk.running_ids().contains(&restarted.tab_id), "旧终态不能清掉新的 running");
        assert_eq!(desk.status(), "running");
        assert!(desk.results().is_empty(), "新批次清空旧结果");
        assert!(desk.note_of(&restarted.tab_id).is_empty());
        desk.finish_polled(&tasks, &old, Err("旧错误".to_owned()), "已取消");
        assert!(desk.running_ids().contains(&restarted.tab_id));
        assert_ne!(desk.status(), "error");
        assert!(desk.accept_run(&tasks, &restarted, empty_run("new-ok")));
        desk.set_note(&restarted.tab_id, "");
        assert_eq!(desk.results().len(), 1);
        desk.finish_polled(&tasks, &old, Ok(empty_run("old-after")), "已取消");
        desk.finish_polled(&tasks, &old, Err("旧错误".to_owned()), "已取消");
        assert!(desk.note_of(&restarted.tab_id).is_empty(), "旧终态补上了取消文案或旧错误");
        assert_eq!(desk.results().len(), 1);
        assert_eq!(desk.status(), "ok");
        assert!(!desk.running_ids().contains(&restarted.tab_id));

        let superseded = ready_ticket(&mut desk, &tasks, "SELECT 3");
        assert!(desk.load_draft("SELECT loaded", None, &tasks));
        assert!(!desk.executed());
        assert!(desk.results().is_empty());
        assert_eq!(desk.draft(), "SELECT loaded");
        let again = ready_ticket(&mut desk, &tasks, "SELECT 4");
        desk.finish_polled(&tasks, &superseded, Ok(empty_run("stale-ok")), "已取消");
        desk.finish_polled(&tasks, &superseded, Err("过期错误".to_owned()), "已取消");
        assert!(desk.running_ids().contains(&again.tab_id), "load_draft 之后的旧终态清掉了新的 running");
        assert!(desk.results().is_empty());
        assert!(desk.accept_run(&tasks, &again, empty_run("again-ok")));
        desk.set_note(&again.tab_id, "");
        desk.finish_polled(&tasks, &superseded, Err("过期错误".to_owned()), "已取消");
        assert!(desk.note_of(&again.tab_id).is_empty());
        assert_eq!(desk.results().len(), 1);
        assert_eq!(desk.status(), "ok");
    }

    /// 分批读取的一次快照：行数随批次增长，status 描述这一批是否已结束。
    fn streaming_run(id: &str, status: &str, rows: &[&str]) -> RunDto {
        let mut run = empty_run(id);
        run.status = status.to_owned();
        let statement = &mut run.statements[0];
        statement.status = if run_pending(status) { "running" } else { "ok" }.to_owned();
        statement.rows = rows.iter().map(|value| vec![Some((*value).to_owned())]).collect();
        run
    }

    #[test]
    fn intermediate_snapshots_land_without_finishing_the_run() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("notes", "笔记", "sqlite", "main");
        let ticket = ready_ticket(&mut desk, &tasks, "SELECT n FROM item");
        assert!(desk.running_ids().contains(&ticket.tab_id));
        assert!(!desk.run_noted(&ticket.tab_id, "run-1"));

        // 第一批行到了：结果可见，但这条 SELECT 还没有结束。
        assert!(desk.accept_run(&tasks, &ticket, streaming_run("run-1", "running", &["1", "2"])));
        assert_eq!(desk.results()[0].rows.len(), 2);
        assert_eq!(desk.status(), "running");
        assert!(desk.running_ids().contains(&ticket.tab_id), "中间快照清掉了运行态");
        assert!(!desk.executed(), "只到一半的结果不能算已执行");
        assert_eq!(desk.executed_sql(&ticket.tab_id), None);
        assert!(desk.run_noted(&ticket.tab_id, "run-1"));
        match desk.begin_run(&tasks, RunScope::Script, None) {
            BeginRun::Rejected(reason) => assert!(reason.contains("正在执行"), "{reason}"),
            _ => panic!("中间快照之后又允许了一次执行"),
        }

        // 终态：行合并进最新结果，运行态和“已执行”这时才落定。
        assert!(desk.accept_run(&tasks, &ticket, streaming_run("run-1", "ok", &["1", "2", "3"])));
        assert_eq!(desk.results()[0].rows.len(), 3);
        assert!(!desk.running_ids().contains(&ticket.tab_id));
        assert_eq!(desk.status(), "ok");
        assert!(desk.executed());
        assert_eq!(desk.executed_sql(&ticket.tab_id).as_deref(), Some("SELECT n FROM item"));
    }

    #[test]
    fn a_cancel_requested_snapshot_still_counts_as_running() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("notes", "笔记", "sqlite", "main");
        let ticket = ready_ticket(&mut desk, &tasks, "SELECT n FROM item");
        desk.note_run(&ticket.tab_id, "run-2");
        assert!(desk.accept_run(&tasks, &ticket, streaming_run("run-2", "cancel-requested", &["1"])));
        assert!(desk.running_ids().contains(&ticket.tab_id), "取消请求还没落地，仍要等终态");
        assert_eq!(desk.status(), "cancel-requested");
        assert!(!desk.executed());
        assert!(desk.accept_run(&tasks, &ticket, streaming_run("run-2", "cancelled", &["1"])));
        assert!(!desk.running_ids().contains(&ticket.tab_id));
        assert_eq!(desk.status(), "cancelled");
    }

    /// 三条语句（第三条失败）的一次执行快照。
    fn three_statement_run(id: &str, marker: &str) -> RunDto {
        let mut run = empty_run(id);
        let ok = run.statements[0].clone();
        let mut first = ok.clone();
        first.sql = format!("SELECT '{marker}'");
        first.columns = vec!["v".to_owned()];
        first.rows = vec![vec![Some(marker.to_owned())]];
        first.elapsed_ms = Some(3);
        let mut second = ok.clone();
        second.sql = "UPDATE item SET n = 1".to_owned();
        second.columns = Vec::new();
        second.rows = Vec::new();
        second.affected = Some(2);
        second.elapsed_ms = Some(4);
        let mut third = ok;
        third.sql = "SELECT * FROM missing".to_owned();
        third.status = "error".to_owned();
        third.message = "no such table: missing".to_owned();
        third.columns = Vec::new();
        third.rows = Vec::new();
        third.elapsed_ms = Some(1);
        run.status = "error".to_owned();
        run.statements = vec![first, second, third];
        run
    }

    #[test]
    fn the_log_lists_each_statement_and_is_cleared_per_run() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("notes", "笔记", "sqlite", "main");
        assert!(desk.log().is_empty());
        assert_eq!(desk.log_batch(), 0);
        let ticket = ready_ticket(&mut desk, &tasks, "SELECT 'a'; UPDATE item SET n = 1; SELECT * FROM missing");
        assert_eq!(desk.log_batch(), 1, "发起执行时记下新的一批");
        // 中间快照不写消息：只有终态才是这一批的记录。
        assert!(desk.accept_run(&tasks, &ticket, streaming_run("run-1", "running", &["1"])));
        assert!(desk.log().is_empty());
        assert!(desk.accept_run(&tasks, &ticket, three_statement_run("run-1", "a")));
        let log = desk.log();
        assert_eq!(log.len(), 3, "{log:?}");
        assert_eq!(log.iter().map(|entry| entry.status.as_str()).collect::<Vec<_>>(), vec!["ok", "ok", "error"]);
        assert_eq!(log.iter().map(|entry| entry.statement).collect::<Vec<_>>(), vec![Some(0), Some(1), Some(2)]);
        assert_eq!(log[0].rows, Some(1), "结果集记行数");
        assert_eq!((log[1].rows, log[1].affected), (None, Some(2)), "写语句记影响行数");
        assert_eq!(log.iter().map(|entry| entry.elapsed_ms).collect::<Vec<_>>(), vec![Some(3), Some(4), Some(1)]);
        assert!(log[2].failed() && log[2].message.contains("missing"));

        // 下一次执行开始就清空，只留当前这一批；整次失败也记一条。
        assert!(desk.set_result_view(ResultView::Messages));
        let next = ready_ticket(&mut desk, &tasks, "SELECT 2");
        assert!(desk.log().is_empty(), "新的一次执行清掉上一批消息");
        assert_eq!(desk.log_batch(), 2);
        assert_eq!(desk.result_view(), ResultView::Current, "新结果落在当前结果页");
        desk.finish_polled(&tasks, &next, Err("连接中断".to_owned()), "已取消");
        let log = desk.log();
        assert_eq!(log.len(), 1);
        assert_eq!((log[0].statement, log[0].status.as_str(), log[0].message.as_str()), (None, "error", "连接中断"));

        // 取消请求不提前写最终消息；收到终态后逐语句保留状态。
        let third = ready_ticket(&mut desk, &tasks, "SELECT 3");
        let _ = desk.cancel(&tasks);
        assert!(desk.log().is_empty(), "取消请求不提前丢弃终态或伪造取消记录");
        let mut cancelled = empty_run("run-3");
        cancelled.status = "cancelled".to_owned();
        cancelled.cancel = "confirmed".to_owned();
        cancelled.statements[0].status = "cancelled".to_owned();
        assert!(desk.accept_run(&tasks, &third, cancelled));
        let log = desk.log();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].statement, Some(0));
        assert_eq!(log[0].status, "cancelled");
    }

    #[test]
    fn pinned_results_survive_later_runs_until_closed() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("notes", "笔记", "sqlite", "main");
        assert!(!desk.can_pin(), "没有结果时不能固定");
        let first = ready_ticket(&mut desk, &tasks, "SELECT 'a'");
        assert!(!desk.can_pin(), "执行中不能固定");
        assert!(desk.accept_run(&tasks, &first, three_statement_run("run-1", "a")));
        assert!(desk.can_pin());
        let pin = desk.pin_current().expect("固定第一条");
        assert_eq!(desk.result_view(), ResultView::Pinned(pin), "固定后切到它");
        assert!(!desk.can_pin(), "同一条结果不重复固定");
        let snapshot = desk.pinned()[0].view.clone();
        assert_eq!(snapshot.rows, vec![vec![Some("a".to_owned())]]);

        // 再执行一次：新结果进当前页，固定的内容不变。
        let second = ready_ticket(&mut desk, &tasks, "SELECT 'b'");
        assert!(desk.accept_run(&tasks, &second, three_statement_run("run-2", "b")));
        assert_eq!(desk.result_view(), ResultView::Current);
        assert_eq!(desk.shown_result().unwrap().rows, vec![vec![Some("b".to_owned())]], "当前页是新结果");
        assert_eq!(desk.pinned().len(), 1);
        assert_eq!(desk.pinned()[0].view, snapshot, "固定结果没有被新执行替换");
        assert!(desk.set_result_view(ResultView::Pinned(pin)));
        assert_eq!(desk.shown_result().unwrap().rows, vec![vec![Some("a".to_owned())]]);
        assert!(!desk.set_result_view(ResultView::Pinned(pin + 9)), "不存在的固定结果不切换");
        // 未固定的结果照旧被替换；新一次的同一条语句可以再固定。
        assert!(desk.set_result_view(ResultView::Current));
        assert!(desk.can_pin());
        // 手动关闭：正在看它时回到当前结果。
        assert!(desk.set_result_view(ResultView::Pinned(pin)));
        assert!(desk.unpin(pin));
        assert!(desk.pinned().is_empty());
        assert_eq!(desk.result_view(), ResultView::Current);
        assert!(!desk.unpin(pin));
    }

    #[test]
    fn result_accessors_borrow_storage_and_keep_pinned_snapshot_independent() {
        let mut desk = Desk::new();
        assert!(desk.results().is_empty());
        assert!(desk.pinned().is_empty());
        assert!(desk.shown_result().is_none());
        desk.new_query();
        desk.set_active_sheet(vec!["value".into()], vec![vec![Some("a".repeat(4096))], vec![None], vec![Some(String::new())]]);
        let mut second = desk.results()[0].clone();
        second.sql = "SELECT second".into();
        second.rows = vec![vec![Some("second".into())]];
        desk.active_mut().unwrap().results.push(second);
        let stored = &desk.active_tab().unwrap().results;
        assert!(std::ptr::eq(desk.results().as_ptr(), stored.as_ptr()));
        assert!(std::ptr::eq(desk.shown_result().unwrap(), &stored[0]));
        let current_text = stored[0].rows[0][0].as_ref().unwrap().as_ptr();
        for _ in 0..32 {
            assert_eq!(desk.results()[0].rows[0][0].as_ref().unwrap().as_ptr(), current_text);
        }
        desk.set_statement(1);
        assert!(std::ptr::eq(desk.shown_result().unwrap(), &desk.results()[1]));
        desk.set_statement(0);
        let pin_id = desk.pin_current().unwrap();
        let stored_pin = &desk.active_tab().unwrap().pinned[0];
        assert!(std::ptr::eq(desk.pinned().as_ptr(), stored_pin));
        assert!(std::ptr::eq(desk.shown_result().unwrap(), &stored_pin.view));
        let pinned_text = stored_pin.view.rows[0][0].as_ref().unwrap().as_ptr();
        assert_ne!(pinned_text, current_text, "固定时仍建立独立快照");
        for _ in 0..32 {
            assert_eq!(desk.pinned()[0].view.rows[0][0].as_ref().unwrap().as_ptr(), pinned_text);
            assert_eq!(desk.shown_result().unwrap().rows[0][0].as_ref().unwrap().as_ptr(), pinned_text);
        }
        desk.set_active_sheet(vec!["value".into()], vec![vec![Some("new".into())]]);
        assert_eq!(desk.pinned()[0].view.rows[0][0].as_deref(), Some("a".repeat(4096).as_str()));
        assert_eq!(desk.pinned()[0].view.rows[1][0], None);
        assert_eq!(desk.pinned()[0].view.rows[2][0].as_deref(), Some(""));
        assert!(desk.set_result_view(ResultView::Pinned(pin_id)));
        assert_eq!(desk.shown_result().unwrap().rows[0][0].as_ref().unwrap().as_ptr(), pinned_text);
        assert!(desk.unpin(pin_id));
        assert!(desk.pinned().is_empty());
        assert_eq!(desk.shown_result().unwrap().rows[0][0].as_deref(), Some("new"));
    }

    /// 手动运行：cargo test --manifest-path src-tauri/Cargo.toml --locked query_result_access_benchmark -- --ignored --nocapture
    /// 对照保留旧 getter 的深拷贝操作；字节数只计复制的单元格文本，不代表进程 RSS。
    #[test]
    #[ignore = "manual synthetic result-access benchmark"]
    fn query_result_access_benchmark() {
        use std::hint::black_box;
        use std::time::Instant;

        const ROWS: usize = 10_000;
        const COLUMNS: usize = 8;
        const BYTES: usize = 128;
        const READS: usize = 12;
        let mut desk = Desk::new();
        desk.new_query();
        desk.set_active_sheet(
            (0..COLUMNS).map(|column| format!("column_{column}")).collect(),
            (0..ROWS).map(|row| (0..COLUMNS).map(|column| Some(format!("{row:08}:{column:02}:{}", "x".repeat(BYTES - 12)))).collect()).collect(),
        );
        desk.pin_current().unwrap();
        let checksum = |view: &StatementView| {
            let middle = view.rows.len() / 2;
            view.rows.len() + view.columns.len()
                + [0, middle, view.rows.len() - 1].into_iter().map(|row| {
                    view.rows[row].iter().flatten().flat_map(|value| value.bytes()).map(usize::from).sum::<usize>()
                }).sum::<usize>()
        };
        let copied_bytes: usize = desk.results()[0].rows.iter().flatten().flatten().map(String::len).sum();
        assert_eq!(copied_bytes, ROWS * COLUMNS * BYTES);
        let old_read = || {
            let results = black_box(desk.results().to_vec());
            let pinned = black_box(desk.pinned().to_vec());
            let shown = black_box(desk.shown_result().cloned().unwrap());
            black_box(checksum(&results[0]) + checksum(&pinned[0].view) + checksum(&shown))
        };
        let borrowed_read = || {
            let results = black_box(desk.results());
            let pinned = black_box(desk.pinned());
            let shown = black_box(desk.shown_result().unwrap());
            black_box(checksum(&results[0]) + checksum(&pinned[0].view) + checksum(shown))
        };
        assert_eq!(old_read(), borrowed_read(), "两条路径读取相同数据");
        for trial in 1..=3 {
            let start = Instant::now();
            let old_sum: usize = (0..READS).map(|_| old_read()).sum();
            let old_elapsed = start.elapsed();
            let start = Instant::now();
            let borrowed_sum: usize = (0..READS).map(|_| borrowed_read()).sum();
            let borrowed_elapsed = start.elapsed();
            assert_eq!(old_sum, borrowed_sum);
            println!(
                "query-access trial={trial} rows={ROWS} columns={COLUMNS} cell_bytes={BYTES} reads={READS} old_us={} borrowed_us={} old_cell_text_bytes_copied={} borrowed_cell_text_bytes_copied=0 checksum={old_sum}",
                old_elapsed.as_micros(), borrowed_elapsed.as_micros(), copied_bytes * 3 * READS,
            );
        }
    }

    #[test]
    fn pinned_results_can_be_renamed_and_a_blank_name_restores_the_default() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("notes", "笔记", "sqlite", "main");
        let ticket = ready_ticket(&mut desk, &tasks, "SELECT 'a'");
        assert!(desk.accept_run(&tasks, &ticket, three_statement_run("run-1", "a")));
        let pin = desk.pin_current().expect("固定");
        assert!(desk.pinned()[0].custom_title.is_none());
        assert!(desk.rename_pin(pin, "  订单预览  "));
        assert_eq!(desk.pinned()[0].custom_title.as_deref(), Some("订单预览"));
        assert!(desk.rename_pin(pin, "   "));
        assert!(desk.pinned()[0].custom_title.is_none(), "空白标题恢复默认");
        assert!(!desk.rename_pin(pin + 3, "没有这一页"));
    }

    fn ok_view(sql: &str, value: &str) -> StatementView {
        StatementView {
            sql: sql.to_owned(),
            sent_sql: None,
            rewrite: None,
            rewrite_anchor: None,
            status: "ok".to_owned(),
            message: String::new(),
            columns: vec!["id".to_owned()],
            rows: vec![vec![Some(value.to_owned())]],
            truncated: false,
            affected: None,
            elapsed_ms: Some(1),
            error_at: None,
            error_code: None,
            error: None,
            range: None,
            error_mark: None,
            result_set: None,
        }
    }

    #[test]
    fn a_pinned_result_keeps_the_batch_ordinal_it_was_pinned_with() {
        let mut desk = Desk::new();
        desk.open_database("notes", "笔记", "sqlite", "main");
        desk.new_query();
        desk.plant_run(vec![
            ok_view("SELECT * FROM t", "1"),
            ok_view("SELECT * FROM t", "2"),
        ]);
        assert_eq!(
            desk.result_titles(),
            vec![Some("SELECT · t (1)".to_owned()), Some("SELECT · t (2)".to_owned())],
            "同批重名靠序号区分"
        );
        desk.set_statement(1);
        let id = desk.pin_current().expect("固定第二条");
        let pin = &desk.pinned()[0];
        assert_eq!(pin.statement, 1);
        assert_eq!(
            desk.pin_auto_title(pin),
            Some("SELECT · t (2)".to_owned()),
            "固定页签保留固定时那一页的标题，不丢同批序号"
        );
        assert_eq!(desk.pin_auto_title(pin), desk.result_titles()[1], "与固定前看到的当前页签逐字一致");
        // 自定义标题优先；清空后回到这份批内标题，而不是重新按单条语句算成「SELECT · t」。
        assert!(desk.rename_pin(id, "订单预览"));
        let custom = desk.pinned()[0].custom_title.clone();
        assert_eq!(custom.as_deref(), Some("订单预览"));
        assert!(desk.rename_pin(id, "   "));
        let pin = &desk.pinned()[0];
        assert!(pin.custom_title.is_none());
        assert_eq!(desk.pin_auto_title(pin), Some("SELECT · t (2)".to_owned()));
    }

    #[test]
    fn a_pinned_title_survives_later_runs_and_single_statement_batches_are_not_numbered() {
        let mut desk = Desk::new();
        desk.open_database("notes", "笔记", "sqlite", "main");
        desk.new_query();
        desk.plant_run(vec![ok_view("SELECT * FROM customers", "1")]);
        let id = desk.pin_current().expect("固定");
        let single = desk.pinned()[0].auto_title.clone();
        assert_eq!(single.as_deref(), Some("SELECT · customers"), "单条结果没有重名，不加序号");
        // 之后又执行了一批同名的两条：固定页签的标题不变。
        desk.plant_run(vec![ok_view("SELECT * FROM t", "1"), ok_view("SELECT * FROM t", "2")]);
        let pin = &desk.pinned()[0];
        assert_eq!(pin.id, id);
        assert_eq!(desk.pin_auto_title(pin), Some("SELECT · customers".to_owned()));
        assert_eq!(
            desk.result_titles(),
            vec![Some("SELECT · t (1)".to_owned()), Some("SELECT · t (2)".to_owned())],
            "当前结果标题不跟着固定结果走"
        );
    }

    #[test]
    fn sqlite_column_meta_reads_the_primary_key_flag() {
        let columns = ["cid", "name", "type", "notnull", "dflt_value", "pk"].map(str::to_owned).to_vec();
        let rows = vec![
            vec![Some("0".into()), Some("id".into()), Some("INTEGER".into()), Some("1".into()), None, Some("1".into())],
            vec![Some("1".into()), Some("name".into()), Some("TEXT".into()), Some("0".into()), None, Some("0".into())],
        ];
        let meta = sqlite_column_meta(&columns, &rows);
        assert!(meta[0].primary);
        assert_eq!(meta[0].nullable, Some(false));
        assert!(!meta[1].primary);
        assert_eq!(meta[1].nullable, Some(true));
        assert!(!meta[0].foreign_key);
        assert!(meta[0].comment.is_empty());
    }

    #[test]
    fn switching_between_current_and_messages_keeps_the_grid_binding() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("notes", "笔记", "sqlite", "main");
        let ticket = ready_ticket(&mut desk, &tasks, "SELECT 'a'");
        assert!(desk.accept_run(&tasks, &ticket, three_statement_run("run-1", "a")));
        let generation = desk.view_gen();
        assert!(desk.set_result_view(ResultView::Messages));
        assert!(desk.set_result_view(ResultView::Current));
        assert_eq!(desk.view_gen(), generation, "消息页与当前结果共用表格，切换不重绑（暂存不丢）");
        assert!(desk.pin_current().is_some());
        assert!(desk.view_gen() > generation, "切到固定结果要重绑表格");
        let generation = desk.view_gen();
        assert!(desk.set_result_view(ResultView::Messages));
        assert!(desk.view_gen() > generation, "从固定结果切走也要重绑");
    }

    #[test]
    fn completion_scope_reports_metadata_state_and_keeps_frequency_local() {
        let mut desk = Desk::new();
        desk.new_query();
        let no_target = desk.completion_scope().expect("没有目标也要有上下文");
        assert_eq!(no_target.state, MetadataState::NoTarget);

        desk.open_database("notes", "笔记", "sqlite", "main");
        desk.set_provider(true);
        desk.set_objects(
            vec![TreeObject {
                connection_id: "notes".to_owned(),
                connection_name: "笔记".to_owned(),
                engine: "sqlite".to_owned(),
                database: "main".to_owned(),
                schema: String::new(),
                name: "item".to_owned(),
                kind: "table".to_owned(),
            }],
            vec!["main".to_owned()],
        );
        desk.set_links(vec![OpenLink {
            id: "notes".to_owned(),
            name: "笔记".to_owned(),
            engine: "sqlite".to_owned(),
            databases: vec!["main".to_owned(), "archive".to_owned()],
            environment: "dev".to_owned(),
        }]);
        desk.remember_columns("notes", "main", "item", vec!["id".to_owned(), "status".to_owned()]);
        let ready = desk.completion_scope().expect("有目标");
        assert_eq!(ready.state, MetadataState::Ready);
        assert!(ready.objects.iter().any(|object| object.name == "item"));
        assert!(ready.sources.iter().any(|source| source.columns.iter().any(|column| column.name == "status")));
        assert_eq!(ready.databases, vec!["main".to_owned(), "archive".to_owned()]);

        // 一个 schema 失败不等于整体失败：已读到的对象和列继续可用，状态是 Partial。
        desk.set_tree_error("读取库表失败：连接中断");
        let partial = desk.completion_scope().expect("部分失败也要有上下文");
        assert_eq!(partial.state, MetadataState::Partial("读取库表失败：连接中断".to_owned()));
        assert!(partial.objects.iter().any(|object| object.name == "item"), "部分失败时已读对象仍然可用");
        assert!(partial.sources.iter().any(|source| source.columns.iter().any(|column| column.name == "status")));
        desk.set_tree_error("");

        // 连接列出的库确实读过了却没有对象：是真空白库，不能报成过期。
        desk.select_database("archive");
        let blank = desk.completion_scope().expect("空库也要有上下文");
        assert_eq!(blank.state, MetadataState::Empty, "{:?}", blank.state);
        assert!(blank.objects.is_empty());
        // 目标范围不在已读的库里：树里有别的连接/库的对象，状态才可能过期。
        desk.select_database("shadow");
        let stale = desk.completion_scope().expect("过期也要有上下文");
        assert!(matches!(stale.state, MetadataState::Stale(_)), "{:?}", stale.state);
        assert!(stale.objects.is_empty());
        desk.select_database("main");

        desk.record_frequency("SELECT status FROM item WHERE status = 'status' -- status");
        desk.record_frequency("SELECT id FROM item");
        let scope = desk.completion_scope().expect("有目标");
        let weight = |name: &str| scope.frequency.iter().find(|(key, _)| key == name).map(|(_, count)| *count);
        assert_eq!(weight("status"), Some(2), "字符串和注释里的词不计数");
        assert_eq!(weight("id"), Some(1));
        assert_eq!(weight("item"), Some(2));
        assert_eq!(weight("select"), None, "关键字不计入词频");
    }

    #[test]
    fn known_table_columns_complete_without_expanding_the_explorer() {
        let mut desk = Desk::new();
        desk.new_query();
        desk.open_database("my", "shop", "mysql", "shop");
        desk.set_provider(true);
        desk.remember_objects("my", "shop", vec![TreeObject {
            connection_id: "my".into(), connection_name: "shop".into(), engine: "mysql".into(),
            database: "shop".into(), schema: String::new(), name: "orders".into(), kind: "table".into(),
        }]);
        assert!(desk.completion_scope().unwrap().sources.is_empty(), "名字清单不复制空列列表");
        desk.remember_columns("my", "shop", "orders", vec!["order_id".into()]);
        let sql = "select o. from orders o";
        let entries = desk.completion_for(sql, "select o.".len(), Locale::En);
        assert!(entries.iter().any(|entry| entry.label.contains("order_id")), "{entries:?}");
    }

    /// 修订 6：跨库限定名 `其他库.表 别名` 的别名列补全：列按需读到后，`别名.` 给出该库该表的列，
    /// 不再被当前库里同名表的列顶替。
    #[test]
    fn cross_database_alias_completes_the_qualified_table_columns() {
        let mut desk = Desk::new();
        desk.new_query();
        desk.open_database("my", "shop", "mysql", "shop");
        desk.set_provider(true);
        desk.remember_objects("my", "shop", vec![TreeObject {
            connection_id: "my".into(), connection_name: "shop".into(), engine: "mysql".into(),
            database: "shop".into(), schema: String::new(), name: "orders".into(), kind: "table".into(),
        }]);
        desk.remember_columns("my", "shop", "orders", vec!["order_id".into()]);
        let sql = "select a. from shop_archive.orders a";
        let cursor = "select a.".len();
        // 编辑器按语句里的表请求列（见 QueryPane::request_statement_metadata，`库.表` 读那个库）；读到后补全该表的列。
        desk.remember_columns("my", "shop_archive", "orders", vec!["archived_at".into()]);
        let entries = desk.completion_for(sql, cursor, Locale::En);
        assert!(entries.iter().any(|entry| entry.label.contains("archived_at")), "{entries:?}");
        assert!(!entries.iter().any(|entry| entry.label.contains("order_id")), "{entries:?}");
        // 当前库的同名表照常。
        let entries = desk.completion_for("select o. from orders o", "select o.".len(), Locale::En);
        assert!(entries.iter().any(|entry| entry.label.contains("order_id")), "{entries:?}");
        // 其他连接的缓存不混进来。
        desk.remember_columns("other", "shop_archive", "orders", vec!["foreign_col".into()]);
        let entries = desk.completion_for(sql, cursor, Locale::En);
        assert!(!entries.iter().any(|entry| entry.label.contains("foreign_col")), "{entries:?}");
    }

    #[test]
    #[ignore = "manual outline render CPU/memory benchmark"]
    fn benchmark_outline_refresh_without_result_copies() {
        use std::{hint::black_box, time::Instant};
        let mut desk = Desk::new();
        desk.new_query();
        desk.set_draft("select * from orders");
        desk.set_active_sheet(vec!["body".into()], (0..10_000).map(|_| vec![Some("x".repeat(1024))]).collect());
        desk.pin_current().unwrap();
        desk.refresh_outline();
        let baseline = std::env::var_os("RILLSQL_BENCH_BASELINE").is_some();
        let started = Instant::now();
        for _ in 0..100 {
            if baseline {
                // v0.2.38 refresh_outline 首先复制整个 TabState，包括结果和固定结果。
                let tab = black_box(desk.active_tab().cloned().unwrap());
                let list = assist::outline_statements(&tab.draft, "postgres");
                let previous: Vec<_> = tab.results.iter().map(|item| (item.sql.clone(), item.status.clone(), item.rows.len(), item.affected)).collect();
                black_box(assist::merge_outline(list, &previous));
            } else {
                desk.refresh_outline();
                black_box(desk.active_tab().unwrap().outline.len());
            }
        }
        eprintln!("outline baseline={baseline} renders=100 result_bytes=10240000 pinned_bytes=10240000 elapsed_us={}", started.elapsed().as_micros());
        assert_eq!(desk.results()[0].rows.len(), 10_000);
    }

    #[test]
    fn completion_stamp_tracks_metadata_but_not_cursor_or_draft() {
        let mut desk = Desk::new();
        desk.new_query();
        desk.open_database("my", "shop", "mysql", "shop");
        desk.set_provider(true);
        let initial = desk.completion_stamp();
        desk.set_draft("select * from orders");
        assert_eq!(desk.completion_stamp(), initial, "输入不复制整库元数据");
        desk.remember_columns("my", "shop", "orders", vec!["id".into()]);
        assert_ne!(desk.completion_stamp(), initial);
        let columns = desk.completion_stamp();
        desk.remember_table_comment("my", "shop", "", "orders", Some("Orders".into()));
        assert_ne!(desk.completion_stamp(), columns);
        let comment = desk.completion_stamp();
        desk.set_provider(false);
        assert_ne!(desk.completion_stamp(), comment);
    }

    #[test]
    fn completion_cache_is_bounded_and_disconnect_releases_only_its_metadata() {
        let mut desk = Desk::new();
        for index in 0..40 { desk.remember_objects("my", &format!("db{index}"), Vec::new()); }
        assert_eq!(desk.known_objects.len(), 8);
        assert!(!desk.knows_objects("my", "db0"));
        assert!(desk.knows_objects("my", "db39"));
        desk.remember_columns("my", "db39", "orders", vec!["id".into()]);
        desk.remember_columns("other", "db39", "orders", vec!["id".into()]);
        desk.remember_table_comment("my", "db39", "", "orders", Some("large comment".into()));
        desk.forget_objects(Some("my"));
        assert!(desk.known_objects.is_empty());
        assert_eq!(desk.columns.len(), 1);
        assert!(desk.columns.contains_key(&column_key("other", "db39", "", "orders")));
        assert!(desk.comments.is_empty());
        desk.forget_objects(None);
        assert!(desk.columns.is_empty());
    }

    #[test]
    fn completion_knows_tables_beyond_the_explorer_page() {
        let mut desk = Desk::new();
        desk.new_query();
        desk.open_database("my", "业务库", "mysql", "shop");
        desk.set_provider(true);
        let object = |name: &str| TreeObject {
            connection_id: "my".to_owned(),
            connection_name: "业务库".to_owned(),
            engine: "mysql".to_owned(),
            database: "shop".to_owned(),
            schema: String::new(),
            name: name.to_owned(),
            kind: "table".to_owned(),
        };
        // 资源管理器只翻到了第一页（a 开头的表）。
        desk.set_objects(vec![object("dept")], vec!["shop".to_owned()]);
        let sql = "select * from ta";
        let before = desk.completion_for(sql, sql.len(), Locale::ZhCn);
        assert!(!before.iter().any(|entry| entry.label == "task_info"));
        assert!(!desk.knows_objects("my", "shop"));
        desk.remember_objects("my", "shop", vec![object("dept"), object("task_info"), object("task_track_code")]);
        assert!(desk.knows_objects("my", "shop"));
        let after = desk.completion_for(sql, sql.len(), Locale::ZhCn);
        assert!(after.iter().any(|entry| entry.label == "task_info"), "{after:?}");
        assert!(after.iter().any(|entry| entry.label == "task_track_code"));
        // 同一张表在树上和整库清单里都有时只出一次。
        let scope = desk.completion_scope().expect("有目标");
        assert_eq!(scope.objects.iter().filter(|object| object.name == "dept").count(), 1);
        desk.forget_objects(Some("my"));
        assert!(!desk.knows_objects("my", "shop"));
    }

    #[test]
    fn schema_aware_columns_and_foreign_keys_follow_the_target() {
        let mut desk = Desk::new();
        desk.new_query();
        desk.open_database("pg", "销售库", "postgres", "shop");
        desk.set_provider(true);
        desk.set_objects(
            vec![
                TreeObject {
                    connection_id: "pg".to_owned(),
                    connection_name: "销售库".to_owned(),
                    engine: "postgres".to_owned(),
                    database: "shop".to_owned(),
                    schema: "public".to_owned(),
                    name: "orders".to_owned(),
                    kind: "table".to_owned(),
                },
                TreeObject {
                    connection_id: "pg".to_owned(),
                    connection_name: "销售库".to_owned(),
                    engine: "postgres".to_owned(),
                    database: "shop".to_owned(),
                    schema: "archive".to_owned(),
                    name: "orders".to_owned(),
                    kind: "table".to_owned(),
                },
            ],
            vec!["shop".to_owned()],
        );
        // 同名表在不同模式里各记各的列，不互相覆盖。
        desk.remember_table_columns("pg", "shop", "public", "orders", vec![ColumnMeta::named("id"), ColumnMeta::named("customer_id")]);
        desk.remember_table_columns("pg", "shop", "archive", "orders", vec![ColumnMeta::named("id"), ColumnMeta::named("archived_at")]);
        desk.set_foreign_keys(vec![
            assist::ForeignKey {
                connection_id: "pg".to_owned(),
                database: "shop".to_owned(),
                from_schema: "public".to_owned(),
                from_table: "orders".to_owned(),
                from_columns: vec!["customer_id".to_owned()],
                to_schema: "public".to_owned(),
                to_table: "customers".to_owned(),
                to_columns: vec!["id".to_owned()],
            },
            assist::ForeignKey {
                connection_id: "other".to_owned(),
                database: "shop".to_owned(),
                from_schema: "public".to_owned(),
                from_table: "orders".to_owned(),
                from_columns: vec!["id".to_owned()],
                to_schema: "public".to_owned(),
                to_table: "customers".to_owned(),
                to_columns: vec!["id".to_owned()],
            },
        ]);
        let scope = desk.completion_scope().expect("有目标");
        let public = scope.sources.iter().find(|source| source.label == "public.orders").expect("public.orders");
        let mut customer = ColumnMeta::named("customer_id");
        customer.foreign_key = true;
        assert_eq!(public.columns, vec![ColumnMeta::named("id"), customer]);
        let archive = scope.sources.iter().find(|source| source.label == "archive.orders").expect("archive.orders");
        assert_eq!(archive.columns, vec![ColumnMeta::named("id"), ColumnMeta::named("archived_at")]);
        assert_eq!(scope.foreign_keys.len(), 1, "只保留当前连接的外键");
        assert_eq!(scope.foreign_keys[0].from_schema, "public");

        // 别名限定符只给该表自己的列。
        let planned = desk.completion_for("SELECT * FROM public.orders o WHERE o.", 39, Locale::ZhCn);
        let labels: Vec<String> = planned.iter().map(|entry| entry.label.clone()).collect();
        assert!(labels.contains(&"customer_id".to_owned()), "{labels:?}");
        assert!(!labels.contains(&"archived_at".to_owned()), "{labels:?}");

        let sql = "select customer_id from public.orders";
        let at = sql.find("public.orders").unwrap() + "public.".len() + 1;
        let info = desk.object_info_at(sql, at).expect("表名解析到对象");
        assert_eq!(info.schema, "public");
        assert!(info.columns.iter().any(|column| column.name == "id" && !column.foreign_key));
        assert!(info.columns.iter().any(|column| column.name == "customer_id" && column.foreign_key), "{:?}", info.columns);
    }

    #[test]
    fn catalog_errors_are_not_reported_as_no_objects() {
        // 没有连接远程引擎。失败体只证明 error 不会被当成空对象树。
        let connection = crate::catalog::ConnectionBody {
            error: Some("读取库表失败：连接中断".to_owned()),
            foreign_keys: None,
            databases: Vec::new(),
        };
        let failed = objects_from_catalog("c1", "应用", "postgres", &connection);
        assert!(failed.objects.is_empty());
        assert!(failed.databases.is_empty());
        assert!(failed.failures.iter().any(|item| item.contains("连接中断")));

        let database = crate::catalog::ConnectionBody {
            error: None,
            foreign_keys: None,
            databases: vec![crate::catalog::DatabaseNode {
                name: "app".to_owned(),
                schemas: Vec::new(),
                error: Some("库不可用".to_owned()),
            }],
        };
        let failed_database = objects_from_catalog("c1", "应用", "mysql", &database);
        assert!(failed_database.failures.iter().any(|item| item.contains("库不可用")));
        assert_eq!(failed_database.databases, vec!["app".to_owned()]);

        let schema = crate::catalog::ConnectionBody {
            error: None,
            foreign_keys: None,
            databases: vec![crate::catalog::DatabaseNode {
                name: "app".to_owned(),
                error: None,
                schemas: vec![crate::catalog::SchemaNode {
                    name: "public".to_owned(),
                    objects: Vec::new(),
                    total: 0,
                    error: Some("schema 读取失败".to_owned()),
                    kind_reports: Vec::new(),
                }],
            }],
        };
        let failed_schema = objects_from_catalog("c1", "应用", "sqlserver", &schema);
        assert!(failed_schema.objects.is_empty());
        assert!(failed_schema.failures.iter().any(|item| item.contains("schema 读取失败")));

        let mut desk = Desk::new();
        desk.set_objects(failed.objects, failed.databases);
        desk.set_tree_error(&failed.failures.join("\n"));
        assert!(desk.objects().is_empty());
        assert!(!desk.tree_is_empty(), "读取失败不能显示成没有对象");
        desk.set_tree_error("");
        assert!(desk.tree_is_empty());
    }
    /// T4：有实际后果的语句必须先确认；确认前一条都不发送。
    #[test]
    fn risky_statements_wait_for_confirmation_before_anything_is_sent() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("shop", "商城", "mysql", "shop");
        desk.set_draft("SELECT 1;\nDROP TABLE orders;\nSELECT 2");
        match desk.begin_run(&tasks, RunScope::Script, None) {
            BeginRun::Risks(prompt) => {
                assert_eq!(prompt.connection_name, "商城");
                assert_eq!(prompt.database, "shop");
                assert_eq!(prompt.engine, "mysql");
                assert_eq!(prompt.statements.len(), 1, "只拦实际有后果的那条");
                assert_eq!(prompt.statements[0].index, 1);
                assert_eq!(prompt.passthrough, 2, "只读语句直通");
                assert_eq!(desk.pending_risks().map(|prompt| prompt.statements.len()), Some(1));
            }
            other => panic!("expected a risk prompt: {}", run_label(&other)),
        }
        assert_eq!(desk.executions(), 0, "确认前不发送");
        assert!(!desk.running_ids().iter().any(|_| true), "没有进入执行态");

        // 取消：不发送任何语句，草稿保持原样。
        desk.cancel_risks();
        assert!(desk.pending_risks().is_none());
        assert_eq!(desk.executions(), 0);
        assert_eq!(desk.draft(), "SELECT 1;\nDROP TABLE orders;\nSELECT 2");

        // 再跑一次并确认：沿原执行路径发送同一份文本，不再问第二遍。
        assert!(matches!(desk.begin_run(&tasks, RunScope::Script, None), BeginRun::Risks(_)));
        let sql = desk.confirm_risks().expect("确认后要执行的文本");
        let prepared = match desk.begin_run(&tasks, RunScope::Script, Some(sql)) {
            BeginRun::Ready(prepared) => prepared,
            other => panic!("expected a run after confirmation: {}", run_label(&other)),
        };
        assert!(prepared.sql.contains("DROP TABLE orders"));
        assert!(desk.pending_risks().is_none(), "确认后不再挂着待确认");
        assert_eq!(desk.executions(), 1);
    }

    /// T4：只读查询直通；Redis 命令与 MongoDB 写操作仍由各自应用层守卫，不弹 SQL 风险确认。
    #[test]
    fn read_only_queries_and_non_sql_engines_do_not_ask_for_risk_confirmation() {
        let tasks = TaskBoard::new();
        let mut read_only = Desk::new();
        read_only.open_database("notes", "笔记", "sqlite", "main");
        read_only.set_draft("SELECT * FROM thread_items WHERE id = 1");
        assert!(
            matches!(read_only.begin_run(&tasks, RunScope::Script, None), BeginRun::Ready(_)),
            "只读语句不能被风险确认挡住"
        );

        let mut redis = Desk::new();
        redis.open_database("cache", "缓存", "redis", "0");
        redis.set_draft("FLUSHALL");
        assert!(
            !matches!(redis.begin_run(&tasks, RunScope::Script, None), BeginRun::Risks(_)),
            "Redis 的风险语义留在 adapters/redis 与 application/redis"
        );

        let mut mongo = Desk::new();
        mongo.open_database("docs", "文档", "mongodb", "app");
        mongo.set_draft("db.users.deleteMany({})");
        assert!(
            !matches!(mongo.begin_run(&tasks, RunScope::Script, None), BeginRun::Risks(_)),
            "MongoDB 写操作确认留在 application/mongo"
        );
    }

    /// T4：当前语句范围也按同一条判定，多语句脚本里只有光标那条会被评估。
    #[test]
    fn current_statement_scope_only_assesses_that_statement() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("shop", "商城", "postgres", "shop");
        desk.set_draft("SELECT 1;\nDELETE FROM orders");
        // 光标在第 0 条语句上：只评估它。
        desk.set_selection(0, 0, 0);
        let prepared = match desk.begin_run(&tasks, RunScope::Current, None) {
            BeginRun::Ready(prepared) => prepared,
            other => panic!("expected ready: {}", run_label(&other)),
        };
        let ticket = Ticket { tab_id: prepared.tab_id, token: prepared.token, version: prepared.version };
        desk.cancel(&tasks);
        let mut cancelled = empty_run("cancel-1");
        cancelled.status = "cancelled".to_owned();
        cancelled.cancel = "confirmed".to_owned();
        cancelled.statements[0].status = "cancelled".to_owned();
        assert!(desk.accept_run(&tasks, &ticket, cancelled));
        // 光标移到第 1 条语句上：这条有数据丢失后果。
        let at = desk.draft().find("DELETE").expect("第二条语句") + "DELETE".len();
        desk.set_selection(at, at, at);
        match desk.begin_run(&tasks, RunScope::Current, None) {
            BeginRun::Risks(prompt) => assert_eq!(prompt.statements.len(), 1),
            other => panic!("expected a risk prompt: {}", run_label(&other)),
        }
    }

    /// 测试里把 BeginRun 描述成一句话。
    #[test]
    fn cancel_request_keeps_terminal_statement_states_and_cancel_summary() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("notes", "notes", "sqlite", "main");
        let ticket = ready_ticket(&mut desk, &tasks, "SELECT 1; SELECT 2; SELECT 3");
        assert!(desk.cancel(&tasks).is_none());
        assert_eq!(desk.batch_state(), BatchState::CancelRequested);
        assert!(desk.running_ids().contains(&ticket.tab_id), "cancel request waits for terminal");

        let mut run = empty_run("cancel-run");
        let first = run.statements[0].clone();
        let mut second = first.clone();
        second.sql = "SELECT 2".to_owned();
        second.status = "cancelled".to_owned();
        second.message = "canceling statement due to user request".to_owned();
        let mut third = first.clone();
        third.sql = "SELECT 3".to_owned();
        third.status = "skipped".to_owned();
        third.message = "not executed".to_owned();
        run.status = "cancelled".to_owned();
        run.cancel = "confirmed".to_owned();
        run.cancel_message = "server confirmed cancel".to_owned();
        run.statements = vec![first, second, third];
        assert!(desk.accept_run(&tasks, &ticket, run));
        assert_eq!(desk.status(), "cancelled");
        assert_eq!(
            desk.results().iter().map(|view| view.state()).collect::<Vec<_>>(),
            vec![StatementState::Ok, StatementState::Cancelled, StatementState::Skipped]
        );
        let log = desk.log();
        assert_eq!(log.len(), 3);
        assert_eq!(log[1].state(), StatementState::Cancelled);
        assert_eq!(log[2].state(), StatementState::Skipped);
        assert_eq!(log[2].statement, Some(2));
        let summary = desk.cancel_summary().expect("cancel summary retained");
        assert!(summary.confirmed());
        assert_eq!(summary.terminal, Some(BatchState::Cancelled));
        assert_eq!(summary.not_sent, 1);
        assert_eq!(summary.message, "server confirmed cancel");
        assert!(!summary.current_completed);
        // 同一票据的迟到快照被拒绝，终态与消息不会被覆盖。
        assert!(!desk.accept_run(&tasks, &ticket, empty_run("late")));
        assert_eq!(desk.status(), "cancelled");
        assert_eq!(desk.log().len(), 3);
    }

    #[test]
    fn cancel_after_current_statement_completed_keeps_success_and_marks_unsent() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("notes", "notes", "sqlite", "main");
        let ticket = ready_ticket(&mut desk, &tasks, "SELECT 1; SELECT 2");
        assert!(desk.cancel(&tasks).is_none());
        let mut run = empty_run("completed-run");
        let first = run.statements[0].clone();
        let mut second = first.clone();
        second.sql = "SELECT 2".to_owned();
        second.status = "skipped".to_owned();
        run.status = "done".to_owned();
        run.cancel = "requested".to_owned();
        run.cancel_message = "current statement already finished before cancel took effect".to_owned();
        run.statements = vec![first, second];
        assert!(desk.accept_run(&tasks, &ticket, run));
        assert_eq!(desk.batch_state(), BatchState::Done, "terminal batch state preserved");
        assert_eq!(
            desk.results().iter().map(|view| view.state()).collect::<Vec<_>>(),
            vec![StatementState::Ok, StatementState::Skipped]
        );
        let summary = desk.cancel_summary().expect("cancel summary");
        assert!(summary.current_completed, "cancel did not stop the completed current statement");
        assert_eq!(summary.not_sent, 1);
        assert_eq!(summary.terminal, Some(BatchState::Done));
        assert_eq!(summary.phase, CancelPhase::Requested);
    }

    #[test]
    fn failed_cancel_delivery_returns_to_running_and_keeps_failure_summary() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("notes", "notes", "sqlite", "main");
        let ticket = ready_ticket(&mut desk, &tasks, "SELECT 1");
        assert!(desk.cancel(&tasks).is_none());
        let mut pending = streaming_run("run-failed-cancel", "running", &["1"]);
        pending.cancel = "failed".to_owned();
        pending.cancel_message = "cancel delivery failed".to_owned();
        assert!(desk.accept_run(&tasks, &ticket, pending));
        assert_eq!(desk.batch_state(), BatchState::Running, "failed cancel leaves the query running");
        assert!(desk.running_ids().contains(&ticket.tab_id));
        let summary = desk.cancel_summary().expect("failure summary");
        assert!(summary.failed());
        assert_eq!(summary.message, "cancel delivery failed");
        assert!(summary.pending());
        let mut done = streaming_run("run-failed-cancel", "done", &["1"]);
        done.cancel = "failed".to_owned();
        done.cancel_message = "cancel delivery failed".to_owned();
        assert!(desk.accept_run(&tasks, &ticket, done));
        assert_eq!(desk.batch_state(), BatchState::Done);
        let summary = desk.cancel_summary().expect("failure summary kept");
        assert!(summary.failed());
        assert_eq!(summary.terminal, Some(BatchState::Done));
    }

    #[test]
    fn new_batch_clears_unpinned_results_and_messages_only_after_local_decisions() {
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("notes", "notes", "sqlite", "main");
        let first = ready_ticket(&mut desk, &tasks, "SELECT 'a'");
        assert!(desk.accept_run(&tasks, &first, three_statement_run("run-1", "a")));
        let pin = desk.pin_current().expect("pin");
        let before_exec = desk.executions();
        let before_batch = desk.log_batch();
        let before_results = desk.results().to_vec();
        let before_log = desk.log().to_vec();

        // Local guard refusal does not start a new batch or clear old results/messages.
        let refused = desk.begin_run_checked(&tasks, RunScope::Script, None, |_, _| Some("guard refused".to_owned()));
        assert!(matches!(refused, BeginRun::Rejected(reason) if reason == "guard refused"));
        assert_eq!(desk.executions(), before_exec);
        assert_eq!(desk.log_batch(), before_batch);
        assert_eq!(desk.results(), before_results.as_slice());
        assert_eq!(desk.log(), before_log.as_slice());
        assert_eq!(desk.pinned().len(), 1);

        // Risk decision comes before the new batch boundary as well.
        desk.set_draft("DELETE FROM item");
        assert!(matches!(desk.begin_run(&tasks, RunScope::Script, None), BeginRun::Risks(_)));
        assert_eq!(desk.executions(), before_exec);
        assert_eq!(desk.results(), before_results.as_slice());
        assert_eq!(desk.log(), before_log.as_slice());
        let confirmed = desk.confirm_risks().expect("confirmed SQL");
        let BeginRun::Ready(prepared) = desk.begin_run(&tasks, RunScope::Script, Some(confirmed)) else {
            panic!("expected ready after risk confirmation");
        };
        assert_eq!(prepared.sql, "DELETE FROM item");
        assert_eq!(desk.executions(), before_exec + 1);
        assert_eq!(desk.log_batch(), before_batch + 1);
        assert!(desk.results().is_empty(), "new batch clears unpinned current results");
        assert!(desk.log().is_empty(), "new batch clears current messages");
        assert_eq!(desk.result_view(), ResultView::Current);
        assert_eq!(desk.pinned().len(), 1, "pinned results survive a new batch");
        assert_eq!(desk.pinned()[0].id, pin);
        assert_eq!(desk.pinned()[0].view.rows, before_results[0].rows);
    }

    #[test]
    fn accepted_run_carries_structured_error_info_from_statement_dto_to_statement_view() {
        use crate::error_info::{ErrorAt, ErrorCategory, ErrorInfo, FailureSource, StatementEffect, WriteOutcome};
        let tasks = TaskBoard::new();
        let mut desk = Desk::new();
        desk.open_database("notes", "Notes", "sqlite", "main");
        let ticket = ready_ticket(&mut desk, &tasks, "SELECT * FROM missing");
        let mut run = empty_run("run-structured-error");
        run.status = "error".to_owned();
        let statement = &mut run.statements[0];
        statement.sql = "SELECT * FROM missing".to_owned();
        statement.status = "error".to_owned();
        statement.message = "no such table: missing".to_owned();
        statement.error_code = Some("42P01".to_owned());
        statement.error_at = Some(ErrorAt::Char(14));
        let raw = "no such table: missing";
        statement.error = Some(ErrorInfo {
            source: FailureSource::Server,
            category: ErrorCategory::MissingObject,
            raw_message: raw.to_owned(),
            code: Some("42P01".to_owned()),
            detail: Some("missing is not in schema main".to_owned()),
            hint: Some("verify the table name".to_owned()),
            position: Some(ErrorAt::Char(14)),
            write_outcome: WriteOutcome::Rejected,
            effect: StatementEffect::ProvenReadOnly,
            statement: Some(0),
            result_set: None,
            sent_sql: None,
            inferred: false,
        });
        assert!(desk.accept_run(&tasks, &ticket, run));
        let view = &desk.results()[0];
        let stored = view.error.as_ref().expect("StatementView 保留结构化 ErrorInfo");
        assert_eq!(stored.category, ErrorCategory::MissingObject);
        assert_eq!(stored.raw_message, raw);
        assert_eq!(stored.code.as_deref(), Some("42P01"));
        assert_eq!(stored.detail.as_deref(), Some("missing is not in schema main"));
        assert_eq!(stored.hint.as_deref(), Some("verify the table name"));
        assert_eq!(stored.write_outcome, WriteOutcome::Rejected);
        assert_eq!(view.error_code.as_deref(), Some("42P01"));
    }

    fn run_label(begin: &BeginRun) -> String {
        match begin {
            BeginRun::Ready(_) => "ready".to_owned(),
            BeginRun::Variables(_) => "variables".to_owned(),
            BeginRun::Risks(_) => "risks".to_owned(),
            BeginRun::Rejected(reason) => reason.clone(),
        }
    }
}
