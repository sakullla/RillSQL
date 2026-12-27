use std::fs;

use super::store::{commit_changes, customers_fixture, Cell, Change, Filter, FilterOp};
fn filt(column: &str, op: FilterOp, value: Option<&str>) -> Filter {
    Filter { column: column.to_owned(), op, value: value.map(str::to_owned), second: None, values: Vec::new() }
}

#[test]
fn local_commit_failures_and_driver_errors_keep_structured_write_facts() {
    use crate::error_info::{ErrorCategory, FailureSource, StatementEffect, WriteOutcome};

    let mut store = customers_fixture(2);
    let mut rename = std::collections::BTreeMap::new();
    rename.insert("name".to_owned(), Cell::Text("已改".to_owned()));
    let mut clash = std::collections::BTreeMap::new();
    clash.insert("email".to_owned(), Cell::Text("u1@example.com".to_owned()));
    let report = commit_changes(
        &mut store,
        &[
            Change::Update { id: "u:1".to_owned(), row_id: "1".to_owned(), sets: rename },
            Change::Update { id: "u:2".to_owned(), row_id: "2".to_owned(), sets: clash },
        ],
    );
    assert_eq!(report.applied[0].affected, Some(1), "本地提交回执也给出单行影响数");
    let failed = report.failed.expect("duplicate email");
    assert_eq!(failed.id, "u:2");
    assert!(!failed.database_error);
    assert_eq!(failed.error.source, FailureSource::LocalValidation);
    assert_eq!(failed.error.write_outcome, WriteOutcome::NotSent);
    assert_eq!(failed.error.effect, StatementEffect::MayWrite);
    assert!(failed.error.raw_message.is_empty(), "本地校验不伪造服务器原文");

    // 网格执行通道的驱动原文仍按共享保守规则分类：断连写入是未知，明确拒绝是可确认拒绝。
    let lost = crate::grid::database_failure_info("UPDATE customers SET name = 'x' WHERE id = 1", "connection closed");
    assert_eq!(lost.source, FailureSource::Transport);
    assert_eq!(lost.category, ErrorCategory::ConnectionLost);
    assert_eq!(lost.write_outcome, WriteOutcome::Unknown);
    assert!(lost.inferred, "没有结构化信号时文本回退要明确标注");
    let rejected = crate::grid::database_failure_info("UPDATE customers SET name = 'x' WHERE id = 1", "UNIQUE constraint failed: customers.email");
    assert_eq!(rejected.source, FailureSource::Server);
    assert_eq!(rejected.category, ErrorCategory::Unrecognized);
    assert_eq!(rejected.write_outcome, WriteOutcome::Rejected);
    assert_eq!(rejected.raw_message, "UNIQUE constraint failed: customers.email");
    // 未识别的传输/协议错误不能猜成服务器拒绝：写入结果保持未知。
    for message in [
        "An established connection was aborted by the software in your host machine. (os error 10053)",
        "unexpected end of input",
    ] {
        let unknown = crate::grid::database_failure_info("UPDATE customers SET name = 'x' WHERE id = 1", message);
        assert_eq!(unknown.source, FailureSource::Unknown, "{message}");
        assert_eq!(unknown.write_outcome, WriteOutcome::Unknown, "{message}");
        assert_eq!(unknown.raw_message, message);
    }
    // PostgreSQL lock_timeout 含 timeout 但属于服务器拒绝，不能误报连接丢失/写入未知。
    let lock_timeout = crate::grid::database_failure_info("UPDATE customers SET name = 'x' WHERE id = 1", "canceling statement due to lock timeout");
    assert_eq!(lock_timeout.source, FailureSource::Server);
    assert_eq!(lock_timeout.category, ErrorCategory::Unrecognized);
    assert_eq!(lock_timeout.write_outcome, WriteOutcome::Rejected);
    assert!(lock_timeout.inferred, "没有结构化信号时文本回退要明确标注");
    let lock_wait = crate::grid::database_failure_info("UPDATE customers SET name = 'x' WHERE id = 1", "Lock wait timeout exceeded; try restarting transaction");
    assert_eq!(lock_wait.source, FailureSource::Server);
    assert_eq!(lock_wait.write_outcome, WriteOutcome::Rejected);
    let deadlock = crate::grid::database_failure_info("UPDATE customers SET name = 'x' WHERE id = 1", "Deadlock found when trying to get lock; try restarting transaction");
    assert_eq!(deadlock.source, FailureSource::Server);
    assert_eq!(deadlock.write_outcome, WriteOutcome::Rejected);
    let mismatch = crate::grid::unknown_write_failure_info("UPDATE customers SET name = 'x' WHERE id = 1");
    assert!(mismatch.raw_message.is_empty(), "影响行数不符是本地结果判断，不伪造服务器原文");
    assert_eq!(mismatch.write_outcome, WriteOutcome::Unknown);
}

/// 导出通道的提示现在跟随界面语言：断言同时接受中英文写法，不依赖测试进程当前的界面语言。
fn message_has_any(message: &str, fragments: &[&str]) -> bool {
    fragments.iter().any(|fragment| message.contains(fragment))
}

use std::path::PathBuf;

#[test]
fn preview_sql_literals_and_split_follow_the_query_scanner() {
    use super::sql::{self, select_export_gate_for};
    use super::store::{Cell, Column, Engine, TableSchema};

    fn col(name: &str, type_name: &str) -> Column {
        Column { name: name.to_owned(), type_name: type_name.to_owned(), nullable: true, primary: false, unique: false, auto: false, ..Column::default() }
    }
    fn schema(engine: Engine, kind: &'static str, key: &[&str], columns: Vec<Column>) -> TableSchema {
        TableSchema {
            engine,
            schema: "public".to_owned(),
            name: "customers".to_owned(),
            kind,
            columns,
            key: key.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    let columns = vec![col("id", "integer"), col("note", "text"), col("flag", "boolean"), col("blob", "bytea"), col("shape", "geometry")];
    let keyed = schema(Engine::Postgres, "table", &["id"], columns.clone());
    let browse = sql::select_list(&keyed, false);
    assert!(browse.contains("::text"), "{browse}");
    assert!(browse.contains("chr(1)"), "{browse}");
    assert!(browse.contains("encode("), "{browse}");
    let opened = sql::select_list(&keyed, true);
    assert!(opened.contains("::text"), "{opened}");
    assert!(opened.contains("encode("), "{opened}");
    assert!(!opened.contains("chr(1)"), "{opened}");
    assert!(!sql::reads_full_values(&keyed, &[]));
    assert!(sql::reads_full_values(&keyed, &[filt("id", FilterOp::Eq, Some("1"))]));
    let view = sql::select_list(&schema(Engine::Postgres, "view", &["id"], columns.clone()), true);
    assert!(!view.contains("chr(1)"), "{view}");
    let nokey = sql::select_list(&schema(Engine::Postgres, "table", &[], columns), true);
    assert!(!nokey.contains("chr(1)"), "{nokey}");
    assert!(nokey.contains("encode("), "{nokey}");

    let mysql = schema(Engine::Mysql, "table", &["id"], vec![col("id", "int"), col("note", "varchar"), col("blob", "blob")]);
    let mysql_sql = sql::select_list(&mysql, false);
    assert!(mysql_sql.contains("CAST(") && mysql_sql.contains("AS CHAR"), "{mysql_sql}");
    assert!(mysql_sql.contains("CHAR(1)"), "{mysql_sql}");
    let sqlite = schema(Engine::Sqlite, "table", &["id"], vec![col("id", "integer"), col("note", "text")]);
    let sqlite_sql = sql::select_list(&sqlite, false);
    assert!(sqlite_sql.contains("CAST(") && sqlite_sql.contains("AS TEXT"), "{sqlite_sql}");

    let keyed_text = schema(Engine::Postgres, "table", &["token"], vec![col("token", "text"), col("note", "text"), col("payload", "bytea")]);
    let text_sql = sql::select_list(&keyed_text, false);
    assert!(text_sql.starts_with("token::text,"), "{text_sql}");
    assert!(!text_sql.contains("left(token::text"), "{text_sql}");
    assert!(text_sql.contains("chr(1)"), "{text_sql}");
    let keyed_blob = schema(Engine::Postgres, "table", &["payload"], vec![col("payload", "bytea"), col("blob", "bytea")]);
    let blob_sql = sql::select_list(&keyed_blob, false);
    assert!(blob_sql.starts_with("CASE WHEN payload IS NULL THEN NULL ELSE encode(payload, 'hex') END"), "{blob_sql}");
    assert!(!blob_sql.contains("octet_length(payload)"), "{blob_sql}");
    assert!(blob_sql.contains("chr(1)"), "{blob_sql}");
    let mysql_key = schema(Engine::Mysql, "table", &["token"], vec![col("token", "varchar"), col("note", "text")]);
    let mysql_key_sql = sql::select_list(&mysql_key, false);
    assert!(mysql_key_sql.starts_with("CAST(token AS CHAR),"), "{mysql_key_sql}");
    assert!(!mysql_key_sql.contains("LEFT(CAST(token AS CHAR)"), "{mysql_key_sql}");
    let sqlite_key = schema(Engine::Sqlite, "table", &["token"], vec![col("token", "text"), col("note", "text")]);
    let sqlite_key_sql = sql::select_list(&sqlite_key, false);
    assert!(sqlite_key_sql.starts_with("CAST(token AS TEXT),"), "{sqlite_key_sql}");
    assert!(!sqlite_key_sql.contains("substr(CAST(token AS TEXT)"), "{sqlite_key_sql}");

    let flag = col("flag", "bool");
    assert_eq!(sql::sql_cell(Engine::Postgres, Some(&flag), &Cell::Text("t".to_owned())), "TRUE");
    assert_eq!(sql::sql_cell(Engine::Mysql, Some(&flag), &Cell::Text("0".to_owned())), "FALSE");
    let blob = col("blob", "bytea");
    assert_eq!(sql::sql_cell(Engine::Postgres, Some(&blob), &Cell::Text("0A0B".to_owned())), "'\\x0a0b'");
    assert_eq!(sql::sql_cell(Engine::Mysql, Some(&blob), &Cell::Text("aa".to_owned())), "X'aa'");
    assert_eq!(sql::reject_literal(&blob, &Cell::Text("zz".to_owned())).as_deref(), Some("这不是十六进制"));
    assert!(sql::reject_literal(&col("note", "text"), &Cell::Text("\u{1}t:11:hello".to_owned())).is_none());
    let synthetic = format!("\u{1}t:3000:{}", "a".repeat(1024));
    assert_eq!(sql::reject_literal(&col("note", "text"), &Cell::Text(synthetic.clone())).as_deref(), Some("预览内容不能写回"));
    assert!(sql::reject_literal_with(&col("note", "text"), &Cell::Text(synthetic.clone()), true, 1024).is_none());
    // 上限来自读出这段值的那次读取：4 KB 上限下 3000 字节的文本已经是原值，不再当预览挡住。
    assert!(sql::reject_literal_with(&col("note", "text"), &Cell::Text(synthetic), false, 4096).is_none());
    assert_eq!(sql::reject_literal(&col("payload", "jsonb"), &Cell::Text("{".to_owned())).as_deref(), Some("JSON 不合法，不能写回"));
    assert!(sql::reject_literal(&col("payload", "json"), &Cell::Text("{\"a\":1}".to_owned())).is_none());
    assert!(sql::reject_literal(&col("payload", "jsonb"), &Cell::Null).is_none());
    assert_eq!(sql::reject_literal(&col("note", "text"), &Cell::Text("\u{1}b:12".to_owned())).as_deref(), Some("预览内容不能写回"));
    assert_eq!(sql::reject_literal(&col("shape", "geometry"), &Cell::Null).as_deref(), Some("几何类型不能从格子保存"));
    assert!(sql::reject_literal(&col("mystery", ""), &Cell::Text("a".to_owned())).unwrap().contains("类型未知"));
    assert!(sql::reject_literal(&col("weird", "interval"), &Cell::Null).unwrap().contains("不能判断写回方式"));
    assert!(sql::reject_literal(&flag, &Cell::Text("maybe".to_owned())).unwrap().contains("布尔"));

    let dollar = "SELECT $$a;b$$";
    assert_eq!(sql::split_sql("postgres", dollar).len(), 1);
    assert!(select_export_gate_for("postgres", dollar).is_ok());
    assert_eq!(sql::split_sql("mysql", "SELECT 1 # c;\n").len(), 1);
    assert_eq!(sql::split_sql("mysql", "SELECT 1; # comment\nSELECT 2").len(), 2);
    assert!(select_export_gate_for("mysql", "SELECT 1; # comment\nSELECT 2").is_err());
    assert_eq!(sql::split_sql("mysql", "SELECT 1 # c;\nSELECT 2").len(), 1);
    assert_eq!(sql::split_sql("postgres", "SELECT 1 # c;\nSELECT 2").len(), 2);
    let forwarded = crate::query::split_sql("postgres", "SELECT 1; SELECT 2");
    assert_eq!(
        sql::split_sql("postgres", "SELECT 1; SELECT 2"),
        forwarded.pieces.into_iter().map(|piece| piece.text).filter(|text| !text.trim().is_empty()).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn open_session_reads_writes_and_exports_without_a_second_connection() {
    use super::live::{self, ExportMode, ExportSpec, Mutation, MutationKind};
    use crate::connections::{CatalogSession, Service};

    let dir = std::env::temp_dir().join(format!("rillsql-grid-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let database = dir.join("notes.sqlite");
    let setup = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
        .await
        .unwrap();
    sqlx::query("CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, email TEXT UNIQUE, note TEXT)")
        .execute(&setup)
        .await
        .unwrap();
    for index in 0..130 {
        let id = index + 1;
        let note: Option<&str> = if index == 0 {
            None
        } else if index == 1 {
            Some("")
        } else if index == 2 {
            Some("他说\"你好\"，\n下一行,还有逗号")
        } else {
            Some("备注")
        };
        sqlx::query("INSERT INTO customers (id, name, email, note) VALUES (?1, ?2, ?3, ?4)")
            .bind(id)
            .bind(format!("n{id:03}"))
            .bind(format!("u{id}@example.com"))
            .bind(note)
            .execute(&setup)
            .await
            .unwrap();
    }
    sqlx::query("CREATE TABLE notes (label TEXT)").execute(&setup).await.unwrap();
    sqlx::query("INSERT INTO notes (label) VALUES ('same'), ('same')").execute(&setup).await.unwrap();
    sqlx::query("CREATE VIEW v_customers AS SELECT id, name FROM customers").execute(&setup).await.unwrap();
    setup.close().await;

    let service = Service::new_for_test(dir.join("connections.sqlite"));
    service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
    let session = service.catalog_session("notes").expect("已打开会话");
    assert!(service.catalog_session("notes").is_some());

    let schema = live::describe(&session, "main", "", "customers", "sqlite").await.unwrap();
    assert_eq!(schema.kind, "table");
    assert_eq!(schema.key, vec!["id".to_owned()]);
    assert!(schema.columns.iter().any(|column| column.name == "id" && column.primary && column.auto));
    let refused = live::describe(&session, "other", "", "customers", "sqlite").await.unwrap_err();
    assert!(refused.contains("没有另开连接"));
    let scripted = live::describe(&CatalogSession::Scripted, "main", "", "customers", "sqlite").await.unwrap_err();
    assert!(scripted.contains("没有连着可查询"));

    let page = live::query_page(&session, "main", "", "customers", "sqlite", &[], None, 0, 100).await.unwrap();
    assert_eq!(page.rows.len(), 100);
    assert!(page.truncated);
    assert!(page.sql.contains("LIMIT 100"));
    assert!(page.sql.contains("CAST(") && page.sql.contains("AS TEXT"), "{}", page.sql);
    assert!(page.sql.contains("char(1)"), "{}", page.sql);
    assert!(page.rows[0].located);
    assert_eq!(page.rows[0].cells.get("note"), Some(&Cell::Null));
    assert_eq!(page.rows[1].cells.get("note"), Some(&Cell::Text(String::new())));
    let filtered = live::query_page(&session, "main", "", "customers", "sqlite", &[filt("id", FilterOp::Gt, Some("100"))], None, 0, 100)
        .await
        .unwrap();
    assert_eq!(filtered.rows.len(), 30);
    assert!(!filtered.truncated);
    assert!(filtered.sql.contains("> 100"));
    assert!(!filtered.sql.contains(" OR "));
    let injected = live::query_page(&session, "main", "", "customers", "sqlite", &[filt("name", FilterOp::Eq, Some("a' OR '1'='1"))], None, 0, 50)
        .await
        .unwrap();
    assert!(injected.rows.is_empty());
    assert!(injected.sql.contains("''"));
    let nulls = live::query_page(&session, "main", "", "customers", "sqlite", &[filt("note", FilterOp::Null, None)], None, 0, 10).await.unwrap();
    let blanks = live::query_page(&session, "main", "", "customers", "sqlite", &[filt("note", FilterOp::Empty, None)], None, 0, 10).await.unwrap();
    assert_eq!(nulls.rows.len(), 1);
    assert_eq!(blanks.rows[0].cells.get("note"), Some(&Cell::Text(String::new())));
    assert_eq!(live::count_rows(&session, "main", "", "customers", "sqlite", &[filt("id", FilterOp::Gt, Some("100"))]).await.unwrap(), 30);

    let locator_for = |page: &live::LivePage, id: &str| {
        page.rows
            .iter()
            .find(|row| row.cells.get("id") == Some(&Cell::Text(id.to_owned())))
            .expect("row")
            .locator
            .clone()
    };
    let first = locator_for(&page, "1");
    let second = locator_for(&page, "2");
    let third = locator_for(&page, "3");
    let report = live::commit(
        &session,
        "main",
        "",
        "customers",
        "sqlite",
        &[
            Mutation { id: "u:1".to_owned(), kind: MutationKind::Update, sets: vec![("name".to_owned(), Cell::Text("已改".to_owned()))], locator: first, values: Vec::new(), resolved: Vec::new() },
            Mutation { id: "u:2".to_owned(), kind: MutationKind::Update, sets: vec![("email".to_owned(), Cell::Text("u1@example.com".to_owned()))], locator: second, values: Vec::new(), resolved: Vec::new() },
            Mutation { id: "d:3".to_owned(), kind: MutationKind::Delete, sets: Vec::new(), locator: third, values: Vec::new(), resolved: Vec::new() },
        ],
    )
    .await
    .unwrap();
    assert!(!report.rolled_back);
    assert_eq!(report.applied.len(), 1);
    assert_eq!(report.applied[0].affected, Some(1), "成功回执保留驱动影响行数");
    assert!(!report.applied[0].sql.contains("BEGIN"));
    let failed = report.failed.unwrap();
    assert!(failed.message.to_ascii_lowercase().contains("unique"));
    assert_eq!(failed.error.source, crate::error_info::FailureSource::Server);
    assert_eq!(failed.error.write_outcome, crate::error_info::WriteOutcome::Rejected);
    assert!(failed.error.raw_message.to_ascii_lowercase().contains("unique"));
    let kept = live::query_page(&session, "main", "", "customers", "sqlite", &[filt("id", FilterOp::Eq, Some("1"))], None, 0, 5).await.unwrap();
    assert_eq!(kept.rows[0].cells.get("name"), Some(&Cell::Text("已改".to_owned())));
    let email = live::query_page(&session, "main", "", "customers", "sqlite", &[filt("id", FilterOp::Eq, Some("2"))], None, 0, 5).await.unwrap();
    assert_eq!(email.rows[0].cells.get("email"), Some(&Cell::Text("u2@example.com".to_owned())));
    assert!(live::query_page(&session, "main", "", "customers", "sqlite", &[filt("id", FilterOp::Eq, Some("3"))], None, 0, 5).await.unwrap().rows.len() == 1);

    let fresh = live::commit(
        &session,
        "main",
        "",
        "customers",
        "sqlite",
        &[Mutation {
            id: "new-customer".to_owned(),
            kind: MutationKind::Insert,
            sets: Vec::new(),
            locator: Vec::new(),
            values: vec![("name".to_owned(), Cell::Text("新客户".to_owned())), ("email".to_owned(), Cell::Text("fresh@example.com".to_owned()))],
            resolved: Vec::new(),
        }],
    )
    .await
    .unwrap();
    assert!(fresh.failed.is_none());
    assert_eq!(fresh.applied[0].affected, Some(1));
    let saved = live::query_page(&session, "main", "", "customers", "sqlite", &[filt("email", FilterOp::Eq, Some("fresh@example.com"))], None, 0, 5).await.unwrap();
    assert_eq!(saved.rows.len(), 1);
    assert!(saved.rows[0].located);

    let notes = live::describe(&session, "main", "", "notes", "sqlite").await.unwrap();
    assert!(notes.key.is_empty());
    let note_page = live::query_page(&session, "main", "", "notes", "sqlite", &[], None, 0, 10).await.unwrap();
    assert!(note_page.rows.iter().all(|row| !row.located));
    let inserted = live::commit(
        &session,
        "main",
        "",
        "notes",
        "sqlite",
        &[Mutation { id: "new-note".to_owned(), kind: MutationKind::Insert, sets: Vec::new(), locator: Vec::new(), values: vec![("label".to_owned(), Cell::Text("新".to_owned()))], resolved: Vec::new() }],
    )
    .await
    .unwrap();
    assert!(inserted.failed.is_none());
    let note_after = live::query_page(&session, "main", "", "notes", "sqlite", &[], None, 0, 10).await.unwrap();
    assert_eq!(note_after.rows.len(), 3);
    assert!(note_after.rows.iter().all(|row| !row.located));
    let blocked_delete = live::commit(
        &session,
        "main",
        "",
        "notes",
        "sqlite",
        &[Mutation { id: "d:o".to_owned(), kind: MutationKind::Delete, sets: Vec::new(), locator: vec![("label".to_owned(), Cell::Text("same".to_owned()))], values: Vec::new(), resolved: Vec::new() }],
    )
    .await
    .unwrap();
    assert!(blocked_delete.applied.is_empty());
    assert!(blocked_delete.failed.unwrap().message.contains("无法唯一确定"));
    assert_eq!(live::count_rows(&session, "main", "", "notes", "sqlite", &[]).await.unwrap(), 3);

    let view = live::describe(&session, "main", "", "v_customers", "sqlite").await.unwrap();
    assert_eq!(view.kind, "view");
    let view_write = live::commit(
        &session,
        "main",
        "",
        "v_customers",
        "sqlite",
        &[Mutation { id: "new-view".to_owned(), kind: MutationKind::Insert, sets: Vec::new(), locator: Vec::new(), values: vec![("name".to_owned(), Cell::Text("x".to_owned()))], resolved: Vec::new() }],
    )
    .await
    .unwrap();
    assert!(view_write.failed.unwrap().message.contains("只有数据表"));

    let spec = |id: &str, mode: ExportMode, path: &str, limit: u64, truncated: bool, statement: &str, acknowledged: bool| ExportSpec {
        id: id.to_owned(),
        mode,
        database: "main".to_owned(),
        schema: String::new(),
        table: "customers".to_owned(),
        engine_hint: "sqlite".to_owned(),
        filters: Vec::new(),
        sort: None,
        search: None,
        filter_expression: None,
        limit,
        truncated,
        statement: statement.to_owned(),
        acknowledged,
        path: path.to_owned(),
        delimiter: ",".to_owned(),
        null_token: String::new(),
        bom: false,
        header: true,
        format: "csv".to_owned(),
        fail_after_rows: None,
        cancel_after_rows: None,
    };
    let partial_path = dir.join("customers.csv");
    let partial = live::run_export(&session, &spec("partial", ExportMode::TableLoaded, &partial_path.display().to_string(), 100, true, "", true)).await;
    assert!(partial.success);
    assert!(partial.partial);
    assert!(message_has_any(&partial.message, &["不是完整结果", "not the complete result"]), "{}", partial.message);
    let partial_file = PathBuf::from(partial.path.unwrap());
    assert!(partial_file.display().to_string().contains("（部分）"));
    assert_eq!(partial.written_rows, 100);
    let partial_body = fs::read_to_string(&partial_file).unwrap();
    assert!(partial_body.contains("他说\"\"你好\"\""));
    assert!(partial_body.contains("下一行,还有逗号"));
    let null_line = partial_body.lines().find(|line| line.starts_with("\"1\",")).expect("id 1");
    assert!(null_line.ends_with(','), "{null_line}");
    assert!(!null_line.ends_with("\"\""));
    let empty_line = partial_body.lines().find(|line| line.starts_with("\"2\",")).expect("id 2");
    assert!(empty_line.ends_with(",\"\""));

    let full_path = dir.join("customers-full.csv");
    let full = live::run_export(&session, &spec("full", ExportMode::TableFull, &full_path.display().to_string(), 0, true, "", true)).await;
    assert!(full.success);
    assert!(!full.partial);
    assert_eq!(full.written_rows, 131);
    assert!(!message_has_any(&full.message, &["不是完整结果", "not the complete result"]), "{}", full.message);

    let query_path = dir.join("query.csv");
    let query = live::run_export(
        &session,
        &spec("query", ExportMode::Query, &query_path.display().to_string(), 0, true, "SELECT id, note FROM customers WHERE id = 3", true),
    )
    .await;
    assert!(query.success);
    assert_eq!(query.written_rows, 1);
    // 任务详情要显示实际发送的语句：用户原文，没有自动追加的读取上限。
    assert_eq!(query.sent_sql.as_deref(), Some("SELECT id, note FROM customers WHERE id = 3"));
    assert!(fs::read_to_string(query.path.unwrap()).unwrap().contains("他说\"\"你好\"\""));
    // 流式写入期间把已写行数写回任务状态；任务结束后清掉，最终行数以结果为准。
    assert_eq!(super::commands::export_progress_rows("query"), None, "任务结束后不留进度");
    let denied = live::run_export(&session, &spec("denied", ExportMode::Query, &dir.join("denied.csv").display().to_string(), 0, true, "DELETE FROM customers", true)).await;
    assert!(!denied.success);
    assert_eq!(denied.status, "blocked");
    assert!(!dir.join("denied.csv").exists());
    let multi = live::run_export(&session, &spec("multi", ExportMode::Query, &dir.join("multi.csv").display().to_string(), 0, true, "SELECT 1; DELETE FROM customers", true)).await;
    assert!(!multi.success);
    assert!(!dir.join("multi.csv").exists());
    let quiet = live::run_export(&session, &spec("quiet", ExportMode::Query, &dir.join("quiet.csv").display().to_string(), 0, true, "SELECT id FROM customers", false)).await;
    assert!(!quiet.success);
    assert_eq!(quiet.status, "blocked");
    assert!(!dir.join("quiet.csv").exists());

    live::request_cancel("job-cancel");
    let cancelled = live::run_export(&session, &spec("job-cancel", ExportMode::TableFull, &dir.join("cancel.csv").display().to_string(), 0, false, "", true)).await;
    assert!(!cancelled.success);
    assert_eq!(cancelled.status, "cancelled");
    assert!(message_has_any(&cancelled.message, &["未完成的文件已删除", "the unfinished file was deleted"]), "{}", cancelled.message);
    assert!(!dir.join("cancel.csv").exists());
    assert!(!PathBuf::from(format!("{}.partial", dir.join("cancel.csv").display())).exists());

    let mut failing = spec("fail", ExportMode::TableLoaded, &dir.join("fail.csv").display().to_string(), 100, true, "", true);
    failing.fail_after_rows = Some(1);
    let failed = live::run_export(&session, &failing).await;
    assert!(!failed.success);
    assert!(message_has_any(&failed.message, &["不会冒充完整结果", "will not be presented as a complete result"]), "{}", failed.message);
    let residual = PathBuf::from(failed.residual_path.unwrap());
    assert!(residual.exists());
    let residual_body = fs::read_to_string(&residual).unwrap();
    assert!(residual_body.contains("\"1\""));
    assert!(!residual_body.contains("n130"));
    let mut mid_cancel = spec("mid-cancel", ExportMode::TableLoaded, &dir.join("mid.csv").display().to_string(), 10, true, "", true);
    mid_cancel.cancel_after_rows = Some(1);
    let mid = live::run_export(&session, &mid_cancel).await;
    assert_eq!(mid.status, "cancelled");
    assert!(!mid.success);
    assert!(!dir.join("mid（部分）.csv").exists());
    assert!(!PathBuf::from(format!("{}.partial", dir.join("mid（部分）.csv").display())).exists());

    let mut json_spec = spec("json", ExportMode::TableLoaded, &dir.join("rows.json").display().to_string(), 2, false, "", true);
    json_spec.format = "json".to_owned();
    let json = live::run_export(&session, &json_spec).await;
    assert!(json.success);
    assert_eq!(json.written_rows, 2);
    let json_body = fs::read_to_string(json.path.unwrap()).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json_body).unwrap();
    assert!(parsed.as_array().unwrap().len() == 2);
    assert!(json_body.contains("\"note\":null"));
    assert!(json_body.contains("\"note\":\"\""));
    let mut insert_spec = spec("insert", ExportMode::TableLoaded, &dir.join("rows.sql").display().to_string(), 2, false, "", true);
    insert_spec.format = "insert".to_owned();
    let inserted_file = live::run_export(&session, &insert_spec).await;
    assert!(inserted_file.success);
    let insert_body = fs::read_to_string(inserted_file.path.unwrap()).unwrap();
    assert!(insert_body.contains("INSERT INTO customers"));
    assert!(insert_body.contains("NULL"));
    assert!(!insert_body.contains("CREATE TABLE"));
    let kept = dir.join("kept.json");
    fs::write(&kept, "[{\"id\":\"old\"}]").unwrap();
    let mut failed_json = spec("json-fail", ExportMode::TableLoaded, &kept.display().to_string(), 2, false, "", true);
    failed_json.format = "json".to_owned();
    failed_json.fail_after_rows = Some(0);
    let failed_keep = live::run_export(&session, &failed_json).await;
    assert!(!failed_keep.success);
    assert_eq!(fs::read_to_string(&kept).unwrap(), "[{\"id\":\"old\"}]");
    let unnamed = spec("unnamed", ExportMode::Query, &dir.join("no-table.sql").display().to_string(), 0, false, "SELECT 1", true);
    let mut unnamed = unnamed;
    unnamed.format = "insert".to_owned();
    unnamed.table = String::new();
    let blocked_insert = live::run_export(&session, &unnamed).await;
    assert_eq!(blocked_insert.status, "blocked");
    assert!(!dir.join("no-table.sql").exists());

    let missing = live::run_export(&session, &spec("missing", ExportMode::TableFull, &dir.join("missing").join("out.csv").display().to_string(), 0, false, "", true)).await;
    assert!(!missing.success);
    assert!(message_has_any(&missing.message, &["路径不可写", "Path not writable"]), "{}", missing.message);
    assert!(missing.residual_path.is_none());

    match &session {
        CatalogSession::Sqlite { pool, .. } => {
            let tables: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'customers'")
                .fetch_one(pool)
                .await
                .unwrap();
            assert_eq!(tables, 1);
        }
        _ => panic!("会话应该仍是原来的 SQLite 池"),
    }
    drop(session);
    drop(service);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn located_rows_preview_until_a_key_reread_and_bad_literals_are_not_sent() {
    use super::live::{self, ExportMode, ExportSpec, Mutation, MutationKind};
    use crate::connections::Service;

    let dir = std::env::temp_dir().join(format!("rillsql-grid-preview-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let database = dir.join("typed.sqlite");
    let setup = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
        .await
        .unwrap();
    sqlx::query("CREATE TABLE docs (id INTEGER PRIMARY KEY, note TEXT, flag BOOLEAN, blob BLOB, g GEOMETRY, mystery)")
        .execute(&setup)
        .await
        .unwrap();
    let long = "a".repeat(3000);
    sqlx::query("INSERT INTO docs (id, note, flag, blob, g, mystery) VALUES (1, 'short', 't', x'abcd', 'POINT(0 0)', '2020-01-01 00:00:00')")
        .execute(&setup)
        .await
        .unwrap();
    sqlx::query("INSERT INTO docs (id, note, flag, blob, g, mystery) VALUES (2, ?1, 'f', NULL, NULL, '')")
        .bind(&long)
        .execute(&setup)
        .await
        .unwrap();
    sqlx::query("CREATE VIEW v_docs AS SELECT id, note FROM docs").execute(&setup).await.unwrap();
    sqlx::query("CREATE TABLE loose_notes (label TEXT)").execute(&setup).await.unwrap();
    sqlx::query("INSERT INTO loose_notes (label) VALUES (?1)").bind(&long).execute(&setup).await.unwrap();
    setup.close().await;

    let service = Service::new_for_test(dir.join("connections.sqlite"));
    service.open_sqlite_for_test("typed", "类型", &database).await.unwrap();
    let session = service.catalog_session("typed").expect("已打开会话");
    let page = live::query_page(&session, "main", "", "docs", "sqlite", &[], None, 0, 10).await.unwrap();
    assert!(page.sql.contains("CAST(") && page.sql.contains("AS TEXT"), "{}", page.sql);
    assert!(page.sql.contains("char(1)"), "{}", page.sql);
    let short = page.rows.iter().find(|row| row.cells.get("id") == Some(&Cell::Text("1".to_owned()))).unwrap();
    let wide = page.rows.iter().find(|row| row.cells.get("id") == Some(&Cell::Text("2".to_owned()))).unwrap();
    assert_eq!(short.cells.get("note"), Some(&Cell::Text("short".to_owned())));
    match wide.cells.get("note") {
        Some(Cell::Text(text)) => {
            assert!(text.starts_with("\u{1}t:3000:"), "{text}");
            assert_eq!(text.trim_start_matches("\u{1}t:3000:").len(), 1024);
            assert!(!text.contains('\u{fffd}'));
        }
        other => panic!("长文本应该是预览信封 {other:?}"),
    }
    match short.cells.get("blob") {
        Some(Cell::Text(text)) => assert_eq!(text, "\u{1}b:2"),
        other => panic!("二进制应该只带字节数 {other:?}"),
    }
    assert_eq!(short.cells.get("g"), Some(&Cell::Text("POINT(0 0)".to_owned())));
    assert_eq!(short.cells.get("mystery"), Some(&Cell::Text("2020-01-01 00:00:00".to_owned())));

    let opened = live::query_page(&session, "main", "", "docs", "sqlite", &[filt("id", FilterOp::Eq, Some("2"))], None, 0, 1).await.unwrap();
    assert!(!opened.sql.contains("char(1)"), "{}", opened.sql);
    assert!(opened.sql.contains("lower(hex("), "{}", opened.sql);
    assert_eq!(opened.rows[0].cells.get("note"), Some(&Cell::Text(long.clone())));
    assert_eq!(opened.rows[0].cells.get("blob"), Some(&Cell::Null));

    let locator = short.locator.clone();
    let blob_rejected = live::commit(
        &session,
        "main",
        "",
        "docs",
        "sqlite",
        &[Mutation { id: "bad-blob".to_owned(), kind: MutationKind::Update, sets: vec![("blob".to_owned(), Cell::Text("zz".to_owned()))], locator: locator.clone(), values: Vec::new(), resolved: Vec::new() }],
    )
    .await
    .unwrap();
    let blob_failed = blob_rejected.failed.expect("zz 不能发送");
    assert!(blob_failed.sql.is_empty());
    assert!(blob_failed.message.contains("这不是十六进制"));
    let geometry_rejected = live::commit(
        &session,
        "main",
        "",
        "docs",
        "sqlite",
        &[Mutation { id: "bad-geo".to_owned(), kind: MutationKind::Update, sets: vec![("g".to_owned(), Cell::Null)], locator: locator.clone(), values: Vec::new(), resolved: Vec::new() }],
    )
    .await
    .unwrap();
    let geometry_failed = geometry_rejected.failed.expect("几何不能保存");
    assert!(geometry_failed.sql.is_empty());
    assert!(geometry_failed.message.contains("几何"));
    let unknown_rejected = live::commit(
        &session,
        "main",
        "",
        "docs",
        "sqlite",
        &[Mutation { id: "bad-type".to_owned(), kind: MutationKind::Update, sets: vec![("mystery".to_owned(), Cell::Text("x".to_owned()))], locator: locator.clone(), values: Vec::new(), resolved: Vec::new() }],
    )
    .await
    .unwrap();
    let unknown_failed = unknown_rejected.failed.expect("类型未知不能编辑");
    assert!(unknown_failed.sql.is_empty());
    assert!(unknown_failed.message.contains("类型未知"));

    let saved = live::commit(
        &session,
        "main",
        "",
        "docs",
        "sqlite",
        &[Mutation { id: "flag".to_owned(), kind: MutationKind::Update, sets: vec![("flag".to_owned(), Cell::Text("yes".to_owned()))], locator, values: Vec::new(), resolved: Vec::new() }],
    )
    .await
    .unwrap();
    assert!(saved.failed.is_none());
    assert!(saved.applied[0].sql.contains("TRUE"));
    assert!(!saved.applied[0].sql.contains("'yes'"));

    let preview_rejected = live::commit(
        &session,
        "main",
        "",
        "docs",
        "sqlite",
        &[Mutation {
            id: "preview".to_owned(),
            kind: MutationKind::Update,
            sets: vec![("note".to_owned(), Cell::Text(format!("\u{1}t:3000:{}", "a".repeat(1024))))],
            locator: short.locator.clone(),
            values: Vec::new(),
            resolved: Vec::new(),
        }],
    )
    .await
    .unwrap();
    let preview_failed = preview_rejected.failed.expect("预览不能写回");
    assert!(preview_failed.sql.is_empty());
    assert!(preview_failed.message.contains("预览"));

    let export_path = dir.join("docs-full.csv");
    let exported = live::run_export(
        &session,
        &ExportSpec {
            id: "docs-full".to_owned(),
            mode: ExportMode::TableFull,
            database: "main".to_owned(),
            schema: String::new(),
            table: "docs".to_owned(),
            engine_hint: "sqlite".to_owned(),
            filters: Vec::new(),
            sort: None,
            search: None,
            filter_expression: None,
            limit: 0,
            truncated: false,
            statement: String::new(),
            acknowledged: true,
            path: export_path.display().to_string(),
            delimiter: ",".to_owned(),
            null_token: String::new(),
            bom: false,
            header: true,
            format: "csv".to_owned(),
            fail_after_rows: None,
            cancel_after_rows: None,
        },
    )
    .await;
    assert!(exported.success, "{}", exported.message);
    let body = fs::read_to_string(exported.path.unwrap()).unwrap();
    assert!(body.contains(&long), "{body}");
    assert!(body.contains("abcd"), "{body}");
    assert!(!body.contains('\u{1}'), "{body}");

    let view = live::query_page(&session, "main", "", "v_docs", "sqlite", &[], None, 0, 10).await.unwrap();
    assert!(!view.sql.contains("char(1)"), "{}", view.sql);
    let view_long = view.rows.iter().find(|row| row.cells.get("id") == Some(&Cell::Text("2".to_owned()))).unwrap();
    assert_eq!(view_long.cells.get("note"), Some(&Cell::Text(long.clone())));
    let loose = live::query_page(&session, "main", "", "loose_notes", "sqlite", &[], None, 0, 10).await.unwrap();
    assert!(!loose.sql.contains("char(1)"), "{}", loose.sql);
    assert_eq!(loose.rows[0].cells.get("label"), Some(&Cell::Text(long)));
    assert!(loose.rows.iter().all(|row| !row.located));

    drop(session);
    drop(service);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn locating_large_results_only_copies_keys_and_rejects_duplicates_and_nulls() {
    let schema = super::store::customers_fixture(0).schema;
    let columns = vec!["id".to_owned(), "name".to_owned()];
    let mut rows: Vec<_> = (0..100_000).map(|id| vec![Some(id.to_string()), Some("payload".repeat(32))]).collect();
    rows.push(rows[10].clone());
    rows.push(vec![None, Some("null key".into())]);
    let located = super::locate_sheet(&schema, &columns, &rows);
    assert_eq!(located.len(), 100_002);
    assert!(!located[10].located);
    assert!(!located[100_000].located);
    assert!(!located[100_001].located);
    assert!(located[99_999].located);
    assert_eq!(located[99_999].locator, vec![("id".into(), Some("99999".into()))]);
    let duplicate_names = super::locate_sheet(&schema, &["id".into(), "id".into()], &[vec![Some("1".into()), Some("2".into())]]);
    assert_eq!(duplicate_names[0].locator[0].1.as_deref(), Some("2"));
    let short = super::locate_sheet(&schema, &["id".into(), "id".into()], &[vec![Some("1".into())]]);
    assert_eq!(short[0].locator[0].1.as_deref(), Some("1"));
}
