use std::sync::Arc;

use super::{run_blocking, AppServices, TaskOutcome};
use crate::application::grid::require_commit;
use crate::application::redis;
use crate::connections::Service;
use crate::connections::transaction::TransactionCoordinator;
use crate::compare::{DataRequest, DataTableRequest, SideRequest, StructureRequest};
use crate::connections::commands::ConnectionsState;
use crate::connections::model::{ConnectionDraft, Engine as ConnEngine, SecretInput};
use crate::ddl::{Action, StepStatus};
use crate::ddl::model::{ColumnDraft, DefaultSpec};
use crate::dump::dump::DumpRequest;
use crate::migrate::migrate::{MigrateRequest, MigrateTableRef};
use crate::query::commands::StartRequest;
use crate::query::{RenameRequest, SaveRequest};
use crate::state::{AppState, Platform, SessionState, ShellSettings};
use crate::grid::commands::{ChangeArg, CommitRequest, CountRequest, ExportRequest, FilterArg, PageRequest, TableRef, ValueArg};
use crate::adapters::mongodb::docs;
use crate::error_info::{ErrorCategory, FailureSource, WriteOutcome};
use crate::transaction::{ControlOutcome, ControlSql, StatementOutcome, TransactionEffect, TransactionState, UnknownReason};
use crate::adapters::redis::keys::RedisMutation;

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rillsql-app-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn value(column: &str, text: &str) -> ValueArg {
    ValueArg { column: column.to_owned(), value: Some(text.to_owned()), resolved: false }
}

fn commit_request(connection_id: &str, table: &str) -> CommitRequest {
    CommitRequest {
        table: TableRef {
            connection_id: connection_id.to_owned(),
            database: "main".to_owned(),
            schema: String::new(),
            table: table.to_owned(),
            engine: "sqlite".to_owned(),
            include_foreign_keys: false,
        },
        changes: vec![ChangeArg {
            id: "u:1".to_owned(),
            kind: "update".to_owned(),
            sets: vec![value("name", "乙")],
            locator: vec![value("id", "1")],
            values: Vec::new(),
        }],
        preview_bytes: crate::grid::DEFAULT_PREVIEW_BYTES as u64,
    }
}

#[test]
fn late_results_do_not_replace_a_newer_generation_and_cancel_wins() {
    let tasks = super::TaskBoard::new();
    let first = tasks.begin("query-tab");
    let second = tasks.begin("query-tab");
    assert_ne!(first.id, second.id);
    assert_eq!(first.generation, second.generation);
    tasks.supersede("query-tab");
    assert!(matches!(tasks.accept("query-tab", first, "旧结果"), TaskOutcome::Stale { .. }));
    assert!(matches!(tasks.accept("query-tab", second, "旧结果"), TaskOutcome::Stale { .. }));
    let current = tasks.begin("query-tab");
    assert!(matches!(tasks.accept("query-tab", current, "新结果"), TaskOutcome::Current { value: "新结果", .. }));

    let running = tasks.begin("export");
    assert!(tasks.cancel("export", running.id));
    tasks.supersede("export");
    assert!(matches!(tasks.accept("export", running, "迟到"), TaskOutcome::Cancelled { id } if id == running.id));
}

#[tokio::test]
async fn blocking_work_leaves_the_caller_thread() {
    let caller = std::thread::current().id();
    let seen = run_blocking(move || Ok(std::thread::current().id())).await.unwrap();
    assert_ne!(caller, seen);
}

#[tokio::test]
async fn redis_mongo_and_grid_confirmation_rejects_before_a_session() {
    let dir = temp_dir("guards");
    let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
    let redis_deleted = redis::delete_keys(&service, "missing", 0, vec!["user:1".to_owned()], false).await.unwrap_err();
    assert!(redis_deleted.message().contains("确认"), "{redis_deleted}");
    let redis_keys = redis::exec(&service, "missing", "live#1", 0, "KEYS".to_owned(), vec!["*".to_owned()], true).await.unwrap_err();
    assert!(redis_keys.message().contains("已禁用"), "{redis_keys}");
    let redis_set = redis::exec(&service, "missing", "live#1", 0, "SET".to_owned(), vec!["a".to_owned(), "b".to_owned()], false).await.unwrap_err();
    assert!(redis_set.message().contains("确认"), "{redis_set}");
    let redis_ok_guard = redis::exec(&service, "missing", "live#1", 0, "GET".to_owned(), vec!["a".to_owned()], false).await.unwrap_err();
    assert!(redis_ok_guard.message().contains("还没有打开"), "{redis_ok_guard}");

    let mongo_bad = crate::application::mongo::replace_document(&service, "missing", "订单", "customers", "1", "{\"status\": paid}").await.unwrap_err();
    assert!(mongo_bad.message().contains("语法错误"), "{mongo_bad}");
    assert!(docs::parse_id("{bad").is_err());
    let mongo_unconfirmed = crate::application::mongo::delete_document(&service, "missing", "订单", "customers", "\"65f2c1e4a1b2c3d4e5f60718\"", false).await.unwrap_err();
    assert!(mongo_unconfirmed.message().contains("确认"), "{mongo_unconfirmed}");

    let app = AppServices::new(Arc::clone(&service));
    let rejected = match app.commit_grid(&commit_request("missing", "customers"), false).await {
        Err(message) => message,
        Ok(_) => panic!("未确认的网格提交应当被拒绝"),
    };
    assert!(rejected.contains("确认"), "{rejected}");
    assert!(require_commit(false).is_err());
    let mut unknown = commit_request("missing", "customers");
    unknown.changes[0].kind = "merge".to_owned();
    let unknown = match app.commit_grid(&unknown, true).await {
        Err(message) => message,
        Ok(_) => panic!("未知变更应当被拒绝"),
    };
    assert!(unknown.contains("未知变更"), "{unknown}");

    let filtered = err_text(crate::application::grid::page(&service, &page_request("merge")).await);
    assert!(filtered.contains("未知筛选"), "{filtered}");
    assert!(!filtered.contains("还没有打开"), "{filtered}");
    let counted = err_text(crate::application::grid::count(&service, &count_request("merge")).await);
    assert!(counted.contains("未知筛选"), "{counted}");
    let exported = err_text(crate::application::grid::export(&service, &export_request("sideways", "eq")).await);
    assert!(exported.contains("未知导出范围"), "{exported}");
    assert!(!exported.contains("还没有打开"), "{exported}");
    let described = err_text(crate::application::grid::describe(&service, &table_ref("missing")).await);
    assert!(described.contains("还没有打开"), "{described}");
    let engine = err_text(crate::application::ddl::describe_saved(&service, "missing", "main".to_owned(), String::new(), "other", "customers").await);
    assert!(engine.contains("不支持的数据库"), "{engine}");
    assert!(!engine.contains("还没有打开"), "{engine}");
    let _ = std::fs::remove_dir_all(&dir);
}

fn select_request() -> StartRequest {
    StartRequest {
        connection_id: "notes".to_owned(),
        connection_name: "笔记".to_owned(),
        database: "main".to_owned(),
        engine: "sqlite".to_owned(),
        sql: "SELECT 1".to_owned(),
        limit: 10,
        timeout_ms: None,
    }
}

fn table_ref(id: &str) -> TableRef {
    TableRef {
        connection_id: id.to_owned(),
        database: "main".to_owned(),
        schema: String::new(),
        table: "customers".to_owned(),
        engine: "sqlite".to_owned(),
        include_foreign_keys: false,
    }
}

fn filter_arg(op: &str) -> FilterArg {
    FilterArg { column: "name".to_owned(), op: op.to_owned(), value: Some("甲".to_owned()), second: None, values: Vec::new() }
}

fn page_request(op: &str) -> PageRequest {
    PageRequest { table: table_ref("missing"), filters: vec![filter_arg(op)], sort: None, offset: 0, limit: 10, preview_bytes: 1024, search: None, filter_expression: None }
}

fn count_request(op: &str) -> CountRequest {
    CountRequest { table: table_ref("missing"), filters: vec![filter_arg(op)], search: None, filter_expression: None }
}

fn export_request(mode: &str, op: &str) -> ExportRequest {
    ExportRequest {
        id: "export-1".to_owned(),
        mode: mode.to_owned(),
        table: table_ref("missing"),
        filters: vec![filter_arg(op)],
        sort: None,
        search: None,
        filter_expression: None,
        limit: 10,
        truncated: false,
        statement: String::new(),
        acknowledged: false,
        path: "notes.csv".to_owned(),
        delimiter: ",".to_owned(),
        null_token: "NULL".to_owned(),
        bom: false,
        header: true,
        format: "csv".to_owned(),
    }
}

#[tokio::test]
async fn confirmed_grid_update_and_ddl_execute_hit_sqlite_and_reject_a_stale_preview() {
    let dir = temp_dir("sqlite");
    let database = dir.join("notes.sqlite");
    let setup = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
        .await
        .unwrap();
    sqlx::query("CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT)").execute(&setup).await.unwrap();
    sqlx::query("INSERT INTO customers (id, name) VALUES (1, '甲')").execute(&setup).await.unwrap();
    setup.close().await;

    let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
    service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
    let app = AppServices::new(Arc::clone(&service));
    let committed = match app.commit_grid(&commit_request("notes", "customers"), true).await {
        Ok(value) => value,
        Err(message) => panic!("{message}"),
    };
    assert!(committed.failed.is_none(), "{}", committed.failed.as_ref().map(|item| item.message.clone()).unwrap_or_default());
    assert_eq!(committed.applied.len(), 1);
    let check = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).read_only(true))
        .await
        .unwrap();
    let name: String = sqlx::query_scalar("SELECT name FROM customers WHERE id = 1").fetch_one(&check).await.unwrap();
    assert_eq!(name, "乙");
    check.close().await;

    let request = crate::application::ddl::request("main".to_owned(), String::new(), "sqlite", Action::Vacuum).expect("sqlite vacuum");
    let refused = match crate::application::ddl::execute_request(&service, "notes", &request, &["VACUUM;".to_owned()], false).await {
        Err(message) => message,
        Ok(_) => panic!("未确认的结构变更应当被拒绝"),
    };
    assert!(refused.contains("确认"), "{refused}");
    let plan = match crate::application::ddl::preview_request(&service, "notes", &request).await {
        Ok(value) => value,
        Err(message) => panic!("{message}"),
    };
    assert!(!plan.steps.is_empty(), "{}", plan.blocked.join("; "));
    let confirmed: Vec<String> = plan.steps.iter().map(|step| step.sql.clone()).collect();
    let done = match crate::application::ddl::execute_request_tracked(&service, "notes", &request, &confirmed, true).await {
        Ok(value) => value,
        Err(message) => panic!("{message}"),
    };
    assert!(done.receipt.blocked.is_empty(), "{}", done.receipt.blocked.join("; "));
    assert!(done.receipt.steps.iter().all(|step| step.status == StepStatus::Ok), "{}", done.receipt.steps.iter().map(|step| format!("{:?} {}", step.status, step.message)).collect::<Vec<_>>().join("; "));
    assert!(done.committed, "没有活动事务时结构变更已是最终结果");
    assert!(!done.applied_not_committed);
    assert!(done.transaction_note.is_none());
    let stale = match crate::application::ddl::execute_request(&service, "notes", &request, &["DROP TABLE \"customers\";".to_owned()], true).await {
        Err(message) => message,
        Ok(_) => panic!("与预览不一致的 SQL 应当被拒绝"),
    };
    assert!(stale.contains("没有执行") || stale.contains("不一致"), "{stale}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 建一个真实 SQLite 文件并作为 `notes` 连接打开，返回临时目录、服务与数据库文件路径。
async fn open_sqlite_notes(name: &str, setup: &[&str]) -> (std::path::PathBuf, Arc<Service>, std::path::PathBuf) {
    let dir = temp_dir(name);
    let database = dir.join("notes.sqlite");
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
        .await
        .unwrap();
    for sql in setup {
        sqlx::query(sqlx::AssertSqlSafe((*sql).to_owned())).execute(&pool).await.unwrap();
    }
    pool.close().await;
    let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
    service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
    (dir, service, database)
}

/// 在业务会话上开始共享事务并登记到协调器：按钮/手写 SQL 走的是同一条连接。
async fn begin_shared(service: &Service) -> Arc<TransactionCoordinator> {
    let coordinator = service.transaction_coordinator("notes").expect("事务协调器");
    let command = coordinator.begin(None).expect("开始事务");
    if let ControlSql::Statement(sql) = &command.sql {
        let query = service.query_session("notes").await.unwrap().expect("业务会话");
        query.session.grid_execute(sql).await.expect("执行 BEGIN");
    }
    coordinator.acknowledge(&command.statement, ControlOutcome::Confirmed).unwrap();
    coordinator
}

/// 提交或回滚共享事务，与界面命令一样先在业务会话上执行再登记结果。
async fn finish_shared(service: &Service, commit: bool) {
    let coordinator = service.transaction_coordinator("notes").expect("事务协调器");
    let command = if commit { coordinator.commit().expect("提交") } else { coordinator.rollback().expect("回滚") };
    if let ControlSql::Statement(sql) = &command.sql {
        let query = service.query_session("notes").await.unwrap().expect("业务会话");
        query.session.grid_execute(sql).await.expect("执行 COMMIT/ROLLBACK");
    }
    coordinator.acknowledge(&command.statement, ControlOutcome::Confirmed).unwrap();
}

/// 另一条独立连接读到的值：用来证明未提交修改没有离开当前事务（R2）。
async fn name_on_disk(database: &std::path::Path, id: i64) -> String {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(database).read_only(true))
        .await
        .unwrap();
    let name = sqlx::query_scalar("SELECT name FROM customers WHERE id = ?1").bind(id).fetch_one(&pool).await.unwrap();
    pool.close().await;
    name
}

/// 独立连接读到的表定义原文：结构变更提交前不应出现在这里。
async fn table_sql_on_disk(database: &std::path::Path, table: &str) -> String {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(database).read_only(true))
        .await
        .unwrap();
    let sql: Option<String> = sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1").bind(table).fetch_optional(&pool).await.unwrap();
    pool.close().await;
    sql.unwrap_or_default()
}

fn notes_table_ref() -> TableRef {
    TableRef {
        connection_id: "notes".to_owned(),
        database: "main".to_owned(),
        schema: String::new(),
        table: "notes".to_owned(),
        engine: "sqlite".to_owned(),
        include_foreign_keys: false,
    }
}

fn customers_page() -> PageRequest {
    PageRequest {
        table: TableRef {
            connection_id: "notes".to_owned(),
            database: "main".to_owned(),
            schema: String::new(),
            table: "customers".to_owned(),
            engine: "sqlite".to_owned(),
            include_foreign_keys: false,
        },
        filters: Vec::new(),
        sort: None,
        offset: 0,
        limit: 10,
        preview_bytes: 1024,
        search: None,
        filter_expression: None,
    }
}

fn name_of(dto: &crate::grid::commands::PageDto, id: &str) -> Option<String> {
    dto.rows.iter().find(|row| row.cells.get("id").is_some_and(|value| value.as_deref() == Some(id))).and_then(|row| row.cells.get("name").cloned().flatten())
}

#[tokio::test]
async fn grid_changes_join_the_shared_transaction_until_it_is_rolled_back() {
    let (dir, service, database) = open_sqlite_notes(
        "shared-grid",
        &["CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT)", "INSERT INTO customers (id, name) VALUES (1, '甲')"],
    )
    .await;
    let coordinator = begin_shared(&service).await;
    let active = coordinator.snapshot().expect("事务快照");
    assert_eq!(active.state, TransactionState::Active);

    let committed = crate::application::grid::commit(&service, &commit_request("notes", "customers"), true).await.unwrap();
    assert_eq!(committed.applied.len(), 1);
    assert!(committed.applied_not_committed, "活动事务里的写入不是最终保存：{:?}", committed.rule);
    assert!(!committed.committed);
    assert_eq!(committed.effect, TransactionEffect::StillActive);
    assert_eq!(committed.transaction.as_ref().map(|snapshot| snapshot.state), Some(TransactionState::Active));

    // 同连接业务页读到未提交值。
    let page = crate::application::grid::page(&service, &customers_page()).await.unwrap();
    assert_eq!(name_of(&page, "1"), Some("乙".to_owned()));
    // 独立连接读不到。
    assert_eq!(name_on_disk(&database, 1).await, "甲");

    finish_shared(&service, false).await;
    let after = service.transaction_snapshot("notes").expect("事务快照");
    assert_eq!(after.state, TransactionState::Idle);
    assert!(after.generation > active.generation, "回滚推进事务代次：{} -> {}", active.generation, after.generation);
    let page = crate::application::grid::page(&service, &customers_page()).await.unwrap();
    assert_eq!(name_of(&page, "1"), Some("甲".to_owned()));
    assert_eq!(name_on_disk(&database, 1).await, "甲");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn grid_commit_reports_actual_affected_rows_and_structured_database_failure() {
    let (dir, service, _database) = open_sqlite_notes(
        "grid-receipt",
        &[
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT, email TEXT UNIQUE)",
            "INSERT INTO customers (id, name, email) VALUES (1, '甲', 'a@example.com'), (2, '乙', 'b@example.com')",
        ],
    )
    .await;
    let mut request = commit_request("notes", "customers");
    request.changes = vec![
        ChangeArg {
            id: "u:1".to_owned(),
            kind: "update".to_owned(),
            sets: vec![value("name", "甲改")],
            locator: vec![value("id", "1")],
            values: Vec::new(),
        },
        ChangeArg {
            id: "u:2".to_owned(),
            kind: "update".to_owned(),
            sets: vec![value("email", "a@example.com")],
            locator: vec![value("id", "2")],
            values: Vec::new(),
        },
    ];
    let report = crate::application::grid::commit(&service, &request, true).await.unwrap();
    assert_eq!(report.applied.len(), 1, "第一条修改成功，第二条因唯一约束失败");
    assert_eq!(report.applied[0].id, "u:1");
    assert_eq!(report.applied[0].affected, Some(1), "逐条回执保留驱动影响行数");
    assert_eq!(report.affected_rows, 1, "合计影响行数来自已应用语句，不冒充变更条数");
    let failed = report.failed.as_ref().expect("唯一约束失败");
    assert_eq!(failed.id, "u:2", "失败回执保留 id 供界面关联暂存行/列");
    assert_eq!(failed.error.source, FailureSource::Server);
    assert_eq!(failed.error.category, ErrorCategory::Unrecognized, "无法确定类别时不猜测");
    assert_eq!(failed.error.write_outcome, WriteOutcome::Rejected);
    assert!(failed.error.raw_message.to_ascii_lowercase().contains("unique"), "原始消息不拼本地说明");
    let page = crate::application::grid::page(&service, &customers_page()).await.unwrap();
    assert_eq!(name_of(&page, "1"), Some("甲改".to_owned()));
    assert_eq!(name_of(&page, "2"), Some("乙".to_owned()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sqlite_rebuild_uses_a_savepoint_inside_the_shared_transaction() {
    let (dir, service, database) = open_sqlite_notes(
        "shared-rebuild",
        &["CREATE TABLE notes (id INTEGER PRIMARY KEY, note TEXT)", "INSERT INTO notes (id, note) VALUES (1, '甲')"],
    )
    .await;
    let coordinator = begin_shared(&service).await;
    let columns = vec![
        ColumnDraft { original: Some("id".to_owned()), name: "id".to_owned(), type_name: "INTEGER".to_owned(), nullable: false, default: DefaultSpec::None, comment: String::new(), primary: true, auto: false, dropped: false, ..Default::default() },
        ColumnDraft { original: Some("note".to_owned()), name: "note".to_owned(), type_name: "INTEGER".to_owned(), nullable: true, default: DefaultSpec::None, comment: String::new(), primary: false, auto: false, dropped: false, ..Default::default() },
    ];
    let request = crate::application::ddl::request("main".to_owned(), String::new(), "sqlite", Action::AlterColumns { table: "notes".to_owned(), columns }).unwrap();
    let plan = crate::application::ddl::preview_request(&service, "notes", &request).await.unwrap();
    assert!(plan.blocked.is_empty(), "{:?}", plan.blocked);
    let sql: Vec<&str> = plan.steps.iter().map(|step| step.sql.as_str()).collect();
    assert!(sql.iter().any(|item| item.eq_ignore_ascii_case("SAVEPOINT rillsql_rebuild;")), "重建保存点：{sql:?}");
    assert!(sql.iter().any(|item| item.eq_ignore_ascii_case("RELEASE SAVEPOINT rillsql_rebuild;")), "释放重建保存点：{sql:?}");
    assert!(sql.iter().all(|item| !item.trim().eq_ignore_ascii_case("BEGIN;") && !item.trim().eq_ignore_ascii_case("COMMIT;")), "活动事务里不再另开事务：{sql:?}");
    assert!(sql.iter().all(|item| !item.to_ascii_lowercase().starts_with("pragma foreign_keys")), "事务内不改外键开关：{sql:?}");

    let confirmed: Vec<String> = plan.steps.iter().map(|step| step.sql.clone()).collect();
    let executed = crate::application::ddl::execute_request_tracked(&service, "notes", &request, &confirmed, true).await.unwrap();
    assert!(executed.receipt.blocked.is_empty(), "{:?}", executed.receipt.blocked);
    assert!(executed.receipt.steps.iter().all(|step| step.status == StepStatus::Ok), "{:?}", executed.receipt.steps);
    assert!(executed.applied_not_committed, "结构变更不是最终保存：{}", executed.receipt.rule);
    assert!(!executed.committed);
    assert!(executed.transaction_note.as_deref().is_some_and(|note| note.contains("尚未提交")), "{:?}", executed.transaction_note);
    assert_eq!(executed.effect, TransactionEffect::StillActive);
    assert_eq!(coordinator.snapshot().expect("事务快照").state, TransactionState::Active);

    // 同连接看到新结构；独立连接仍看到旧结构。
    let described = crate::application::grid::describe(&service, &notes_table_ref()).await.unwrap();
    assert_eq!(described.columns.iter().find(|column| column.name == "note").map(|column| column.type_name.as_str()), Some("INTEGER"));
    assert!(table_sql_on_disk(&database, "notes").await.contains("note TEXT"));

    finish_shared(&service, false).await;
    let described = crate::application::grid::describe(&service, &notes_table_ref()).await.unwrap();
    assert_eq!(described.columns.iter().find(|column| column.name == "note").map(|column| column.type_name.as_str()), Some("TEXT"));
    assert!(table_sql_on_disk(&database, "notes").await.contains("note TEXT"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_failed_sqlite_rebuild_rolls_back_only_its_savepoint() {
    let (dir, service, _database) = open_sqlite_notes(
        "shared-rebuild-failure",
        &[
            "CREATE TABLE notes (id INTEGER PRIMARY KEY, note TEXT)",
            "INSERT INTO notes (id, note) VALUES (1, NULL), (2, 'x')",
            "CREATE TABLE parent (id INTEGER PRIMARY KEY)",
            "CREATE TABLE child (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id), label TEXT)",
            // sqlx 默认开启 foreign_keys；先关掉才能留下一条检查时才会被发现的孤立引用。
            "PRAGMA foreign_keys = OFF",
            "INSERT INTO child (id, parent_id, label) VALUES (1, 99, 'x')",
        ],
    )
    .await;
    let _coordinator = begin_shared(&service).await;
    // 先在同一事务里应用一条用户修改：重建失败不能撤销它。
    let mut request = commit_request("notes", "notes");
    request.changes = vec![ChangeArg { id: "u:2".to_owned(), kind: "update".to_owned(), sets: vec![value("note", "乙")], locator: vec![value("id", "2")], values: Vec::new() }];
    let applied = crate::application::grid::commit(&service, &request, true).await.unwrap();
    assert_eq!(applied.applied.len(), 1);

    // 重建 child 的 label 列：复制本身成功，最后的 foreign_key_check 发现孤立引用而失败。
    let columns = vec![
        ColumnDraft { original: Some("id".to_owned()), name: "id".to_owned(), type_name: "INTEGER".to_owned(), nullable: false, default: DefaultSpec::None, comment: String::new(), primary: true, auto: false, dropped: false, ..Default::default() },
        ColumnDraft { original: Some("parent_id".to_owned()), name: "parent_id".to_owned(), type_name: "INTEGER".to_owned(), nullable: true, default: DefaultSpec::None, comment: String::new(), primary: false, auto: false, dropped: false, ..Default::default() },
        ColumnDraft { original: Some("label".to_owned()), name: "label".to_owned(), type_name: "INTEGER".to_owned(), nullable: true, default: DefaultSpec::None, comment: String::new(), primary: false, auto: false, dropped: false, ..Default::default() },
    ];
    let ddl = crate::application::ddl::request("main".to_owned(), String::new(), "sqlite", Action::AlterColumns { table: "child".to_owned(), columns }).unwrap();
    let plan = crate::application::ddl::preview_request(&service, "notes", &ddl).await.unwrap();
    assert!(plan.blocked.is_empty(), "{:?}", plan.blocked);
    let confirmed: Vec<String> = plan.steps.iter().map(|step| step.sql.clone()).collect();
    let executed = crate::application::ddl::execute_request_tracked(&service, "notes", &ddl, &confirmed, true).await.unwrap();
    // 重建失败，但只回滚到保存点：事务仍活动，之前的网格修改还在。
    assert_eq!(executed.effect, TransactionEffect::StillActive);
    assert!(!executed.applied_not_committed, "回滚到保存点的失败重建没有应用变更");
    assert!(!executed.committed);
    assert!(executed.transaction_note.is_none(), "失败的重建不能声称已应用：{:?}", executed.transaction_note);
    assert!(executed.receipt.steps.iter().any(|step| step.status == StepStatus::Failed), "{:?}", executed.receipt.steps);
    assert!(executed.receipt.steps.iter().any(|step| step.status == StepStatus::RolledBack && step.message.contains("保存点")), "{:?}", executed.receipt.steps);

    let note = read_note(&service, 2).await;
    assert_eq!(note.as_deref(), Some("乙"));
    // 重建的表结构回到保存点之前。
    let described = crate::application::grid::describe(
        &service,
        &TableRef { connection_id: "notes".to_owned(), database: "main".to_owned(), schema: String::new(), table: "child".to_owned(), engine: "sqlite".to_owned(), include_foreign_keys: false },
    )
    .await
    .unwrap();
    assert_eq!(described.columns.iter().find(|column| column.name == "label").map(|column| column.type_name.as_str()), Some("TEXT"));

    finish_shared(&service, false).await;
    assert_eq!(read_note(&service, 2).await.as_deref(), Some("x"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_failed_rebuild_without_a_transaction_is_not_reported_as_applied() {
    let (dir, service, _database) = open_sqlite_notes(
        "idle-rebuild-failure",
        &[
            "CREATE TABLE parent (id INTEGER PRIMARY KEY)",
            "CREATE TABLE child (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id), label TEXT)",
            "PRAGMA foreign_keys = OFF",
            "INSERT INTO child (id, parent_id, label) VALUES (1, 99, 'x')",
        ],
    )
    .await;
    let columns = vec![
        ColumnDraft { original: Some("id".to_owned()), name: "id".to_owned(), type_name: "INTEGER".to_owned(), nullable: false, default: DefaultSpec::None, comment: String::new(), primary: true, auto: false, dropped: false, ..Default::default() },
        ColumnDraft { original: Some("parent_id".to_owned()), name: "parent_id".to_owned(), type_name: "INTEGER".to_owned(), nullable: true, default: DefaultSpec::None, comment: String::new(), primary: false, auto: false, dropped: false, ..Default::default() },
        ColumnDraft { original: Some("label".to_owned()), name: "label".to_owned(), type_name: "INTEGER".to_owned(), nullable: true, default: DefaultSpec::None, comment: String::new(), primary: false, auto: false, dropped: false, ..Default::default() },
    ];
    let ddl = crate::application::ddl::request("main".to_owned(), String::new(), "sqlite", Action::AlterColumns { table: "child".to_owned(), columns }).unwrap();
    let plan = crate::application::ddl::preview_request(&service, "notes", &ddl).await.unwrap();
    assert!(plan.blocked.is_empty(), "{:?}", plan.blocked);
    assert!(plan.steps.iter().any(|step| step.sql == "BEGIN;"), "没有外层事务时保留内部重建事务：{:?}", plan.steps.iter().map(|step| step.sql.as_str()).collect::<Vec<_>>());
    let confirmed: Vec<String> = plan.steps.iter().map(|step| step.sql.clone()).collect();
    let executed = crate::application::ddl::execute_request_tracked(&service, "notes", &ddl, &confirmed, true).await.unwrap();
    assert!(executed.receipt.steps.iter().any(|step| step.status == StepStatus::Failed), "{:?}", executed.receipt.steps);
    assert!(!executed.applied_not_committed, "内部重建事务已回滚，不能报告已应用");
    assert!(!executed.committed, "失败的重建不是最终结果");
    assert!(executed.transaction_note.is_none(), "{:?}", executed.transaction_note);
    assert_eq!(executed.effect, TransactionEffect::Unchanged);
    assert_eq!(executed.transaction.map(|snapshot| snapshot.state), Some(TransactionState::Idle));
    let described = crate::application::grid::describe(
        &service,
        &TableRef { connection_id: "notes".to_owned(), database: "main".to_owned(), schema: String::new(), table: "child".to_owned(), engine: "sqlite".to_owned(), include_foreign_keys: false },
    )
    .await
    .unwrap();
    assert_eq!(described.columns.iter().find(|column| column.name == "label").map(|column| column.type_name.as_str()), Some("TEXT"), "回滚后结构不变");
    let _ = std::fs::remove_dir_all(&dir);
}

async fn read_note(service: &Service, id: i64) -> Option<String> {
    let query = service.query_session("notes").await.unwrap().expect("业务会话");
    let sql = format!("SELECT note FROM notes WHERE id = {id}");
    let rows = query.session.grid_fetch_cells(&sql, 1).await.expect("读取 note");
    match rows.first().and_then(|row| row.first()) {
        Some(crate::grid::Cell::Text(text)) => Some(text.clone()),
        _ => None,
    }
}

#[tokio::test]
async fn sqlite_actions_that_cannot_run_inside_a_transaction_are_refused() {
    let (dir, service, _database) = open_sqlite_notes("shared-blocked", &["CREATE TABLE notes (id INTEGER PRIMARY KEY, note TEXT)"]).await;
    let _coordinator = begin_shared(&service).await;
    for action in [Action::Vacuum, Action::SetForeignKeys { enabled: true }, Action::SetPragma { pragma: "journal_mode".to_owned(), value: "wal".to_owned() }] {
        let request = crate::application::ddl::request("main".to_owned(), String::new(), "sqlite", action.clone()).unwrap();
        let plan = crate::application::ddl::preview_request(&service, "notes", &request).await.unwrap();
        assert!(!plan.blocked.is_empty(), "{action:?} 活动事务里必须明确拒绝");
        assert!(plan.steps.is_empty(), "{action:?} 不生成语句：{:?}", plan.steps);
        let receipt = crate::application::ddl::execute_request(&service, "notes", &request, &[], true).await.unwrap();
        assert!(receipt.steps.is_empty(), "{action:?}");
        assert!(!receipt.blocked.is_empty(), "{action:?}");
    }
    finish_shared(&service, false).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_unknown_transaction_blocks_grid_and_structure_writes() {
    let (dir, service, database) = open_sqlite_notes(
        "shared-unknown",
        &["CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT)", "INSERT INTO customers (id, name) VALUES (1, '甲')"],
    )
    .await;
    let coordinator = begin_shared(&service).await;
    // 结果未知：不能在无法确认的事务里继续写入（R10）。
    coordinator.observe_statement(StatementOutcome::Unconfirmed(UnknownReason::ConnectionLost));
    assert_eq!(coordinator.snapshot().expect("事务快照").state, TransactionState::Unknown);
    let refused = match crate::application::grid::commit(&service, &commit_request("notes", "customers"), true).await {
        Err(message) => message,
        Ok(_) => panic!("未知事务里不应执行网格写入"),
    };
    assert!(refused.contains("未知"), "{refused}");
    assert_eq!(name_on_disk(&database, 1).await, "甲", "未知状态不会把写入发出去");

    let ddl = crate::application::ddl::request("main".to_owned(), String::new(), "sqlite", Action::Vacuum).unwrap();
    let plan = crate::application::ddl::preview_request(&service, "notes", &ddl).await.unwrap();
    assert!(!plan.blocked.is_empty(), "未知事务里不执行结构变更");
    assert!(plan.steps.is_empty());
    let receipt = crate::application::ddl::execute_request(&service, "notes", &ddl, &[], true).await.unwrap();
    assert!(!receipt.blocked.is_empty());
    assert!(receipt.steps.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

fn dialected(engine: crate::connections::model::Engine) -> Arc<TransactionCoordinator> {
    Arc::new(TransactionCoordinator::new("c", crate::adapters::adapter(engine).transaction()))
}

#[test]
fn local_grid_compile_errors_do_not_abort_a_postgres_transaction() {
    let postgres = dialected(ConnEngine::Postgres);
    let begin = postgres.begin(None).unwrap();
    postgres.acknowledge(&begin.statement, ControlOutcome::Confirmed).unwrap();
    // 复查失败位置：网格在打开会话后先编译 SQL；未知列之类的错误从未发往数据库。
    let schema = crate::grid::TableSchema {
        engine: ConnEngine::Postgres,
        schema: "public".to_owned(),
        name: "notes".to_owned(),
        kind: "table",
        columns: vec![crate::grid::Column { name: "id".to_owned(), type_name: "integer".to_owned(), primary: true, ..crate::grid::Column::default() }],
        key: vec!["id".to_owned()],
    };
    let local = crate::grid::plan_page(
        &schema,
        &[crate::grid::Filter { column: "note".to_owned(), op: crate::grid::FilterOp::Eq, value: Some("x".to_owned()), second: None, values: Vec::new() }],
        None,
        None,
        None,
        0,
        10,
        1024,
    )
    .expect_err("已删除的列在本地编译时就应失败");
    assert!(local.contains("找不到列 note"), "{local}");
    // 旧实现会把这条本地错误登记成 PostgreSQL 中止；现在本地错误不经过登记。
    super::grid::note_read_failure(&Some(Arc::clone(&postgres)), super::grid::ReadFailure::Local);
    assert_eq!(postgres.snapshot().unwrap().state, TransactionState::Active, "本地编译错误没有发往数据库");

    // 同一句被误当成数据库错误时确实会让 PostgreSQL 中止（这就是要避免的旧行为）。
    let mistaken = dialected(ConnEngine::Postgres);
    let begin = mistaken.begin(None).unwrap();
    mistaken.acknowledge(&begin.statement, ControlOutcome::Confirmed).unwrap();
    super::grid::note_read_failure(&Some(Arc::clone(&mistaken)), super::grid::ReadFailure::Database(&local));
    assert_eq!(mistaken.snapshot().unwrap().state, TransactionState::Aborted);

    // 真正由数据库返回的读取错误仍按方言登记。
    super::grid::note_read_failure(&Some(Arc::clone(&postgres)), super::grid::ReadFailure::Database("column \"note\" does not exist"));
    assert_eq!(postgres.snapshot().unwrap().state, TransactionState::Aborted);
}

#[test]
fn a_postgres_lock_timeout_is_a_server_rejection_and_aborts_the_transaction() {
    let postgres = dialected(ConnEngine::Postgres);
    let begin = postgres.begin(None).unwrap();
    postgres.acknowledge(&begin.statement, ControlOutcome::Confirmed).unwrap();
    let message = "canceling statement due to lock timeout";
    let error = crate::grid::database_failure_info("UPDATE customers SET name = 'x' WHERE id = 1", message);
    assert_eq!(error.source, FailureSource::Server);
    assert_eq!(error.write_outcome, WriteOutcome::Rejected);
    assert_ne!(error.write_outcome, WriteOutcome::Unknown);
    let effect = super::grid::observe_failed_commit(&postgres, &error, message);
    assert_eq!(effect, TransactionEffect::Aborted, "服务器拒绝的语句让 PostgreSQL 事务中止，而不是未知");
    assert_eq!(postgres.snapshot().unwrap().state, TransactionState::Aborted);
}

fn staged_receipt(steps: Vec<(&str, StepStatus, &str)>) -> crate::ddl::Receipt {
    crate::ddl::Receipt {
        blocked: Vec::new(),
        rule: String::new(),
        steps: steps
            .into_iter()
            .map(|(sql, status, message)| crate::ddl::model::StepReceipt { sql: sql.to_owned(), label: String::new(), status, message: message.to_owned() })
            .collect(),
        target: String::new(),
        rebuild: false,
        ..Default::default()
    }
}

#[test]
fn ddl_steps_report_aborted_or_implicitly_committed_transactions() {
    // MySQL/MariaDB：DDL 直接执行，命中隐式提交后事务结束（R9）。
    let mysql = dialected(ConnEngine::Mysql);
    let begin = mysql.begin(None).unwrap();
    mysql.acknowledge(&begin.statement, ControlOutcome::Confirmed).unwrap();
    let receipt = staged_receipt(vec![("ALTER TABLE t ADD c INT;", StepStatus::Ok, "")]);
    let (effect, implicit) = super::ddl::observe_steps(&mysql, &receipt);
    assert_eq!(effect, TransactionEffect::ImplicitCommit);
    assert!(implicit, "命中的是隐式提交");
    assert_eq!(mysql.snapshot().unwrap().state, TransactionState::Idle);

    // PostgreSQL：事务内的结构语句失败把事务置为中止，不自动回滚外层（R4、R8）。
    let postgres = dialected(ConnEngine::Postgres);
    let begin = postgres.begin(None).unwrap();
    postgres.acknowledge(&begin.statement, ControlOutcome::Confirmed).unwrap();
    let failed = staged_receipt(vec![(
        "ALTER TABLE t ADD c INT;",
        StepStatus::Failed,
        "current transaction is aborted, commands ignored until end of transaction block",
    )]);
    let (effect, implicit) = super::ddl::observe_steps(&postgres, &failed);
    assert_eq!(effect, TransactionEffect::Aborted);
    assert!(!implicit);
    assert_eq!(postgres.snapshot().unwrap().state, TransactionState::Aborted);
}

#[test]
fn cancelling_a_background_job_is_visible_and_discards_its_result() {
    let dir = temp_dir("cancel");
    let app = AppServices::new(Arc::new(Service::new_for_test(dir.join("connections.sqlite"))));
    let token = app.tasks.begin("compare");
    super::cancel_compare(&app.tasks, "compare", "cmp-1");
    assert!(super::compare_cancelled("cmp-1"));
    assert!(matches!(app.tasks.accept("compare", token, "差异"), TaskOutcome::Cancelled { .. }));
    app.cancel_grid_export("grid", "export-1");
    super::cancel_dump(&app.tasks, "dump", "dump-1");
    super::cancel_migrate(&app.tasks, "migrate", "migrate-1");
    let _ = std::fs::remove_dir_all(&dir);
}

fn err_text(result: Result<impl Sized, String>) -> String {
    match result {
        Err(message) => message,
        Ok(_) => panic!("应当返回错误"),
    }
}

#[inline(never)]
async fn typed_service_connections(dir: &std::path::Path, service: Arc<Service>, app: &AppServices) {
    let hosted = AppServices::from_state(&ConnectionsState { service: Arc::clone(&service) });
    assert!(hosted.list_connections().await.expect("list").is_empty());
    let tag = app.save_tag(None, "预发😀".to_owned(), "local".to_owned()).await.expect("tag");
    assert_eq!(tag.label, "预发😀");
    assert!(app.list_tags().await.expect("tags").iter().any(|item| item.id == tag.id));
    app.delete_tag(&tag.id).await.expect("delete tag");
    assert!(app.list_tags().await.expect("tags").iter().all(|item| item.id != tag.id));
    let rejected = match app.save_connection(ConnectionDraft::blank(ConnEngine::Sqlite), None, None, None).await {
        Err(error) => error.message(),
        Ok(_) => panic!("空的 SQLite 草稿应当被拒绝"),
    };
    assert!(rejected.contains("数据库文件"), "{rejected}");
    assert!(err_text(app.delete_connection("missing").await).contains("找不到这条连接"));
    assert!(err_text(app.test_connection("missing", None, None, None).await).contains("找不到这条连接"));
    assert!(err_text(app.open_connection("missing", None, None, None).await).contains("找不到这条连接"));
    app.disconnect("missing");
    assert!(err_text(app.focus_database("missing", "").await).contains("数据库名"));
    assert!(err_text(app.confirm_host_key("missing", "aa:bb").await).contains("没有等待确认的主机密钥"));
    assert!(err_text(app.forget_host_key("missing").await).contains("找不到这条连接"));
    let export_path = dir.join("connections.json");
    assert_eq!(app.export_connections(None, None, &export_path).await.expect("export"), 0);
    assert!(err_text(app.import_connections(&dir.join("missing.json"), None).await).contains("读不到"));

    assert!(super::work::catalog_sessions(&service).await.is_empty());
    assert!(super::work::catalog_refresh(&service, &[], Some(0), None, true).await.expect("refresh").is_empty());
    assert!(err_text(super::work::catalog_page(&service, "missing", "main", "", 0, 50).await).contains("找不到这条连接"));
    assert!(err_text(super::work::catalog_definition(&service, "missing", "main", "", "customers", "table", "", "").await).contains("还没有打开"));
}

#[inline(never)]
async fn typed_service_compare(dir: &std::path::Path, service: Arc<Service>) {
    let side = SideRequest { connection_id: "missing".to_owned(), database: "main".to_owned(), schema: String::new(), engine: "sqlite".to_owned() };
    let tasks = super::TaskBoard::new();
    let token = tasks.begin("compare");
    let structure = match super::work::compare_structure(
        &service,
        &tasks,
        "compare",
        token,
        &StructureRequest { id: "cmp".to_owned(), baseline: side.clone(), target: side.clone(), timeout_secs: 0, objects: None },
    )
    .await
    {
        TaskOutcome::Current { value, .. } => value,
        TaskOutcome::Stale { .. } => panic!("当前代次的结构比较被当成过期"),
        TaskOutcome::Cancelled { .. } => panic!("当前代次的结构比较被当成取消"),
    };
    assert_eq!(structure.refused.as_deref(), Some("有一侧还没有打开，不生成脚本。"));
    let token = tasks.begin("compare");
    let data = match super::work::compare_data(
        &service,
        &tasks,
        "compare",
        token,
        &DataRequest {
            id: "data".to_owned(),
            baseline: side.clone(),
            target: side,
            tables: vec![DataTableRequest { name: "customers".to_owned(), key: None, right_name: None }],
            timeout_secs: 0,
        },
    )
    .await
    {
        TaskOutcome::Current { value, .. } => value,
        TaskOutcome::Stale { .. } => panic!("当前代次的数据比较被当成过期"),
        TaskOutcome::Cancelled { .. } => panic!("当前代次的数据比较被当成取消"),
    };
    assert_eq!(data.refused.as_deref(), Some("这一侧还没有打开 不生成脚本。"));
    assert!(err_text(super::work::compare_schemas(&service, "missing", "main").await).contains("还没有打开"));
    assert!(err_text(super::work::read_diagram(&service, "missing", "main", "").await).contains("还没有打开"));
    let dump_tasks = super::TaskBoard::new();
    let dump_token = dump_tasks.begin("dump");
    assert!(err_text(
        super::work::dump_database(
            &service,
            &dump_tasks,
            "dump",
            dump_token,
            &DumpRequest {
                id: "dump".to_owned(),
                connection_id: "missing".to_owned(),
                engine: "sqlite".to_owned(),
                database: "main".to_owned(),
                schemas: Vec::new(),
                tables: Vec::new(),
                include_data: false,
                path: dir.join("dump.sql").to_string_lossy().to_string(),
            },
            &|_| {},
        )
        .await
    )
    .contains("还没有打开"));
    let table = MigrateTableRef {
        connection_id: "missing".to_owned(),
        engine: "sqlite".to_owned(),
        database: "main".to_owned(),
        schema: String::new(),
        table: "customers".to_owned(),
    };
    let migrate_tasks = super::TaskBoard::new();
    let migrate_token = migrate_tasks.begin("migrate");
    assert!(err_text(
        super::work::migrate_data(
            &service,
            &migrate_tasks,
            "migrate",
            migrate_token,
            &MigrateRequest { id: "move".to_owned(), source: table.clone(), target: table, mapping: Vec::new(), options: None },
            &|_| {},
        )
        .await
    )
    .contains("还没有打开"));
}

#[inline(never)]
async fn typed_service_queries(dir: &std::path::Path, service: Arc<Service>, app: &AppServices) {
    assert!(app.query.history().await.expect("history db").list().await.expect("history").is_empty());
    assert!(super::work::list_history(&app.query).await.expect("history").is_empty());
    let saved = super::work::save_saved(
        &app.query,
        &SaveRequest {
            name: "林夏😀".to_owned(),
            sql: "SELECT 1".to_owned(),
            connection_id: "keep".to_owned(),
            connection_name: "客户".to_owned(),
            database_name: "main".to_owned(),
            engine: "sqlite".to_owned(),
        },
    )
    .await
    .expect("save query");
    let renamed = super::work::rename_saved(&app.query, &RenameRequest { id: saved.query.id.clone(), name: "草稿".to_owned() }).await.expect("rename");
    assert_eq!(renamed.name, "草稿");
    assert_eq!(super::work::list_saved(&app.query).await.expect("saved").len(), 1);
    super::work::delete_saved(&app.query, &renamed.id).await.expect("delete saved");
    super::work::clear_history(&app.query).await.expect("clear");
    super::work::delete_history(&app.query, "missing").await.expect("delete missing history");
    let started = super::work::start_query(
        &service,
        &app.query,
        &app.tasks,
        "query-tab",
        StartRequest {
            connection_id: "missing".to_owned(),
            connection_name: "客户".to_owned(),
            database: "main".to_owned(),
            engine: "sqlite".to_owned(),
            sql: "   ".to_owned(),
            limit: 100,
            timeout_ms: None,
        },
    )
    .await;
    assert!(err_text(started).contains("没有发送"));
    let token = app.tasks.begin("query-tab");
    assert!(err_text(super::work::poll_query(&app.query, &app.tasks, "query-tab", token, "missing-run", false).await).contains("找不到这次执行"));
    assert!(!super::work::release_query(&app.query, &app.tasks, "query-tab", "missing-run"));
    let token = app.tasks.begin("query-tab");
    assert!(err_text(super::work::cancel_query(&service, &app.query, &app.tasks, "query-tab", token, "missing-run").await).contains("找不到这次执行"));

    let relative = crate::application::files::write_loaded("notes.csv".to_owned(), "a".to_owned()).await;
    assert!(err_text(relative).contains("完整的文件"));
    let dropped = dir.join("拖放.csv");
    crate::application::files::write_loaded(dropped.to_string_lossy().to_string(), "名称\n林夏😀\n".to_owned()).await.expect("write");
    let preview = crate::application::files::read_dropped_preview(dropped.to_string_lossy().to_string(), Some(1024)).await.expect("preview");
    assert_eq!(preview.format, "csv");
    assert!(preview.text.contains("林夏😀"));

    assert!(app.load_state().await.is_err());
    let skipped = app.import_legacy(&dir.join("no-legacy"), Platform::Windows).await;
    assert!(!skipped.imported && !skipped.wrote_state);
    assert!(!app.state.path().exists());
    app.save_state(&AppState::new(ShellSettings::default(), SessionState::default())).await.expect("save state");
    assert_eq!(app.load_state().await.expect("load").version, crate::state::AppState::new(ShellSettings::default(), SessionState::default()).version);
    let bytes = std::fs::read(app.state.path()).expect("state file");
    let text = String::from_utf8(bytes).expect("utf8");
    assert!(!text.contains("password"));
    assert!(!text.contains("passphrase"));
}

#[tokio::test]
async fn typed_service_reaches_connections_catalog_query_files_and_state() {
    let dir = temp_dir("facade");
    let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
    let app = AppServices::new(Arc::clone(&service));
    typed_service_connections(&dir, Arc::clone(&service), &app).await;
    typed_service_compare(&dir, Arc::clone(&service)).await;
    typed_service_queries(&dir, service, &app).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn query_token_survives_its_own_cancel_and_a_switch_drops_the_old_result() {
    let dir = temp_dir("query-token");
    let database = dir.join("notes.sqlite");
    let setup = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
        .await
        .unwrap();
    sqlx::query("CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT)").execute(&setup).await.unwrap();
    setup.close().await;
    let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
    service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
    let app = AppServices::new(Arc::clone(&service));
    let started = super::work::start_query(&service, &app.query, &app.tasks, "query-tab", select_request()).await.expect("start");
    let (token, mut run) = match started {
        TaskOutcome::Current { token, value } => (token, value),
        TaskOutcome::Stale { .. } => panic!("开始查询没有把代次交回调用方"),
        TaskOutcome::Cancelled { .. } => panic!("开始查询被自己的取消标记丢掉"),
    };
    assert!(run.statements.iter().any(|item| item.sql.contains("SELECT 1")));
    for _ in 0..50 {
        let polled = super::work::poll_query(&app.query, &app.tasks, "query-tab", token, &run.id, false).await.expect("poll");
        run = match polled {
            TaskOutcome::Current { value, .. } => value,
            TaskOutcome::Stale { .. } => panic!("同一次查询的轮询被当成过期"),
            TaskOutcome::Cancelled { .. } => panic!("同一次查询的轮询被当成取消"),
        };
        if run.status != "running" && run.status != "cancel-requested" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(run.status, "done");
    assert!(run.statements.iter().any(|item| item.sql.contains("SELECT 1") && !item.rows.is_empty()));
    app.tasks.supersede("query-tab");
    match super::work::poll_query(&app.query, &app.tasks, "query-tab", token, &run.id, false).await.expect("stale poll") {
        TaskOutcome::Stale { .. } => {}
        TaskOutcome::Current { .. } => panic!("切换后代次仍拿到了完整旧结果"),
        TaskOutcome::Cancelled { .. } => panic!("切换被记成取消"),
    }

    while app.query.is_connection_busy("notes") {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let started = super::work::start_query(&service, &app.query, &app.tasks, "query-cancel", select_request()).await.expect("start cancel");
    let (token, mut run) = match started {
        TaskOutcome::Current { token, value } => (token, value),
        TaskOutcome::Stale { .. } => panic!("第二次开始没有交回代次"),
        TaskOutcome::Cancelled { .. } => panic!("第二次开始被取消"),
    };
    for _ in 0..50 {
        if run.status != "running" && run.status != "cancel-requested" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let polled = super::work::poll_query(&app.query, &app.tasks, "query-cancel", token, &run.id, false).await.expect("poll");
        run = match polled {
            TaskOutcome::Current { value, .. } => value,
            TaskOutcome::Stale { .. } => panic!("取消前的轮询过期"),
            TaskOutcome::Cancelled { .. } => panic!("取消前的轮询被丢掉"),
        };
    }
    let cancelled = super::work::cancel_query(&service, &app.query, &app.tasks, "query-cancel", token, &run.id).await.expect("cancel");
    match cancelled {
        TaskOutcome::Current { value, .. } => {
            assert!(value.statements.iter().any(|item| item.sql.contains("SELECT 1")));
            assert!(value.statements.iter().any(|item| !item.rows.is_empty()), "取消应答丢掉了已完成的行");
        }
        TaskOutcome::Cancelled { .. } => panic!("取消应答被这次取消标记丢掉"),
        TaskOutcome::Stale { .. } => panic!("取消应答被当成过期"),
    }
    match super::work::poll_query(&app.query, &app.tasks, "query-cancel", token, &run.id, false).await.expect("later poll") {
        TaskOutcome::Cancelled { .. } => {}
        TaskOutcome::Current { .. } => panic!("取消后的轮询仍拿到结果"),
        TaskOutcome::Stale { .. } => panic!("取消后的轮询被当成过期"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn superseded_compare_dump_and_migrate_drop_the_result_and_its_progress() {
    let dir = temp_dir("late-work");
    let database = dir.join("notes.sqlite");
    let setup = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
        .await
        .unwrap();
    sqlx::query("CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT)").execute(&setup).await.unwrap();
    setup.close().await;
    let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
    service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
    let tasks = super::TaskBoard::new();
    let side = SideRequest { connection_id: "notes".to_owned(), database: "main".to_owned(), schema: String::new(), engine: "sqlite".to_owned() };
    let token = tasks.begin("compare");
    tasks.supersede("compare");
    match super::work::compare_structure(&service, &tasks, "compare", token, &StructureRequest { id: "cmp".to_owned(), baseline: side.clone(), target: side, timeout_secs: 0, objects: None }).await {
        TaskOutcome::Stale { .. } => {}
        TaskOutcome::Current { .. } => panic!("切换后仍拿到了完整比较结果"),
        TaskOutcome::Cancelled { .. } => panic!("比较被当成取消"),
    }

    let progress = std::sync::atomic::AtomicUsize::new(0);
    let token = tasks.begin("dump");
    tasks.supersede("dump");
    let dumped = super::work::dump_database(
        &service,
        &tasks,
        "dump",
        token,
        &DumpRequest {
            id: "dump".to_owned(),
            connection_id: "notes".to_owned(),
            engine: "sqlite".to_owned(),
            database: "main".to_owned(),
            schemas: Vec::new(),
            tables: Vec::new(),
            include_data: false,
            path: dir.join("dump.sql").to_string_lossy().to_string(),
        },
        &|_| {
            progress.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        },
    )
    .await
    .expect("dump");
    match dumped {
        TaskOutcome::Stale { .. } => {}
        TaskOutcome::Current { .. } => panic!("切换后仍拿到了完整导出结果"),
        TaskOutcome::Cancelled { .. } => panic!("导出被当成取消"),
    }
    assert_eq!(progress.load(std::sync::atomic::Ordering::SeqCst), 0);

    let target = dir.join("copy.sqlite");
    let setup = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&target).create_if_missing(true))
        .await
        .unwrap();
    sqlx::query("CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT)").execute(&setup).await.unwrap();
    setup.close().await;
    service.open_sqlite_for_test("copy", "副本", &target).await.unwrap();
    let table = |id: &str| MigrateTableRef {
        connection_id: id.to_owned(),
        engine: "sqlite".to_owned(),
        database: "main".to_owned(),
        schema: String::new(),
        table: "customers".to_owned(),
    };
    let moved = std::sync::atomic::AtomicUsize::new(0);
    let token = tasks.begin("migrate");
    tasks.supersede("migrate");
    let migrated = super::work::migrate_data(
        &service,
        &tasks,
        "migrate",
        token,
        &MigrateRequest { id: "move".to_owned(), source: table("notes"), target: table("copy"), mapping: Vec::new(), options: None },
        &|_| {
            moved.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        },
    )
    .await
    .expect("migrate");
    match migrated {
        TaskOutcome::Stale { .. } => {}
        TaskOutcome::Current { .. } => panic!("切换后仍拿到了完整迁移结果"),
        TaskOutcome::Cancelled { .. } => panic!("迁移被当成取消"),
    }
    assert_eq!(moved.load(std::sync::atomic::Ordering::SeqCst), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------- R1 只读连接守卫

/// 保存一条连接（不打开）。用于只读守卫：拦截发生在取会话之前，不需要真的连上。
async fn save_connection(service: &Service, id: &str, engine: ConnEngine, read_only: bool) {
    let mut draft = ConnectionDraft::blank(engine);
    draft.id = Some(id.to_owned());
    draft.name = id.to_owned();
    draft.read_only = read_only;
    match engine {
        ConnEngine::Sqlite => draft.file_path = format!("{id}.sqlite"),
        ConnEngine::Redis => {
            draft.host = "127.0.0.1".into();
            draft.database = "0".into();
        }
        ConnEngine::Mongodb => {
            draft.host = "127.0.0.1".into();
            draft.database = "admin".into();
        }
        other => {
            draft.host = "db.example.test".into();
            draft.username = "app".into();
            draft.database = "app".into();
            let _ = other;
        }
    }
    service.save(draft, SecretInput::default()).await.expect("保存连接");
}

/// 建一个真实 SQLite 文件、保存并打开 `notes` 连接；`read_only` 写进连接配置。
async fn open_notes(name: &str, setup: &[&str], read_only: bool) -> (std::path::PathBuf, Arc<Service>, std::path::PathBuf) {
    let dir = temp_dir(name);
    let database = dir.join("notes.sqlite");
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
        .await
        .unwrap();
    for sql in setup {
        sqlx::query(sqlx::AssertSqlSafe((*sql).to_owned())).execute(&pool).await.unwrap();
    }
    pool.close().await;
    let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
    let mut draft = ConnectionDraft::blank(ConnEngine::Sqlite);
    draft.id = Some("notes".to_owned());
    draft.name = "笔记".to_owned();
    draft.file_path = database.display().to_string();
    draft.read_only = read_only;
    service.save(draft, SecretInput::default()).await.expect("保存连接");
    let outcome = service.open("notes", SecretInput::default()).await.expect("打开连接");
    assert!(outcome.connected, "测试连接没有打开");
    (dir, service, database)
}

const READ_ONLY_SETUP: &[&str] = &["CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT)", "INSERT INTO customers (id, name) VALUES (1, '甲')"];

/// R1：只读连接上六个写入落点逐个被拦，服务器侧没有变化；读取照常。
#[tokio::test]
async fn a_read_only_connection_blocks_every_write_landing_point() {
    let (dir, service, database) = open_notes("readonly-guard", READ_ONLY_SETUP, true).await;
    let app = AppServices::new(Arc::clone(&service));
    // 查询执行前的守卫读应用服务的同步快照：先读一次连接列表把快照填上。
    assert!(!app.list_connections().await.expect("连接列表").is_empty());
    assert_eq!(app.cached_read_only("notes"), Some(true));
    let blocked = |message: String| {
        assert!(message.contains("只读"), "拦截原因要写明连接为只读：{message}");
        message
    };

    // 网格提交（含数据导入走的同一条路）。
    blocked(err_text(crate::application::grid::commit(&service, &commit_request("notes", "customers"), true).await));
    assert_eq!(name_on_disk(&database, 1).await, "甲", "服务器侧没有变化");
    // 结构变更、库级管理、对象树危险操作与对象编辑器。
    let request = crate::application::ddl::request("main".to_owned(), String::new(), "sqlite", Action::Vacuum).unwrap();
    blocked(err_text(crate::application::ddl::execute_request(&service, "notes", &request, &["VACUUM;".to_owned()], true).await));
    blocked(err_text(crate::application::ddl::execute_request_tracked(&service, "notes", &request, &["VACUUM;".to_owned()], true).await));

    // 查询执行：整批预检，含一条写入就整批不发送，并指出第一条被拦语句的序号。
    let batch = super::work::start_query(
        &service,
        &app.query,
        &app.tasks,
        "query-tab",
        StartRequest { sql: "SELECT 1; UPDATE customers SET name = '丙'; SELECT 2".to_owned(), ..select_request() },
    )
    .await;
    let message = blocked(err_text(batch));
    assert!(message.contains("第 2 条"), "要指出第一条被拦语句：{message}");
    assert_eq!(name_on_disk(&database, 1).await, "甲", "整批没有发送");

    // 迁移目标端：源端只读不拦，目标端只读才拦。
    save_connection(&service, "copy", ConnEngine::Sqlite, true).await;
    let table = |id: &str| MigrateTableRef { connection_id: id.to_owned(), engine: "sqlite".to_owned(), database: "main".to_owned(), schema: String::new(), table: "customers".to_owned() };
    let tasks = super::TaskBoard::new();
    let token = tasks.begin("migrate");
    blocked(err_text(super::work::migrate_data(&service, &tasks, "migrate", token, &MigrateRequest { id: "move".to_owned(), source: table("notes"), target: table("copy"), mapping: Vec::new(), options: None }, &|_| {}).await));

    // 读取照常：SELECT、执行计划、网格读取与导出。
    let read = super::work::start_query(&service, &app.query, &app.tasks, "query-read", select_request()).await.expect("只读连接上 SELECT 照常");
    match read {
        TaskOutcome::Current { value, .. } => assert!(value.statements.iter().any(|item| item.sql.contains("SELECT 1"))),
        other => panic!("只读连接上的只读查询被拦：{other:?}"),
    }
    // 同一条连接一次只允许一个 run：等上一条跑完再发执行计划。
    for _ in 0..200 {
        if !app.query.is_connection_busy("notes") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let plan = super::work::start_query(
        &service,
        &app.query,
        &app.tasks,
        "query-plan",
        StartRequest { sql: "EXPLAIN QUERY PLAN SELECT * FROM customers".to_owned(), ..select_request() },
    )
    .await
    .expect("只读连接上执行计划照常");
    assert!(matches!(plan, TaskOutcome::Current { .. }));
    assert_eq!(name_of(&crate::application::grid::page(&service, &customers_page()).await.unwrap(), "1"), Some("甲".to_owned()));

    let _ = std::fs::remove_dir_all(&dir);
}

/// R1：Redis 与 MongoDB 的写入口在只读连接上被拦；Redis 只读命令白名单之外的命令（含认不出的命令）一律拦截。
#[tokio::test]
async fn read_only_redis_and_mongo_writes_are_blocked_before_the_session() {
    let dir = temp_dir("readonly-redis-mongo");
    let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
    save_connection(&service, "cache", ConnEngine::Redis, true).await;
    save_connection(&service, "docs", ConnEngine::Mongodb, true).await;
    save_connection(&service, "open-cache", ConnEngine::Redis, false).await;

    let read_only = |message: String| assert!(message.contains("只读"), "拦截原因要写明连接为只读：{message}");
    // Redis 的类型化写入口：连接没打开时照旧给「还没有打开」，不再往后发命令；
    // 连接打开后由守卫拦下（白名单之外的命令含认不出的命令一律拦截，见下一条纯判定测试）。
    for refused in [
        redis::exec(&service, "cache", "live#1", 0, "SET".to_owned(), vec!["user:1".to_owned(), "x".to_owned()], true).await.unwrap_err(),
        redis::mutate(&service, "cache", 0, RedisMutation::SetString { key: "user:1".to_owned(), value: "x".to_owned() }, true).await.unwrap_err(),
        redis::set_ttl(&service, "cache", 0, "user:1".to_owned(), Some(60), true).await.unwrap_err(),
        redis::delete_keys(&service, "cache", 0, vec!["user:1".to_owned()], true).await.unwrap_err(),
        redis::rename_key(&service, "cache", 0, "user:1".to_owned(), "user:2".to_owned(), true).await.unwrap_err(),
        redis::slowlog_reset(&service, "cache", String::new(), true).await.unwrap_err(),
        redis::client_kill(&service, "cache", String::new(), "1".to_owned(), true).await.unwrap_err(),
        redis::publish(&service, "cache", "channel".to_owned(), "payload".to_owned()).await.unwrap_err(),
    ] {
        assert!(refused.message().contains("还没有打开"), "{refused}");
    }
    let get = redis::exec(&service, "cache", "live#1", 0, "GET".to_owned(), vec!["user:1".to_owned()], false).await.unwrap_err();
    assert!(get.message().contains("还没有打开"), "只读命令不在拦截范围：{get}");

    // MongoDB：连接没打开之前就由守卫拦下，原因写明连接为只读。
    read_only(crate::application::mongo::insert_document(&service, "docs", "shop", "customers", "{\"name\": \"甲\"}").await.unwrap_err().to_string());
    read_only(crate::application::mongo::replace_document(&service, "docs", "shop", "customers", "\"65f2c1e4a1b2c3d4e5f60718\"", "{\"name\": \"乙\"}").await.unwrap_err().to_string());
    read_only(crate::application::mongo::delete_document(&service, "docs", "shop", "customers", "\"65f2c1e4a1b2c3d4e5f60718\"", true).await.unwrap_err().to_string());

    // 没开只读的连接行为不变。
    let writable = redis::exec(&service, "open-cache", "live#1", 0, "SET".to_owned(), vec!["a".to_owned(), "b".to_owned()], true).await.unwrap_err();
    assert!(writable.message().contains("还没有打开"), "{writable}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// R1：Redis 命令按已知状态判定——只读连接上只放行显式只读命令白名单，判定不出时一律拦截。
#[test]
fn read_only_redis_commands_are_judged_by_state() {
    use crate::application::guard::{redis_command_refusal, State};
    let args = |items: &[&str]| items.iter().map(|item| (*item).to_owned()).collect::<Vec<_>>();
    // 可写连接不受守卫影响。
    assert!(redis_command_refusal(State::Writable, "SET", &args(&["a", "b"])).is_none());
    // 只读连接：白名单内的读命令放行，其余（含现有分级默认 Readonly 的未知命令）拦截。
    assert!(redis_command_refusal(State::ReadOnly, "GET", &args(&["a"])).is_none());
    assert!(redis_command_refusal(State::ReadOnly, "CONFIG", &args(&["GET", "maxmemory"])).is_none());
    for (word, list) in [("SET", vec!["a", "b"]), ("CONFIG", vec!["SET", "maxmemory", "1"]), ("SOMETHINGNEW", vec![])] {
        let refusal = redis_command_refusal(State::ReadOnly, word, &args(&list)).expect("应当拦截");
        assert!(refusal.message_in(crate::i18n::Locale::ZhCn).contains("只读"), "{word}");
    }
    // 判定不出是否只读：一律拦截。
    assert!(redis_command_refusal(State::Undetermined, "GET", &args(&["a"])).is_some());
}

/// R1：守卫对配置库打不开、或配置库中不存在的连接 id 按无法判定拦截；只有确认存在的可写连接才放行。
#[tokio::test]
async fn an_unknown_connection_is_blocked_as_undetermined() {
    let dir = temp_dir("readonly-unknown");
    let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
    save_connection(&service, "known", ConnEngine::Sqlite, false).await;

    let unknown = err_text(crate::application::grid::commit(&service, &commit_request("unknown", "customers"), true).await);
    assert!(unknown.contains("无法确认") && unknown.contains("只读"), "{unknown}");
    let known = err_text(crate::application::grid::commit(&service, &commit_request("known", "customers"), true).await);
    assert!(!known.contains("只读"), "确认存在的可写连接不受守卫影响：{known}");

    // 配置库打不开：判定不出，同样拦截。
    let blocked = dir.join("blocked");
    std::fs::create_dir_all(&blocked).unwrap();
    std::fs::write(blocked.join("connections.sqlite"), "not a database").unwrap();
    let broken = Arc::new(Service::new_for_test(blocked.join("connections.sqlite")));
    let refused = err_text(crate::application::grid::commit(&broken, &commit_request("known", "customers"), true).await);
    assert!(refused.contains("无法确认"), "{refused}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&blocked);
}

/// R1：守卫给出的原因中英文都有，且带被拦的操作。
#[test]
fn guard_messages_follow_the_interface_language() {
    use crate::application::guard::{Operation, ReadOnly, Reason};
    let read_only = ReadOnly { operation: Operation::GridCommit, reason: Reason::ConnectionReadOnly };
    let zh = read_only.message_in(crate::i18n::Locale::ZhCn);
    let en = read_only.message_in(crate::i18n::Locale::En);
    assert!(zh.contains("连接为只读") && zh.contains("提交表数据"), "{zh}");
    assert!(en.contains("read-only") && en.contains("committing table data"), "{en}");
    assert!(!crate::ddl::english::has_cjk(&en), "{en}");
    let statement = ReadOnly { operation: Operation::Query, reason: Reason::Statement(3) }.message_in(crate::i18n::Locale::ZhCn);
    assert!(statement.contains("第 3 条"), "{statement}");
    let undetermined = ReadOnly { operation: Operation::Structure, reason: Reason::Undetermined }.message_in(crate::i18n::Locale::ZhCn);
    assert!(undetermined.contains("无法确认") && undetermined.contains("结构变更"), "{undetermined}");
    let redis = ReadOnly { operation: Operation::Redis, reason: Reason::RedisCommand("SET".to_owned()) }.message_in(crate::i18n::Locale::En);
    assert!(redis.contains("SET") && !crate::ddl::english::has_cjk(&redis), "{redis}");
}

/// R1 防遗漏：必须调用守卫的写入入口清单。命中数只许增加——入口只增不减，
/// 每个入口的函数体里至少要有一处守卫调用。
const GUARDED_ENTRIES: &[(&str, &str, &str)] = &[
    ("query/commands.rs", "start_workbench_run", "guard::run_refusal("),
    ("query/commands.rs", "start_workbench_run", "guard::state_sync("),
    ("application/grid.rs", "commit", "guard::ensure_writable("),
    ("application/ddl.rs", "execute_request_tracked", "guard::ensure_writable("),
    ("application/work.rs", "migrate_data", "guard::ensure_writable("),
    ("application/redis.rs", "exec", "ensure_redis_command_writable("),
    ("application/redis.rs", "mutate", "ensure_writable(service"),
    ("application/redis.rs", "delete_keys", "ensure_writable(service"),
    ("application/redis.rs", "rename_key", "ensure_writable(service"),
    ("application/redis.rs", "batch", "ensure_writable(service"),
    ("application/redis.rs", "slowlog_reset", "ensure_writable(service"),
    ("application/redis.rs", "client_kill", "ensure_writable(service"),
    ("application/redis.rs", "publish", "ensure_writable(service"),
    ("application/mongo.rs", "replace_document", "ensure_writable(service"),
    ("application/mongo.rs", "insert_document", "ensure_writable(service"),
    ("application/mongo.rs", "delete_document", "ensure_writable(service"),
];

/// 入口清单的记录下限：清单变短说明有写入入口从守卫下溜走了。
const GUARDED_ENTRY_MINIMUM: usize = 16;

/// 取一个函数（`fn name(` 到与它同一缩进的收尾 `}`）的源码。
fn function_body(source: &str, name: &str) -> String {
    let source = source.replace("\r\n", "\n");
    let at = source.find(&format!("fn {name}(")).unwrap_or_else(|| panic!("源码里没有函数 {name}"));
    let line = source[..at].rfind('\n').map_or(0, |end| end + 1);
    let indent: String = source[line..at].chars().take_while(|ch| *ch == ' ').collect();
    let close = format!("\n{indent}}}\n");
    let end = source[at..].find(&close).unwrap_or_else(|| panic!("函数 {name} 没有找到收尾")) + at + close.len();
    source[line..end].to_owned()
}

fn guard_problems(files: &[(String, String)], entries: &[(&str, &str, &str)], minimum: usize) -> Vec<String> {
    let mut problems = Vec::new();
    if entries.len() < minimum {
        problems.push(format!("守卫入口清单由 {minimum} 条减到 {} 条：写入入口必须留在清单里", entries.len()));
    }
    for (file, function, needle) in entries {
        let Some((_, source)) = files.iter().find(|(name, _)| name == file) else {
            problems.push(format!("{file} 不存在，清单需要更新"));
            continue;
        };
        if !function_body(source, function).contains(needle) {
            problems.push(format!("{file}::{function} 没有调用守卫（找不到 `{needle}`）"));
        }
    }
    problems
}

#[test]
fn every_write_entry_point_calls_the_read_only_guard() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let files: Vec<(String, String)> = GUARDED_ENTRIES
        .iter()
        .map(|(file, _, _)| (*file).to_owned())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .map(|file| {
            let source = std::fs::read_to_string(root.join(&file)).unwrap_or_else(|err| panic!("读不到 {file}：{err}"));
            (file, source)
        })
        .collect();
    let problems = guard_problems(&files, GUARDED_ENTRIES, GUARDED_ENTRY_MINIMUM);
    assert!(problems.is_empty(), "只读守卫入口清单未通过：\n{}", problems.join("\n"));

    // 棘轮自测：清单变短、或某个入口里的守卫调用被删掉，都必须被发现。
    let mut shortened = GUARDED_ENTRIES.to_vec();
    shortened.pop();
    assert!(!guard_problems(&files, &shortened, GUARDED_ENTRY_MINIMUM).is_empty(), "清单变短没有被发现");
    let mut stripped = files.clone();
    if let Some((_, source)) = stripped.iter_mut().find(|(name, _)| name == "application/grid.rs") {
        *source = source.replace("guard::ensure_writable(", "// guard removed");
    }
    assert!(
        guard_problems(&stripped, GUARDED_ENTRIES, GUARDED_ENTRY_MINIMUM).iter().any(|problem| problem.contains("application/grid.rs::commit")),
        "删掉守卫调用没有被发现"
    );
}
