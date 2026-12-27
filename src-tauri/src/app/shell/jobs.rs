//! 连接、历史和状态写入都离开 GPUI 主线程。结果带任务代次，过期的不写回。

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use tokio::sync::oneshot;

use crate::app::views::connections::{self, Secrets};
use crate::app::views::history::{self, HistoryPage};
use crate::application::tasks::TaskToken;
use crate::application::{AppServices, TaskOutcome};
use crate::connections::groups::ConnectionGroup;
use crate::connections::model::ConnectionDraft;
use crate::query::{HistoryEntry, RenameRequest, SaveRequest, SavedQuery};
use crate::state::AppState;

use super::conn_import::{self, ImportPreview, ImportReport, ImportState};
use super::model::{GroupOp, PendingJob, WorkbenchModel};

#[derive(Clone)]
pub struct JobRequest {
    pub job: PendingJob,
    pub token: TaskToken,
    /// 发起这次连接测试的代号：过期结果不能收回更新一次的"正在测试"。
    pub generation: u64,
    pub draft: Option<ConnectionDraft>,
    pub secrets: Secrets,
    pub selected: Option<String>,
    pub export_path: Option<String>,
    pub import_path: Option<String>,
    pub bundle_passphrase: Option<String>,
    pub save: Option<SaveRequest>,
    pub rename: Option<RenameRequest>,
    pub run_id: Option<String>,
    pub saved_id: Option<String>,
    /// 这一次要落库的分组命令；其它任务为空。
    pub group: Option<GroupOp>,
}

pub enum JobDone {
    Rows(TaskToken, Result<connections::ConnectionSnapshot, String>),
    /// 保存成功：新列表和刚保存的连接 id，界面据此选中它。
    Saved(TaskToken, String, Result<connections::ConnectionSnapshot, String>),
    /// 测试结果带着发起时的代号与草稿指纹：界面据此丢弃对不上当前编辑的迟到结果。
    Test(TaskToken, u64, u64, Result<crate::connections::stages::TestReport, String>),
    Open(TaskToken, String, Result<crate::connections::OpenOutcome, String>),
    Disconnect(TaskToken, String),
    Notice(TaskToken, Result<String, String>),
    ProfilesPreview(TaskToken, Result<ImportPreview, String>),
    ProfilesReport(TaskToken, ImportReport),
    Imported(TaskToken, Result<(connections::ConnectionSnapshot, usize, Vec<String>, Vec<String>), String>),
    History(TaskToken, Result<(Vec<HistoryEntry>, Vec<SavedQuery>), String>),
    /// 分组与成员关系的快照：(分组, 连接 id → 分组 id)。
    Groups(TaskToken, Result<(Vec<ConnectionGroup>, std::collections::BTreeMap<String, String>), String>),
    /// R7：重试迁移旧钥匙串条目的结果。
    VaultRetry(TaskToken, Result<crate::connections::secrets::MigrationReport, crate::connections::secrets::VaultFailure>),
    /// 修订 6：“现在全部迁入”的结果（失败逐个在报告里）。
    VaultMigrateAll(TaskToken, Result<crate::connections::secrets::MigrationReport, crate::connections::secrets::VaultFailure>),
    /// 修订 6：“不再迁移”清掉的标记数。
    VaultDismissed(TaskToken, Result<usize, crate::connections::secrets::VaultFailure>),
    /// 修订 6：打开设置安全卡片时加载保险库的结果（待迁入数量随之可知）。
    VaultLoaded(TaskToken, Result<(), crate::connections::secrets::VaultFailure>),
}

pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        #[cfg(test)]
        builder.worker_threads(2);
        builder.enable_all().build().expect("tokio")
    })
}

pub fn job_request(model: &WorkbenchModel, job: PendingJob, token: TaskToken) -> JobRequest {
    let save = match job {
        PendingJob::SaveNamed => save_request(model),
        _ => None,
    };
    let rename = match job {
        PendingJob::RenameSaved => model.history.rename_request(),
        _ => None,
    };
    // 打开连接用的是“这次输入/刚存下的机密”，不是被清空后的表单机密。
    let secrets = match &job {
        PendingJob::OpenConnection(target) => model
            .pending_open_secrets
            .as_ref()
            .filter(|(id, _)| id == target)
            .map(|(_, secrets)| secrets.clone())
            .unwrap_or_else(|| model.connections.secrets.clone()),
        _ => model.connections.secrets.clone(),
    };
    JobRequest {
        job,
        token,
        generation: model.connections.test_generation,
        draft: model.connections.editor.clone(),
        secrets,
        selected: model.connections.selected.clone(),
        export_path: model.export_path.clone(),
        import_path: model.import_path.clone(),
        bundle_passphrase: {
            let trimmed = model.bundle_passphrase.trim();
            if trimmed.is_empty() { None } else { Some(trimmed.to_owned()) }
        },
        save,
        rename,
        run_id: model.history.selected_run.clone(),
        // 删除保存查询只认打开确认时钉住的目标，不跟着选中漂移。
        saved_id: model.history.delete_target(),
        group: model.pending_group_op.clone(),
    }
}

fn save_request(model: &WorkbenchModel) -> Option<SaveRequest> {
    if let Some(request) = model.preview_save.clone() {
        return Some(request);
    }
    let name = model.history.save_name.trim();
    if name.is_empty() {
        return None;
    }
    if let Some(tab) = model.active_tab().filter(|tab| tab.kind.is_query() && !tab.draft.trim().is_empty()) {
        return Some(SaveRequest {
            name: name.to_owned(),
            sql: tab.draft.clone(),
            connection_id: tab.connection_id.clone().unwrap_or_default(),
            connection_name: tab.connection_name.clone().unwrap_or_default(),
            database_name: tab.database.clone().unwrap_or_default(),
            engine: tab.engine.clone().unwrap_or_default(),
        });
    }
    let plan = model.history.preview_plan(&model.known_ids())?;
    if plan.sql.trim().is_empty() {
        return None;
    }
    Some(SaveRequest {
        name: name.to_owned(),
        sql: plan.sql,
        connection_id: plan.connection_id.unwrap_or_default(),
        connection_name: plan.connection_name,
        database_name: plan.database.unwrap_or_default(),
        engine: plan.engine,
    })
}

pub fn spawn_job(services: Arc<AppServices>, request: JobRequest) -> oneshot::Receiver<JobDone> {
    let (tx, rx) = oneshot::channel();
    runtime().spawn(async move {
        let done = execute_job(&services, request).await;
        let _ = tx.send(done);
    });
    rx
}

pub async fn execute_job(services: &AppServices, request: JobRequest) -> JobDone {
    let token = request.token;
    match request.job {
        PendingJob::RefreshConnections => JobDone::Rows(token, connections::list_rows(services).await),
        PendingJob::SaveConnection => {
            let Some(draft) = request.draft else {
                return JobDone::Notice(token, Err("connections.editor.newTitle".into()));
            };
            match connections::save_draft(services, draft, &request.secrets).await {
                Ok(outcome) => JobDone::Saved(token, outcome.connection.id, connections::list_rows(services).await),
                Err(err) => JobDone::Notice(token, Err(err)),
            }
        }
        PendingJob::DeleteConnection => {
            let Some(id) = request.selected else {
                return JobDone::Notice(token, Err("connections.page.menuDelete".into()));
            };
            match connections::delete_row(services, &id).await {
                Ok(()) => JobDone::Rows(token, connections::list_rows(services).await),
                Err(err) => JobDone::Notice(token, Err(err)),
            }
        }
        PendingJob::TestConnection => {
            // 测试的是这份请求里的草稿快照，不是 selected id 在配置库里的旧值。
            let Some(draft) = request.draft.clone() else {
                return JobDone::Notice(token, Err("connections.editor.test.button".into()));
            };
            let fingerprint = connections::draft_fingerprint(&request.draft, &request.secrets);
            JobDone::Test(
                token,
                request.generation,
                fingerprint,
                connections::test_row(services, draft, &request.secrets).await,
            )
        }
        PendingJob::OpenConnection(id) => {
            let outcome = connections::open_row(services, &id, &request.secrets).await;
            JobDone::Open(token, id, outcome)
        }
        PendingJob::Disconnect => {
            let Some(id) = request.selected else {
                return JobDone::Notice(token, Err("connections.page.menuDisconnect".into()));
            };
            connections::disconnect_row(services, &id);
            JobDone::Disconnect(token, id)
        }
        PendingJob::ExportConnections => {
            let Some(path) = request.export_path else {
                return JobDone::Notice(token, Err("connections.page.exportButton".into()));
            };
            match connections::export_rows(services, None, request.bundle_passphrase.as_deref(), PathBuf::from(path).as_path()).await {
                Ok(count) => JobDone::Notice(token, Ok(count.to_string())),
                Err(err) => JobDone::Notice(token, Err(err)),
            }
        }
        PendingJob::ReadProfiles(format, path) => JobDone::ProfilesPreview(token, conn_import::load(services, format, &path).await),
        PendingJob::SaveProfiles(preview) => JobDone::ProfilesReport(token, conn_import::save(services, *preview).await),
        PendingJob::ImportConnections => {
            let Some(path) = request.import_path else {
                return JobDone::Notice(token, Err("connections.page.importRillSql".into()));
            };
            match connections::import_rows(services, PathBuf::from(path).as_path(), request.bundle_passphrase.as_deref(), crate::i18n::interface_locale()).await {
                Ok((count, skipped, notes)) => match connections::list_rows(services).await {
                    Ok(rows) => JobDone::Imported(token, Ok((rows, count, skipped, notes))),
                    Err(err) => JobDone::Imported(token, Err(err)),
                },
                Err(err) => JobDone::Imported(token, Err(err)),
            }
        }
        PendingJob::RefreshGroups => JobDone::Groups(token, services.connections.groups().await),
        PendingJob::RetryVaultMigration => JobDone::VaultRetry(token, services.connections.retry_failed_migration().await),
        PendingJob::MigrateAllLegacy => JobDone::VaultMigrateAll(token, services.connections.migrate_all_legacy().await),
        PendingJob::DismissLegacy => JobDone::VaultDismissed(token, services.connections.dismiss_legacy().await),
        PendingJob::LoadVault => JobDone::VaultLoaded(token, services.connections.load_secret_vault().await),
        PendingJob::GroupOp => {
            let Some(op) = request.group else {
                return JobDone::Notice(token, Err("ui.group.new".into()));
            };
            let result: Result<(), String> = match op {
                GroupOp::Save { id, name } => {
                    services.connections.save_group(id, name).await.map(|_| ()).map_err(|err| err.message())
                }
                GroupOp::Delete { id } => services.connections.delete_group(&id).await,
                GroupOp::Assign { connection, group } => {
                    services.connections.assign_group(&connection, group.as_deref()).await
                }
                GroupOp::Collapsed { id, collapsed } => services.connections.set_group_collapsed(&id, collapsed).await,
            };
            match result {
                Ok(()) => JobDone::Groups(token, services.connections.groups().await),
                // 失败只报告原因：本地分组与连接列表保持原样，绝不丢连接。
                Err(detail) => JobDone::Groups(token, Err(detail)),
            }
        }
        PendingJob::RefreshHistory => JobDone::History(token, load_history(services).await),
        PendingJob::SaveNamed => {
            let Some(save) = request.save else {
                return JobDone::Notice(token, Err("history.savedPanel.needTab".into()));
            };
            match history::save_named(services, &save).await {
                Ok(_) => JobDone::History(token, load_history(services).await),
                Err(err) => JobDone::Notice(token, Err(err)),
            }
        }
        PendingJob::ClearHistory => match history::clear_runs(services).await {
            Ok(()) => JobDone::History(token, load_history(services).await),
            Err(err) => JobDone::Notice(token, Err(err)),
        },
        PendingJob::DeleteRun => {
            let Some(id) = request.run_id else {
                return JobDone::Notice(token, Err("history.page.titleRuns".into()));
            };
            match history::delete_run(services, &id).await {
                Ok(()) => JobDone::History(token, load_history(services).await),
                Err(err) => JobDone::Notice(token, Err(err)),
            }
        }
        PendingJob::DeleteSaved => {
            let Some(id) = request.saved_id else {
                return JobDone::Notice(token, Err("history.page.saved".into()));
            };
            match history::delete_saved(services, &id).await {
                Ok(()) => JobDone::History(token, load_history(services).await),
                Err(err) => JobDone::Notice(token, Err(err)),
            }
        }
        PendingJob::RenameSaved => {
            let Some(rename) = request.rename else {
                return JobDone::Notice(token, Err("history.page.needName".into()));
            };
            match history::rename_saved(services, &rename).await {
                Ok(()) => JobDone::History(token, load_history(services).await),
                Err(err) => JobDone::Notice(token, Err(err)),
            }
        }
    }
}

/// 一个表、视图或集合此刻还在不在。读不到（权限、超时、断线）返回错误，不当成“不存在”。
pub async fn object_exists(
    session: &crate::connections::CatalogSession,
    engine: crate::catalog::model::Engine,
    target: &crate::app::model::ObjectTarget,
) -> Result<bool, String> {
    use crate::catalog::search::{search_session_more, CatalogHit, SearchRequest};
    if !engine.is_relational() {
        let mut offset = 0;
        loop {
            let page = crate::catalog::read_object_page(session, engine, &target.database, &target.schema, offset, crate::catalog::DEFAULT_OBJECT_PAGE).await;
            if let Some(error) = page.error {
                return Err(error);
            }
            if page.objects.iter().any(|object| object.name == target.name) {
                return Ok(true);
            }
            offset += page.objects.len();
            if page.objects.is_empty() || offset >= page.total {
                return Ok(false);
            }
        }
    }
    let (columns, _) = crate::catalog::read_object_details(session, engine, &target.database, &target.schema, &target.name).await;
    if !columns?.is_empty() {
        return Ok(true);
    }
    // 没有列不等于没有表：PostgreSQL 允许零列的表，再按名字精确找一次。
    let found = search_session_more(session, engine, &SearchRequest::new(target.name.clone()), &target.database, 0, 0).await;
    if let Some(failure) = found.failures.into_iter().next() {
        return Err(failure.raw.unwrap_or_else(|| "读取列表失败".to_owned()));
    }
    Ok(found.hits.iter().any(|hit| {
        matches!(hit, CatalogHit::Object { database, schema, name, .. }
            if *name == target.name && *database == target.database && (target.schema.is_empty() || *schema == target.schema))
    }))
}

pub(super) async fn load_history(services: &AppServices) -> Result<(Vec<HistoryEntry>, Vec<SavedQuery>), String> {
    let runs = history::load_runs(services).await?;
    let saved = history::load_saved(services).await?;
    Ok((runs, saved))
}

pub fn apply_done(model: &mut WorkbenchModel, services: &AppServices, owner: &str, done: JobDone) {
    // 保存有了结果（成功或失败）：表单重新接受保存。失败时模态还开着，按钮要能再点。
    if owner == "connections" && matches!(done, JobDone::Saved(..) | JobDone::Notice(_, Err(_))) {
        model.conn_modal.saving = false;
    }
    // R7：保险库在打开、保存、测试连接时才加载；它排出的事件（迁移失败、密钥暂不可用、
    // 损坏已保留）随每个任务结果收进提示条。只取内存里的事件，不访问钥匙串。
    model.vault_alert.absorb(services.connections.take_secret_notices());
    // 修订 6：待迁入的旧密码数只看已加载保险库的元数据，不访问钥匙串。
    model.vault_alert.pending = services.connections.pending_legacy_count();
    match done {
        JobDone::VaultMigrateAll(token, result) => {
            model.vault_alert.migrating_all = false;
            if accepted(services, owner, token) {
                let moved_all = result.as_ref().is_ok_and(|report| !report.migrated.is_empty() && report.failed.is_empty());
                let keep_busy = model.vault_alert.retrying;
                model.vault_alert.apply_retry(result);
                model.vault_alert.retrying = keep_busy;
                if moved_all {
                    model.notice_key = Some("ui.vault.retryDone");
                    model.notice_detail.clear();
                }
            }
        }
        JobDone::VaultDismissed(token, result) => {
            if accepted(services, owner, token) {
                let ok = result.is_ok();
                model.vault_alert.apply_dismiss(result);
                if ok {
                    model.notice_key = Some("ui.vault.legacyDismissed");
                    model.notice_detail.clear();
                }
            } else {
                model.vault_alert.dismissing = false;
            }
        }
        JobDone::VaultLoaded(token, result) => {
            // 待迁入数量已在上面随元数据更新；这里只记下加载失败。
            if accepted(services, owner, token) {
                model.vault_alert.apply_load(result);
            }
        }
        JobDone::VaultRetry(token, result) => {
            if accepted(services, owner, token) {
                // 只有真的迁入了旧条目、且没有剩下失败时才提示“已迁入”；什么都没迁时不报成功。
                let moved_all = result.as_ref().is_ok_and(|report| !report.migrated.is_empty() && report.failed.is_empty());
                model.vault_alert.apply_retry(result);
                if moved_all {
                    model.notice_key = Some("ui.vault.retryDone");
                    model.notice_detail.clear();
                }
            } else {
                model.vault_alert.retrying = false;
            }
        }
        JobDone::Rows(token, Ok(snapshot)) => {
            if owner == "connections" && model.connections.accept_list(&services.tasks, token, snapshot.rows) {
                model.connections.recent_ids = snapshot.recent;
                model.welcome.has_connections = !model.connections.rows.is_empty();
                // 连接清单换了：已有工作项页签上的连接名/环境显示跟着刷新（不改草稿、结果与暂存）。
                model.refresh_connection_display();
            }
        }
        JobDone::Saved(token, id, Ok(snapshot)) => {
            if owner == "connections" && model.connections.accept_list(&services.tasks, token, snapshot.rows) {
                model.connections.recent_ids = snapshot.recent;
                model.welcome.has_connections = !model.connections.rows.is_empty();
                // 保存（含改名/改环境标签）后，既有工作项的展示字段同步到最新名称与环境。
                model.refresh_connection_display();
                model.connections.selected = Some(id.clone());
                if let Some(editor) = model.connections.editor.as_mut() {
                    editor.id = Some(id.clone());
                }
                model.connections.message_key = None;
                model.notice_detail.clear();
                let connect_after = model.conn_modal.save_and_connect;
                let desired_group = model.conn_modal.draft_group.clone();
                let modal_was_open = model.conn_modal.open;
                // 关闭模态会清掉本次机密；“保存并连接”要带着刚输入的密码去连接，
                // 否则没保存密码的配置（复制出来的、编辑过的）会在 OpenConnection 时拿空密码去认证。
                let typed_secrets = model.connections.secrets.clone();
                // 保存成功就关掉模态：普通保存到此为止，绝不因为保存过一次就去连接。
                let _ = model.close_connection_modal();
                model.connections.selected = Some(id.clone());
                if modal_was_open && model.group_of(&id) != desired_group.as_deref() {
                    let _ = model.assign_connection_group(&id, desired_group.as_deref());
                }
                if connect_after {
                    // 用刚才输入/存下的机密去连接，重试也带着它；配置已经落盘，失败不再存一次。
                    model.pending_open_secrets = Some((id.clone(), typed_secrets));
                    model.queue_connect(super::conn_modal::ConnectIntent::new(
                        id,
                        super::conn_modal::ConnectAction::Expand,
                        None,
                    ));
                } else {
                    model.notice_key = Some("common.save");
                }
            }
        }
        // 清单读取失败要留在页面上：没有行时显示原因与重试，不能看成“还没有连接”。
        JobDone::Rows(token, Err(detail)) if owner == "connections" => {
            if model.connections.accept_notice(&services.tasks, token, detail.clone()) {
                model.notice_key = Some(static_notice(&detail));
                model.notice_detail = model.connections.message_detail.clone();
                model.connections.list_failure = Some(detail);
            }
        }
        JobDone::Rows(token, Err(detail)) | JobDone::Saved(token, _, Err(detail)) | JobDone::Notice(token, Err(detail)) => {
            if owner == "connections" && model.connections.accept_notice(&services.tasks, token, detail.clone()) {
                model.notice_key = Some(static_notice(&detail));
                model.notice_detail = model.connections.message_detail.clone();
            } else if accepted(services, owner, token) {
                if owner == "history" {
                    // 失败只记在页面上，原列表保持不变，不静默移除条目。
                    model.history.mark_failure(detail.clone());
                    model.notice_key = Some("history.page.failed");
                } else {
                    model.notice_key = Some(static_notice(&detail));
                }
                model.notice_detail = detail;
            }
        }
        JobDone::Notice(token, Ok(detail)) => {
            if accepted(services, owner, token) {
                model.notice_detail = detail;
                model.notice_key = Some("common.save");
            }
        }
        JobDone::ProfilesPreview(token, result) => {
            if accepted(services, owner, token) && matches!(model.profile_import, ImportState::Loading) {
                model.profile_import = match result {
                    Ok(preview) => ImportState::Preview(preview),
                    Err(error) => ImportState::Error(error),
                };
            }
        }
        JobDone::ProfilesReport(token, report) => {
            if accepted(services, owner, token) {
                model.profile_import = ImportState::Report(report);
                model.enqueue(PendingJob::RefreshConnections);
            }
        }
        JobDone::Imported(token, Ok((snapshot, count, skipped, notes))) => {
            if owner == "connections" && model.connections.accept_list(&services.tasks, token, snapshot.rows) {
                model.connections.recent_ids = snapshot.recent;
                model.welcome.has_connections = !model.connections.rows.is_empty();
                model.refresh_connection_display();
                model.import_notes = skipped.clone();
                // 「保持只读」等说明单独归类：不放在跳过清单里，免得被读成这条连接被跳过。
                model.import_notices = notes.clone();
                // 每一条新的导入报告都算新报告：之前被用户关掉的面板重新出现，哪怕内容与上一条逐字相同
                // （同一份连接文件连续导入两次）。状态栏的单行摘要仍按内容决定，不受这里影响。
                model.import_report_dismissed = false;
                model.enqueue(PendingJob::RefreshGroups);
                model.bundle_unlock = None;
                model.bundle_passphrase.clear();
                // 两类清单同时非空时一并展示：跳过清单进通知详情，说明（「保持只读」等）单独留在
                // `model.import_notices` 里由状态栏接在后面，说明不再被跳过清单挤掉。
                match (skipped.is_empty(), notes.is_empty()) {
                    (false, false) => {
                        model.notice_key = Some("connections.importReport.skippedAndNotesTitle");
                        model.notice_detail = skipped.join("\n");
                    }
                    (false, true) => {
                        model.notice_key = Some("connections.importReport.skippedTitle");
                        model.notice_detail = skipped.join("\n");
                    }
                    (true, false) => {
                        model.notice_key = Some("connections.importReport.notesTitle");
                        model.notice_detail = notes.join("\n");
                    }
                    (true, true) => {
                        model.notice_key = Some("connections.page.importRillSql");
                        model.notice_detail = count.to_string();
                    }
                }
            }
        }
        JobDone::Imported(token, Err(detail)) => {
            if owner == "connections" && model.connections.accept_notice(&services.tasks, token, detail.clone()) {
                use crate::connections::error_codes::{IMPORT_BAD_PASSPHRASE, IMPORT_PASSPHRASE_REQUIRED};
                let code = detail.strip_prefix('[').and_then(|detail| detail.split_once(']')).map(|(code, _)| code);
                model.bundle_unlock = match code {
                    Some(IMPORT_PASSPHRASE_REQUIRED) => Some("connections.profile.bundlePrompt"),
                    Some(IMPORT_BAD_PASSPHRASE) => Some("connections.profile.bundleBad"),
                    _ => None,
                };
                model.bundle_passphrase.clear();
                model.notice_key = Some(static_notice(&detail));
                model.notice_detail = model.connections.message_detail.clone();
            }
        }
        JobDone::Test(token, generation, fingerprint, report) => {
            let current = model.conn_modal.is_current_test(generation);
            let accepted = model.connections.note_test(&services.tasks, token, generation, fingerprint, report);
            if current {
                // 只有自己那一代能收回"正在测试"；更新的一次仍在跑时指示保持原样。
                model.conn_modal.end_test(generation);
            }
            if accepted {
                // 测试失败保留草稿与机密：只补一条字段错误与说明，模态不关。
                model.notice_key = model.connections.message_key;
                model.notice_detail = model.connections.message_detail.clone();
                // 失败落在某个字段上（如缺密码）：键盘移到那个字段，直接改了再测。
                if current && model.conn_modal.open && !model.connections.issues.is_empty() {
                    if let Some(issue) = model.connections.issues.first() {
                        model.conn_modal.sync_tab_for_issue(&issue.field);
                    }
                    model.conn_modal.focus_first_pending = true;
                }
            }
        }
        JobDone::Open(token, id, outcome) => {
            if !model.connections.note_open(&services.tasks, &id, token, outcome) {
                return;
            }
            model.notice_key = model.connections.message_key;
            model.notice_detail = model.connections.message_detail.clone();
            // 连上之后那份输入机密就用完了；失败时留着，重试还要用同一份去认证。
            let used = model
                .pending_open_secrets
                .as_ref()
                .is_some_and(|(id, _)| model.connections.row_status(id) == crate::app::views::connections::LinkStatus::Connected);
            if used {
                if let Some((id, secrets)) = model.pending_open_secrets.take() {
                    if secrets.save_password && !secrets.password.trim().is_empty() {
                        if let Some(row) = model.connections.rows.iter_mut().find(|row| row.saved.id == id) {
                            row.saved.password_saved = true;
                        }
                    }
                }
            }
            model.fail_pending_intents();
            // 缺密码或密码被拒：直接问密码，而不是只留一个必然再失败的“重试”。
            if let Some((id, rejected)) = model.connections.credential_prompt.take() {
                model.open_password_prompt(&id, rejected);
            }
        }
        JobDone::Disconnect(token, id) => {
            if accepted(services, owner, token) {
                model.connections.mark_disconnected(&id);
            }
        }
        JobDone::History(token, Ok((runs, saved))) => {
            if let TaskOutcome::Current { value, .. } = services.tasks.accept(owner, token, (runs, saved)) {
                model.history.apply_list(value.0, value.1);
                model.history.rename_open = false;
                model.history.rename_text.clear();
                model.history.message_key = Some("history.page.loadOnlySql");
            }
        }
        JobDone::Groups(token, Ok((groups, members))) => {
            if accepted(services, owner, token) {
                // 落库成功后唯一一次改写内存分组：失败时这里根本不会走到，界面保持原样。
                model.apply_groups(groups, members);
                model.notice_key = None;
            }
        }
        JobDone::Groups(token, Err(detail)) => {
            if accepted(services, owner, token) {
                model.notice_key = Some(static_notice(&detail));
                model.notice_detail = detail;
            }
        }
        JobDone::History(token, Err(detail)) => {
            if accepted(services, owner, token) {
                model.history.mark_failure(detail.clone());
                model.notice_detail = detail;
                model.notice_key = Some("history.page.failed");
            }
        }
    }
    let _ = HistoryPage::default();
}

fn accepted(services: &AppServices, owner: &str, token: TaskToken) -> bool {
    matches!(services.tasks.accept(owner, token, ()), TaskOutcome::Current { .. })
}

fn static_notice(detail: &str) -> &'static str {
    match detail {
        "history.savedPanel.needTab" => "history.savedPanel.needTab",
        "connections.page.exportButton" => "connections.page.exportButton",
        "connections.page.importRillSql" => "connections.page.importRillSql",
        "connections.editor.newTitle" => "connections.editor.newTitle",
        _ => "connections.status.error",
    }
}

pub async fn persist_revision(services: &AppServices, state: &AppState, revision: &std::sync::atomic::AtomicU64, generation: u64, gate: &tokio::sync::Mutex<()>) -> Result<(), String> {
    let _guard = gate.lock().await;
    if revision.load(std::sync::atomic::Ordering::SeqCst) != generation {
        return Ok(());
    }
    super::model::persist_state(services, state).await
}
