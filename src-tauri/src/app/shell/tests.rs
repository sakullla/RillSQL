//! 外壳、连接、历史、设置和关闭守卫。不连接远程数据库。

use std::sync::Arc;

use crate::app::shell::jobs::{self, apply_done, job_request};
use crate::app::model::ObjectTarget;
use crate::app::shell::menus::NavKey;
use crate::app::views::connections::{sample_draft, with_tls_ssh, Secrets};
use crate::app::views::history::{HistorySection, ListPhase};
use crate::app::{AppPage, Density, Locale, ThemePreference};
use crate::application::AppServices;
use crate::connections::model::{CaMode, Engine, SavedConnection, SshAuthKind};
use crate::connections::{ConnectionRecord, Service};
use crate::query::{HistoryEntry, SaveRequest};
use crate::state::{AppState, SessionState, ShellSettings};

use super::model::{DraftField, PendingJob, WorkItemKind, WorkTool, WorkbenchModel};
use crate::app::views::connections::LinkStatus;
use crate::app::Shell;
use gpui_kit::AppContext as _;
use gpui_kit::test::TestWindowExt;

mod dialogs;
mod foreign_jump;
mod pages;
mod query_focus;
mod query_workspace;
mod split;
mod split_layers;
mod split_sync;
mod redis_dbs;
mod redis_tx;
mod tab_sessions;
mod table_focus;
mod workbench_design;

fn services_at(dir: &std::path::Path) -> Arc<AppServices> {
    Arc::new(AppServices::new(Arc::new(Service::new_for_test(dir.join("connections.sqlite")))))
}

fn request_of(model: &mut WorkbenchModel, token: crate::application::tasks::TaskToken) -> jobs::JobRequest {
    let job = model.take_pending().expect("pending");
    job_request(model, job, token)
}

/// 渲染外壳会把模型语言写进进程级的 `i18n::INTERFACE_LOCALE`（`chrome.rs` 的 `render_root`）。
/// 渲染英文界面的用例用这个守卫让当前线程接管界面语言：这一帧只写线程内的值，
/// 并行跑的守卫用例（后端文案按进程级值取语言）不会被带成英文。守卫在作用域结束（含 panic）时交还。
type InterfaceLocaleGuard = crate::i18n::ThreadInterfaceLocaleGuard;

#[tokio::test]
async fn dbeaver_import_jobs_preview_cancel_select_and_report() {
    use super::conn_import::{ImportResult, ImportState, ProfileFormat};

    let dir = std::env::temp_dir().join(format!("rillsql-import-preview-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let services = services_at(&dir);
    let mut model = WorkbenchModel::new(Shell::default());
    let file = dir.join("data-sources.json");
    let a = dir.join("a.sqlite");
    let b = dir.join("b.sqlite");
    let c = dir.join("c.sqlite");
    let fixture = serde_json::json!({
        "connections": {
            "1": {"provider":"sqlite","driver":"sqlite_jdbc","name":"First",
                "configuration":{"database":a}},
            "2": {"provider":"sqlite","driver":"sqlite_jdbc","name":"Second",
                "configuration":{"database":b}},
            "3": {"provider":"oracle","driver":"oracle_thin","name":"Unsupported",
                "configuration":{}},
            "4": {"provider":"sqlite","driver":"sqlite_jdbc","name":"Retry",
                "configuration":{"database":c}}
        }
    });
    std::fs::write(&file, serde_json::to_vec(&fixture).unwrap()).unwrap();

    model.queue_profile_preview(ProfileFormat::DBeaver, file.clone());
    finish_import_job(&mut model, &services).await;
    assert!(matches!(model.profile_import, ImportState::Preview(_)));
    let _ = model.dispatch("profile-import-close");
    assert!(matches!(model.profile_import, ImportState::Idle));
    assert!(services.list_connections().await.unwrap().is_empty());
    assert!(model.take_pending().is_none());

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(dir.join("connections.sqlite")))
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER fail_row BEFORE INSERT ON connections WHEN NEW.name = 'Retry' BEGIN SELECT RAISE(ABORT, 'fixture'); END")
        .execute(&pool)
        .await
        .unwrap();
    model.queue_profile_preview(ProfileFormat::DBeaver, file.clone());
    finish_import_job(&mut model, &services).await;
    let _ = model.dispatch("profile-import-toggle:1");
    let _ = model.dispatch("profile-import-confirm");
    let _ = model.dispatch("profile-import-confirm");
    assert_eq!(model.pending_len(), 1);
    finish_import_job(&mut model, &services).await;
    let ImportState::Report(report) = &model.profile_import else {
        panic!("missing per-row import report");
    };
    assert_eq!(report.counts(), (1, 2, 1));
    assert!(matches!(report.rows[1].result, ImportResult::Unchecked));
    assert!(matches!(report.rows[2].result, ImportResult::Invalid(_)));
    assert!(matches!(report.rows[3].result, ImportResult::Failed));
    assert_eq!(model.take_pending(), Some(PendingJob::RefreshConnections));
    let saved = services.list_connections().await.unwrap();
    assert_eq!(saved[0].saved.file_path.as_deref(), a.to_str());
    assert!(!a.exists() && !b.exists() && !c.exists(), "import opened a target SQLite database");

    sqlx::query("DROP TRIGGER fail_row").execute(&pool).await.unwrap();
    pool.close().await;
    let _ = model.dispatch("profile-import-close");
    model.queue_profile_preview(ProfileFormat::DBeaver, file);
    finish_import_job(&mut model, &services).await;
    let ImportState::Preview(preview) = &model.profile_import else {
        panic!("missing repeat import preview");
    };
    assert!(preview.rows[0].conflict.is_some());
    assert!(!preview.rows[0].checked);
    let _ = model.dispatch("profile-import-toggle:1");
    let _ = model.dispatch("profile-import-confirm");
    finish_import_job(&mut model, &services).await;
    let ImportState::Report(report) = &model.profile_import else {
        panic!("missing import report on retry");
    };
    assert_eq!(report.counts(), (1, 3, 0));
    assert!(matches!(report.rows[0].result, ImportResult::Conflict(_)));
    assert_eq!(services.list_connections().await.unwrap().len(), 2);
    drop(services);
    let _ = std::fs::remove_dir_all(dir);
}

async fn finish_import_job(model: &mut WorkbenchModel, services: &AppServices) {
    let token = model.begin_owner(&services.tasks, "profile-import");
    let request = request_of(model, token);
    let done = jobs::execute_job(services, request).await;
    apply_done(model, services, "profile-import", done);
    model.finish_job();
}

/// 表 / 结构 / 专用页面也会占用工作项，查询项不一定在索引 0。
fn query_item(model: &mut WorkbenchModel) -> &mut super::model::WorkItem {
    model.tabs.iter_mut().find(|tab| tab.kind.is_query()).expect("query item")
}

#[test]
fn running_tools_block_close_before_uncommitted_cells_and_query_drafts() {
    use crate::app::shell::close::{evaluate, CloseKind};

    let mut model = WorkbenchModel::new(Shell::default());
    assert!(model.dispatch("new-query").is_some());
    query_item(&mut model).draft = "select 1".into();
    model.grid_dirty = true;
    let assert_blocked = |model: &mut WorkbenchModel| {
        assert_eq!(evaluate(model.facts()), CloseKind::BlockedRunning);
        assert!(!model.allow_system_close());
        assert!(model.close_prompt.is_none());
    };

    assert!(model.dispatch("open-exchange").is_some());
    assert!(model.exchange_open);
    model.exchange_running = true;
    assert_blocked(&mut model);
    model.exchange_running = false;

    assert!(model.dispatch("open-redis:cache|缓存|0").is_some());
    assert_eq!(model.shell.page, AppPage::Workspace);
    assert_eq!(model.tool, WorkTool::Redis);
    assert_eq!(model.redis_spec.as_deref(), Some("cache|缓存|0"));
    model.redis_running = true;
    assert_blocked(&mut model);
    model.redis_running = false;

    assert!(model.dispatch("open-mongo:docs|文档").is_some());
    assert_eq!(model.tool, WorkTool::Mongo);
    assert_eq!(model.mongo_spec.as_deref(), Some("docs|文档"));
    model.mongo_running = true;
    assert_blocked(&mut model);
    model.mongo_running = false;

    assert!(model.dispatch("compare").is_some());
    assert_eq!(model.shell.page, AppPage::Compare);
    model.compare_running = true;
    assert_blocked(&mut model);
    model.compare_running = false;

    assert_eq!(evaluate(model.facts()), CloseKind::Confirm { uncommitted: true, draft: true });
    model.grid_dirty = false;
    assert_eq!(evaluate(model.facts()), CloseKind::Confirm { uncommitted: false, draft: true });
    query_item(&mut model).draft.clear();
    model.grid_dirty = true;
    assert_eq!(evaluate(model.facts()), CloseKind::Confirm { uncommitted: true, draft: false });
    model.grid_dirty = false;
    assert_eq!(evaluate(model.facts()), CloseKind::Allow);
}

#[test]
fn batch_close_stops_at_an_uncommitted_item_then_resumes_or_cancels() {
    use crate::app::shell::close::{CloseKind, CloseScope};
    let mut model = WorkbenchModel::new(Shell::default());
    let customers = "notes|笔记|main||customers|sqlite|dev";
    let orders = "notes|笔记|main||orders|sqlite|dev";
    assert!(model.dispatch("new-query").is_some());
    let keep = model.active_tab.clone().expect("query");
    assert!(model.dispatch(&format!("open-table:{customers}")).is_some());
    let uncommitted = model.active_tab.clone().expect("customers");
    assert!(model.dispatch(&format!("open-table:{orders}")).is_some());
    model.tabs.iter_mut().find(|tab| tab.id == uncommitted).unwrap().uncommitted_cells = true;
    model.activate_item(&keep);

    assert!(model.dispatch("tab-close-others").is_some());
    assert_eq!(model.tabs.len(), 3, "确认前不得关闭任何工作项");
    let prompt = model.close_prompt.as_ref().expect("未提交项需要确认");
    assert_eq!(prompt.scope, CloseScope::Tab);
    assert!(matches!(prompt.kind, CloseKind::Confirm { uncommitted: true, draft: false }));
    assert_eq!(prompt.tab_id.as_deref(), Some(uncommitted.as_str()));
    assert_eq!(model.close_batch.len(), 2, "确认后还要继续关闭剩余项");

    assert!(model.dispatch("close-stay").is_some());
    assert!(model.close_prompt.is_none());
    assert!(model.close_batch.is_empty(), "取消后不得残留待关闭队列");
    assert_eq!(model.tabs.len(), 3, "取消后其余工作项必须保留");

    assert!(model.dispatch("tab-close-others").is_some());
    assert!(model.dispatch("close-leave").is_some());
    assert!(model.close_prompt.is_none());
    assert_eq!(model.tabs.len(), 1);
    assert_eq!(model.active_tab.as_deref(), Some(keep.as_str()));
    assert_eq!(model.tool, WorkTool::Query);
}

#[inline(never)]
async fn seven_engines_save(dir: &std::path::Path, services: &Arc<AppServices>, model: &mut WorkbenchModel) -> String {
    for engine in [Engine::Postgres, Engine::Mysql, Engine::Mariadb, Engine::Sqlserver, Engine::Sqlite, Engine::Redis, Engine::Mongodb] {
        let mut draft = if engine == Engine::Postgres { with_tls_ssh(engine) } else { sample_draft(engine) };
        if engine == Engine::Sqlite {
            let file = dir.join("notes.sqlite");
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&file).create_if_missing(true))
                .await
                .unwrap();
            pool.close().await;
            draft.file_path = file.display().to_string();
        }
        model.connections.editor = Some(draft);
        model.connections.secrets = Secrets::default();
        let _ = model.dispatch("conn-save");
        let token = model.prepare_list_token(&services.tasks);
        let request = request_of(model, token);
        let done = jobs::execute_job(services, request).await;
        apply_done(model, services, "connections", done);
    }
    assert_eq!(model.connections.rows.len(), 7, "saved {:?}", model.connections.rows.iter().map(|row| row.saved.engine).collect::<Vec<_>>());
    let postgres_id = model.connections.rows.iter().find(|row| row.saved.engine == Engine::Postgres).unwrap().saved.id.clone();
    model.connections.selected = Some(postgres_id);
    model.connections.edit_selected();
    let edited = model.connections.editor.clone().unwrap();
    assert_eq!(edited.ssh_auth, SshAuthKind::Key);
    assert_eq!(edited.ssh_key, "id_ed25519");
    assert_eq!(edited.ca_mode, CaMode::File);
    assert_eq!(edited.ca_file, "ca.pem");
    assert_eq!(edited.client_cert, "client.pem");
    assert_eq!(edited.client_key, "client.key");
    model.set_field(DraftField::SshPassword, "jump-secret".into());
    assert_eq!(model.connections.editor.as_ref().unwrap().ssh_auth, SshAuthKind::Password);
    assert_eq!(model.connections.editor.as_ref().unwrap().ssh_key, "id_ed25519");
    assert!(!serde_json::to_string(&model.snapshot()).unwrap().contains("jump-secret"));
    model.connections.filter_engine = Some(Engine::Redis);
    assert_eq!(model.connections.filtered().len(), 1);
    model.connections.filter_engine = None;
    model.connections.filter_text = "sample-mysql".into();
    assert_eq!(model.connections.filtered().len(), 1);
    model.connections.filter_text.clear();
    let sqlite_id = model.connections.rows.iter().find(|row| row.saved.engine == Engine::Sqlite).unwrap().saved.id.clone();
    model.connections.selected = Some(sqlite_id.clone());
    model.connections.duplicate_selected();
    let _ = model.dispatch("conn-save");
    let token = model.prepare_list_token(&services.tasks);
    let done = jobs::execute_job(services, request_of(model, token)).await;
    apply_done(model, services, "connections", done);
    assert_eq!(model.connections.rows.len(), 8);
    sqlite_id
}

#[inline(never)]
async fn seven_engines_transfer(dir: &std::path::Path, services: &Arc<AppServices>, model: &mut WorkbenchModel, sqlite_id: &str) {
    model.connections.selected = Some(sqlite_id.to_owned());
    let _ = model.dispatch("conn-connect");
    let token = model.begin_owner(&services.tasks, &crate::app::views::connections::open_owner(sqlite_id));
    let done = jobs::execute_job(services, request_of(model, token)).await;
    apply_done(model, services, "connections", done);
    assert!(matches!(model.connections.status.get(sqlite_id), Some(crate::app::views::connections::LinkStatus::Connected)), "{:?}", model.connections.message_detail);

    let _ = model.dispatch("conn-disconnect");
    let token = model.prepare_list_token(&services.tasks);
    let done = jobs::execute_job(services, request_of(model, token)).await;
    apply_done(model, services, "connections", done);
    assert!(matches!(model.connections.status.get(sqlite_id), Some(crate::app::views::connections::LinkStatus::Disconnected)));
    let _ = model.dispatch("conn-test");
    let token = model.prepare_list_token(&services.tasks);
    let done = jobs::execute_job(services, request_of(model, token)).await;
    apply_done(model, services, "connections", done);
    assert_eq!(model.connections.message_key, Some("connections.editor.test.ok"), "{}", model.connections.message_detail);

    let export = dir.join("connections.json");
    model.export_path = Some(export.display().to_string());
    let _ = model.dispatch("conn-export");
    let token = model.prepare_list_token(&services.tasks);
    let done = jobs::execute_job(services, request_of(model, token)).await;
    apply_done(model, services, "connections", done);
    assert!(export.is_file());
    let blob = std::fs::read_to_string(&export).unwrap();
    assert!(!blob.contains("sshPassphrase"));
    assert!(!blob.to_ascii_lowercase().contains("\"password\""));
    seven_engines_delete(dir, services, model).await;
    seven_engines_sealed(dir, services, model, &export).await;
}

#[inline(never)]
async fn seven_engines_delete(dir: &std::path::Path, services: &Arc<AppServices>, model: &mut WorkbenchModel) {
    let before_delete = model.connections.rows.len();
    model.connections.selected = Some(model.connections.rows[0].saved.id.clone());
    let _ = model.dispatch("conn-delete");
    assert!(model.connections.confirm_delete);
    assert_eq!(model.notice_key, Some("connections.deleteDialog.title"));
    assert_eq!(model.pending_len(), 0);
    let _ = model.dispatch("conn-delete");
    assert_eq!(model.pending_len(), 0, "second click must not delete");
    let _ = model.dispatch("conn-delete-cancel");
    assert!(!model.connections.confirm_delete);
    assert_eq!(services.list_connections().await.unwrap().len(), before_delete);
    let _ = model.dispatch("conn-delete");
    let _ = model.dispatch("conn-delete-confirm");
    let token = model.prepare_list_token(&services.tasks);
    let done = jobs::execute_job(services, request_of(model, token)).await;
    apply_done(model, services, "connections", done);
    assert_eq!(model.connections.rows.len(), before_delete - 1);

    let broken = dir.join("broken.json");
    std::fs::write(&broken, b"{").unwrap();
    let kept = model.connections.rows.len();
    model.import_path = Some(broken.display().to_string());
    model.bundle_passphrase.clear();
    let _ = model.dispatch("conn-import");
    let token = model.prepare_list_token(&services.tasks);
    let done = jobs::execute_job(services, request_of(model, token)).await;
    apply_done(model, services, "connections", done);
    assert_eq!(model.connections.rows.len(), kept);
    assert_eq!(services.list_connections().await.unwrap().len(), kept);
    let skip_file = dir.join("skip.json");
    std::fs::write(&skip_file, r#"{"format":"rillsql-connections","version":1,"connections":[{"name":"跳过我","engine":"oracle"}]}"#).unwrap();
    model.import_path = Some(skip_file.display().to_string());
    let _ = model.dispatch("conn-import");
    let token = model.prepare_list_token(&services.tasks);
    let done = jobs::execute_job(services, request_of(model, token)).await;
    apply_done(model, services, "connections", done);
    assert_eq!(model.connections.rows.len(), kept);
    assert!(!model.import_notes.is_empty(), "{:?}", model.import_notes);
    assert_eq!(model.notice_key, Some("connections.importReport.skippedTitle"));
    // R6：导入后重读分组，恢复的分组与顺序立刻出现在侧栏。
    assert!(matches!(model.take_pending(), Some(PendingJob::RefreshGroups)));
}

#[inline(never)]
async fn seven_engines_sealed(dir: &std::path::Path, services: &Arc<AppServices>, model: &mut WorkbenchModel, export: &std::path::Path) {
    model.bundle_passphrase = "correct-horse".into();
    let secret_export = dir.join("connections.rillsqlcx");
    model.export_path = Some(secret_export.display().to_string());
    let _ = model.dispatch("conn-export");
    let token = model.prepare_list_token(&services.tasks);
    let done = jobs::execute_job(services, request_of(model, token)).await;
    apply_done(model, services, "connections", done);
    let sealed = std::fs::read(&secret_export).unwrap();
    assert!(sealed.starts_with(b"RILLSQLCX1"));
    assert!(!serde_json::to_string(&model.snapshot()).unwrap().contains("correct-horse"));
    let wrong_dir = dir.join("import-wrong");
    std::fs::create_dir_all(&wrong_dir).unwrap();
    let wrong = services_at(&wrong_dir);
    let mut wrong_model = WorkbenchModel::new(Shell::default());
    wrong_model.connections.editor = Some(sample_draft(Engine::Redis));
    let _ = wrong_model.dispatch("conn-save");
    let token = wrong_model.prepare_list_token(&wrong.tasks);
    let done = jobs::execute_job(&wrong, request_of(&mut wrong_model, token)).await;
    apply_done(&mut wrong_model, &wrong, "connections", done);
    assert_eq!(wrong_model.connections.rows.len(), 1);
    wrong_model.import_path = Some(secret_export.display().to_string());
    wrong_model.bundle_passphrase = "not-the-passphrase".into();
    let _ = wrong_model.dispatch("conn-import");
    let token = wrong_model.prepare_list_token(&wrong.tasks);
    let done = jobs::execute_job(&wrong, request_of(&mut wrong_model, token)).await;
    apply_done(&mut wrong_model, &wrong, "connections", done);
    assert_eq!(wrong_model.connections.rows.len(), 1);
    assert_eq!(std::fs::read(&secret_export).unwrap(), sealed);
    let good_dir = dir.join("import-sealed");
    std::fs::create_dir_all(&good_dir).unwrap();
    let good = services_at(&good_dir);
    let mut good_model = WorkbenchModel::new(Shell::default());
    good_model.import_path = Some(secret_export.display().to_string());
    good_model.bundle_passphrase = "correct-horse".into();
    let _ = good_model.dispatch("conn-import");
    let token = good_model.prepare_list_token(&good.tasks);
    let done = jobs::execute_job(&good, request_of(&mut good_model, token)).await;
    apply_done(&mut good_model, &good, "connections", done);
    assert!(good_model.connections.rows.len() >= 7, "{}", good_model.connections.rows.len());
    model.bundle_passphrase.clear();

    let fresh = services_at(&dir.join("import"));
    std::fs::create_dir_all(dir.join("import")).unwrap();
    let mut imported = WorkbenchModel::new(Shell::default());
    imported.import_path = Some(export.display().to_string());
    let _ = imported.dispatch("conn-import");
    let token = imported.prepare_list_token(&fresh.tasks);
    let done = jobs::execute_job(&fresh, request_of(&mut imported, token)).await;
    apply_done(&mut imported, &fresh, "connections", done);
    assert!(imported.connections.rows.len() >= 7, "{}", imported.connections.rows.len());
}

#[inline(never)]
async fn seven_engines_history(services: &Arc<AppServices>, model: &mut WorkbenchModel) {
    let _ = model.dispatch("new-query");
    model.tabs[0].draft = "select 1".into();
    model.history.save_name = "计数".into();
    model.history.section = HistorySection::Saved;
    let before = model.executions;
    let _ = model.dispatch("history-save-named");
    let token = model.begin_owner(&services.tasks, "history");
    let done = jobs::execute_job(services, request_of(model, token)).await;
    apply_done(model, services, "history", done);
    assert_eq!(model.executions, before);
    assert_eq!(model.history.runs.len(), 0);
    assert_eq!(model.history.saved.len(), 1);
    model.history.selected_saved = Some(model.history.saved[0].id.clone());
    let loads = model.loads;
    let _ = model.dispatch("history-load");
    assert_eq!(model.loads, loads + 1);
    assert_eq!(model.executions, before);
    assert_eq!(model.active_tab().unwrap().draft, "select 1");
    assert!(model.active_tab().unwrap().last_executed_sql.is_none());
    assert_eq!(model.welcome.saved(&model.history.saved).len(), 1);
    let welcome_plan = model.welcome.open_saved(&model.history.saved[0], &model.known_ids());
    assert!(!welcome_plan.execute);
    model.apply_load(welcome_plan);
    assert_eq!(model.executions, before);
    assert!(model.active_tab().unwrap().last_executed_sql.is_none());

    model.settings.density = "relaxed".into();
    model.settings.theme = "dark".into();
    model.settings.locale = "en".into();
    model.settings.editor_font = 18;
    model.settings.editor_theme = "warm".into();
    model.settings.apply_shell(&mut model.shell);
    let state = model.snapshot();
    assert!(!serde_json::to_string(&state).unwrap().contains("\"password\""));
    super::model::persist_state(services, &state).await.unwrap();
    let loaded = services.load_state().await.unwrap();
    let mut restored = WorkbenchModel::new(Shell::default());
    restored.apply_settings(&loaded.shell);
    restored.restore_session(&loaded.session);
    assert_eq!(restored.shell.density, crate::app::Density::Relaxed);
    assert_eq!(restored.shell.theme, ThemePreference::Dark);
    assert_eq!(restored.shell.locale, Locale::En);
    assert_eq!(restored.settings.editor_font, 18);
    assert_eq!(restored.settings.editor_theme, "linen");
    assert!(restored.tabs.iter().all(|tab| !tab.uncommitted_cells));

    let stale = model.connections.begin(&services.tasks);
    let current = model.connections.begin(&services.tasks);
    assert!(!model.connections.accept_list(&services.tasks, stale, Vec::new()));
    assert!(model.connections.accept_list(&services.tasks, current, model.connections.rows.clone()));

    let _ = SaveRequest {
        name: "计数".into(),
        sql: "select 1".into(),
        connection_id: String::new(),
        connection_name: String::new(),
        database_name: String::new(),
        engine: String::new(),
    };
    let _ = AppState::new(ShellSettings::default(), SessionState::default());
}

#[tokio::test]
async fn seven_engines_round_trip_without_remote_sockets_and_history_does_not_run() {
    let dir = std::env::temp_dir().join(format!("rillsql-shell-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let services = services_at(&dir);
    let mut model = WorkbenchModel::new(Shell::default());
    let sqlite_id = seven_engines_save(&dir, &services, &mut model).await;
    seven_engines_transfer(&dir, &services, &mut model, &sqlite_id).await;
    seven_engines_history(&services, &mut model).await;
    let _ = std::fs::remove_dir_all(&dir);
}

fn open_workbench(cx: &mut gpui_kit::TestAppContext, services: Arc<AppServices>, boot: bool) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<super::view::Workbench>) {
    open_workbench_sized(cx, services, boot, 1360., 800.)
}

/// 同一套工作台，按指定窗口尺寸打开；紧凑窗口要测真实绘制几何，不能只改模型宽度。
fn open_workbench_sized(
    cx: &mut gpui_kit::TestAppContext,
    services: Arc<AppServices>,
    boot: bool,
    width: f32,
    height: f32,
) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<super::view::Workbench>) {
    // 使用真实 AppServices/Tokio/SQLite 的集成夹具允许真实 I/O 唤醒。
    // 纯模型测试不使用此夹具，仍保留确定性调度检查。
    cx.executor().allow_parking();
    cx.update(gpui_kit::init);
    let (window, view) = cx.update(|cx| {
        let bounds = gpui_kit::Bounds {
            origin: gpui_kit::Point::default(),
            size: gpui_kit::size(gpui_kit::px(width), gpui_kit::px(height)),
        };
        let (window, view) = gpui_kit::open_window(
            gpui_kit::WindowOptions {
                window_bounds: Some(gpui_kit::WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            cx,
            |window, cx| cx.new(|cx| super::view::Workbench::with_services(window, cx, services, boot)),
        )
        .expect("workbench");
        let shell = view.read(cx).shell().clone();
        crate::app::install_workbench_actions(cx, &view);
        crate::app::install_menus(cx, &shell);
        (window, view)
    });
    (window, view)
}

/// ADR-3：查询结果上下文的暂存按页签汇总到关闭守卫；非活动查询页签有未提交也会触发关闭确认，
/// 取消后页签与结果上下文保留，确认后清理该页签快照。
#[gpui_kit::test]
fn inactive_query_tab_uncommitted_triggers_close_confirmation(cx: &mut gpui_kit::TestAppContext) {
    cx.executor().allow_parking();
    let dir = std::env::temp_dir().join(format!("rillsql-shell-query-uncommitted-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (window, view) = open_workbench(cx, services_at(&dir), false);
    let statement = || crate::query::desk::StatementView {
        sql: "SELECT id, name FROM item".to_owned(),
        sent_sql: Some("SELECT id, name FROM item".to_owned()),
        rewrite: None,
        rewrite_anchor: None,
        status: "ok".to_owned(),
        message: String::new(),
        columns: vec!["id".to_owned(), "name".to_owned()],
        rows: vec![
            vec![Some("1".to_owned()), Some("a".to_owned())],
            vec![Some("2".to_owned()), Some("b".to_owned())],
        ],
        truncated: false,
        affected: None,
        elapsed_ms: Some(1),
        error_at: None,
        error_code: None,
        error: None,
        range: None,
        error_mark: None,
        result_set: None,
    };
    let (first, second) = cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.perform("new-query", cx));
        window.render_frame(cx);
        let first = view.read(cx).model.active_tab.clone().expect("第一个查询页签");
        view.update(cx, |view, cx| {
            view.model.set_query_target(&first, Some("notes".into()), Some("笔记".into()), Some("main".into()), Some("sqlite".into()));
            view.settle(cx);
        });
        let query = view.read(cx).query().clone();
        query.update(cx, |pane, cx| {
            pane.plant_run(vec![statement()], cx);
            pane.make_active_result_writable_for_test("id", cx);
            assert!(pane.stage_active_result_cell_for_test(0, 1, "暂存值", cx), "查询结果暂存成功");
        });
        view.update(cx, |view, cx| view.perform("new-query", cx));
        window.render_frame(cx);
        let second = view.read(cx).model.active_tab.clone().expect("第二个查询页签");
        (first, second)
    })
    .unwrap();
    assert_ne!(first, second);
    cx.update(|cx| {
        view.update(cx, |view, _| {
            let first_tab = view.model.tabs.iter().find(|tab| tab.id == first).expect("第一个页签");
            assert!(first_tab.uncommitted_cells, "非活动查询页签的暂存要记到该页签");
            let second_tab = view.model.tabs.iter().find(|tab| tab.id == second).expect("第二个页签");
            assert!(!second_tab.uncommitted_cells, "没有暂存的页签不得误报");
            view.model.request_close_tab(&second);
            assert!(view.model.tabs.iter().all(|tab| tab.id != second), "无未提交的查询页签可直接关闭");
            // 关闭第一个（含非活动暂存）：必须确认；取消后页签与暂存保留。
            view.model.request_close_tab(&first);
            assert!(view.model.tabs.iter().any(|tab| tab.id == first), "含暂存的查询页签关闭前要确认");
            let prompt = view.model.close_prompt.as_ref().expect("关闭确认");
            assert!(matches!(prompt.kind, crate::app::shell::close::CloseKind::Confirm { uncommitted: true, .. }), "{prompt:?}");
            assert_eq!(prompt.tab_id.as_deref(), Some(first.as_str()));
        });
    });
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.perform("close-stay", cx));
        window.render_frame(cx);
    })
    .unwrap();
    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.model.tabs.iter().any(|tab| tab.id == first), "取消后页签保留");
            assert!(view.model.close_prompt.is_none());
        });
    });
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.model.request_close_tab(&first);
            view.perform("close-leave", cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.model.tabs.iter().all(|tab| tab.id != first), "确认后关闭页签");
            assert!(view.model.tabs.iter().all(|tab| !tab.uncommitted_cells));
        });
    });
    let _ = std::fs::remove_dir_all(dir);
}

fn pump_for(
    cx: &mut gpui_kit::TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<super::view::Workbench>,
    limit: std::time::Duration,
    mut ready: impl FnMut(&super::view::Workbench, &gpui_kit::App) -> bool,
) -> bool {
    let deadline = std::time::Instant::now() + limit;
    loop {
        let done = cx.update(|app| ready(view.read(app), app));
        if done {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// 构造一条已读取对象，字段顺序与 TreeObject 一致。
fn tree_object(connection_id: &str, connection_name: &str, engine: &str, database: &str, schema: &str, name: &str, kind: &str) -> crate::query::assist::TreeObject {
    crate::query::assist::TreeObject {
        connection_id: connection_id.to_owned(),
        connection_name: connection_name.to_owned(),
        engine: engine.to_owned(),
        database: database.to_owned(),
        schema: schema.to_owned(),
        name: name.to_owned(),
        kind: kind.to_owned(),
    }
}

fn history_run(id: &str, sql: &str, connection: &str, status: &str) -> HistoryEntry {
    HistoryEntry {
        id: id.into(),
        sql: sql.into(),
        connection_id: connection.into(),
        connection_name: format!("conn-{connection}"),
        database_name: "app".into(),
        engine: "postgres".into(),
        started_at: "2026-11-07T08:00:00Z".into(),
        finished_at: None,
        status: status.into(),
        elapsed_ms: Some(12),
        summary: "1 行".into(),
    }
}

#[test]
fn history_search_filter_preview_copy_delete_and_clear_are_reversible() {
    let mut model = WorkbenchModel::new(Shell::default());
    model.shell.page = AppPage::History;
    model.history.runs = vec![
        history_run("a", "select 1", "live", "ok"),
        history_run("b", "select 2", "live", "error"),
        history_run("c", "delete from t", "other", "ok"),
    ];
    assert_eq!(model.history.runs_phase(), ListPhase::Rows);

    model.set_field(DraftField::HistorySearch, "select".into());
    assert_eq!(model.history.filtered_runs().len(), 2);
    model.set_field(DraftField::HistorySearch, "missing".into());
    assert_eq!(model.history.runs_phase(), ListPhase::NoMatch);
    let _ = model.dispatch("history-filter-reset");
    assert!(model.history.filter_text.is_empty());
    assert_eq!(model.history.runs_phase(), ListPhase::Rows);

    let _ = model.dispatch("history-status-failed");
    assert_eq!(model.history.filter_status, "failed");
    assert_eq!(model.history.filtered_runs().len(), 1);
    let _ = model.dispatch("history-status-ok");
    assert_eq!(model.history.filtered_runs().len(), 2);
    let _ = model.dispatch("history-status-all");
    assert!(model.history.filter_status.is_empty());

    model.history.selected_run = Some("c".into());
    let _ = model.dispatch("history-filter-connection");
    assert_eq!(model.history.filter_connection, "other");
    assert_eq!(model.history.filtered_runs().len(), 1);
    let _ = model.dispatch("history-filter-reset");
    assert_eq!(model.history.filtered_runs().len(), 3);

    model.history.selected_run = Some("a".into());
    model.history.preview_open = false;
    let _ = model.dispatch("history-detail");
    assert!(model.history.preview_open);
    let plan = model.history.preview_plan(&model.known_ids()).expect("preview");
    assert_eq!(plan.sql, "select 1");
    assert!(!plan.execute);
    let _ = model.dispatch("history-preview-close");
    assert!(!model.history.preview_open);

    let _ = model.dispatch("history-copy");
    assert_eq!(model.copied, "select 1");

    let _ = model.dispatch("history-clear");
    assert!(model.history.confirm_clear);
    assert_eq!(model.notice_key, Some("history.page.clearConfirm"));
    assert_eq!(model.pending_len(), 0);
    let _ = model.dispatch("history-clear-cancel");
    assert!(!model.history.confirm_clear);
    let _ = model.dispatch("history-clear");
    let _ = model.dispatch("history-clear");
    assert!(!model.history.confirm_clear);
    assert_eq!(model.take_pending(), Some(PendingJob::ClearHistory));

    model.history.runs.clear();
    let _ = model.dispatch("history-clear");
    assert_eq!(model.notice_key, Some("ui.history.empty"));
    assert_eq!(model.pending_len(), 0);

    model.history.runs = vec![history_run("gone", "select 42", "deleted", "ok")];
    model.history.selected_run = Some("gone".into());
    let loads = model.loads;
    let _ = model.dispatch("history-load");
    assert_eq!(model.loads, loads + 1);
    let tab = model.active_tab().expect("loaded query");
    assert_eq!(tab.draft, "select 42");
    assert_eq!(tab.connection_id, None);
    assert_eq!(model.notice_key, Some("history.plan.deletedNotice"));
    assert_eq!(model.history.selected_run.as_deref(), Some("gone"));

    model.history.selected_run = None;
    let _ = model.dispatch("history-delete");
    assert_eq!(model.notice_key, Some("ui.history.delete"));
    assert_eq!(model.pending_len(), 0);
}

/// 历史页键盘：方向键只在筛选后的可见行里走，回车载入编辑器但绝不执行，Delete 走删除确认。
#[gpui_kit::test]
fn history_virtual_list_reveals_filtered_tail_and_copies_the_full_sql(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rillsql-history-scroll-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (window, view) = open_workbench(cx, services_at(&dir), false);
    let long_sql = format!("select '{}' as tail", "表".repeat(400));
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.model.shell.page = AppPage::History;
            let entries = (0..450)
                .map(|i| {
                    let sql = if i == 448 { long_sql.as_str() } else if i % 2 == 0 { "select 'tail'" } else { "select 'other'" };
                    history_run(&format!("row-{i}"), sql, "live", "ok")
                })
                .collect();
            view.model.history.apply_list(entries, Vec::new());
            view.model.history.filter_text = "tail".to_owned();
            view.model.history.selected_run = Some("row-0".into());
        })
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let focus = view.read(cx).focus.clone();
        window.focus(&focus, cx);
        window.render_frame(cx);
        assert!(window.find("run-row-0").visible());
        assert!(window.try_find("run-row-448").is_none());
        window.press("end", cx);
        window.render_frame(cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).model.history.selected_run.as_deref(), Some("row-448"));
        assert!(window.find("run-row-448").visible());
        window.press(if cfg!(target_os = "macos") { "cmd-c" } else { "ctrl-c" }, cx);
        assert_eq!(view.read(cx).model.copied, long_sql);
        window.press("home", cx);
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(window.find("run-row-0").visible());
    }).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn history_keyboard_walks_rows_and_enter_only_loads(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rillsql-history-keys-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (window, view) = open_workbench(cx, services_at(&dir), false);
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.model.shell.page = AppPage::History;
            view.model.history.apply_list(
                vec![
                    history_run("a", "select 1", "live", "ok"),
                    history_run("b", "select 2", "live", "error"),
                    history_run("c", "select 3", "live", "ok"),
                ],
                Vec::new(),
            );
            view.model.history.selected_run = Some("a".into());
        })
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let focus = view.read(cx).focus.clone();
        window.focus(&focus, cx);
        window.render_frame(cx);
        window.press("down", cx);
        assert_eq!(view.read(cx).model.history.selected_run.as_deref(), Some("b"), "下移一行");
        window.press("end", cx);
        assert_eq!(view.read(cx).model.history.selected_run.as_deref(), Some("c"), "End 到末行");
        window.press("home", cx);
        assert_eq!(view.read(cx).model.history.selected_run.as_deref(), Some("a"), "Home 回首行");
        // R13：列表里 ⌘C（其他平台 Ctrl+C）复制选中条目的 SQL。
        window.press(if cfg!(target_os = "macos") { "cmd-c" } else { "ctrl-c" }, cx);
        assert_eq!(view.read(cx).model.copied, "select 1", "⌘C 复制选中条目的 SQL");
        // Delete 与行上的删除按钮同一条命令：保存的查询先开确认层，不直接删；
        // 表格的标记删除只属于网格，不能在历史页里累计。
        view.update(cx, |view, _| {
            view.model.history.section = HistorySection::Saved;
            view.model.history.saved = vec![crate::query::SavedQuery {
                id: "s1".into(),
                name: "计数".into(),
                sql: "select 1".into(),
                connection_id: "live".into(),
                connection_name: "conn-live".into(),
                database_name: "app".into(),
                engine: "postgres".into(),
                updated_at: "2026-11-07T00:00:00Z".into(),
            }];
            view.model.history.selected_saved = Some("s1".into());
        });
        let marked = view.read(cx).model.shell.marked_delete;
        window.render_frame(cx);
        window.press("delete", cx);
        assert!(view.read(cx).model.history.confirm_delete, "Delete 先开确认层");
        assert_eq!(view.read(cx).model.shell.marked_delete, marked, "历史页的 Delete 不再冒充网格标记删除");
        view.update(cx, |view, cx| view.perform("saved-delete-cancel", cx));
        // 装了键位绑定时 Delete 以动作进来，落到同一条删除命令。
        view.update(cx, |view, cx| view.perform("mark-delete", cx));
        assert!(view.read(cx).model.history.confirm_delete, "动作入口同样落到删除确认");
        assert_eq!(view.read(cx).model.shell.marked_delete, marked, "动作入口也不累计网格指标");
        view.update(cx, |view, cx| view.perform("saved-delete-cancel", cx));
        view.update(cx, |view, _| {
            view.model.history.section = HistorySection::Runs;
            view.model.history.saved.clear();
            view.model.history.selected_saved = None;
            view.model.history.selected_run = Some("a".into());
        });

        let executions = view.read(cx).model.executions;
        let loads = view.read(cx).model.loads;
        window.press("enter", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).model.loads, loads + 1, "回车只载入");
        assert_eq!(view.read(cx).model.executions, executions, "载入不得执行 SQL");
        assert_eq!(view.read(cx).model.active_tab().map(|tab| tab.draft.as_str()), Some("select 1"));
    })
    .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 两页在浅/深色 × 紧凑/标准 × 1360/900/640 下的可测几何：行高随密度变化、
/// 页面不出窗口、设置导航在窄宽折到表单上方。
#[gpui_kit::test]
fn history_and_settings_geometry_holds_in_both_themes_densities_and_three_widths(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rillsql-history-geometry-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for width in [1360f32, 900., 640.] {
        let (window, view) = open_workbench_sized(cx, services_at(&dir), false, width, 800.);
        let mut history_rows = Vec::new();
        let mut appearance_cards = Vec::new();
        for density in [Density::Compact, Density::Standard] {
            for theme in [ThemePreference::Light, ThemePreference::Dark] {
                cx.update(|cx| {
                    view.update(cx, |view, _| {
                        view.model.shell.density = density;
                        view.model.shell.theme = theme;
                        view.model.shell.page = AppPage::History;
                        view.model.history.section = HistorySection::Runs;
                        view.model.history.apply_list(
                            vec![history_run("a", "select 1", "live", "ok"), history_run("b", "select 2", "live", "error")],
                            Vec::new(),
                        );
                        view.model.history.selected_run = Some("a".into());
                        view.model.history.preview_open = false;
                    })
                });
                cx.update_window(window, |_, window, cx| {
                    window.render_frame(cx);
                    let row = window.find("run-a").bounds();
                    assert!(
                        f32::from(row.origin.x) >= -0.5 && f32::from(row.right()) <= width + 0.5,
                        "{width} {density:?} {theme:?}: 历史行不出窗口"
                    );
                    history_rows.push(f32::from(row.size.height));
                })
                .unwrap();
            }
            // 设置页：同一窗口切到设置，量分区导航与外观卡片。
            cx.update(|cx| view.update(cx, |view, cx| view.perform("settings", cx)));
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                let nav = window.find("settings-nav").bounds();
                let form = window.find("settings-form").bounds();
                let card = window.find("settings-group-appearance").bounds();
                assert!(f32::from(nav.right()) <= width + 0.5, "{width}: 导航不出窗口");
                assert!(f32::from(form.right()) <= width + 0.5, "{width}: 表单不出窗口");
                assert!(f32::from(card.right()) <= width + 0.5, "{width}: 设置卡片不出窗口");
                if width >= 900. {
                    assert!((f32::from(nav.size.width) - 180.).abs() < 0.5, "{width}: 宽窗口导航固定 180，实际 {}", f32::from(nav.size.width));
                    assert!(f32::from(nav.origin.x) < f32::from(form.origin.x), "{width}: 导航在表单左侧");
                } else {
                    assert!(f32::from(nav.size.height) < 60., "{width}: 窄窗口导航折成一行，高 {}", f32::from(nav.size.height));
                    assert!(f32::from(nav.origin.y) < f32::from(form.origin.y), "{width}: 窄窗口导航在表单上方");
                }
                appearance_cards.push(f32::from(card.size.height));
            })
            .unwrap();
        }
        assert_eq!(history_rows.len(), 4);
        // 放得下时一行排完，放不下时两行；行高只跟密度走（列表行高 26 / 32）。
        let expected = if width >= 900. { [30., 36.] } else { [48., 60.] };
        assert!((history_rows[0] - expected[0]).abs() < 0.5, "{width}: 紧凑历史行 {}，实际 {:?}", expected[0], history_rows);
        assert!((history_rows[2] - expected[1]).abs() < 0.5, "{width}: 标准历史行 {}，实际 {:?}", expected[1], history_rows);
        assert!(history_rows[0] == history_rows[1] && history_rows[2] == history_rows[3], "{width}: 主题不改变行高");
        // 三行设置：两种密度只差控件高 26→30，三行共 12。
        assert!((appearance_cards[0] - 169.).abs() < 0.5, "{width}: 紧凑外观分组 169，实际 {:?}", appearance_cards);
        assert!((appearance_cards[1] - 181.).abs() < 0.5, "{width}: 标准外观分组 181，实际 {:?}", appearance_cards);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn same_named_objects_in_two_connections_never_cross_targets() {
    let mut model = WorkbenchModel::new(Shell::default());
    let left = tree_object("c1", "销售库", "postgres", "shop", "public", "orders", "table");
    let right = tree_object("c2", "仓库库", "postgres", "shop", "public", "orders", "table");
    assert!(model.set_catalog(&[left.clone(), right.clone()], ""));

    // 环境只用于展示，不作为身份；这里按目录条目实际生成的规格比较。
    let left_spec = crate::app::views::query::object_spec(&left, "");
    let right_spec = crate::app::views::query::object_spec(&right, "");
    assert_ne!(left_spec, right_spec, "同名表在两个连接下必须是两个目标");

    // 同名对象仍可通过各自完整目标打开（命令面板 All 的本地索引或直接目标命令）；
    // 这里用同一打开命令验证身份不串。
    assert!(model.dispatch(&format!("open-table:{left_spec}")).is_some());
    assert!(model.dispatch(&format!("open-table:{right_spec}")).is_some());
    assert_eq!(model.tabs.len(), 2, "不同目标必须是两个工作项");
    assert_eq!(model.tabs[0].connection_id.as_deref(), Some("c1"));
    assert_eq!(model.tabs[1].connection_id.as_deref(), Some("c2"));

    // 对象树的“打开数据”只看选中的那个对象。
    model.object_spec = Some(right_spec.clone());
    assert!(model.dispatch("tree-open-data").is_some());
    assert_eq!(model.active_tab().unwrap().connection_id.as_deref(), Some("c2"), "同名对象不能串到另一个连接");
    model.object_spec = Some(left_spec.clone());
    assert!(model.dispatch("tree-open-data").is_some());
    assert_eq!(model.active_tab().unwrap().connection_id.as_deref(), Some("c1"));

    // 结构项也按完整目标去重：两边各一份，不共用另一边的结构页。
    assert!(model.dispatch(&format!("open-structure-for:{left_spec}")).is_some());
    assert!(model.dispatch(&format!("open-structure-for:{right_spec}")).is_some());
    let structures: Vec<_> = model.tabs.iter().filter(|tab| tab.kind == WorkItemKind::Structure).collect();
    assert_eq!(structures.len(), 2, "同名对象的结构项必须分开");
    assert_ne!(structures[0].spec, structures[1].spec);

    // 对象动作不再按“连接:对象名”反查：复制全名给限定名，而不是连接 id。
    model.object_spec = Some(left_spec);
    assert!(model.dispatch("tree-copy-name").is_some());
    assert_eq!(model.copied, "public.orders");
    // 生成到新查询只写草稿、带上该对象的目标，不执行。
    model.object_spec = Some(right_spec.clone());
    assert!(model.dispatch("tree-select-sql").is_some());
    let tab = model.active_tab().unwrap();
    assert_eq!(tab.kind, WorkItemKind::Query);
    assert_eq!(tab.connection_id.as_deref(), Some("c2"));
    assert_eq!(tab.database.as_deref(), Some("shop"));
    assert!(tab.draft.to_lowercase().contains("orders"), "{}", tab.draft);
    assert_eq!(model.executions, 0, "生成查询不执行");

    // 对象菜单的导入导出以所选对象为准：先打开该对象，再打开抽屉。
    model.exchange_open = false;
    model.object_spec = Some(right_spec.clone());
    assert!(model.dispatch("exchange-object").is_some());
    assert_eq!(model.active_tab().unwrap().kind, WorkItemKind::Table);
    assert_eq!(model.active_tab().unwrap().spec.as_deref(), Some(right_spec.as_str()));
    assert_eq!(model.active_tab().unwrap().connection_id.as_deref(), Some("c2"));
    assert!(model.exchange_open, "来源就是所选对象时才打开抽屉");
    // 没有对象上下文：说明缺什么，抽屉保持关闭。
    model.exchange_open = false;
    model.object_spec = None;
    assert!(model.dispatch("exchange-object").is_some());
    assert!(!model.exchange_open);
    assert_eq!(model.notice_key, Some("shell.tabs.needObject"));
}

// ------------------------------------------------------------ 目录层级（T2）

fn nav_connection(engine: Engine, id: &str, name: &str, databases: Vec<crate::catalog::model::DatabaseNode>) -> crate::catalog::NavConnection {
    let mut connection = crate::catalog::NavConnection::new(id, name, engine, crate::catalog::model::ConnStatus::Connected);
    connection.databases = databases;
    connection
}

fn nav_database(name: &str, objects: Vec<crate::catalog::model::ObjectRow>) -> crate::catalog::model::DatabaseNode {
    let total = objects.len();
    crate::catalog::model::DatabaseNode {
        name: name.to_owned(),
        schemas: vec![crate::catalog::model::SchemaNode {
            name: if name == "shop" { "public".to_owned() } else { String::new() },
            objects,
            total,
            error: None,
            kind_reports: Vec::new(),
        }],
        error: None,
    }
}

fn nav_id(connection: &str, database: &str, schema: &str, object: &crate::catalog::model::ObjectRow) -> String {
    crate::catalog::hierarchy::object_node_id(connection, database, schema, object)
}

/// 一条真实 SQLite 连接（items.sqlite：表 item 与列 id/label）的工作台，供目录树渲染测试共用。
fn sqlite_notes_workbench(
    cx: &mut gpui_kit::TestAppContext,
    boot: bool,
) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<super::view::Workbench>, std::path::PathBuf) {
    sqlite_notes_workbench_sized(cx, boot, 1360., 800.)
}

/// 同 `sqlite_notes_workbench`，按指定窗口尺寸打开（窄宽要测真实的覆盖式侧栏）。
fn sqlite_notes_workbench_sized(
    cx: &mut gpui_kit::TestAppContext,
    boot: bool,
    width: f32,
    height: f32,
) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<super::view::Workbench>, std::path::PathBuf) {
    cx.executor().allow_parking();
    let dir = std::env::temp_dir().join(format!("rillsql-shell-nav-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let database = dir.join("items.sqlite");
    let config_dir = dir.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = crate::app::shell::jobs::runtime();
        runtime.block_on(async move {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
                .await
                .unwrap();
            sqlx::query("CREATE TABLE item (id INTEGER PRIMARY KEY, label TEXT NOT NULL)")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("CREATE INDEX item_label ON item (label)").execute(&pool).await.unwrap();
            pool.close().await;
            let services = Arc::new(AppServices::new(Arc::new(Service::new_for_test(config_dir.join("connections.sqlite")))));
            services.connections.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
            let _ = tx.send(services);
        });
    });
    let services = rx.recv_timeout(std::time::Duration::from_secs(120)).expect("sqlite setup");
    let (window, view) = open_workbench_sized(cx, services, boot, width, height);
    (window, view, dir)
}

/// 启动后的外壳要同时读到连接列表和目录对象，资源管理器才会真的画出行。
fn wait_for_shell_ready(
    cx: &mut gpui_kit::TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<super::view::Workbench>,
) {
    let started = std::time::Instant::now();
    while started.elapsed() < std::time::Duration::from_secs(30) {
        cx.run_until_parked();
        let _ = cx.update_window(window, |_, window, cx| window.render_frame(cx));
        let ready = cx.update(|cx| {
            let view = view.read(cx);
            !view.model.connections.rows.is_empty()
                && view
                    .model
                    .nav
                    .nodes()
                    .any(|node| node.kind == crate::catalog::hierarchy::NavKind::Object && node.name == "item")
        });
        if ready {
            return;
        }
        std::thread::park_timeout(std::time::Duration::from_millis(25));
    }
    panic!("外壳没有在超时内读到连接与对象");
}

fn wait_for_nav_object(
    cx: &mut gpui_kit::TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<super::view::Workbench>,
    name: &str,
) -> String {
    let started = std::time::Instant::now();
    while started.elapsed() < std::time::Duration::from_secs(30) {
        cx.run_until_parked();
        let _ = cx.update_window(window, |_, window, cx| window.render_frame(cx));
        let found = cx.update(|cx| {
            view.read(cx)
                .model
                .nav
                .nodes()
                .find(|node| node.kind == crate::catalog::hierarchy::NavKind::Object && node.name == name)
                .map(|node| node.id.clone())
        });
        if let Some(id) = found {
            let _ = cx.update_window(window, |_, _, cx| {
                view.update(cx, |view, cx| {
                    let connection = crate::catalog::hierarchy::connection_node_id("notes");
                    view.perform(&format!("nav-toggle:{connection}"), cx);
                });
            });
            return id;
        }
        std::thread::park_timeout(std::time::Duration::from_millis(25));
    }
    String::new()
}


fn sqlite_exec_on_file(path: &std::path::Path, sql: &'static str) {
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async move {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(
                    sqlx::sqlite::SqliteConnectOptions::new()
                        .filename(&path)
                        .busy_timeout(std::time::Duration::from_secs(10)),
                )
                .await
                .expect("connect");
            sqlx::query(sql).execute(&pool).await.expect("execute");
            pool.close().await;
        });
    })
    .join()
    .expect("sqlite thread");
}

/// 语言、主题和密度切换后，已创建的输入框、对象树和命令面板立即跟着变，不需要重开窗口。
#[gpui_kit::test]
fn locale_theme_and_density_refresh_existing_inputs_tree_and_palette(cx: &mut gpui_kit::TestAppContext) {
    // 渲染会把模型语言写进进程级界面语言；用例结束（含 panic）时恢复成默认中文。
    let _interface_locale = InterfaceLocaleGuard::acquire();
    use crate::catalog::hierarchy::{database_node_id, group_node_id, schema_node_id};
    use crate::catalog::model::{ObjectKind, ObjectRow};
    use gpui_kit::component::ActiveTheme as _;

    // 同上：进程级 runtime 上的收尾任务不该被当成本例的不确定性。
    cx.executor().allow_parking();
    let dir = std::env::temp_dir().join(format!("rillsql-shell-refresh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (window, view) = open_workbench_sized(cx, services_at(&dir), false, 900., 900.);
    let group = group_node_id("pg", "shop", "public", ObjectKind::Table);
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            let orders = ObjectRow::table("orders", Some(1));
            let connection = nav_connection(Engine::Postgres, "pg", "销售库", vec![nav_database("shop", vec![orders])]);
            // 对象树只属于工作台页：先切页面，再挂上假连接，免得页面切换把树刷掉。
            view.perform("activity-workspace", cx);
            assert!(view.model.shell.sidebar_open, "工作台页要有资源管理器");
            // 资源管理器只在保存过的连接且连接成功时画树：假连接也要走同一条入口。
            view.model.connections.rows.push(ConnectionRecord {
                saved: SavedConnection {
                    id: "pg".into(),
                    name: "销售库".into(),
                    engine: Engine::Postgres,
                    env: "dev".into(),
                    host: Some("localhost".into()),
                    port: Some(5432),
                    database: Some("shop".into()),
                    username: Some("reader".into()),
                    file_path: None,
                    replica_set: None,
                    tls: None,
                    ssh: None,
                    password_saved: false,
                    ssh_password_saved: false,
                    read_only: false,
                },
                ssh_host_key: None,
            });
            view.model.apply_navigation(&[connection], false);
            view.model
                .connections
                .status
                .insert("pg".to_owned(), crate::app::views::connections::LinkStatus::Connected);
            // 连接行自己先展开，库/模式按用户点击的同一批命令展开。
            view.model.expand_nav_connection("pg");
            for id in [database_node_id("pg", "shop"), schema_node_id("pg", "shop", "public")] {
                assert!(
                    view.model.dispatch(&format!("nav-toggle:{id}")).is_some(),
                    "{id} 没有接受展开命令"
                );
            }
            assert!(view.model.nav.node(&group).is_some(), "种类分组应在树上");
            cx.notify();
        });
    });
    let (zh_label, zh_placeholder, zh_height) = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let row = window.find(gpui_kit::SharedString::from(format!("nav-{group}")));
            (
                row.label().map(str::to_owned),
                window.find("field-ObjectSearch").label().map(str::to_owned),
                f32::from(row.bounds().size.height),
            )
        })
        .unwrap();
    assert!(zh_label.as_deref().is_some_and(|text| !text.is_empty() && text != "catalog.kind.table"), "分组标签要显示当前语言：{zh_label:?}");
    assert!(zh_placeholder.as_deref().is_some_and(|text| !text.is_empty()), "筛选框要有当前语言的可读名称");

    cx.update(|cx| view.update(cx, |view, cx| view.perform("locale-en", cx)));
    let (en_label, en_placeholder) = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            (
                window.find(gpui_kit::SharedString::from(format!("nav-{group}"))).label().map(str::to_owned),
                window.find("field-ObjectSearch").label().map(str::to_owned),
            )
        })
        .unwrap();
    assert_ne!(zh_label, en_label, "切换语言后已展开的树标签必须重画");
    assert_ne!(zh_placeholder, en_placeholder, "已创建输入框的占位文案必须更新");
    assert!(
        en_label
            .as_deref()
            .is_some_and(|text| !text.chars().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch))),
        "英文树标签残留中文：{en_label:?}"
    );

    // 命令面板打开后切语言，已有面板条目也立即换文案。
    cx.update(|cx| view.update(cx, |view, cx| view.perform("command-palette", cx)));
    let (palette_en, dark_before) = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            (window.find("pal-0").label().map(str::to_owned), cx.theme().is_dark())
        })
        .unwrap();
    cx.update(|cx| view.update(cx, |view, cx| view.perform("locale-zh", cx)));
    let palette_zh = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.find("pal-0").label().map(str::to_owned)
        })
        .unwrap();
    assert_ne!(palette_en, palette_zh, "已打开的命令面板条目要跟着语言更新");
    assert!(!dark_before);
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.model.shell.close_overlay();
            view.perform("theme-dark", cx);
        })
    });
    let dark = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            cx.theme().is_dark()
        })
        .unwrap();
    assert!(dark, "theme-dark 要立即作用到已渲染界面");
    // 新安装默认标准；切到紧凑后已有树行变矮（树 28 -> 23）。
    cx.update(|cx| view.update(cx, |view, cx| view.perform("density-compact", cx)));
    let compact_height = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            f32::from(window.find(gpui_kit::SharedString::from(format!("nav-{group}"))).bounds().size.height)
        })
        .unwrap();
    assert!(compact_height < zh_height, "密度切换要改变已有树行高度：{zh_height} -> {compact_height}");
    let _ = std::fs::remove_dir_all(&dir);
}


// ------------------------------------------------------------ 对象树 DDL / 刷新 / 模板 / 危险操作（T2）

fn pg_saved(id: &str, env: &str) -> ConnectionRecord {
    ConnectionRecord {
        saved: SavedConnection {
            id: id.into(),
            name: "销售库".into(),
            engine: Engine::Postgres,
            env: env.into(),
            host: Some("localhost".into()),
            port: Some(5432),
            database: Some("shop".into()),
            username: Some("reader".into()),
            file_path: None,
            replica_set: None,
            tls: None,
            ssh: None,
            password_saved: false,
            ssh_password_saved: false,
            read_only: false,
        },
        ssh_host_key: None,
    }
}

fn pg_orders_model() -> (WorkbenchModel, String) {
    use crate::catalog::model::ObjectRow;
    let orders = ObjectRow::table("orders", Some(2));
    let pg = nav_connection(Engine::Postgres, "pg", "销售库", vec![nav_database("shop", vec![orders.clone(), ObjectRow::view("recent")])]);
    let mut model = WorkbenchModel::new(Shell::default());
    model.apply_navigation(&[pg], false);
    (model, nav_id("pg", "shop", "public", &orders))
}

/// 危险操作：生产（按 tone，自建标签也算）要输对名字；第一次点执行只待确认；取消不发语句；
/// 失败保留树并显示原因；迟到的旧结果被丢弃。
#[test]
fn danger_confirm_layer_gates_prod_by_tone_and_keeps_the_tree_on_failure() {
    use crate::app::shell::danger::DangerStep;
    use crate::connections::model::EnvTag;
    use crate::ddl::{DdlEngine, Snapshot};
    let (mut model, orders) = pg_orders_model();
    model.connections.rows.push(pg_saved("pg", "live"));
    let tags = vec![EnvTag { id: "live".into(), label: "线上".into(), tone: "prod".into(), position: 9 }];
    let plan_for = |model: &WorkbenchModel| {
        let prompt = model.danger.as_ref().unwrap();
        let mut snapshot = Snapshot::bare(DdlEngine::Postgres, "shop", "public", "orders");
        snapshot.kind = "table".to_owned();
        crate::ddl::preview_plan(&snapshot, &prompt.action())
    };

    // 取消：不发送任何语句。
    assert!(model.open_nav_menu(&orders));
    let _ = model.dispatch("tree-drop-object");
    let (step, _) = model.take_danger_request().expect("打开即预览");
    assert_eq!(step, DangerStep::Preview);
    let _ = model.dispatch("danger-cancel");
    assert!(model.danger.is_none());
    assert!(model.take_danger_request().is_none());

    assert!(model.open_nav_menu(&orders));
    let _ = model.dispatch("tree-drop-object");
    let (_, prompt) = model.take_danger_request().unwrap();
    let plan = plan_for(&model);
    model.danger_planned(prompt.epoch, Some(tags.clone()), Ok(plan));
    let current = model.danger.as_ref().unwrap();
    assert!(current.prod, "自建标签 tone=prod 也按生产处理");
    assert_eq!(current.env_label, "线上");
    assert!(current.confirmed_sql().iter().any(|sql| sql.contains("DROP TABLE")));
    // 名字不对：执行不可用，点了也不待确认。
    let _ = model.dispatch("danger-execute");
    assert!(!model.danger.as_ref().unwrap().armed);
    model.set_field(DraftField::DangerConfirm, "order".into());
    let _ = model.dispatch("danger-execute");
    assert!(!model.danger.as_ref().unwrap().armed);
    model.set_field(DraftField::DangerConfirm, "orders".into());
    let _ = model.dispatch("danger-execute");
    assert!(model.danger.as_ref().unwrap().armed, "第一次只待确认");
    assert!(model.take_danger_request().is_none(), "第一次不发送语句");
    let _ = model.dispatch("danger-execute");
    let (step, prompt) = model.take_danger_request().expect("第二次执行");
    assert_eq!(step, DangerStep::Execute);

    // 失败：树不变，原因留在确认层，不刷新树。
    assert!(!model.danger_finished(prompt.epoch, Err("permission denied for table orders".into())));
    assert!(model.nav.node(&orders).is_some_and(|node| !node.stale), "失败不显示为已删除");
    assert_eq!(model.danger.as_ref().unwrap().error.as_deref(), Some("permission denied for table orders"));
    assert!(model.take_nav_request().is_none(), "失败不刷新树");

    // 迟到的旧结果不作用到当前确认层。
    assert!(!model.danger_finished(prompt.epoch.wrapping_sub(1), Err("旧结果".into())));
    assert_eq!(model.danger.as_ref().unwrap().error.as_deref(), Some("permission denied for table orders"));

    // 一条语句都没执行的回执不算成功，树不动。
    let _ = model.dispatch("danger-execute");
    let _ = model.dispatch("danger-execute");
    let (_, prompt) = model.take_danger_request().expect("重试执行");
    let receipt = crate::ddl::Receipt { blocked: Vec::new(), rule: String::new(), steps: Vec::new(), target: String::new(), rebuild: false, ..Default::default() };
    assert!(!model.danger_finished(prompt.epoch, Ok(receipt)));
    assert!(model.nav.node(&orders).is_some());

    // 非生产（dev tone）不需要输入名字；Esc/遮罩关闭等同取消。
    let (mut dev, orders) = pg_orders_model();
    dev.connections.rows.push(pg_saved("pg", "dev"));
    assert!(dev.open_nav_menu(&orders));
    let _ = dev.dispatch("tree-truncate-table");
    let (_, prompt) = dev.take_danger_request().unwrap();
    let plan = plan_for(&dev);
    dev.danger_planned(prompt.epoch, Some(vec![EnvTag { id: "dev".into(), label: "开发".into(), tone: "dev".into(), position: 0 }]), Ok(plan));
    assert!(!dev.danger.as_ref().unwrap().prod);
    assert!(dev.danger.as_ref().unwrap().execute_ready());
    dev.menu = None;
    let _ = dev.dismiss();
    assert!(dev.danger.is_none());
    assert!(dev.take_danger_request().is_none());
}

/// 等工作台满足条件；后台读取在 tokio 上完成，渲染循环负责把请求发出去并回填。
fn pump_until(
    cx: &mut gpui_kit::TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<super::view::Workbench>,
    done: impl Fn(&super::view::Workbench, &gpui_kit::App) -> bool,
) -> bool {
    let started = std::time::Instant::now();
    while started.elapsed() < std::time::Duration::from_secs(30) {
        cx.run_until_parked();
        let _ = cx.update_window(window, |_, window, cx| window.render_frame(cx));
        if cx.update(|cx| done(view.read(cx), cx)) {
            return true;
        }
        std::thread::park_timeout(std::time::Duration::from_millis(20));
    }
    false
}

/// 真实 SQLite：查看 DDL 的文本含全部列名，复制后剪贴板与查看器一致；
/// 删除表经确认层两次点击后执行，表从树上消失；结构页删表成功后树也去掉它。
#[gpui_kit::test]
fn sqlite_tree_ddl_viewer_and_drop_go_through_the_confirm_layer(cx: &mut gpui_kit::TestAppContext) {
    // 渲染会把模型语言写进进程级界面语言；用例结束（含 panic）时恢复成默认中文。
    let _interface_locale = InterfaceLocaleGuard::acquire();
    let (window, view, dir) = sqlite_notes_workbench(cx, true);
    wait_for_shell_ready(cx, window, &view);
    let database = dir.join("items.sqlite");
    sqlite_exec_on_file(&database, "CREATE TABLE scratch (id INTEGER PRIMARY KEY, body TEXT)");
    sqlite_exec_on_file(&database, "CREATE TABLE doomed (id INTEGER PRIMARY KEY)");
    cx.update_window(window, |_, _, cx| view.update(cx, |view, cx| view.perform("refresh-tree", cx))).unwrap();
    let item = wait_for_nav_object(cx, window, &view, "item");
    let scratch = wait_for_nav_object(cx, window, &view, "scratch");
    let doomed = wait_for_nav_object(cx, window, &view, "doomed");

    // 查看 DDL → 查看器文本含全部列名 → 复制后剪贴板一致。
    cx.update_window(window, |_, _, cx| {
        view.update(cx, |view, cx| {
            assert!(view.model.open_nav_menu(&item));
            view.perform("tree-view-ddl", cx);
        })
    })
    .unwrap();
    assert!(pump_until(cx, window, &view, |view, _| view.model.ddl_view.as_ref().is_some_and(|ddl| !ddl.loading)), "定义没有读回来");
    let ddl = cx.update(|cx| view.read(cx).model.ddl_view.clone().unwrap());
    let text = ddl.text.clone().unwrap_or_else(|| panic!("定义文本：{:?}", ddl.error));
    assert!(text.contains("id") && text.contains("label"), "{text}");
    assert!(!ddl.rebuilt, "SQLite 给的是原文");
    let shown = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.find("ddl-viewer-text").bounds()
    })
    .unwrap();
    assert!(f32::from(shown.size.height) > 0., "查看器没有画出来");
    // 复制与在查询中打开在头部：位于只读高亮编辑区上方。
    let (copy, open) = cx
        .update_window(window, |_, window, _| (window.find("cmd-ddl-copy").bounds(), window.find("cmd-ddl-open-query").bounds()))
        .unwrap();
    assert!(copy.bottom() <= shown.top() && open.bottom() <= shown.top(), "复制/在查询中打开应在头部：{copy:?} {open:?} {shown:?}");
    assert!(f32::from(copy.size.width) > 0. && f32::from(open.size.width) > 0.);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.perform("ddl-copy", cx));
        window.render_frame(cx);
    })
    .unwrap();
    let clipboard = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(clipboard.as_deref(), Some(text.as_str()), "剪贴板与查看器文本不一致");
    // 原文没有“重建”标注；重建的定义标明来源并列出缺少的内容。
    let plain = cx.update_window(window, |_, window, _| window.try_find("ddl-viewer-rebuilt").is_some()).unwrap();
    assert!(!plain, "原文不应标成重建");
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            if let Some(ddl) = view.model.ddl_view.as_mut() {
                ddl.rebuilt = true;
                ddl.missing = vec!["CHECK".to_owned()];
            }
            cx.notify();
        });
        window.render_frame(cx);
    })
    .unwrap();
    let rebuilt = cx.update_window(window, |_, window, _| window.find("ddl-viewer-rebuilt").bounds()).unwrap();
    assert!(f32::from(rebuilt.size.height) > 0., "重建定义要显示来源标注");
    cx.update_window(window, |_, _, cx| view.update(cx, |view, cx| view.perform("ddl-close", cx))).unwrap();

    // 复制 DDL 直接写剪贴板，内容与查看器同源。
    cx.update(|cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("旧内容".to_owned())));
    cx.update_window(window, |_, _, cx| {
        view.update(cx, |view, cx| {
            assert!(view.model.open_nav_menu(&item));
            view.perform("tree-copy-ddl", cx);
        })
    })
    .unwrap();
    assert!(pump_until(cx, window, &view, |view, _| view.model.ddl_view.is_none()), "复制 DDL 没有完成");
    let clipboard = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(clipboard.as_deref(), Some(text.as_str()));

    // 删除表：预览是 DROP，第一次点击只待确认，第二次执行，表从树上消失。
    cx.update_window(window, |_, _, cx| {
        view.update(cx, |view, cx| {
            assert!(view.model.open_nav_menu(&scratch));
            view.perform("tree-drop-object", cx);
        })
    })
    .unwrap();
    assert!(
        pump_until(cx, window, &view, |view, _| view.model.danger.as_ref().is_some_and(|prompt| !prompt.loading)),
        "没有生成计划"
    );
    let prompt = cx.update(|cx| view.read(cx).model.danger.clone().unwrap());
    assert!(prompt.error.is_none(), "{:?}", prompt.error);
    assert!(!prompt.prod, "local 标签不是生产");
    assert!(prompt.confirmed_sql().iter().any(|line| line.contains("DROP TABLE")), "{:?}", prompt.confirmed_sql());
    let shown = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.find("danger-confirm").bounds()
    })
    .unwrap();
    assert!(f32::from(shown.size.width) > 0.);
    // 英文界面：确认层的风险文字也是英文（计划按中文生成，显示时按句型换成英文），对象名不变。
    let risk_labels = |cx: &mut gpui_kit::TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            (0..)
                .map_while(|index| window.try_find(gpui_kit::SharedString::from(format!("danger-risk-{index}"))))
                .map(|risk| risk.label().unwrap_or_default().to_owned())
                .collect::<Vec<_>>()
        })
        .unwrap()
    };
    let zh_risks = risk_labels(cx);
    assert!(!zh_risks.is_empty() && zh_risks.iter().any(|text| crate::ddl::english::has_cjk(text)), "中文界面显示原文：{zh_risks:?}");
    cx.update(|cx| view.update(cx, |view, cx| view.perform("locale-en", cx)));
    let en_risks = risk_labels(cx);
    assert_eq!(en_risks.len(), zh_risks.len());
    for text in &en_risks {
        assert!(!crate::ddl::english::has_cjk(text), "英文确认层残留中文：{text}");
    }
    assert!(en_risks.iter().any(|text| text.contains("scratch")), "对象名保留：{en_risks:?}");
    cx.update(|cx| view.update(cx, |view, cx| view.perform("locale-zh", cx)));
    cx.update_window(window, |_, _, cx| view.update(cx, |view, cx| view.perform("danger-execute", cx))).unwrap();
    for _ in 0..5 {
        cx.run_until_parked();
        let _ = cx.update_window(window, |_, window, cx| window.render_frame(cx));
    }
    assert!(cx.update(|cx| view.read(cx).model.danger.as_ref().is_some_and(|prompt| prompt.armed && !prompt.running)));
    let tables = sqlite_tables(&database);
    assert!(tables.contains(&"scratch".to_owned()), "第一次点击不执行：{tables:?}");
    cx.update_window(window, |_, _, cx| view.update(cx, |view, cx| view.perform("danger-execute", cx))).unwrap();
    assert!(pump_until(cx, window, &view, |view, _| view.model.danger.as_ref().is_none_or(|prompt| !prompt.running)), "执行没有完成");
    let leftover = cx.update(|cx| view.read(cx).model.danger.as_ref().and_then(|prompt| prompt.error.clone()));
    assert!(leftover.is_none(), "执行失败：{leftover:?}");
    assert!(!sqlite_tables(&database).contains(&"scratch".to_owned()));
    assert!(pump_until(cx, window, &view, |view, _| view.model.nav_requests.is_empty() && view.model.nav_loading == 0));
    assert!(cx.update(|cx| view.read(cx).model.nav.node(&scratch).is_none()), "删除后树里不该再有这张表");
    assert!(cx.update(|cx| view.read(cx).model.nav.node(&item).is_some()));

    // 结构页删表成功后，树里也没有这张表。
    let spec = cx.update(|cx| {
        let node = view.read(cx).model.nav.node(&doomed).cloned().unwrap();
        super::nav::spec_for(&node, "local").unwrap()
    });
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.perform(&format!("open-structure-for:{spec}"), cx));
        window.render_frame(cx);
        view.update(cx, |view, cx| {
            view.structure().update(cx, |pane, cx| {
                pane.session.section = crate::app::views::structure::Section::Danger;
                pane.preview(cx);
            });
        });
    })
    .unwrap();
    assert!(
        pump_until(cx, window, &view, |view, cx| !view.structure().read(cx).session.preview_sql().is_empty()),
        "结构页没有生成预览"
    );
    cx.update_window(window, |_, _, cx| {
        view.update(cx, |view, cx| {
            view.structure().update(cx, |pane, cx| {
                pane.confirm(cx);
                pane.confirm(cx);
            });
        })
    })
    .unwrap();
    assert!(pump_until(cx, window, &view, |view, _| view.model.nav.node(&doomed).is_none()), "结构页删表后树里还有这张表");
    assert!(!sqlite_tables(&database).contains(&"doomed".to_owned()));
    let _ = std::fs::remove_dir_all(&dir);
}

fn sqlite_tables(path: &std::path::Path) -> Vec<String> {
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        runtime.block_on(async move {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path))
                .await
                .expect("connect");
            let names: Vec<String> = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
                .fetch_all(&pool)
                .await
                .expect("tables");
            pool.close().await;
            names
        })
    })
    .join()
    .expect("sqlite thread")
}

/// A6 适配器收口冒烟：MySQL / PostgreSQL / SQLite / Redis 各自经工作台完成连接、对象树浏览与查询。
/// 需要 docker/compose.yaml 的 mysql、postgres、redis 服务；SQLite 使用 docker/sqlite/notes.sqlite 的副本。
#[gpui_kit::test]
#[ignore = "requires the MySQL, PostgreSQL and Redis development fixtures"]
fn adapter_smoke_connects_browses_and_queries_fixture_engines(cx: &mut gpui_kit::TestAppContext) {
    use crate::catalog::hierarchy::{database_node_id, group_node_id, schema_node_id, NavKind};
    use crate::catalog::model::ObjectKind;
    use crate::connections::model::{ConnectionDraft, Secret, SecretInput, TlsMode};
    use gpui_kit::SharedString;
    cx.executor().allow_parking();
    let dir = std::env::temp_dir().join(format!("rillsql-adapter-smoke-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let notes = dir.join("notes.sqlite");
    std::fs::copy(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docker/sqlite/notes.sqlite"), &notes).unwrap();
    let services = services_at(&dir);
    let rows = jobs::runtime().block_on(async {
        for (engine, port, user, database, password) in [
            (Engine::Mysql, "3306", "rillsql", "rillsql", "rillsql"),
            (Engine::Postgres, "5432", "postgres", "rillsql", "postgres"),
            (Engine::Redis, "6379", "", "0", "rillsql-redis"),
        ] {
            let id = engine.as_str();
            let mut draft = ConnectionDraft::blank(engine);
            draft.id = Some(id.into());
            draft.name = id.into();
            draft.host = "127.0.0.1".into();
            draft.port = port.into();
            draft.username = user.into();
            draft.database = database.into();
            draft.tls_mode = TlsMode::Off;
            draft.save_password = false;
            services.connections.save(draft, SecretInput::default()).await.unwrap();
            let opened = services.connections.open(id, SecretInput { password: Some(Secret::new(password)), ..Default::default() }).await.unwrap();
            assert!(opened.connected, "{id}: {:?}", opened.report);
        }
        let mut draft = ConnectionDraft::blank(Engine::Sqlite);
        draft.id = Some("sqlite".into());
        draft.name = "sqlite".into();
        draft.file_path = notes.display().to_string();
        services.connections.save(draft, SecretInput::default()).await.unwrap();
        let opened = services.connections.open("sqlite", SecretInput::default()).await.unwrap();
        assert!(opened.connected, "sqlite: {:?}", opened.report);
        services.list_connections().await.unwrap()
    });
    let (window, view) = open_workbench(cx, Arc::clone(&services), false);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, _| {
            view.model.connections.rows = rows;
            for id in ["mysql", "postgres", "sqlite", "redis"] {
                view.model.connections.status.insert(id.into(), LinkStatus::Connected);
            }
        });
        window.render_frame(cx);
    }).unwrap();
    // 浏览：逐级展开到表分组，等对象页读回种子表。
    let paths: [(&str, Vec<String>, String, &str); 3] = [
        ("mysql", vec![database_node_id("mysql", "rillsql")], group_node_id("mysql", "rillsql", "", ObjectKind::Table), "customers"),
        (
            "postgres",
            vec![database_node_id("postgres", "rillsql"), schema_node_id("postgres", "rillsql", "public")],
            group_node_id("postgres", "rillsql", "public", ObjectKind::Table),
            "customers",
        ),
        ("sqlite", Vec::new(), group_node_id("sqlite", "main", "", ObjectKind::Table), "notes"),
    ];
    for (id, parents, group, table) in &paths {
        for node in parents.iter().chain(std::iter::once(group)) {
            assert!(pump_until(cx, window, &view, |view, _| view.model.nav.node(node).is_some_and(|node| !node.loading)), "{id}: node {node} appears");
            let expanded = cx.update(|cx| view.read(cx).model.nav.is_expanded(node));
            if !expanded {
                cx.update_window(window, |_, window, cx| {
                    window.click(SharedString::from(format!("nav-chevron-{node}")), cx);
                    window.render_frame(cx);
                }).unwrap();
            }
        }
        assert!(
            pump_until(cx, window, &view, |view, _| view.model.nav.nodes().any(|node| node.kind == NavKind::Object && node.connection_id == *id && node.name == *table)),
            "{id}: table {table} browsed"
        );
    }
    // 查询：每个关系型引擎在绑定连接的查询页执行一条读语句。
    for (id, database, sql, expected) in [
        ("mysql", "rillsql", "SELECT COUNT(*) FROM customers", "2"),
        ("postgres", "rillsql", "SELECT COUNT(*) FROM customers", "2"),
        ("sqlite", "main", "SELECT COUNT(*) FROM notes", "2"),
    ] {
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, _| {
                view.model.open_bound_query(sql.into(), Some(id.into()), Some(id.into()), Some(database.into()), Some(id.into()));
            });
            window.render_frame(cx);
            window.click("context-act-run", cx);
        }).unwrap();
        assert!(
            pump_until(cx, window, &view, |view, cx| view.query_cell(0, 0, cx) == expected && !view.model.active_tab().unwrap().running),
            "{id}: {sql}"
        );
    }
    // Redis：打开键空间浏览种子键，再在查询页执行命令。
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.perform("nav-open-keyspace:redis\u{1}0", cx));
        window.render_frame(cx);
    }).unwrap();
    assert!(pump_until(cx, window, &view, |view, cx| {
        let redis = view.redis().read(cx);
        !redis.running() && redis.keys().iter().any(|key| key.name == "rillsql:string:welcome")
    }), "redis keys browsed");
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, _| {
            view.model.open_bound_query("GET rillsql:string:welcome".into(), Some("redis".into()), Some("redis".into()), Some("0".into()), Some("redis".into()));
        });
        window.render_frame(cx);
        window.click("context-act-run", cx);
    }).unwrap();
    assert!(
        pump_until(cx, window, &view, |view, cx| view.query_cell(0, 0, cx).contains("Redis 夹具") && !view.model.active_tab().unwrap().running),
        "redis GET"
    );
    for id in ["mysql", "postgres", "sqlite", "redis"] {
        services.connections.disconnect(id);
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[gpui_kit::test]
fn exchange_rows_are_lazy_cached_and_released_when_hidden(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rillsql-lazy-export-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (window, view) = open_workbench(cx, services_at(&dir), false);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.perform("open-table:notes|Notes|main||items|sqlite|local", cx));
        window.render_frame(cx);
        view.update(cx, |view, cx| {
            view.plant_exchange_sheet("notes|Notes|main||items|sqlite|local", vec!["body".into()], (0..10_000).map(|_| vec![Some("x".repeat(256))]).collect(), cx);
        });
        window.render_frame(cx);
        assert!(view.read(cx).exchange.read(cx).source().rows.is_empty(), "隐藏面板不应保留整表副本");
        view.update(cx, |view, cx| view.perform("open-exchange", cx));
        window.render_frame(cx);
        let rows = &view.read(cx).exchange.read(cx).source().rows;
        assert_eq!(rows.len(), 10_000);
        let first = rows[0][0].as_ref().unwrap().as_ptr();
        view.update(cx, |_, cx| cx.notify());
        window.render_frame(cx);
        assert_eq!(view.read(cx).exchange.read(cx).source().rows[0][0].as_ref().unwrap().as_ptr(), first, "无数据变化的重绘不得复制整表");
        view.update(cx, |view, cx| view.perform("open-exchange", cx));
        window.render_frame(cx);
        assert!(view.read(cx).exchange.read(cx).source().rows.is_empty());
    }).unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

// ---- T2：连接测试针对当前草稿 ----

/// 真实的空 SQLite 库：OpenFile 之后还要读 schema，随便写的字节不算一个库。
async fn sqlite_file(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path).create_if_missing(true))
        .await
        .unwrap();
    pool.close().await;
    path
}

/// 发起测试后继续编辑（或直接关掉表单）：迟到的结果不写回任何状态。
#[tokio::test]
async fn stale_connection_test_result_does_not_overwrite_new_edits() {
    let dir = std::env::temp_dir().join(format!("rillsql-draft-race-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let services = services_at(&dir);
    let mut model = WorkbenchModel::new(Shell::default());
    let file = sqlite_file(&dir, "draft.sqlite").await;
    model.connections.start_new(Engine::Sqlite);
    model.connections.editor.as_mut().unwrap().file_path = file.display().to_string();

    let _ = model.dispatch("conn-test");
    let token = model.prepare_list_token(&services.tasks);
    let request = request_of(&mut model, token);
    // 请求发出后用户改了主机/文件，这次结果对应的已经是被丢弃的草稿。
    let missing = dir.join("edited-away.sqlite");
    model.connections.editor.as_mut().unwrap().file_path = missing.display().to_string();
    let done = jobs::execute_job(&services, request).await;
    apply_done(&mut model, &services, "connections", done);
    assert_ne!(
        model.connections.message_key,
        Some("connections.editor.test.ok"),
        "过期结果不能显示成当前草稿的结论"
    );
    assert!(model.connections.message_key.is_none(), "只收起“正在测试”");
    assert!(model.connections.issues.is_empty());

    // 表单关闭后到达的结果同样丢弃：重新开一份草稿，请求发出后再关掉表单。
    model.connections.start_new(Engine::Sqlite);
    model.connections.editor.as_mut().unwrap().file_path = file.display().to_string();
    let _ = model.dispatch("conn-test");
    let token = model.prepare_list_token(&services.tasks);
    let request = request_of(&mut model, token);
    model.connections.editor = None;
    let done = jobs::execute_job(&services, request).await;
    apply_done(&mut model, &services, "connections", done);
    assert!(model.connections.message_key.is_none());
    assert!(model.connections.issues.is_empty());
    let _ = std::fs::remove_dir_all(dir);
}


// ------------------------------------------------------------ 连接启动台与全局模态（T3）

pub(super) fn record_for(id: &str, name: &str, engine: Engine) -> ConnectionRecord {
    let mut draft = sample_draft(engine);
    draft.name = name.into();
    ConnectionRecord {
        saved: crate::connections::model::normalize(&draft, id.into()).unwrap(),
        ssh_host_key: None,
    }
}

fn seeded_model(rows: Vec<ConnectionRecord>) -> WorkbenchModel {
    let mut model = WorkbenchModel::new(Shell::default());
    model.connections.rows = rows;
    model.welcome.has_connections = !model.connections.rows.is_empty();
    model
}

/// 打开数据/结构、树展开和连接行双击都先按需连接，连上后动作只重放一次。
#[test]
fn on_demand_connect_queues_the_action_and_replays_it_once() {
    let mut model = seeded_model(vec![record_for("pg", "Atlas", Engine::Postgres)]);
    model.object_spec = Some("pg|Atlas|app|public|users|postgres|dev".into());
    model.connections.selected = Some("pg".into());

    assert!(model.gate_on_demand("tree-open-data"), "未连接时先建连");
    assert_eq!(model.pending_len(), 1, "一次只排一个打开连接");
    assert_eq!(model.connections.status.get("pg"), Some(&LinkStatus::Connecting));
    assert_eq!(model.notice_key, Some("ui.conn.connecting"), "状态文字与指示点同时出现");
    assert_eq!(model.notice_detail, "Atlas");
    assert!(model.gate_on_demand("open-structure"), "在途连接复用在途操作而不是再开一次");
    assert_eq!(model.pending_len(), 1);
    assert_eq!(model.take_pending(), Some(PendingJob::OpenConnection("pg".into())));

    // 连上之后两条动作按顺序重放一次，之后就清空。
    model.connections.status.insert("pg".into(), LinkStatus::Connected);
    let ready = model.take_ready_intents();
    assert_eq!(ready.len(), 2);
    assert_eq!(ready[0].command(), Some("tree-open-data"));
    assert_eq!(ready[1].command(), Some("open-structure"));
    assert!(model.take_ready_intents().is_empty(), "只重放一次");

    // 已连接的入口直接执行，不再建连。
    assert!(!model.gate_on_demand("tree-open-data"));
    assert_eq!(model.pending_len(), 0, "已连接不再排队");
}

/// 三档宽度：对象浏览器的宽度、行高与元素数量都按密度与布局走，不横向溢出。
#[gpui_kit::test]
fn object_browser_geometry_holds_at_1360_900_and_640(cx: &mut gpui_kit::TestAppContext) {
    for (width, overlay) in [(1360., false), (900., false), (640., true)] {
        let dir = std::env::temp_dir().join(format!("rillsql-shell-geom-{}-{width}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = services_at(&dir);
        let (window, view) = open_workbench_sized(cx, Arc::clone(&services), false, width, 800.);
        cx.update(|cx| {
            view.update(cx, |view, cx| {
                view.model.connections.rows = (0..12)
                    .map(|index| record_for(&format!("c{index:02}"), &format!("客户订单归档连接 {index:02}"), Engine::Postgres))
                    .collect();
                view.model.shell.sidebar_open = true;
                cx.notify();
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let sidebar = window.try_find("sidebar").expect("资源管理器");
            let sidebar_w = f32::from(sidebar.bounds().size.width);
            let expected = view.read(cx).model.sidebar_width;
            assert!((sidebar_w - expected).abs() < 1., "{width}: 侧栏宽 {sidebar_w}");
            assert!(f32::from(sidebar.bounds().origin.x) <= 64. + 1., "{width}: 侧栏贴着活动栏");
            let row = window.try_find("side-c00").expect("连接行");
            assert!(f32::from(row.bounds().size.width) <= sidebar_w, "{width}: 行不横向溢出");
            assert_eq!(f32::from(row.bounds().size.height), crate::ui::kit::Metrics::standard().row_h, "{width}: 默认标准行高");
            let list = window.try_find("explorer-list").expect("列表");
            assert!(f32::from(list.bounds().size.width) <= sidebar_w, "{width}: 列表不横向溢出");
            let mut created = 0;
            for index in 0..12 {
                if window.try_find(format!("side-c{index:02}")).is_some() {
                    created += 1;
                }
            }
            let overlay_now = view.read(cx).model.painted().sidebar_overlay;
            assert_eq!(overlay_now, overlay, "{width}: 是否覆盖式侧栏");
            println!(
                "WIDTH {width} sidebar {sidebar_w} list {} overlay {overlay} rows {created}",
                f32::from(list.bounds().size.width)
            );
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}

// ---------------------------------------------------------------- 快速打开（T5）

fn saved_query_row(id: &str, name: &str, sql: &str) -> crate::query::SavedQuery {
    crate::query::SavedQuery {
        id: id.to_owned(),
        name: name.to_owned(),
        sql: sql.to_owned(),
        connection_id: "pg".to_owned(),
        connection_name: "销售库".to_owned(),
        database_name: "shop".to_owned(),
        engine: "postgres".to_owned(),
        updated_at: "2026-11-14T08:00:00Z".to_owned(),
    }
}

/// 一份加载过目录、且记了一条保存查询的模型：快速打开的全部来源都能出条目。
fn palette_model() -> WorkbenchModel {
    use crate::catalog::model::ObjectRow;
    let mut model = seeded_model(vec![record_for("pg", "销售库", Engine::Postgres)]);
    model.connections.status.insert("pg".into(), LinkStatus::Connected);
    let pg = nav_connection(
        Engine::Postgres,
        "pg",
        "销售库",
        vec![nav_database("shop", vec![ObjectRow::table("orders", Some(2)), ObjectRow::view("recent")])],
    );
    model.apply_navigation(&[pg], false);
    model.set_catalog(
        &[
            tree_object("pg", "销售库", "postgres", "shop", "public", "orders", "table"),
            tree_object("pg", "销售库", "postgres", "shop", "public", "recent", "view"),
        ],
        "",
    );
    model.history.saved = vec![saved_query_row("q1", "每日订单", "select 1;")];
    model
}

#[test]
fn palette_keyboard_walks_every_type_and_enter_runs_the_selected_row() {
    let mut model = palette_model();
    assert!(model.dispatch("command-palette").is_some());
    let entries = model.palette_entries();
    assert!(entries.len() > 3);
    assert_eq!(model.palette_index, 0);

    assert_eq!(model.key(NavKey::ArrowDown), None);
    assert_eq!(model.palette_index, 1);
    assert_eq!(model.key(NavKey::End), None);
    assert_eq!(model.palette_index, entries.len() - 1);
    assert_eq!(model.key(NavKey::Home), None);
    assert_eq!(model.palette_index, 0);
    // 上下键在混合结果里循环，不会跳过连接/库/对象。
    assert_eq!(model.key(NavKey::ArrowUp), None);
    assert_eq!(model.palette_index, entries.len() - 1);

    // 光标落到保存查询那一行，回车只载入不执行。
    let index = entries.iter().position(|entry| entry.group == "saved").expect("保存查询行");
    model.palette_index = index;
    let command = model.key(NavKey::Enter);
    assert_eq!(command.as_deref(), Some(entries[index].id.as_str()));
    assert!(!model.shell.palette_open, "回车后面板关闭");
    assert_eq!(model.active_tab().map(|tab| tab.draft.as_str()), Some("select 1;"));
    assert_eq!(model.executions, 0, "键盘选中保存查询也不执行");
}


/// 填了一半的表单不因为一次 Esc / 取消就没了：有未保存的修改时先问一句。
/// 空表单、只选了类型或环境、没动过的已有连接都直接关，不多问。
#[test]
fn closing_a_filled_form_asks_before_discarding() {
    let mut model = seeded_model(vec![record_for("pg", "Atlas", Engine::Postgres)]);

    let _ = model.dispatch("new-connection");
    assert!(!model.conn_dirty());
    model.connections.change_engine(Engine::Mysql);
    model.connections.editor.as_mut().unwrap().env = "prod".into();
    assert!(!model.conn_dirty(), "只选了类型和环境不算填过");
    let _ = model.dispatch("conn-escape");
    assert!(!model.conn_modal.open);

    let _ = model.dispatch("new-connection");
    model.set_field(DraftField::Host, "db.example.test".into());
    assert!(model.conn_dirty());
    let _ = model.dispatch("conn-escape");
    assert!(model.conn_modal.open && model.conn_modal.discard_armed, "第一次只问，不关");
    assert!(model.conn_modal.focus_discard_pending, "键盘交给“继续编辑”");
    let ids: Vec<String> = model.modal_stops().iter().filter_map(|stop| stop.control_id().map(str::to_owned)).collect();
    assert!(ids.iter().any(|id| id == super::conn_modal::DISCARD_KEEP) && ids.iter().any(|id| id == super::conn_modal::DISCARD_CONFIRM));

    // 取消按钮和关闭图标不替用户作答；再按一次 Esc 是“继续编辑”。
    let _ = model.dispatch("conn-cancel");
    let _ = model.dispatch("conn-modal-close");
    assert!(model.conn_modal.open && model.conn_modal.discard_armed);
    let _ = model.dispatch("conn-escape");
    assert!(model.conn_modal.open && !model.conn_modal.discard_armed);
    assert_eq!(model.connections.editor.as_ref().unwrap().host, "db.example.test", "草稿原样留着");
    assert!(!model.modal_stops().iter().any(|stop| stop.control_id() == Some(super::conn_modal::DISCARD_KEEP)));

    // 继续输入就收起确认；只输入了密码也算填过。
    let _ = model.dispatch("conn-cancel");
    assert!(model.conn_modal.discard_armed);
    model.set_field(DraftField::Username, "app".into());
    assert!(!model.conn_modal.discard_armed);
    let _ = model.dispatch("conn-cancel");
    let _ = model.dispatch("conn-discard");
    assert!(!model.conn_modal.open && model.connections.editor.is_none(), "确认后才丢");
    let _ = model.dispatch("new-connection");
    model.set_field(DraftField::Password, "s3cret".into());
    assert!(model.conn_dirty());
    let _ = model.dispatch("conn-discard");

    // 编辑已有连接：没改直接关；改了才问，“继续编辑”留在表单里。
    model.connections.selected = Some("pg".into());
    let _ = model.dispatch("conn-edit");
    let _ = model.dispatch("conn-cancel");
    assert!(!model.conn_modal.open);
    let _ = model.dispatch("conn-edit");
    model.set_field(DraftField::Host, "other.example.test".into());
    let _ = model.dispatch("conn-cancel");
    assert!(model.conn_modal.open && model.conn_modal.discard_armed);
    let _ = model.dispatch("conn-discard-keep");
    assert!(model.conn_modal.open && !model.conn_modal.discard_armed);
    assert!(model.conn_modal.focus_first_pending, "确认条收起后键盘回到表单");
    assert_eq!(model.connections.rows[0].saved.host.as_deref(), Some("db.example.test"), "已保存的配置没有被动过");
}

/// 打开文件：文件头认出的数据库直接建连接；认不出的询问打开方式，Esc 跳过、选 SQL 进编辑器、选数据库建连接。
#[gpui_kit::test]
fn open_file_routes_by_header_and_asks_for_unknown_files(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rillsql-open-file-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (window, view) = open_workbench(cx, services_at(&dir), false);
    let pick = |cx: &mut gpui_kit::TestAppContext, path: std::path::PathBuf| {
        cx.update_window(window, |_, _, cx| view.update(cx, |view, cx| view.perform("open-file", cx))).unwrap();
        assert!(cx.did_prompt_for_paths());
        cx.simulate_path_prompt_response(move |options| {
            assert!(options.files && !options.directories && options.multiple);
            Some(vec![path.clone()])
        });
        cx.run_until_parked();
    };

    // 扩展名不对，但文件头是数据库：直接建本地文件连接，不询问。
    let mut header = b"SQLite format 3\0".to_vec();
    header.extend_from_slice(&[0x10, 0x00, 0x01, 0x01]);
    let backup = dir.join("backup.bin");
    std::fs::write(&backup, &header).unwrap();
    pick(cx, backup.canonicalize().unwrap());
    cx.update(|cx| {
        let model = &view.read(cx).model;
        assert!(model.open_choices.is_empty(), "认得出的文件不询问");
        let draft = model.connections.editor.as_ref().expect("数据库文件建连接");
        assert_eq!(draft.engine, crate::adapters::registry::LOCAL_FILE);
        assert_eq!(draft.file_path, backup.canonicalize().unwrap().display().to_string());
    });

    // 认不出的文件：弹出询问；Esc 跳过，不打开任何东西。
    let notes = dir.join("notes.txt");
    std::fs::write(&notes, "select 42;\n").unwrap();
    let notes = notes.canonicalize().unwrap();
    pick(cx, notes.clone());
    let tabs = cx.update(|cx| view.read(cx).model.tabs.len());
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("cmd-open-as-sql").visible() && window.find("cmd-open-as-database").visible(), "询问打开方式");
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.try_find("cmd-open-as-sql").is_none(), "Esc 关闭询问");
    })
    .unwrap();
    cx.update(|cx| {
        let model = &view.read(cx).model;
        assert!(model.open_choices.is_empty());
        assert_eq!(model.tabs.len(), tabs, "跳过的文件不打开");
    });

    // 选“作为 SQL 文本打开”：内容进查询编辑器。
    pick(cx, notes.clone());
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click("cmd-open-as-sql", cx);
    })
    .unwrap();
    // 文件在后台读：等标签真的出现。
    pump_until(cx, window, &view, |view, _| view.model.tabs.iter().any(|tab| tab.title.contains("notes")));
    cx.update(|cx| {
        let model = &view.read(cx).model;
        assert!(model.open_choices.is_empty());
        assert!(model.tabs.iter().any(|tab| tab.title.contains("notes")), "文本进入查询编辑器：{:?}", model.tabs.iter().map(|tab| tab.title.clone()).collect::<Vec<_>>());
    });

    // 选“作为数据库打开”：按本地文件数据库建连接。
    pick(cx, notes.clone());
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click("cmd-open-as-database", cx);
    })
    .unwrap();
    cx.update(|cx| {
        let draft = view.read(cx).model.connections.editor.as_ref().cloned().expect("按数据库打开");
        assert_eq!(draft.file_path, notes.display().to_string());
    });

    // 拖放走同一套规则：认不出、又不是导入格式的文件同样询问打开方式，不进导入预览。
    let bare = dir.join("no-extension");
    std::fs::write(&bare, "select 7;\n").unwrap();
    cx.update(|cx| {
        view.update(cx, |view, cx| view.open_dropped_or_picked_paths(&[notes.clone(), bare.clone()], true, cx));
        let model = &view.read(cx).model;
        assert_eq!(model.open_choices.len(), 2, "拖入的未知文件进入询问队列");
        assert!(!model.exchange_open, "未知文件不打开导入预览");
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("cmd-open-as-sql").visible() && window.find("cmd-open-as-database").visible(), "拖放也询问打开方式");
        window.press("escape", cx);
        window.render_frame(cx);
        window.press("escape", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.update(|cx| assert!(view.read(cx).model.open_choices.is_empty()));
    // 表格文件仍走导入预览，不询问。
    let csv = dir.join("rows.csv");
    std::fs::write(&csv, "name\n甲\n").unwrap();
    cx.update(|cx| {
        view.update(cx, |view, cx| view.open_dropped_or_picked_paths(std::slice::from_ref(&csv), true, cx));
        let model = &view.read(cx).model;
        assert!(model.open_choices.is_empty(), "CSV 不询问");
        assert!(model.exchange_open, "CSV 打开导入预览");
    });
    let _ = std::fs::remove_dir_all(&dir);
}


/// 共享事务控件（ADR-5）：查询、网格与结构工作区共用同一行；开始在查询标签，提交也从同一条
/// 快照推进。这里用真实 SQLite 连接验证动作 id、保存点入口和跨入口一致性。
#[gpui_kit::test]
fn the_shared_transaction_bar_begins_commits_and_reads_one_snapshot(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = sqlite_notes_workbench(cx, false);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, _| {
            view.model.open_bound_query("SELECT 1".into(), Some("notes".into()), Some("笔记".into()), Some("main".into()), Some("sqlite".into()));
        });
        window.render_frame(cx);
    })
    .unwrap();
    let find = |cx: &mut gpui_kit::TestAppContext, id: &'static str| {
        cx.update_window(window, |_, window, _| window.try_find(id).is_some()).unwrap()
    };
    assert!(!find(cx, "transaction-bar"), "自动提交时不再单独占一行事务条");
    assert!(find(cx, "transaction-mode"), "自动提交下由上下文栏的事务控件说明状态并提供切换");
    assert!(!find(cx, "tx-commit"), "没有活动事务时不显示提交");
    assert!(!find(cx, "tx-isolation-menu"), "默认不显示隔离级别等高级入口");
    assert!(!find(cx, "tx-savepoint-menu"), "默认不显示保存点入口");
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.perform("tx-adv-on", cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    assert!(find(cx, "transaction-bar"), "打开高级选项后空闲时保留事务条");
    assert!(find(cx, "tx-isolation-menu"), "隔离级别入口可到达");
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.perform("tx-isolation-menu", cx));
        window.render_frame(cx);
        window.render_frame(cx);
        let menu = window.find("transaction-setting-menu");
        assert!(menu.visible(), "隔离级别选项菜单可见");
        let menu_bounds = menu.bounds();
        let bar_bounds = window.find("transaction-bar").bounds();
        let viewport = window.viewport_size();
        assert!(f32::from(menu_bounds.origin.y) >= f32::from(bar_bounds.origin.y + bar_bounds.size.height) - 1.0, "菜单锚在事务条下方：{menu_bounds:?} / {bar_bounds:?}");
        assert!(f32::from(menu_bounds.origin.x) >= -0.5 && f32::from(menu_bounds.origin.x + menu_bounds.size.width) <= f32::from(viewport.width) + 0.5, "菜单横向不越出窗口：{menu_bounds:?}");
        assert!(f32::from(menu_bounds.origin.y + menu_bounds.size.height) <= f32::from(viewport.height) + 0.5, "菜单纵向不越出窗口：{menu_bounds:?}");
        // 菜单下方是查询工具条与正文：悬停与点击必须命中菜单选项而不是被后画的层挡住。
        window.hover("tx-isolation:read_uncommitted", cx);
        window.render_frame(cx);
        window.click("tx-isolation:read_uncommitted", cx);
    })
    .unwrap();
    assert!(
        pump_until(cx, window, &view, |view, _| {
            view.services
                .connections
                .transaction_snapshot("notes")
                .is_some_and(|snapshot| snapshot.settings.isolation.as_deref() == Some("read_uncommitted"))
        }),
        "点击隔离级别菜单选项后落到共享设置"
    );
    assert!(pump_until(cx, window, &view, |view, _| !view.transaction_busy()), "隔离级别设置收尾");
    assert!(!find(cx, "transaction-setting-menu"), "选择选项后菜单收起");

    // 模式菜单同样锚在覆盖层，选项可点并落到共享设置。
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.perform("tx-mode-menu", cx));
        window.render_frame(cx);
        window.render_frame(cx);
        let menu = window.find("transaction-setting-menu");
        assert!(menu.visible(), "事务模式菜单可见");
        let menu_bounds = menu.bounds();
        let viewport = window.viewport_size();
        assert!(f32::from(menu_bounds.origin.x) >= -0.5 && f32::from(menu_bounds.origin.x + menu_bounds.size.width) <= f32::from(viewport.width) + 0.5, "模式菜单横向不越出窗口：{menu_bounds:?}");
        assert!(f32::from(menu_bounds.origin.y + menu_bounds.size.height) <= f32::from(viewport.height) + 0.5, "模式菜单纵向不越出窗口：{menu_bounds:?}");
        window.hover("tx-mode:immediate", cx);
        window.render_frame(cx);
        window.click("tx-mode:immediate", cx);
    })
    .unwrap();
    assert!(
        pump_until(cx, window, &view, |view, _| {
            view.services
                .connections
                .transaction_snapshot("notes")
                .is_some_and(|snapshot| snapshot.settings.mode.as_deref() == Some("immediate"))
        }),
        "点击模式菜单选项后落到共享设置"
    );
    assert!(pump_until(cx, window, &view, |view, _| !view.transaction_busy()), "模式设置收尾");
    assert!(!find(cx, "transaction-setting-menu"), "选择模式后菜单收起");

    cx.update_window(window, |_, _, cx| {
        view.update(cx, |view, cx| view.perform("tx-begin", cx));
    })
    .unwrap();
    assert!(
        pump_until(cx, window, &view, |view, _| {
            view.services
                .connections
                .transaction_snapshot("notes")
                .is_some_and(|snapshot| snapshot.state == crate::transaction::TransactionState::Active)
        }),
        "开始事务落到共享快照"
    );
    assert!(pump_until(cx, window, &view, |view, _| !view.transaction_busy()), "开始事务收尾完成");
    cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
    assert!(find(cx, "tx-commit"), "活动事务显示提交入口");
    assert!(!find(cx, "tx-begin"), "活动事务不再显示开始入口，部分回滚用保存点");

    // 同连接再开一个业务标签：它读到的是同一份共享快照（R2、R5）。
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.model.open_bound_query(String::new(), Some("notes".into()), Some("笔记".into()), Some("main".into()), Some("sqlite".into()));
        });
    });
    cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
    assert!(find(cx, "tx-commit"), "另一个同连接标签仍显示活动事务");

    // 关闭其中一个标签只清掉这个标签，不结束连接事务（R11）。
    let second = cx.update(|cx| view.read(cx).model.active_tab.clone()).expect("第二个查询标签");
    cx.update(|cx| view.update(cx, |view, cx| { view.model.request_close_tab(&second); cx.notify(); }));
    cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
    assert!(find(cx, "tx-commit"), "关闭标签后其他标签仍显示并操作同一事务");
    assert_eq!(
        cx.update(|cx| view.read(cx).services.connections.transaction_snapshot("notes").map(|snapshot| snapshot.state)),
        Some(crate::transaction::TransactionState::Active),
        "关闭标签不结束连接事务"
    );

    // 保存点入口可达：菜单里给出新建保存点，菜单在覆盖层可见可点，创建后共享快照记下名称。
    let savepoint_name = cx.update(|cx| {
        let snapshot = view.read(cx).services.connections.transaction_snapshot("notes").expect("事务快照");
        crate::app::shell::transaction::suggested_savepoint(&snapshot)
    });
    let savepoint_id = crate::app::shell::transaction::TransactionCommand::savepoint_create_id(&savepoint_name);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.perform("tx-savepoint-menu", cx));
        window.render_frame(cx);
        window.render_frame(cx);
        let menu = window.find("transaction-savepoint-menu");
        assert!(menu.visible(), "保存点菜单可见");
        let menu_bounds = menu.bounds();
        let bar_bounds = window.find("transaction-bar").bounds();
        let viewport = window.viewport_size();
        assert!(f32::from(menu_bounds.origin.y) >= f32::from(bar_bounds.origin.y + bar_bounds.size.height) - 1.0, "保存点菜单锚在事务条下方：{menu_bounds:?} / {bar_bounds:?}");
        assert!(f32::from(menu_bounds.origin.x) >= -0.5 && f32::from(menu_bounds.origin.x + menu_bounds.size.width) <= f32::from(viewport.width) + 0.5, "保存点菜单横向不越出窗口：{menu_bounds:?}");
        assert!(f32::from(menu_bounds.origin.y + menu_bounds.size.height) <= f32::from(viewport.height) + 0.5, "保存点菜单纵向不越出窗口：{menu_bounds:?}");
        window.hover(savepoint_id.clone(), cx);
        window.render_frame(cx);
        window.click(savepoint_id.clone(), cx);
    })
    .unwrap();
    assert!(
        pump_until(cx, window, &view, |view, _| {
            view.services
                .connections
                .transaction_snapshot("notes")
                .is_some_and(|snapshot| snapshot.savepoints.iter().any(|name| name.as_str() == savepoint_name))
        }),
        "点击保存点菜单选项后保存点登记到共享快照"
    );

    cx.update_window(window, |_, _, cx| {
        view.update(cx, |view, cx| view.perform("tx-commit", cx));
    })
    .unwrap();
    assert!(
        pump_until(cx, window, &view, |view, _| {
            view.services
                .connections
                .transaction_snapshot("notes")
                .is_some_and(|snapshot| snapshot.state == crate::transaction::TransactionState::Idle)
        }),
        "提交结束共享事务"
    );
    assert!(pump_until(cx, window, &view, |view, _| !view.transaction_busy()), "提交命令收尾完成");
    cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
    assert!(find(cx, "tx-begin"), "提交后回到自动提交入口");
    assert!(!find(cx, "tx-commit"), "提交后不再显示提交");
    let _ = std::fs::remove_dir_all(dir);
}

/// 未知事务不提供“直接离开”：关闭被拦下，保护层不打开可绕过的按钮（R10、R11）。
#[gpui_kit::test]
fn an_unknown_transaction_blocks_closing_without_an_escape_hatch(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = sqlite_notes_workbench(cx, false);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, _| {
            view.model.open_bound_query(String::new(), Some("notes".into()), Some("笔记".into()), Some("main".into()), Some("sqlite".into()));
        });
        window.render_frame(cx);
    })
    .unwrap();
    cx.update(|cx| {
        view.update(cx, |view, _| {
            let coordinator = view.services.connections.transaction_coordinator("notes").expect("协调器");
            use crate::transaction::{ControlOutcome, ControlStatement, UnknownReason};
            coordinator.acknowledge(&ControlStatement::Begin { mode: None }, ControlOutcome::Confirmed).unwrap();
            coordinator
                .acknowledge(
                    &ControlStatement::Commit { chain: false },
                    ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
                )
                .unwrap();
            assert_eq!(
                view.services.connections.transaction_snapshot("notes").map(|snapshot| snapshot.state),
                Some(crate::transaction::TransactionState::Unknown)
            );
        });
    });
    let allowed = cx.update(|cx| view.update(cx, |view, cx| view.allow_close(cx)));
    assert!(!allowed, "结果未知时关闭必须中止");
    assert!(cx.update(|cx| view.read(cx).model.transaction_guard.is_none()), "未知状态不打开提交/回滚对话框");
    assert_eq!(
        cx.update(|cx| view.read(cx).model.notice_key),
        Some("transaction.guard.unknown"),
        "界面说明为什么不能关闭"
    );
    cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();

    // 断线/重连把当前快照置为 Idle、旧事务结果保留为未知：共享条仍要显示并给出核对入口，
    // 关闭也必须继续被拦下，直到使用者独立核对（R10、R11）。
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.services
                .connections
                .transaction_coordinator("notes")
                .expect("协调器")
                .reconnect(crate::transaction::UnknownReason::ConnectionLost);
        });
    });
    assert!(cx.update(|cx| {
        view.read(cx)
            .services
            .connections
            .transaction_snapshot("notes")
            .is_some_and(|snapshot| snapshot.state == crate::transaction::TransactionState::Idle && snapshot.unresolved.is_some())
    }));
    cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
    assert!(
        cx.update_window(window, |_, window, _| window.try_find("tx-resolve:committed").is_some()).unwrap(),
        "Idle + 旧事务未知仍显示独立核对入口"
    );
    let allowed = cx.update(|cx| view.update(cx, |view, cx| view.allow_close(cx)));
    assert!(!allowed, "旧事务结果未核对的连接不能直接关闭");
    assert!(cx.update(|cx| view.read(cx).model.transaction_guard.is_none()), "旧未知不打开可绕过对话框");
    assert_eq!(cx.update(|cx| view.read(cx).model.notice_key), Some("transaction.guard.unknown"));

    // 独立核对关闭旧记录后，事务不再阻止关闭。
    cx.update(|cx| view.update(cx, |view, cx| view.perform("tx-resolve:committed", cx)));
    assert!(pump_until(cx, window, &view, |view, _| {
        view.services
            .connections
            .transaction_snapshot("notes")
            .is_some_and(|snapshot| snapshot.unresolved.is_none())
    }));
    assert!(cx.update(|cx| view.update(cx, |view, cx| view.allow_close(cx))), "核对后事务不再拦截关闭");
    let _ = std::fs::remove_dir_all(dir);
}

/// 退出保护（R11）：有活动事务时先逐连接要求取消、提交后继续或回滚后继续；
/// 取消保持原状，回滚确认后才回到原有的草稿关闭守卫。
#[gpui_kit::test]
fn quitting_with_an_active_transaction_asks_first_and_only_continues_after_rollback(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = sqlite_notes_workbench(cx, false);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, _| {
            view.model.open_bound_query("SELECT 1".into(), Some("notes".into()), Some("笔记".into()), Some("main".into()), Some("sqlite".into()));
        });
        window.render_frame(cx);
    })
    .unwrap();
    cx.update_window(window, |_, _, cx| {
        view.update(cx, |view, cx| view.perform("tx-begin", cx));
    })
    .unwrap();
    assert!(pump_until(cx, window, &view, |view, _| {
        view.services
            .connections
            .transaction_snapshot("notes")
            .is_some_and(|snapshot| snapshot.state == crate::transaction::TransactionState::Active)
    }));

    let allowed = cx.update(|cx| view.update(cx, |view, cx| view.allow_close(cx)));
    assert!(!allowed, "活动事务必须先处理，不能直接退出");
    let guard = cx.update(|cx| view.read(cx).model.transaction_guard.clone()).expect("事务保护层");
    assert_eq!(guard.current.connection_id, "notes");
    assert!(cx.update_window(window, |_, window, cx| { window.render_frame(cx); window.try_find("transaction-guard-dialog").is_some() }).unwrap());

    // 取消：会话与事务保持原状。
    cx.update(|cx| view.update(cx, |view, cx| view.perform("tx-guard-cancel", cx)));
    assert!(cx.update(|cx| view.read(cx).model.transaction_guard.is_none()));
    assert_eq!(
        cx.update(|cx| view.read(cx).services.connections.transaction_snapshot("notes").map(|snapshot| snapshot.state)),
        Some(crate::transaction::TransactionState::Active)
    );

    // 断开连接同样先处理事务：取消后连接与事务都不动。
    cx.update(|cx| view.update(cx, |view, _| view.model.connections.selected = Some("notes".into())));
    cx.update(|cx| view.update(cx, |view, cx| view.perform("conn-disconnect", cx)));
    let guard = cx.update(|cx| view.read(cx).model.transaction_guard.clone()).expect("断开前的事务保护层");
    assert_eq!(guard.cause, super::transaction::GuardCause::Disconnect);
    assert_eq!(guard.current.connection_id, "notes");
    assert_eq!(
        cx.update(|cx| view.read(cx).services.connections.transaction_snapshot("notes").map(|snapshot| snapshot.state)),
        Some(crate::transaction::TransactionState::Active),
        "提示期间事务仍然活动"
    );
    cx.update(|cx| view.update(cx, |view, cx| view.perform("tx-guard-cancel", cx)));
    assert!(cx.update(|cx| view.read(cx).model.transaction_guard.is_none()));

    // 再次退出并选择回滚后继续：只有回滚确认才走到原来的关闭守卫。
    let allowed = cx.update(|cx| view.update(cx, |view, cx| view.allow_close(cx)));
    assert!(!allowed);
    cx.update(|cx| view.update(cx, |view, cx| view.perform("tx-guard-rollback", cx)));
    assert!(
        pump_until(cx, window, &view, |view, _| view.model.transaction_guard.is_none()),
        "回滚确认后事务保护层结束"
    );
    assert_eq!(
        cx.update(|cx| view.read(cx).services.connections.transaction_snapshot("notes").map(|snapshot| snapshot.state)),
        Some(crate::transaction::TransactionState::Idle)
    );
    assert!(cx.update(|cx| view.read(cx).model.transaction_guard.is_none()), "确认后不再有事务保护层");
    assert!(
        cx.update(|cx| view.read(cx).model.close_prompt.is_some()),
        "事务处理完后回到原有的草稿关闭守卫，不替用户直接退出"
    );
    let _ = std::fs::remove_dir_all(dir);
}


// ---------------------------------------------------------------- T3 只读连接：导入不降级、界面标识

/// R1：导入连接文件覆盖同 id 的既有连接时保留较严格的只读，不把本机已有的只读连接改回可写；导入结果里说明。
#[tokio::test]
async fn importing_over_a_read_only_connection_keeps_it_read_only() {
    let dir = std::env::temp_dir().join(format!("rillsql-import-readonly-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = AppServices::new(Arc::new(Service::new_for_test(dir.join("source.sqlite"))));
    let mut draft = sample_draft(Engine::Postgres);
    draft.name = "shop".into();
    draft.save_password = false;
    // 导出文件里的这条连接是可写的。
    let id = source.save_connection(draft, None, None, None).await.unwrap().connection.id;
    let file = dir.join("export.json");
    crate::app::views::connections::export_rows(&source, None, None, &file).await.unwrap();

    // 本机同 id 的连接是只读的。
    let target = AppServices::new(Arc::new(Service::new_for_test(dir.join("target.sqlite"))));
    let mut existing = sample_draft(Engine::Postgres);
    existing.id = Some(id.clone());
    existing.name = "shop".into();
    existing.read_only = true;
    target.save_connection(existing, None, None, None).await.unwrap();

    // 报告文字按显式给的中文生成，不依赖进程内的全局界面语言（并行用例会改写它）。
    let (count, skipped, notes) = crate::app::views::connections::import_rows(&target, &file, None, crate::i18n::Locale::ZhCn).await.unwrap();
    assert_eq!(count, 1);
    assert!(skipped.is_empty(), "保持只读不是跳过：{skipped:?}");
    assert!(notes.iter().any(|note| note.contains("只读")), "导入结果要说明保持了只读：{notes:?}");
    let rows = target.list_connections().await.unwrap();
    let row = rows.iter().find(|row| row.saved.id == id).expect("导入后连接还在");
    assert!(row.saved.read_only, "本机已有的只读连接不能被导入改回可写");

    // 反过来：文件里是只读、本机可写时，导入照文件走。
    let mut strict = sample_draft(Engine::Postgres);
    strict.name = "shop".into();
    strict.read_only = true;
    strict.save_password = false;
    let strict_id = source.save_connection(strict, None, None, None).await.unwrap().connection.id;
    let strict_file = dir.join("strict.json");
    crate::app::views::connections::export_rows(&source, Some(vec![strict_id.clone()]), None, &strict_file).await.unwrap();
    let mut loose = sample_draft(Engine::Postgres);
    loose.id = Some(strict_id.clone());
    loose.name = "shop".into();
    target.save_connection(loose, None, None, None).await.unwrap();
    crate::app::views::connections::import_rows(&target, &strict_file, None, crate::i18n::Locale::ZhCn).await.unwrap();
    let rows = target.list_connections().await.unwrap();
    assert!(rows.iter().find(|row| row.saved.id == strict_id).expect("连接还在").saved.read_only);
    drop((source, target));
    let _ = std::fs::remove_dir_all(dir);
}

fn inside_bounds(inner: gpui_kit::Bounds<gpui_kit::Pixels>, outer: gpui_kit::Bounds<gpui_kit::Pixels>) -> bool {
    let eps = 1.0;
    f32::from(inner.origin.x) + eps >= f32::from(outer.origin.x)
        && f32::from(inner.origin.y) + eps >= f32::from(outer.origin.y)
        && f32::from(inner.origin.x + inner.size.width) <= f32::from(outer.origin.x + outer.size.width) + eps
        && f32::from(inner.origin.y + inner.size.height) <= f32::from(outer.origin.y + outer.size.height) + eps
}

#[gpui_kit::test]
fn workspace_chrome_layers_own_target_run_and_transaction_once(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = sqlite_notes_workbench(cx, false);
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.model.open_bound_query(
                "SELECT 1".into(),
                Some("notes".into()),
                Some("笔记".into()),
                Some("main".into()),
                Some("sqlite".into()),
            );
            view.settle(cx);
        });
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
        let toolbar = window.find("toolbar").bounds();
        let tabs = window.find("tabs").bounds();
        let context = window.find("context-bar").bounds();
        let status = window.find("status").bounds();
        assert!(inside_bounds(tabs, toolbar), "页签在标题栏内");
        assert!(f32::from(context.origin.y) >= f32::from(toolbar.origin.y + toolbar.size.height) - 0.5, "上下文栏位于标题栏下方");
        assert!(f32::from(context.origin.y + context.size.height) <= f32::from(status.origin.y) + 0.5, "上下文栏在正文上方，不压状态栏");
        assert!(window.try_find("top-target").is_none(), "应用栏不再重复目标文本");
        assert!(window.try_find("status-target").is_none(), "状态栏不再重复目标或目标选择动作");
        assert!(window.try_find("status-jobs").is_none(), "状态栏不再显示无归属运行指示");
        assert!(window.try_find("status-tab-count").is_none(), "页签列表入口只归独立页签栏");
        for id in [
            "query-act-execute-query",
            "query-act-request-cancel",
            "query-act-run-script",
            "query-connection",
            "query-tx-controls",
            "query-tx-commit",
            "query-tx-rollback",
            "query-context-target",
        ] {
            assert!(window.try_find(id).is_none(), "目标/运行/事务动作唯一归上下文栏，查询页不再重复 {id}");
        }

        let target = window.find("context-bar-target");
        assert!(target.visible(), "上下文栏显示当前工作项目标");
        let label = target.label().unwrap_or_default().to_owned();
        assert!(label.contains("笔记") && label.contains("main"), "上下文栏目标完整：{label}");
        assert!(inside_bounds(target.bounds(), context), "目标在上下文栏内");

        let run = window.find("context-act-run");
        assert!(run.visible(), "上下文栏提供唯一主运行操作");
        let expected = if super::layout::context_compact(view.read(cx).model.layout().content_width) {
            "运行"
        } else {
            "运行当前语句"
        };
        assert_eq!(run.label(), Some(expected), "主运行操作标明执行范围");
        assert!(run.bounds().left() >= target.bounds().right(), "目标在左、运行在右，互不遮挡");
        assert!(inside_bounds(run.bounds(), context), "主操作在上下文栏内");

        let mode = window.find("transaction-mode");
        assert_eq!(mode.label(), Some("自动提交"), "事务控件写明当前方式");
        assert!(inside_bounds(mode.bounds(), context), "事务控件归上下文栏");
        assert!(mode.bounds().right() <= run.bounds().left(), "事务控件在运行左边");
        assert!(window.try_find("tx-begin").is_none(), "切换动作在菜单里，不和状态混在一起");
        assert!(window.try_find("status-transaction").is_none(), "自动提交只在一处写明，状态栏不重复");
    })
    .unwrap();

    cx.update_window(window, |_, _, cx| {
        view.update(cx, |view, cx| view.perform("tx-begin", cx));
    })
    .unwrap();
    assert!(
        pump_until(cx, window, &view, |view, _| {
            view.services
                .connections
                .transaction_snapshot("notes")
                .is_some_and(|snapshot| snapshot.state == crate::transaction::TransactionState::Active)
        }),
        "开始事务落到共享快照"
    );
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
        let context = window.find("context-bar").bounds();
        let strip = window.find("transaction-bar").bounds();
        let status = window.find("status").bounds();
        assert!(f32::from(strip.origin.y) >= f32::from(context.bottom()) - 0.5, "活动事务单独一条，紧跟上下文栏：{strip:?} / {context:?}");
        for id in ["tx-commit", "tx-rollback"] {
            let el = window.find(id);
            assert!(el.visible(), "活动事务提供 {id}");
            assert!(inside_bounds(el.bounds(), strip), "{id} 归事务条");
            assert!(!inside_bounds(el.bounds(), status), "{id} 不在状态栏重复");
        }
        for id in ["query-tx-controls", "query-tx-commit", "query-tx-rollback"] {
            assert!(window.try_find(id).is_none(), "活动事务唯一归事务条，查询页不再重复 {id}");
        }
    })
    .unwrap();

    // 当前工作项运行时：上下文栏显示带归属的停止/运行状态，状态栏不再出现全局无归属运行指示。
    cx.update(|cx| {
        view.update(cx, |view, _| {
            if let Some(tab) = view.model.active_mut() {
                tab.running = true;
            }
        });
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let stop = window.find("context-act-stop");
        assert!(stop.visible(), "运行态上下文栏显示停止操作");
        assert_eq!(stop.label(), Some("停止"));
        assert!(window.find("context-run-state").visible(), "运行态在上下文栏内标注");
        assert!(window.try_find("status-jobs").is_none(), "状态栏不重复无归属运行指示");
    })
    .unwrap();

    // 收尾：回滚，避免把活动事务留给同一服务；临时目录可清理。
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            if let Some(tab) = view.model.active_mut() {
                tab.running = false;
            }
            view.perform("tx-rollback", cx);
        });
    });
    let _ = pump_until(cx, window, &view, |view, _| {
        view.services
            .connections
            .transaction_snapshot("notes")
            .is_some_and(|snapshot| snapshot.state == crate::transaction::TransactionState::Idle)
    });
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// T9：离屏核验入口（默认忽略）。
//
// 真实 Windows 渲染器 + 隐藏窗口（`show: false`、`focus: false`）：窗口从不显示、不抢焦点，
// 不调用任何系统级输入或截屏接口；画面由 `Window::render_to_image` 画进离屏纹理后读回像素。
// 状态全部走 crate 内 API（`perform`、模型字段、`plant_*`、服务夹具）与窗口内的合成事件
// （`TestWindowExt` 的 click / press 只向窗口自身派发事件，不触碰系统输入）。
// 只在显式 `-- --ignored offscreen_verification_capture` 时运行；普通 `cargo test` 不受影响。
//
// 环境变量：
//   RILLSQL_T9_OUT   必填：截图输出目录
//   RILLSQL_T9_DATA  可选：隔离的数据目录（默认 %PUBLIC%\rillsql-t9\data；不用 temp_dir 是因为
//                     临时目录带本机账户名，会被渲染进截图里的路径）
//   RILLSQL_T9_ONLY  可选：只跑名字里含该子串的用例
// ============================================================================

static T9_CRC: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();

fn t9_crc_table() -> &'static [u32; 256] {
    T9_CRC.get_or_init(|| {
        let mut table = [0u32; 256];
        for (index, slot) in table.iter_mut().enumerate() {
            let mut value = index as u32;
            for _ in 0..8 {
                value = if value & 1 == 1 { 0xEDB8_8320 ^ (value >> 1) } else { value >> 1 };
            }
            *slot = value;
        }
        table
    })
}

fn t9_crc32(chunks: &[&[u8]]) -> u32 {
    let table = t9_crc_table();
    let mut crc = 0xFFFF_FFFFu32;
    for chunk in chunks {
        for byte in chunk.iter() {
            crc = table[((crc ^ *byte as u32) & 0xFF) as usize] ^ (crc >> 8);
        }
    }
    crc ^ 0xFFFF_FFFF
}

fn t9_adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for byte in chunk {
            a += *byte as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

const T9_LEN_BASE: [u16; 29] = [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const T9_LEN_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const T9_DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const T9_DIST_EXTRA: [u8; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];

struct T9BitWriter {
    out: Vec<u8>,
    acc: u64,
    bits: u32,
}

impl T9BitWriter {
    fn new() -> Self {
        Self { out: Vec::new(), acc: 0, bits: 0 }
    }

    /// 原始比特：低位在前。
    fn put(&mut self, value: u32, count: u32) {
        if count == 0 {
            return;
        }
        self.acc |= (value as u64) << self.bits;
        self.bits += count;
        while self.bits >= 8 {
            self.out.push((self.acc & 0xFF) as u8);
            self.acc >>= 8;
            self.bits -= 8;
        }
    }

    /// 霍夫曼码：高位在前。
    fn put_code(&mut self, code: u32, count: u32) {
        for index in (0..count).rev() {
            self.put((code >> index) & 1, 1);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.out.push((self.acc & 0xFF) as u8);
        }
        self.out
    }
}

fn t9_fixed_symbol(writer: &mut T9BitWriter, symbol: u32) {
    match symbol {
        0..=143 => writer.put_code(0x30 + symbol, 8),
        144..=255 => writer.put_code(0x190 + (symbol - 144), 9),
        256..=279 => writer.put_code(symbol - 256, 7),
        _ => writer.put_code(0xC0 + (symbol - 280), 8),
    }
}

fn t9_hash3(bytes: &[u8]) -> usize {
    ((bytes[0] as usize) << 10 ^ (bytes[1] as usize) << 5 ^ bytes[2] as usize) & ((1 << 15) - 1)
}

/// 固定霍夫曼 + 贪心 LZ77：不依赖任何压缩库，输出标准 deflate 流。
fn t9_deflate(data: &[u8]) -> Vec<u8> {
    let mut writer = T9BitWriter::new();
    writer.put(1, 1); // 最后一个块
    writer.put(1, 2); // 固定霍夫曼
    let mut head = vec![-1i32; 1 << 15];
    let mut prev = vec![-1i32; data.len().max(1)];
    let mut pos = 0usize;
    while pos < data.len() {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        if pos + 3 <= data.len() {
            let hash = t9_hash3(&data[pos..pos + 3]);
            let mut candidate = head[hash];
            let mut chain = 0;
            while candidate >= 0 && chain < 16 {
                let from = candidate as usize;
                if pos - from > 32768 {
                    break;
                }
                let limit = (data.len() - pos).min(258);
                let mut len = 0usize;
                while len < limit && data[from + len] == data[pos + len] {
                    len += 1;
                }
                if len > best_len {
                    best_len = len;
                    best_dist = pos - from;
                    if len >= 258 {
                        break;
                    }
                }
                candidate = prev[from];
                chain += 1;
            }
            prev[pos] = head[hash];
            head[hash] = pos as i32;
        }
        if best_len >= 3 {
            let mut length_index = 28usize;
            while length_index > 0 && T9_LEN_BASE[length_index] as usize > best_len {
                length_index -= 1;
            }
            t9_fixed_symbol(&mut writer, 257 + length_index as u32);
            if T9_LEN_EXTRA[length_index] > 0 {
                writer.put((best_len - T9_LEN_BASE[length_index] as usize) as u32, T9_LEN_EXTRA[length_index] as u32);
            }
            let mut dist_index = 29usize;
            while dist_index > 0 && T9_DIST_BASE[dist_index] as usize > best_dist {
                dist_index -= 1;
            }
            writer.put_code(dist_index as u32, 5);
            if T9_DIST_EXTRA[dist_index] > 0 {
                writer.put((best_dist - T9_DIST_BASE[dist_index] as usize) as u32, T9_DIST_EXTRA[dist_index] as u32);
            }
            for offset in 1..best_len {
                let at = pos + offset;
                if at + 3 <= data.len() {
                    let hash = t9_hash3(&data[at..at + 3]);
                    prev[at] = head[hash];
                    head[hash] = at as i32;
                }
            }
            pos += best_len;
        } else {
            t9_fixed_symbol(&mut writer, data[pos] as u32);
            pos += 1;
        }
    }
    t9_fixed_symbol(&mut writer, 256);
    writer.finish()
}

fn t9_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&t9_crc32(&[kind, data]).to_be_bytes());
}

/// RGBA8、无过滤、单个 IDAT 的 PNG。
pub(super) fn t9_png(pixels: &[u8], width: u32, height: u32) -> Vec<u8> {
    let stride = width as usize * 4;
    let mut raw = Vec::with_capacity((stride + 1) * height as usize);
    for row in 0..height as usize {
        raw.push(0u8);
        raw.extend_from_slice(&pixels[row * stride..(row + 1) * stride]);
    }
    let mut zlib = Vec::with_capacity(raw.len() / 4 + 64);
    zlib.extend_from_slice(&[0x78, 0x01]);
    zlib.extend_from_slice(&t9_deflate(&raw));
    zlib.extend_from_slice(&t9_adler32(&raw).to_be_bytes());
    let mut out = Vec::with_capacity(zlib.len() + 64);
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    t9_chunk(&mut out, b"IHDR", &header);
    t9_chunk(&mut out, b"IDAT", &zlib);
    t9_chunk(&mut out, b"IEND", &[]);
    out
}

struct T9BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u32,
}

impl<'a> T9BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, bit: 0 }
    }

    fn bit(&mut self) -> Result<u32, String> {
        if self.pos >= self.data.len() {
            return Err("压缩流提前结束".to_owned());
        }
        let value = (self.data[self.pos] >> self.bit) & 1;
        self.bit += 1;
        if self.bit == 8 {
            self.bit = 0;
            self.pos += 1;
        }
        Ok(value as u32)
    }

    fn bits(&mut self, count: u32) -> Result<u32, String> {
        let mut value = 0u32;
        for index in 0..count {
            value |= self.bit()? << index;
        }
        Ok(value)
    }

    fn align(&mut self) {
        if self.bit != 0 {
            self.bit = 0;
            self.pos += 1;
        }
    }
}

fn t9_fixed_symbol_read(reader: &mut T9BitReader<'_>) -> Result<u32, String> {
    let mut code = 0u32;
    let mut len = 0u32;
    loop {
        code = (code << 1) | reader.bit()?;
        len += 1;
        if len == 7 && code <= 0x17 {
            return Ok(code + 256);
        }
        if len == 8 && (0x30..=0xBF).contains(&code) {
            return Ok(code - 0x30);
        }
        if len == 8 && (0xC0..=0xC7).contains(&code) {
            return Ok(code - 0xC0 + 280);
        }
        if len == 9 && (0x190..=0x1FF).contains(&code) {
            return Ok(code - 0x190 + 144);
        }
        if len > 9 {
            return Err("固定霍夫曼码非法".to_owned());
        }
    }
}

fn t9_inflate(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut reader = T9BitReader::new(data);
    let mut out: Vec<u8> = Vec::new();
    loop {
        let last = reader.bit()?;
        let kind = reader.bits(2)?;
        match kind {
            0 => {
                reader.align();
                if reader.pos + 4 > reader.data.len() {
                    return Err("存储块头不完整".to_owned());
                }
                let len = u16::from_le_bytes([reader.data[reader.pos], reader.data[reader.pos + 1]]) as usize;
                let check = u16::from_le_bytes([reader.data[reader.pos + 2], reader.data[reader.pos + 3]]) as usize;
                if len ^ 0xFFFF != check {
                    return Err("存储块长度校验失败".to_owned());
                }
                reader.pos += 4;
                if reader.pos + len > reader.data.len() {
                    return Err("存储块数据不完整".to_owned());
                }
                out.extend_from_slice(&reader.data[reader.pos..reader.pos + len]);
                reader.pos += len;
            }
            1 => loop {
                let symbol = t9_fixed_symbol_read(&mut reader)?;
                if symbol < 256 {
                    out.push(symbol as u8);
                    continue;
                }
                if symbol == 256 {
                    break;
                }
                let index = (symbol - 257) as usize;
                if index >= 29 {
                    return Err("长度码非法".to_owned());
                }
                let length = T9_LEN_BASE[index] as usize + reader.bits(T9_LEN_EXTRA[index] as u32)? as usize;
                let mut dist_code = 0u32;
                for _ in 0..5 {
                    dist_code = (dist_code << 1) | reader.bit()?;
                }
                let dist_index = dist_code as usize;
                if dist_index >= 30 {
                    return Err("距离码非法".to_owned());
                }
                let distance = T9_DIST_BASE[dist_index] as usize + reader.bits(T9_DIST_EXTRA[dist_index] as u32)? as usize;
                if distance > out.len() {
                    return Err("距离越界".to_owned());
                }
                let start = out.len() - distance;
                for offset in 0..length {
                    let byte = out[start + offset];
                    out.push(byte);
                }
            },
            _ => return Err("只支持存储块与固定霍夫曼块".to_owned()),
        }
        if last == 1 {
            break;
        }
    }
    Ok(out)
}

/// 读回自己写出的 PNG：逐块校验 CRC、还原 deflate、核对 Adler32 与像素。
pub(super) fn t9_png_decode(path: &std::path::Path) -> Result<(u32, u32, Vec<u8>), String> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    if bytes.len() < 8 || bytes[..8] != [137, 80, 78, 71, 13, 10, 26, 10] {
        return Err("PNG 签名不对".to_owned());
    }
    let mut pos = 8usize;
    let (mut width, mut height) = (0u32, 0u32);
    let mut idat: Vec<u8> = Vec::new();
    let mut ended = false;
    while pos + 8 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]) as usize;
        if pos + 12 + len > bytes.len() {
            return Err("块不完整".to_owned());
        }
        let kind = &bytes[pos + 4..pos + 8];
        let data = &bytes[pos + 8..pos + 8 + len];
        let crc = u32::from_be_bytes([bytes[pos + 8 + len], bytes[pos + 9 + len], bytes[pos + 10 + len], bytes[pos + 11 + len]]);
        if t9_crc32(&[kind, data]) != crc {
            return Err(format!("CRC 不一致：{}", String::from_utf8_lossy(kind)));
        }
        match kind {
            b"IHDR" => {
                width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
                if data[8] != 8 || data[9] != 6 || data[10] != 0 || data[11] != 0 || data[12] != 0 {
                    return Err("只支持 RGBA8、无过滤、不交织".to_owned());
                }
            }
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => {
                ended = true;
                break;
            }
            _ => {}
        }
        pos += 12 + len;
    }
    if !ended {
        return Err("没有 IEND".to_owned());
    }
    if idat.len() < 6 || idat[0] != 0x78 {
        return Err("zlib 头不对".to_owned());
    }
    let body = &idat[2..idat.len() - 4];
    let adler = u32::from_be_bytes([idat[idat.len() - 4], idat[idat.len() - 3], idat[idat.len() - 2], idat[idat.len() - 1]]);
    let raw = t9_inflate(body)?;
    if t9_adler32(&raw) != adler {
        return Err("Adler32 不一致".to_owned());
    }
    let stride = width as usize * 4;
    if raw.len() != (stride + 1) * height as usize {
        return Err(format!("行数据长度不对：{} != {}", raw.len(), (stride + 1) * height as usize));
    }
    let mut pixels = Vec::with_capacity(stride * height as usize);
    for row in 0..height as usize {
        let start = row * (stride + 1);
        if raw[start] != 0 {
            return Err("只支持无过滤行".to_owned());
        }
        pixels.extend_from_slice(&raw[start + 1..start + 1 + stride]);
    }
    Ok((width, height, pixels))
}

#[derive(Clone)]
struct T9Cell {
    locale: &'static str,
    theme: &'static str,
    density: &'static str,
    width: f32,
    height: f32,
    focus: bool,
}

impl T9Cell {
    fn new(locale: &'static str, theme: &'static str, density: &'static str, width: f32, height: f32, focus: bool) -> Self {
        Self { locale, theme, density, width, height, focus }
    }

    fn tag(&self) -> String {
        format!("{}_{}_{}_{}x{}", self.locale, self.theme, self.density, self.width as i32, self.height as i32)
    }

    fn locale_command(&self) -> &'static str {
        if self.locale == "en" {
            "locale-en"
        } else {
            "locale-zh"
        }
    }

    fn theme_command(&self) -> &'static str {
        if self.theme == "dark" {
            "theme-dark"
        } else {
            "theme-light"
        }
    }

    fn density_command(&self) -> &'static str {
        match self.density {
            "compact" => "density-compact",
            "relaxed" => "density-relaxed",
            _ => "density-standard",
        }
    }
}

fn t9_cells() -> Vec<T9Cell> {
    vec![
        T9Cell::new("en", "dark", "standard", 1360., 900., true),
        T9Cell::new("en", "dark", "standard", 760., 820., false),
        T9Cell::new("en", "dark", "standard", 640., 800., false),
        T9Cell::new("zh", "light", "standard", 1360., 900., false),
        T9Cell::new("zh", "light", "standard", 760., 820., false),
        T9Cell::new("en", "dark", "compact", 760., 820., false),
        T9Cell::new("en", "dark", "relaxed", 760., 820., false),
        T9Cell::new("en", "light", "standard", 1360., 900., false),
    ]
}

const T9_SCENARIOS: [&str; 13] = [
    "conn-form-readonly-switch",
    "explorer-tab-status-readonly",
    "grid-readonly-marker",
    "grid-readonly-reason-writable",
    "write-refused",
    "exchange-full-export-confirm",
    "export-task-sent-statement",
    "import-create-table-confirm",
    "settings-snippets",
    "settings-keybindings-rebind",
    "settings-keybinding-restore-revokes",
    "plan-menu-two-modes",
    "plan-actual-vs-estimated",
];

const T9_FOCUS_SCENARIOS: [&str; 4] = [
    "focus-snippet-save",
    "focus-snippet-delete-trap",
    "focus-snippet-form-cancel",
    "focus-settings-section-switch",
];

fn t9_statement(sql: &str, sent: Option<&str>, columns: &[&str], rows: Vec<Vec<&str>>) -> crate::query::desk::StatementView {
    crate::query::desk::StatementView {
        sql: sql.to_owned(),
        sent_sql: sent.map(str::to_owned),
        rewrite: None,
        rewrite_anchor: None,
        status: "ok".to_owned(),
        message: String::new(),
        columns: columns.iter().map(|name| (*name).to_owned()).collect(),
        rows: rows.into_iter().map(|row| row.into_iter().map(|cell| Some(cell.to_owned())).collect()).collect(),
        truncated: false,
        affected: None,
        elapsed_ms: Some(3),
        error_at: None,
        error_code: None,
        error: None,
        range: None,
        error_mark: None,
        result_set: None,
    }
}

pub(super) fn t9_plan_statement() -> crate::query::desk::StatementView {
    let json = r#"[{"Plan": {"Node Type": "Hash Join", "Join Type": "Inner", "Total Cost": 90.0, "Plan Rows": 1800,
        "Actual Total Time": 12.5, "Actual Rows": 1700, "Actual Loops": 3,
        "Plans": [{"Node Type": "Seq Scan", "Relation Name": "orders", "Total Cost": 55.0, "Plan Rows": 5000,
                   "Actual Total Time": 4.25, "Actual Rows": 4990, "Actual Loops": 1}]}}]"#;
    t9_statement(
        "EXPLAIN (ANALYZE, FORMAT JSON) SELECT * FROM orders o JOIN customers c ON c.id = o.customer_id",
        None,
        &["QUERY PLAN"],
        vec![vec![json]],
    )
}

struct T9Fixture {
    services: Arc<AppServices>,
    rows: Vec<ConnectionRecord>,
    export_path: std::path::PathBuf,
    import_path: std::path::PathBuf,
    /// 只读连接背后的库文件：写入被拒之后要重新读一遍，确认服务器侧没有变化。
    read_only_file: std::path::PathBuf,
}

/// 隔离的 SQLite 夹具：两条真实连接（一条只读、一条可写）与两张通用表。
fn t9_fixture(data: &std::path::Path) -> T9Fixture {
    let (tx, rx) = std::sync::mpsc::channel();
    let directory = data.to_path_buf();
    crate::app::views::grid::runtime_for_views().spawn(async move {
        let read_only_file = directory.join("demo-uat.sqlite");
        let writable_file = directory.join("shop-main.sqlite");
        for (path, statements) in [
            (
                &read_only_file,
                vec![
                    "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, city TEXT)".to_owned(),
                    "INSERT INTO customers (id, name, city) VALUES (1, 'ada', 'berlin'), (2, 'linus', 'oslo'), (3, 'grace', 'york')".to_owned(),
                ],
            ),
            (
                &writable_file,
                vec![
                    "CREATE TABLE orders (id INTEGER PRIMARY KEY, label TEXT NOT NULL, amount INTEGER)".to_owned(),
                    "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL)".to_owned(),
                    "INSERT INTO customers (id, name) VALUES (1, 'ada'), (2, 'linus')".to_owned(),
                ],
            ),
        ] {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(path).create_if_missing(true))
                .await
                .expect("fixture pool");
            for sql in statements {
                // 夹具语句由用例自己给出，不接收外部输入。
                sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&pool).await.expect("fixture statement");
            }
            pool.close().await;
        }
        // 可写库里放 500 行订单，供全量导出核对行数。
        {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&writable_file))
                .await
                .expect("writable pool");
            for index in 1..=500i64 {
                sqlx::query("INSERT INTO orders (id, label, amount) VALUES (?, ?, ?)")
                    .bind(index)
                    .bind(format!("order-{index}"))
                    .bind(index * 10)
                    .execute(&pool)
                    .await
                    .expect("order row");
            }
            pool.close().await;
        }
        let export_dir = directory.join("export");
        std::fs::create_dir_all(&export_dir).expect("export dir");
        let import_path = directory.join("import-orders.csv");
        std::fs::write(&import_path, "id,label,amount\n1,order-1,10\n2,order-2,20\n3,order-3,30\n").expect("import csv");

        let services = Arc::new(AppServices::new(Arc::new(Service::new_for_test(directory.join("connections.sqlite")))));
        for (id, name, path, read_only) in [
            ("ro", "demo-uat", &read_only_file, true),
            ("rw", "shop-main", &writable_file, false),
        ] {
            let mut draft = crate::connections::model::ConnectionDraft::blank(Engine::Sqlite);
            draft.id = Some(id.to_owned());
            draft.name = name.to_owned();
            draft.file_path = path.display().to_string();
            draft.read_only = read_only;
            services
                .connections
                .save(draft, crate::connections::model::SecretInput::default())
                .await
                .map_err(|error| error.message())
                .expect("save connection");
            let outcome = services
                .connections
                .open(id, crate::connections::model::SecretInput::default())
                .await
                .expect("open connection");
            assert!(outcome.connected, "夹具连接没有打开：{}", id);
        }
        {
            let mut draft = crate::connections::model::ConnectionDraft::blank(Engine::Postgres);
            draft.id = Some("pg".to_owned());
            draft.name = "pg-demo".to_owned();
            draft.host = "127.0.0.1".to_owned();
            draft.port = "5432".to_owned();
            draft.database = "shop".to_owned();
            draft.username = "postgres".to_owned();
            services
                .connections
                .save(draft, crate::connections::model::SecretInput::default())
                .await
                .map_err(|error| error.message())
                .expect("save pg connection");
        }
        let _ = tx.send((
            services,
            vec![record_for("ro", "demo-uat", Engine::Sqlite), record_for("rw", "shop-main", Engine::Sqlite), record_for("pg", "pg-demo", Engine::Postgres)],
            export_dir.join("orders-full.csv"),
            import_path,
            read_only_file,
        ));
    });
    let (services, mut rows, export_path, import_path, read_only_file) = rx.recv_timeout(std::time::Duration::from_secs(120)).expect("T9 夹具");
    // 模型里的连接行与真实配置一致：只读那条打开只读。
    if let Some(row) = rows.iter_mut().find(|row| row.saved.id == "ro") {
        row.saved.read_only = true;
    }
    T9Fixture { services, rows, export_path, import_path, read_only_file }
}

/// 直接读夹具库（不经应用会话）：返回 customers 的全部行，用来确认写入被拒之后服务器侧没有变化。
async fn t9_read_customers(path: std::path::PathBuf) -> Result<Vec<(i64, String, Option<String>)>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    crate::app::views::grid::runtime_for_views().spawn(async move {
        let result = async {
            use sqlx::Row as _;
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path))
                .await
                .map_err(|error| error.to_string())?;
            let rows = sqlx::query("SELECT id, name, city FROM customers ORDER BY id")
                .fetch_all(&pool)
                .await
                .map_err(|error| error.to_string())?;
            let mut out = Vec::new();
            for row in rows {
                out.push((row.get::<i64, _>(0), row.get::<String, _>(1), row.get::<Option<String>, _>(2)));
            }
            pool.close().await;
            Ok(out)
        }
        .await;
        let _ = tx.send(result);
    });
    rx.await.map_err(|error| error.to_string())?
}

pub(super) async fn t9_wait(cx: &mut gpui_kit::AsyncApp, millis: u64) {
    cx.background_executor().timer(std::time::Duration::from_millis(millis)).await;
}

pub(super) async fn t9_poll<F>(cx: &mut gpui_kit::AsyncApp, millis: u64, mut ready: F) -> bool
where
    F: FnMut(&mut gpui_kit::AsyncApp) -> bool,
{
    let mut waited = 0u64;
    loop {
        if ready(cx) {
            return true;
        }
        if waited >= millis {
            return false;
        }
        t9_wait(cx, 50).await;
        waited += 50;
    }
}

pub(super) fn t9_open_window(
    cx: &mut gpui_kit::App,
    services: Arc<AppServices>,
    width: f32,
    height: f32,
) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<super::view::Workbench>) {
    let bounds = gpui_kit::Bounds {
        origin: gpui_kit::Point::default(),
        size: gpui_kit::size(gpui_kit::px(width), gpui_kit::px(height)),
    };
    let (window, view) = gpui_kit::open_window(
        gpui_kit::WindowOptions {
            window_bounds: Some(gpui_kit::WindowBounds::Windowed(bounds)),
            show: false,
            focus: false,
            ..Default::default()
        },
        cx,
        |window, cx| cx.new(|cx| super::view::Workbench::with_services(window, cx, services, false)),
    )
    .expect("offscreen window");
    let shell = view.read(cx).shell().clone();
    crate::app::install_workbench_actions(cx, &view);
    crate::app::install_menus(cx, &shell);
    (window, view)
}

pub(super) async fn t9_resize(
    window: gpui_kit::AnyWindowHandle,
    cx: &mut gpui_kit::AsyncApp,
    width: f32,
    height: f32,
) -> Result<(), String> {
    let size = gpui_kit::size(gpui_kit::px(width), gpui_kit::px(height));
    let mut actual = (0., 0.);
    // 原生窗口缩小时，旧尺寸同样大于目标。等待工作台实际读取的视口双向收敛。
    for attempt in 0..240 {
        if matches!(attempt, 0 | 8 | 40) {
            window.update(cx, |_, window, _| window.resize(size)).map_err(|error| error.to_string())?;
        }
        t9_wait(cx, 25).await;
        let now = window.update(cx, |_, window, _| window.viewport_size()).map_err(|error| error.to_string())?;
        actual = (f32::from(now.width), f32::from(now.height));
        if (actual.0 - width).abs() < 0.5 && (actual.1 - height).abs() < 0.5 {
            return Ok(());
        }
    }
    Err(format!("等待视口 {width}×{height} 超时，实际 {}×{}", actual.0, actual.1))
}

/// 本次运行写出的 PNG 数量：跑完要核对，免得中途提前退出也能「零失败」。
static T9_FILES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

async fn t9_shot(
    window: gpui_kit::AnyWindowHandle,
    cx: &mut gpui_kit::AsyncApp,
    out: &std::path::Path,
    stem: &str,
) -> Result<(u32, u32), String> {
    for _ in 0..3 {
        t9_wait(cx, 40).await;
    }
    let image = window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            window.render_to_image()
        })
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    let (width, height) = (image.width(), image.height());
    let pixels = image.as_raw();
    if pixels.len() != width as usize * height as usize * 4 {
        return Err(format!("像素长度不对：{} != {}", pixels.len(), width as usize * height as usize * 4));
    }
    let path = out.join(format!("{stem}.png"));
    let encoded = t9_png(pixels, width, height);
    std::fs::write(&path, &encoded).map_err(|error| error.to_string())?;
    let (decoded_width, decoded_height, decoded) = t9_png_decode(&path)?;
    if decoded_width != width || decoded_height != height || decoded != *pixels {
        return Err(format!("{stem}：写出的 PNG 读回后与画面不一致"));
    }
    println!("T9 SHOT {stem} {width}x{height} {} bytes", encoded.len());
    T9_FILES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok((width, height))
}

fn t9_query_tab(view: &gpui_kit::Entity<super::view::Workbench>, cx: &mut gpui_kit::App, connection: &str, name: &str, database: &str, engine: &str, sql: &str) {
    view.update(cx, |view, cx| {
        view.perform("new-query", cx);
        let tab = view.model.active_tab.clone().expect("query item");
        view.model.set_query_target(&tab, Some(connection.to_owned()), Some(name.to_owned()), Some(database.to_owned()), Some(engine.to_owned()));
        query_item(&mut view.model).draft = sql.to_owned();
        cx.notify();
    });
}

// 离屏窗口可能直到截图才画第一帧。先启动抽屉入场动画，再等待它结束。
async fn t9_settle_exchange(window: gpui_kit::AnyWindowHandle, cx: &mut gpui_kit::AsyncApp) -> Result<(), String> {
    window.update(cx, |_, window, cx| window.render_frame(cx)).map_err(|error| error.to_string())?;
    t9_wait(cx, crate::ui::kit::Motion::FAST.as_millis() as u64 + 40).await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn t9_scenario(
    name: &str,
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<super::view::Workbench>,
    fixture: &T9Fixture,
    out: &std::path::Path,
    stem: &str,
) -> Result<(), String> {
    match name {
        "conn-form-readonly-switch" => {
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.model.connections.rows = fixture.rows.clone();
                    view.model.connections.loaded = true;
                    view.perform("new-connection", cx);
                    cx.notify();
                })
            });
            t9_wait(cx, 400).await;
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    let toggled = view.model.connections.toggle_read_only();
                    assert!(toggled, "只读开关应当在草稿上翻转");
                    cx.notify();
                })
            });
            t9_shot(window, cx, out, stem).await?;
        }
        "explorer-tab-status-readonly" => {
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.model.connections.rows = fixture.rows.clone();
                    view.model.connections.loaded = true;
                    view.model.shell.sidebar_open = true;
                    cx.notify();
                });
                t9_query_tab(view, cx, "ro", "demo-uat", "main", "sqlite", "SELECT id, name FROM customers");
            });
            t9_wait(cx, 500).await;
            t9_shot(window, cx, out, stem).await?;
        }
        "grid-readonly-marker" => {
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.model.connections.rows = fixture.rows.clone();
                    view.model.connections.loaded = true;
                    view.model.shell.sidebar_open = true;
                    view.perform("open-table:ro|demo-uat|main||customers|sqlite|dev", cx);
                    view.settle(cx);
                    cx.notify();
                })
            });
            // 离屏窗口不会自己出帧：表格面板在绘制时才建，轮询里要主动画。
            let loaded = t9_poll(cx, 20000, |cx| {
                let _ = window.update(cx, |_, window, cx| window.render_frame(cx));
                cx.update(|cx| !view.read(cx).table_cell(0, 0, cx).is_empty())
            })
            .await;
            println!("T9 grid loaded={loaded}");
            if !loaded {
                return Err("只读连接的表数据网格 20 秒内没有读到行".to_owned());
            }
            cx.update(|cx| {
                fixture.services.query.note_read_only("ro", true);
                view.update(cx, |view, cx| view.sync_read_only_panes(cx));
            });
            t9_wait(cx, 400).await;
            let reason = cx.update(|cx| view.read(cx).table_pane(cx).expect("表网格").read(cx).menu_facts().readonly_reason);
            println!("T9 table grid readonly_reason={reason}");
            if reason.trim().is_empty() {
                return Err("只读连接的表数据网格没有给出只读原因".to_owned());
            }
            t9_shot(window, cx, out, stem).await?;
        }
        "grid-readonly-reason-writable" => {
            // 可写连接上不可编辑的查询结果用的是同一枚只读徽标，原因不同。
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.model.connections.rows = fixture.rows.clone();
                    view.model.connections.loaded = true;
                    view.model.shell.sidebar_open = true;
                    cx.notify();
                });
                t9_query_tab(view, cx, "rw", "shop-main", "main", "sqlite", "SELECT COUNT(*) AS total FROM orders");
            });
            t9_wait(cx, 400).await;
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    let pane = view.query().clone();
                    pane.update(cx, |pane, cx| {
                        pane.plant_run(vec![t9_statement("SELECT COUNT(*) AS total FROM orders", None, &["total"], vec![vec!["500"]])], cx);
                    });
                })
            });
            t9_wait(cx, 500).await;
            let reason = cx.update(|cx| view.read(cx).query().read(cx).grid_menu_facts(cx).readonly_reason);
            println!("T9 writable-connection grid readonly_reason={reason}");
            if reason.trim().is_empty() {
                return Err("可写连接上的聚合结果没有给出只读原因".to_owned());
            }
            t9_shot(window, cx, out, stem).await?;
        }
        "write-refused" => {
            let sql = "UPDATE customers SET city = 'lyon' WHERE id = 1";
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.model.connections.rows = fixture.rows.clone();
                    view.model.connections.loaded = true;
                    view.model.shell.sidebar_open = true;
                    cx.notify();
                });
                t9_query_tab(view, cx, "ro", "demo-uat", "main", "sqlite", sql);
            });
            // 隐藏窗口不会定时绘制。像真实用户一样，等活动编辑器显示待执行的 SQL 再触发运行。
            window.update(cx, |_, window, cx| {
                view.update(cx, |view, cx| view.settle(cx));
                window.render_frame(cx);
            }).map_err(|error| error.to_string())?;
            if !cx.update(|cx| view.read(cx).query_editor_text(cx) == sql) {
                return Err("只读查询编辑器未显示待执行的 UPDATE".to_owned());
            }
            cx.update(|cx| view.update(cx, |view, cx| view.perform("execute-query", cx)));
            let refused = t9_poll(cx, 15000, |cx| {
                cx.update(|cx| !view.read(cx).query_note(cx).is_empty())
            })
            .await;
            println!("T9 write refused note={refused}");
            if !refused {
                return Err("只读连接上的 UPDATE 15 秒内没有给出拒绝说明".to_owned());
            }
            // 拒绝原因完整写在「消息」页：切过去再截图，状态栏那一行是截断的。
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    let pane = view.query().clone();
                    pane.update(cx, |pane, cx| pane.command("query-view:messages", cx));
                })
            });
            t9_wait(cx, 400).await;
            t9_shot(window, cx, out, stem).await?;
            // 拒绝之后服务器侧必须原样：重新读一遍只读连接的库文件，比对行数与每一行的值。
            let rows = t9_read_customers(fixture.read_only_file.clone()).await?;
            let expected = vec![
                (1i64, "ada".to_owned(), Some("berlin".to_owned())),
                (2i64, "linus".to_owned(), Some("oslo".to_owned())),
                (3i64, "grace".to_owned(), Some("york".to_owned())),
            ];
            println!("T9 write refused server rows={rows:?}");
            if rows != expected {
                return Err(format!("写入被拒之后服务器数据变了：{rows:?}，期望 {expected:?}"));
            }
        }
        "exchange-full-export-confirm" => {
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.model.connections.rows = fixture.rows.clone();
                    view.model.connections.loaded = true;
                    view.model.shell.sidebar_open = true;
                    cx.notify();
                });
                t9_query_tab(view, cx, "rw", "shop-main", "main", "sqlite", "SELECT id, label FROM orders");
            });
            t9_wait(cx, 400).await;
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    let pane = view.query().clone();
                    pane.update(cx, |pane, cx| {
                        let mut statement = t9_statement(
                            "SELECT id, label FROM orders",
                            Some("SELECT id, label FROM orders LIMIT 100"),
                            &["id", "label"],
                            vec![vec!["1", "order-1"], vec!["2", "order-2"]],
                        );
                        statement.truncated = true;
                        pane.plant_run(vec![statement], cx);
                    });
                    view.perform("open-exchange", cx);
                })
            });
            t9_settle_exchange(window, cx).await?;
            cx.update(|cx| view.update(cx, |view, cx| view.perform("exchange-export-full", cx)));
            t9_wait(cx, 400).await;
            t9_shot(window, cx, out, stem).await?;
        }
        "export-task-sent-statement" => {
            let sql = "SELECT id, label FROM orders";
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.model.connections.rows = fixture.rows.clone();
                    view.model.connections.loaded = true;
                    view.model.shell.sidebar_open = true;
                    cx.notify();
                });
                t9_query_tab(view, cx, "rw", "shop-main", "main", "sqlite", sql);
            });
            t9_wait(cx, 400).await;
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    let pane = view.query().clone();
                    pane.update(cx, |pane, cx| {
                        let mut statement = t9_statement(sql, Some("SELECT id, label FROM orders LIMIT 100"), &["id", "label"], vec![vec!["1", "order-1"]]);
                        statement.truncated = true;
                        pane.plant_run(vec![statement], cx);
                    });
                    view.perform("open-exchange", cx);
                })
            });
            t9_settle_exchange(window, cx).await?;
            // 上一格的导出文件还在的话，这次导出会被拒：先删掉，保证每格都真的重新执行一遍。
            let _ = std::fs::remove_file(&fixture.export_path);
            // 和真实保存对话框一样先规范化父目录，校验面板中的路径仍可直接使用。
            let target = crate::app::accept_save_path(&fixture.export_path)?;
            let path = target.display().to_string();
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    let request = crate::grid::commands::ExportRequest {
                        id: format!("full-{}", uuid::Uuid::new_v4()),
                        mode: "query".to_owned(),
                        table: crate::grid::commands::TableRef {
                            connection_id: "rw".to_owned(),
                            database: "main".to_owned(),
                            schema: String::new(),
                            table: "query-result".to_owned(),
                            engine: "sqlite".to_owned(),
                            include_foreign_keys: false,
                        },
                        filters: Vec::new(),
                        sort: None,
                        search: None,
                        filter_expression: None,
                        limit: 0,
                        truncated: false,
                        statement: sql.to_owned(),
                        acknowledged: true,
                        path: path.clone(),
                        delimiter: ",".to_owned(),
                        null_token: "NULL".to_owned(),
                        bom: true,
                        header: true,
                        format: "csv".to_owned(),
                    };
                    let pane = view.exchange.clone();
                    pane.update(cx, |pane, _cx| pane.stage_export(request));
                    // 只替换系统保存对话框，确认流程仍走用户实际执行的两步。
                    view.perform("exchange-export-full", cx);
                    view.perform("exchange-full-confirm", cx);
                })
            });
            let finished = t9_poll(cx, 60000, |cx| {
                cx.update(|cx| view.read(cx).exchange_tasks(cx).iter().any(|task| !task.running_now() && task.sent_sql.is_some()))
            })
            .await;
            t9_shot(window, cx, out, &format!("{stem}-top")).await?;
            t9_scroll_shots(window, cx, out, stem, &[-700.0, -900.0]).await?;
            let detail = cx.update(|cx| {
                let view = view.read(cx);
                let tasks = view.exchange_tasks(cx);
                let sent = tasks.iter().filter_map(|task| task.sent_sql.clone()).collect::<Vec<_>>();
                (sent, view.query_editor_text(cx), view.query().read(cx).draft(), view.exchange_text(cx))
            });
            println!("T9 export finished={finished} sent={:?} editor={:?} draft={:?}", detail.0, detail.1, detail.2);
            if !finished {
                println!("T9 export panel text={}", detail.3);
                return Err(format!("全量导出 60 秒内没有产出带实际发送语句的任务：{}", detail.3));
            }
            let shown = crate::export::display_path(&target);
            if !target.is_file() || detail.3.contains(r"\\?\") || !detail.3.lines().any(|line| line == shown) {
                return Err("完成提示应单独一行显示导出路径，不带 Windows 内部路径前缀".into());
            }
            if detail.0.first().map(String::as_str) != Some(sql) {
                return Err(format!("任务详情里的实际发送语句与用户语句不一致：{:?}", detail.0));
            }
            if detail.1 != sql && detail.2 != sql {
                return Err(format!("编辑器文本与用户语句不一致：{:?}", detail.1));
            }
        }
        "import-create-table-confirm" => {
            // 来源工作项是一张真实存在的表；面板来源改成一张库里没有的表，导入目标因此进入「建表并导入」。
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.model.connections.rows = fixture.rows.clone();
                    view.model.connections.loaded = true;
                    view.model.shell.sidebar_open = true;
                    view.perform("open-table:rw|shop-main|main||orders|sqlite|dev", cx);
                    view.settle(cx);
                    cx.notify();
                })
            });
            let loaded = t9_poll(cx, 20000, |cx| {
                let _ = window.update(cx, |_, window, cx| window.render_frame(cx));
                cx.update(|cx| !view.read(cx).table_cell(0, 0, cx).is_empty())
            })
            .await;
            println!("T9 import source loaded={loaded}");
            if !loaded {
                return Err("导入来源表 20 秒内没有读到行".to_owned());
            }
            // 等表数据读取完全落定：来源版本一变，外壳会把面板来源重新绑回工作项。
            t9_wait(cx, 1500).await;
            cx.update(|cx| view.update(cx, |view, cx| view.perform("open-exchange", cx)));
            t9_wait(cx, 800).await;
            let path = fixture.import_path.clone();
            let mut ready = false;
            for attempt in 0..3 {
                cx.update(|cx| {
                    view.update(cx, |view, cx| {
                        let item = view.model.active_tab.clone();
                        let pane = view.exchange.clone();
                        pane.update(cx, |pane, cx| {
                            let source = crate::app::views::export::ExchangeSource {
                                kind: crate::app::views::export::ExchangeSourceKind::Table,
                                item,
                                table: Some(crate::grid::commands::TableRef {
                                    connection_id: "rw".to_owned(),
                                    database: "main".to_owned(),
                                    schema: String::new(),
                                    table: "orders_new".to_owned(),
                                    engine: "sqlite".to_owned(),
                                    include_foreign_keys: false,
                                }),
                                columns: vec!["id".to_owned(), "label".to_owned(), "amount".to_owned()],
                                rows: vec![vec![Some("1".to_owned()), Some("order-1".to_owned()), Some("10".to_owned())]],
                                truncated: false,
                                running: false,
                                label: "orders_new".to_owned(),
                                context: "shop-main / main".to_owned(),
                                preview_bytes: None,
                                condition: Default::default(),
                                query: None,
                            };
                            pane.bind_source(source);
                            pane.preview_file(path.clone(), crate::export::ImportEntry::Dialog, cx);
                        });
                    })
                });
                if t9_poll(cx, 8000, |cx| {
                    cx.update(|cx| view.read(cx).exchange_text(cx).to_uppercase().contains("CREATE TABLE"))
                })
                .await
                {
                    println!("T9 import create draft=true attempt={attempt}");
                    ready = true;
                    break;
                }
                println!("T9 import create draft not ready, attempt={attempt}");
                t9_wait(cx, 600).await;
            }
            if !ready {
                return Err("导入建表确认三次尝试都没有出现 CREATE TABLE 预览".to_owned());
            }
            t9_shot(window, cx, out, &format!("{stem}-top")).await?;
            t9_scroll_shots(window, cx, out, stem, &[-700.0, -900.0]).await?;
        }
        "settings-snippets" => {
            cx.update(|cx| {
                let store = crate::state::snippets::global().expect("snippet store");
                let _ = store.upsert(None, "demo-orders", "dord", "SELECT id, label\nFROM orders\nORDER BY id;");
                let _ = store.upsert(None, "demo-customers", "dcus", "SELECT id, name FROM customers;");
                view.update(cx, |view, cx| {
                    view.perform("settings", cx);
                    view.perform("settings-section-editor", cx);
                    view.perform("snippet-new", cx);
                    view.model.snippets.set(crate::app::views::settings::SnippetField::Name, "demo-report".into());
                    view.model.snippets.set(crate::app::views::settings::SnippetField::Prefix, "drep".into());
                    view.model.snippets.set(crate::app::views::settings::SnippetField::Body, "SELECT id,\n  label\nFROM orders;".into());
                    cx.notify();
                })
            });
            t9_wait(cx, 600).await;
            t9_shot(window, cx, out, stem).await?;
        }
        "settings-keybindings-rebind" => {
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.perform("settings", cx);
                    view.perform("settings-section-editor", cx);
                    view.perform("keybinding-edit-command-palette", cx);
                    cx.notify();
                })
            });
            t9_wait(cx, 500).await;
            t9_shot(window, cx, out, stem).await?;
        }
        "settings-keybinding-restore-revokes" => {
            // 单项恢复默认随时可用：出厂组合键被另一条命令的改绑占用时，占用方的改绑被撤销，界面列出是哪一条。
            let factory = if cfg!(target_os = "macos") { "Mod+Alt+L" } else { "Alt+Shift+L" };
            let quick_factory = "Mod+P";
            cx.update(|cx| {
                let store = crate::state::keybindings::global().expect("keybinding store");
                store.set("reveal-active-tab", "Mod+Alt+E").expect("rebind");
                store.set("quick-open", factory).expect("occupy");
                view.update(cx, |view, cx| {
                    view.perform("settings", cx);
                    view.perform("settings-section-editor", cx);
                    view.perform("keybinding-reset-reveal-active-tab", cx);
                    cx.notify();
                })
            });
            t9_wait(cx, 500).await;
            let panel = cx.update(|cx| view.read(cx).model.keybindings.clone());
            let reveal = crate::app::keymap::command_chord("reveal-active-tab").map(str::to_owned);
            let quick = crate::app::keymap::command_chord("quick-open").map(str::to_owned);
            println!("T9 restore problem={:?} notice={:?} revoked={:?} reveal={reveal:?} quick={quick:?}", panel.problem, panel.notice, panel.revoked);
            if panel.problem.is_some() {
                return Err(format!("单项恢复默认被拒绝了：{:?}", panel.problem));
            }
            if panel.revoked != vec!["quick-open".to_owned()] {
                return Err(format!("恢复默认没有撤销占用方 quick-open：{:?}", panel.revoked));
            }
            if reveal.as_deref() != Some(factory) {
                return Err(format!("恢复默认后 reveal-active-tab 不是出厂组合键：{reveal:?}"));
            }
            if quick.as_deref() != Some(quick_factory) {
                return Err(format!("占用方 quick-open 没有回到自己的出厂组合键：{quick:?}"));
            }
            // 提示与被撤销清单画在快捷键分组末尾，900 高度下在折叠线以下：滚到页面底部再拍一张。
            t9_shot(window, cx, out, &format!("{stem}-top")).await?;
            let rendered = window
                .update(cx, |_, window, cx| {
                    window.render_frame(cx);
                    window.try_find("settings-keybinding-revoked").is_some()
                })
                .map_err(|error| error.to_string())?;
            println!("T9 restore revoked-list rendered={rendered}");
            if !rendered {
                return Err("设置页没有画出被撤销改绑的清单".to_owned());
            }
            for delta in [-1500.0f32, -1500.0, -1500.0] {
                t9_wheel(window, cx, delta).await?;
            }
            t9_shot(window, cx, out, &format!("{stem}-notice")).await?;
            cx.update(|_cx| {
                if let Some(store) = crate::state::keybindings::global() {
                    let _ = store.reset_all();
                }
            });
        }
        "plan-menu-two-modes" => {
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.model.connections.rows = fixture.rows.clone();
                    view.model.connections.loaded = true;
                    view.model.shell.sidebar_open = true;
                    cx.notify();
                });
                t9_query_tab(view, cx, "pg", "pg-demo", "shop", "postgres", "SELECT * FROM orders o JOIN customers c ON c.id = o.customer_id");
            });
            t9_wait(cx, 500).await;
            window
                .update(cx, |_, window, cx| {
                    window.render_frame(cx);
                    window.click("query-act-explain", cx);
                    window.render_frame(cx);
                })
                .map_err(|error| error.to_string())?;
            t9_wait(cx, 400).await;
            t9_shot(window, cx, out, stem).await?;
        }
        "plan-actual-vs-estimated" => {
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.model.connections.rows = fixture.rows.clone();
                    view.model.connections.loaded = true;
                    view.model.shell.sidebar_open = true;
                    cx.notify();
                });
                t9_query_tab(
                    view,
                    cx,
                    "pg",
                    "pg-demo",
                    "shop",
                    "postgres",
                    "EXPLAIN (ANALYZE, FORMAT JSON) SELECT * FROM orders o JOIN customers c ON c.id = o.customer_id",
                );
            });
            t9_wait(cx, 400).await;
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    let pane = view.query().clone();
                    pane.update(cx, |pane, cx| pane.plant_run(vec![t9_plan_statement()], cx));
                })
            });
            t9_wait(cx, 500).await;
            // 先列表后画布：视图选择写进界面偏好并被后续单元格沿用，画布留在最后才不会让 `-canvas` 图变成列表。
            window
                .update(cx, |_, window, cx| {
                    window.render_frame(cx);
                    window.click("plan-view-list", cx);
                    window.render_frame(cx);
                })
                .map_err(|error| error.to_string())?;
            t9_wait(cx, 300).await;
            t9_shot(window, cx, out, &format!("{stem}-list")).await?;
            window
                .update(cx, |_, window, cx| {
                    window.render_frame(cx);
                    window.click("plan-view-canvas", cx);
                    window.render_frame(cx);
                })
                .map_err(|error| error.to_string())?;
            t9_wait(cx, 300).await;
            t9_shot(window, cx, out, &format!("{stem}-canvas")).await?;
        }
        "focus-snippet-save" => {
            let name = format!("demo-focus-{}", uuid::Uuid::new_v4().simple());
            let prefix = format!("df{}", uuid::Uuid::new_v4().simple());
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.perform("settings", cx);
                    view.perform("settings-section-editor", cx);
                    view.perform("snippet-new", cx);
                    view.model.snippets.set(crate::app::views::settings::SnippetField::Name, name.clone());
                    view.model.snippets.set(crate::app::views::settings::SnippetField::Prefix, prefix.clone());
                    view.model.snippets.set(crate::app::views::settings::SnippetField::Body, "SELECT 1".into());
                    cx.notify();
                })
            });
            t9_wait(cx, 500).await;
            cx.update(|cx| view.update(cx, |view, cx| view.perform("snippet-save", cx)));
            t9_wait(cx, 400).await;
            let focused = window
                .update(cx, |_, window, cx| {
                    window.render_frame(cx);
                    let focused = window.focused(cx);
                    let target = view.read(cx).snippet_new_focus.clone();
                    (focused.as_ref().is_some_and(|handle| *handle == target), focused.is_some())
                })
                .map_err(|error| error.to_string())?;
            println!("T9 focus after save on-new-button={} has-focus={}", focused.0, focused.1);
            if !focused.0 || !focused.1 {
                return Err("保存成功后键盘焦点没有落在「新增片段」按钮上".to_owned());
            }
            t9_shot(window, cx, out, stem).await?;
            let moved = window
                .update(cx, |_, window, cx| {
                    window.render_frame(cx);
                    window.press("tab", cx);
                    let focused = window.focused(cx);
                    let target = view.read(cx).snippet_new_focus.clone();
                    (focused.is_some(), focused.as_ref().is_some_and(|handle| *handle != target))
                })
                .map_err(|error| error.to_string())?;
            println!("T9 focus after tab has-focus={} moved={}", moved.0, moved.1);
            if !moved.0 || !moved.1 {
                return Err("保存成功后按 Tab 没有走到别的控件".to_owned());
            }
            let _ = crate::state::snippets::global().map(|store| store.remove(&name));
        }
        "focus-snippet-delete-trap" => {
            let name = format!("demo-trap-{}", uuid::Uuid::new_v4().simple());
            let prefix = format!("dt{}", uuid::Uuid::new_v4().simple());
            cx.update(|cx| {
                let store = crate::state::snippets::global().expect("snippet store");
                store.upsert(None, &name, &prefix, "SELECT 1").expect("seed snippet");
                view.update(cx, |view, cx| {
                    view.perform("settings", cx);
                    view.perform("settings-section-editor", cx);
                    view.perform("snippet-new", cx);
                    view.perform(&format!("snippet-delete-{name}"), cx);
                    cx.notify();
                })
            });
            t9_wait(cx, 500).await;
            t9_shot(window, cx, out, &format!("{stem}-open")).await?;
            let mut escaped = 0;
            for round in 0..4 {
                let inside = window
                    .update(cx, |_, window, cx| {
                        window.render_frame(cx);
                        window.press("tab", cx);
                        let trap = view.read(cx).snippet_delete_focus.clone();
                        let cancel = view.read(cx).snippet_delete_cancel_focus.clone();
                        let confirm = view.read(cx).snippet_delete_confirm_focus.clone();
                        let focused = window.focused(cx);
                        let ok = focused.is_some_and(|handle| handle == cancel || handle == confirm);
                        (ok, trap.contains_focused(window, cx))
                    })
                    .map_err(|error| error.to_string())?;
                if !inside.0 || !inside.1 {
                    escaped += 1;
                }
                println!("T9 trap round={round} inside-layer={} trap-holds={}", inside.0, inside.1);
            }
            t9_shot(window, cx, out, &format!("{stem}-after-tab")).await?;
            if escaped > 0 {
                return Err(format!("确认层焦点陷阱失效 {escaped} 次"));
            }
            window
                .update(cx, |_, window, cx| {
                    window.render_frame(cx);
                    window.press("escape", cx);
                })
                .map_err(|error| error.to_string())?;
            let _ = crate::state::snippets::global().map(|store| store.remove(&name));
        }
        "focus-snippet-form-cancel" => {
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.perform("settings", cx);
                    view.perform("settings-section-editor", cx);
                    view.perform("snippet-new", cx);
                    view.model.snippets.set(crate::app::views::settings::SnippetField::Name, "demo-draft".into());
                    view.model.snippets.set(crate::app::views::settings::SnippetField::Prefix, "ddraft".into());
                    view.model.snippets.set(crate::app::views::settings::SnippetField::Body, "SELECT 1".into());
                    cx.notify();
                })
            });
            t9_wait(cx, 400).await;
            window
                .update(cx, |_, window, cx| {
                    window.render_frame(cx);
                    view.update(cx, |view, cx| view.fields.focus(DraftField::SnippetName, window, cx));
                    window.render_frame(cx);
                })
                .map_err(|error| error.to_string())?;
            cx.update(|cx| view.update(cx, |view, cx| view.perform("snippet-cancel", cx)));
            t9_wait(cx, 300).await;
            let focused = window
                .update(cx, |_, window, cx| {
                    window.render_frame(cx);
                    let focused = window.focused(cx);
                    let target = view.read(cx).snippet_new_focus.clone();
                    (focused.as_ref().is_some_and(|handle| *handle == target), focused.is_some())
                })
                .map_err(|error| error.to_string())?;
            println!("T9 focus after cancel on-new-button={} has-focus={}", focused.0, focused.1);
            if !focused.0 || !focused.1 {
                return Err("取消表单后键盘焦点没有落在「新增片段」按钮上".to_owned());
            }
            t9_shot(window, cx, out, stem).await?;
        }
        "focus-settings-section-switch" => {
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.perform("settings", cx);
                    view.perform("settings-section-editor", cx);
                    view.perform("snippet-new", cx);
                    view.model.snippets.set(crate::app::views::settings::SnippetField::Name, "demo-switch".into());
                    cx.notify();
                })
            });
            t9_wait(cx, 400).await;
            cx.update(|cx| view.update(cx, |view, cx| view.perform("settings-section-appearance", cx)));
            t9_wait(cx, 400).await;
            let facts = window
                .update(cx, |_, window, cx| {
                    window.render_frame(cx);
                    let stale_before = view.read(cx).fields.is_focused(DraftField::SnippetName, window, cx);
                    let before = window.focused(cx);
                    window.press("tab", cx);
                    let stale_after = view.read(cx).fields.is_focused(DraftField::SnippetName, window, cx);
                    let after = window.focused(cx);
                    (stale_before, before.is_some(), stale_after, after.is_some(), before != after)
                })
                .map_err(|error| error.to_string())?;
            println!(
                "T9 section-switch stale_before={} focus_before={} stale_after={} focus_after={} tab_moved={}",
                facts.0, facts.1, facts.2, facts.3, facts.4
            );
            // 真正的检查：焦点不能挂在已经不在画面上的表单输入框上，按 Tab 要能走到别的控件。
            if facts.0 || facts.2 {
                return Err("切换设置分区后焦点仍挂在已不显示的片段表单输入框上".to_owned());
            }
            if !facts.1 || !facts.3 || !facts.4 {
                return Err(format!("切换设置分区后焦点不在可见控件上，或按 Tab 没有移动：{facts:?}"));
            }
            t9_shot(window, cx, out, stem).await?;
            // 同一个表单再离开设置页：这一段只作观察（焦点是否还在某个控件上），不作为失败条件，
            // 结果由报告作为未关闭项记录。
            cx.update(|cx| view.update(cx, |view, cx| view.perform("activity-workspace", cx)));
            t9_wait(cx, 400).await;
            let facts = window
                .update(cx, |_, window, cx| {
                    window.render_frame(cx);
                    let stale_before = view.read(cx).fields.is_focused(DraftField::SnippetName, window, cx);
                    let before = window.focused(cx);
                    window.press("tab", cx);
                    let stale_after = view.read(cx).fields.is_focused(DraftField::SnippetName, window, cx);
                    let after = window.focused(cx);
                    (stale_before, before.is_some(), stale_after, after.is_some(), before != after)
                })
                .map_err(|error| error.to_string())?;
            println!(
                "T9 OBSERVE leave-settings stale_before={} focus_before={} stale_after={} focus_after={} tab_moved={}",
                facts.0, facts.1, facts.2, facts.3, facts.4
            );
            t9_shot(window, cx, out, &format!("{stem}-workspace")).await?;
        }
        other => return Err(format!("未知用例：{other}")),
    }
    Ok(())
}

use futures::FutureExt as _;


/// 向窗口里某个点派发一次滚轮事件（只进窗口自身的事件队列，不触碰系统输入）。
async fn t9_wheel(window: gpui_kit::AnyWindowHandle, cx: &mut gpui_kit::AsyncApp, delta: f32) -> Result<(), String> {
    window
        .update(cx, |_, window, cx| {
            use gpui_kit::InputEvent as _;
            window.render_frame(cx);
            let width = f32::from(window.bounds().size.width);
            let position = gpui_kit::point(gpui_kit::px(width - 120.), gpui_kit::px(420.));
            let event = gpui_kit::ScrollEvent {
                position,
                delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(delta))),
                modifiers: Default::default(),
                ..Default::default()
            };
            window.dispatch_event(event.to_platform_input(), cx);
            window.render_frame(cx);
        })
        .map_err(|error| error.to_string())?;
    t9_wait(cx, 300).await;
    Ok(())
}

/// 把抽屉滚到底部再逐段截图：导出任务详情与导入建表确认共用这一份。
async fn t9_scroll_shots(
    window: gpui_kit::AnyWindowHandle,
    cx: &mut gpui_kit::AsyncApp,
    out: &std::path::Path,
    stem: &str,
    deltas: &[f32],
) -> Result<(), String> {
    for (index, delta) in deltas.iter().enumerate() {
        t9_wheel(window, cx, *delta).await?;
        t9_shot(window, cx, out, &format!("{stem}-scroll{}", index + 1)).await?;
    }
    Ok(())
}

async fn t9_theme_sweep(cx: &mut gpui_kit::AsyncApp, fixture: &T9Fixture, out: &std::path::Path, only: Option<&str>) -> Vec<String> {
    let mut failures = Vec::new();
    for preset in crate::ui::kit::ThemePreset::ALL {
        for surface in ["settings-editor", "query"] {
            let stem = format!("v3-theme-{}-{surface}_en_dark_standard_1360x900", preset.code());
            if let Some(filter) = only {
                if !stem.contains(filter) {
                    continue;
                }
            }
            let (window, view) = cx.update(|cx| t9_open_window(cx, Arc::clone(&fixture.services), 1360., 900.));
            println!("T9 RUN {stem}");
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.perform("locale-en", cx);
                    view.perform("theme-dark", cx);
                    view.perform("density-standard", cx);
                })
            });
            if let Err(error) = t9_resize(window, cx, 1360., 900.).await {
                failures.push(format!("{stem}：{error}"));
                let _ = window.update(cx, |_, window, _| window.remove_window());
                continue;
            }
            for _ in 0..8 {
                let active = cx.update(|cx| crate::ui::kit::active_preset(cx));
                if active == preset {
                    break;
                }
                cx.update(|cx| view.update(cx, |view, cx| view.perform("editor-theme-next", cx)));
                t9_wait(cx, 120).await;
            }
            let active = cx.update(|cx| crate::ui::kit::active_preset(cx));
            if active != preset {
                failures.push(format!("{stem}：主题没有切到 {:?}", preset.code()));
            }
            if surface == "settings-editor" {
                cx.update(|cx| {
                    view.update(cx, |view, cx| {
                        view.perform("settings", cx);
                        view.perform("settings-section-editor", cx);
                        cx.notify();
                    })
                });
            } else {
                cx.update(|cx| {
                    view.update(cx, |view, cx| {
                        view.model.connections.rows = fixture.rows.clone();
                        view.model.connections.loaded = true;
                        view.model.shell.sidebar_open = true;
                        cx.notify();
                    });
                    t9_query_tab(&view, cx, "rw", "shop-main", "main", "sqlite", "SELECT id, label FROM orders");
                });
            }
            t9_wait(cx, 600).await;
            println!("T9 RUN {stem}");
            let outcome = std::panic::AssertUnwindSafe(t9_shot(window, cx, out, &stem)).catch_unwind().await;
            match outcome {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => failures.push(format!("{stem}：{error}")),
                Err(_) => failures.push(format!("{stem}：截图 panic")),
            }
            let _ = window.update(cx, |_, window, _| window.remove_window());
        }
    }
    failures
}

#[test]
#[ignore = "T9 离屏核验：隐藏窗口 + 真实渲染器；显式 --ignored 时才运行"]
fn offscreen_verification_capture() {
    let out = std::path::PathBuf::from(std::env::var("RILLSQL_T9_OUT").expect("RILLSQL_T9_OUT"));
    std::fs::create_dir_all(&out).expect("输出目录");
    let data = std::env::var("RILLSQL_T9_DATA").map(std::path::PathBuf::from).unwrap_or_else(|_| {
        // 默认落在公共目录：系统临时目录带本机账户名，会被渲染进截图里的路径。
        // 没有 %PUBLIC% 就直接失败：退到当前目录会把仓库路径渲染进截图。
        let public = std::env::var_os("PUBLIC").unwrap_or_else(|| {
            panic!("RILLSQL_T9_DATA 未设置，且 %PUBLIC% 也不存在：隔离数据目录必须显式给出，不能退到当前目录")
        });
        std::path::PathBuf::from(public).join("rillsql-t9").join("data")
    });
    std::fs::create_dir_all(&data).expect("数据目录");
    let only = std::env::var("RILLSQL_T9_ONLY").ok();

    let fixture = t9_fixture(&data);
    let data_for_check = data.clone();
    let cells = t9_cells();
    // 任何场景失败都要让这条命令以非 0 退出：失败清单由后台任务交回测试线程，再由 assert 拦住。
    let failures = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = std::sync::Arc::clone(&failures);
    let app = gpui_platform::application().with_assets(gpui_kit::assets::AllAssets);
    app.run(move |cx| {
        gpui_kit::init(cx);
        cx.spawn(async move |cx| {
            let only = only.as_deref();
            // 保活窗口：gpui 在最后一个窗口关闭时结束事件循环，用例窗口逐个关闭后仍要继续跑。
            let _keepalive = cx.update(|cx| t9_open_window(cx, Arc::clone(&fixture.services), 320., 240.));
            let mut failures: Vec<String> = Vec::new();
            // 进程内唯一的片段表与快捷键表必须落在隔离数据目录：别的用例先装表的话，
            // settings-keybinding-restore-rejected 末尾的 reset_all 会抹掉别人的覆盖层。
            for (name, path) in [
                ("snippets", crate::state::snippets::global().map(|store| store.path().to_path_buf())),
                ("keybindings", crate::state::keybindings::global().map(|store| store.path().to_path_buf())),
            ] {
                match path.as_deref().and_then(|path| path.parent()) {
                    Some(parent) if parent == data_for_check.as_path() => {}
                    other => failures.push(format!("进程内全局 {name} 表不在隔离数据目录：{other:?}")),
                }
            }
            let mut shots = 0usize;
            for cell in &cells {
                let mut names: Vec<&str> = T9_SCENARIOS.to_vec();
                if cell.focus {
                    names.extend_from_slice(&T9_FOCUS_SCENARIOS);
                }
                for name in names {
                    let stem = format!("v3-{name}_{}", cell.tag());
                    if let Some(filter) = only {
                        if !stem.contains(filter) {
                            continue;
                        }
                    }
                    println!("T9 RUN {stem}");
                    let outcome = std::panic::AssertUnwindSafe(async {
                        let (window, view) = cx.update(|cx| t9_open_window(cx, Arc::clone(&fixture.services), cell.width, cell.height));
                        cx.update(|cx| {
                            view.update(cx, |view, cx| {
                                view.perform(cell.locale_command(), cx);
                                view.perform(cell.theme_command(), cx);
                                view.perform(cell.density_command(), cx);
                            })
                        });
                        let result = match t9_resize(window, cx, cell.width, cell.height).await {
                            Ok(()) => t9_scenario(name, cx, window, &view, &fixture, &out, &stem).await,
                            Err(error) => Err(error),
                        };
                        let _ = window.update(cx, |_, window, _| window.remove_window());
                        result
                    })
                    .catch_unwind()
                    .await;
                    match outcome {
                        Ok(Ok(())) => shots += 1,
                        Ok(Err(error)) => {
                            eprintln!("T9 FAIL {stem}：{error}");
                            failures.push(format!("{stem}：{error}"));
                        }
                        Err(_) => {
                            eprintln!("T9 PANIC {stem}");
                            failures.push(format!("{stem}：用例 panic"));
                        }
                    }
                }
            }
            let sweep = t9_theme_sweep(cx, &fixture, &out, only).await;
            failures.extend(sweep);
            // 不带过滤跑完整套时，场景次数与写出的 PNG 数量都要对上：中途提前退出不能靠「零失败」蒙混过去。
            if only.is_none() {
                let files = T9_FILES.load(std::sync::atomic::Ordering::Relaxed);
                println!("T9 COUNT scenarios={shots} files={files}");
                if shots != 108 {
                    failures.push(format!("场景运行次数不对：{shots}，期望 108"));
                }
                if files != 166 {
                    failures.push(format!("写出的 PNG 数量不对：{files}，期望 166"));
                }
            }
            println!("T9 DONE shots={shots} failures={}", failures.len());
            for failure in &failures {
                println!("T9 FAILURE {failure}");
            }
            sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).extend(failures);
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    let failures = failures.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(failures.is_empty(), "离屏核验有 {} 个场景失败：{}", failures.len(), failures.join(" | "));
}

fn shortcut_id(kind: &str, connection: &str, table: &str) -> String {
    super::sidebar::shortcut_element_id(kind, &super::shortcuts::shortcut_key(&ObjectTarget::new(connection, "", "main", "", table, "sqlite", ""))).to_string()
}

fn close_window(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle) {
    cx.run_until_parked();
    let _ = cx.update_window(window, |_, window, _| window.remove_window());
    cx.run_until_parked();
}

/// 在库文件上直接执行一条语句：模拟别的工具改动了对象。
fn exec_outside(path: &std::path::Path, sql: &'static str) {
    let path = path.to_owned();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async move {
            let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&path).busy_timeout(std::time::Duration::from_secs(10));
            let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect_with(options).await.unwrap();
            sqlx::query(sql).execute(&pool).await.unwrap();
            pool.close().await;
        });
    })
    .join()
    .unwrap();
}

/// 固定着 `item` 并从固定项打开了它的数据（两行），随后在侧栏切到“历史”再切回“对象”：
/// 侧栏当前行仍是那个固定对象，外壳记着的焦点在侧栏。返回第二行的行 id。
fn pinned_table_after_switching_sections(
    cx: &mut gpui_kit::TestAppContext,
) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<super::view::Workbench>, std::path::PathBuf, String) {
    let (window, view, dir) = sqlite_notes_workbench(cx, true);
    exec_outside(&dir.join("items.sqlite"), "INSERT INTO item (id, label) VALUES (1, 'first'), (2, 'second')");
    wait_for_shell_ready(cx, window, &view);
    cx.update(crate::app::bind_keys);
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.model.toggle_object_pin(ObjectTarget::new("notes", "笔记", "main", "", "item", "sqlite", "dev"));
            cx.notify();
        });
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click(shortcut_id("shortcut", "notes", "item"), cx);
    })
    .unwrap();
    assert!(pump_until(cx, window, &view, |view, cx| view.table_cell(1, 1, cx) == "second"), "固定对象的数据没有读出来");
    let row = cx.update(|cx| {
        let pane = view.read(cx).table_pane(cx).expect("table pane");
        pane.update(cx, |pane, _| {
            pane.choose_cell(1, 1);
            pane.state_snapshot().0.expect("selection").1
        })
    });
    cx.update_window(window, |_, window, cx| {
        for tab in ["sidebar-tab-history", "sidebar-tab-objects"] {
            window.click(tab, cx);
            window.render_frame(cx);
        }
        let model = &view.read(cx).model;
        assert!(matches!(model.explorer_current_row(), Some(super::explorer::ExplorerRow::Shortcut(_))), "前提：侧栏当前行是固定对象");
        assert_eq!(model.shell.focus, crate::app::FocusTarget::Sidebar, "前提：刚操作过侧栏");
    })
    .unwrap();
    (window, view, dir, row)
}

/// 反过来：键盘在侧栏的固定对象上时，Delete 只移除固定，不标记表格里的行。
#[gpui_kit::test]
fn delete_in_the_sidebar_never_marks_a_grid_row(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir, _) = pinned_table_after_switching_sections(cx);
    cx.update_window(window, |_, window, cx| {
        let nav = view.read(cx).nav_focus.clone();
        window.focus(&nav, cx);
        window.render_frame(cx);
        window.press("delete", cx);
        window.render_frame(cx);
        assert!(view.read(cx).model.shortcuts.pinned.is_empty(), "侧栏里的 Delete 移除固定");
        assert!(!view.read(cx).table_uncommitted(cx), "侧栏里的 Delete 不标记表格行");
    })
    .unwrap();
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}
