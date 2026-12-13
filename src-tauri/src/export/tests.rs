use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::application::tasks::TaskBoard;
use crate::connections::Service;
use crate::dropped::PREVIEW_LIMIT_BYTES;
use crate::dump::dump::DumpRequest;
use crate::grid::commands::{ExportRequest, TableRef};
use crate::i18n::{self, Locale};
use crate::migrate::migrate::{MigrateRequest, MigrateTableRef};
use crate::query::split_sql;

use super::desk::{
    commit_import, create_table_and_import, export_full, mapping_for, open_import, preview_create_table, stage_loaded, watch_dump, watch_migrate, CancelPoint, ImportEntry,
};
use super::infer::{column_type_for, create_columns, InferredFamily};
use super::parse::{parse_csv, parse_json, required_gaps, TableField};
use super::tasks::Phase;
use super::xlsx::{chart_first_zip, read_xlsx, second_sheet_fixture, workbook_initializations, workbook_test_lock, write_typed, write_xlsx, TypedCell};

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

#[test]
fn ordinary_query_split_does_not_initialize_a_workbook() {
    let _guard = workbook_test_lock();
    let before = workbook_initializations();
    let report = split_sql("sqlite", "select 1");
    assert!(!report.pieces.is_empty());
    assert_eq!(workbook_initializations(), before);
}

#[test]
fn xlsx_codec_covers_header_first_sheet_nulls_chart_and_corrupt_zip() {
    let _guard = workbook_test_lock();
    let bytes = write_xlsx(&["name".to_owned(), "note".to_owned()], &[vec![Some("甲".to_owned()), None], vec![Some(String::new()), Some(String::new())]]).unwrap();
    let table = read_xlsx(&bytes).unwrap();
    assert_eq!(table.columns, vec!["name".to_owned(), "note".to_owned()]);
    assert_eq!(table.rows, vec![vec![Some("甲".to_owned()), None]]);
    assert!(!String::from_utf8_lossy(&bytes).contains("只在第二张表"));

    let both = second_sheet_fixture().unwrap();
    let first = read_xlsx(&both).unwrap();
    assert_eq!(first.rows, vec![vec![Some("甲".to_owned())]]);
    assert!(!format!("{first:?}").contains("只在第二张表"));

    let typed = write_typed(
        &[
            TypedCell::Text("name".into()),
            TypedCell::Text("count".into()),
            TypedCell::Text("flag".into()),
            TypedCell::Text("blank".into()),
            TypedCell::Text("total".into()),
        ],
        &[vec![
            TypedCell::Text("甲".into()),
            TypedCell::Number(1.5),
            TypedCell::Bool(true),
            TypedCell::Empty,
            TypedCell::Formula { expr: "=1+2".into(), cached: Some(3.0) },
        ]],
    )
    .unwrap();
    let typed = read_xlsx(&typed).unwrap();
    assert_eq!(
        typed.columns,
        vec!["name".to_owned(), "count".to_owned(), "flag".to_owned(), "blank".to_owned(), "total".to_owned()]
    );
    assert_eq!(typed.rows[0][0].as_deref(), Some("甲"));
    assert_eq!(typed.rows[0][1].as_deref(), Some("1.5"));
    assert_eq!(typed.rows[0][2].as_deref(), Some("true"));
    assert_eq!(typed.rows[0][3], None);
    assert_eq!(typed.rows[0][4].as_deref(), Some("3"));
    assert_ne!(typed.rows[0][4].as_deref(), Some("=1+2"));

    let before = workbook_initializations();
    let chart = read_xlsx(&chart_first_zip()).unwrap_err();
    assert!(chart.contains("不是表"), "{chart}");
    assert!(!chart.contains("只在第二张表"), "{chart}");
    assert_eq!(workbook_initializations(), before);
    let corrupt = read_xlsx(b"PK\x03\x04broken").unwrap_err();
    assert!(corrupt.contains("损坏"), "{corrupt}");
    assert!(read_xlsx(b"").unwrap_err().contains("空"));
    assert!(read_xlsx(b"hello").unwrap_err().contains("不是表"));
    assert!(read_xlsx(&write_xlsx(&["email".into(), "email".into()], &[]).unwrap()).unwrap_err().contains("重复"));
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn drop_and_dialog_keep_xls_xlsx_and_two_megabyte_preview_limits() {
    let _guard = workbook_test_lock();
    let dir = temp_dir("preview");
    let csv = dir.join("rows.csv");
    fs::write(&csv, "name\n甲\n乙\n").unwrap();
    let preview = open_import(&csv.display().to_string(), ImportEntry::Drop).await.unwrap();
    assert!(Path::new(&preview.path).is_absolute(), "{}", preview.path);
    assert_eq!(preview.table.rows.len(), 2);
    assert!(!preview.truncated);

    for name in ["orders.xlsx", "orders.xls"] {
        let message = open_import(&dir.join(name).display().to_string(), ImportEntry::Drop).await.unwrap_err();
        assert!(message.contains("不支持"), "{name}: {message}");
        assert!(message.contains("导入对话框"), "{name}: {message}");
    }
    let xls = open_import(&dir.join("book.xls").display().to_string(), ImportEntry::Dialog).await.unwrap_err();
    assert!(xls.contains(".xls"), "{xls}");
    assert!(!xls.contains("不支持拖放"), "{xls}");

    let xlsx = dir.join("book.xlsx");
    fs::write(&xlsx, write_xlsx(&["name".into()], &[vec![Some("甲".into())]]).unwrap()).unwrap();
    let selected = open_import(&xlsx.display().to_string(), ImportEntry::Dialog).await.unwrap();
    assert_eq!(selected.format, "xlsx");
    assert_eq!(selected.table.rows, vec![vec![Some("甲".to_owned())]]);

    let huge = dir.join("huge.csv");
    let mut body = String::from("name\n");
    while body.len() <= PREVIEW_LIMIT_BYTES as usize {
        body.push_str("甲\n");
    }
    fs::write(&huge, &body).unwrap();
    let capped = open_import(&huge.display().to_string(), ImportEntry::Drop).await.unwrap();
    assert!(capped.file_size > PREVIEW_LIMIT_BYTES);
    assert_eq!(capped.read_bytes, PREVIEW_LIMIT_BYTES);
    assert!(capped.truncated);
    assert!(capped.notice.contains("2 MB"), "{}", capped.notice);
    assert!(capped.table.rows.len() < body.lines().count());

    let fat = dir.join("fat.xlsx");
    fs::write(&fat, vec![0u8; PREVIEW_LIMIT_BYTES as usize + 8]).unwrap();
    let before = workbook_initializations();
    let rejected = open_import(&fat.display().to_string(), ImportEntry::Dialog).await.unwrap_err();
    assert!(rejected.contains("2 MB"), "{rejected}");
    assert!(rejected.contains("没有打开工作簿"), "{rejected}");
    assert_eq!(workbook_initializations(), before);

    let missing = open_import(&dir.join("absent.csv").display().to_string(), ImportEntry::Drop).await.unwrap_err();
    assert!(missing.contains("无法读取"), "{missing}");
    let relative = open_import("rows.csv", ImportEntry::Drop).await.unwrap_err();
    assert!(relative.contains("路径不完整"), "{relative}");
    let _ = fs::remove_dir_all(&dir);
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
    for format in ["csv", "json", "xlsx", "markdown", "insert"] {
        let path = dir.join(format!("loaded.{format}"));
        let mut spec = stage_loaded("loaded", format, &path, columns.clone(), loaded_rows.clone(), true, "items");
        if format == "csv" {
            spec.bom = false;
        }
        let task = super::export_loaded(&spec);
        assert_eq!(task.phase, Phase::Partial, "{format} {}", task.detail);
        assert!(!task.success, "{format}");
        let written = PathBuf::from(task.path.unwrap());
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
        let path = dir.join(format!("full.{format}"));
        let task = export_full(&service, &tasks, &query, &export_request("full", "table-full", &path, format, 0, false, "", true), false).await.unwrap();
        assert_eq!(task.phase, Phase::Done, "{format} {}", task.detail);
        assert!(task.success, "{format} {}", task.detail);
        assert_eq!(task.done_rows, 3, "{format}");
        let written = PathBuf::from(task.path.unwrap());
        assert_eq!(written, path);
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

    let mut failed = stage_loaded("fail", "json", &dir.join("fail.json"), columns, loaded_rows, false, "items");
    failed.fail_after_rows = Some(1);
    let failure = super::export_loaded(&failed);
    assert_eq!(failure.phase, Phase::Failed, "{}", failure.detail);
    assert!(!failure.success);
    assert!(!dir.join("fail.json").exists());
    assert!(failure.path.as_deref().unwrap_or("").contains(".partial"), "{failure:?}");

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

/// 任务详情与面板通知跟随界面语言：全量导出与「导出已读取的行」在中文与英文下各有一条对应内容。
#[tokio::test]
async fn export_task_details_follow_the_interface_language() {
    let dir = temp_dir("locale");
    let file = dir.join("items.sqlite");
    sqlite_file(&file, &["CREATE TABLE items (id INTEGER PRIMARY KEY, note TEXT)", "INSERT INTO items (id, note) VALUES (1, NULL), (2, '乙')"]).await;
    let service = open_service(&dir, "items", &file).await;
    let tasks = TaskBoard::new();
    let query = crate::query::QueryState::new(dir.join("query-history.sqlite"));
    let has_cjk = |text: &str| text.chars().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch));
    // 当前线程接管界面语言：不把英文带给并行的其他用例。
    let _guard = crate::i18n::ThreadInterfaceLocaleGuard::new();
    for (locale, expect_cjk) in [(Locale::ZhCn, true), (Locale::En, false)] {
        crate::i18n::set_interface_locale(locale);
        let tag = if expect_cjk { "zh" } else { "en" };

        // 全量导出的任务详情。
        let path = dir.join(format!("locale-{tag}.csv"));
        let mut request = export_request("locale", "query", &path, "csv", 0, false, "SELECT id, note FROM items", true);
        request.bom = false;
        let task = export_full(&service, &tasks, &query, &request, false).await.unwrap();
        assert_eq!(task.phase, Phase::Done, "{locale:?} {}", task.detail);
        assert_eq!(task.detail, i18n::fill(&i18n::text(locale, "export.live.done"), &[("n", "2")]), "{locale:?}");
        assert_eq!(has_cjk(&task.detail), expect_cjk, "{locale:?} {}", task.detail);

        // 「导出已读取的行」的任务详情。
        let loaded_path = dir.join(format!("loaded-{tag}.csv"));
        let loaded = super::export_loaded(&stage_loaded("locale-loaded", "csv", &loaded_path, vec!["id".into(), "note".into()], vec![vec![Some("1".into()), None]], false, "items"));
        let expected = i18n::fill(
            &i18n::text(locale, "export.loaded.done"),
            &[("n", "1"), ("path", &loaded_path.display().to_string()), ("note", &i18n::text(locale, "export.loaded.noteAll"))],
        );
        assert_eq!(loaded.detail, expected, "{locale:?}");
        assert_eq!(has_cjk(&loaded.detail), expect_cjk, "{locale:?} {}", loaded.detail);

        // 取消优先的提示同样是双语。
        let cancelled = crate::export::prefer_cancel(crate::export::TaskView::finish("locale-cancel", "export", Phase::Done, 3, "detail", None), true);
        assert_eq!(cancelled.phase, Phase::Cancelled);
        assert_eq!(
            cancelled.detail,
            i18n::fill(&i18n::text(locale, "export.task.cancelledPreferred"), &[("n", "3"), ("detail", "detail")]),
            "{locale:?}"
        );
        assert_eq!(has_cjk(&cancelled.detail), expect_cjk, "{locale:?} {}", cancelled.detail);
    }
    // 新增的键两种语言都有内容，英文里不残中文。
    for key in [
        "export.live.done",
        "export.live.donePartial",
        "export.live.cancelled",
        "export.live.noCompleteResult",
        "export.live.residual",
        "export.live.replaceFailed",
        "export.live.parentMissing",
        "export.live.pathNotWritable",
        "export.live.insertNeedsTable",
        "export.live.unknownFormat",
        "export.live.noChannel",
        "export.live.incomplete",
        "export.live.writeFailed",
        "export.live.fileClosed",
        "export.live.noWorksheet",
        "export.live.combined",
        "export.gate.empty",
        "export.task.cancelledWithState",
        "export.task.stale",
        "export.task.notComplete",
        "export.task.cancelledPreferred",
        "export.loaded.needPath",
        "export.loaded.cancelledShort",
        "export.loaded.cancelledDeleted",
        "export.loaded.cancelledResidual",
        "export.loaded.writeFailed",
        "export.loaded.writeFailedResidual",
        "export.loaded.saveFailed",
        "export.loaded.done",
        "export.loaded.notePartial",
        "export.loaded.noteAll",
    ] {
        let zh = i18n::text(Locale::ZhCn, key);
        let en = i18n::text(Locale::En, key);
        assert_ne!(zh, key, "{key}");
        assert_ne!(en, key, "{key}");
        assert_ne!(zh, en, "{key} 两种语言必须不同");
        assert!(!has_cjk(&en), "{key}: {en}");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// R2 验收第 6 条：五种格式下，查询结果全量导出与「导出已读取的行」对同一数据写出的文件内容一致。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn query_full_export_matches_the_loaded_export_on_the_same_data() {
    let _guard = workbook_test_lock();
    let dir = temp_dir("parity");
    let file = dir.join("items.sqlite");
    sqlite_file(&file, &["CREATE TABLE items (id INTEGER PRIMARY KEY, note TEXT)", "INSERT INTO items (id, note) VALUES (1, NULL), (2, '乙'), (3, '丙')"]).await;
    let service = open_service(&dir, "items", &file).await;
    let tasks = TaskBoard::new();
    let query = crate::query::QueryState::new(dir.join("query-history.sqlite"));
    let columns = vec!["id".to_owned(), "note".to_owned()];
    let rows = vec![
        vec![Some("1".to_owned()), None],
        vec![Some("2".to_owned()), Some("乙".to_owned())],
        vec![Some("3".to_owned()), Some("丙".to_owned())],
    ];
    for format in ["csv", "json", "markdown", "insert", "xlsx"] {
        let full_path = dir.join(format!("parity-full.{format}"));
        let loaded_path = dir.join(format!("parity-loaded.{format}"));
        // 与面板的 query_full_request 同一份规则：除 JSON 外都写 UTF-8 BOM。
        let mut request = export_request("parity", "query", &full_path, format, 0, false, "SELECT id, note FROM items ORDER BY id", true);
        request.bom = format != "json";
        let task = export_full(&service, &tasks, &query, &request, false).await.unwrap();
        assert_eq!(task.phase, Phase::Done, "{format} {}", task.detail);
        assert_eq!(task.done_rows, 3, "{format}");

        let loaded = super::export_loaded(&stage_loaded("parity-loaded", format, &loaded_path, columns.clone(), rows.clone(), false, "items"));
        assert!(loaded.success, "{format} {}", loaded.detail);

        let full = fs::read(&full_path).unwrap();
        let loaded = fs::read(&loaded_path).unwrap();
        if format == "xlsx" {
            // 工作簿是压缩包：按读回来的表比较内容。
            assert_eq!(read_xlsx(&full).unwrap(), read_xlsx(&loaded).unwrap(), "{format}");
        } else {
            assert_eq!(full, loaded, "{format} 两条通道写出的文件必须逐字节一致");
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

/// 同名列会被 `read_xlsx` 拒绝（导入侧不允许重复列名），这里直接按读回的单元格矩阵比较两条通道。
/// 行按表头宽度补齐或截断，与 `read_xlsx` 的对齐方式相同。
fn read_xlsx_cells(bytes: &[u8]) -> Vec<Vec<Option<String>>> {
    use calamine::{Data, Reader, Xlsx};
    let mut book = Xlsx::new(std::io::Cursor::new(bytes)).expect("xlsx 应可读");
    let name = book.sheet_names().first().cloned().expect("xlsx 应有第一张表");
    let range = book.worksheet_range(&name).expect("第一张表应是表");
    let mut matrix: Vec<Vec<Option<String>>> = range
        .rows()
        .map(|row| {
            row.iter()
                .map(|cell| match cell {
                    Data::Empty => None,
                    Data::String(text) if text.is_empty() => None,
                    Data::String(text) => Some(text.clone()),
                    other => Some(format!("{other:?}")),
                })
                .collect()
        })
        .collect();
    let width = matrix.first().map_or(0, Vec::len);
    for row in &mut matrix {
        row.resize(width, None);
        row.truncate(width);
    }
    matrix
}

/// 一份「同一数据、两条通道」的对照：查询结果全量导出重新执行 `statement`，
/// 「导出已读取的行」直接写给定的列名与行。
struct ParityCase {
    tag: &'static str,
    statement: &'static str,
    table: &'static str,
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
}

/// 五种格式下两条通道写出同一份文件：文本格式逐字节比较，xlsx 按读回的单元格比较。
async fn assert_export_channels_agree(service: &Arc<Service>, tasks: &TaskBoard, query: &crate::query::QueryState, dir: &Path, case: ParityCase) {
    for format in ["csv", "json", "markdown", "insert", "xlsx"] {
        let full_path = dir.join(format!("{}-full.{format}", case.tag));
        let loaded_path = dir.join(format!("{}-loaded.{format}", case.tag));
        // 与面板的 query_full_request 同一份规则：除 JSON 外都写 UTF-8 BOM。
        let mut request = export_request(&format!("{}-full", case.tag), "query", &full_path, format, 0, false, case.statement, true);
        // INSERT 格式写的是这张表的名字：两条通道必须写同一张表。
        request.table.table = case.table.to_owned();
        request.bom = format != "json";
        let task = export_full(service, tasks, query, &request, false).await.unwrap();
        assert_eq!(task.phase, Phase::Done, "{format} {}", task.detail);
        assert_eq!(task.done_rows, case.rows.len() as u64, "{format} {}", task.detail);

        let loaded = super::export_loaded(&stage_loaded(
            &format!("{}-loaded", case.tag),
            format,
            &loaded_path,
            case.columns.clone(),
            case.rows.clone(),
            false,
            case.table,
        ));
        assert!(loaded.success, "{format} {}", loaded.detail);

        let full = fs::read(&full_path).unwrap();
        let loaded = fs::read(&loaded_path).unwrap();
        if format == "xlsx" {
            // 工作簿是压缩包：按读回来的单元格比较内容。
            assert_eq!(read_xlsx_cells(&full), read_xlsx_cells(&loaded), "{format} 两条通道写出的工作簿内容必须一致");
        } else {
            assert_eq!(full, loaded, "{format} 两条通道写出的文件必须逐字节一致");
        }
    }
}

/// T14：两列同名且取值不同时，JSON 取最后一列、键按首次出现的顺序，其余格式保留全部列；
/// 两条导出通道写出的文件仍然一致。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn query_full_export_matches_the_loaded_export_on_duplicate_column_names() {
    let _guard = workbook_test_lock();
    let dir = temp_dir("parity-dup");
    let file = dir.join("items.sqlite");
    sqlite_file(&file, &["CREATE TABLE items (id INTEGER PRIMARY KEY, note TEXT)", "INSERT INTO items (id, note) VALUES (1, NULL), (2, '乙'), (3, '丙')"]).await;
    let service = open_service(&dir, "items", &file).await;
    let tasks = TaskBoard::new();
    let query = crate::query::QueryState::new(dir.join("query-history.sqlite"));

    assert_export_channels_agree(
        &service,
        &tasks,
        &query,
        &dir,
        ParityCase {
            tag: "dup",
            statement: "SELECT id AS same, note AS same, note FROM items ORDER BY id",
            table: "items",
            columns: vec!["same".to_owned(), "same".to_owned(), "note".to_owned()],
            rows: vec![
                vec![Some("1".to_owned()), None, None],
                vec![Some("2".to_owned()), Some("乙".to_owned()), Some("乙".to_owned())],
                vec![Some("3".to_owned()), Some("丙".to_owned()), Some("丙".to_owned())],
            ],
        },
    )
    .await;

    // 规则本身也被钉住：JSON 的同名列取最后一列（note），键按首次出现的顺序。
    let json = fs::read_to_string(dir.join("dup-full.json")).unwrap();
    assert_eq!(json, "[{\"same\":null,\"note\":null},{\"same\":\"乙\",\"note\":\"乙\"},{\"same\":\"丙\",\"note\":\"丙\"}]");
    let csv = fs::read_to_string(dir.join("dup-full.csv")).unwrap();
    assert_eq!(csv.strip_prefix('\u{feff}').unwrap_or(&csv), "\"same\",\"same\",\"note\"\r\n\"1\",NULL,NULL\r\n\"2\",\"乙\",\"乙\"\r\n\"3\",\"丙\",\"丙\"");
    // xlsx 保留全部三列（含同名列）。
    let sheet = read_xlsx_cells(&fs::read(dir.join("dup-full.xlsx")).unwrap());
    assert_eq!(sheet.first().map(|row| row.iter().map(|cell| cell.clone().unwrap_or_default()).collect::<Vec<_>>()), Some(vec!["same".to_owned(), "same".to_owned(), "note".to_owned()]));
    let _ = fs::remove_dir_all(&dir);
}

/// T14：某一行比列名少几个单元格时，缺格写成 NULL 标记（xlsx 不写单元格）；
/// 两条导出通道写出的文件仍然一致。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn query_full_export_matches_the_loaded_export_on_rows_shorter_than_the_columns() {
    let _guard = workbook_test_lock();
    let dir = temp_dir("parity-short");
    let file = dir.join("gaps.sqlite");
    sqlite_file(
        &file,
        &[
            "CREATE TABLE gaps (id INTEGER PRIMARY KEY, a TEXT, b TEXT, c TEXT)",
            "INSERT INTO gaps (id, a, b, c) VALUES (1, '甲', NULL, NULL), (2, '乙', '丙', NULL), (3, NULL, NULL, NULL), (4, '丁', '戊', '己')",
        ],
    )
    .await;
    let service = open_service(&dir, "items", &file).await;
    let tasks = TaskBoard::new();
    let query = crate::query::QueryState::new(dir.join("query-history.sqlite"));

    assert_export_channels_agree(
        &service,
        &tasks,
        &query,
        &dir,
        ParityCase {
            tag: "short",
            statement: "SELECT id, a, b, c FROM gaps ORDER BY id",
            table: "gaps",
            columns: vec!["id".to_owned(), "a".to_owned(), "b".to_owned(), "c".to_owned()],
            rows: vec![
                // 缺两格、缺一格、缺三格、完整：缺的格子在服务器那一侧都是 NULL。
                vec![Some("1".to_owned()), Some("甲".to_owned())],
                vec![Some("2".to_owned()), Some("乙".to_owned()), Some("丙".to_owned())],
                vec![Some("3".to_owned())],
                vec![Some("4".to_owned()), Some("丁".to_owned()), Some("戊".to_owned()), Some("己".to_owned())],
            ],
        },
    )
    .await;

    // 规则本身也被钉住：缺格按列数取值并写成 NULL 标记，而不是少写一列。
    let csv = fs::read_to_string(dir.join("short-full.csv")).unwrap();
    assert_eq!(
        csv.strip_prefix('\u{feff}').unwrap_or(&csv),
        "\"id\",\"a\",\"b\",\"c\"\r\n\"1\",\"甲\",NULL,NULL\r\n\"2\",\"乙\",\"丙\",NULL\r\n\"3\",NULL,NULL,NULL\r\n\"4\",\"丁\",\"戊\",\"己\""
    );
    let json = fs::read_to_string(dir.join("short-full.json")).unwrap();
    assert_eq!(
        json,
        "[{\"id\":\"1\",\"a\":\"甲\",\"b\":null,\"c\":null},{\"id\":\"2\",\"a\":\"乙\",\"b\":\"丙\",\"c\":null},{\"id\":\"3\",\"a\":null,\"b\":null,\"c\":null},{\"id\":\"4\",\"a\":\"丁\",\"b\":\"戊\",\"c\":\"己\"}]"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// T14：同名列与缺格同时出现时，两条规则叠在一起仍然一致。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn query_full_export_matches_the_loaded_export_on_duplicate_columns_with_short_rows() {
    let _guard = workbook_test_lock();
    let dir = temp_dir("parity-both");
    let file = dir.join("items.sqlite");
    sqlite_file(&file, &["CREATE TABLE items (id INTEGER PRIMARY KEY, note TEXT)", "INSERT INTO items (id, note) VALUES (1, NULL), (2, '乙'), (3, NULL)"]).await;
    let service = open_service(&dir, "items", &file).await;
    let tasks = TaskBoard::new();
    let query = crate::query::QueryState::new(dir.join("query-history.sqlite"));

    assert_export_channels_agree(
        &service,
        &tasks,
        &query,
        &dir,
        ParityCase {
            tag: "both",
            statement: "SELECT id AS same, note AS same FROM items ORDER BY id",
            table: "items",
            columns: vec!["same".to_owned(), "same".to_owned()],
            rows: vec![
                vec![Some("1".to_owned())],
                vec![Some("2".to_owned()), Some("乙".to_owned())],
                vec![Some("3".to_owned())],
            ],
        },
    )
    .await;

    // JSON 的同名列取最后一列，缺格的那一列取不到值，写成 null。
    let json = fs::read_to_string(dir.join("both-full.json")).unwrap();
    assert_eq!(json, "[{\"same\":null},{\"same\":\"乙\"},{\"same\":null}]");
    let csv = fs::read_to_string(dir.join("both-full.csv")).unwrap();
    assert_eq!(csv.strip_prefix('\u{feff}').unwrap_or(&csv), "\"same\",\"same\"\r\n\"1\",NULL\r\n\"2\",\"乙\"\r\n\"3\",NULL");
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
fn exchange_source_capabilities_follow_the_selected_source() {
    use crate::app::views::export::{ExchangeSource, ExchangeSourceKind, QueryExportSource};

    let table = ExchangeSource {
        kind: ExchangeSourceKind::Table,
        item: Some("table-1".to_owned()),
        table: Some(people_table("items", "items")),
        columns: vec!["id".to_owned()],
        rows: vec![vec![Some("1".to_owned())]],
        truncated: true,
        running: false,
        label: "items".to_owned(),
        context: "items / main".to_owned(),
        preview_bytes: Some(crate::grid::DEFAULT_PREVIEW_BYTES),
        condition: Default::default(),
        query: None,
    };
    assert!(table.full_available(), "表数据可以重新读取全量");
    assert!(table.has_columns());

    let source = |query: Option<QueryExportSource>| ExchangeSource {
        kind: ExchangeSourceKind::Query,
        item: Some("query-1".to_owned()),
        table: None,
        columns: vec!["id".to_owned()],
        rows: vec![vec![Some("1".to_owned())]],
        truncated: true,
        running: false,
        label: "查询结果".to_owned(),
        context: "items / main".to_owned(),
        preview_bytes: None,
        condition: Default::default(),
        query,
    };
    let statement = |sql: &str, single: bool| {
        Some(QueryExportSource {
            connection_id: "items".to_owned(),
            engine: "sqlite".to_owned(),
            database: "main".to_owned(),
            sql: sql.to_owned(),
            single,
        })
    };

    // 没有语句的查询结果（多语句、多结果集、固定结果）只有已读取的行。
    assert!(!source(None).full_available(), "没有可重新执行的语句时不能声称全量能力");
    assert!(source(None).has_columns(), "已读取的列仍可导出");
    // 单条只读语句可以重新执行并全量导出。
    assert!(source(statement("SELECT id FROM items", true)).full_available(), "单条只读语句可以重新执行导出");
    // 多语句与非只读语句不能重新执行。
    assert!(!source(statement("SELECT id FROM items", false)).full_available(), "多语句或多结果集不能重新执行导出");
    assert!(!source(statement("SELECT 1; SELECT 2", true)).full_available(), "多语句不能重新执行导出");
    assert!(!source(statement("DELETE FROM items", true)).full_available(), "非只读语句不能重新执行导出");
}

#[test]
fn both_locales_have_exchange_labels() {
    for key in [
        "export.open",
        "export.task.cancelled",
        "export.task.running",
        "export.import.unconfirmed",
        "export.import.choose",
        "export.preview.truncated",
        "export.task.range",
    ] {
        assert_ne!(i18n::text(Locale::ZhCn, key), key);
        assert_ne!(i18n::text(Locale::En, key), key);
    }
    let csv = parse_csv("name,note\n甲,\n\"\",乙\n", ',').unwrap();
    assert_eq!(csv.rows[0], vec![Some("甲".into()), None]);
    assert_eq!(csv.rows[1][0], Some(String::new()));
}

/// 网格"复制为"复用这里的格式写法：CSV 按 RFC 4180 加引号并用 CRLF，NULL 写 NULL 标记；
/// JSON 是对象数组、键按列顺序、NULL 写 null；Markdown 的 NULL 写传入的 NULL 文本；
/// INSERT 按引擎引用标识符，数值列不加引号，NULL 写 NULL。
#[test]
fn render_formats_keep_nulls_quotes_and_column_order_byte_for_byte() {
    use super::write::{render, render_insert_for};
    use crate::grid::{Column, Engine};
    let table = super::ParsedTable {
        columns: vec!["name".into(), "id".into(), "note".into()],
        rows: vec![
            vec![Some("甲".into()), Some("1".into()), None],
            vec![Some("a,\"b\"".into()), Some("2".into()), Some("NULL".into())],
        ],
    };
    let csv = String::from_utf8(render("csv", &table, ',', "NULL", false, "", "").unwrap()).unwrap();
    assert_eq!(csv, "\"name\",\"id\",\"note\"\r\n\"甲\",\"1\",NULL\r\n\"a,\"\"b\"\"\",\"2\",\"NULL\"");
    let json = String::from_utf8(render("json", &table, ',', "NULL", false, "", "").unwrap()).unwrap();
    assert_eq!(json, "[{\"name\":\"甲\",\"id\":\"1\",\"note\":null},{\"name\":\"a,\\\"b\\\"\",\"id\":\"2\",\"note\":\"NULL\"}]");
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert!(parsed[0]["note"].is_null());
    let markdown = String::from_utf8(render("markdown", &table, ',', "NULL", false, "", "").unwrap()).unwrap();
    assert_eq!(markdown, "| name | id | note |\r\n| --- | --- | --- |\r\n| 甲 | 1 | NULL |\r\n| a,\"b\" | 2 | NULL |");

    let columns = vec![
        Column { name: "name".into(), type_name: "text".into(), nullable: true, primary: false, unique: false, auto: false, ..Default::default() },
        Column { name: "id".into(), type_name: "integer".into(), nullable: false, primary: true, unique: true, auto: false, ..Default::default() },
        Column { name: "note".into(), type_name: "text".into(), nullable: true, primary: false, unique: false, auto: false, ..Default::default() },
    ];
    let mysql = render_insert_for(Engine::Mysql, "", "people", &columns, &table);
    assert_eq!(
        mysql,
        "INSERT INTO people (name, id, note) VALUES ('甲', 1, NULL);\r\nINSERT INTO people (name, id, note) VALUES ('a,\"b\"', 2, 'NULL');"
    );
    let sqlserver = render_insert_for(Engine::Sqlserver, "dbo", "people", &columns, &table);
    assert!(sqlserver.starts_with("INSERT INTO dbo.people (name, id, note) VALUES (N'甲', 1, NULL);"), "{sqlserver}");
    // 文件导出的 INSERT 仍是原来的 SQLite 写法。
    let exported = String::from_utf8(render("insert", &table, ',', "NULL", false, "", "people").unwrap()).unwrap();
    assert!(exported.starts_with("INSERT INTO people (name, id, note) VALUES ('甲', '1', NULL);"), "{exported}");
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

#[test]
#[ignore = "manual process-memory and export throughput benchmark"]
fn benchmark_loaded_export_memory() {
    use std::io::Read;
    let path = std::env::temp_dir().join(format!("rillsql-export-bench-{}.csv", uuid::Uuid::new_v4()));
    let payload = "x".repeat(128);
    let rows = (0..100_000).map(|index| (0..4).map(|column| Some(format!("{index}-{column}-{payload}"))).collect()).collect();
    let spec = stage_loaded("memory-benchmark", "csv", &path, vec!["a".into(), "b".into(), "c".into(), "d".into()], rows, false, "items");
    let start = std::time::Instant::now();
    let result = spec.write();
    let elapsed = start.elapsed();
    assert!(result.success, "{}", result.detail);
    assert_eq!(result.done_rows, 100_000);
    let mut file = std::fs::File::open(&path).unwrap();
    let mut buffer = [0u8; 65536];
    let mut bytes = 0u64;
    let mut checksum = 14695981039346656037u64;
    loop {
        let count = file.read(&mut buffer).unwrap();
        if count == 0 { break; }
        bytes += count as u64;
        for byte in &buffer[..count] { checksum = (checksum ^ u64::from(*byte)).wrapping_mul(1099511628211); }
    }
    drop(file);
    eprintln!("export-benchmark rows=100000 columns=4 elapsed_us={} bytes={bytes} checksum={checksum:016x}", elapsed.as_micros());
    std::fs::remove_file(path).unwrap();
}

// ---------------------------------------------------------------- R3 导入时建新表

/// 五种关系型引擎上，每个推断家族都映射到候选表里可用的类型；数值与日期列按对应类型比较或排序。
#[test]
fn every_relational_engine_maps_each_inferred_family_to_a_usable_type() {
    use super::infer::ColumnShape;
    use crate::grid::{value_family, ValueFamily};
    let engines: Vec<_> = crate::adapters::registry::ENGINES
        .into_iter()
        .filter(|engine| crate::adapters::adapter(*engine).capabilities().relational)
        .collect();
    assert_eq!(engines.len(), 5, "导入建表只支持五种关系型引擎：{engines:?}");
    // 一列普通宽度的值：默认类型必须装得下它。
    let shape = ColumnShape { max_chars: 10, int_digits: 3, scale: 2, exponent: false };
    for engine in engines {
        let id = crate::adapters::adapter(engine).meta().id();
        let types = crate::adapters::ddl::types_named(id);
        let chosen = |family| column_type_for(id, family, shape).type_name;
        for family in [InferredFamily::Integer, InferredFamily::Decimal, InferredFamily::Boolean, InferredFamily::Date, InferredFamily::Timestamp, InferredFamily::Text] {
            let name = chosen(family);
            assert!(!name.trim().is_empty(), "{id} {family:?}");
            // 选中的类型要么就是候选，要么是候选基名按文件宽度重新生成的写法，要么是默认类型。
            let base = crate::adapters::ddl::type_base(&name);
            let known = types.type_choices().iter().any(|candidate| crate::adapters::ddl::type_base(candidate) == base) || name == types.default_column_type();
            assert!(known, "{id} {family:?} 选到了候选表之外的类型 {name}");
        }
        // 数值与文本列在五种引擎上都有候选，映射出来的类型必须就是那个家族。
        for (family, wanted) in [
            (InferredFamily::Integer, ValueFamily::Integer),
            (InferredFamily::Decimal, ValueFamily::Decimal),
            (InferredFamily::Text, ValueFamily::Text),
        ] {
            assert_eq!(value_family(&chosen(family)), wanted, "{id} {family:?}");
        }
        // 日期与时间戳：有候选就必须是那个家族，没有候选（如单文件引擎）就回落到默认类型。
        for (family, wanted) in [(InferredFamily::Date, ValueFamily::Date), (InferredFamily::Timestamp, ValueFamily::Datetime)] {
            let name = chosen(family);
            let has_candidate = types.type_choices().iter().any(|choice| value_family(choice) == wanted);
            if has_candidate {
                assert_eq!(value_family(&name), wanted, "{id} {family:?}");
            } else {
                assert_eq!(name, types.default_column_type(), "{id} {family:?} 没有候选时回落到默认类型");
            }
        }
        let boolean = chosen(InferredFamily::Boolean);
        assert!(
            value_family(&boolean) == ValueFamily::Bool || types.flag_type(&boolean) || boolean == types.default_column_type(),
            "{id} 的布尔列类型 {boolean} 既不是布尔类型，也不是方言的开关类型或默认类型"
        );
    }
}

/// 建表结果的事务说明：隐式提交优先给结构页同一句警告，否则活动事务里说明尚未提交。
#[test]
fn the_create_result_names_the_transaction_state() {
    assert_eq!(super::desk::create_transaction_note(true, false), Some("export.create.implicitCommit"));
    assert_eq!(super::desk::create_transaction_note(true, true), Some("export.create.implicitCommit"));
    assert_eq!(super::desk::create_transaction_note(false, true), Some("export.create.notCommitted"));
    assert_eq!(super::desk::create_transaction_note(false, false), None);
}

/// 目标表填一个不存在的表名：推断出的列建表成功后走既有写入，行数与文件一致，数值列按数值比较。
#[tokio::test]
async fn creating_the_missing_table_then_importing_writes_every_row() {
    use crate::grid::{value_family, ValueFamily};
    let dir = temp_dir("create-import");
    let file = dir.join("shop.sqlite");
    sqlite_file(&file, &["CREATE TABLE existing (id INTEGER PRIMARY KEY)"]).await;
    let service = open_service(&dir, "shop", &file).await;
    let csv = dir.join("orders.csv");
    fs::write(&csv, "id,total,day,at,flag,note\n1,9.5,2026-01-02,2026-01-02 03:04,true,甲\n2,10.5,2026-01-03,2026-01-03T04:05:06,false,\n").unwrap();
    let preview = open_import(&csv.display().to_string(), ImportEntry::Drop).await.unwrap();
    let table = people_table("shop", "orders");
    let columns = create_columns("sqlite", &preview.table);
    assert_eq!(value_family(&columns[0].type_name), ValueFamily::Integer, "整数列");
    assert_eq!(value_family(&columns[1].type_name), ValueFamily::Decimal, "小数列");
    assert!(!columns[0].nullable && columns[5].nullable, "含空值的列可空：{columns:?}");

    let plan = preview_create_table(&service, &table, &columns).await.unwrap();
    assert!(plan.executable(), "{plan:?}");
    assert!(plan.sql.iter().any(|sql| sql.to_uppercase().contains("CREATE TABLE")), "{plan:?}");

    let tasks = TaskBoard::new();
    let token = tasks.begin("import");
    let report = create_table_and_import(&service, &tasks, token, &table, &preview.table, &columns, &plan.sql, true).await.unwrap();
    assert!(report.success, "{}", report.message);
    assert_eq!(report.applied, 2, "{}", report.message);
    assert!(report.message.contains("已创建表 orders"), "{}", report.message);
    assert_eq!(scalar_count(&file, "SELECT COUNT(*) FROM orders").await, 2);
    // 小数列按数值比较：10.5 > 9.5 成立；按文本比较则不成立。
    assert_eq!(scalar_count(&file, "SELECT COUNT(*) FROM orders WHERE total > 9.5").await, 1);
    let _ = fs::remove_dir_all(&dir);
}

/// 列名非法或表已存在：不新增表，也不写入任何行。
#[tokio::test]
async fn a_rejected_create_table_adds_no_table_and_writes_no_row() {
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

/// 只读连接：预览是读取照常，建表被守卫拦下，服务器侧没有新表。
#[tokio::test]
async fn a_read_only_connection_never_creates_the_table() {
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

/// 文件没有可用列名（JSON 空数组）时不建表并说明原因。
#[test]
fn a_json_array_without_objects_has_no_usable_column_names() {
    let parsed = parse_json("[]").unwrap();
    assert!(parsed.columns.is_empty());
    assert_eq!(super::infer::column_name_problem(&parsed), Some("export.create.noColumns"));
    assert_eq!(super::infer::column_name_problem(&parse_csv("id,note\n1,甲\n", ',').unwrap()), None);
}

/// JSON（对象数组）与 XLSX 同样走通建表导入。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn json_and_xlsx_files_also_create_the_table_and_import() {
    let _guard = workbook_test_lock();
    let dir = temp_dir("create-formats");
    let file = dir.join("shop.sqlite");
    sqlite_file(&file, &["CREATE TABLE existing (id INTEGER PRIMARY KEY)"]).await;
    let service = open_service(&dir, "shop", &file).await;
    let tasks = TaskBoard::new();

    let json = dir.join("customers.json");
    fs::write(&json, "[{\"id\":\"1\",\"name\":\"甲\"},{\"id\":\"2\",\"name\":\"乙\"}]").unwrap();
    let preview = open_import(&json.display().to_string(), ImportEntry::Dialog).await.unwrap();
    assert_eq!(preview.format, "json");
    let table = people_table("shop", "customers");
    let columns = create_columns("sqlite", &preview.table);
    let plan = preview_create_table(&service, &table, &columns).await.unwrap();
    assert!(plan.executable(), "{plan:?}");
    let token = tasks.begin("import");
    let report = create_table_and_import(&service, &tasks, token, &table, &preview.table, &columns, &plan.sql, true).await.unwrap();
    assert!(report.success, "{}", report.message);
    assert_eq!(scalar_count(&file, "SELECT COUNT(*) FROM customers").await, 2);
    assert_eq!(scalar_text(&file, "SELECT name FROM customers WHERE id = 2").await, "乙");

    let xlsx = dir.join("orders.xlsx");
    fs::write(&xlsx, write_xlsx(&["id".to_owned(), "total".to_owned()], &[vec![Some("1".to_owned()), Some("9.5".to_owned())], vec![Some("2".to_owned()), Some("10.5".to_owned())]]).unwrap()).unwrap();
    let preview = open_import(&xlsx.display().to_string(), ImportEntry::Dialog).await.unwrap();
    assert_eq!(preview.format, "xlsx");
    let table = people_table("shop", "orders");
    let columns = create_columns("sqlite", &preview.table);
    let plan = preview_create_table(&service, &table, &columns).await.unwrap();
    assert!(plan.executable(), "{plan:?}");
    let token = tasks.begin("import");
    let report = create_table_and_import(&service, &tasks, token, &table, &preview.table, &columns, &plan.sql, true).await.unwrap();
    assert!(report.success, "{}", report.message);
    assert_eq!(scalar_count(&file, "SELECT COUNT(*) FROM orders").await, 2);
    assert_eq!(scalar_count(&file, "SELECT COUNT(*) FROM orders WHERE total > 9.5").await, 1);
    let _ = fs::remove_dir_all(&dir);
}

/// 服务器拒绝建表（同名索引占住了名字，本地计划不拦）：不新增表，也不写入任何行。
#[tokio::test]
async fn a_create_table_the_server_rejects_writes_no_row() {
    let dir = temp_dir("create-server-rejected");
    let file = dir.join("shop.sqlite");
    sqlite_file(&file, &["CREATE TABLE existing (id INTEGER PRIMARY KEY)", "CREATE INDEX orders ON existing (id)"]).await;
    let service = open_service(&dir, "shop", &file).await;
    let csv = dir.join("orders.csv");
    fs::write(&csv, "id,note\n1,甲\n").unwrap();
    let preview = open_import(&csv.display().to_string(), ImportEntry::Drop).await.unwrap();
    let table = people_table("shop", "orders");
    let columns = create_columns("sqlite", &preview.table);
    let plan = preview_create_table(&service, &table, &columns).await.unwrap();
    assert!(plan.executable(), "本地计划只认表与视图，同名索引要到服务器才拒绝：{plan:?}");
    let tasks = TaskBoard::new();
    let token = tasks.begin("import");
    let report = create_table_and_import(&service, &tasks, token, &table, &preview.table, &columns, &plan.sql, true).await.unwrap();
    assert!(!report.wrote && !report.success && report.applied == 0, "{}", report.message);
    assert_eq!(scalar_count(&file, "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'orders'").await, 0);
    let _ = fs::remove_dir_all(&dir);
}

/// 连接上有活动事务时，建表与写入都还在当前事务里：结果必须说明尚未提交。
#[tokio::test]
async fn an_active_transaction_reports_that_the_table_and_rows_are_not_committed() {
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

/// 建表被服务器拒绝时也要带事务说明：隐式提交照样结束了用户事务。
#[test]
fn a_rejected_create_table_still_reports_an_implicit_commit() {
    let message = super::desk::create_failure_message(Locale::ZhCn, false, "权限不足", true, false);
    assert!(message.contains("没有新增表"), "{message}");
    assert!(message.contains("隐式提交"), "{message}");
    let english = super::desk::create_failure_message(Locale::En, false, "permission denied", true, false);
    assert!(english.contains("implicit commit"), "{english}");
    // 没有事务效果时不加说明。
    let plain = super::desk::create_failure_message(Locale::ZhCn, false, "权限不足", false, false);
    assert!(!plain.contains("隐式提交") && !plain.contains("尚未提交"), "{plain}");
}

/// 建表前取消：不发出 CREATE TABLE，也不写入任何行。
#[tokio::test]
async fn a_cancelled_create_table_never_sends_the_statement() {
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

/// 建表计划的风险提示与阻断原因按界面语言给出：英文界面下不能是硬编码中文。
#[tokio::test]
async fn create_table_plan_notes_follow_the_interface_language() {
    let dir = temp_dir("create-locale");
    let file = dir.join("shop.sqlite");
    sqlite_file(&file, &["CREATE TABLE existing (id INTEGER PRIMARY KEY)"]).await;
    let service = open_service(&dir, "shop", &file).await;
    let csv = dir.join("orders.csv");
    fs::write(&csv, "id,note\n1,甲\n").unwrap();
    let preview = open_import(&csv.display().to_string(), ImportEntry::Drop).await.unwrap();
    let table = people_table("shop", "orders");
    let columns = create_columns("sqlite", &preview.table);

    let guard = crate::i18n::ThreadInterfaceLocaleGuard::new();
    // 中文界面：原文照旧。
    let plan = preview_create_table(&service, &table, &columns).await.unwrap();
    assert!(plan.risks.iter().any(|(_, text)| text.contains("创建一张新表")), "{plan:?}");
    assert!(plan.risks.iter().any(|(_, text)| text.contains("没有主键")), "{plan:?}");
    // 面板显示时还会按面板语言再过一次：中文界面下生成的计划在英文界面里也显示英文。
    let from_chinese = crate::ddl::english::localize(&plan.risks[0].1, Locale::En);
    assert!(from_chinese.contains("Creates a new table"), "{from_chinese}");
    // 英文界面：同一份计划给出英文。
    crate::i18n::set_interface_locale(Locale::En);
    let english = preview_create_table(&service, &table, &columns).await.unwrap();
    assert!(english.risks.iter().all(|(_, text)| !crate::ddl::english::has_cjk(text)), "英文界面下风险提示不能有中文：{english:?}");
    assert!(english.risks.iter().any(|(_, text)| text.contains("Creates a new table")), "{english:?}");
    assert!(english.risks.iter().any(|(_, text)| text.contains("No primary key")), "{english:?}");
    // 表已存在的阻断原因同样按语言给出。
    let existing = people_table("shop", "existing");
    let blocked = preview_create_table(&service, &existing, &columns).await.unwrap();
    assert!(blocked.blocked.iter().all(|text| !crate::ddl::english::has_cjk(text)), "英文界面下阻断原因不能有中文：{blocked:?}");
    assert!(blocked.blocked.iter().any(|text| text.contains("already exists")), "{blocked:?}");
    drop(guard);
    let _ = fs::remove_dir_all(&dir);
}
