//! 查询命令：在已打开的会话上执行、取消，并把已发起的语句写入本机历史。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::connections::commands::ConnectionsState;
use crate::connections::{Service, SessionCondition};
use crate::transaction::{TransactionEffect, TransactionSnapshot};

use super::cancel::{self, CancelView};
pub use super::cancel::CancelPhase;
use super::exec::{self, RowSink, StatementReport, StatementValue};
use super::history::{HistoryDraft, HistoryEntry, HistoryStore};
use super::saved::{RenameRequest, SaveRequest, SavedQuery, SavedWrite};
use super::split::split_sql;

/// 一条语句的类型化结局。wire 字符串只在 DTO 边界转换一次；无法识别的状态
/// 归入 `Unrecognized`，不落入成功，避免旧/异常状态被当成 `ok` 展示。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementState {
    Pending,
    Running,
    Ok,
    Error,
    Skipped,
    Cancelled,
    Unknown,
    Unrecognized,
}

impl StatementState {
    pub fn from_wire(value: &str) -> Self {
        match value {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "ok" => Self::Ok,
            "error" | "failed" => Self::Error,
            "skipped" => Self::Skipped,
            "cancelled" => Self::Cancelled,
            "unknown" => Self::Unknown,
            _ => Self::Unrecognized,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Skipped => "skipped",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
            Self::Unrecognized => "unrecognized",
        }
    }

    pub fn is_pending(self) -> bool {
        matches!(self, Self::Pending)
    }

    pub fn is_running(self) -> bool {
        self == Self::Running
    }

    pub fn is_success(self) -> bool {
        self == Self::Ok
    }

    pub fn is_failed(self) -> bool {
        self == Self::Error
    }

    pub fn is_cancelled(self) -> bool {
        self == Self::Cancelled
    }

    pub fn is_skipped(self) -> bool {
        self == Self::Skipped
    }

    pub fn is_unknown(self) -> bool {
        matches!(self, Self::Unknown | Self::Unrecognized)
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending | Self::Running)
    }
}

/// 一次批次的类型化状态。`Done` 是唯一成功结局；`Unknown`/`Unrecognized`
/// 保持未确认语义，不能当作完成或成功。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchState {
    Starting,
    Running,
    CancelRequested,
    AwaitingDecision,
    Done,
    Error,
    Unknown,
    Cancelled,
    Unrecognized,
}

impl BatchState {
    pub fn from_wire(value: &str) -> Self {
        match value {
            "starting" => Self::Starting,
            "running" => Self::Running,
            "cancel-requested" => Self::CancelRequested,
            "awaiting-decision" => Self::AwaitingDecision,
            "done" | "ok" => Self::Done,
            "error" | "failed" => Self::Error,
            "unknown" => Self::Unknown,
            "cancelled" => Self::Cancelled,
            _ => Self::Unrecognized,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::CancelRequested => "cancel-requested",
            Self::AwaitingDecision => "awaiting-decision",
            Self::Done => "done",
            Self::Error => "error",
            Self::Unknown => "unknown",
            Self::Cancelled => "cancelled",
            Self::Unrecognized => "unknown",
        }
    }

    pub fn is_pending(self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::CancelRequested | Self::AwaitingDecision)
    }

    pub fn is_terminal(self) -> bool {
        !self.is_pending()
    }

    pub fn is_success(self) -> bool {
        self == Self::Done
    }

    pub fn is_failed(self) -> bool {
        self == Self::Error
    }

    pub fn is_unknown(self) -> bool {
        matches!(self, Self::Unknown | Self::Unrecognized)
    }
}

#[derive(Clone)]
pub struct QueryState {
    runs: Arc<Mutex<HashMap<String, Arc<RunSlot>>>>,
    history_path: PathBuf,
    history: Arc<tokio::sync::Mutex<Option<HistoryStore>>>,
    /// 连接只读状态的同步快照（R1）：由应用服务在读连接列表、保存、删除与导入时更新。
    /// 只用来画只读标识（网格徽标、状态栏、连接行）；写入是否放行由守卫每次回读配置库判定，
    /// 不依赖这份快照。
    read_only: Arc<Mutex<HashMap<String, bool>>>,
    /// 正在全量导出的连接（R2）：只占位，不建运行记录。查询窗口据此立即给出提示，
    /// 而不是在这条连接的业务会话租约上静默等待。
    holds: Arc<Mutex<HashSet<String>>>,
    /// 发起查询与发起全量导出的互斥闸：两条路径的「判定 + 占位」都在这把锁下完成，
    /// 不会交错成「查询与全量导出同时被放行」之后在租约上静默等待。
    gate: Arc<Mutex<()>>,
}

struct RunSlot {
    snapshot: Mutex<RunDto>,
    cancel_flag: Arc<AtomicBool>,
    started: Instant,
    pace: Arc<exec::Pace>,
    stop_prompt: tokio::sync::Notify,
}


#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BatchDecision {
    Continue,
    ContinueAll,
    Stop,
}

pub(crate) type BatchAnswer = (usize, BatchDecision);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunDto {
    pub id: String,
    pub connection_id: String,
    pub connection_name: String,
    pub database: String,
    pub engine: String,
    pub status: String,
    pub cancel: String,
    pub cancel_message: String,
    pub via_ssh: bool,
    pub fresh_channel: bool,
    pub statements: Vec<StatementDto>,
    /// 这条连接共享的事务快照与本次执行的事务效果；非关系型或连接未打开时为 None。
    /// 同一连接的所有业务标签看到的快照来自同一个协调器（R5）。
    pub transaction: Option<TransactionReport>,
    pub started_at: String,
    pub elapsed_ms: u64,
}

/// 查询结果携带的事务信息（R3、R5、R9、R10）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionReport {
    /// 批次结束时这条连接共享的事务快照。
    pub snapshot: TransactionSnapshot,
    /// 批次里最后一条影响事务的语句的效果。
    pub effect: Option<TransactionEffect>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatementDto {
    /// 用户写的那条语句（草稿原文）；界面展示和定位以它为准。
    pub sql: String,
    /// 驱动实际发出的语句；被自动改写时与 sql 不同，未执行时为 None。
    pub sent_sql: Option<String>,
    /// 自动改写说明；手写 LIMIT 或不改写时为 None。
    pub rewrite: Option<exec::AutoRewrite>,
    pub status: String,
    pub message: String,
    pub columns: Vec<String>,
    pub column_types: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub truncated: bool,
    pub affected: Option<u64>,
    /// 这一条语句自己的耗时（毫秒）。执行中、被取消或没有执行的语句没有耗时。
    pub elapsed_ms: Option<u64>,
    /// 失败语句的驱动错误位置，相对这一条语句；驱动没给位置时为 None。
    pub error_at: Option<exec::ErrorAt>,
    /// 失败语句的驱动错误码（如 PostgreSQL 的 SQLSTATE）；驱动没给时为 None。
    pub error_code: Option<String>,
    /// 失败语句的共享诊断材料（来源/类别/原始消息/码/位置/detail/hint/写入结果）；
    /// 成功、等待或纯本地原因时为 None。界面按它原样呈现，不再从消息猜测分类。
    pub error: Option<crate::error_info::ErrorInfo>,
    /// 这一条语句对连接级事务的效果；没有事务面或没有影响时为 None。
    pub transaction: Option<TransactionEffect>,
    /// 同一条语句的第几个结果集 / 共几个（存储过程返回多个结果集时）；只有一个结果集时为 None。
    pub result_set: Option<(usize, usize)>,
}

impl RunDto {
    pub fn batch_state(&self) -> BatchState {
        BatchState::from_wire(&self.status)
    }

    pub fn cancel_phase(&self) -> CancelPhase {
        CancelPhase::from_wire(&self.cancel)
    }
}

impl StatementDto {
    pub fn state(&self) -> StatementState {
        StatementState::from_wire(&self.status)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartRequest {
    pub connection_id: String,
    pub connection_name: String,
    pub database: String,
    pub engine: String,
    pub sql: String,
    pub limit: u64,
    /// 语句超时（毫秒）。None 或 0 表示不限制；整批结束会话级设置会复位。
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

impl QueryState {
    pub fn new(history_path: PathBuf) -> Self {
        Self {
            runs: Arc::new(Mutex::new(HashMap::new())),
            history_path,
            history: Arc::new(tokio::sync::Mutex::new(None)),
            read_only: Arc::new(Mutex::new(HashMap::new())),
            holds: Arc::new(Mutex::new(HashSet::new())),
            gate: Arc::new(Mutex::new(())),
        }
    }

    /// 整份替换连接只读快照（读连接列表之后）。
    pub fn replace_read_only(&self, rows: impl IntoIterator<Item = (String, bool)>) {
        if let Ok(mut snapshot) = self.read_only.lock() {
            snapshot.clear();
            snapshot.extend(rows);
        }
    }

    pub fn note_read_only(&self, id: &str, read_only: bool) {
        if let Ok(mut snapshot) = self.read_only.lock() {
            snapshot.insert(id.to_owned(), read_only);
        }
    }

    pub fn forget_read_only(&self, id: &str) {
        if let Ok(mut snapshot) = self.read_only.lock() {
            snapshot.remove(id);
        }
    }

    /// 同步读取这条连接的只读状态；快照里没有时为 None。
    pub fn cached_read_only(&self, id: &str) -> Option<bool> {
        self.read_only.lock().ok().and_then(|snapshot| snapshot.get(id).copied())
    }

    pub fn from_config_path(config: &Path) -> Self {
        let history = config.parent().unwrap_or_else(|| Path::new(".")).join("query-history.sqlite");
        Self::new(history)
    }

    pub async fn history(&self) -> Result<HistoryStore, String> {
        let mut guard = self.history.lock().await;
        if guard.is_none() {
            *guard = Some(HistoryStore::open(&self.history_path).await?);
        }
        Ok(guard.as_ref().expect("历史刚刚打开").clone())
    }

    #[cfg(test)]
    pub fn retained_run_count(&self) -> usize {
        self.runs.lock().expect("runs").len()
    }

    #[cfg(test)]
    pub fn is_connection_busy(&self, connection_id: &str) -> bool {
        connection_busy(self, connection_id)
    }

    #[cfg(test)]
    pub async fn lock_history_for_test(&self) -> tokio::sync::MutexGuard<'_, Option<HistoryStore>> {
        self.history.lock().await
    }
}

struct Reservation {
    state: QueryState,
    id: String,
    slot: Arc<RunSlot>,
    active: bool,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.active {
            self.state.runs.lock().expect("runs").remove(&self.id);
        }
    }
}

/// 只读预检用哪一份只读状态。两种方式最终都以配置库为准：守卫每次判定都同步回读一次配置库，
/// 应用服务的同步快照只用来画只读标识，不参与放行判定。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Guarded {
    /// 这里直接向守卫要状态（`guard::state_sync`）。
    Check,
    /// 调用方已经向守卫要过状态（查询视图在发起执行任务之前取，避免执行链路里再等一次）。
    State(crate::application::guard::State),
}

pub async fn start_run(service: &Arc<Service>, state: &QueryState, request: StartRequest) -> Result<RunDto, String> {
    start_workbench_run(service, state, request, None, Guarded::Check).await
}

pub(crate) async fn start_workbench_run(
    service: &Arc<Service>,
    state: &QueryState,
    request: StartRequest,
    answers: Option<tokio::sync::mpsc::UnboundedReceiver<BatchAnswer>>,
    guarded: Guarded,
) -> Result<RunDto, String> {
    let report = split_sql(&request.engine, &request.sql);
    if let Some(reason) = report.refusal {
        return Err(reason);
    }
    if report.pieces.is_empty() {
        if !report.notices.is_empty() {
            return Err(report.notices.join(""));
        }
        return Err("只有空白或注释，没有发送。".to_owned());
    }
    let notices = report.notices;
    let parts = report.pieces;
    let transport = service.cancel_transport(&request.connection_id).unwrap_or_default();
    let via_ssh = transport.via_ssh();
    let id = uuid::Uuid::new_v4().to_string();
    let started_at = chrono::Utc::now().to_rfc3339();
    let cancel_flag = transport.sqlite_flag().unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let statements = parts
        .iter()
        .map(|piece| StatementDto {
            sql: piece.text.clone(),
            sent_sql: None,
            rewrite: None,
            status: "pending".to_owned(),
            message: String::new(),
            columns: Vec::new(),
            column_types: Vec::new(),
            rows: Vec::new(),
            truncated: false,
            affected: None,
            elapsed_ms: None,
            error_at: None,
            error_code: None,
            error: None,
            transaction: None,
            result_set: None,
        })
        .collect::<Vec<_>>();
    // 批次开始前先取一次共享快照：执行结束前界面看到的是这条连接当前的事务状态。
    let transaction = service.transaction_coordinator(&request.connection_id);
    let transaction_report = transaction
        .as_ref()
        .and_then(|coordinator| coordinator.snapshot())
        .map(|snapshot| TransactionReport { snapshot, effect: None });
    let snapshot = RunDto {
        id: id.clone(),
        connection_id: request.connection_id.clone(),
        connection_name: request.connection_name.clone(),
        database: request.database.clone(),
        engine: request.engine.clone(),
        status: "running".to_owned(),
        cancel: "none".to_owned(),
        cancel_message: String::new(),
        via_ssh,
        fresh_channel: false,
        statements,
        transaction: transaction_report,
        started_at: started_at.clone(),
        elapsed_ms: 0,
    };
    // 任何 await 之前占住这条连接，失败时由 Reservation 撤掉占位。
    let mut reservation = reserve_run(state, snapshot.clone(), Arc::clone(&cancel_flag))?;
    cancel_flag.store(false, Ordering::SeqCst);
    // R1：只读连接上整批预检。占位在预检之前已拿到，所以预检期间同一条连接不会插进第二个执行。
    // 判定不在执行任务里做：查询视图在界面线程上同步取好状态传进来（`Guarded::State`），
    // 执行链路里不再等配置库；其它调用方（`start_run`）在这里同步读一次。
    let current = match guarded {
        // 以配置库为准（同步读一次，不给执行链路加异步往返）；界面快照只用来画只读标识。
        Guarded::Check => crate::application::guard::state_sync(service, &request.connection_id),
        Guarded::State(current) => current,
    };
    if let Some(refusal) = crate::application::guard::run_refusal(current, &request.engine, &request.sql) {
        return Err(refusal.message());
    }
    let query = service.query_session(&request.connection_id).await?.ok_or_else(|| {
        // lost 状态明确拒绝新执行：结果未知的写语句不会被静默排队重放（R4）。
        if matches!(service.session_condition(&request.connection_id), Some(SessionCondition::Lost { .. })) {
            "连接已断开，自动重连成功后才能执行。没有把这次语句排队重发。".to_owned()
        } else {
            "这条连接还没有打开，没有另开新的连接。".to_owned()
        }
    })?;
    if query.session.is_scripted() {
        return Err("这个连接没有连着可查询的数据库".to_owned());
    }
    let lease = query.lease;
    let mut driver = match exec::LiveDriver::attach(query.session, &request.engine, &request.database, transport, request.timeout_ms).await {
        Ok(driver) => driver,
        Err(err) => return Err(err),
    };
    driver.set_sink(Arc::new(SlotSink { slot: Arc::clone(&reservation.slot) }));
    let history = match state.history().await {
        Ok(history) => history,
        Err(err) => return Err(err),
    };
    history
        .insert(&HistoryDraft {
            id: id.clone(),
            sql: request.sql.clone(),
            connection_id: request.connection_id.clone(),
            connection_name: request.connection_name.clone(),
            database_name: request.database.clone(),
            engine: request.engine.clone(),
            started_at: started_at.clone(),
            summary: "执行中".to_owned(),
        })
        .await?;
    let limit = exec::clamp_limit(request.limit);
    let slot = Arc::clone(&reservation.slot);
    reservation.active = false;
    let history_state = state.clone();
    let pace = Arc::clone(&slot.pace);
    tokio::spawn(async move {
        // 批次从 attach 到复位一直持有业务执行租约：同连接的其他业务执行必须等待（ADR-1）。
        let _lease = lease;
        let _finish_pace = FinishPace(Arc::clone(&pace));
        let interactive = parts.len() > 1
            && crate::adapters::query::workbench_named(&request.engine) == Some(crate::adapters::Workbench::Relational);
        let batch = {
            // 每条语句实际开始时由驱动包装发布 running 中间快照；后续语句保持 pending。
            let driver = StatusDriver { inner: &driver, slot: &slot };
            if let Some(answers) = answers.filter(|_| interactive) {
                let mut observer = InteractiveBatch { slot: &slot, answers, continue_all: false };
                exec::run_batch_observed(&parts, limit, &cancel_flag, via_ssh, &driver, transaction.as_deref(), Some(&mut observer)).await
            } else {
                let mut observer = ProgressObserver { slot: &slot };
                exec::run_batch_observed(&parts, limit, &cancel_flag, via_ssh, &driver, transaction.as_deref(), Some(&mut observer)).await
            }
        };
        // 整批结束后在业务会话上把语句超时设置复位，不泄漏到这一批之外。
        let _ = driver.finish().await;
        let summary = summary_of(&batch);
        let status = history_status(batch.status);
        finish_run(&slot, batch, &notices);
        if let Ok(store) = history_state.history().await {
            let _ = store
                .finish(&id, &chrono::Utc::now().to_rfc3339(), status, slot.started.elapsed().as_millis() as i64, &summary)
                .await;
        }
    });
    Ok(snapshot)
}

fn reserve_run(state: &QueryState, snapshot: RunDto, cancel_flag: Arc<AtomicBool>) -> Result<Reservation, String> {
    // 判定与占位都在闸内：全量导出占位先看，查询窗口立即得到「这条连接正在全量导出」，
    // 而不是先被放行、再在租约上静默等待。
    let _gate = state.gate.lock().expect("gate");
    if export_holds(state, &snapshot.connection_id) {
        return Err(export_busy_message());
    }
    let mut runs = state.runs.lock().expect("runs");
    if runs.values().any(|slot| slot_busy(slot, &snapshot.connection_id)) {
        return Err("这个连接已有正在执行的查询。可以切换到其他标签继续编辑。".to_owned());
    }
    let id = snapshot.id.clone();
    let slot = Arc::new(RunSlot {
        snapshot: Mutex::new(snapshot),
        cancel_flag,
        started: Instant::now(),
        pace: Arc::new(exec::Pace::new()),
        stop_prompt: tokio::sync::Notify::new(),
    });
    runs.insert(id.clone(), Arc::clone(&slot));
    Ok(Reservation {
        state: state.clone(),
        id,
        slot,
        active: true,
    })
}

fn export_holds(state: &QueryState, connection_id: &str) -> bool {
    state.holds.lock().expect("holds").contains(connection_id)
}

fn export_busy_message() -> String {
    crate::i18n::text(crate::i18n::interface_locale(), "query.export.busy")
}

/// 全量导出期间占住这条连接的查询占位。只占位、不建运行记录：
/// 查询窗口在发起执行时立即拿到明确提示，导出结束或取消时占位随 `ConnectionHold` 释放。
pub struct ConnectionHold {
    state: QueryState,
    connection_id: String,
}

impl Drop for ConnectionHold {
    fn drop(&mut self) {
        self.state.holds.lock().expect("holds").remove(&self.connection_id);
    }
}

/// 占住这条连接的查询占位。这条连接上已有执行中的查询或导出时拒绝，不排队等待。
pub fn reserve_connection(state: &QueryState, connection_id: &str) -> Result<ConnectionHold, String> {
    // 与 reserve_run 同一把闸：判定与占位是一个整体，不会与正在发起的查询交错。
    let _gate = state.gate.lock().expect("gate");
    let mut holds = state.holds.lock().expect("holds");
    if holds.contains(connection_id) {
        return Err(export_busy_message());
    }
    if state.runs.lock().expect("runs").values().any(|slot| slot_busy(slot, connection_id)) {
        return Err(crate::i18n::text(crate::i18n::interface_locale(), "query.export.queryRunning"));
    }
    holds.insert(connection_id.to_owned());
    Ok(ConnectionHold { state: state.clone(), connection_id: connection_id.to_owned() })
}

fn finish_run(slot: &RunSlot, batch: exec::BatchReport, notices: &[String]) {
    let mut snap = slot.snapshot.lock().expect("snapshot");
    if batch.cancel.phase_state() != CancelPhase::None {
        snap.cancel = batch.cancel.phase.to_owned();
        snap.cancel_message = batch.cancel.message;
        snap.fresh_channel = batch.cancel.fresh_channel;
    }
    snap.status = batch.status.to_owned();
    snap.elapsed_ms = u64::try_from(slot.started.elapsed().as_millis()).unwrap_or(u64::MAX);
    // 批次结束时的共享快照与最后效果：同连接其他标签与消息页据此同步（R5、R9、R10）。
    snap.transaction = batch.transaction.map(|snapshot| TransactionReport {
        snapshot,
        effect: batch.transaction_effect,
    });
    let mut statements = Vec::new();
    for (logical, (report, previous)) in batch.statements.into_iter().zip(&mut snap.statements).enumerate() {
        let mut pages = statement_dtos(report);
        let first = &mut pages[0];
        let keep_partial = first.rows.is_empty()
            && !previous.rows.is_empty()
            && matches!(
                first.state(),
                StatementState::Cancelled | StatementState::Error | StatementState::Unknown | StatementState::Unrecognized
            );
        if keep_partial {
            first.columns = std::mem::take(&mut previous.columns);
            first.column_types = std::mem::take(&mut previous.column_types);
            first.rows = std::mem::take(&mut previous.rows);
            first.truncated = previous.truncated;
        }
        for page in &mut pages {
            if let Some(info) = page.error.as_mut() {
                info.statement = Some(logical);
                info.result_set = page.result_set;
            }
        }
        statements.extend(pages);
    }
    if let Some(first) = statements.first_mut() {
        if !notices.is_empty() {
            let note = notices.join("");
            first.message = if first.message.is_empty() { note } else { format!("{note}{}", first.message) };
        }
    }
    snap.statements = statements;
}

/// 一条语句的结果页：通常一个；存储过程返回多个结果集时每个结果集一页（结果 1/2…），
/// 最后 OK 包的影响行数、SHOW WARNINGS 和“未返回结果集”的说明写在最后一页的消息里。
fn statement_dtos(mut statement: StatementReport) -> Vec<StatementDto> {
    let extras = std::mem::take(&mut statement.extras);
    let mut first = statement_dto(statement);
    if extras.is_empty() {
        return vec![first];
    }
    let total = 1 + extras.more.len();
    if total > 1 {
        first.result_set = Some((0, total));
        if let Some(info) = first.error.as_mut() {
            info.result_set = first.result_set;
        }
    }
    let mut out = vec![first.clone()];
    for (at, set) in extras.more.into_iter().enumerate() {
        let mut next = first.clone();
        next.columns = set.columns;
        next.column_types = set.column_types;
        next.rows = set.rows;
        next.truncated = set.truncated;
        next.affected = None;
        next.message = String::new();
        // 失败诊断只挂在第一页：后续页是同一语句的额外结果集，不重复堆同一段错误。
        next.error_at = None;
        next.error_code = None;
        next.error = None;
        next.result_set = Some((at + 1, total));
        out.push(next);
    }
    let last = out.last_mut().expect("至少一个结果页");
    if last.affected.is_none() {
        last.affected = extras.affected.filter(|_| last.columns.is_empty());
    }
    // 执行层不知道界面语言：按中文模板写进消息，显示时由 `localize_call_notes` 换成界面语言。
    let zh = crate::i18n::Locale::ZhCn;
    let mut notes: Vec<String> = Vec::new();
    if extras.no_result_set {
        notes.push(crate::i18n::text(zh, "query.call.noResultSet"));
    }
    if let Some(affected) = extras.affected.filter(|_| total > 1) {
        notes.push(crate::i18n::fill(&crate::i18n::text(zh, "query.call.affected"), &[("n", &affected.to_string())]));
    }
    if !extras.warnings.is_empty() {
        let head = crate::i18n::fill(&crate::i18n::text(zh, "query.call.warnings"), &[("n", &extras.warnings.len().to_string())]);
        notes.push(format!("{head}{}", extras.warnings.join(&crate::i18n::text(zh, "query.call.warningSep"))));
    }
    notes.extend(extras.notes);
    if !notes.is_empty() {
        let text = notes.join(" ");
        last.message = if last.message.trim().is_empty() { text } else { format!("{} {text}", last.message) };
    }
    out
}

/// 修订 6：CALL 额外说明（未返回结果集、影响行数、警告）按界面语言显示。执行层按中文模板写入消息，
/// 这里把认得出的模板片段换成界面语言的同一条模板；其余文字（服务器原文）原样保留。
pub fn localize_call_notes(message: &str, locale: crate::i18n::Locale) -> String {
    use crate::i18n::{fill, text, Locale};
    if locale == Locale::ZhCn || message.is_empty() {
        return message.to_owned();
    }
    let zh = Locale::ZhCn;
    let mut out = message.replace(&text(zh, "query.call.noResultSet"), &text(locale, "query.call.noResultSet"));
    // 带 {n} 的模板：按占位符前后的固定文字找出数字，再按界面语言的模板重填。
    let swap_numbered = |input: &str, key: &str| -> (String, Option<usize>) {
        let template = text(zh, key);
        let Some((before, after)) = template.split_once("{n}") else { return (input.to_owned(), None) };
        let mut result = String::new();
        let mut rest = input;
        let mut tail_at = None;
        while let Some(at) = rest.find(before) {
            let digits_start = at + before.len();
            let digits: String = rest[digits_start..].chars().take_while(|ch| ch.is_ascii_digit()).collect();
            if digits.is_empty() || !rest[digits_start + digits.len()..].starts_with(after) {
                result.push_str(&rest[..digits_start]);
                rest = &rest[digits_start..];
                continue;
            }
            result.push_str(&rest[..at]);
            result.push_str(&fill(&text(locale, key), &[("n", &digits)]));
            rest = &rest[digits_start + digits.len() + after.len()..];
            tail_at = Some(result.len());
        }
        result.push_str(rest);
        (result, tail_at)
    };
    out = swap_numbered(&out, "query.call.affected").0;
    let (swapped, warnings_at) = swap_numbered(&out, "query.call.warnings");
    out = swapped;
    // 警告清单之间的分隔符也换成界面语言的写法。
    if let Some(at) = warnings_at {
        let (head, list) = out.split_at(at);
        out = format!("{head}{}", list.replace(&text(zh, "query.call.warningSep"), &text(locale, "query.call.warningSep")));
    }
    out
}

fn statement_dto(statement: StatementReport) -> StatementDto {
    // 没有改写时实际语句就是原文，不给前端多一份重复文本；没执行过的语句为空。
    let sent_sql = (!statement.sent_sql.is_empty() && statement.sent_sql != statement.sql).then_some(statement.sent_sql);
    StatementDto {
        sql: statement.sql,
        sent_sql,
        rewrite: statement.rewrite,
        status: statement.status.to_owned(),
        message: statement.message,
        columns: statement.columns,
        column_types: statement.column_types,
        rows: statement.rows,
        truncated: statement.truncated,
        affected: statement.affected,
        elapsed_ms: statement.elapsed_ms,
        error_at: statement.error_at,
        error_code: statement.error_code,
        error: statement.error,
        transaction: statement.transaction,
        result_set: None,
    }
}

impl RunSlot {
    /// 语句实际开始时发布 running：只能从 pending 推进，不覆盖已到终态的语句；
    /// 后续语句保持 pending。唤醒正在等待快照的轮询。
    fn mark_running(&self, index: usize) {
        {
            let mut snap = self.snapshot.lock().expect("snapshot");
            if let Some(statement) = snap.statements.get_mut(index) {
                if statement.state() == StatementState::Pending {
                    statement.status = StatementState::Running.as_str().to_owned();
                }
            }
            snap.elapsed_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        }
        self.pace.bump();
    }

    fn record_finished(&self, index: usize, report: &StatementReport) {
        let mut snap = self.snapshot.lock().expect("snapshot");
        let Some(statement) = snap.statements.get_mut(index) else { return };
        statement.status = report.status.to_owned();
        statement.message.clone_from(&report.message);
        statement.elapsed_ms = report.elapsed_ms;
        statement.transaction = report.transaction;
        statement.error_at = report.error_at;
        statement.error_code.clone_from(&report.error_code);
        statement.error = report.error.clone();
        if let Some(info) = statement.error.as_mut() {
            info.statement = Some(index);
        }
        statement.rewrite.clone_from(&report.rewrite);
        statement.sent_sql = (report.sent_sql != report.sql && !report.sent_sql.is_empty()).then(|| report.sent_sql.clone());
        statement.affected = report.affected;
        if !report.columns.is_empty() {
            statement.columns.clone_from(&report.columns);
            statement.column_types.clone_from(&report.column_types);
            if statement.rows.len() < report.rows.len() {
                statement.rows.extend_from_slice(&report.rows[statement.rows.len()..]);
            }
            statement.truncated = report.truncated;
        }
        snap.elapsed_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
    }
}

/// 驱动包装：每批循环在 `set_statement_index`（真正开始这条语句之前）被调用一次，
/// 由它在快照里把这条语句标为 running。探针不经过这里，不占语句序号。
struct StatusDriver<'a> {
    inner: &'a dyn exec::StatementDriver,
    slot: &'a RunSlot,
}

#[async_trait::async_trait]
impl exec::StatementDriver for StatusDriver<'_> {
    fn set_statement_index(&self, index: usize) {
        self.inner.set_statement_index(index);
        self.slot.mark_running(index);
    }

    async fn run(&self, sql: &str, limit: usize, cancel: &Arc<AtomicBool>) -> exec::DriverReport {
        self.inner.run(sql, limit, cancel).await
    }

    async fn probe(&self, sql: &str) -> Option<StatementValue> {
        self.inner.probe(sql).await
    }

    fn paused(&self) -> std::time::Duration {
        self.inner.paused()
    }
}

/// 非交互批次的观察者：每条语句结束后立即发布它的终态，已完成语句不留在 running。
struct ProgressObserver<'a> {
    slot: &'a RunSlot,
}

#[async_trait::async_trait]
impl exec::BatchObserver for ProgressObserver<'_> {
    async fn finished(&mut self, index: usize, report: &StatementReport, _recoverable: bool) -> bool {
        self.slot.record_finished(index, report);
        self.slot.pace.bump();
        false
    }
}

struct SlotSink {
    slot: Arc<RunSlot>,
}

struct InteractiveBatch<'a> {
    slot: &'a RunSlot,
    answers: tokio::sync::mpsc::UnboundedReceiver<BatchAnswer>,
    continue_all: bool,
}

#[async_trait::async_trait]
impl exec::BatchObserver for InteractiveBatch<'_> {
    async fn finished(&mut self, index: usize, report: &StatementReport, recoverable: bool) -> bool {
        let can_resume = {
            self.slot.record_finished(index, report);
            let mut snap = self.slot.snapshot.lock().expect("snapshot");
            let can_resume = recoverable
                && snap.batch_state() == BatchState::Running
                && !self.answers.is_closed();
            if can_resume && !self.continue_all {
                snap.status = BatchState::AwaitingDecision.as_str().to_owned();
            }
            can_resume
        };
        self.slot.pace.bump();
        if !can_resume || self.continue_all {
            return can_resume;
        }
        loop {
            let answer = tokio::select! {
                biased;
                _ = self.slot.stop_prompt.notified() => None,
                answer = self.answers.recv() => answer,
            };
            let Some((at, decision)) = answer else { return false };
            if at != index {
                continue;
            }
            let mut snap = self.slot.snapshot.lock().expect("snapshot");
            if decision == BatchDecision::Stop || snap.batch_state() != BatchState::AwaitingDecision {
                return false;
            }
            self.continue_all = decision == BatchDecision::ContinueAll;
            snap.status = BatchState::Running.as_str().to_owned();
            self.slot.pace.bump();
            return true;
        }
    }
}

#[async_trait::async_trait]
impl RowSink for SlotSink {
    async fn publish(&self, index: usize, value: &StatementValue) {
        {
            let mut snap = self.slot.snapshot.lock().expect("snapshot");
            if let Some(statement) = snap.statements.get_mut(index) {
                // 只把等待/执行中的语句标为 running，不覆盖已到终态的语句。
                if matches!(statement.state(), StatementState::Pending | StatementState::Running) {
                    statement.status = StatementState::Running.as_str().to_owned();
                }
                // 同一语句的中间快照是累积行；已经发布的前缀保持原存储。
                if statement.columns == value.columns && statement.rows.len() <= value.rows.len() {
                    statement.rows.extend(value.rows[statement.rows.len()..].iter().cloned());
                } else {
                    statement.rows = value.rows.clone();
                }
                statement.columns.clone_from(&value.columns);
                statement.column_types.clone_from(&value.column_types);
                statement.truncated = value.truncated;
                statement.affected = value.affected;
            }
            snap.elapsed_ms = u64::try_from(self.slot.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        }
        self.slot.pace.bump();
    }

    async fn pause(&self, cancel: &AtomicBool) -> Result<(), String> {
        self.slot.pace.wait_continue(cancel).await
    }
}

struct FinishPace(Arc<exec::Pace>);

impl Drop for FinishPace {
    fn drop(&mut self) {
        self.0.finish();
    }
}

fn summary_of(batch: &exec::BatchReport) -> String {
    match BatchState::from_wire(batch.status) {
        BatchState::Done => format!("{} 条语句完成", batch.statements.iter().filter(|item| StatementState::from_wire(item.status) == StatementState::Ok).count()),
        BatchState::Error => batch
            .statements
            .iter()
            .find(|item| StatementState::from_wire(item.status) == StatementState::Error)
            .map(|item| item.message.clone())
            .unwrap_or_else(|| "执行失败".to_owned()),
        BatchState::Unknown | BatchState::Unrecognized => "连接中断，结果未知".to_owned(),
        BatchState::Cancelled => "数据库已确认取消，查询已停止".to_owned(),
        _ => "执行结束".to_owned(),
    }
}

fn history_status(status: &str) -> &'static str {
    let state = BatchState::from_wire(status);
    if state.is_success() {
        "ok"
    } else if state.is_failed() {
        "error"
    } else if state.is_unknown() {
        "unknown"
    } else if state == BatchState::Cancelled {
        "cancelled"
    } else {
        "error"
    }
}

#[cfg(test)]
mod result_set_tests {
    use super::*;
    use crate::query::exec::{ResultExtras, StatementValue};

    fn report(columns: &[&str], affected: Option<u64>, extras: ResultExtras) -> StatementReport {
        StatementReport {
            sql: "CALL p()".to_owned(),
            sent_sql: "CALL p()".to_owned(),
            rewrite: None,
            status: "ok",
            message: String::new(),
            columns: columns.iter().map(|column| (*column).to_owned()).collect(),
            column_types: Vec::new(),
            rows: Vec::new(),
            truncated: false,
            affected,
            elapsed_ms: Some(2),
            error_at: None,
            error_code: None,
            error: None,
            transaction: None,
            extras,
        }
    }

    /// R14：CALL 的每个结果集一页（结果 1/2…），最后一页的消息带影响行数和警告；没有结果集时给出提示。
    #[test]
    fn procedure_result_sets_become_pages_with_warnings_on_the_last() {
        let set = StatementValue { columns: vec!["id".to_owned()], column_types: Vec::new(), rows: vec![vec![Some("1".to_owned())]], truncated: false, affected: None };
        let extras = ResultExtras { more: vec![set], affected: Some(0), warnings: vec!["Warning 1642: demo".to_owned()], notes: Vec::new(), no_result_set: false, partial: None };
        let pages = statement_dtos(report(&["order_id"], None, extras));
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].result_set, Some((0, 2)));
        assert_eq!(pages[1].result_set, Some((1, 2)));
        assert_eq!(pages[1].columns, vec!["id".to_owned()]);
        assert!(pages[0].message.is_empty());
        assert!(pages[1].message.contains("警告（1 条）") && pages[1].message.contains("demo"), "{}", pages[1].message);

        let none = statement_dtos(report(&[], Some(0), ResultExtras { no_result_set: true, ..Default::default() }));
        assert_eq!(none.len(), 1);
        assert_eq!(none[0].result_set, None);
        assert!(none[0].message.contains("未返回结果集"), "{}", none[0].message);

        let plain = statement_dtos(report(&["v"], None, ResultExtras::default()));
        assert_eq!(plain.len(), 1);
        assert!(plain[0].message.is_empty());
    }

    /// 修订 6：CALL 提示文字走 i18n，中英文都有；英文界面不残留中文模板，服务器原文保留。
    #[test]
    fn procedure_notes_follow_the_interface_language() {
        use crate::i18n::Locale;
        let set = StatementValue { columns: vec!["id".to_owned()], column_types: Vec::new(), rows: Vec::new(), truncated: false, affected: None };
        let extras = ResultExtras {
            more: vec![set],
            affected: Some(3),
            warnings: vec!["Warning 1642: demo".to_owned(), "Note 1051: other".to_owned()],
            notes: Vec::new(),
            no_result_set: false,
            partial: None,
        };
        let pages = statement_dtos(report(&["order_id"], None, extras));
        let zh = localize_call_notes(&pages[1].message, Locale::ZhCn);
        assert!(zh.contains("影响 3 行。") && zh.contains("警告（2 条）："), "{zh}");
        let en = localize_call_notes(&pages[1].message, Locale::En);
        assert!(en.contains("3 rows affected.") && en.contains("Warnings (2): Warning 1642: demo; Note 1051: other"), "{en}");
        assert!(!crate::ddl::english::has_cjk(&en), "{en}");

        let none = statement_dtos(report(&[], Some(0), ResultExtras { no_result_set: true, ..Default::default() }));
        assert_eq!(localize_call_notes(&none[0].message, Locale::En), "The procedure ran and returned no result set.");
        for key in ["query.call.noResultSet", "query.call.affected", "query.call.warnings", "query.call.warningSep"] {
            assert_ne!(crate::i18n::text(Locale::ZhCn, key), crate::i18n::text(Locale::En, key), "{key}");
        }
        // 不是模板的文字原样保留。
        assert_eq!(localize_call_notes("影响 x 行。", Locale::En), "影响 x 行。");
    }

    /// 失败语句的结构化诊断透传到 DTO：第一页带完整 ErrorInfo（含 detail/hint），
    /// 同一语句的后续结果集页不重复堆同一段错误。
    #[test]
    fn failed_statement_error_info_reaches_the_first_page_only() {
        use crate::error_info::{ErrorAt, ErrorCategory, ErrorInfo, FailureSource, StatementEffect, WriteOutcome};
        let set = StatementValue { columns: vec!["id".to_owned()], column_types: Vec::new(), rows: vec![vec![Some("2".to_owned())]], truncated: false, affected: None };
        let mut failed = report(&["order_id"], None, ResultExtras { more: vec![set], ..Default::default() });
        failed.status = "error";
        failed.message = "relation \"missing\" does not exist".to_owned();
        failed.error_code = Some("42P01".to_owned());
        failed.error_at = Some(ErrorAt::Char(9));
        failed.error = Some(ErrorInfo {
            source: FailureSource::Server,
            category: ErrorCategory::MissingObject,
            raw_message: "relation \"missing\" does not exist".to_owned(),
            code: Some("42P01".to_owned()),
            detail: Some("missing is not in schema public".to_owned()),
            hint: Some("verify the relation".to_owned()),
            position: Some(ErrorAt::Char(9)),
            write_outcome: WriteOutcome::Rejected,
            effect: StatementEffect::ProvenReadOnly,
            statement: None,
            result_set: None,
            sent_sql: None,
            inferred: false,
        });
        let pages = statement_dtos(failed);
        assert_eq!(pages.len(), 2);
        let first = pages[0].error.as_ref().expect("第一页保留结构化诊断");
        assert_eq!(first.category, ErrorCategory::MissingObject);
        assert_eq!(first.detail.as_deref(), Some("missing is not in schema public"));
        assert_eq!(first.hint.as_deref(), Some("verify the relation"));
        assert_eq!(first.result_set, Some((0, 2)), "诊断里的结果集序号随页填写");
        assert!(pages[1].error.is_none(), "后续结果集页不重复错误诊断");
    }

    /// R14：过程中途失败时，已经读到的结果集仍是一页一个，但每页都按失败显示；
    /// 错误原文与错误码在第一页（错误标记与“跳到错误”按第一页定位）。
    #[test]
    fn a_failed_procedure_keeps_its_pages_marked_as_failed() {
        let set = StatementValue { columns: vec!["id".to_owned()], column_types: Vec::new(), rows: vec![vec![Some("2".to_owned())]], truncated: false, affected: None };
        let mut failed = report(&["order_id"], None, ResultExtras { more: vec![set], ..Default::default() });
        failed.status = "error";
        failed.message = "order check failed".to_owned();
        failed.error_code = Some("1644".to_owned());
        failed.rows = vec![vec![Some("1".to_owned())]];
        let pages = statement_dtos(failed);
        assert_eq!(pages.len(), 2);
        assert!(pages.iter().all(|page| page.status == "error"), "每一页都按失败显示");
        assert_eq!(pages[0].message, "order check failed");
        assert_eq!(pages[0].error_code.as_deref(), Some("1644"));
        assert_eq!(pages[0].rows, vec![vec![Some("1".to_owned())]], "已读到的第一个结果集保留");
        assert_eq!(pages[1].rows, vec![vec![Some("2".to_owned())]], "已读到的第二个结果集保留");
    }
}

#[cfg(test)]
fn connection_busy(state: &QueryState, connection_id: &str) -> bool {
    state.runs.lock().expect("runs").values().any(|slot| slot_busy(slot, connection_id))
}

fn slot_busy(slot: &RunSlot, connection_id: &str) -> bool {
    let snap = slot.snapshot.lock().expect("snapshot");
    snap.connection_id == connection_id && snap.batch_state().is_pending()
}

pub async fn request_cancel(service: &Arc<Service>, state: &QueryState, run_id: &str) -> Result<RunDto, String> {
    let slot = state
        .runs
        .lock()
        .expect("runs")
        .get(run_id)
        .cloned()
        .ok_or_else(|| "找不到这次执行".to_owned())?;
    let connection_id = slot.snapshot.lock().expect("snapshot").connection_id.clone();
    let transport = service.cancel_transport(&connection_id).unwrap_or_default();
    let via_ssh = transport.via_ssh();
    {
        let mut snap = slot.snapshot.lock().expect("snapshot");
        if snap.batch_state() == BatchState::AwaitingDecision {
            let requested = cancel::on_request(via_ssh);
            snap.status = BatchState::CancelRequested.as_str().to_owned();
            snap.cancel = requested.phase.to_owned();
            snap.cancel_message = requested.message;
            snap.via_ssh = via_ssh;
            slot.cancel_flag.store(true, Ordering::SeqCst);
            slot.stop_prompt.notify_one();
            slot.pace.bump();
            return Ok(snap.clone());
        }
        if !snap.batch_state().is_pending() {
            return Ok(snap.clone());
        }
        let requested = cancel::on_request(via_ssh);
        snap.status = BatchState::CancelRequested.as_str().to_owned();
        snap.cancel = requested.phase.to_owned();
        snap.cancel_message = requested.message;
        snap.via_ssh = via_ssh;
    }
    let delivery = cancel::deliver_cancel(&transport).await;
    let mut view: CancelView = cancel::on_request(via_ssh);
    cancel::on_delivery(&mut view, delivery, via_ssh);
    if view.phase_state() == CancelPhase::Requested {
        slot.cancel_flag.store(true, Ordering::SeqCst);
    }
    slot.pace.kick();
    let mut snap = slot.snapshot.lock().expect("snapshot");
    // 取消请求期间批次可能已经到达终态：终态不被迟到的取消回执覆盖（R3、R6）。
    if matches!(snap.batch_state(), BatchState::Running | BatchState::CancelRequested) {
        let failed = view.phase_state() == CancelPhase::Failed;
        snap.cancel = view.phase.to_owned();
        snap.cancel_message = view.message;
        snap.fresh_channel = view.fresh_channel;
        snap.via_ssh = via_ssh;
        snap.status = if failed {
            BatchState::Running.as_str().to_owned()
        } else {
            BatchState::CancelRequested.as_str().to_owned()
        };
    }
    slot.pace.bump();
    Ok(snap.clone())
}

pub async fn poll_run(state: &QueryState, run_id: &str, continue_read: bool) -> Result<RunDto, String> {
    poll_snapshot(state, run_id, continue_read, None).await.map(|(_, snap)| snap)
}

/// The workbench remembers the last generation it received. A failure can arrive
/// before its first poll and then remain paused indefinitely.
pub(crate) async fn poll_snapshot(
    state: &QueryState, run_id: &str, continue_read: bool, seen: Option<u64>,
) -> Result<(u64, RunDto), String> {
    let slot = state
        .runs
        .lock()
        .expect("runs")
        .get(run_id)
        .cloned()
        .ok_or_else(|| "找不到这次执行".to_owned())?;
    let before = seen.unwrap_or_else(|| slot.pace.generation());
    let pending = slot.snapshot.lock().expect("snapshot").batch_state().is_pending();
    if continue_read && pending {
        slot.pace.request();
        slot.pace.wait_changed(before).await;
    }
    let generation = slot.pace.generation();
    let mut snap = slot.snapshot.lock().expect("snapshot").clone();
    if matches!(snap.batch_state(), BatchState::Running | BatchState::CancelRequested) {
        snap.elapsed_ms = u64::try_from(slot.started.elapsed().as_millis()).unwrap_or(u64::MAX);
    }
    Ok((generation, snap))
}

/// 前端已收到最终快照后释放后端副本；执行中和等待读取的运行仍由原生命周期持有。
pub fn release_run(state: &QueryState, run_id: &str) -> bool {
    let mut runs = state.runs.lock().expect("runs");
    let finished = runs.get(run_id).is_some_and(|slot| {
        slot.snapshot.lock().expect("snapshot").batch_state().is_terminal()
    });
    if finished {
        runs.remove(run_id);
    }
    finished
}

pub fn query_release(query: &QueryState, run_id: String) -> bool {
    release_run(query, &run_id)
}

pub async fn query_start(connections: &ConnectionsState, query: &QueryState, request: StartRequest) -> Result<RunDto, String> {
    start_run(&connections.service, query, request).await
}

pub async fn query_poll(query: &QueryState, run_id: String, continue_read: Option<bool>) -> Result<RunDto, String> {
    poll_run(query, &run_id, continue_read.unwrap_or(false)).await
}

pub async fn query_cancel(connections: &ConnectionsState, query: &QueryState, run_id: String) -> Result<RunDto, String> {
    request_cancel(&connections.service, query, &run_id).await
}

pub async fn query_history(query: &QueryState) -> Result<Vec<HistoryEntry>, String> {
    query.history().await?.list().await
}

pub async fn query_history_clear(query: &QueryState) -> Result<(), String> {
    query.history().await?.clear().await
}

pub async fn query_history_delete(query: &QueryState, id: String) -> Result<(), String> {
    query.history().await?.delete(&id).await
}

pub async fn query_saved_list(query: &QueryState) -> Result<Vec<SavedQuery>, String> {
    query.history().await?.list_saved().await
}

pub async fn query_saved_save(query: &QueryState, request: SaveRequest) -> Result<SavedWrite, String> {
    query.history().await?.save_named(&request).await
}

pub async fn query_saved_rename(query: &QueryState, request: RenameRequest) -> Result<SavedQuery, String> {
    query.history().await?.rename_saved(&request).await
}

pub async fn query_saved_delete(query: &QueryState, id: String) -> Result<(), String> {
    query.history().await?.delete_saved(&id).await
}

#[cfg(test)]
mod guard_tests {
    use super::*;
    use crate::connections::model::{ConnectionDraft, Engine as ConnEngine, SecretInput};

    /// 存一条连接并打开它：只读开关按参数给，两条连接指向同一个库文件。
    async fn open(service: &Service, id: &str, database: &Path, read_only: bool) {
        let mut draft = ConnectionDraft::blank(ConnEngine::Sqlite);
        draft.id = Some(id.to_owned());
        draft.name = id.to_owned();
        draft.file_path = database.display().to_string();
        draft.read_only = read_only;
        service.save(draft, SecretInput::default()).await.expect("保存连接");
        let outcome = service.open(id, SecretInput::default()).await.expect("打开连接");
        assert!(outcome.connected, "测试连接没有打开：{:?}", outcome.report.summary);
    }

    fn request(connection_id: &str, sql: &str) -> StartRequest {
        StartRequest {
            connection_id: connection_id.to_owned(),
            connection_name: connection_id.to_owned(),
            database: "main".to_owned(),
            engine: "sqlite".to_owned(),
            sql: sql.to_owned(),
            limit: 10,
            timeout_ms: None,
        }
    }

    async fn settle(state: &QueryState, mut run: RunDto) -> RunDto {
        let id = run.id.clone();
        while run.batch_state().is_pending() {
            run = poll_run(state, &id, true).await.expect("轮询执行");
        }
        let _ = release_run(state, &id);
        run
    }

    /// R1：执行层按调用方传入的守卫状态整批预检（判定不在执行任务里做）。
    /// 只读：写入整批被拒、指出第一条被拦语句，一条语句都不发；无法判定：同样拦截；
    /// 只读连接上的纯只读批次照常执行；可写连接的执行照常。
    #[tokio::test]
    async fn the_run_layer_refuses_a_write_batch_unless_the_guard_state_is_writable() {
        use crate::application::guard::State as GuardState;
        let dir = std::env::temp_dir().join(format!("rillsql-run-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("orders.sqlite");
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
            .await
            .unwrap();
        sqlx::query("CREATE TABLE orders (id INTEGER PRIMARY KEY, total INTEGER)").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO orders (id, total) VALUES (1, 10)").execute(&pool).await.unwrap();

        let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
        open(&service, "ro", &database, true).await;
        open(&service, "rw", &database, false).await;
        let state = QueryState::new(dir.join("query-history.sqlite"));
        let total = || async {
            sqlx::query_scalar::<_, i64>("SELECT total FROM orders WHERE id = 1").fetch_one(&pool).await.unwrap()
        };

        // 只读：整批被拒，原因是第一条被拦语句的序号；执行占位随之撤掉，一条语句都不发。
        let refused = start_workbench_run(
            &service,
            &state,
            request("ro", "SELECT 1; UPDATE orders SET total = 0; SELECT 2"),
            None,
            Guarded::State(GuardState::ReadOnly),
        )
        .await
        .expect_err("只读状态下的写入整批被拒");
        assert!(refused.contains("第 2 条"), "{refused}");
        assert_eq!(state.retained_run_count(), 0, "被拒绝的执行不保留占位");
        assert_eq!(total().await, 10, "被拒的整批不得向服务器发送任何语句");

        // 无法判定（配置库打不开、连接 id 不在配置库里、超时）：同样拦截，同样一条语句都不发。
        let undetermined = start_workbench_run(
            &service,
            &state,
            request("ro", "UPDATE orders SET total = 0"),
            None,
            Guarded::State(GuardState::Undetermined),
        )
        .await
        .expect_err("无法判定时拦截");
        assert!(undetermined.contains("无法确认"), "{undetermined}");
        assert_eq!(total().await, 10, "无法判定时不得向服务器发送任何语句");

        // 只读连接上的纯只读批次：守卫不拦，读取不受影响。
        let started = start_workbench_run(
            &service,
            &state,
            request("ro", "SELECT total FROM orders"),
            None,
            Guarded::State(GuardState::ReadOnly),
        )
        .await
        .expect("只读连接上的只读批次照常执行");
        let run = settle(&state, started).await;
        assert_eq!(run.status, "done", "{run:?}");
        assert_eq!(run.statements[0].rows[0][0].as_deref(), Some("10"));

        // 可写：放行，写入照常生效。
        let started = start_workbench_run(
            &service,
            &state,
            request("rw", "UPDATE orders SET total = 0 WHERE id = 1"),
            None,
            Guarded::State(GuardState::Writable),
        )
        .await
        .expect("可写连接照常执行");
        let run = settle(&state, started).await;
        assert_eq!(run.status, "done", "{run:?}");
        assert_eq!(total().await, 0, "可写连接的写入照常生效");

        // 调用方没有先取状态时（`Guarded::Check`）由这里同步读一次配置库：配置库里没有这条连接，
        // 按无法判定拦截，不存在的 id 不当成可写放行。
        let unknown = start_workbench_run(&service, &state, request("nobody", "UPDATE orders SET total = 1"), None, Guarded::Check)
            .await
            .expect_err("不存在的连接按无法判定拦截");
        assert!(unknown.contains("无法确认"), "{unknown}");

        service.disconnect("ro");
        service.disconnect("rw");
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod resource_tests {
    use super::*;

    fn snapshot(id: &str, status: &str) -> RunDto {
        RunDto {
            id: id.to_owned(), connection_id: "db".to_owned(), connection_name: "DB".to_owned(),
            database: "main".to_owned(), engine: "sqlite".to_owned(), status: status.to_owned(),
            cancel: "none".to_owned(), cancel_message: String::new(), via_ssh: false, fresh_channel: false,
            statements: vec![StatementDto {
                sql: "SELECT value".to_owned(), status: "ok".to_owned(), message: String::new(),
                sent_sql: None,
                rewrite: None,
                columns: vec!["value".to_owned()], column_types: vec!["text".to_owned()],
                rows: vec![vec![Some("x".repeat(1024))]; 1000], truncated: false, affected: None,
                elapsed_ms: Some(1), error_at: None, error_code: None, error: None,
                transaction: None,
                result_set: None,
            }],
            transaction: None,
            started_at: String::new(), elapsed_ms: 0,
        }
    }

    #[tokio::test]
    async fn cumulative_publication_keeps_the_existing_row_allocations() {
        let state = QueryState::new(PathBuf::new());
        let mut run = snapshot("stream", "running");
        run.statements[0].rows.clear();
        let reservation = reserve_run(&state, run, Arc::new(AtomicBool::new(false))).unwrap();
        let sink = SlotSink { slot: Arc::clone(&reservation.slot) };
        let mut value = StatementValue { columns: vec!["value".into()], column_types: vec!["text".into()], rows: vec![vec![Some("payload".repeat(1000))]], truncated: false, affected: None };
        sink.publish(0, &value).await;
        let before = reservation.slot.snapshot.lock().unwrap().statements[0].rows[0][0].as_ref().unwrap().as_ptr();
        value.rows.push(vec![Some("next".into())]);
        sink.publish(0, &value).await;
        {
            let snap = reservation.slot.snapshot.lock().unwrap();
            assert_eq!(snap.statements[0].rows, value.rows);
            assert_eq!(before, snap.statements[0].rows[0][0].as_ref().unwrap().as_ptr(), "已发布的正文不应再次复制");
        }
        value.columns = vec!["changed".into()];
        value.rows = vec![vec![Some("replacement".into())]];
        sink.publish(0, &value).await;
        assert_eq!(reservation.slot.snapshot.lock().unwrap().statements[0].rows, value.rows);
    }

    #[test]
    fn received_results_release_their_backend_allocation() {
        let state = QueryState::new(PathBuf::new());
        for index in 0..20 {
            let id = index.to_string();
            let mut reservation = reserve_run(&state, snapshot(&id, "done"), Arc::new(AtomicBool::new(false))).unwrap();
            reservation.active = false;
            let weak = Arc::downgrade(&reservation.slot);
            drop(reservation);
            assert!(release_run(&state, &id));
            assert!(weak.upgrade().is_none(), "结果集仍被后端持有");
            assert!(state.runs.lock().unwrap().is_empty());
            assert!(!release_run(&state, &id));
        }
    }

    #[test]
    fn release_cannot_discard_running_or_cancelling_queries() {
        for status in ["running", "cancel-requested"] {
            let state = QueryState::new(PathBuf::new());
            let reservation = reserve_run(&state, snapshot("active", status), Arc::new(AtomicBool::new(false))).unwrap();
            assert!(!release_run(&state, "active"));
            assert!(state.is_connection_busy("db"));
            assert_eq!(reservation.slot.snapshot.lock().unwrap().statements[0].rows.len(), 1000);
        }
    }

    /// 全量导出只占位、不建运行记录：导出期间这条连接上的查询立即被拒绝并说明原因，
    /// 导出结束或取消后占位随 `ConnectionHold` 释放。
    #[test]
    fn export_hold_rejects_new_runs_and_releases_on_drop() {
        let state = QueryState::new(PathBuf::new());
        let hold = reserve_connection(&state, "db").expect("占位");
        assert!(export_holds(&state, "db"));
        assert_eq!(state.retained_run_count(), 0, "只占位，不建运行记录");
        let refused = reserve_run(&state, snapshot("next", "running"), Arc::new(AtomicBool::new(false))).err().expect("导出期间不能发起查询");
        assert!(refused.contains("全量导出"), "{refused}");
        assert!(reserve_connection(&state, "db").is_err(), "同一条连接不重复占位");
        assert!(reserve_connection(&state, "other").is_ok(), "别的连接不受影响");

        drop(hold);
        assert!(!export_holds(&state, "db"));
        assert!(reserve_run(&state, snapshot("next", "running"), Arc::new(AtomicBool::new(false))).is_ok());
    }

    /// 这条连接上有执行中的查询时不排队等租约：直接拒绝全量导出。
    #[test]
    fn export_hold_refuses_while_a_query_is_running() {
        let state = QueryState::new(PathBuf::new());
        let _reservation = reserve_run(&state, snapshot("active", "running"), Arc::new(AtomicBool::new(false))).unwrap();
        let refused = reserve_connection(&state, "db").err().expect("执行中的查询期间不能开始全量导出");
        assert!(refused.contains("正在执行的查询"), "{refused}");
        assert!(!export_holds(&state, "db"));
    }

    struct GatedDriver {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl exec::StatementDriver for GatedDriver {
        async fn run(&self, sql: &str, _limit: usize, _cancel: &Arc<AtomicBool>) -> exec::DriverReport {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                self.started.notify_one();
                self.release.notified().await;
            }
            let value = StatementValue { columns: vec!["n".into()], column_types: vec!["integer".into()], rows: vec![vec![Some(call.to_string())]], truncated: false, affected: None };
            exec::DriverReport::unchanged(sql, Ok(value))
        }
    }

    /// 每条语句实际开始时发布 running，后续语句保持 pending；已完成语句记录终态。
    #[tokio::test]
    async fn statement_start_publishes_running_and_keeps_later_statements_pending() {
        let state = QueryState::new(PathBuf::new());
        let mut run = snapshot("progress", "running");
        let mut second = run.statements[0].clone();
        run.statements[0].status = StatementState::Pending.as_str().to_owned();
        run.statements[0].rows.clear();
        second.sql = "SELECT 2".to_owned();
        second.status = StatementState::Pending.as_str().to_owned();
        second.rows.clear();
        run.statements.push(second);
        let reservation = reserve_run(&state, run, Arc::new(AtomicBool::new(false))).unwrap();
        let slot = Arc::clone(&reservation.slot);
        let driver = GatedDriver { started: tokio::sync::Notify::new(), release: tokio::sync::Notify::new(), calls: std::sync::atomic::AtomicUsize::new(0) };
        let parts = split_sql("sqlite", "SELECT 1; SELECT 2;").pieces;
        let flag = Arc::new(AtomicBool::new(false));
        let status_driver = StatusDriver { inner: &driver, slot: &slot };
        let mut observer = ProgressObserver { slot: &slot };
        let batch = exec::run_batch_observed(&parts, 10, &flag, false, &status_driver, None, Some(&mut observer));
        let inspect = async {
            driver.started.notified().await;
            {
                let snap = slot.snapshot.lock().unwrap();
                assert_eq!(snap.statements[0].state(), StatementState::Running);
                assert_eq!(snap.statements[1].state(), StatementState::Pending, "后续语句必须保持 pending 等待");
            }
            driver.release.notify_one();
        };
        let (report, _) = tokio::join!(batch, inspect);
        assert_eq!(report.status, "done");
        let snap = slot.snapshot.lock().unwrap();
        assert_eq!(snap.statements[0].state(), StatementState::Ok);
        assert_eq!(snap.statements[1].state(), StatementState::Ok);
        assert!(snap.statements.iter().all(|statement| statement.state().is_terminal()));
    }

    #[test]
    fn unknown_wire_states_never_map_to_success() {
        for wire in ["", "weird", "unknown"] {
            let state = StatementState::from_wire(wire);
            assert!(!state.is_success(), "{wire}");
            assert!(state.is_unknown() || state == StatementState::Unrecognized, "{wire}");
        }
        assert!(!StatementState::from_wire("failed").is_success());
        for wire in ["", "weird", "unknown"] {
            let state = BatchState::from_wire(wire);
            assert!(!state.is_success(), "{wire}");
        }
        assert!(BatchState::from_wire("ok").is_success());
        assert!(BatchState::from_wire("done").is_success());
        assert!(!BatchState::from_wire("failed").is_success());
    }
}