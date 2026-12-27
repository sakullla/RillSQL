//! 迁移执行器的测试：SQLite 真库跑全流程（不依赖 docker），纯函数做矩阵判定。

use super::*;
use crate::connections::Service;
use std::path::Path;

/// 建库文件并执行建表/造数语句。会话驱动不建文件，先按 dump 测试的方式把库落出来。
async fn create_sqlite(file: &Path, setup: &[&str]) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(file).create_if_missing(true))
        .await
        .unwrap();
    for sql in setup {
        sqlx::query(sqlx::AssertSqlSafe((*sql).to_owned())).execute(&pool).await.unwrap();
    }
    pool.close().await;
}

/// 一对源/目标会话：两个独立的 sqlite 文件，模拟两条连接（跨引擎场景共用同一执行器通路）。
async fn two_sessions(dir: &Path) -> (CatalogSession, CatalogSession) {
    let service = Service::new_for_test(dir.join("connections.sqlite"));
    service.open_sqlite_for_test("src", "旧库", &dir.join("src.sqlite")).await.expect("打开源会话");
    service.open_sqlite_for_test("dst", "新库", &dir.join("dst.sqlite")).await.expect("打开目标会话");
    let source = service.catalog_session("src").expect("源会话");
    let target = service.catalog_session("dst").expect("目标会话");
    (source, target)
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rillsql-migrate-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn ref_of(connection_id: &str, table: &str) -> MigrateTableRef {
    MigrateTableRef {
        connection_id: connection_id.to_owned(),
        engine: "sqlite".to_owned(),
        database: String::new(),
        schema: String::new(),
        table: table.to_owned(),
    }
}

fn request(id: &str, source: MigrateTableRef, target: MigrateTableRef, mapping: &[(&str, &str)]) -> MigrateRequest {
    MigrateRequest {
        id: id.to_owned(),
        source,
        target,
        mapping: mapping
            .iter()
            .map(|(source, target)| ColumnPair { source: (*source).to_owned(), target: (*target).to_owned() })
            .collect(),
        options: Some(MigrateOptions::default()),
    }
}

async fn text_cell(session: &CatalogSession, sql: &str) -> String {
    match fetch_cells(session, sql, 1).await.expect(sql).pop().and_then(|row| row.into_iter().next()) {
        Some(Cell::Text(text)) => text,
        _ => panic!("没有读到值：{sql}"),
    }
}

#[tokio::test]
async fn migration_validates_mappings_and_preserves_cancelled_progress() {
    {
        let dir = temp_dir("cancel");
        let mut inserts = Vec::new();
        for id in 1..=12 {
            inserts.push(format!("({id}, 'm{id}')"));
        }
        create_sqlite(
            &dir.join("src.sqlite"),
            &[
                "CREATE TABLE logs (id INTEGER PRIMARY KEY, message TEXT)",
                Box::leak(format!("INSERT INTO logs (id, message) VALUES {}", inserts.join(", ")).into_boxed_str()),
            ],
        )
        .await;
        create_sqlite(&dir.join("dst.sqlite"), &["CREATE TABLE logs (id INTEGER PRIMARY KEY, message TEXT)"]).await;
        let (source, target) = two_sessions(&dir).await;

        // 第一批提交后取消：在进度回调里触发，确定性地停在已提交的批次上。
        let cancel_at = Mutex::new(false);
        let outcome = {
            let cancel_at = &cancel_at;
            run_migrate(
                &source,
                &target,
                &MigrateRequest {
                    id: "m5".to_owned(),
                    source: ref_of("src", "logs"),
                    target: ref_of("dst", "logs"),
                    mapping: Vec::new(),
                    options: Some(MigrateOptions { batch_rows: 5 }),
                },
                &|payload| {
                    let mut armed = cancel_at.lock().unwrap();
                    if payload.inserted >= 5 && !*armed {
                        *armed = true;
                        request_cancel("m5");
                    }
                },
            )
            .await
        };
        assert_eq!(outcome.status, "cancelled", "{}", outcome.message);
        assert!(!outcome.success);
        assert_eq!(outcome.inserted, 5, "{}", outcome.message);
        assert_eq!(text_cell(&target, "SELECT COUNT(*) FROM logs").await, "5");
        drop(source);
        drop(target);
        let _ = std::fs::remove_dir_all(&dir);
    }
    {
        let dir = temp_dir("block");
        create_sqlite(&dir.join("src.sqlite"), &["CREATE TABLE a (id INTEGER PRIMARY KEY, name TEXT)"]).await;
        create_sqlite(
            &dir.join("dst.sqlite"),
            &["CREATE TABLE b (id INTEGER PRIMARY KEY, label TEXT)", "CREATE VIEW v_b AS SELECT * FROM b"],
        )
        .await;
        let (source, target) = two_sessions(&dir).await;

        let unknown_column =
            run_migrate(&source, &target, &request("m6", ref_of("src", "a"), ref_of("dst", "b"), &[("name", "missing")]), &|_| {}).await;
        assert_eq!(unknown_column.status, "blocked");
        assert!(unknown_column.message.contains("missing"), "{}", unknown_column.message);

        let duplicate_target = run_migrate(
            &source,
            &target,
            &request("m7", ref_of("src", "a"), ref_of("dst", "b"), &[("id", "id"), ("name", "ID")]),
            &|_| {},
        )
        .await;
        assert_eq!(duplicate_target.status, "blocked");
        assert!(duplicate_target.message.contains("两个源列"), "{}", duplicate_target.message);

        let no_target_table = run_migrate(&source, &target, &request("m8", ref_of("src", "a"), ref_of("dst", "nope"), &[]), &|_| {}).await;
        assert_eq!(no_target_table.status, "blocked");
        assert!(no_target_table.message.contains("读取目标表失败"), "{}", no_target_table.message);

        // 目标视图不能作为迁移目标。
        let view_target = run_migrate(&source, &target, &request("m9", ref_of("src", "a"), ref_of("dst", "v_b"), &[]), &|_| {}).await;
        assert_eq!(view_target.status, "blocked");
        assert!(view_target.message.contains("视图"), "{}", view_target.message);
        drop(source);
        drop(target);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
