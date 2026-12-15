//! 在已经打开的会话上查询、逐条提交和流式导出。不新开数据库连接。

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::adapters::grid::ExportSink;
use crate::connections::CatalogSession;
use crate::error_info::ErrorInfo;
use crate::i18n::{fill, interface_locale, text, Locale};

use super::sql;
use super::store::{Applied, Cell, Column, CommitReport, Engine, Failed, Filter, Sort, TableSchema, COMMIT_RULE};

const MAX_PAGE: u64 = 10_000;

pub struct LiveRow {
    pub id: String,
    pub cells: BTreeMap<String, Cell>,
    pub located: bool,
    pub locator: Vec<(String, Cell)>,
}

pub struct LivePage {
    pub rows: Vec<LiveRow>,
    pub truncated: bool,
    pub sql: String,
}

pub enum MutationKind {
    Update,
    Insert,
    Delete,
}

pub struct Mutation {
    pub id: String,
    pub kind: MutationKind,
    pub sets: Vec<(String, Cell)>,
    pub locator: Vec<(String, Cell)>,
    pub values: Vec<(String, Cell)>,
    /// 与 sets 对齐。真表示该值来自已经完成的主键另读。
    pub resolved: Vec<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ExportMode {
    TableLoaded,
    TableFull,
    Query,
}

pub struct ExportSpec {
    pub id: String,
    pub mode: ExportMode,
    pub database: String,
    pub schema: String,
    pub table: String,
    pub engine_hint: String,
    pub filters: Vec<Filter>,
    pub sort: Option<Sort>,
    /// 整表关键字（R3）。table 模式的全量导出与网格读到同一组行，口径一致。
    pub search: Option<String>,
    /// 已应用的直接 SQL 筛选表达式（R13）；与结构化条件互斥，和关键词一起进同一个 WHERE。
    pub filter_expression: Option<String>,
    pub limit: u64,
    pub truncated: bool,
    pub statement: String,
    pub acknowledged: bool,
    pub path: String,
    pub delimiter: String,
    pub null_token: String,
    pub bom: bool,
    pub header: bool,
    pub format: String,
    pub fail_after_rows: Option<u64>,
    pub cancel_after_rows: Option<u64>,
}

pub struct ExportOutcome {
    pub status: &'static str,
    pub success: bool,
    pub written_rows: u64,
    pub path: Option<String>,
    pub residual_path: Option<String>,
    pub message: String,
    pub partial: bool,
    /// 这次实际发给服务器的语句（查询来源的全量导出）：用户原文，不含自动追加的读取上限。
    /// 表数据导出与没有发出语句的结局为 None。装箱是为了不把 `ExportOutcome` 撑过
    /// `Result<_, ExportOutcome>` 的大小上限。
    pub sent_sql: Option<Box<str>>,
}

pub async fn describe(session: &CatalogSession, database: &str, schema: &str, table: &str, engine_hint: &str) -> Result<TableSchema, String> {
    if table.is_empty() {
        return Err("没有表名".to_owned());
    }
    session.grid_describe(database, schema, table, engine_hint).await
}

#[allow(clippy::too_many_arguments, dead_code)]
pub async fn query_page(
    session: &CatalogSession,
    database: &str,
    schema_name: &str,
    table: &str,
    engine_hint: &str,
    filters: &[Filter],
    sort: Option<&Sort>,
    offset: u64,
    limit: u64,
) -> Result<LivePage, String> {
    query_page_search(session, database, schema_name, table, engine_hint, filters, sort, None, offset, limit).await
}

/// query_page 的整表关键字形态（R3）：搜索子句与筛选在 WHERE 里 AND 组合。
#[allow(clippy::too_many_arguments)]
pub async fn query_page_search(
    session: &CatalogSession,
    database: &str,
    schema_name: &str,
    table: &str,
    engine_hint: &str,
    filters: &[Filter],
    sort: Option<&Sort>,
    search: Option<&str>,
    offset: u64,
    limit: u64,
) -> Result<LivePage, String> {
    query_page_search_preview(session, database, schema_name, table, engine_hint, filters, sort, search, None, offset, limit, 1024).await
}

/// 与 query_page_search 相同，但大字段预览的上限来自设置 preview_kb。
/// expression 是已应用的直接 SQL 条件（R13），与结构化条件、关键词处在同一份 WHERE 里。
#[allow(clippy::too_many_arguments)]
pub async fn query_page_search_preview(
    session: &CatalogSession,
    database: &str,
    schema_name: &str,
    table: &str,
    engine_hint: &str,
    filters: &[Filter],
    sort: Option<&Sort>,
    search: Option<&str>,
    expression: Option<&str>,
    offset: u64,
    limit: u64,
    preview_bytes: usize,
) -> Result<LivePage, String> {
    let schema = describe(session, database, schema_name, table, engine_hint).await?;
    query_page_with_schema(session, &schema, filters, sort, search, expression, offset, limit, preview_bytes).await
}

/// 分页读取的本地计划：SQL 与列数都在这里定好；执行阶段只做数据库调用。
/// 编译失败（未知列、非法筛选）从未发往数据库，调用方不能把它当成数据库错误改变事务状态。
#[derive(Debug)]
pub struct PagePlan {
    /// 展示用的 SQL（含截断提示）。
    pub sql: String,
    /// 实际执行的 SQL；`None` 表示 limit 为 0，不需要读取。
    pub executed: Option<String>,
    pub width: usize,
    pub limit: u64,
    pub offset: u64,
}

#[allow(clippy::too_many_arguments)]
pub fn plan_page(
    schema: &TableSchema,
    filters: &[Filter],
    sort: Option<&Sort>,
    search: Option<&str>,
    expression: Option<&str>,
    offset: u64,
    limit: u64,
    preview_bytes: usize,
) -> Result<PagePlan, String> {
    let limit = limit.min(MAX_PAGE);
    if let Some(sort) = sort {
        if !schema.columns.iter().any(|column| column.name == sort.column) {
            return Err(format!("未知排序列 {}", sort.column));
        }
    }
    let display = page_sql(schema, filters, search, expression, sort, limit, offset, preview_bytes)?;
    let executed = if limit == 0 {
        None
    } else {
        Some(page_sql(schema, filters, search, expression, sort, limit.saturating_add(1), offset, preview_bytes)?)
    };
    Ok(PagePlan { sql: display, executed, width: schema.columns.len(), limit, offset })
}

/// 执行一份已经编译好的分页计划。这里的失败来自数据库。
pub async fn run_page(session: &CatalogSession, schema: &TableSchema, plan: PagePlan) -> Result<LivePage, String> {
    let Some(executed) = plan.executed else {
        return Ok(LivePage { rows: Vec::new(), truncated: false, sql: plan.sql });
    };
    let mut fetched = fetch_cells(session, &executed, plan.width).await?;
    let truncated = fetched.len() as u64 > plan.limit;
    if truncated {
        fetched.truncate(plan.limit as usize);
    }
    let rows = fetched
        .into_iter()
        .enumerate()
        .map(|(index, cells)| live_row(schema, cells, plan.offset, index))
        .collect();
    Ok(LivePage { rows, truncated, sql: plan.sql })
}

#[allow(clippy::too_many_arguments)]
pub async fn query_page_with_schema(
    session: &CatalogSession, schema: &TableSchema, filters: &[Filter], sort: Option<&Sort>,
    search: Option<&str>, expression: Option<&str>, offset: u64, limit: u64, preview_bytes: usize,
) -> Result<LivePage, String> {
    let plan = plan_page(schema, filters, sort, search, expression, offset, limit, preview_bytes)?;
    run_page(session, schema, plan).await
}

#[allow(dead_code)]
pub async fn count_rows(
    session: &CatalogSession,
    database: &str,
    schema_name: &str,
    table: &str,
    engine_hint: &str,
    filters: &[Filter],
) -> Result<i64, String> {
    count_rows_search(session, database, schema_name, table, engine_hint, filters, None, None).await
}

/// count_rows_search 的本地编译部分：失败从未发往数据库。
pub fn plan_count(schema: &TableSchema, filters: &[Filter], search: Option<&str>, expression: Option<&str>) -> Result<String, String> {
    count_sql(schema, filters, search, expression)
}

/// 执行一条已经编译好的计数语句。这里的失败来自数据库。
pub async fn run_count(session: &CatalogSession, sql: &str) -> Result<i64, String> {
    fetch_count(session, sql).await
}

/// count_rows 的整表关键字形态（R3）：统计行数与分页读到同一组行。
/// expression 与分页使用同一份已应用条件（R13）。
#[allow(clippy::too_many_arguments)]
pub async fn count_rows_search(
    session: &CatalogSession,
    database: &str,
    schema_name: &str,
    table: &str,
    engine_hint: &str,
    filters: &[Filter],
    search: Option<&str>,
    expression: Option<&str>,
) -> Result<i64, String> {
    let schema = describe(session, database, schema_name, table, engine_hint).await?;
    let sql = plan_count(&schema, filters, search, expression)?;
    run_count(session, &sql).await
}

/// 不带预览上限的提交：调用方拿不到读出这些值时的上限时才用，写回判断回退到默认上限。
#[allow(dead_code)]
pub async fn commit(
    session: &CatalogSession,
    database: &str,
    schema_name: &str,
    table: &str,
    engine_hint: &str,
    changes: &[Mutation],
) -> Result<CommitReport, String> {
    commit_with_preview(session, database, schema_name, table, engine_hint, changes, sql::DEFAULT_PREVIEW_BYTES).await
}

/// 带预览上限的提交：这些值读出时用的上限决定什么算信封，写回前不再另找一个默认值。
pub async fn commit_with_preview(
    session: &CatalogSession,
    database: &str,
    schema_name: &str,
    table: &str,
    engine_hint: &str,
    changes: &[Mutation],
    preview_bytes: usize,
) -> Result<CommitReport, String> {
    let schema = describe(session, database, schema_name, table, engine_hint).await?;
    let mut applied = Vec::new();
    for (index, change) in changes.iter().enumerate() {
        let pending: Vec<String> = changes.iter().skip(index).map(|item| item.id.clone()).collect();
        if schema.kind != "table" {
            return Ok(fail(applied, change, String::new(), "只有数据表可以新增、修改或删除，视图不行", pending));
        }
        match change.kind {
            MutationKind::Update => {
                if let Some(message) = reject_sets(&schema, &change.sets, &change.resolved, preview_bytes) {
                    return Ok(fail(applied, change, String::new(), message, pending));
                }
                let sql = match located_sql(&schema, &change.locator, true) {
                    Ok(locator) => sql::update_sql(&schema, &change.sets, locator),
                    Err(message) => return Ok(fail(applied, change, String::new(), message, pending)),
                };
                if change.sets.is_empty() {
                    return Ok(fail(applied, change, sql, "没有要修改的列", pending));
                }
                if let Err(stage) = expect_one(session, &schema, &change.locator).await {
                    return Ok(fail_stage(applied, change, sql, stage, pending));
                }
                match execute_sql(session, &sql).await {
                    Ok(affected) if update_affected_ok(schema.engine, affected) => {
                        applied.push(Applied { id: change.id.clone(), sql, affected: Some(affected) });
                    }
                    Ok(affected) => {
                        let message = format!("影响 {affected} 行，已停止。已成功的语句不撤销。");
                        let error = crate::grid::unknown_write_failure_info(&sql);
                        return Ok(fail_with_info(applied, change, sql, message, pending, false, error));
                    }
                    Err(message) => return Ok(fail_database(applied, change, sql, message, pending)),
                }
            }
            MutationKind::Delete => {
                let sql = match located_sql(&schema, &change.locator, false) {
                    Ok(locator) => sql::delete_sql(&schema, locator),
                    Err(message) => return Ok(fail(applied, change, String::new(), message, pending)),
                };
                if let Err(stage) = expect_one(session, &schema, &change.locator).await {
                    return Ok(fail_stage(applied, change, sql, stage, pending));
                }
                match execute_sql(session, &sql).await {
                    Ok(1) => applied.push(Applied { id: change.id.clone(), sql, affected: Some(1) }),
                    Ok(affected) => {
                        let message = format!("影响 {affected} 行，已停止。已成功的语句不撤销。");
                        let error = crate::grid::unknown_write_failure_info(&sql);
                        return Ok(fail_with_info(applied, change, sql, message, pending, false, error));
                    }
                    Err(message) => return Ok(fail_database(applied, change, sql, message, pending)),
                }
            }
            MutationKind::Insert => {
                if let Some(message) = reject_sets(&schema, &change.values, &[], preview_bytes) {
                    return Ok(fail(applied, change, String::new(), message, pending));
                }
                let sql = sql::insert_sql(&schema, &change.values);
                match execute_sql(session, &sql).await {
                    Ok(0) => {
                        let error = crate::grid::no_effect_failure_info(&sql);
                        return Ok(fail_with_info(applied, change, sql, "新增没有写入行，已停止。已成功的语句不撤销。", pending, false, error));
                    }
                    Ok(affected) => applied.push(Applied { id: change.id.clone(), sql, affected: Some(affected) }),
                    Err(message) => return Ok(fail_database(applied, change, sql, message, pending)),
                }
            }
        }
    }
    Ok(CommitReport { applied, failed: None, pending_ids: Vec::new(), rolled_back: false, rule: COMMIT_RULE })
}

/// UPDATE 的影响行数是否算成功。调用前 expect_one 已确认定位条件恰好命中一行。
/// MySQL/MariaDB 默认（未开 CLIENT_FOUND_ROWS）报告的是“实际改变的行数”：写入与库中
/// 相等但写法不同的值（DECIMAL 12.50 写成 12.5、DATETIME(3) 省略 .000、整数写成 01）
/// 会得到 0，此时行已命中、只是值未变，按成功处理。其他引擎报告的是匹配行数，0 仍是失败。
fn update_affected_ok(engine: Engine, affected: u64) -> bool {
    match affected {
        1 => true,
        0 => crate::adapters::update_reports_changed_rows(engine),
        _ => false,
    }
}

fn fail(applied: Vec<Applied>, change: &Mutation, sql: String, message: impl Into<String>, pending: Vec<String>) -> CommitReport {
    let message = message.into();
    let error = crate::grid::local_failure_info(&sql);
    fail_with_info(applied, change, sql, message, pending, false, error)
}

/// 数据库/驱动拒绝的语句：事务效果要按真实结果登记，不能当成写入前的本地拒绝。
fn fail_database(applied: Vec<Applied>, change: &Mutation, sql: String, message: String, pending: Vec<String>) -> CommitReport {
    let error = crate::grid::database_failure_info(&sql, &message);
    fail_with_info(applied, change, sql, message, pending, true, error)
}

fn fail_stage(applied: Vec<Applied>, change: &Mutation, sql: String, stage: StageError, pending: Vec<String>) -> CommitReport {
    let error = stage.error.map(|error| *error).unwrap_or_else(|| crate::grid::local_failure_info(&sql));
    // 数据库失败发生在写入前定位计数语句上时，展示并诊断真正失败的那条只读语句。
    let sql = stage.sql.unwrap_or(sql);
    fail_with_info(applied, change, sql, stage.message, pending, stage.database_error, error)
}

fn fail_with_info(
    applied: Vec<Applied>,
    change: &Mutation,
    sql: String,
    message: impl Into<String>,
    pending: Vec<String>,
    database_error: bool,
    error: ErrorInfo,
) -> CommitReport {
    CommitReport {
        applied,
        failed: Some(Failed { id: change.id.clone(), sql, message: message.into(), database_error, error }),
        pending_ids: pending,
        rolled_back: false,
        rule: COMMIT_RULE,
    }
}

fn reject_sets(schema: &TableSchema, sets: &[(String, Cell)], resolved: &[bool], preview_bytes: usize) -> Option<String> {
    sets.iter().enumerate().find_map(|(index, (name, value))| {
        let column = schema.columns.iter().find(|column| column.name == *name)?;
        sql::reject_literal_with(column, value, resolved.get(index).copied().unwrap_or(false), preview_bytes)
    })
}

fn located_sql<'a>(schema: &'a TableSchema, locator: &'a [(String, Cell)], update: bool) -> Result<&'a [(String, Cell)], String> {
    let verb = if update { "修改" } else { "删除" };
    if schema.key.is_empty() {
        return Err(format!("这张表没有主键，无法唯一确定这一行，不能{verb}"));
    }
    if locator.len() != schema.key.len() || locator.iter().zip(&schema.key).any(|(item, key)| item.0 != *key) {
        return Err(format!("主键值不完整，无法唯一确定这一行，不能{verb}"));
    }
    if locator.iter().any(|(_, value)| matches!(value, Cell::Null)) {
        return Err(format!("主键值里有空值，无法唯一确定这一行，不能{verb}"));
    }
    Ok(locator)
}

struct StageError {
    message: String,
    database_error: bool,
    /// 数据库错误在计数语句边界生成诊断；本地拒绝由调用方按实际写入语句补。
    error: Option<Box<ErrorInfo>>,
    sql: Option<String>,
}

/// 写入前确认定位仍只命中一行。数据库错误要按真实事务结果登记，
/// “找不到这一行”“命中多行”只是本地拒绝，不会改变事务状态。
async fn expect_one(session: &CatalogSession, schema: &TableSchema, locator: &[(String, Cell)]) -> Result<(), StageError> {
    let where_sql = locator
        .iter()
        .map(|(name, value)| {
            let column = schema.columns.iter().find(|column| column.name == *name);
            format!("{} = {}", sql::quote_ident(schema.engine, name), sql::sql_cell(schema.engine, column, value))
        })
        .collect::<Vec<_>>()
        .join(" AND ");
    let sql = format!("SELECT COUNT(*) FROM {} WHERE {where_sql}", sql::qualified_name(schema));
    let count = match fetch_count(session, &sql).await {
        Ok(count) => count,
        Err(message) => {
            let error = crate::grid::database_failure_info(&sql, &message);
            return Err(StageError { message, database_error: true, error: Some(Box::new(error)), sql: Some(sql) });
        }
    };
    if count == 1 {
        Ok(())
    } else if count == 0 {
        Err(StageError { message: "数据库里已找不到这一行，不能修改或删除".to_owned(), database_error: false, error: None, sql: None })
    } else {
        Err(StageError {
            message: format!("影响 {count} 行，已停止。已成功的语句不撤销。"),
            database_error: false,
            error: None,
            sql: None,
        })
    }
}

pub async fn run_export(session: &CatalogSession, spec: &ExportSpec) -> ExportOutcome {
    super::commands::clear_export_progress(&spec.id);
    let flag = begin_job(&spec.id);
    let outcome = if flag.load(Ordering::Relaxed) {
        cancelled(0)
    } else {
        export_body(session, spec, &flag).await
    };
    finish_job(&spec.id);
    super::commands::clear_export_progress(&spec.id);
    if outcome.success && outcome.status != "done" {
        return ExportOutcome { success: false, status: "failed", ..outcome };
    }
    outcome
}

pub fn request_cancel(id: &str) {
    let mut jobs = jobs().lock().expect("exports");
    if let Some(flag) = jobs.get(id) {
        flag.store(true, Ordering::Relaxed);
    } else {
        jobs.insert(id.to_owned(), std::sync::Arc::new(AtomicBool::new(true)));
    }
}

fn jobs() -> &'static Mutex<HashMap<String, std::sync::Arc<AtomicBool>>> {
    static JOBS: OnceLock<Mutex<HashMap<String, std::sync::Arc<AtomicBool>>>> = OnceLock::new();
    JOBS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn begin_job(id: &str) -> std::sync::Arc<AtomicBool> {
    let mut jobs = jobs().lock().expect("exports");
    if let Some(flag) = jobs.get(id) {
        return std::sync::Arc::clone(flag);
    }
    let flag = std::sync::Arc::new(AtomicBool::new(false));
    jobs.insert(id.to_owned(), std::sync::Arc::clone(&flag));
    flag
}

fn finish_job(id: &str) {
    jobs().lock().expect("exports").remove(id);
}

fn export_format(spec: &ExportSpec) -> Result<&'static str, ExportOutcome> {
    match spec.format.as_str() {
        "" | "csv" => Ok("csv"),
        "json" => Ok("json"),
        "markdown" => Ok("markdown"),
        "insert" => {
            if spec.table.trim().is_empty() {
                Err(blocked(text(interface_locale(), "export.live.insertNeedsTable")))
            } else {
                Ok("insert")
            }
        }
        "xlsx" => Ok("xlsx"),
        other => Err(blocked(fill(&text(interface_locale(), "export.live.unknownFormat"), &[("format", other)]))),
    }
}

async fn export_body(session: &CatalogSession, spec: &ExportSpec, flag: &AtomicBool) -> ExportOutcome {
    if let Err(outcome) = export_format(spec) {
        return outcome;
    }
    if session.is_scripted() {
        return failed_message(text(interface_locale(), "export.live.noChannel"));
    }
    match spec.mode {
        ExportMode::Query => {
            let statement = match sql::select_export_gate_for(&spec.engine_hint, &spec.statement) {
                Ok(statement) => statement,
                Err(reason) => return blocked(reason),
            };
            if !spec.acknowledged {
                return blocked(crate::i18n::text(crate::i18n::interface_locale(), "export.gate.unacknowledged"));
            }
            // INSERT 格式与「导出已读取的行」用同一个文件导出方言，两条通道写出的文件逐字节一致。
            let mut outcome = stream_statement(session, &statement, spec, flag, false, None, crate::adapters::registry::FILE_EXPORT_DIALECT, &[]).await;
            // 面板在任务详情里显示实际发出的语句：用户原文，没有自动追加的读取上限。
            outcome.sent_sql = Some(statement.into_boxed_str());
            outcome
        }
        ExportMode::TableLoaded | ExportMode::TableFull => {
            let schema = match describe(session, &spec.database, &spec.schema, &spec.table, &spec.engine_hint).await {
                Ok(schema) => schema,
                Err(message) => return failed_message(message),
            };
            let partial = spec.mode == ExportMode::TableLoaded && spec.truncated;
            let sql = match if spec.mode == ExportMode::TableFull {
                page_sql_unlimited(&schema, &spec.filters, spec.search.as_deref(), spec.filter_expression.as_deref(), spec.sort.as_ref())
            } else {
                page_sql_full(&schema, &spec.filters, spec.search.as_deref(), spec.filter_expression.as_deref(), spec.sort.as_ref(), spec.limit)
            } {
                Ok(sql) => sql,
                Err(message) => return failed_message(message),
            };
            let columns: Vec<String> = schema.columns.iter().map(|column| column.name.clone()).collect();
            stream_statement(session, &sql, spec, flag, partial, Some(columns), schema.engine, &schema.columns).await
        }
    }
}

fn plain_columns(names: &[String], known: &[Column]) -> Vec<Column> {
    if !known.is_empty() {
        return known.to_vec();
    }
    names
        .iter()
        .map(|name| Column {
            name: name.clone(),
            // 与「导出已读取的行」同一份列类型：INSERT 的字面量按文本写。
            type_name: "TEXT".to_owned(),
            nullable: true,
            primary: false,
            unique: false,
            auto: false,
            ..Column::default()
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn stream_statement(
    session: &CatalogSession,
    sql: &str,
    spec: &ExportSpec,
    flag: &AtomicBool,
    partial: bool,
    known_names: Option<Vec<String>>,
    engine: Engine,
    columns: &[Column],
) -> ExportOutcome {
    let mut sink = FileSink { spec, flag, partial, engine, columns, csv: None, outcome: None };
    session.grid_export(sql, known_names, &mut sink).await;
    sink.outcome.unwrap_or_else(|| failed_message(text(interface_locale(), "export.live.incomplete")))
}

/// 导出文件一侧：读到列名才建文件写表头；之后每行先查取消/注入失败，再写。
struct FileSink<'a> {
    spec: &'a ExportSpec,
    flag: &'a AtomicBool,
    partial: bool,
    engine: Engine,
    columns: &'a [Column],
    csv: Option<CsvFile>,
    outcome: Option<ExportOutcome>,
}

impl FileSink<'_> {
    fn stop(&mut self, outcome: ExportOutcome) -> bool {
        self.outcome = Some(outcome);
        false
    }
}

impl ExportSink for FileSink<'_> {
    fn start(&mut self, names: &[String]) -> bool {
        let typed = plain_columns(names, self.columns);
        let mut csv = match CsvFile::create(&self.spec.path, self.partial, self.spec, &typed, self.engine) {
            Ok(csv) => csv,
            Err(outcome) => return self.stop(outcome),
        };
        csv.set_names(names);
        if let Some(outcome) = csv.control(self.flag, self.spec) {
            return self.stop(outcome);
        }
        // xlsx 的表头由流式写入器在第一行写出，之后每收到一行就写一行。
        if let Some(outcome) = csv.start_xlsx(names) {
            return self.stop(outcome);
        }
        if self.spec.header {
            if let Some(outcome) = csv.write_header(names) {
                return self.stop(outcome);
            }
        }
        self.csv = Some(csv);
        true
    }

    fn proceed(&mut self) -> bool {
        let Some(csv) = self.csv.as_mut() else { return false };
        match csv.control(self.flag, self.spec) {
            Some(outcome) => self.stop(outcome),
            None => true,
        }
    }

    fn row(&mut self, cells: &[Cell]) -> bool {
        let Some(csv) = self.csv.as_mut() else { return false };
        match csv.write_cells(cells) {
            Some(outcome) => self.stop(outcome),
            None => {
                // 每写完一行就把已写行数写回任务状态，面板据此显示进度。
                super::commands::note_export_progress(&self.spec.id, csv.written);
                true
            }
        }
    }

    fn fail(&mut self, message: &str) {
        let outcome = match self.csv.as_mut() {
            Some(csv) => csv.fail(message),
            None => failed_message(message.to_owned()),
        };
        self.outcome = Some(outcome);
    }

    fn finish(&mut self) {
        if let Some(csv) = self.csv.take() {
            self.outcome = Some(csv.finish());
        }
    }
}

struct CsvFile {
    file: Option<File>,
    partial_path: PathBuf,
    final_path: PathBuf,
    delimiter: String,
    null_token: String,
    bom: bool,
    format: String,
    names: Vec<String>,
    columns: Vec<Column>,
    engine: Engine,
    schema_name: String,
    table_name: String,
    marked_partial: bool,
    started: bool,
    written: u64,
    /// xlsx 的流式写入器：每收到一行就写进常量内存工作表，结束时才落盘。
    xlsx: Option<crate::export::XlsxStream>,
}

impl CsvFile {
    fn create(path: &str, partial: bool, spec: &ExportSpec, columns: &[Column], engine: Engine) -> Result<Self, ExportOutcome> {
        let final_path = output_path(path, partial);
        if let Some(parent) = final_path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                return Err(failed_message(fill(&text(interface_locale(), "export.live.parentMissing"), &[("path", &parent.display().to_string())])));
            }
        }
        let partial_path = PathBuf::from(format!("{}.partial", final_path.display()));
        let file = match File::create(&partial_path) {
            Ok(file) => file,
            Err(err) => return Err(failed_message(fill(&text(interface_locale(), "export.live.pathNotWritable"), &[("error", &err.to_string())]))),
        };
        // xlsx 不用这个文本句柄：先建一次确认路径可写，随后交给流式写入器落盘。
        let file = if spec.format == "xlsx" {
            drop(file);
            None
        } else {
            Some(file)
        };
        Ok(Self {
            file,
            partial_path,
            final_path,
            delimiter: if spec.delimiter.is_empty() { ",".to_owned() } else { spec.delimiter.clone() },
            null_token: spec.null_token.clone(),
            bom: spec.bom,
            format: if spec.format.is_empty() { "csv".to_owned() } else { spec.format.clone() },
            names: Vec::new(),
            columns: columns.to_vec(),
            engine,
            schema_name: spec.schema.clone(),
            table_name: spec.table.clone(),
            marked_partial: partial,
            started: false,
            written: 0,
            xlsx: None,
        })
    }

    fn set_names(&mut self, names: &[String]) {
        self.names = names.to_vec();
    }

    /// xlsx 之外的格式什么都不做；xlsx 在这里建常量内存工作表并写表头。
    fn start_xlsx(&mut self, names: &[String]) -> Option<ExportOutcome> {
        if self.format != "xlsx" {
            return None;
        }
        match crate::export::XlsxStream::new(names) {
            Ok(stream) => {
                self.xlsx = Some(stream);
                None
            }
            Err(message) => Some(self.fail(&message)),
        }
    }

    fn write_header(&mut self, names: &[String]) -> Option<ExportOutcome> {
        self.names = names.to_vec();
        if self.format == "markdown" {
            let rule = format!("| {} |", vec!["---"; names.len()].join(" | "));
            if let Err(err) = self.write_line(&markdown_row(names.iter().map(|name| Some(name.as_str())), &self.null_token)).and_then(|()| self.write_line(&rule)) {
                return Some(self.fail(&crate::error_text::chain(&err)));
            }
            return None;
        }
        if self.format != "csv" {
            return None;
        }
        let fields = names.iter().map(|name| encode_field(Some(name), &self.null_token)).collect::<Vec<_>>();
        self.write_line(&fields.join(&self.delimiter)).err().map(|err| self.fail(&crate::error_text::chain(&err)))
    }

    fn write_cells(&mut self, cells: &[Cell]) -> Option<ExportOutcome> {
        if self.format == "xlsx" {
            let row = cells.iter().map(xlsx_value).collect::<Vec<_>>();
            if let Some(stream) = self.xlsx.as_mut() {
                if let Err(message) = stream.write_row(&row) {
                    return Some(self.fail(&message));
                }
            }
            self.written += 1;
            return None;
        }
        if self.format == "json" {
            return self.write_json(cells);
        }
        if self.format == "insert" {
            return self.write_insert(cells);
        }
        if self.format == "markdown" {
            return self.write_markdown(cells);
        }
        let fields = (0..self.names.len())
            .map(|index| match cells.get(index) {
                Some(Cell::Text(text)) => encode_field(Some(text), &self.null_token),
                _ => encode_field(None, &self.null_token),
            })
            .collect::<Vec<_>>();
        if let Err(err) = self.write_line(&fields.join(&self.delimiter)) {
            return Some(self.fail(&crate::error_text::chain(&err)));
        }
        self.written += 1;
        None
    }

    fn write_markdown(&mut self, cells: &[Cell]) -> Option<ExportOutcome> {
        let row = markdown_row(
            (0..self.names.len()).map(|index| match cells.get(index) {
                Some(Cell::Text(text)) => Some(text.as_str()),
                _ => None,
            }),
            &self.null_token,
        );
        if let Err(err) = self.write_line(&row) {
            return Some(self.fail(&crate::error_text::chain(&err)));
        }
        self.written += 1;
        None
    }

    fn write_json(&mut self, cells: &[Cell]) -> Option<ExportOutcome> {
        let object = json_object(&self.names, cells);
        let text = if self.written == 0 { format!("[{object}") } else { format!(",{object}") };
        if let Err(err) = self.write_chunk(&text) {
            return Some(self.fail(&crate::error_text::chain(&err)));
        }
        self.written += 1;
        None
    }

    fn write_insert(&mut self, cells: &[Cell]) -> Option<ExportOutcome> {
        let line = insert_line(self.engine, &self.schema_name, &self.table_name, &self.columns, &self.names, cells);
        let text = if self.written == 0 { line } else { format!("\r\n{line}") };
        if let Err(err) = self.write_chunk(&text) {
            return Some(self.fail(&crate::error_text::chain(&err)));
        }
        self.written += 1;
        None
    }

    fn control(&mut self, flag: &AtomicBool, spec: &ExportSpec) -> Option<ExportOutcome> {
        if flag.load(Ordering::Relaxed) || spec.cancel_after_rows == Some(self.written) {
            return Some(self.cancel());
        }
        if spec.fail_after_rows == Some(self.written) {
            return Some(self.fail(&text(interface_locale(), "export.live.writeFailed")));
        }
        None
    }

    fn write_chunk(&mut self, text: &str) -> io::Result<()> {
        let file = self.file.as_mut().ok_or_else(|| io::Error::other(crate::i18n::text(interface_locale(), "export.live.fileClosed")))?;
        if !self.started {
            if self.format == "csv" && self.bom {
                file.write_all("\u{feff}".as_bytes())?;
            }
            self.started = true;
        }
        file.write_all(text.as_bytes())?;
        Ok(())
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        if self.started {
            self.write_chunk("\r\n")?;
        }
        self.write_chunk(line)
    }

    fn finish(mut self) -> ExportOutcome {
        if self.format == "json" {
            let tail = if self.written == 0 { "[]" } else { "]" };
            if let Err(err) = self.write_chunk(tail) {
                return residual(self.written, &self.partial_path, &crate::error_text::chain(&err));
            }
        }
        if self.format == "xlsx" {
            if let Err(err) = self.save_xlsx() {
                return residual(self.written, &self.partial_path, &crate::error_text::chain(&err));
            }
        }
        let flush = self.file.as_mut().map(|file| file.flush()).transpose();
        self.file.take();
        if let Err(err) = flush {
            return residual(self.written, &self.partial_path, &crate::error_text::chain(&err));
        }
        if self.final_path.exists() && fs::remove_file(&self.final_path).is_err() {
            return residual(self.written, &self.partial_path, &text(interface_locale(), "export.live.replaceFailed"));
        }
        if let Err(err) = fs::rename(&self.partial_path, &self.final_path) {
            return residual(self.written, &self.partial_path, &crate::error_text::chain(&err));
        }
        let path = self.final_path.display().to_string();
        let locale = interface_locale();
        let written = self.written.to_string();
        let message = if self.marked_partial {
            fill(&text(locale, "export.live.donePartial"), &[("n", &written), ("path", &path)])
        } else {
            fill(&text(locale, "export.live.done"), &[("n", &written)])
        };
        ExportOutcome {
            status: "done",
            success: true,
            written_rows: self.written,
            path: Some(path),
            residual_path: None,
            message,
            partial: self.marked_partial,
            sent_sql: None,
        }
    }

    fn fail(&mut self, message: &str) -> ExportOutcome {
        if self.format == "xlsx" && self.written > 0 {
            if let Err(err) = self.save_xlsx() {
                let message = fill(&text(interface_locale(), "export.live.combined"), &[("message", message), ("error", &err.to_string())]);
                self.file.take();
                return residual(self.written, &self.partial_path, &message);
            }
        }
        self.file.take();
        residual(self.written, &self.partial_path, message)
    }

    /// 把已经写进常量内存工作表的行落盘到未完成的临时文件；文本句柄必须先关掉。
    fn save_xlsx(&mut self) -> io::Result<()> {
        let stream = self.xlsx.take().ok_or_else(|| io::Error::other(text(interface_locale(), "export.live.noWorksheet")))?;
        self.file.take();
        stream.save(&self.partial_path).map_err(io::Error::other)
    }

    fn cancel(&mut self) -> ExportOutcome {
        let written = self.written;
        self.file.take();
        if fs::remove_file(&self.partial_path).is_err() && self.partial_path.exists() {
            return residual(written, &self.partial_path, &text(interface_locale(), "export.live.cancelDeleteFailed"));
        }
        cancelled(written)
    }
}

fn xlsx_value(cell: &Cell) -> Option<String> {
    match cell {
        Cell::Null => None,
        Cell::Text(text) if text.is_empty() => None,
        Cell::Text(text) => Some(text.clone()),
    }
}

fn encode_field(value: Option<&str>, null_token: &str) -> String {
    match value {
        None => null_token.to_owned(),
        Some(text) => format!("\"{}\"", text.replace('"', "\"\"")),
    }
}

fn markdown_row<'a>(cells: impl Iterator<Item = Option<&'a str>>, null_token: &str) -> String {
    let fields = cells
        .map(|cell| match cell {
            None => null_token.to_owned(),
            Some(text) => text.replace('|', "\\|").replace(['\n', '\r'], " "),
        })
        .collect::<Vec<_>>();
    format!("| {} |", fields.join(" | "))
}

fn output_path(path: &str, partial: bool) -> PathBuf {
    if !partial || path.contains("（部分）") {
        return PathBuf::from(path);
    }
    for suffix in [".csv", ".CSV", ".json", ".JSON", ".sql", ".SQL", ".md", ".MD"] {
        if let Some(stripped) = path.strip_suffix(suffix) {
            return PathBuf::from(format!("{stripped}（部分）{}", suffix.to_ascii_lowercase()));
        }
    }
    PathBuf::from(format!("{path}（部分）"))
}

fn json_object(names: &[String], cells: &[Cell]) -> String {
    // 与「导出已读取的行」同一份规则：同名列取最后一列的值，键按首次出现的顺序；
    // 键和值都用 serde_json 转义，两条通道写出的文件逐字节一致。
    let mut fields: Vec<(usize, &str)> = Vec::new();
    let mut positions = std::collections::HashMap::<&str, usize>::new();
    for (index, name) in names.iter().enumerate() {
        match positions.get(name.as_str()) {
            Some(position) => fields[*position].0 = index,
            None => {
                positions.insert(name.as_str(), fields.len());
                fields.push((index, name.as_str()));
            }
        }
    }
    let body = fields
        .iter()
        .map(|(column, name)| {
            let value = match cells.get(*column) {
                Some(Cell::Text(text)) => serde_json::to_string(text).unwrap_or_else(|_| "null".to_owned()),
                _ => "null".to_owned(),
            };
            format!("{}:{value}", serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_owned()))
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("{{{body}}}")
}

/// 一行 Cell 写成一条带分号的 INSERT。全库导出（R7）的数据段复用同一套字面量规则（含二进制 hex）。
pub fn insert_line(engine: Engine, schema_name: &str, table: &str, columns: &[Column], names: &[String], cells: &[Cell]) -> String {
    let values = names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let cell = cells.get(index).cloned().unwrap_or(Cell::Null);
            (name.clone(), cell)
        })
        .collect::<Vec<_>>();
    let schema = TableSchema {
        engine,
        schema: schema_name.to_owned(),
        name: table.to_owned(),
        kind: "table",
        columns: columns.to_vec(),
        key: Vec::new(),
    };
    format!("{};", sql::insert_sql(&schema, &values))
}

fn cancelled(written: u64) -> ExportOutcome {
    ExportOutcome {
        status: "cancelled",
        success: false,
        written_rows: written,
        path: None,
        residual_path: None,
        message: fill(&text(interface_locale(), "export.live.cancelled"), &[("n", &written.to_string())]),
        partial: false,
        sent_sql: None,
    }
}

fn blocked(message: impl Into<String>) -> ExportOutcome {
    ExportOutcome {
        status: "blocked",
        success: false,
        written_rows: 0,
        path: None,
        residual_path: None,
        message: message.into(),
        partial: false,
        sent_sql: None,
    }
}

fn failed_message(message: impl Into<String>) -> ExportOutcome {
    let message = message.into();
    let locale = interface_locale();
    // 已经带「没有生成完整结果」的说明（两种语言都认）不再重复追加。
    let already = message.contains(&text(Locale::ZhCn, "export.live.noCompleteResultPhrase")) || message.contains(&text(Locale::En, "export.live.noCompleteResultPhrase"));
    let message = if already { message } else { format!("{message}{}", text(locale, "export.live.noCompleteResult")) };
    ExportOutcome { status: "failed", success: false, written_rows: 0, path: None, residual_path: None, message, partial: false, sent_sql: None }
}

fn residual(written: u64, path: &Path, message: &str) -> ExportOutcome {
    ExportOutcome {
        status: "failed",
        success: false,
        written_rows: written,
        path: None,
        residual_path: Some(path.display().to_string()),
        message: fill(
            &text(interface_locale(), "export.live.residual"),
            &[("message", message), ("n", &written.to_string()), ("path", &path.display().to_string())],
        ),
        partial: false,
        sent_sql: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn page_sql(schema: &TableSchema, filters: &[Filter], search: Option<&str>, expression: Option<&str>, sort: Option<&Sort>, limit: u64, offset: u64, preview_bytes: usize) -> Result<String, String> {
    let (body, ordered) = page_body(schema, filters, search, expression, sort, false, preview_bytes)?;
    let tail = sql::page_tail(schema.engine, limit, offset, ordered);
    Ok(format!("{body}{tail}"))
}

#[allow(clippy::too_many_arguments)]
fn page_sql_full(schema: &TableSchema, filters: &[Filter], search: Option<&str>, expression: Option<&str>, sort: Option<&Sort>, limit: u64) -> Result<String, String> {
    let (body, ordered) = page_body(schema, filters, search, expression, sort, true, 1024)?;
    let tail = sql::page_tail(schema.engine, limit, 0, ordered);
    Ok(format!("{body}{tail}"))
}

fn page_sql_unlimited(schema: &TableSchema, filters: &[Filter], search: Option<&str>, expression: Option<&str>, sort: Option<&Sort>) -> Result<String, String> {
    page_body(schema, filters, search, expression, sort, true, 1024).map(|(sql, _)| sql)
}

#[allow(clippy::too_many_arguments)]
fn page_body(schema: &TableSchema, filters: &[Filter], search: Option<&str>, expression: Option<&str>, sort: Option<&Sort>, full: bool, preview_bytes: usize) -> Result<(String, bool), String> {
    let list = sql::select_list_preview(schema, full || sql::reads_full_values(schema, filters), preview_bytes);
    let where_sql = sql::compile_where_with_condition(schema, filters, search, expression)?;
    let clause = if where_sql.is_empty() { String::new() } else { format!(" WHERE {where_sql}") };
    let order = order_clause(schema, sort);
    let ordered = order.starts_with(" ORDER BY");
    Ok((format!("SELECT {list} FROM {}{clause}{}", sql::qualified_name(schema), order), ordered))
}

fn count_sql(schema: &TableSchema, filters: &[Filter], search: Option<&str>, expression: Option<&str>) -> Result<String, String> {
    let where_sql = sql::compile_where_with_condition(schema, filters, search, expression)?;
    let clause = if where_sql.is_empty() { String::new() } else { format!(" WHERE {where_sql}") };
    let count = crate::adapters::query::sql_syntax(schema.engine).count_expression();
    Ok(format!("SELECT {count} FROM {}{clause}", sql::qualified_name(schema)))
}

/// 排序列一律带上表名限定。选择列表里的列都被转成文本（PostgreSQL 的 `"id"::text`
/// 输出列名仍叫 id），而 ORDER BY 里的裸名字优先匹配输出列：不限定就会按文本排，
/// 整数主键成了 1、10、100、1000……；限定后指向表里的原始列，按真实类型排序。
fn order_column(schema: &TableSchema, column: &str) -> String {
    format!("{}.{}", sql::qualified_name(schema), sql::quote_ident(schema.engine, column))
}

fn order_clause(schema: &TableSchema, sort: Option<&Sort>) -> String {
    if let Some(sort) = sort {
        return format!(" ORDER BY {} {}", order_column(schema, &sort.column), if sort.descending { "DESC" } else { "ASC" });
    }
    if !schema.key.is_empty() {
        let columns = schema
            .key
            .iter()
            .map(|name| format!("{} ASC", order_column(schema, name)))
            .collect::<Vec<_>>()
            .join(", ");
        return format!(" ORDER BY {columns}");
    }
    if let Some(order) = crate::adapters::query::sql_syntax(schema.engine).implicit_order(schema.kind) {
        return format!(" ORDER BY {order}");
    }
    String::new()
}

fn live_row(schema: &TableSchema, cells: Vec<Cell>, offset: u64, index: usize) -> LiveRow {
    let mut map = BTreeMap::new();
    for (column, cell) in schema.columns.iter().zip(cells) {
        map.insert(column.name.clone(), cell);
    }
    let located = schema.kind == "table"
        && !schema.key.is_empty()
        && schema.key.iter().all(|name| matches!(map.get(name), Some(Cell::Text(_))));
    let locator = if located {
        schema
            .key
            .iter()
            .map(|name| (name.clone(), map.get(name).cloned().unwrap_or(Cell::Null)))
            .collect()
    } else {
        Vec::new()
    };
    let id = if located {
        let key = schema
            .key
            .iter()
            .map(|name| match map.get(name) {
                Some(Cell::Text(text)) => text.as_str(),
                _ => "",
            })
            .collect::<Vec<_>>()
            .join("\u{1f}");
        format!("k:{key}")
    } else {
        format!("o:{offset}:{index}")
    };
    LiveRow { id, cells: map, located, locator }
}

/// 按列数把一页行读成 Cell 矩阵。全库导出（R7）的流式分页读走这里，与网格同一套单元转换。
pub async fn fetch_cells(session: &CatalogSession, sql: &str, width: usize) -> Result<Vec<Vec<Cell>>, String> {
    session.grid_fetch_cells(sql, width).await
}

/// 单格完整原值读取：查看、复制、编辑、导出和 WHERE 需要完整值时共用这一次定位读取。
/// 只按唯一键定位一行；命中不到或不止一行都不猜值，也不把预览信封当原值返回。
pub async fn read_full_cell(session: &CatalogSession, schema: &TableSchema, locator: &[(String, Cell)], column: &str) -> Result<Cell, String> {
    if schema.key.is_empty() {
        return Err("这张表没有唯一键，无法定位到某一行读取完整值".to_owned());
    }
    if locator.len() != schema.key.len() || locator.iter().zip(&schema.key).any(|(item, key)| item.0 != *key) {
        return Err("定位值不完整，没有读取完整值".to_owned());
    }
    if locator.iter().any(|(_, value)| matches!(value, Cell::Null)) {
        return Err("定位值里有空值，无法唯一确定这一行".to_owned());
    }
    let index = schema
        .columns
        .iter()
        .position(|item| item.name == column)
        .ok_or_else(|| format!("列 {column} 不在当前表结构里"))?;
    // 完整投影：同一行其它列也一起读回，避免下一个格子再定位一次。
    let list = sql::select_list_preview(schema, true, 1024);
    let statement = format!(
        "SELECT {list} FROM {} WHERE {}{}",
        sql::qualified_name(schema),
        sql::locator_sql(schema, locator),
        sql::page_tail(schema.engine, 1, 0, false)
    );
    let mut rows = fetch_cells(session, &statement, schema.columns.len()).await?;
    match rows.len() {
        1 => Ok(rows.remove(0).into_iter().nth(index).unwrap_or(Cell::Null)),
        0 => Err("数据库里已经找不到这一行".to_owned()),
        count => Err(format!("定位命中 {count} 行，没有读取完整值")),
    }
}

async fn fetch_count(session: &CatalogSession, sql: &str) -> Result<i64, String> {
    session.grid_fetch_count(sql).await
}

async fn execute_sql(session: &CatalogSession, sql: &str) -> Result<u64, String> {
    session.grid_execute(sql).await
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
}

/// 把目录行收成表级外键。空名、空列和缺引用目标的行跳过；同名约束按行序合并成复合键。
pub(crate) fn assemble_foreign_keys(rows: &[Vec<Cell>]) -> Vec<ForeignKey> {
    let mut list = Vec::new();
    for row in rows {
        let cell = |index: usize| match row.get(index) {
            Some(Cell::Text(text)) => text.clone(),
            _ => String::new(),
        };
        let name = cell(0);
        let column = cell(1);
        if name.is_empty() || column.is_empty() {
            continue;
        }
        let ref_schema = cell(2);
        let ref_table = cell(3);
        let ref_column = cell(4);
        if ref_table.is_empty() || ref_column.is_empty() {
            continue;
        }
        push_foreign_key(&mut list, &name, &column, &ref_schema, &ref_table, &ref_column);
    }
    list
}

pub(crate) fn push_foreign_key(list: &mut Vec<ForeignKey>, name: &str, column: &str, ref_schema: &str, ref_table: &str, ref_column: &str) {
    if let Some(existing) = list.iter_mut().find(|item| item.name == name) {
        existing.columns.push(column.to_owned());
        existing.ref_columns.push(ref_column.to_owned());
        return;
    }
    list.push(ForeignKey {
        name: name.to_owned(),
        columns: vec![column.to_owned()],
        ref_schema: ref_schema.to_owned(),
        ref_table: ref_table.to_owned(),
        ref_columns: vec![ref_column.to_owned()],
    });
}

/// 表级出向外键；只读，失败不影响表结构本身的读取。
pub async fn foreign_keys(session: &CatalogSession, database: &str, schema_name: &str, table: &str, _engine_hint: &str) -> Result<Vec<ForeignKey>, String> {
    if table.is_empty() {
        return Ok(Vec::new());
    }
    session.grid_foreign_keys(database, schema_name, table).await
}

#[cfg(test)]
mod order_tests {
    use super::*;
    use crate::grid::store::{Column, Sort, TableSchema};

    fn schema(engine: Engine, schema: &str) -> TableSchema {
        let col = |name: &str, type_name: &str| Column { name: name.to_owned(), type_name: type_name.to_owned(), nullable: false, primary: name == "id", unique: false, auto: false, ..Column::default() };
        TableSchema {
            engine,
            schema: schema.to_owned(),
            name: "customers".to_owned(),
            kind: "table",
            columns: vec![col("id", "integer"), col("amount", "numeric")],
            key: vec!["id".to_owned()],
        }
    }

    #[test]
    fn mysql_update_that_leaves_value_unchanged_is_not_a_failure() {
        // MySQL 未开 CLIENT_FOUND_ROWS：DECIMAL 12.50 写成 12.5 命中 1 行但报告 0 行改变。
        assert!(update_affected_ok(Engine::Mysql, 0));
        assert!(update_affected_ok(Engine::Mariadb, 0));
        assert!(update_affected_ok(Engine::Mysql, 1));
        assert!(!update_affected_ok(Engine::Mysql, 2));
        // PostgreSQL / SQLite / SQL Server 报告匹配行数：0 表示没命中，仍要停止。
        assert!(!update_affected_ok(Engine::Postgres, 0));
        assert!(!update_affected_ok(Engine::Sqlite, 0));
        assert!(!update_affected_ok(Engine::Sqlserver, 0));
        assert!(update_affected_ok(Engine::Postgres, 1));
    }

    #[test]
    fn order_by_targets_the_table_column_not_the_text_cast() {
        // PostgreSQL 的 `"id"::text` 输出列仍叫 id；ORDER BY "id" 会按文本排出 1、10、100……
        let pg = schema(Engine::Postgres, "shop");
        let default = page_sql(&pg, &[], None, None, None, 100, 0, 1024).unwrap();
        assert!(default.contains("id::text"), "{default}");
        assert!(default.contains(" ORDER BY shop.customers.id ASC LIMIT 100"), "{default}");
        let sorted = page_sql(&pg, &[], None, None, Some(&Sort { column: "amount".to_owned(), descending: true }), 100, 0, 1024).unwrap();
        assert!(sorted.contains(" ORDER BY shop.customers.amount DESC"), "{sorted}");
        let full = page_sql_full(&pg, &[], None, None, None, 10).unwrap();
        assert!(full.contains(" ORDER BY shop.customers.id ASC LIMIT 10"), "{full}");
        let mysql = page_sql(&schema(Engine::Mysql, "app"), &[], None, None, None, 5, 0, 1024).unwrap();
        assert!(mysql.contains(" ORDER BY app.customers.id ASC LIMIT 5"), "{mysql}");
        let mssql = page_sql(&schema(Engine::Sqlserver, "dbo"), &[], None, None, None, 5, 10, 1024).unwrap();
        assert!(mssql.contains(" ORDER BY dbo.customers.id ASC OFFSET 10 ROWS"), "{mssql}");
    }
}
