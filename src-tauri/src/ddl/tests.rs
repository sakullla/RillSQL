use std::fs;
use std::path::PathBuf;

use super::commands;
use super::exec;
use super::model::{
Action, Column, ColumnDraft, DependentSql, Engine, ForeignKey, IncomingForeignKey, Index, IndexColumn, IndexColumnDraft, IndexDraft, IndexKind, Request, DefaultSpec, Snapshot, StepStatus,
};
use super::plan::plan;
use crate::connections::{CatalogSession, Service};

fn column(name: &str, type_name: &str, nullable: bool, primary: bool) -> Column {
    Column {
        name: name.to_owned(),
        type_name: type_name.to_owned(),
        nullable,
        default_sql: None,
        primary,
        auto: false,
        generated: false,
        default_constraint: None,
    }
}

fn draft_of(column: &Column) -> ColumnDraft {
    draft_for(Engine::Postgres, column)
}

/// 按引擎的类型规则读入默认值（各方言报回的默认值写法不同）。
fn draft_for(engine: Engine, column: &Column) -> ColumnDraft {
    ColumnDraft {
        original: Some(column.name.clone()),
        name: column.name.clone(),
        type_name: column.type_name.clone(),
        nullable: column.nullable,
        default: crate::ddl::sql::existing_default(engine, column.default_sql.as_deref()),
        comment: String::new(),
        primary: column.primary,
        auto: column.auto,
        dropped: false,
        ..ColumnDraft::default()
    }
}

fn notes(version: &str) -> Snapshot {
    let mut snapshot = Snapshot::bare(Engine::Sqlite, "main", "", "notes");
    snapshot.sqlite_version = version.to_owned();
    snapshot.columns = vec![column("id", "INTEGER", false, true), column("note", "TEXT", true, false)];
    snapshot.table_sql = "CREATE TABLE notes (id INTEGER PRIMARY KEY, note TEXT)".to_owned();
    snapshot.row_count = Some(1);
    snapshot.null_counts.insert("note".to_owned(), 0);
    snapshot
}

fn set_note_not_null(snapshot: &Snapshot) -> Vec<ColumnDraft> {
    snapshot
        .columns
        .iter()
        .map(|column| {
            let mut draft = draft_of(column);
            if column.name == "note" {
                draft.nullable = false;
            }
            draft
        })
        .collect()
}

fn request(action: Action) -> Request {
    Request { database: "main".to_owned(), schema: String::new(), engine: Engine::Sqlite, action }
}

#[test]
fn unsafe_rebuilds_and_view_replacements_are_blocked() {
    {
        let mut snapshot = notes("3.51.3");
        snapshot.triggers.push(DependentSql {
            name: "trg_note".to_owned(),
            sql: "CREATE TRIGGER trg_note AFTER UPDATE OF note ON notes BEGIN SELECT note; END".to_owned(),
        });
        let mut columns = set_note_not_null(&snapshot);
        columns.iter_mut().find(|column| column.name == "note").unwrap().type_name = "INTEGER".to_owned();
        let planned = plan(&snapshot, &Action::AlterColumns { table: "notes".to_owned(), columns });
        assert!(planned.steps.is_empty());
        assert!(!planned.rebuild);
        assert!(planned.blocked.iter().any(|item| item.contains("阻止")), "{:?}", planned.blocked);
    }
    {
        let original = "CREATE VIEW \"v_notes\" AS SELECT note FROM notes";
        let mut sqlite = view_of(Engine::Sqlite, original);
        let same = plan(&sqlite, &Action::ReplaceView { table: "v_notes".to_owned(), definition: original.to_owned() });
        assert!(same.steps.is_empty());
        assert!(same.blocked.iter().any(|item| item.contains("没有发送")));

        let changed = plan(
            &sqlite,
            &Action::ReplaceView {
                table: "v_notes".to_owned(),
                definition: "CREATE VIEW \"v_notes\" AS SELECT id FROM notes".to_owned(),
            },
        );
        assert!(changed.blocked.is_empty(), "{:?}", changed.blocked);
        assert_eq!(changed.steps.len(), 2);
        assert_eq!(changed.steps[0].sql, "DROP VIEW v_notes;");
        assert!(changed.steps[1].sql.contains("CREATE VIEW v_notes"));
        assert!(changed.steps.iter().all(|step| !step.sql.to_ascii_uppercase().contains("CASCADE")));
        assert!(changed.steps[0].sql.to_ascii_uppercase().contains("DROP"));
        assert!(changed.steps.iter().position(|step| step.sql.contains("DROP")).unwrap() < changed.steps.iter().position(|step| step.sql.contains("CREATE VIEW")).unwrap());

        let blank = plan(&sqlite, &Action::ReplaceView { table: "v_notes".to_owned(), definition: "-- only a comment".to_owned() });
        assert!(blank.steps.is_empty());
        assert!(blank.blocked.iter().any(|item| item.contains("空白和注释")));

        let placeholder = plan(&sqlite, &Action::ReplaceView { table: "v_notes".to_owned(), definition: "-- main.v_notes".to_owned() });
        assert!(placeholder.steps.is_empty());

        sqlite.views.push(DependentSql { name: "v_other".to_owned(), sql: "SELECT * FROM v_notes".to_owned() });
        let dependent = plan(
            &sqlite,
            &Action::ReplaceView { table: "v_notes".to_owned(), definition: "CREATE VIEW \"v_notes\" AS SELECT id FROM notes".to_owned() },
        );
        assert!(dependent.steps.is_empty());
        assert!(dependent.blocked.iter().any(|item| item.contains("依赖") && item.contains("不发送")));
        assert!(dependent.steps.iter().all(|step| !step.sql.to_ascii_uppercase().contains("DROP")));

        let mut materialized = view_of(Engine::Postgres, "CREATE MATERIALIZED VIEW \"public\".\"v_notes\" AS\nSELECT 1;");
        materialized.materialized = true;
        let kept = plan(
            &materialized,
            &Action::ReplaceView { table: "v_notes".to_owned(), definition: "CREATE OR REPLACE VIEW \"public\".\"v_notes\" AS SELECT 2".to_owned() },
        );
        assert!(kept.steps.is_empty());
        assert!(kept.blocked.iter().any(|item| item.contains("物化数据")));

        let postgres = view_of(Engine::Postgres, "CREATE OR REPLACE VIEW \"public\".\"v_notes\" AS\nSELECT 1;");
        let replaced = plan(
            &postgres,
            &Action::ReplaceView { table: "v_notes".to_owned(), definition: "SELECT id FROM notes".to_owned() },
        );
        assert!(replaced.blocked.is_empty(), "{:?}", replaced.blocked);
        assert_eq!(replaced.steps.len(), 1);
        assert!(replaced.steps[0].sql.starts_with("CREATE OR REPLACE VIEW"));
        assert!(!replaced.steps[0].sql.to_ascii_uppercase().contains("DROP"));

        let mysql = view_of(Engine::Mysql, "CREATE VIEW `v_notes` AS select `id` from `notes`");
        let mysql_plan = plan(
            &mysql,
            &Action::ReplaceView { table: "v_notes".to_owned(), definition: "CREATE VIEW `v_notes` AS select `note` from `notes`".to_owned() },
        );
        assert!(mysql_plan.blocked.is_empty(), "{:?}", mysql_plan.blocked);
        assert_eq!(mysql_plan.steps.len(), 1);
        assert!(mysql_plan.steps[0].sql.to_ascii_uppercase().contains("CREATE OR REPLACE"));
        assert!(mysql_plan.steps[0].sql.contains("app.v_notes"));
        assert!(!mysql_plan.steps[0].sql.contains("VIEW v_notes"));
        assert!(!mysql_plan.steps[0].sql.to_ascii_uppercase().contains("DROP"));

        let multi = plan(
            &postgres,
            &Action::ReplaceView { table: "v_notes".to_owned(), definition: "SELECT 1; DROP TABLE notes".to_owned() },
        );
        assert!(multi.steps.is_empty());
        assert!(multi.blocked.iter().any(|item| item.contains("多条语句")));

        let alter = plan(
            &postgres,
            &Action::AlterColumns { table: "v_notes".to_owned(), columns: postgres.columns.iter().map(draft_of).collect() },
        );
        assert!(alter.steps.is_empty());
        assert!(alter.blocked.iter().any(|item| item.contains("视图")));
    }
}

fn view_of(engine: Engine, sql: &str) -> Snapshot {
    let mut snapshot = match engine {
        Engine::Postgres => Snapshot::bare(Engine::Postgres, "app", "public", "v_notes"),
        Engine::Mysql => Snapshot::bare(Engine::Mysql, "app", "", "v_notes"),
        Engine::Mariadb => Snapshot::bare(Engine::Mariadb, "app", "", "v_notes"),
        Engine::Sqlite => Snapshot::bare(Engine::Sqlite, "main", "", "v_notes"),
        Engine::Sqlserver => Snapshot::bare(Engine::Sqlserver, "app", "dbo", "v_notes"),
        // Redis 没有结构编辑（capability 门控），测试不构造该引擎。
        Engine::Redis | Engine::Mongodb => unreachable!("专项引擎不参与结构编辑测试"),
    };
    snapshot.kind = "view".to_owned();
    snapshot.table_sql = sql.to_owned();
    snapshot.columns = vec![column("id", "int", true, false)];
    snapshot
}

async fn open_notes(setup: &[&str]) -> (PathBuf, Service, CatalogSession) {
    let dir = std::env::temp_dir().join(format!("rillsql-ddl-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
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
    let service = Service::new_for_test(dir.join("connections.sqlite"));
    service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
    // 结构业务走连接级用户事务的业务会话（ADR-1）：这里与生产路径一致，不用元数据会话。
    let session = service.query_session("notes").await.unwrap().expect("已打开会话").session;
    (dir, service, session)
}

async fn master_sql(session: &CatalogSession, name: &str) -> Option<String> {
    let CatalogSession::Sqlite { pool, .. } = session else { panic!("sqlite") };
    sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = ?1")
        .bind(name)
        .fetch_optional(pool)
        .await
        .unwrap()
}

async fn table_exists(session: &CatalogSession, name: &str) -> bool {
    let CatalogSession::Sqlite { pool, .. } = session else { panic!("sqlite") };
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap();
    count == 1
}

#[tokio::test]
async fn sqlite_file_applies_add_blocks_unsafe_and_drops_only_the_named_table() {
    let (dir, _service, session) = open_notes(&[
        "CREATE TABLE notes (id INTEGER PRIMARY KEY, note TEXT)",
        "INSERT INTO notes (id, note) VALUES (1, '甲')",
        "CREATE TRIGGER trg_note AFTER UPDATE OF note ON notes BEGIN SELECT 1; END",
        "CREATE TABLE child (id INTEGER PRIMARY KEY, note_id INTEGER REFERENCES notes(id))",
        "INSERT INTO child (id, note_id) VALUES (1, 1)",
    ])
    .await;

    let described = exec::preview(
        &session,
        &request(Action::AlterColumns {
            table: "notes".to_owned(),
            columns: vec![
                ColumnDraft {
                    original: Some("id".to_owned()),
                    name: "id".to_owned(),
                    type_name: "INTEGER".to_owned(),
                    nullable: false,
                    default: DefaultSpec::None,
                    comment: String::new(),
                    primary: true,
                    auto: false,
                    dropped: false,
                    ..ColumnDraft::default()
                },
                ColumnDraft {
                    original: Some("note".to_owned()),
                    name: "note".to_owned(),
                    type_name: "TEXT".to_owned(),
                    nullable: true,
                    default: DefaultSpec::None,
                    comment: String::new(),
                    primary: false,
                    auto: false,
                    dropped: false,
                    ..ColumnDraft::default()
                },
                ColumnDraft {
                    original: None,
                    name: "extra".to_owned(),
                    type_name: "TEXT".to_owned(),
                    nullable: true,
                    default: DefaultSpec::None,
                    comment: String::new(),
                    primary: false,
                    auto: false,
                    dropped: false,
                    ..ColumnDraft::default()
                },
            ],
        }),
    )
    .await
    .unwrap();
    assert!(described.blocked.is_empty(), "{:?}", described.blocked);
    assert!(!described.rebuild);
    let confirmed: Vec<String> = described.steps.iter().map(|step| step.sql.clone()).collect();
    let applied = exec::execute(
        &session,
        &request(Action::AlterColumns {
            table: "notes".to_owned(),
            columns: vec![
                ColumnDraft {
                    original: Some("id".to_owned()),
                    name: "id".to_owned(),
                    type_name: "INTEGER".to_owned(),
                    nullable: false,
                    default: DefaultSpec::None,
                    comment: String::new(),
                    primary: true,
                    auto: false,
                    dropped: false,
                    ..ColumnDraft::default()
                },
                ColumnDraft {
                    original: Some("note".to_owned()),
                    name: "note".to_owned(),
                    type_name: "TEXT".to_owned(),
                    nullable: true,
                    default: DefaultSpec::None,
                    comment: String::new(),
                    primary: false,
                    auto: false,
                    dropped: false,
                    ..ColumnDraft::default()
                },
                ColumnDraft {
                    original: None,
                    name: "extra".to_owned(),
                    type_name: "TEXT".to_owned(),
                    nullable: true,
                    default: DefaultSpec::None,
                    comment: String::new(),
                    primary: false,
                    auto: false,
                    dropped: false,
                    ..ColumnDraft::default()
                },
            ],
        }),
        &confirmed,
    )
    .await
    .unwrap();
    assert!(applied.steps.iter().all(|step| step.status == StepStatus::Ok), "{:?}", applied.steps);
    assert!(master_sql(&session, "notes").await.unwrap_or_default().to_ascii_lowercase().contains("extra"));

    let unsafe_change = exec::execute(
        &session,
        &request(Action::AlterColumns {
            table: "notes".to_owned(),
            columns: vec![
                ColumnDraft {
                    original: Some("id".to_owned()),
                    name: "id".to_owned(),
                    type_name: "INTEGER".to_owned(),
                    nullable: false,
                    default: DefaultSpec::None,
                    comment: String::new(),
                    primary: true,
                    auto: false,
                    dropped: false,
                    ..ColumnDraft::default()
                },
                ColumnDraft {
                    original: Some("note".to_owned()),
                    name: "note".to_owned(),
                    type_name: "INTEGER".to_owned(),
                    nullable: true,
                    default: DefaultSpec::None,
                    comment: String::new(),
                    primary: false,
                    auto: false,
                    dropped: false,
                    ..ColumnDraft::default()
                },
                ColumnDraft {
                    original: Some("extra".to_owned()),
                    name: "extra".to_owned(),
                    type_name: "TEXT".to_owned(),
                    nullable: true,
                    default: DefaultSpec::None,
                    comment: String::new(),
                    primary: false,
                    auto: false,
                    dropped: false,
                    ..ColumnDraft::default()
                },
            ],
        }),
        &["ALTER TABLE notes RENAME TO old_notes;".to_owned()],
    )
    .await
    .unwrap();
    assert!(!unsafe_change.blocked.is_empty() || unsafe_change.steps.is_empty(), "{:?}", unsafe_change.blocked);
    let kept = master_sql(&session, "notes").await.unwrap_or_default();
    assert!(kept.to_ascii_lowercase().contains("note"));
    assert!(!kept.to_ascii_lowercase().contains("rename to"));

    let drop_plan = exec::preview(&session, &request(Action::DropTable { table: "notes".to_owned() })).await.unwrap();
    assert_eq!(drop_plan.steps.len(), 1);
    assert_eq!(drop_plan.steps[0].sql, "DROP TABLE notes;");
    assert!(!drop_plan.steps[0].sql.contains("child"));
    let confirmed = vec![drop_plan.steps[0].sql.clone()];
    let dropped = exec::execute(&session, &request(Action::DropTable { table: "notes".to_owned() }), &confirmed).await.unwrap();
    assert!(table_exists(&session, "child").await, "子表必须留下");
    if dropped.steps.first().is_some_and(|step| step.status == StepStatus::Ok) {
        assert!(!table_exists(&session, "notes").await);
    } else {
        assert!(table_exists(&session, "notes").await, "{:?}", dropped.steps);
    }
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn sqlite_rebuild_restores_foreign_key_enforcement() {
    {
        let mut snapshot = notes("3.51.3");
        snapshot.recorded_foreign_keys = Some(false);
        snapshot.live_foreign_keys = Some(true);
        snapshot.foreign_keys.push(ForeignKey {
            name: "fk_note".to_owned(),
            columns: vec!["note".to_owned()],
            ref_schema: String::new(),
            ref_table: "parent".to_owned(),
            ref_columns: vec!["id".to_owned()],
            on_delete: "NO ACTION".to_owned(),
            on_update: "NO ACTION".to_owned(),
        });
        let planned = plan(&snapshot, &Action::DropForeignKey { table: "notes".to_owned(), name: "fk_note".to_owned() });
        assert!(planned.blocked.is_empty(), "{:?}", planned.blocked);
        assert!(planned.rebuild);
        assert_eq!(planned.steps.last().map(|step| step.sql.as_str()), Some("PRAGMA foreign_keys = ON;"));
        assert!(planned.steps.iter().any(|step| step.sql == "PRAGMA foreign_keys = OFF;"));
        assert!(planned.risks.iter().any(|risk| risk.text.contains("当前连接 foreign_keys = ON")));
        assert!(planned.risks.iter().all(|risk| !risk.text.contains("恢复为 OFF")));
    }
    {
        let (dir, service, session) = open_notes(&[
            "PRAGMA foreign_keys = OFF",
            "CREATE TABLE parent (id INTEGER PRIMARY KEY)",
            "CREATE TABLE notes (id INTEGER PRIMARY KEY, note TEXT, parent_id INTEGER REFERENCES parent(id))",
            "INSERT INTO notes (id, note, parent_id) VALUES (1, '甲', 99)",
        ])
        .await;
        let CatalogSession::Sqlite { pool, .. } = &session else { panic!("sqlite") };
        sqlx::query("PRAGMA foreign_keys = OFF").execute(pool).await.unwrap();
        assert!(service.set_catalog_foreign_keys("notes", Some(false)));
        let session = business_session(&service).await;
        assert_eq!(recorded_foreign_keys(&session), Some(false));
        let CatalogSession::Sqlite { pool, .. } = &session else { panic!("sqlite") };
        let live_off: i64 = sqlx::query_scalar("PRAGMA foreign_keys").fetch_one(pool).await.unwrap();
        assert_eq!(live_off, 0);
        let enable = Action::SetForeignKeys { enabled: true };
        let preview = exec::preview(&session, &request(enable.clone())).await.unwrap();
        assert_eq!(preview.steps.len(), 1);
        assert_eq!(preview.steps[0].sql, "PRAGMA foreign_keys = ON;");
        let confirmed: Vec<String> = preview.steps.iter().map(|step| step.sql.clone()).collect();
        let turned_on = commands::execute_on(&service, "notes", &session, &request(enable), &confirmed, crate::transaction::TransactionState::Idle).await.unwrap();
        assert!(turned_on.steps.iter().all(|step| step.status == StepStatus::Ok), "{:?}", turned_on.steps);
        let enabled = business_session(&service).await;
        assert_eq!(recorded_foreign_keys(&enabled), Some(true));

        assert!(service.set_catalog_foreign_keys("notes", Some(false)));
        let stale = business_session(&service).await;
        assert_eq!(recorded_foreign_keys(&stale), Some(false));
        let CatalogSession::Sqlite { pool, .. } = &stale else { panic!("sqlite") };
        let live_before: i64 = sqlx::query_scalar("PRAGMA foreign_keys").fetch_one(pool).await.unwrap();
        assert_eq!(live_before, 1);

        let action = Action::AlterColumns {
            table: "notes".to_owned(),
            columns: vec![kept_column("id", "INTEGER", true), kept_column("note", "INTEGER", false), kept_column("parent_id", "INTEGER", false)],
        };
        let planned = exec::preview(&stale, &request(action.clone())).await.unwrap();
        assert!(planned.rebuild, "{:?}", planned.blocked);
        assert_eq!(planned.steps.last().map(|step| step.sql.as_str()), Some("PRAGMA foreign_keys = ON;"));
        assert!(planned.steps.iter().any(|step| step.sql == "PRAGMA foreign_keys = OFF;"));
        let confirmed: Vec<String> = planned.steps.iter().map(|step| step.sql.clone()).collect();
        let receipt = exec::execute(&stale, &request(action), &confirmed).await.unwrap();
        assert!(receipt.steps.iter().any(|step| step.status == StepStatus::Failed), "{:?}", receipt.steps);
        let restored = receipt.steps.iter().rev().find(|step| step.sql == "PRAGMA foreign_keys = ON;").expect("恢复 live");
        assert_eq!(restored.status, StepStatus::Ok);
        let live_after: i64 = sqlx::query_scalar("PRAGMA foreign_keys").fetch_one(pool).await.unwrap();
        assert_eq!(live_after, 1);
        let sql = master_sql(&stale, "notes").await.unwrap_or_default();
        assert!(sql.to_ascii_lowercase().contains("note text"), "{sql}");
        assert_eq!(recorded_foreign_keys(&business_session(&service).await), Some(false));
        let _ = fs::remove_dir_all(dir);
    }
}

fn kept_column(name: &str, type_name: &str, primary: bool) -> ColumnDraft {
    ColumnDraft {
        original: Some(name.to_owned()),
        name: name.to_owned(),
        type_name: type_name.to_owned(),
        nullable: !primary,
        default: DefaultSpec::None,
        comment: String::new(),
        primary,
        auto: false,
        dropped: false,
        ..ColumnDraft::default()
    }
}

fn recorded_foreign_keys(session: &CatalogSession) -> Option<bool> {
    match session {
        CatalogSession::Sqlite { foreign_keys, .. } => *foreign_keys,
        _ => None,
    }
}

async fn business_session(service: &Service) -> CatalogSession {
    service.query_session("notes").await.unwrap().expect("会话仍在").session
}


fn table_of_engine(engine: Engine) -> Snapshot {
    let (database, schema) = match engine {
        Engine::Sqlite => ("main", ""),
        Engine::Mysql | Engine::Mariadb => ("app", ""),
        Engine::Postgres => ("app", "public"),
        _ => ("app", "dbo"),
    };
    let mut snapshot = Snapshot::bare(engine, database, schema, "orders");
    snapshot.columns = vec![column("id", "int", false, true), column("note", "varchar(20)", true, false)];
    snapshot.row_count = Some(3);
    snapshot
}

fn view_snapshot(engine: Engine) -> Snapshot {
    let mut snapshot = table_of_engine(engine);
    snapshot.name = "v_orders".to_owned();
    snapshot.kind = "view".to_owned();
    snapshot
}

fn has_danger(planned: &super::model::Plan) -> bool {
    planned.risks.iter().any(|risk| risk.level == "danger")
}

#[test]
fn destructive_object_plans_quote_targets_and_warn() {
    {
        let truncate = Action::TruncateTable { table: "orders".to_owned() };
        let expected_truncate = [
            (Engine::Sqlite, "DELETE FROM orders;"),
            (Engine::Mysql, "TRUNCATE TABLE app.orders;"),
            (Engine::Mariadb, "TRUNCATE TABLE app.orders;"),
            (Engine::Postgres, "TRUNCATE TABLE public.orders;"),
            (Engine::Sqlserver, "TRUNCATE TABLE dbo.orders;"),
        ];
        for (engine, sql) in expected_truncate {
            let planned = plan(&table_of_engine(engine), &truncate);
            assert!(planned.blocked.is_empty(), "{engine:?} {:?}", planned.blocked);
            assert_eq!(planned.steps.len(), 1, "{engine:?}");
            assert_eq!(planned.steps[0].sql, sql, "{engine:?}");
            assert!(has_danger(&planned), "{engine:?}");
            assert!(!planned.steps[0].sql.to_ascii_uppercase().contains("CASCADE"));
        }

        let rename = Action::RenameTable { table: "orders".to_owned(), new_name: "orders_old".to_owned() };
        let expected_rename = [
            (Engine::Sqlite, "ALTER TABLE orders RENAME TO orders_old;"),
            (Engine::Postgres, "ALTER TABLE public.orders RENAME TO orders_old;"),
            (Engine::Mysql, "RENAME TABLE app.orders TO app.orders_old;"),
            (Engine::Mariadb, "RENAME TABLE app.orders TO app.orders_old;"),
            (Engine::Sqlserver, "EXEC sp_rename N'dbo.orders', N'orders_old';"),
        ];
        for (engine, sql) in expected_rename {
            let mut snapshot = table_of_engine(engine);
            snapshot.name_taken = Some(false);
            let planned = plan(&snapshot, &rename);
            assert!(planned.blocked.is_empty(), "{engine:?} {:?}", planned.blocked);
            assert_eq!(planned.steps.len(), 1, "{engine:?}");
            assert_eq!(planned.steps[0].sql, sql, "{engine:?}");
            assert!(has_danger(&planned), "{engine:?}");
        }

        let drop_view = Action::DropView { view: "v_orders".to_owned() };
        let expected_drop = [
            (Engine::Sqlite, "DROP VIEW v_orders;"),
            (Engine::Postgres, "DROP VIEW public.v_orders;"),
            (Engine::Mysql, "DROP VIEW app.v_orders;"),
            (Engine::Mariadb, "DROP VIEW app.v_orders;"),
            (Engine::Sqlserver, "DROP VIEW dbo.v_orders;"),
        ];
        for (engine, sql) in expected_drop {
            let planned = plan(&view_snapshot(engine), &drop_view);
            assert!(planned.blocked.is_empty(), "{engine:?} {:?}", planned.blocked);
            assert_eq!(planned.steps.len(), 1, "{engine:?}");
            assert_eq!(planned.steps[0].sql, sql, "{engine:?}");
            assert!(has_danger(&planned), "{engine:?}");
        }
        let mut materialized = view_snapshot(Engine::Postgres);
        materialized.materialized = true;
        let planned = plan(&materialized, &drop_view);
        assert_eq!(planned.steps[0].sql, "DROP MATERIALIZED VIEW public.v_orders;");
    }
    {
        let mut snapshot = table_of_engine(Engine::Sqlserver);
        snapshot.name_taken = Some(false);
        let planned = plan(&snapshot, &Action::RenameTable { table: "orders".to_owned(), new_name: "o'rders]".to_owned() });
        assert!(planned.blocked.is_empty(), "{:?}", planned.blocked);
        assert_eq!(planned.steps[0].sql, "EXEC sp_rename N'dbo.orders', N'o''rders]';");
    }
    {
        for engine in [Engine::Postgres, Engine::Sqlserver] {
            let mut snapshot = table_of_engine(engine);
            let quiet = plan(&snapshot, &Action::TruncateTable { table: "orders".to_owned() });
            assert!(quiet.risks.iter().all(|risk| risk.level != "warn"), "{engine:?} {:?}", quiet.risks);
            snapshot.incoming.push(IncomingForeignKey {
                name: "fk_items_order".to_owned(),
                table: "items".to_owned(),
                schema: snapshot.schema.clone(),
                columns: vec!["order_id".to_owned()],
                ref_columns: vec!["id".to_owned()],
            });
            let planned = plan(&snapshot, &Action::TruncateTable { table: "orders".to_owned() });
            assert!(planned.blocked.is_empty(), "{:?}", planned.blocked);
            let warn = planned.risks.iter().find(|risk| risk.level == "warn").expect("incoming FK warn");
            assert!(warn.text.contains("items.fk_items_order"), "{}", warn.text);
            assert!(warn.text.contains("拒绝"), "{}", warn.text);
            assert!(!planned.steps[0].sql.to_ascii_uppercase().contains("CASCADE"));
        }
    }
}

async fn notes_rows(session: &CatalogSession) -> i64 {
    let CatalogSession::Sqlite { pool, .. } = session else { panic!("sqlite") };
    sqlx::query_scalar("SELECT COUNT(*) FROM notes").fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn object_actions_refuse_sql_that_differs_from_the_preview() {
    let (dir, _service, session) = open_notes(&[
        "CREATE TABLE notes (id INTEGER PRIMARY KEY, note TEXT)",
        "INSERT INTO notes (id, note) VALUES (1, 'a'), (2, 'b')",
        "CREATE TABLE tags (id INTEGER PRIMARY KEY)",
        "CREATE VIEW v_notes AS SELECT id FROM notes",
    ])
    .await;
    let actions = [
        (Action::DropView { view: "v_notes".to_owned() }, "DROP VIEW v_notes;"),
        (Action::TruncateTable { table: "notes".to_owned() }, "DELETE FROM notes;"),
        (Action::RenameTable { table: "notes".to_owned(), new_name: "notes_old".to_owned() }, "ALTER TABLE notes RENAME TO notes_old;"),
    ];
    for (action, sql) in &actions {
        let previewed = exec::preview(&session, &request(action.clone())).await.unwrap();
        assert!(previewed.blocked.is_empty(), "{action:?} {:?}", previewed.blocked);
        assert_eq!(previewed.steps.len(), 1);
        assert_eq!(previewed.steps[0].sql, *sql);
        // 预览本身不写入。
        assert_eq!(notes_rows(&session).await, 2);
        let tampered = exec::execute(&session, &request(action.clone()), &[format!("{sql} -- changed")]).await;
        let message = tampered.expect_err("SQL changed since preview");
        assert!(message.contains("预览已过期"), "{message}");
        assert!(exec::execute(&session, &request(action.clone()), &[]).await.is_err(), "{action:?}");
    }
    assert!(master_sql(&session, "v_notes").await.is_some());
    assert!(table_exists(&session, "notes").await);
    assert_eq!(notes_rows(&session).await, 2);

    // 名字已被占用（SQLite 不分大小写）：真实读取后阻断，不生成语句。
    let taken = exec::preview(&session, &request(Action::RenameTable { table: "notes".to_owned(), new_name: "TAGS".to_owned() })).await.unwrap();
    assert!(taken.steps.is_empty());
    assert!(taken.blocked.iter().any(|reason| reason.contains("占用")), "{:?}", taken.blocked);

    for (action, sql) in &actions {
        let receipt = exec::execute(&session, &request(action.clone()), &[(*sql).to_owned()]).await.unwrap();
        assert!(receipt.blocked.is_empty(), "{:?}", receipt.blocked);
        assert!(receipt.steps.iter().all(|step| step.status == StepStatus::Ok), "{:?}", receipt.steps);
        if matches!(action, Action::TruncateTable { .. }) {
            assert_eq!(notes_rows(&session).await, 0);
        }
    }
    assert!(master_sql(&session, "v_notes").await.is_none());
    assert!(!table_exists(&session, "notes").await);
    assert!(table_exists(&session, "notes_old").await);
    let _ = fs::remove_dir_all(dir);
}

// ---- 索引类型、前缀、注释与修改索引（R11） ----

fn mysql_orders(engine: Engine) -> Snapshot {
    let mut snapshot = Snapshot::bare(engine, "app", "", "orders");
    snapshot.columns = vec![
        column("id", "int", false, true),
        column("title", "varchar(200)", true, false),
        column("body", "text", true, false),
        column("created_at", "datetime", true, false),
        column("geo", "point", false, false),
    ];
    snapshot.indexes = vec![
        Index {
            name: "PRIMARY".to_owned(),
            unique: true,
            columns: vec![IndexColumn { name: "id".to_owned(), descending: false, prefix: None }],
            protected: true,
            reason: "由主键约束维护".to_owned(),
            kind: IndexKind::Primary,
            method: Some("BTREE".to_owned()),
            visible: Some(true),
            ..Default::default()
        },
        Index {
            name: "idx_title".to_owned(),
            columns: vec![IndexColumn { name: "title".to_owned(), descending: false, prefix: Some(20) }],
            kind: IndexKind::Normal,
            method: Some("BTREE".to_owned()),
            comment: Some("old".to_owned()),
            visible: Some(true),
            ..Default::default()
        },
    ];
    snapshot
}

fn key(name: &str, descending: bool, prefix: Option<u32>) -> IndexColumnDraft {
    IndexColumnDraft { name: name.to_owned(), descending, prefix }
}

fn draft(name: &str, kind: IndexKind, columns: Vec<IndexColumnDraft>, comment: &str) -> IndexDraft {
    IndexDraft { name: name.to_owned(), kind, columns, comment: comment.to_owned() }
}

fn alter(snapshot: &Snapshot, old: &str, new: IndexDraft) -> super::model::Plan {
    plan(snapshot, &Action::AlterIndex { table: snapshot.name.clone(), old: old.to_owned(), new })
}

#[test]
fn index_rebuild_refuses_metadata_loss() {
    {
        use crate::adapters::postgres::ddl_read::postgres_index_losses;
        let none: Vec<String> = Vec::new();
        assert_eq!(postgres_index_losses("btree", "CREATE INDEX idx_note ON public.notes USING btree (note)"), none);
        assert_eq!(postgres_index_losses("btree", r#"CREATE UNIQUE INDEX "Odd USING (" ON public."My T" USING btree ("a, b" DESC, id)"#), none);
        assert_eq!(postgres_index_losses("btree", "CREATE INDEX p ON public.t USING btree (a) WHERE (a > 0)"), none, "部分索引另有标记");
        assert_eq!(postgres_index_losses("gin", "CREATE INDEX g ON public.t USING gin (tags)"), vec!["USING gin"]);
        assert_eq!(
            postgres_index_losses("btree", r#"CREATE INDEX i ON public.t USING btree (a COLLATE "C", b text_pattern_ops, c DESC NULLS LAST, d NULLS FIRST) INCLUDE (e) WITH (fillfactor='70') TABLESPACE fast"#),
            vec!["COLLATE", "OPERATOR CLASS", "NULLS LAST", "NULLS FIRST", "INCLUDE", "WITH", "TABLESPACE"]
        );
        assert_eq!(postgres_index_losses("btree", "CREATE UNIQUE INDEX u ON public.t USING btree (a) NULLS NOT DISTINCT"), vec!["NULLS NOT DISTINCT"]);
        assert_eq!(postgres_index_losses("btree", "CREATE INDEX o ON ONLY public.t USING btree (a)"), vec!["ON ONLY"]);
        assert_eq!(postgres_index_losses("btree", r#"CREATE INDEX c ON public.t USING btree (a COLLATE pg_catalog."default" DESC)"#), vec!["COLLATE"]);
        assert_eq!(postgres_index_losses("btree", ""), vec!["pg_get_indexdef"]);
    }
    {
        let mut postgres = Snapshot::bare(Engine::Postgres, "app", "public", "notes");
        postgres.columns = vec![column("id", "integer", false, true), column("tags", "text[]", true, false)];
        postgres.indexes = vec![Index {
            name: "g".to_owned(),
            columns: vec![IndexColumn { name: "tags".to_owned(), ..Default::default() }],
            method: Some("gin".to_owned()),
            sql: Some("CREATE INDEX g ON public.notes USING gin (tags)".to_owned()),
            rebuild_loses: vec!["USING gin".to_owned()],
            ..Default::default()
        }];
        let planned = alter(&postgres, "g", draft("g2", IndexKind::Normal, vec![key("tags", false, None)], ""));
        assert!(planned.steps.is_empty(), "{:?}", planned.steps);
        let reason = planned.blocked.iter().find(|item| item.contains("USING gin")).expect("说明会丢失的属性");
        let english = super::english::english(reason);
        assert!(!super::english::has_cjk(&english) && english.contains("USING gin"), "{english}");

        let mut sqlserver = Snapshot::bare(Engine::Sqlserver, "app", "dbo", "orders");
        sqlserver.columns = vec![column("id", "int", false, true), column("created_at", "datetime2", true, false)];
        sqlserver.indexes = vec![Index {
            name: "CIX_created".to_owned(),
            columns: vec![IndexColumn { name: "created_at".to_owned(), ..Default::default() }],
            rebuild_loses: vec!["CLUSTERED".to_owned(), "INCLUDE".to_owned()],
            ..Default::default()
        }];
        let planned = alter(&sqlserver, "CIX_created", draft("CIX_created", IndexKind::Normal, vec![key("created_at", true, None)], ""));
        assert!(planned.steps.is_empty());
        assert!(planned.blocked.iter().any(|item| item.contains("CLUSTERED、INCLUDE")), "{:?}", planned.blocked);
        assert!(super::english::english(&planned.blocked[0]).contains("CLUSTERED, INCLUDE"));

        // MySQL 家族在同一条 ALTER TABLE 里改，不受这条限制。
        let mut mysql = mysql_orders(Engine::Mysql);
        mysql.indexes[1].rebuild_loses = vec!["anything".to_owned()];
        let planned = alter(&mysql, "idx_title", draft("idx_title", IndexKind::Normal, vec![key("title", false, None)], ""));
        assert_eq!(planned.steps.len(), 1, "{:?}", planned.blocked);
    }
}

// ---- 主键与联合主键（R13） ----

fn pk_index(name: &str, columns: &[&str]) -> Index {
    Index {
        name: name.to_owned(),
        unique: true,
        columns: columns.iter().map(|column| IndexColumn { name: (*column).to_owned(), descending: false, prefix: None }).collect(),
        protected: true,
        reason: "由主键约束维护".to_owned(),
        kind: IndexKind::Primary,
        ..Default::default()
    }
}

/// 通用夹具 order_lines：单列主键 id 起步，另有 order_id、line_no 两列。
fn order_lines(engine: Engine) -> Snapshot {
    let (database, schema) = match engine {
        Engine::Postgres => ("shop", "public"),
        Engine::Sqlite => ("main", ""),
        _ => ("shop", ""),
    };
    let mut snapshot = Snapshot::bare(engine, database, schema, "order_lines");
    snapshot.columns = vec![column("id", "int", false, true), column("order_id", "int", false, false), column("line_no", "int", false, false)];
    let pk_name = match engine {
        Engine::Postgres => "order_lines_pkey",
        Engine::Sqlite => "sqlite_autoindex_order_lines_1",
        _ => "PRIMARY",
    };
    snapshot.indexes = vec![pk_index(pk_name, &["id"])];
    snapshot.table_sql = "CREATE TABLE order_lines (id int NOT NULL, order_id int NOT NULL, line_no int NOT NULL, PRIMARY KEY (id))".to_owned();
    snapshot.row_count = Some(3);
    snapshot
}

fn drafts_of_snapshot(snapshot: &Snapshot) -> Vec<ColumnDraft> {
    super::plan::identity_drafts(snapshot)
}

fn set_pk(drafts: &mut [ColumnDraft], order: &[&str]) {
    for draft in drafts.iter_mut() {
        let position = order.iter().position(|name| *name == draft.name);
        draft.primary = position.is_some();
        draft.pk_order = position.map(|value| value as u16);
        if draft.primary {
            draft.nullable = false;
        }
    }
}

#[test]
fn primary_key_changes_use_dialect_safe_plans() {
    {
        for engine in [Engine::Mysql, Engine::Mariadb] {
            let snapshot = order_lines(engine);
            let mut drafts = drafts_of_snapshot(&snapshot);
            set_pk(&mut drafts, &["order_id", "line_no"]);
            let planned = plan(&snapshot, &Action::AlterColumns { table: "order_lines".to_owned(), columns: drafts });
            assert!(planned.blocked.is_empty(), "{engine:?} {:?}", planned.blocked);
            assert_eq!(planned.steps.len(), 1);
            assert_eq!(planned.steps[0].sql, "ALTER TABLE shop.order_lines DROP PRIMARY KEY, ADD PRIMARY KEY (order_id, line_no);");
            // 改主键要走危险确认，并说明会重写整张表。
            assert!(planned.risks.iter().any(|risk| risk.level == "danger" && risk.text.contains("重写整张表")), "{:?}", planned.risks);
        }
    }
    {
        let snapshot = order_lines(Engine::Postgres);
        let mut drafts = drafts_of_snapshot(&snapshot);
        set_pk(&mut drafts, &["order_id", "line_no"]);
        let planned = plan(&snapshot, &Action::AlterColumns { table: "order_lines".to_owned(), columns: drafts });
        assert!(planned.blocked.is_empty(), "{:?}", planned.blocked);
        let sql: Vec<&str> = planned.steps.iter().map(|step| step.sql.as_str()).collect();
        assert_eq!(
            sql,
            vec![
                "ALTER TABLE public.order_lines DROP CONSTRAINT order_lines_pkey;",
                "ALTER TABLE public.order_lines ADD CONSTRAINT order_lines_pkey PRIMARY KEY (order_id, line_no);",
            ]
        );
        assert!(planned.risks.iter().any(|risk| risk.level == "danger"));
        assert!(planned.risks.iter().any(|risk| risk.text.contains("不是原子操作")));
    }
    {
        let mut snapshot = order_lines(Engine::Sqlite);
        snapshot.sqlite_version = "3.45.0".to_owned();
        let mut drafts = drafts_of_snapshot(&snapshot);
        set_pk(&mut drafts, &["line_no", "order_id"]);
        let planned = plan(&snapshot, &Action::AlterColumns { table: "order_lines".to_owned(), columns: drafts });
        assert!(planned.blocked.is_empty(), "{:?}", planned.blocked);
        assert!(planned.rebuild);
        assert!(planned.steps.iter().any(|step| step.sql.contains("CREATE TABLE _rill_new_order_lines") && step.sql.contains("PRIMARY KEY (line_no, order_id)")), "{:?}", planned.steps);
        assert!(planned.risks.iter().any(|risk| risk.level == "danger" && risk.text.contains("重建整张表")), "{:?}", planned.risks);
        // 读不到建表原文时给出预检提示，不生成语句。
        let mut unread = order_lines(Engine::Sqlite);
        unread.table_sql.clear();
        let mut drafts = drafts_of_snapshot(&unread);
        set_pk(&mut drafts, &["line_no", "order_id"]);
        let blocked = plan(&unread, &Action::AlterColumns { table: "order_lines".to_owned(), columns: drafts });
        assert!(!blocked.blocked.is_empty() && blocked.steps.is_empty());
    }
    {
        let mut snapshot = order_lines(Engine::Sqlite);
        snapshot.columns[0].auto = true;
        snapshot.autoincrement = true;
        let mut drafts = drafts_of_snapshot(&snapshot);
        set_pk(&mut drafts, &["id", "line_no"]);
        let planned = plan(&snapshot, &Action::AlterColumns { table: "order_lines".to_owned(), columns: drafts });
        assert!(planned.blocked.iter().any(|item| item.contains("主键只能有这一列")), "{:?}", planned.blocked);
    }
}
