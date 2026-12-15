use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use crate::connections::commands::ConnectionsState;
use crate::error_info::ErrorInfo;

/// 流式导出已写入的行数，按导出任务 id 记。面板渲染时读它显示进度；
/// 任务结束（完成、失败或取消）后清掉，最终行数以任务结果为准。
fn export_progress() -> &'static Mutex<HashMap<String, u64>> {
    static PROGRESS: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    PROGRESS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 这个导出任务已经写进文件的行数；没有在跑或已经结束时为 None。
pub fn export_progress_rows(id: &str) -> Option<u64> {
    export_progress().lock().ok().and_then(|rows| rows.get(id).copied())
}

pub(crate) fn note_export_progress(id: &str, rows: u64) {
    if let Ok(mut progress) = export_progress().lock() {
        progress.insert(id.to_owned(), rows);
    }
}

pub(crate) fn clear_export_progress(id: &str) {
    if let Ok(mut progress) = export_progress().lock() {
        progress.remove(id);
    }
}

/// 全量导出的闸门：面板与导出通道共用同一份判定（单条语句 + 守卫判定为只读）。
pub fn query_export_gate(engine: &str, sql: &str) -> Result<String, String> {
    super::sql::select_export_gate_for(engine, sql)
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableRef {
    pub connection_id: String,
    pub database: String,
    pub schema: String,
    pub table: String,
    pub engine: String,
    /// 只有补全需要外键，默认关闭以免每次打开表都多查一次。
    #[serde(default)]
    pub include_foreign_keys: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FilterArg {
    pub column: String,
    pub op: String,
    pub value: Option<String>,
    #[serde(default)]
    pub second: Option<String>,
    #[serde(default)]
    pub values: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SortArg {
    pub column: String,
    pub direction: String,
}

fn default_preview_bytes() -> u64 {
    1024
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageRequest {
    #[serde(flatten)]
    pub table: TableRef,
    pub filters: Vec<FilterArg>,
    pub sort: Option<SortArg>,
    pub offset: u64,
    pub limit: u64,
    /// 大字段预览的截断上限（字节）；缺省 1024，来自设置 preview_kb。
    #[serde(default = "default_preview_bytes")]
    pub preview_bytes: u64,
    /// 整表关键字搜索（R3），与筛选 AND 组合；空表示没有搜索。
    #[serde(default)]
    pub search: Option<String>,
    /// 已应用的直接 SQL 筛选表达式（R13）；与结构化条件互斥，整段加括号后 AND 进 WHERE。
    #[serde(default)]
    pub filter_expression: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CountRequest {
    #[serde(flatten)]
    pub table: TableRef,
    pub filters: Vec<FilterArg>,
    /// 与 grid_page 相同的关键字，保证计数与分页读到同一组行。
    #[serde(default)]
    pub search: Option<String>,
    /// 与 grid_page 相同的直接表达式，保证统计总数与分页读到同一组行。
    #[serde(default)]
    pub filter_expression: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ValueArg {
    pub column: String,
    pub value: Option<String>,
    #[serde(default)]
    pub resolved: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeArg {
    pub id: String,
    pub kind: String,
    pub sets: Vec<ValueArg>,
    pub locator: Vec<ValueArg>,
    pub values: Vec<ValueArg>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitRequest {
    #[serde(flatten)]
    pub table: TableRef,
    pub changes: Vec<ChangeArg>,
    /// 这些值读出时的大字段预览上限；写回前的信封判断按它比较，而不是另找一个默认值。
    #[serde(default = "default_preview_bytes")]
    pub preview_bytes: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRequest {
    pub id: String,
    pub mode: String,
    #[serde(flatten)]
    pub table: TableRef,
    pub filters: Vec<FilterArg>,
    pub sort: Option<SortArg>,
    /// 整表关键字（R3）。全表远程导出携带当前网格关键字，与界面读到同一组行。
    #[serde(default)]
    pub search: Option<String>,
    /// 当前已应用的直接 SQL 筛选表达式（R13），与界面读到同一组行。
    #[serde(default)]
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
    #[serde(default)]
    pub format: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnDto {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub primary: bool,
    pub unique: bool,
    pub auto: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    pub generated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaDto {
    pub engine: String,
    pub database: String,
    pub schema: String,
    pub name: String,
    pub kind: String,
    pub columns: Vec<ColumnDto>,
    pub key: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub foreign_keys: Option<Vec<ForeignKeyDto>>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForeignKeyDto {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RowDto {
    pub id: String,
    pub cells: BTreeMap<String, Option<String>>,
    pub located: bool,
    pub locator_columns: Vec<String>,
    pub locator_values: Vec<Option<String>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageDto {
    pub rows: Vec<RowDto>,
    pub truncated: bool,
    pub sql: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CountDto {
    pub matched: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepDto {
    pub id: String,
    pub sql: String,
    pub label: String,
    /// 这一条已应用变更由驱动报告的实际影响行数。
    pub affected: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FailedDto {
    pub id: String,
    pub sql: String,
    pub label: String,
    pub message: String,
    /// 结构化失败来源/原始消息/错误码/写入结果，供直接消费者按统一诊断呈现。
    pub error: ErrorInfo,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitDto {
    pub applied: Vec<StepDto>,
    /// 本次回执中已应用变更的驱动影响行数合计。
    pub affected_rows: u64,
    pub failed: Option<FailedDto>,
    pub pending_ids: Vec<String>,
    pub rolled_back: bool,
    pub rule: String,
    /// 这次写入对共享事务的效果：活动事务里是 `still_active`，不是最终提交（R4）。
    pub effect: crate::transaction::TransactionEffect,
    /// 写入结束后的同连接共享快照；非关系型连接没有事务面时为 `None`。
    pub transaction: Option<crate::transaction::TransactionSnapshot>,
    /// 已应用的变更只进入到当前事务、尚未提交，需要提交事务才会成为最终结果。
    pub applied_not_committed: bool,
    /// 已应用的变更已经是数据库的最终结果（没有活动事务，沿用自动提交）。
    pub committed: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportDto {
    pub status: String,
    pub success: bool,
    pub written_rows: u64,
    pub path: Option<String>,
    pub residual_path: Option<String>,
    pub message: String,
    pub partial: bool,
}

pub async fn grid_describe(state: &ConnectionsState, request: TableRef) -> Result<SchemaDto, String> {
    crate::application::grid::describe(&state.service, &request).await
}

pub async fn grid_page(state: &ConnectionsState, request: PageRequest) -> Result<PageDto, String> {
    crate::application::grid::page(&state.service, &request).await
}

pub async fn grid_count(state: &ConnectionsState, request: CountRequest) -> Result<CountDto, String> {
    crate::application::grid::count(&state.service, &request).await
}

pub async fn grid_commit(state: &ConnectionsState, request: CommitRequest) -> Result<CommitDto, String> {
    // 现有界面只在预览确认后才调用这条 command。新调用方走应用服务并显式传 confirmed。
    crate::application::grid::commit(&state.service, &request, true).await
}

pub async fn grid_export(state: &ConnectionsState, request: ExportRequest) -> Result<ExportDto, String> {
    crate::application::grid::export(&state.service, &request).await
}

pub async fn grid_export_cancel(id: String) -> Result<(), String> {
    super::request_grid_export_cancel(&id);
    Ok(())
}
