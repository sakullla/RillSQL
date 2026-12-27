//! 预览、确认导入、已读取/全量导出，以及 dump / migrate 的任务结果。
//! 取消优先于迟到成功；未确认的导入不调用提交。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::application::tasks::{TaskBoard, TaskOutcome, TaskToken};
use crate::application::work::{dump_database, migrate_data};
use crate::application::{cancel_dump, cancel_migrate};
use crate::connections::Service;
use crate::ddl::{Action, ColumnDraft, StepStatus, TableOptions};
use crate::dropped::PREVIEW_LIMIT_BYTES;
use crate::dump::dump::{DumpProgress, DumpRequest};
use crate::grid::commands::{ChangeArg, CommitRequest, ExportRequest, TableRef, ValueArg};
use crate::i18n::{fill, interface_locale, text};
use crate::migrate::migrate::{MigrateProgress, MigrateRequest};
use crate::transaction::TransactionState;

use super::infer::CreateColumn;
use super::parse::{parse_csv, parse_json, required_gaps, suggest_mapping, ParsedTable, TableField};
use super::tasks::{prefer_cancel, Phase, TaskView};
use super::write::LoadedExport;
use super::xlsx::read_xlsx;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportEntry {
    Drop,
    Dialog,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum CancelPoint {
    No,
    /// 只取消任务代次，让已经跑完的结果不能显示为成功。
    BoardOnData,
    /// 取消任务并请求 dump 停写、删除未完成文件。
    DumpOnStructure,
    /// 迁移进度出现后取消任务。
    MigrateOnProgress,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct ImportPreview {
    pub path: String,
    pub format: String,
    pub table: ParsedTable,
    pub truncated: bool,
    pub file_size: u64,
    pub read_bytes: u64,
    pub notice: String,
}

#[derive(Clone, Debug)]
pub struct ImportReport {
    pub wrote: bool,
    pub success: bool,
    pub applied: usize,
    pub message: String,
    /// 取消优先于迟到成功。调用方不能把这种结果再写成全部成功或运行中。
    pub cancelled: bool,
}

pub async fn open_import(path: &str, entry: ImportEntry) -> Result<ImportPreview, String> {
    let extension = extension_of(path);
    match entry {
        ImportEntry::Drop => preview_text(path).await,
        ImportEntry::Dialog if extension == "xls" => Err(".xls 不能从拖放预览进入，导入对话框只读取 .xlsx。".to_owned()),
        ImportEntry::Dialog if extension == "xlsx" => preview_xlsx(path).await,
        ImportEntry::Dialog => preview_text(path).await,
    }
}

#[allow(dead_code)]
pub async fn commit_import(
    service: &Service,
    table: &TableRef,
    preview: &ParsedTable,
    mapping: &BTreeMap<String, String>,
    confirmed: bool,
) -> Result<ImportReport, String> {
    write_import(service, table, preview, mapping, confirmed, None).await
}

/// 每一行写入前都看任务代次。取消后不再写后面的行。
pub async fn commit_import_guarded(
    service: &Service,
    tasks: &TaskBoard,
    token: TaskToken,
    table: &TableRef,
    preview: &ParsedTable,
    mapping: &BTreeMap<String, String>,
    confirmed: bool,
) -> Result<ImportReport, String> {
    write_import(service, table, preview, mapping, confirmed, Some((tasks, token))).await
}

async fn write_import(
    service: &Service,
    table: &TableRef,
    preview: &ParsedTable,
    mapping: &BTreeMap<String, String>,
    confirmed: bool,
    stop: Option<(&TaskBoard, TaskToken)>,
) -> Result<ImportReport, String> {
    let locale = interface_locale();
    if !confirmed {
        return Ok(ImportReport { wrote: false, success: false, applied: 0, cancelled: false, message: text(locale, "export.import.unconfirmed") });
    }
    let schema = crate::application::grid::describe(service, table).await?;
    if schema.kind != "table" {
        return Ok(ImportReport { wrote: false, success: false, applied: 0, cancelled: false, message: text(locale, "export.import.onlyTable") });
    }
    let fields = schema
        .columns
        .iter()
        .map(|column| TableField { name: column.name.clone(), nullable: column.nullable, auto: column.auto })
        .collect::<Vec<_>>();
    let gaps = required_gaps(&fields, mapping);
    if !gaps.is_empty() {
        return Ok(ImportReport {
            wrote: false,
            success: false,
            applied: 0,
            cancelled: false,
            message: fill(&text(locale, "export.import.requiredGaps"), &[("fields", &gaps.join("、"))]),
        });
    }
    if !mapping.values().any(|source| !source.is_empty()) {
        return Ok(ImportReport {
            wrote: false,
            success: false,
            applied: 0,
            cancelled: false,
            message: text(locale, "export.import.noMapping"),
        });
    }
    let changes = import_changes(preview, mapping, &fields);
    let mut applied = 0usize;
    for change in &changes {
        if let Some((tasks, token)) = stop {
            if matches!(tasks.accept("import", token, ()), TaskOutcome::Cancelled { .. }) {
                return Ok(ImportReport {
                    wrote: applied > 0,
                    success: false,
                    applied,
                    cancelled: true,
                    message: fill(&text(locale, "export.import.cancelled"), &[("applied", &applied.to_string())]),
                });
            }
        }
        let request = CommitRequest {
            table: TableRef {
                connection_id: table.connection_id.clone(),
                database: table.database.clone(),
                schema: table.schema.clone(),
                table: table.table.clone(),
                engine: table.engine.clone(),
                include_foreign_keys: table.include_foreign_keys,
            },
            changes: vec![change.clone()],
            // 导入值来自文件，不是从预览截断里读出来的；用默认上限，信封形状按默认标准判断。
            preview_bytes: crate::grid::DEFAULT_PREVIEW_BYTES as u64,
        };
        let report = crate::application::grid::commit(service, &request, true).await?;
        applied += report.applied.len();
        if let Some(failed) = report.failed {
            let row = failed.id.trim_start_matches("import-");
            let waiting = changes.iter().filter(|item| item.id != failed.id).count().saturating_sub(applied);
            return Ok(ImportReport {
                wrote: applied > 0,
                success: false,
                applied,
                cancelled: false,
                message: fill(
                    &text(locale, "export.import.rowFailed"),
                    &[("row", row), ("message", &failed.message), ("applied", &applied.to_string()), ("waiting", &waiting.to_string())],
                ),
            });
        }
    }
    let success = applied == preview.rows.len();
    let message = if success {
        fill(&text(locale, "export.import.wrote"), &[("applied", &applied.to_string())])
    } else {
        fill(&text(locale, "export.import.partialWrote"), &[("applied", &applied.to_string()), ("total", &preview.rows.len().to_string())])
    };
    Ok(ImportReport { wrote: applied > 0, success, applied, cancelled: false, message })
}

#[allow(dead_code)]
pub fn mapping_for(schema_fields: &[TableField], preview: &ParsedTable) -> BTreeMap<String, String> {
    suggest_mapping(schema_fields, &preview.columns)
}

/// 建表预览：将要执行的语句、被拦下的原因与风险。执行前用户看到的就是这份。
#[derive(Clone, Debug, Default)]
pub struct CreateTablePlan {
    pub sql: Vec<String>,
    /// (level, text)，level 为 danger / warn / info。
    pub risks: Vec<(String, String)>,
    pub blocked: Vec<String>,
}

impl CreateTablePlan {
    /// 有可执行的语句且没有被拦下。
    pub fn executable(&self) -> bool {
        self.blocked.is_empty() && !self.sql.is_empty()
    }
}

fn create_request(table: &TableRef, columns: &[CreateColumn]) -> Result<crate::ddl::Request, String> {
    let drafts = columns
        .iter()
        .map(|column| ColumnDraft {
            name: column.name.trim().to_owned(),
            type_name: column.type_name.trim().to_owned(),
            nullable: column.nullable,
            ..ColumnDraft::default()
        })
        .collect::<Vec<_>>();
    crate::application::ddl::request(
        table.database.clone(),
        table.schema.clone(),
        &table.engine,
        Action::CreateTable { name: table.table.trim().to_owned(), columns: drafts, options: TableOptions::default() },
    )
}

/// 目标表不存在时的建表预览：与结构页同一条计划通道（`ddl::plan`），表已存在、名字非法等都被拦下。
pub async fn preview_create_table(service: &Service, table: &TableRef, columns: &[CreateColumn]) -> Result<CreateTablePlan, String> {
    let request = create_request(table, columns)?;
    let plan = crate::application::ddl::preview_request(service, &table.connection_id, &request).await?;
    Ok(CreateTablePlan {
        sql: plan.steps.iter().map(|step| step.sql.clone()).collect(),
        risks: plan.risks.iter().map(|risk| (risk.level.clone(), risk.text.clone())).collect(),
        blocked: plan.blocked.clone(),
    })
}

/// 建表成功后走既有写入：每列按草稿里的来源列映射到新表。
/// 建表被拦下或任何一步没成功时不写任何行；建表成功但导入中断时保留既有部分成功语义。
/// 结果提示如实反映事务状态：活动事务里的表与行尚未提交，隐式提交按结构页同一句警告给出。
#[allow(clippy::too_many_arguments)]
pub async fn create_table_and_import(
    service: &Service,
    tasks: &TaskBoard,
    token: TaskToken,
    table: &TableRef,
    preview: &ParsedTable,
    columns: &[CreateColumn],
    confirmed_sql: &[String],
    confirmed: bool,
) -> Result<ImportReport, String> {
    let locale = interface_locale();
    if !confirmed {
        return Ok(ImportReport { wrote: false, success: false, applied: 0, cancelled: false, message: text(locale, "export.create.unconfirmed") });
    }
    // 建表前先看任务代次：已经取消就不发出 CREATE TABLE（语句一旦发出无法撤回）。
    if matches!(tasks.accept("import", token, ()), TaskOutcome::Cancelled { .. }) {
        return Ok(ImportReport { wrote: false, success: false, applied: 0, cancelled: true, message: text(locale, "export.create.cancelledBeforeRun") });
    }
    let request = create_request(table, columns)?;
    // 建表与结构页同一条执行通道：只读连接由守卫拦下，不会发出任何语句。
    let executed = crate::application::ddl::execute_request_tracked(service, &table.connection_id, &request, confirmed_sql, true).await?;
    let receipt = &executed.receipt;
    let mut problems = receipt.blocked.clone();
    problems.extend(
        receipt
            .steps
            .iter()
            .filter(|step| step.status != StepStatus::Ok)
            .map(|step| fill(&text(locale, "export.create.stepFailed"), &[("label", &step.label), ("message", &step.message)])),
    );
    if !problems.is_empty() || receipt.steps.is_empty() {
        let reason = if problems.is_empty() { text(locale, "export.create.noStatement") } else { problems.join(" ") };
        // 建表是单条语句加可选的注释语句：后面的步骤失败时表可能已经建好，但仍然一行都不写。
        let created = receipt.steps.iter().any(|step| step.status == StepStatus::Ok);
        let message = create_failure_message(locale, created, &reason, executed.implicit_commit, executed.applied_not_committed);
        return Ok(ImportReport { wrote: false, success: false, applied: 0, cancelled: false, message });
    }
    let mapping: BTreeMap<String, String> = columns.iter().map(|column| (column.name.trim().to_owned(), column.source.clone())).collect();
    let mut report = write_import(service, table, preview, &mapping, true, Some((tasks, token))).await?;
    let name = table.table.trim().to_owned();
    let mut message = if report.success {
        fill(&text(locale, "export.create.done"), &[("table", &name), ("rows", &report.applied.to_string())])
    } else {
        fill(&text(locale, "export.create.donePartial"), &[("table", &name), ("detail", &report.message)])
    };
    // 事务效果不能丢：隐式提交结束了用户事务并一并提交了此前的修改；活动事务里的表与行还没提交。
    let active_after = service
        .transaction_coordinator(&table.connection_id)
        .and_then(|coordinator| coordinator.snapshot())
        .is_some_and(|snapshot| snapshot.state == TransactionState::Active);
    if let Some(key) = create_transaction_note(executed.implicit_commit, executed.applied_not_committed || active_after) {
        message.push(' ');
        message.push_str(&text(locale, key));
    }
    report.message = message;
    Ok(report)
}

/// 建表结果要带的事务说明（i18n 键）：隐式提交优先；否则活动事务里的修改尚未提交。
pub(crate) fn create_transaction_note(implicit_commit: bool, not_committed: bool) -> Option<&'static str> {
    if implicit_commit {
        Some("export.create.implicitCommit")
    } else if not_committed {
        Some("export.create.notCommitted")
    } else {
        None
    }
}

/// 建表失败的结果文案：原因照给，事务说明同样要带——被服务器拒绝的语句也算发出过，
/// 隐式提交照样会结束用户事务并一并提交此前的修改。
pub(crate) fn create_failure_message(
    locale: crate::i18n::Locale,
    created: bool,
    reason: &str,
    implicit_commit: bool,
    not_committed: bool,
) -> String {
    let key = if created { "export.create.partialCreate" } else { "export.create.failed" };
    let mut message = format!("{} {}", text(locale, key), reason);
    if let Some(note) = create_transaction_note(implicit_commit, not_committed) {
        message.push(' ');
        message.push_str(&text(locale, note));
    }
    message
}

#[cfg(any(test, feature = "test-support"))]
pub fn export_loaded(spec: &LoadedExport) -> TaskView {
    spec.write()
}

pub async fn export_full(
    service: &Service,
    tasks: &TaskBoard,
    query: &crate::query::QueryState,
    request: &ExportRequest,
    cancel_late: bool,
) -> Result<TaskView, String> {
    let query_mode = request.mode == "query";
    // 查询结果的全量导出要在同一业务会话上重新执行：先占住这条连接的查询占位，
    // 导出期间查询窗口立即得到「这条连接正在全量导出」，结束或取消时随 hold 释放。
    let hold = if query_mode {
        match crate::query::commands::reserve_connection(query, &request.table.connection_id) {
            Ok(hold) => Some(hold),
            Err(message) => return Ok(TaskView::finish(request.id.clone(), "export", Phase::Blocked, 0, message, None)),
        }
    } else {
        None
    };
    // 任务详情要显示实际发送的语句：用户原文，不含自动追加的读取上限。闸门不通过时不显示。
    let sent_sql = if query_mode {
        crate::grid::commands::query_export_gate(&request.table.engine, &request.statement).ok()
    } else {
        None
    };
    let token = tasks.begin("export");
    let dto = crate::application::grid::export(service, request).await?;
    let written = dto.written_rows;
    let status = dto.status.clone();
    let path = dto.path.clone();
    let partial = dto.partial;
    let message = dto.message.clone();
    let succeeded = dto.success && status == "done";
    if cancel_late {
        tasks.cancel("export", token.id);
    }
    let outcome = tasks.accept("export", token, dto);
    let task = match outcome {
        TaskOutcome::Cancelled { .. } => TaskView::finish(
            request.id.clone(),
            "export",
            Phase::Cancelled,
            written,
            fill(&text(interface_locale(), "export.task.cancelledWithState"), &[("n", &written.to_string()), ("status", &status), ("message", &message)]),
            None,
        ),
        TaskOutcome::Stale { .. } => TaskView::finish(request.id.clone(), "export", Phase::Failed, written, text(interface_locale(), "export.task.stale"), None),
        TaskOutcome::Current { value, .. } => {
            let phase = if value.status == "cancelled" {
                Phase::Cancelled
            } else if value.status == "blocked" {
                Phase::Blocked
            } else if !value.success || value.partial {
                Phase::Partial
            } else {
                Phase::Done
            };
            let _ = succeeded;
            TaskView::finish(request.id.clone(), "export", phase, value.written_rows, value.message, if phase == Phase::Done { value.path } else { path.filter(|_| phase == Phase::Partial || phase == Phase::Done) })
        }
    };
    let task = if partial && task.phase == Phase::Done {
        TaskView::finish(
            request.id.clone(),
            "export",
            Phase::Partial,
            task.done_rows,
            fill(&text(interface_locale(), "export.task.notComplete"), &[("detail", &task.detail)]),
            task.path,
        )
    } else {
        task
    };
    let task = match sent_sql {
        Some(sql) => task.with_sent_sql(sql),
        None => task,
    };
    drop(hold);
    Ok(if cancel_late { prefer_cancel(task, true) } else { task })
}

pub async fn watch_dump(service: &Service, tasks: &TaskBoard, request: &DumpRequest, stop: CancelPoint) -> Result<TaskView, String> {
    let token = tasks.begin("dump");
    let snap = Arc::new(Mutex::new(Snap::default()));
    let outcome = dump_database(service, tasks, "dump", token, request, &|event: DumpProgress| {
        let mut snap = snap.lock().expect("dump progress");
        if event.phase == "ddl" {
            snap.objects += 1;
        }
        if event.phase == "data" {
            snap.rows = event.rows;
        }
        snap.object = event.object.clone();
        let rows = snap.rows;
        let objects = snap.objects;
        drop(snap);
        match stop {
            CancelPoint::BoardOnData if event.phase == "data" && rows > 0 => {
                tasks.cancel("dump", token.id);
            }
            CancelPoint::DumpOnStructure if event.phase == "ddl" && objects > 0 => {
                cancel_dump(tasks, "dump", &request.id);
            }
            _ => {}
        }
        let _ = rows;
    })
    .await?;
    let snap = snap.lock().expect("dump snap").clone();
    Ok(finish_dump(request, token, outcome, &snap))
}

pub async fn watch_migrate(service: &Service, tasks: &TaskBoard, request: &MigrateRequest, stop: CancelPoint) -> Result<TaskView, String> {
    let token = tasks.begin("migrate");
    let snap = Arc::new(Mutex::new(Snap::default()));
    let outcome = migrate_data(service, tasks, "migrate", token, request, &|event: MigrateProgress| {
        let mut snap = snap.lock().expect("migrate progress");
        snap.rows = event.rows;
        snap.inserted = event.inserted;
        snap.skipped = event.skipped;
        snap.failed = event.failed;
        drop(snap);
        if stop == CancelPoint::MigrateOnProgress && event.rows > 0 {
            cancel_migrate(tasks, "migrate", &request.id);
        }
    })
    .await?;
    let snap = snap.lock().expect("migrate snap").clone();
    Ok(finish_migrate(request, outcome, &snap))
}

#[derive(Clone, Debug, Default)]
struct Snap {
    rows: u64,
    inserted: u64,
    skipped: u64,
    failed: u64,
    objects: u64,
    object: String,
}

fn finish_dump(request: &DumpRequest, token: TaskToken, outcome: TaskOutcome<crate::dump::dump::DumpDto>, snap: &Snap) -> TaskView {
    match outcome {
        TaskOutcome::Cancelled { .. } => TaskView::finish(
            request.id.clone(),
            "dump",
            Phase::Cancelled,
            snap.rows,
            format!("已取消。实际完成范围 {} 个对象、{} 行（{}）。不是全部成功，也不是仍在运行。", snap.objects, snap.rows, snap.object),
            None,
        ),
        TaskOutcome::Stale { .. } => TaskView::finish(request.id.clone(), "dump", Phase::Failed, snap.rows, "这次结果已经过期，没有写回界面。", None),
        TaskOutcome::Current { value, .. } => {
            let _ = token;
            let phase = if value.status == "cancelled" {
                Phase::Cancelled
            } else if !value.success {
                Phase::Failed
            } else {
                Phase::Done
            };
            TaskView::finish(
                request.id.clone(),
                "dump",
                phase,
                value.rows,
                value.message,
                if phase == Phase::Done { value.path } else { value.residual_path },
            )
        }
    }
}

fn finish_migrate(request: &MigrateRequest, outcome: TaskOutcome<crate::migrate::migrate::MigrateDto>, snap: &Snap) -> TaskView {
    match outcome {
        TaskOutcome::Cancelled { .. } => {
            let rows = snap.rows.max(snap.inserted + snap.skipped + snap.failed);
            TaskView::finish(
                request.id.clone(),
                "migrate",
                Phase::Cancelled,
                rows,
                format!("已取消。实际完成范围 {rows} 行（插入 {}、跳过 {}、失败 {}）。不是全部成功，也不是仍在运行。", snap.inserted, snap.skipped, snap.failed),
                None,
            )
        }
        TaskOutcome::Stale { .. } => TaskView::finish(request.id.clone(), "migrate", Phase::Failed, snap.rows, "这次结果已经过期，没有写回界面。", None),
        TaskOutcome::Current { value, .. } => {
            let rows = value.inserted + value.skipped + value.failed;
            let phase = if value.status == "cancelled" {
                Phase::Cancelled
            } else if value.status == "blocked" {
                Phase::Blocked
            } else if value.failed > 0 || value.skipped > 0 || !value.success {
                Phase::Partial
            } else {
                Phase::Done
            };
            let detail = if phase == Phase::Partial {
                format!("{} 不是全部成功。", value.message)
            } else {
                value.message
            };
            TaskView::finish(request.id.clone(), "migrate", phase, rows, detail, None)
        }
    }
}

async fn preview_text(path: &str) -> Result<ImportPreview, String> {
    let preview = crate::application::files::read_dropped_preview(path.to_owned(), None).await?;
    let table = match preview.format.as_str() {
        "json" => parse_json(&preview.text)?,
        _ => parse_csv(&preview.text, ',')?,
    };
    let notice = if preview.truncated {
        "预览已按 2 MB 上限截断，确认后也只写入已读取的行。".to_owned()
    } else {
        "预览阶段不写入任何数据".to_owned()
    };
    Ok(ImportPreview {
        path: preview.path,
        format: preview.format,
        table,
        truncated: preview.truncated,
        file_size: preview.file_size,
        read_bytes: preview.read_bytes,
        notice,
    })
}

async fn preview_xlsx(path: &str) -> Result<ImportPreview, String> {
    let target = Path::new(path);
    if !target.is_absolute() {
        return Err("拖放的路径不完整，无法读取。".to_owned());
    }
    let file = tokio::fs::File::open(target).await.map_err(|error| format!("无法读取拖放的文件：{error}。"))?;
    let file_size = file.metadata().await.map_err(|error| format!("无法读取拖放的文件信息：{error}。"))?.len();
    if file_size > PREVIEW_LIMIT_BYTES {
        return Err("xlsx 预览超过 2 MB 上限，没有打开工作簿，也没有写入。".to_owned());
    }
    let bytes = tokio::fs::read(target).await.map_err(|error| format!("无法读取拖放的文件：{error}。"))?;
    let table = read_xlsx(&bytes)?;
    Ok(ImportPreview {
        path: path.to_owned(),
        format: "xlsx".to_owned(),
        table,
        truncated: false,
        file_size,
        read_bytes: file_size,
        notice: "预览阶段不写入任何数据".to_owned(),
    })
}

fn import_changes(preview: &ParsedTable, mapping: &BTreeMap<String, String>, fields: &[TableField]) -> Vec<ChangeArg> {
    preview
        .rows
        .iter()
        .enumerate()
        .map(|(index, row)| ChangeArg {
            id: format!("import-{}", index + 1),
            kind: "insert".to_owned(),
            sets: Vec::new(),
            locator: Vec::new(),
            values: fields
                .iter()
                .filter_map(|field| {
                    let source = mapping.get(&field.name).filter(|name| !name.is_empty())?;
                    let column_index = preview.columns.iter().position(|name| name == source)?;
                    Some(ValueArg { column: field.name.clone(), value: row.get(column_index).cloned().flatten(), resolved: false })
                })
                .collect(),
        })
        .collect()
}

fn extension_of(path: &str) -> String {
    Path::new(path).extension().and_then(|raw| raw.to_str()).unwrap_or("").to_ascii_lowercase()
}

#[allow(dead_code)]
pub fn stage_loaded(id: &str, format: &str, path: &Path, columns: Vec<String>, rows: Vec<Vec<Option<String>>>, truncated: bool, table: &str) -> LoadedExport {
    LoadedExport {
        id: id.to_owned(),
        format: format.to_owned(),
        path: path.to_path_buf(),
        columns,
        rows,
        truncated,
        delimiter: ',',
        null_token: "NULL".to_owned(),
        bom: format != "json",
        table: table.to_owned(),
        schema: String::new(),
        cancel_after_rows: None,
        fail_after_rows: None,
    }
}


