use std::path::Path;

use super::model::{
schema_status,
    SchemaNode, SchemaStatus,
};
use super::{read_sqlite_file, read_sqlite_pool};
#[tokio::test]
async fn sqlite_file_pages_objects_reports_foreign_keys_and_does_not_pretend_a_missing_file_is_empty(
) {
    let path =
        std::env::temp_dir().join(format!("rillsql-catalog-{}.sqlite", uuid::Uuid::new_v4()));
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .foreign_keys(false);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE customers (id INTEGER PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE VIEW v_notes AS SELECT 1 AS id")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE INDEX idx_customers_id ON customers(id)")
        .execute(&pool)
        .await
        .unwrap();
    for index in 0..103 {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TABLE audit_{index:04} (id INTEGER)"
        )))
        .execute(&pool)
        .await
        .unwrap();
    }
    let first = read_sqlite_pool(&pool, 0, 100).await.unwrap();
    assert_eq!(first.total, 105);
    assert_eq!(first.objects.len(), 100);
    assert!(!first.foreign_keys);
    assert!(first
        .objects
        .iter()
        .all(|item| item.kind != super::model::ObjectKind::View || item.name == "v_notes"));
    assert!(first
        .objects
        .iter()
        .all(|item| item.name != "idx_customers_id"));
    let second = read_sqlite_pool(&pool, 100, 100).await.unwrap();
    assert_eq!(second.objects.len(), 5);
    assert!(second
        .objects
        .iter()
        .any(|item| item.name == "v_notes" && item.kind == super::model::ObjectKind::View));
    pool.close().await;
    let enabled_options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(false)
        .foreign_keys(true);
    let enabled_pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(enabled_options)
        .await
        .unwrap();
    let enabled = read_sqlite_pool(&enabled_pool, 0, 1).await.unwrap();
    assert!(enabled.foreign_keys);
    drop(enabled_pool);
    let _ = std::fs::remove_file(&path);

    let missing = read_sqlite_file(
        Path::new("C:/no/such/rillsql-catalog-missing.sqlite"),
        0,
        100,
    )
    .await;
    let message = missing.expect_err("缺少文件时必须失败");
    let failed = SchemaNode::failed("", message);
    assert!(matches!(
        schema_status(&failed),
        SchemaStatus::Failed { .. }
    ));
    assert!(failed.objects.is_empty());
}
