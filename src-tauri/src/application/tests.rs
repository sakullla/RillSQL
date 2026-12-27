use std::sync::Arc;

use super::{AppServices, TaskOutcome};
use crate::application::grid::require_commit;
use crate::application::redis;
use crate::connections::Service;
use crate::connections::transaction::TransactionCoordinator;
use crate::connections::model::{ConnectionDraft, Engine as ConnEngine, SecretInput};
use crate::ddl::{Action, StepStatus};
use crate::ddl::model::{ColumnDraft, DefaultSpec};
use crate::migrate::migrate::{MigrateRequest, MigrateTableRef};
use crate::query::commands::StartRequest;
use crate::grid::commands::{ChangeArg, CommitRequest, CountRequest, ExportRequest, FilterArg, PageRequest, TableRef, ValueArg};
use crate::adapters::mongodb::docs;
use crate::error_info::{FailureSource, WriteOutcome};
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
async fn sqlite_rebuild_isolated_inside_an_existing_transaction() {
    {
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
    {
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
fn server_rejection_and_ddl_update_transaction_state() {
    {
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
    {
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

fn err_text(result: Result<impl Sized, String>) -> String {
    match result {
        Err(message) => message,
        Ok(_) => panic!("应当返回错误"),
    }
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

#[tokio::test]
async fn read_only_guards_cover_redis_and_mongo() {
    {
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
    {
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
    let root = std::path::PathBuf::from(crate::SOURCE_ROOT).join("src");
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
