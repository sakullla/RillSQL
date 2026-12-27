use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::application::tasks::TaskBoard;
use crate::connections::Service;
use crate::dump::dump::DumpRequest;
use crate::grid::commands::{ExportRequest, TableRef};
use crate::i18n::{self, Locale};
use crate::migrate::migrate::{MigrateRequest, MigrateTableRef};
use super::desk::{
    commit_import, create_table_and_import, export_full, mapping_for, open_import, preview_create_table, stage_loaded, watch_dump, watch_migrate, CancelPoint, ImportEntry,
};
use super::infer::create_columns;
use super::parse::{required_gaps, TableField};
use super::tasks::Phase;
use super::xlsx::{read_xlsx, workbook_test_lock};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rillsql-exchange-{tag}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

async fn sqlite_file(path: &Path, statements: &[&str]) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(path).create_if_missing(true))
        .await
        .unwrap();
    for statement in statements {
        sqlx::query(sqlx::AssertSqlSafe((*statement).to_owned())).execute(&pool).await.unwrap();
    }
    pool.close().await;
}

async fn open_service(dir: &Path, id: &str, file: &Path) -> Arc<Service> {
    let service = Arc::new(Service::new_for_test(dir.join(format!("{id}-connections.sqlite"))));
    service.open_sqlite_for_test(id, id, file).await.unwrap();
    service
}

/// 保存并打开一条只读连接：守卫读的是配置库里的只读开关。
async fn open_read_only_service(dir: &Path, id: &str, file: &Path) -> Arc<Service> {
    use crate::connections::model::{ConnectionDraft, Engine, SecretInput};
    let service = Arc::new(Service::new_for_test(dir.join(format!("{id}-connections.sqlite"))));
    let mut draft = ConnectionDraft::blank(Engine::Sqlite);
    draft.id = Some(id.to_owned());
    draft.name = id.to_owned();
    draft.file_path = file.display().to_string();
    draft.read_only = true;
    service.save(draft, SecretInput::default()).await.unwrap();
    let outcome = service.open(id, SecretInput::default()).await.unwrap();
    assert!(outcome.connected, "测试连接没有打开");
    service
}

async fn scalar_count(path: &Path, sql: &str) -> i64 {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(path).read_only(true))
        .await
        .unwrap();
    let value: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned())).fetch_one(&pool).await.unwrap();
    pool.close().await;
    value
}

async fn scalar_text(path: &Path, sql: &str) -> String {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(path).read_only(true))
        .await
        .unwrap();
    let value: String = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned())).fetch_one(&pool).await.unwrap();
    pool.close().await;
    value
}

fn people_table(id: &str, table: &str) -> TableRef {
    TableRef {
        connection_id: id.to_owned(),
        database: "main".to_owned(),
        schema: String::new(),
        table: table.to_owned(),
        engine: "sqlite".to_owned(),
        include_foreign_keys: false,
    }
}

#[allow(clippy::too_many_arguments)]
fn export_request(id: &str, mode: &str, path: &Path, format: &str, limit: u64, truncated: bool, statement: &str, acknowledged: bool) -> ExportRequest {
    ExportRequest {
        id: id.to_owned(),
        mode: mode.to_owned(),
        table: people_table("items", "items"),
        filters: Vec::new(),
        sort: None,
        search: None,
        filter_expression: None,
        limit,
        truncated,
        statement: statement.to_owned(),
        acknowledged,
        path: path.display().to_string(),
        delimiter: ",".to_owned(),
        null_token: "NULL".to_owned(),
        bom: false,
        header: true,
        format: format.to_owned(),
    }
}

fn dump_request(id: &str, path: &Path) -> DumpRequest {
    DumpRequest {
        id: id.to_owned(),
        connection_id: "notes".to_owned(),
        engine: "sqlite".to_owned(),
        database: "main".to_owned(),
        schemas: Vec::new(),
        tables: Vec::new(),
        include_data: true,
        path: path.display().to_string(),
    }
}

fn migrate_ref(id: &str, table: &str) -> MigrateTableRef {
    MigrateTableRef {
        connection_id: id.to_owned(),
        engine: "sqlite".to_owned(),
        database: "main".to_owned(),
        schema: String::new(),
        table: table.to_owned(),
    }
}

fn migrate_request(id: &str, source: &str, target: &str) -> MigrateRequest {
    MigrateRequest {
        id: id.to_owned(),
        source: migrate_ref(source, "people"),
        target: migrate_ref(target, "people"),
        mapping: Vec::new(),
        options: None,
    }
}

#[tokio::test]
async fn confirmed_import_writes_sqlite_and_unconfirmed_or_invalid_targets_do_not() {
    let dir = temp_dir("import");
    let file = dir.join("people.sqlite");
    sqlite_file(
        &file,
        &[
            "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
            "CREATE VIEW v_people AS SELECT id, name FROM people",
        ],
    )
    .await;
    let service = open_service(&dir, "people", &file).await;
    let csv = dir.join("people.csv");
    fs::write(&csv, "id,name\n1,甲\n2,\n").unwrap();
    let preview = open_import(&csv.display().to_string(), ImportEntry::Drop).await.unwrap();
    let fields = vec![
        TableField { name: "id".into(), nullable: false, auto: true },
        TableField { name: "name".into(), nullable: false, auto: false },
    ];
    let mapping = mapping_for(&fields, &preview.table);
    assert!(required_gaps(&fields, &mapping).is_empty(), "{mapping:?}");
    let skipped = commit_import(&service, &people_table("people", "people"), &preview.table, &mapping, false).await.unwrap();
    assert!(!skipped.wrote && !skipped.success);
    assert_eq!(scalar_count(&file, "SELECT COUNT(*) FROM people").await, 0);
    let refused = crate::application::grid::commit(
        &service,
        &crate::grid::commands::CommitRequest {
            table: people_table("people", "people"),
            changes: Vec::new(),
            preview_bytes: crate::grid::DEFAULT_PREVIEW_BYTES as u64,
        },
        false,
    )
    .await;
    let Err(message) = refused else {
        panic!("未确认的网格提交不应写库");
    };
    assert!(message.contains("确认"), "{message}");
    assert_eq!(scalar_count(&file, "SELECT COUNT(*) FROM people").await, 0);

    let partial = commit_import(&service, &people_table("people", "people"), &preview.table, &mapping, true).await.unwrap();
    assert!(!partial.success, "{}", partial.message);
    assert!(partial.message.contains("不是全部成功"), "{}", partial.message);
    assert_eq!(partial.applied, 1, "{}", partial.message);
    assert_eq!(scalar_text(&file, "SELECT name FROM people").await, "甲");

    let view = commit_import(&service, &people_table("people", "v_people"), &preview.table, &mapping, true).await.unwrap();
    assert!(!view.wrote && !view.success, "{}", view.message);
    assert!(view.message.contains("视图"), "{}", view.message);

    let mut blocked_map = mapping.clone();
    blocked_map.insert("name".into(), String::new());
    let gaps = commit_import(&service, &people_table("people", "people"), &preview.table, &blocked_map, true).await.unwrap();
    assert!(!gaps.wrote, "{}", gaps.message);
    assert_eq!(scalar_count(&file, "SELECT COUNT(*) FROM people").await, 1);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn loaded_and_full_exports_write_real_files_and_keep_partial_rename() {
    let _guard = workbook_test_lock();
    let dir = temp_dir("export");
    let file = dir.join("items.sqlite");
    sqlite_file(&file, &["CREATE TABLE items (id INTEGER PRIMARY KEY, note TEXT)", "INSERT INTO items (id, note) VALUES (1, NULL), (2, '乙'), (3, '丙')"]).await;
    let service = open_service(&dir, "items", &file).await;
    let tasks = TaskBoard::new();
    let query = crate::query::QueryState::new(dir.join("query-history.sqlite"));
    let columns = vec!["id".into(), "note".into()];
    let loaded_rows = vec![vec![Some("1".into()), None]];
    // 保存对话框会先规范化父目录。界面直接显示可复制的路径，实际文件路径保持原样。
    let save_dir = dir.canonicalize().unwrap();
    let saved = save_dir.join("查询 结果 {note}.csv");
    let exported = super::export_loaded(&stage_loaded("loaded-csv", "csv", &saved, columns.clone(), loaded_rows.clone(), false, "items"));
    assert!(exported.success && saved.is_file(), "{}", exported.detail);
    assert_eq!(exported.path.as_deref(), saved.to_str());
    assert!(!exported.detail.contains(r"\?"), "完成提示不应显示 Windows 内部路径前缀");
    let shown = exported.detail.lines().nth(1).expect("路径独占一行");
    assert!(shown.ends_with("查询 结果 {note}.csv"), "文件名应完整，末尾不能混入句号或提示");
    assert_eq!(Path::new(shown).canonicalize().unwrap(), saved);
    #[cfg(windows)]
    {
        assert_eq!(super::display_path(r"\\?\C:\Downloads\结果.csv"), r"C:\Downloads\结果.csv");
        assert_eq!(super::display_path(r"\\?\UNC\server\share\结果.csv"), r"\\server\share\结果.csv");
        for path in [r"D:\Folder Name\rows.csv", r"\\server\share\rows.csv", r"\\?\Volume{test}\rows.csv", r"\\.\pipe\test"] {
            assert_eq!(super::display_path(path), path);
        }
        let long = format!(r"D:\{}rows.csv", r"folder\".repeat(48));
        assert_eq!(super::display_path(format!(r"\\?\{long}")), long);
    }

    for format in ["csv", "json", "xlsx", "markdown", "insert"] {
        let path = save_dir.join(format!("loaded.{format}"));
        let mut spec = stage_loaded("loaded", format, &path, columns.clone(), loaded_rows.clone(), true, "items");
        if format == "csv" {
            spec.bom = false;
        }
        let task = super::export_loaded(&spec);
        assert_eq!(task.phase, Phase::Partial, "{format} {}", task.detail);
        assert!(!task.success, "{format}");
        assert!(!task.detail.contains(r"\\?\"));
        assert!(task.detail.contains("不是完整结果") || task.detail.contains("not the complete result"));
        let written = PathBuf::from(task.path.unwrap());
        assert_eq!(task.detail.lines().nth(1), Some(super::display_path(&written).as_str()));
        assert!(written.is_absolute(), "{format}");
        assert!(written.display().to_string().contains("（部分）"), "{format} {}", written.display());
        assert!(written.is_file(), "{format}");
        assert!(!dir.join(".rillsql-missing.partial").exists());
        assert!(fs::read_dir(&dir).unwrap().all(|entry| !entry.unwrap().file_name().to_string_lossy().ends_with(".partial")));
        if format == "xlsx" {
            let table = read_xlsx(&fs::read(&written).unwrap()).unwrap();
            assert_eq!(table.rows.len(), 1);
        }
    }

    for format in ["csv", "json", "xlsx", "markdown", "insert"] {
        let path = save_dir.join(format!("full.{format}"));
        let task = export_full(&service, &tasks, &query, &export_request("full", "table-full", &path, format, 0, false, "", true), false).await.unwrap();
        assert_eq!(task.phase, Phase::Done, "{format} {}", task.detail);
        assert!(task.success, "{format} {}", task.detail);
        assert_eq!(task.done_rows, 3, "{format}");
        let written = PathBuf::from(task.path.unwrap());
        assert_eq!(written, path);
        assert!(!task.detail.contains(r"\\?\"));
        assert_eq!(task.detail.lines().nth(1), Some(super::display_path(&written).as_str()));
        assert!(written.is_absolute());
        assert!(!written.display().to_string().contains("（部分）"));
        if format == "csv" {
            let text = fs::read_to_string(&written).unwrap();
            assert!(text.contains("乙") && text.contains("丙"), "{text}");
        }
        if format == "xlsx" {
            assert!(fs::read(&written).unwrap().starts_with(b"PK"));
        }
    }

    let partial_path = dir.join("partial.csv");
    let partial = export_full(&service, &tasks, &query, &export_request("part", "table-loaded", &partial_path, "csv", 1, true, "", true), false).await.unwrap();
    assert_eq!(partial.phase, Phase::Partial, "{}", partial.detail);
    assert!(!partial.success);
    assert_eq!(partial.done_rows, 1);
    // 导出通道的提示跟随界面语言：中英文写法都接受。
    let has_partial_note = partial.detail.contains("不是完整结果") || partial.detail.contains("not the complete result");
    assert!(has_partial_note || partial.path.as_deref().unwrap_or("").contains("（部分）"), "{}", partial.detail);

    let blocked = dir.join("blocked.csv");
    let denied = export_full(&service, &tasks, &query, &export_request("deny", "query", &blocked, "csv", 0, false, "UPDATE items SET note = 'x'", true), false)
        .await
        .unwrap();
    assert_eq!(denied.phase, Phase::Blocked, "{}", denied.detail);
    assert!(!denied.success);
    assert!(!blocked.exists());
    assert!(denied.sent_sql.is_none(), "闸门没通过时不显示实际发送的语句");

    // 查询结果全量导出：整张表重新执行一遍，文件行数等于服务器返回的行数，
    // 任务详情带实际发送的语句（用户原文，没有自动追加的读取上限）。
    let query_path = dir.join("query-full.csv");
    let query_task = export_full(&service, &tasks, &query, &export_request("qfull", "query", &query_path, "csv", 0, false, "SELECT id, note FROM items", true), false)
        .await
        .unwrap();
    assert_eq!(query_task.phase, Phase::Done, "{}", query_task.detail);
    assert!(query_task.success, "{}", query_task.detail);
    assert_eq!(query_task.done_rows, 3, "{}", query_task.detail);
    assert_eq!(query_task.sent_sql.as_deref(), Some("SELECT id, note FROM items"));
    let query_body = fs::read_to_string(&query_path).unwrap();
    assert!(query_body.contains("乙") && query_body.contains("丙"), "{query_body}");
    assert!(!query_body.contains("LIMIT"), "发出去的是用户原文：{query_body}");
    // 导出结束后占位释放：这条连接可以再次开始全量导出。
    assert!(crate::query::commands::reserve_connection(&query, "items").is_ok(), "导出结束后查询占位必须释放");

    // 五种格式走同一条流式通道，任务详情都带实际发送的语句。
    for format in ["csv", "json", "xlsx", "markdown", "insert"] {
        let path = dir.join(format!("query-full.{format}"));
        let task = export_full(&service, &tasks, &query, &export_request("qfull-format", "query", &path, format, 0, false, "SELECT id, note FROM items", true), false)
            .await
            .unwrap();
        assert_eq!(task.phase, Phase::Done, "{format} {}", task.detail);
        assert!(task.success, "{format} {}", task.detail);
        assert_eq!(task.done_rows, 3, "{format}");
        assert_eq!(task.sent_sql.as_deref(), Some("SELECT id, note FROM items"), "{format}");
        assert!(path.is_file(), "{format}");
    }

    let relative = stage_loaded("rel", "csv", Path::new("rows.csv"), columns.clone(), loaded_rows.clone(), false, "items");
    let rejected = super::export_loaded(&relative);
    assert_eq!(rejected.phase, Phase::Blocked, "{}", rejected.detail);
    assert!(!Path::new("rows.csv").exists());

    let mut cancel = stage_loaded("cancel", "csv", &dir.join("cancel.csv"), columns.clone(), vec![vec![Some("1".into())], vec![Some("2".into())]], false, "items");
    cancel.cancel_after_rows = Some(1);
    let cancelled = super::export_loaded(&cancel);
    assert_eq!(cancelled.phase, Phase::Cancelled, "{}", cancelled.detail);
    assert!(!cancelled.success);
    assert_eq!(cancelled.done_rows, 1);
    assert!(!dir.join("cancel.csv").exists());
    assert!(fs::read_dir(&dir).unwrap().all(|entry| !entry.unwrap().file_name().to_string_lossy().contains("cancel.csv")));

    let mut failed = stage_loaded("fail", "json", &save_dir.join("fail.json"), columns, loaded_rows, false, "items");
    failed.fail_after_rows = Some(1);
    let failure = super::export_loaded(&failed);
    assert_eq!(failure.phase, Phase::Failed, "{}", failure.detail);
    assert!(!failure.success);
    assert!(!dir.join("fail.json").exists());
    let residual = failure.path.as_deref().expect("保留部分文件路径");
    assert!(residual.ends_with(".partial") && Path::new(residual).is_file());
    assert!(failure.detail.contains(&super::display_path(residual)));
    assert!(!failure.detail.contains(r"\\?\"));

    let late_path = dir.join("late.csv");
    let late = export_full(&service, &tasks, &query, &export_request("late", "table-full", &late_path, "csv", 0, false, "", true), true).await.unwrap();
    assert_eq!(late.phase, Phase::Cancelled, "{}", late.detail);
    assert!(!late.success);
    assert_eq!(late.done_rows, 3, "{}", late.detail);
    assert!(late.detail.contains("已取消") || late.detail.contains("Cancelled"), "{}", late.detail);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sqlite_dump_and_migrate_report_real_ranges_and_do_not_call_cancel_success() {
    let dir = temp_dir("move");
    let source_file = dir.join("source.sqlite");
    let target_file = dir.join("target.sqlite");
    let conflict_file = dir.join("conflict.sqlite");
    sqlite_file(&source_file, &["CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT)", "INSERT INTO people (id, name) VALUES (1, '甲'), (2, '乙')"]).await;
    sqlite_file(&target_file, &["CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT)"]).await;
    sqlite_file(&conflict_file, &["CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT)", "INSERT INTO people (id, name) VALUES (1, '原值')"]).await;
    let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
    service.open_sqlite_for_test("notes", "笔记", &source_file).await.unwrap();
    service.open_sqlite_for_test("copy", "副本", &target_file).await.unwrap();
    service.open_sqlite_for_test("clash", "冲突", &conflict_file).await.unwrap();
    let tasks = TaskBoard::new();

    let dump_path = dir.join("notes.sql");
    let dumped = watch_dump(&service, &tasks, &dump_request("dump-ok", &dump_path), CancelPoint::No).await.unwrap();
    assert_eq!(dumped.phase, Phase::Done, "{}", dumped.detail);
    assert!(dumped.success, "{}", dumped.detail);
    let sql = fs::read_to_string(dumped.path.unwrap()).unwrap();
    assert!(sql.contains("CREATE TABLE"), "{sql}");
    assert!(sql.contains("甲"), "{sql}");
    assert!(dump_path.is_absolute());
    assert!(!dump_path.with_file_name(".rillsql-x.partial").exists());

    let moved = watch_migrate(&service, &tasks, &migrate_request("move-ok", "notes", "copy"), CancelPoint::No).await.unwrap();
    assert_eq!(moved.phase, Phase::Done, "{}", moved.detail);
    assert!(moved.success, "{}", moved.detail);
    assert_eq!(scalar_count(&target_file, "SELECT COUNT(*) FROM people").await, 2);
    assert_eq!(scalar_text(&target_file, "SELECT name FROM people WHERE id = 1").await, "甲");

    let clash = watch_migrate(&service, &tasks, &migrate_request("move-clash", "notes", "clash"), CancelPoint::No).await.unwrap();
    assert_eq!(clash.phase, Phase::Partial, "{}", clash.detail);
    assert!(!clash.success, "{}", clash.detail);
    assert!(clash.detail.contains("不是全部成功"), "{}", clash.detail);
    assert_eq!(scalar_text(&conflict_file, "SELECT name FROM people WHERE id = 1").await, "原值");

    let cancel_path = dir.join("cancel.sql");
    let cancelled = watch_dump(&service, &tasks, &dump_request("dump-stop", &cancel_path), CancelPoint::DumpOnStructure).await.unwrap();
    assert_eq!(cancelled.phase, Phase::Cancelled, "{}", cancelled.detail);
    assert!(!cancelled.success, "{}", cancelled.detail);
    assert!(cancelled.detail.contains("已取消"), "{}", cancelled.detail);
    assert!(!cancelled.detail.contains("进行中"), "{}", cancelled.detail);
    assert!(!cancel_path.exists(), "{}", cancelled.detail);

    let late = watch_dump(&service, &tasks, &dump_request("dump-late", &dir.join("late.sql")), CancelPoint::BoardOnData).await.unwrap();
    assert_eq!(late.phase, Phase::Cancelled, "{}", late.detail);
    assert!(!late.success, "{}", late.detail);
    assert!(late.done_rows > 0, "{}", late.detail);

    let stopped = watch_migrate(&service, &tasks, &migrate_request("move-stop", "notes", "copy"), CancelPoint::MigrateOnProgress).await.unwrap();
    assert_eq!(stopped.phase, Phase::Cancelled, "{}", stopped.detail);
    assert!(!stopped.success, "{}", stopped.detail);
    assert!(stopped.detail.contains("已取消"), "{}", stopped.detail);
    assert!(!stopped.detail.contains("进行中"), "{}", stopped.detail);
    let _ = fs::remove_dir_all(&dir);
}

/// PostgreSQL 上查询结果全量导出：用户原文不带转换，
/// 普通列类型（数值、日期时间、uuid、json、数组…）必须能导出，
/// 导出文本与查询窗口（简单查询、文本协议）看到的一致。
#[tokio::test]
#[ignore = "需要 docker/compose.yaml 的 PostgreSQL 夹具（127.0.0.1:5432）"]
async fn postgres_query_full_export_reads_raw_column_types() {
    use crate::connections::model::{ConnectionDraft, Engine, Secret, SecretInput, TlsMode};
    use crate::query::commands::{poll_run, start_run, StartRequest};

    let dir = temp_dir("pg-types");
    let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
    let mut draft = ConnectionDraft::blank(Engine::Postgres);
    draft.id = Some("postgres".to_owned());
    draft.name = "postgres".to_owned();
    draft.host = "127.0.0.1".to_owned();
    draft.port = std::env::var("RILLSQL_LIVE_POSTGRES_PORT").unwrap_or_else(|_| "5432".to_owned());
    draft.tls_mode = TlsMode::Off;
    draft.save_password = false;
    draft.database = "rillsql".to_owned();
    draft.username = "postgres".to_owned();
    service.save(draft, SecretInput::default()).await.unwrap();
    let opened = service.open("postgres", SecretInput { password: Some(Secret::new("postgres")), ..Default::default() }).await.unwrap();
    assert!(opened.connected, "{:?}", opened.report);

    let run_export = |statement: &str, file: &str| {
        let service = Arc::clone(&service);
        let tasks = TaskBoard::new();
        let query = crate::query::QueryState::new(dir.join("query-history.sqlite"));
        let path = dir.join(file);
        let statement = statement.to_owned();
        async move {
            let mut request = export_request("pg-types", "query", &path, "csv", 0, false, &statement, true);
            request.table.connection_id = "postgres".to_owned();
            request.table.database = "rillsql".to_owned();
            request.table.engine = "postgres".to_owned();
            request.bom = false;
            export_full(&service, &tasks, &query, &request, false).await.unwrap()
        }
    };

    // 1) 夹具里的 orders：integer / integer / text / numeric。
    let task = run_export("SELECT * FROM orders", "orders.csv").await;
    assert_eq!(task.phase, Phase::Done, "{}", task.detail);
    assert_eq!(task.done_rows, 3, "{}", task.detail);

    // 2) 一张临时表：常见列类型全覆盖。
    let session = service.query_session("postgres").await.unwrap().expect("业务会话");
    session
        .session
        .grid_execute(
            "CREATE TABLE IF NOT EXISTS rillsql_export_types (id integer PRIMARY KEY, flag boolean, small smallint, big bigint, real_col real, double_col double precision, \
             text_col text, bytes bytea, amount numeric(10,2), day date, clock time, stamp timestamp, stamp_tz timestamptz, ident uuid, doc json, docb jsonb, \
             tags text[], numbers integer[], ips inet, nets cidr)",
        )
        .await
        .unwrap();
    session
        .session
        .grid_execute(
            "INSERT INTO rillsql_export_types VALUES (1, true, 7, 9000000000, 1.5, 2.25, 'demo', '\\x4142', 128.50, DATE '2026-01-02', TIME '03:04:05', \
             TIMESTAMP '2026-01-02 03:04:05', TIMESTAMPTZ '2026-01-02 03:04:05+00', '11111111-2222-3333-4444-555555555555', '{\"a\":1}'::json, '{\"b\":2}'::jsonb, \
             ARRAY['x','y'], ARRAY[1,2], '192.168.0.1', '10.0.0.0/8') ON CONFLICT (id) DO NOTHING",
        )
        .await
        .unwrap();
    // 列下标越界不能 panic：按读不到这一列处理。
    let out_of_range = session.session.grid_fetch_cells("SELECT 1", 5).await.unwrap_err();
    assert_eq!(out_of_range, i18n::fill(&i18n::text(Locale::ZhCn, "export.sink.columnReadFailed"), &[("index", "1")]), "{out_of_range}");
    drop(session);

    // 独立的对照：同一条语句走查询窗口的执行通道（简单查询、文本协议），
    // 不经过 pg_cell，导出文本必须与它逐列一致。
    let query = crate::query::QueryState::new(dir.join("query-history.sqlite"));
    let mut snapshot = start_run(
        &service,
        &query,
        StartRequest {
            connection_id: "postgres".to_owned(),
            connection_name: "postgres".to_owned(),
            database: "rillsql".to_owned(),
            engine: "postgres".to_owned(),
            sql: "SELECT * FROM rillsql_export_types ORDER BY id".to_owned(),
            limit: 100,
            timeout_ms: None,
        },
    )
    .await
    .unwrap();
    // 必须用 continue_read 轮询：否则当前线程的运行时不会让出，执行任务永远不会推进。
    for _ in 0..200 {
        if !crate::query::desk::run_pending(&snapshot.status) {
            break;
        }
        snapshot = poll_run(&query, &snapshot.id, true).await.unwrap();
    }
    assert!(!crate::query::desk::run_pending(&snapshot.status), "查询窗口的执行没有在轮询上限内结束：{}", snapshot.status);
    let shown = snapshot.statements.first().expect("查询窗口的结果").rows.clone();
    assert_eq!(shown.len(), 1, "{shown:?}");

    let task = run_export("SELECT * FROM rillsql_export_types ORDER BY id", "types.csv").await;
    assert_eq!(task.phase, Phase::Done, "{}", task.detail);
    assert_eq!(task.done_rows, 1, "{}", task.detail);
    let body = fs::read_to_string(dir.join("types.csv")).unwrap();
    // CSV 字段带引号，内部的引号翻倍：按同一写法比较。
    let quoted = |text: &str| format!("\"{}\"", text.replace('"', "\"\""));
    for (row_index, row) in shown.iter().enumerate() {
        for (column_index, cell) in row.iter().enumerate() {
            let Some(text) = cell else { continue };
            assert!(
                body.contains(&quoted(text)),
                "第 {row_index} 行第 {column_index} 列与查询窗口不一致：{body}（缺 {text}）"
            );
        }
    }

    // 测试结束时清掉临时表，不在夹具里留下东西。
    let session = service.query_session("postgres").await.unwrap().expect("业务会话");
    session.session.grid_execute("DROP TABLE IF EXISTS rillsql_export_types").await.unwrap();
    drop(session);
    let _ = fs::remove_dir_all(&dir);
}

/// 会话当前库漂移时，查询结果全量导出仍在产生该结果的来源库上重新执行。
/// 默认 #[ignore]：需要 `docker compose -f docker/compose.yaml up -d mysql`（127.0.0.1:3306）。
#[tokio::test]
#[ignore = "需要 docker/compose.yaml 的 MySQL 夹具（127.0.0.1:3306，用户 rillsql）"]
async fn query_full_export_realigns_the_session_database_after_drift() {
    use crate::connections::model::{ConnectionDraft, Engine, Secret, SecretInput, TlsMode};

    let dir = temp_dir("drift");
    let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
    let mut draft = ConnectionDraft::blank(Engine::Mysql);
    draft.id = Some("mysql".to_owned());
    draft.name = "mysql".to_owned();
    draft.host = "127.0.0.1".to_owned();
    draft.port = std::env::var("RILLSQL_LIVE_MYSQL_PORT").unwrap_or_else(|_| "3306".to_owned());
    draft.tls_mode = TlsMode::Off;
    draft.save_password = false;
    draft.database.clear();
    draft.username = "rillsql".to_owned();
    service.save(draft, SecretInput::default()).await.unwrap();
    let opened = service.open("mysql", SecretInput { password: Some(Secret::new("rillsql")), ..Default::default() }).await.unwrap();
    assert!(opened.connected, "{:?}", opened.report);

    // 会话当前库漂移到另一个库：同一连接上另一个标签先跑过别的库。
    let session = service.query_session("mysql").await.unwrap().expect("业务会话");
    session.session.grid_execute("USE shop").await.unwrap();
    // 断言不依赖夹具种子的客户端字符集：镜像入口脚本以 latin1 客户端写入种子，标准新建卷上
    // 读回是双重编码的文本。这里按同一连接读回来源库的内容，导出结果与它比较。
    let expected = session.session.grid_fetch_cells("SELECT id, name FROM rillsql.customers ORDER BY id", 2).await.unwrap();
    drop(session);
    assert_eq!(expected.len(), 2, "夹具的 customers 应有两行：{expected:?}");

    let tasks = TaskBoard::new();
    let query = crate::query::QueryState::new(dir.join("query-history.sqlite"));
    let path = dir.join("customers.csv");
    let mut request = export_request("drift", "query", &path, "csv", 0, false, "SELECT id, name FROM customers", true);
    request.table.connection_id = "mysql".to_owned();
    request.table.database = "rillsql".to_owned();
    request.table.engine = "mysql".to_owned();
    let task = export_full(&service, &tasks, &query, &request, false).await.unwrap();
    // 漂移到 shop 之后导出必须回到来源库 rillsql：shop 里没有 customers，任务只能是 Done。
    assert_eq!(task.phase, Phase::Done, "{}", task.detail);
    assert_eq!(task.done_rows, 2, "{}", task.detail);
    let body = fs::read_to_string(&path).unwrap();
    for row in &expected {
        for cell in row {
            if let crate::grid::Cell::Text(text) = cell {
                assert!(body.contains(text.as_str()), "导出内容必须与同一连接读回的来源库一致：{body}");
            }
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn streaming_export_preserves_duplicate_json_keys_and_cancel_keeps_existing_file() {
    let dir = std::env::temp_dir().join(format!("rillsql-stream-export-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("rows.json");
    let spec = stage_loaded("stream", "json", &path, vec!["z".into(), "a".into(), "z".into()],
        vec![vec![Some("old".into()), Some("雪\n\"".into()), Some("new".into())], vec![Some("discarded".into())]], false, "items");
    assert!(spec.write().success);
    let content = fs::read_to_string(&path).unwrap();
    assert_eq!(content, "[{\"z\":\"new\",\"a\":\"雪\\n\\\"\"},{\"z\":null,\"a\":null}]");
    let control = super::ExportControl::default();
    control.cancel();
    let cancelled = spec.write_controlled(&control);
    assert_eq!(cancelled.phase, Phase::Cancelled);
    assert_eq!(cancelled.done_rows, 0);
    assert_eq!(fs::read_to_string(&path).unwrap(), content);
    assert!(!fs::read_dir(&dir).unwrap().any(|entry| entry.unwrap().path().extension().is_some_and(|ext| ext == "partial")));
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn failed_or_blocked_import_never_writes() {
    {
        let dir = temp_dir("create-rejected");
        let file = dir.join("shop.sqlite");
        sqlite_file(&file, &["CREATE TABLE existing (id INTEGER PRIMARY KEY)"]).await;
        let service = open_service(&dir, "shop", &file).await;
        let csv = dir.join("orders.csv");
        fs::write(&csv, "id,note\n1,甲\n").unwrap();
        let preview = open_import(&csv.display().to_string(), ImportEntry::Drop).await.unwrap();
        let table = people_table("shop", "orders");
        let mut columns = create_columns("sqlite", &preview.table);
        columns[1].name = String::new();
        let plan = preview_create_table(&service, &table, &columns).await.unwrap();
        assert!(!plan.executable() && !plan.blocked.is_empty(), "{plan:?}");

        let tasks = TaskBoard::new();
        let token = tasks.begin("import");
        let report = create_table_and_import(&service, &tasks, token, &table, &preview.table, &columns, &plan.sql, true).await.unwrap();
        assert!(!report.wrote && !report.success && report.applied == 0, "{}", report.message);
        assert!(report.message.contains("没有写入任何行"), "{}", report.message);
        assert_eq!(scalar_count(&file, "SELECT COUNT(*) FROM sqlite_master WHERE name = 'orders'").await, 0);

        // 表已存在：计划被拦下，不会覆盖已有表（界面此时走字段映射，不出现建表入口）。
        let existing = people_table("shop", "existing");
        let blocked = preview_create_table(&service, &existing, &create_columns("sqlite", &preview.table)).await.unwrap();
        assert!(!blocked.executable(), "{blocked:?}");
        let _ = fs::remove_dir_all(&dir);
    }
    {
        let dir = temp_dir("create-readonly");
        let file = dir.join("shop.sqlite");
        sqlite_file(&file, &["CREATE TABLE existing (id INTEGER PRIMARY KEY)"]).await;
        let service = open_read_only_service(&dir, "shop", &file).await;
        let csv = dir.join("orders.csv");
        fs::write(&csv, "id,note\n1,甲\n").unwrap();
        let preview = open_import(&csv.display().to_string(), ImportEntry::Drop).await.unwrap();
        let table = people_table("shop", "orders");
        let columns = create_columns("sqlite", &preview.table);
        let plan = preview_create_table(&service, &table, &columns).await.unwrap();
        assert!(plan.executable(), "预览只是读取：{plan:?}");
        let tasks = TaskBoard::new();
        let token = tasks.begin("import");
        let Err(message) = create_table_and_import(&service, &tasks, token, &table, &preview.table, &columns, &plan.sql, true).await else {
            panic!("只读连接上不应建表");
        };
        assert!(message.contains("只读"), "拦截原因要写明连接为只读：{message}");
        assert_eq!(scalar_count(&file, "SELECT COUNT(*) FROM sqlite_master WHERE name = 'orders'").await, 0);
        let _ = fs::remove_dir_all(&dir);
    }
    {
        let dir = temp_dir("create-cancelled");
        let file = dir.join("shop.sqlite");
        sqlite_file(&file, &["CREATE TABLE existing (id INTEGER PRIMARY KEY)"]).await;
        let service = open_service(&dir, "shop", &file).await;
        let csv = dir.join("orders.csv");
        fs::write(&csv, "id,note\n1,甲\n").unwrap();
        let preview = open_import(&csv.display().to_string(), ImportEntry::Drop).await.unwrap();
        let table = people_table("shop", "orders");
        let columns = create_columns("sqlite", &preview.table);
        let plan = preview_create_table(&service, &table, &columns).await.unwrap();
        let tasks = TaskBoard::new();
        let token = tasks.begin("import");
        tasks.cancel("import", token.id);
        let report = create_table_and_import(&service, &tasks, token, &table, &preview.table, &columns, &plan.sql, true).await.unwrap();
        assert!(report.cancelled && !report.wrote && report.applied == 0, "{}", report.message);
        assert_eq!(scalar_count(&file, "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'orders'").await, 0);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn import_reports_transaction_effects() {
    {
        use crate::transaction::{ControlOutcome, ControlSql, TransactionState};
        let dir = temp_dir("create-transaction");
        let file = dir.join("shop.sqlite");
        sqlite_file(&file, &["CREATE TABLE existing (id INTEGER PRIMARY KEY)"]).await;
        let service = open_service(&dir, "shop", &file).await;
        let coordinator = service.transaction_coordinator("shop").expect("事务协调器");
        let command = coordinator.begin(None).expect("开始事务");
        if let ControlSql::Statement(sql) = &command.sql {
            let query = service.query_session("shop").await.unwrap().expect("业务会话");
            query.session.grid_execute(sql).await.expect("执行 BEGIN");
        }
        coordinator.acknowledge(&command.statement, ControlOutcome::Confirmed).unwrap();

        let csv = dir.join("orders.csv");
        fs::write(&csv, "id,note\n1,甲\n").unwrap();
        let preview = open_import(&csv.display().to_string(), ImportEntry::Drop).await.unwrap();
        let table = people_table("shop", "orders");
        let columns = create_columns("sqlite", &preview.table);
        let plan = preview_create_table(&service, &table, &columns).await.unwrap();
        let tasks = TaskBoard::new();
        let token = tasks.begin("import");
        let report = create_table_and_import(&service, &tasks, token, &table, &preview.table, &columns, &plan.sql, true).await.unwrap();
        assert!(report.success, "{}", report.message);
        assert!(report.message.contains("尚未提交"), "活动事务里的结果必须说明尚未提交：{}", report.message);
        assert_eq!(coordinator.snapshot().map(|snapshot| snapshot.state), Some(TransactionState::Active), "建表与写入不能结束用户事务");
        let _ = fs::remove_dir_all(&dir);
    }
    {
        let message = super::desk::create_failure_message(Locale::ZhCn, false, "权限不足", true, false);
        assert!(message.contains("没有新增表"), "{message}");
        assert!(message.contains("隐式提交"), "{message}");
        let english = super::desk::create_failure_message(Locale::En, false, "permission denied", true, false);
        assert!(english.contains("implicit commit"), "{english}");
        // 没有事务效果时不加说明。
        let plain = super::desk::create_failure_message(Locale::ZhCn, false, "权限不足", false, false);
        assert!(!plain.contains("隐式提交") && !plain.contains("尚未提交"), "{plain}");
    }
}
