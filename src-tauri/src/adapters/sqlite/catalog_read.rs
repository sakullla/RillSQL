//! SQLite 在已打开会话上的目录读取：库清单（main 与附加库）、对象分页、搜索与只读定义。

use sqlx::Row as _;

use crate::catalog::model::{kind_name, parse_kind, DatabaseNode, KindReport, ObjectKind, ObjectRow, SchemaNode};
use crate::catalog::read::{
    definition_failure, empty_page, read_failure, requested_limit, CatalogSearch, ConnectionBody, ObjectPageBody, ObjectWindow, SEARCH_PER_CONNECTION,
    SEARCH_PER_DATABASE,
};
use crate::catalog::search::{
    decode_hit_row, CatalogHit, EngineSearchResult, SearchFailure, SearchFailureKind, TruncatedScope, UnsearchedScope,
};

use super::catalog::{listed_kinds, quote_sqlite, sqlite_kind_count_sql, sqlite_kind_page_sql, sqlite_object_page_sql};

/// SQLite 的库清单来自 PRAGMA database_list：main 之后是每个 ATTACH 上来的库。
/// temp 不是用户库，不进树。
pub(super) async fn sqlite_database_names(pool: &sqlx::SqlitePool) -> Result<Vec<DatabaseNode>, String> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as("PRAGMA database_list").fetch_all(pool).await.map_err(read_failure)?;
    let databases: Vec<DatabaseNode> = rows
        .into_iter()
        .filter(|(_, name, _)| name != "temp")
        .map(|(_, name, _)| DatabaseNode {
            name,
            error: None,
            schemas: vec![SchemaNode::empty("")],
        })
        .collect();
    if databases.is_empty() {
        return Err(read_failure("没有读到 SQLite 数据库"));
    }
    Ok(databases)
}

pub(super) async fn read_sqlite(pool: &sqlx::SqlitePool, foreign_keys: Option<bool>, page: usize, windows: &[ObjectWindow]) -> ConnectionBody {
    let names = match sqlite_database_names(pool).await {
        Ok(names) => names,
        Err(message) => {
            return ConnectionBody {
                error: Some(message),
                foreign_keys,
                databases: Vec::new(),
            };
        }
    };
    let mut databases = Vec::new();
    for node in names {
        let limit = requested_limit(&node.name, "", windows, page);
        // 单个附加库读失败只让这个库带原因，其它库照常显示。
        databases.push(match read_sqlite_objects(pool, &node.name, 0, limit).await {
            Ok(schema) => DatabaseNode {
                name: node.name,
                error: None,
                schemas: vec![schema],
            },
            Err(message) => DatabaseNode {
                name: node.name,
                error: Some(message),
                schemas: vec![SchemaNode::empty("")],
            },
        });
    }
    ConnectionBody {
        error: None,
        foreign_keys,
        databases,
    }
}

/// 空库名按 main 处理：调用方不带库名时读的就是这条连接自己的库。
fn sqlite_database_or_main(database: &str) -> &str {
    if database.is_empty() {
        "main"
    } else {
        database
    }
}

fn object_from(name: String, kind: String, signature: String, relation: String) -> ObjectRow {
    ObjectRow {
        kind: parse_kind(&kind),
        name,
        estimated_rows: None,
        stale: false,
        signature,
        relation,
        materialized: false,
    }
}

/// 只读一种对象的一页：sqlite_master 按库分开，只读这一类的一页就够了。
pub(super) async fn read_kind_page(pool: &sqlx::SqlitePool, database: &str, kind: ObjectKind, offset: usize, limit: usize) -> ObjectPageBody {
    let database = sqlite_database_or_main(database);
    // 数量仍来自按种类的计数，分组的总数才和真实元数据一致。
    let counts: Result<Vec<(String, i64)>, String> =
        sqlx::query_as(sqlx::AssertSqlSafe(sqlite_kind_count_sql(database))).fetch_all(pool).await.map_err(read_failure);
    let total = match counts {
        Ok(counts) => counts
            .iter()
            .find(|(name, _)| parse_kind(name) == kind)
            .and_then(|(_, count)| usize::try_from(*count).ok())
            .unwrap_or(0),
        Err(message) => return empty_page(message),
    };
    let sql = sqlite_kind_page_sql(database, kind_name(kind));
    let rows: Result<Vec<(String, String, String, String)>, String> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .bind(i64::try_from(offset).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
        .map_err(read_failure);
    match rows {
        Ok(rows) => {
            let objects = rows.into_iter().map(|(name, kind, signature, relation)| object_from(name, kind, signature, relation)).collect();
            ObjectPageBody {
                objects,
                total,
                error: None,
                kind_reports: Vec::new(),
            }
        }
        Err(message) => empty_page(message),
    }
}

pub(super) async fn read_sqlite_objects(pool: &sqlx::SqlitePool, database: &str, offset: usize, limit: usize) -> Result<SchemaNode, String> {
    let database = sqlite_database_or_main(database);
    // 库名只来自 PRAGMA database_list，并且按 SQL 标识符规则加引号；表名仍走绑定参数。
    let counts: Vec<(String, i64)> =
        sqlx::query_as(sqlx::AssertSqlSafe(sqlite_kind_count_sql(database))).fetch_all(pool).await.map_err(read_failure)?;
    let mut reports: Vec<KindReport> = listed_kinds()
        .iter()
        .copied()
        .map(|kind| KindReport {
            kind,
            total: 0,
            error: None,
        })
        .collect();
    for (kind_name, count) in counts {
        let kind = parse_kind(&kind_name);
        if let Some(report) = reports.iter_mut().find(|item| item.kind == kind) {
            report.total = usize::try_from(count).unwrap_or(0);
        }
    }
    let total = reports.iter().map(|item| item.total).sum();
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sqlite_object_page_sql(database)))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .bind(i64::try_from(offset).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
        .map_err(read_failure)?;
    let objects = rows.into_iter().map(|(name, kind, signature, relation)| object_from(name, kind, signature, relation)).collect();
    Ok(SchemaNode {
        name: String::new(),
        objects,
        total,
        error: None,
        kind_reports: reports,
    })
}

fn sqlite_search_sql(database: &str, tail: &str) -> String {
    format!(
        "SELECT name, type, '' AS sig, COALESCE(tbl_name, '') AS rel FROM {}.sqlite_master WHERE type IN ('table', 'view', 'trigger') AND name NOT LIKE 'sqlite_%' AND LOWER(name) LIKE LOWER(?1) ESCAPE '\\' {tail}",
        quote_sqlite(sqlite_database_or_main(database))
    )
}

/// 一个库里从 `offset` 起取 `limit` 条命中（多取一条判断是否还有更多）。
async fn sqlite_search_one(pool: &sqlx::SqlitePool, database: &str, pattern: &str, offset: usize, limit: usize, result: &mut CatalogSearch) {
    let sql = sqlite_search_sql(database, "ORDER BY name LIMIT ?2 OFFSET ?3");
    let rows: Result<Vec<(String, String, String, String)>, _> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(pattern)
        .bind(i64::try_from(limit + 1).unwrap_or(i64::MAX))
        .bind(i64::try_from(offset).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await;
    match rows {
        Ok(rows) => {
            let more = rows.len() > limit;
            for (name, kind, signature, relation) in rows.into_iter().take(limit) {
                result.hits.push((database.to_owned(), String::new(), object_from(name, kind, signature, relation)));
            }
            if more {
                result.truncated.push((database.to_owned(), None));
            }
        }
        Err(error) => result.failures.push((database.to_owned(), read_failure(error))),
    }
}

/// 资源管理器全局搜索：逐个库（main 与附加库）检索表、视图与触发器的名字，名额按库分配，失败按库报告。
pub(super) async fn search(pool: &sqlx::SqlitePool, pattern: &str) -> CatalogSearch {
    let dbs = match sqlite_database_names(pool).await {
        Ok(dbs) => dbs,
        Err(message) => return CatalogSearch::failed("", message),
    };
    let mut result = CatalogSearch::default();
    for db in dbs {
        let left = SEARCH_PER_CONNECTION.saturating_sub(result.hits.len());
        if left == 0 {
            result.truncated.push((db.name.clone(), None));
            continue;
        }
        sqlite_search_one(pool, &db.name, pattern, 0, SEARCH_PER_DATABASE.min(left), &mut result).await;
    }
    result
}

pub(super) async fn search_database(pool: &sqlx::SqlitePool, database: &str, pattern: &str, offset: usize, limit: usize) -> CatalogSearch {
    let mut result = CatalogSearch::default();
    sqlite_search_one(pool, database, pattern, offset, limit, &mut result).await;
    result
}

pub(super) async fn read_sqlite_definition(pool: &sqlx::SqlitePool, database: &str, name: &str, kind: &str) -> Result<String, String> {
    let database = sqlite_database_or_main(database);
    if !matches!(kind, "trigger" | "table" | "view") {
        return Err(definition_failure(match kind {
            "function" | "procedure" => "SQLite 没有函数或存储过程",
            "sequence" | "enum" | "domain" => "SQLite 没有序列、枚举或域",
            _ => "只有表、视图和触发器可以读取只读定义",
        }));
    }
    // 附加库的对象在它自己的 sqlite_master 里，必须带上库名限定。表、视图、触发器都是建对象时保存的原文。
    let statement = format!("SELECT sql FROM {}.sqlite_master WHERE name = ?1 AND type = ?2", quote_sqlite(database));
    let sql: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(statement))
        .bind(name)
        .bind(kind)
        .fetch_optional(pool)
        .await
        .map_err(definition_failure)?;
    match sql {
        Some(text) if !text.trim().is_empty() => Ok(text),
        _ => Err(definition_failure("没有读到定义")),
    }
}

fn sqlite_row(row: &sqlx::sqlite::SqliteRow, index: usize) -> Option<String> {
    if let Ok(value) = row.try_get::<Option<String>, _>(index) {
        return value;
    }
    if let Ok(value) = row.try_get::<Option<i64>, _>(index) {
        return value.map(|number| number.to_string());
    }
    if let Ok(value) = row.try_get::<Option<f64>, _>(index) {
        return value.map(|number| number.to_string());
    }
    None
}

/// 在目录会话上执行一条只读语句，把每格转成文本（对象详情与补全外键读取共用）。
pub(in crate::adapters) async fn text_rows(pool: &sqlx::SqlitePool, sql: &str) -> Result<Vec<Vec<Option<String>>>, String> {
    use crate::catalog::detail::failure;
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql.to_owned())).fetch_all(pool).await.map_err(failure)?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let width = row.columns().len();
            (0..width).map(|index| sqlite_row(&row, index)).collect()
        })
        .collect())
}

/// 搜索覆盖的对象种类与对象树一致：表/视图/触发器（没有存储过程与独立函数）。
pub(in crate::adapters) const SQLITE_SEARCH_KINDS: &[ObjectKind] = &[ObjectKind::Table, ObjectKind::View, ObjectKind::Trigger];

/// 库清单的范围报告：main 与附加库是搜索候选；temp 是连接临时库、按设计不在对象搜索范围，
/// 如实报告为未搜索范围。
pub(in crate::adapters) fn sqlite_scope_report(rows: &[(i64, String, String)]) -> (Vec<String>, Vec<UnsearchedScope>) {
    let mut databases = Vec::new();
    let mut unsearched = Vec::new();
    for (_, name, _) in rows {
        if name == "temp" {
            unsearched.push(UnsearchedScope::system_database("temp"));
        } else {
            databases.push(name.clone());
        }
    }
    (databases, unsearched)
}

fn sqlite_entry_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// 统一对象与列搜索的并集：这个库的表/视图/触发器与表/视图列。
/// 库名只作为标识符（按 SQLite 规则加引号）与字符串字面量出现；列用 pragma_table_info 表值函数读元数据。
pub(in crate::adapters) fn sqlite_entry_union(database: &str) -> String {
    let database = sqlite_database_or_main(database);
    let schema = quote_sqlite(database);
    let literal = sqlite_entry_literal(database);
    format!(
        "SELECT 0 AS grp, {literal} AS db, '' AS sch, name AS obj, type AS objkind, '' AS sig, \
            COALESCE(tbl_name, '') AS rel, '' AS col, '' AS typ \
            FROM {schema}.sqlite_master \
            WHERE type IN ('table', 'view', 'trigger') AND name NOT LIKE 'sqlite_%' \
              AND LOWER(name) LIKE LOWER(?1) ESCAPE '\\' \
         UNION ALL \
         SELECT 1, {literal}, '', m.name, CASE m.type WHEN 'view' THEN 'view' ELSE 'table' END, '', '', p.name, COALESCE(p.type, '') \
            FROM {schema}.sqlite_master m JOIN pragma_table_info(m.name, {literal}) p \
            WHERE m.type IN ('table', 'view') AND m.name NOT LIKE 'sqlite_%' \
              AND LOWER(p.name) LIKE LOWER(?1) ESCAPE '\\'"
    )
}

async fn sqlite_entry_count(pool: &sqlx::SqlitePool, database: &str, pattern: &str) -> Result<usize, SearchFailure> {
    let sql = format!("SELECT COUNT(*) FROM ({}) u", sqlite_entry_union(database));
    let count: Result<i64, sqlx::Error> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).bind(pattern).fetch_one(pool).await;
    match count {
        Ok(value) => Ok(usize::try_from(value).unwrap_or(0)),
        Err(error) => Err(sqlite_search_failure(database, &error)),
    }
}

/// 一个库从 `offset` 起取 `limit` 条对象或列命中，并报告读不出的行数。
async fn sqlite_entry_page(
    pool: &sqlx::SqlitePool,
    database: &str,
    pattern: &str,
    offset: usize,
    limit: usize,
) -> Result<(Vec<CatalogHit>, usize), SearchFailure> {
    let sql = format!(
        "SELECT grp, db, sch, obj, objkind, sig, rel, col, typ FROM ({}) u \
         ORDER BY grp, db, sch, obj, objkind, sig, rel, col, typ LIMIT ?2 OFFSET ?3",
        sqlite_entry_union(database)
    );
    let rows: Result<Vec<sqlx::sqlite::SqliteRow>, sqlx::Error> = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(pattern)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .bind(i64::try_from(offset).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await;
    let rows = rows.map_err(|error| sqlite_search_failure(database, &error))?;
    let mut hits = Vec::new();
    let mut skipped = 0usize;
    for row in &rows {
        let Some(group) = sqlite_row(row, 0) else {
            skipped += 1;
            continue;
        };
        let mut cells = vec![group];
        for index in 1..9 {
            cells.push(sqlite_row(row, index).unwrap_or_default());
        }
        match decode_hit_row(&cells) {
            Some(hit) => hits.push(hit),
            None => skipped += 1,
        }
    }
    Ok((hits, skipped))
}

/// 统一对象与列搜索入口：逐个库（main 与附加库）检索对象与列，名额按库分配、失败按库报告；
/// temp 是连接临时库，按设计不在对象搜索范围，如实报告为未搜索范围。
pub(in crate::adapters) async fn search_entries(pool: &sqlx::SqlitePool, pattern: &str) -> EngineSearchResult {
    let mut result = EngineSearchResult { kinds: SQLITE_SEARCH_KINDS.to_vec(), ..EngineSearchResult::default() };
    let rows: Result<Vec<(i64, String, String)>, sqlx::Error> = sqlx::query_as("PRAGMA database_list").fetch_all(pool).await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => return EngineSearchResult::failed(sqlite_search_failure("", &error)),
    };
    let (candidates, unsearched) = sqlite_scope_report(&rows);
    result.unsearched.extend(unsearched);
    let mut fetched = 0usize;
    for database in candidates {
        let count = match sqlite_entry_count(pool, &database, pattern).await {
            Ok(count) => count,
            Err(failure) => {
                result.failures.push(failure);
                continue;
            }
        };
        // 计数成功的库才算实际搜过：计数或分页失败的库只进 failures，不再夸大 databases。
        result.databases.push(database.clone());
        let left = SEARCH_PER_CONNECTION.saturating_sub(fetched);
        let take = count.min(SEARCH_PER_DATABASE).min(left);
        if take > 0 {
            match sqlite_entry_page(pool, &database, pattern, 0, take).await {
                Ok((hits, skipped)) => {
                    result.hits.extend(hits);
                    if skipped > 0 {
                        result.failures.push(SearchFailure::undecodable(&database, skipped));
                    }
                }
                Err(failure) => {
                    result.failures.push(failure);
                    continue;
                }
            }
            fetched += take;
        }
        if take < count {
            result.truncated.push(TruncatedScope {
                database: database.clone(),
                fetched: take,
                remaining: Some(count - take),
            });
        }
    }
    result
}

/// 展开一个被截断的库：按名字顺序从 `offset` 起再取 `limit` 条，并给出之后还剩多少。
pub(in crate::adapters) async fn search_entries_more(
    pool: &sqlx::SqlitePool,
    database: &str,
    pattern: &str,
    offset: usize,
    limit: usize,
) -> EngineSearchResult {
    let mut result = EngineSearchResult { kinds: SQLITE_SEARCH_KINDS.to_vec(), ..EngineSearchResult::default() };
    let count = match sqlite_entry_count(pool, database, pattern).await {
        Ok(count) => count,
        Err(failure) => return EngineSearchResult::failed(failure),
    };
    result.databases.push(database.to_owned());
    if offset >= count {
        return result;
    }
    let take = limit.min(count - offset);
    match sqlite_entry_page(pool, database, pattern, offset, take).await {
        Ok((hits, skipped)) => {
            result.hits = hits;
            if skipped > 0 {
                result.failures.push(SearchFailure::undecodable(database, skipped));
            }
        }
        Err(failure) => return EngineSearchResult::failed(failure),
    }
    let remaining = count.saturating_sub(offset + take);
    if remaining > 0 {
        result.truncated.push(TruncatedScope {
            database: database.to_owned(),
            fetched: take,
            remaining: Some(remaining),
        });
    }
    result
}

/// 服务器/驱动拒绝读取元数据时的类别：23（SQLITE_AUTH）是权限不足；驱动没有更细的结构化信号时
/// 按授权拒绝的固定消息回退（标注为回退，不覆盖码）。其余带码的算无法确定，不带码的算连接不可用。
pub(in crate::adapters) fn sqlite_failure_kind(code: Option<&str>, message: &str) -> SearchFailureKind {
    let lowered = message.to_lowercase();
    if code == Some("23") || lowered.contains("authorization denied") || lowered.contains("not authorized") {
        SearchFailureKind::Permission
    } else if code.is_some() {
        SearchFailureKind::Unrecognized
    } else {
        SearchFailureKind::Unavailable
    }
}

fn sqlite_search_failure(database: &str, error: &sqlx::Error) -> SearchFailure {
    let raw = crate::error_text::chain(error);
    match error {
        sqlx::Error::Database(inner) => {
            let code = inner.code().map(|code| code.to_string());
            SearchFailure::new(database, sqlite_failure_kind(code.as_deref(), &raw), Some(raw))
        }
        _ => SearchFailure::new(database, SearchFailureKind::Unavailable, Some(raw)),
    }
}
