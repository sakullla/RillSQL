//! 表级外键读取：补全的 ON 条件只有实际读到外键时才标成外键。
//!
//! 读取由会话所属引擎的适配器完成（与网格同一套按需读取）；键/文档引擎没有外键，空集不是失败。

use crate::catalog::Engine;
use crate::connections::CatalogSession;

/// 一个表级外键：来源列与目标列按顺序成对。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableKey {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
}

/// 读一个表的外键。失败只影响这张表的 ON 条件，不影响已读到的对象和列。
pub async fn read_table_keys(
    session: &CatalogSession,
    engine: Engine,
    database: &str,
    schema: &str,
    table: &str,
) -> Result<Vec<TableKey>, String> {
    if table.is_empty() || !engine.is_relational() {
        return Ok(Vec::new());
    }
    let keys = session.completion_foreign_keys(database, schema, table).await?;
    Ok(keys
        .into_iter()
        .map(|key| TableKey {
            name: key.name,
            columns: key.columns,
            ref_schema: key.ref_schema,
            ref_table: key.ref_table,
            ref_columns: key.ref_columns,
        })
        .collect())
}
