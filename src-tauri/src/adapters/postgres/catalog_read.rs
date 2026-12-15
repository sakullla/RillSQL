//! PostgreSQL 在已打开会话上的目录读取：库与模式清单、分类分页、搜索与只读定义。

use crate::catalog::model::{known_row_estimate, parse_kind, DatabaseNode, ObjectKind, ObjectRow, SchemaNode};
use crate::catalog::read::{
    assemble_postgres, definition_failure, empty_page, finish_kinds, other_database_message, read_failure, requested_limit, CatalogSearch,
    ObjectPageBody, ObjectWindow, SEARCH_PER_CONNECTION, SEARCH_PER_DATABASE,
};
use crate::catalog::search::{
    decode_hit_row, EngineSearchResult, SearchFailure, SearchFailureKind, TruncatedScope, UnsearchedScope,
};

use super::catalog::{kind_sql, listed_kinds, metadata_sql};

fn schemas_sql() -> Result<&'static str, String> {
    metadata_sql().schemas.ok_or_else(|| read_failure("PostgreSQL 缺少 schema 查询"))
}

pub(super) async fn read_postgres(client: &tokio_postgres::Client, page: usize, windows: &[ObjectWindow]) -> Result<Vec<DatabaseNode>, String> {
    let (names, current) = postgres_database_names(client).await?;
    let schemas_sql = schemas_sql()?;
    let schema_result = match client.query(schemas_sql, &[]).await {
        Ok(rows) => {
            let mut schemas = Vec::new();
            for row in &rows {
                let name = pg_string(row, 0)?;
                let limit = requested_limit(&current, &name, windows, page);
                schemas.push(read_postgres_schema(client, &name, 0, limit).await);
            }
            Ok(schemas)
        }
        Err(err) => Err(read_failure(err)),
    };
    Ok(assemble_postgres(&names, &current, schema_result))
}

pub(super) async fn read_postgres_outline(client: &tokio_postgres::Client) -> Result<Vec<DatabaseNode>, String> {
    let (names, current) = postgres_database_names(client).await?;
    let schemas_sql = schemas_sql()?;
    let schema_result = match client.query(schemas_sql, &[]).await {
        Ok(rows) => {
            let mut schemas = Vec::new();
            for row in &rows {
                schemas.push(SchemaNode::empty(pg_string(row, 0)?));
            }
            Ok(schemas)
        }
        Err(err) => Err(read_failure(err)),
    };
    Ok(assemble_postgres(&names, &current, schema_result))
}

/// 单个库的 schema 清单（不含对象）：会话必须已经连到目标库。
pub(super) async fn read_database_schemas(client: &tokio_postgres::Client, database: &str) -> Result<Vec<SchemaNode>, String> {
    let current = current_database(client).await?;
    if current != database {
        return Err(read_failure(format!("临时读取会话连到了 {current}，不是 {database}")));
    }
    let rows = client.query(schemas_sql()?, &[]).await.map_err(read_failure)?;
    let mut schemas = Vec::new();
    for row in &rows {
        schemas.push(SchemaNode::empty(pg_string(row, 0)?));
    }
    Ok(schemas)
}

async fn postgres_database_names(client: &tokio_postgres::Client) -> Result<(Vec<String>, String), String> {
    let sql = metadata_sql();
    let db_rows = client.query(sql.databases, &[]).await.map_err(read_failure)?;
    let mut names = Vec::new();
    for row in &db_rows {
        names.push(pg_string(row, 0)?);
    }
    let current = current_database(client).await?;
    if !names.iter().any(|name| name == &current) {
        names.push(current.clone());
        names.sort();
    }
    Ok((names, current))
}

pub(super) async fn read_postgres_page(client: &tokio_postgres::Client, database: &str, schema: &str, offset: usize, limit: usize) -> ObjectPageBody {
    let current = match current_database(client).await {
        Ok(name) => name,
        Err(message) => return empty_page(message),
    };
    if database != current {
        return empty_page(other_database_message(&current, database));
    }
    let schema_node = read_postgres_schema(client, schema, offset, limit).await;
    ObjectPageBody {
        objects: schema_node.objects,
        total: schema_node.total,
        error: schema_node.error,
        kind_reports: schema_node.kind_reports,
    }
}

pub(super) async fn current_database(client: &tokio_postgres::Client) -> Result<String, String> {
    let rows = client.query("SELECT current_database()", &[]).await.map_err(read_failure)?;
    let row = rows.first().ok_or_else(|| read_failure("没有当前数据库"))?;
    pg_string(row, 0)
}

async fn read_postgres_schema(client: &tokio_postgres::Client, schema: &str, offset: usize, limit: usize) -> SchemaNode {
    let window = offset.saturating_add(limit);
    let mut parts = Vec::new();
    for kind in listed_kinds() {
        parts.push((*kind, read_postgres_kind(client, schema, *kind, window).await));
    }
    let (objects, total, reports) = finish_kinds(parts, offset, limit);
    SchemaNode {
        name: schema.to_owned(),
        objects,
        total,
        error: None,
        kind_reports: reports,
    }
}

async fn read_postgres_kind(client: &tokio_postgres::Client, schema: &str, kind: ObjectKind, window: usize) -> Result<(usize, Vec<ObjectRow>), String> {
    read_postgres_kind_slice(client, schema, kind, 0, window).await
}

pub(super) async fn read_postgres_kind_slice(
    client: &tokio_postgres::Client,
    schema: &str,
    kind: ObjectKind,
    offset: usize,
    window: usize,
) -> Result<(usize, Vec<ObjectRow>), String> {
    let sql = kind_sql(kind);
    let count_params: [&(dyn tokio_postgres::types::ToSql + Sync); 1] = [&schema];
    let count_rows = client.query(sql.count, &count_params).await.map_err(read_failure)?;
    let total = match count_rows.first().map(|row| pg_i64(row, 0)) {
        Some(Ok(value)) => usize::try_from(value).map_err(|_| read_failure("对象数量无效"))?,
        Some(Err(message)) => return Err(message),
        None => return Err(read_failure("没有对象数量")),
    };
    let window_i = i64::try_from(window).unwrap_or(i64::MAX);
    let offset_i = i64::try_from(offset).unwrap_or(i64::MAX);
    let params: [&(dyn tokio_postgres::types::ToSql + Sync); 3] = [&schema, &window_i, &offset_i];
    let page_sql = format!("{} OFFSET $3", sql.list);
    let rows = client.query(&page_sql, &params).await.map_err(read_failure)?;
    let mut objects = Vec::new();
    for row in &rows {
        objects.push(postgres_object(row)?);
    }
    Ok((total, objects))
}

const POSTGRES_SEARCH_FROM: &str = "FROM pg_catalog.pg_class c \
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
    WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') \
      AND n.nspname NOT LIKE 'pg_toast%' \
      AND c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S') \
      AND c.relname ILIKE $1 ESCAPE '\\'";

/// 资源管理器全局搜索：当前库里所有用户模式的表、视图、物化视图、外部表与序列。
/// 会话只能读自己所在的库：同一连接的其他库列在 `unsearched` 里由界面说明，不假装搜过。
pub(super) async fn search(client: &tokio_postgres::Client, pattern: &str) -> CatalogSearch {
    let db = match current_database(client).await {
        Ok(db) => db,
        Err(message) => return CatalogSearch::failed("", message),
    };
    let mut result = search_database(client, &db, pattern, 0, SEARCH_PER_DATABASE).await;
    let others = "SELECT datname FROM pg_catalog.pg_database WHERE datallowconn AND NOT datistemplate AND datname <> current_database() ORDER BY datname";
    // 读不到库清单不影响当前库的命中；只是无法说明还有哪些库没搜。
    if let Ok(rows) = client.query(others, &[]).await {
        result.unsearched = rows.iter().filter_map(|row| row.try_get::<_, String>(0).ok()).collect();
    }
    result
}

/// 当前库里按名字顺序从 `offset` 起取 `limit` 条命中，并报告之后还剩多少。别的库读不到，直接说明原因。
pub(super) async fn search_database(client: &tokio_postgres::Client, database: &str, pattern: &str, offset: usize, limit: usize) -> CatalogSearch {
    let current = match current_database(client).await {
        Ok(db) => db,
        Err(message) => return CatalogSearch::failed(database, message),
    };
    if current != database {
        return CatalogSearch::failed(database, read_failure(other_database_message(&current, database)));
    }
    let total = match client.query_one(&format!("SELECT COUNT(*) {POSTGRES_SEARCH_FROM}"), &[&pattern]).await {
        Ok(row) => usize::try_from(row.get::<_, i64>(0)).unwrap_or(0),
        Err(error) => return CatalogSearch::failed(database, read_failure(error)),
    };
    let mut result = CatalogSearch::default();
    if offset >= total {
        return result;
    }
    let take = limit.min(total - offset);
    let sql = format!(
        "SELECT n.nspname, c.relname, \
         CASE c.relkind WHEN 'v' THEN 'view' WHEN 'm' THEN 'view' WHEN 'S' THEN 'sequence' ELSE 'table' END, \
         (c.relkind = 'm') {POSTGRES_SEARCH_FROM} ORDER BY n.nspname, c.relname LIMIT {take} OFFSET {offset}"
    );
    let rows = match client.query(&sql, &[&pattern]).await {
        Ok(rows) => rows,
        Err(error) => return CatalogSearch::failed(database, read_failure(error)),
    };
    // 解不出的行记在 skipped 里：它们也占了 OFFSET 窗口，展开下一页时要算上。
    result.push_page(database, rows, |row| {
        let (Ok(schema), Ok(name), Ok(kind), Ok(materialized)) =
            (row.try_get::<_, String>(0), row.try_get::<_, String>(1), row.try_get::<_, String>(2), row.try_get::<_, bool>(3))
        else {
            return None;
        };
        let mut object = ObjectRow::fresh(name, parse_kind(&kind));
        object.materialized = materialized;
        Some((schema, object))
    });
    let remaining = total - offset - take;
    if remaining > 0 {
        result.truncated.push((database.to_owned(), Some(remaining)));
    }
    result
}

pub(super) async fn read_postgres_definition(
    client: &tokio_postgres::Client,
    schema: &str,
    name: &str,
    kind: &str,
    signature: &str,
    relation: &str,
) -> Result<String, String> {
    if schema.is_empty() {
        return Err(definition_failure("PostgreSQL 需要 schema"));
    }
    match kind {
        "function" | "procedure" => {
            let prokind = if kind == "procedure" { "p" } else { "f" };
            let sql = "SELECT pg_get_functiondef(p.oid) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = $1 AND p.proname = $2 AND p.prokind = $3 AND ($4 = '' OR pg_get_function_identity_arguments(p.oid) = $4)";
            let rows = client.query(sql, &[&schema, &name, &prokind, &signature]).await.map_err(definition_failure)?;
            if rows.len() > 1 {
                return Err(definition_failure("有多个同名函数，需要用参数类型区分"));
            }
            let row = rows.first().ok_or_else(|| definition_failure("没有读到定义"))?;
            let text = pg_string(row, 0).map_err(definition_failure)?;
            if text.trim().is_empty() {
                return Err(definition_failure("没有读到定义"));
            }
            Ok(text)
        }
        "sequence" => read_postgres_text(
            client,
            "SELECT format('CREATE SEQUENCE %I.%I AS %s INCREMENT BY %s MINVALUE %s MAXVALUE %s START WITH %s CACHE %s %s;', schemaname, sequencename, data_type, increment_by, min_value, max_value, start_value, cache_size, CASE WHEN cycle THEN 'CYCLE' ELSE 'NO CYCLE' END) FROM pg_catalog.pg_sequences WHERE schemaname = $1 AND sequencename = $2",
            schema,
            name,
        )
        .await,
        "enum" => read_postgres_text(
            client,
            "SELECT format('CREATE TYPE %I.%I AS ENUM (%s);', n.nspname, t.typname, COALESCE((SELECT string_agg(quote_literal(e.enumlabel), ', ' ORDER BY e.enumsortorder) FROM pg_enum e WHERE e.enumtypid = t.oid), '')) FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace WHERE n.nspname = $1 AND t.typname = $2 AND t.typtype = 'e'",
            schema,
            name,
        )
        .await,
        "domain" => read_postgres_text(
            client,
            "SELECT format('CREATE DOMAIN %I.%I AS %s%s%s%s;', n.nspname, t.typname, pg_catalog.format_type(t.typbasetype, t.typtypmod), CASE WHEN t.typnotnull THEN ' NOT NULL' ELSE '' END, CASE WHEN t.typdefault IS NOT NULL THEN ' DEFAULT ' || t.typdefault ELSE '' END, COALESCE((SELECT ' ' || string_agg(pg_get_constraintdef(c.oid), ' ' ORDER BY c.oid) FROM pg_constraint c WHERE c.contypid = t.oid), '')) FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace WHERE n.nspname = $1 AND t.typname = $2 AND t.typtype = 'd'",
            schema,
            name,
        )
        .await,
        "trigger" => {
            let sql = "SELECT pg_get_triggerdef(t.oid, true) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND t.tgname = $2 AND NOT t.tgisinternal AND ($3 = '' OR c.relname = $3)";
            let rows = client.query(sql, &[&schema, &name, &relation]).await.map_err(definition_failure)?;
            if rows.len() > 1 {
                return Err(definition_failure("有多个同名触发器，需要所属的表才能区分"));
            }
            let row = rows.first().ok_or_else(|| definition_failure("没有读到定义"))?;
            let text = pg_string(row, 0).map_err(definition_failure)?;
            if text.trim().is_empty() {
                return Err(definition_failure("没有读到定义"));
            }
            Ok(text)
        }
        "view" => read_postgres_text(
            client,
            "SELECT format(CASE WHEN c.relkind = 'm' THEN E'CREATE MATERIALIZED VIEW %I.%I AS\n%s;' ELSE E'CREATE OR REPLACE VIEW %I.%I AS\n%s;' END, n.nspname, c.relname, rtrim(btrim(pg_get_viewdef(c.oid, true)), ';')) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('v', 'm')",
            schema,
            name,
        )
        .await,
        _ => Err(definition_failure("只有视图、函数、存储过程、触发器、序列、枚举和域可以读取只读定义")),
    }
}

async fn read_postgres_text(client: &tokio_postgres::Client, sql: &str, schema: &str, name: &str) -> Result<String, String> {
    let rows = client.query(sql, &[&schema, &name]).await.map_err(definition_failure)?;
    let row = rows.first().ok_or_else(|| definition_failure("没有读到定义"))?;
    let text = pg_string(row, 0).map_err(definition_failure)?;
    if text.trim().is_empty() {
        Err(definition_failure("没有读到定义"))
    } else {
        Ok(text)
    }
}

fn postgres_object(row: &tokio_postgres::Row) -> Result<ObjectRow, String> {
    let name = pg_string(row, 0)?;
    let kind = pg_string(row, 1)?;
    let estimated = pg_i64_opt(row, 2)?;
    let signature = pg_text(row, 3);
    let materialized = signature == "materialized";
    Ok(ObjectRow {
        name,
        kind: parse_kind(&kind),
        estimated_rows: known_row_estimate(estimated),
        stale: false,
        signature: if materialized { String::new() } else { signature },
        relation: pg_text(row, 4),
        materialized,
    })
}

fn pg_string(row: &tokio_postgres::Row, index: usize) -> Result<String, String> {
    if let Ok(value) = row.try_get::<_, String>(index) {
        return Ok(value);
    }
    match row.try_get::<_, Option<String>>(index) {
        Ok(Some(value)) => Ok(value),
        Ok(None) => Err(read_failure("元数据列是空值")),
        Err(err) => Err(read_failure(err)),
    }
}

fn pg_text(row: &tokio_postgres::Row, index: usize) -> String {
    row.try_get::<_, String>(index)
        .or_else(|_| row.try_get::<_, Option<String>>(index).map(|value| value.unwrap_or_default()))
        .unwrap_or_default()
}

fn pg_i64(row: &tokio_postgres::Row, index: usize) -> Result<i64, String> {
    row.try_get(index).map_err(read_failure)
}

fn pg_i64_opt(row: &tokio_postgres::Row, index: usize) -> Result<Option<i64>, String> {
    if let Ok(value) = row.try_get::<_, Option<i64>>(index) {
        return Ok(value);
    }
    row.try_get::<_, i64>(index).map(Some).map_err(read_failure)
}

/// 在目录会话上执行一条只读语句，把每格转成文本（对象详情与补全外键读取共用）。
pub(in crate::adapters) async fn text_rows(client: &tokio_postgres::Client, sql: &str) -> Result<Vec<Vec<Option<String>>>, String> {
    use crate::catalog::detail::failure;
    let rows = client.query(sql, &[]).await.map_err(failure)?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let width = row.len();
            (0..width)
                .map(|index| match row.try_get::<_, Option<String>>(index) {
                    Ok(value) => value,
                    Err(_) => row.try_get::<_, Option<i64>>(index).ok().flatten().map(|value| value.to_string()),
                })
                .collect()
        })
        .collect())
}

/// 统一对象与列搜索（R2）：当前库用户模式里的表/视图/物化视图/外部表/序列/函数/过程、
/// 触发器/枚举/域/扩展与表/视图列；对象种类与对象树的 `listed_kinds` 同一口径，不静默漏掉。
const POSTGRES_ENTRY_OBJECTS: &str = "SELECT 0 AS grp, current_database()::text AS db, n.nspname::text AS sch, \
    c.relname::text AS obj, \
    CASE c.relkind WHEN 'v' THEN 'view' WHEN 'm' THEN 'view' WHEN 'S' THEN 'sequence' ELSE 'table' END AS objkind, \
    ''::text AS sig, ''::text AS rel, ''::text AS col, ''::text AS typ \
    FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
    WHERE n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg_%' \
      AND c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S') AND c.relname ILIKE $1 ESCAPE '\\'";

const POSTGRES_ENTRY_ROUTINES: &str = "SELECT 0 AS grp, current_database()::text AS db, n.nspname::text AS sch, \
    p.proname::text AS obj, CASE p.prokind WHEN 'p' THEN 'procedure' ELSE 'function' END AS objkind, \
    pg_get_function_identity_arguments(p.oid) AS sig, ''::text AS rel, ''::text AS col, ''::text AS typ \
    FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
    WHERE n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg_%' \
      AND p.prokind IN ('f', 'p') AND p.proname ILIKE $1 ESCAPE '\\'";

const POSTGRES_ENTRY_TRIGGERS: &str = "SELECT 0 AS grp, current_database()::text AS db, n.nspname::text AS sch, \
    t.tgname::text AS obj, 'trigger'::text AS objkind, ''::text AS sig, c.relname::text AS rel, ''::text AS col, ''::text AS typ \
    FROM pg_catalog.pg_trigger t JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid \
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
    WHERE n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg_%' \
      AND NOT t.tgisinternal AND t.tgname ILIKE $1 ESCAPE '\\'";

/// 枚举与域都在 pg_type 里：'e' 是枚举、'd' 是域，与对象树 kind_sql 同一口径。
const POSTGRES_ENTRY_TYPES: &str = "SELECT 0 AS grp, current_database()::text AS db, n.nspname::text AS sch, \
    t.typname::text AS obj, CASE t.typtype WHEN 'e' THEN 'enum' ELSE 'domain' END AS objkind, \
    ''::text AS sig, ''::text AS rel, ''::text AS col, ''::text AS typ \
    FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
    WHERE n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg_%' \
      AND t.typtype IN ('e', 'd') AND t.typname ILIKE $1 ESCAPE '\\'";

/// 扩展按 extnamespace 归属 schema，已安装版本放在签名列（与对象树一致）。
const POSTGRES_ENTRY_EXTENSIONS: &str = "SELECT 0 AS grp, current_database()::text AS db, n.nspname::text AS sch, \
    e.extname::text AS obj, 'extension'::text AS objkind, e.extversion::text AS sig, ''::text AS rel, ''::text AS col, ''::text AS typ \
    FROM pg_catalog.pg_extension e JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace \
    WHERE n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg_%' \
      AND e.extname ILIKE $1 ESCAPE '\\'";

const POSTGRES_ENTRY_COLUMNS: &str = "SELECT 1 AS grp, current_database()::text AS db, n.nspname::text AS sch, \
    c.relname::text AS obj, CASE WHEN c.relkind IN ('v', 'm') THEN 'view' ELSE 'table' END AS objkind, \
    ''::text AS sig, ''::text AS rel, a.attname::text AS col, \
    COALESCE(pg_catalog.format_type(a.atttypid, a.atttypmod), '') AS typ \
    FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
    WHERE n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg_%' \
      AND c.relkind IN ('r', 'p', 'v', 'm', 'f') AND a.attnum > 0 AND NOT a.attisdropped \
      AND a.attname ILIKE $1 ESCAPE '\\'";

/// 按设计不在对象搜索范围的系统模式：仍要如实报告为未搜范围。
const POSTGRES_SYSTEM_SCHEMAS: [&str; 3] = ["pg_catalog", "information_schema", "pg_toast"];

/// 对象、例程、触发器、枚举/域、扩展与列六段的并集；命中行的 9 个文本格见 [`decode_hit_row`]。
pub(in crate::adapters) fn postgres_entry_union() -> String {
    format!(
        "({} UNION ALL {} UNION ALL {} UNION ALL {} UNION ALL {} UNION ALL {}) u",
        POSTGRES_ENTRY_OBJECTS,
        POSTGRES_ENTRY_ROUTINES,
        POSTGRES_ENTRY_TRIGGERS,
        POSTGRES_ENTRY_TYPES,
        POSTGRES_ENTRY_EXTENSIONS,
        POSTGRES_ENTRY_COLUMNS
    )
}

/// 统一对象与列搜索入口：当前库的命中 + 系统模式与其他库的未搜报告。
/// 会话只能读自己所在的库：同一连接的其他库如实列为未搜索，不假装搜过。
pub(in crate::adapters) async fn search_entries(client: &tokio_postgres::Client, pattern: &str) -> EngineSearchResult {
    let db = match postgres_search_current_database(client).await {
        Ok(db) => db,
        Err(failure) => return EngineSearchResult::failed(failure),
    };
    let result = search_entries_page(client, &db, pattern, 0, SEARCH_PER_DATABASE.min(SEARCH_PER_CONNECTION)).await;
    const OTHERS: &str =
        "SELECT datname::text FROM pg_catalog.pg_database WHERE datallowconn AND NOT datistemplate AND datname <> current_database() ORDER BY datname";
    let others = match client.query(OTHERS, &[]).await {
        Ok(rows) => Ok(rows.iter().filter_map(|row| row.try_get::<_, String>(0).ok()).collect::<Vec<_>>()),
        Err(error) => Err(postgres_search_failure("", &error)),
    };
    postgres_finish_search(result, &db, others)
}

/// 把当前库的命中补上范围报告：实际搜过的库、覆盖的对象种类、系统模式与其他库。
/// 当前库查询本身失败时不算已搜；其他库清单读取失败时记一条连接级失败，
/// 让覆盖不完整，不能静默当成没有其他库。
pub(in crate::adapters) fn postgres_finish_search(
    result: EngineSearchResult,
    db: &str,
    others: Result<Vec<String>, SearchFailure>,
) -> EngineSearchResult {
    let mut result = result;
    if result.failures.iter().any(|failure| failure.database.is_empty()) {
        return result;
    }
    let current_failed = result
        .failures
        .iter()
        .any(|failure| failure.database == db && failure.kind != SearchFailureKind::Undecodable);
    if !current_failed {
        result.databases.push(db.to_owned());
    }
    result.kinds = listed_kinds().to_vec();
    for scope in POSTGRES_SYSTEM_SCHEMAS {
        result.unsearched.push(UnsearchedScope::system_scope(db, scope));
    }
    match others {
        Ok(names) => {
            for name in names {
                result.unsearched.push(UnsearchedScope::cross_database(&name));
            }
        }
        Err(failure) => result.failures.push(failure),
    }
    result
}

/// 展开一个被截断的范围：当前库里从 `offset` 起再取 `limit` 条。别的库没有搜过，不能假装展开。
pub(in crate::adapters) async fn search_entries_more(
    client: &tokio_postgres::Client,
    database: &str,
    pattern: &str,
    offset: usize,
    limit: usize,
) -> EngineSearchResult {
    match postgres_search_current_database(client).await {
        Ok(current) if current == database => search_entries_page(client, database, pattern, offset, limit).await,
        Ok(_) => postgres_cross_database_more(database),
        Err(failure) => EngineSearchResult::failed(failure),
    }
}

/// 展开被截断的范围时会话不在目标库：这个库没搜过，不能假装展开，也不能算作无匹配。
pub(in crate::adapters) fn postgres_cross_database_more(database: &str) -> EngineSearchResult {
    let mut result = EngineSearchResult::failed(SearchFailure::new(database, SearchFailureKind::Unavailable, None));
    result.unsearched.push(UnsearchedScope::cross_database(database));
    result
}

async fn postgres_search_current_database(client: &tokio_postgres::Client) -> Result<String, SearchFailure> {
    let rows = client
        .query("SELECT current_database()", &[])
        .await
        .map_err(|error| postgres_search_failure("", &error))?;
    let row = rows.first().ok_or_else(|| SearchFailure::new("", SearchFailureKind::Unavailable, None))?;
    row.try_get::<_, String>(0)
        .map_err(|error| postgres_search_failure("", &error))
}

/// 当前库一页对象/列命中，并报告剩余数量与读不出的行。
async fn search_entries_page(
    client: &tokio_postgres::Client,
    database: &str,
    pattern: &str,
    offset: usize,
    limit: usize,
) -> EngineSearchResult {
    let mut result = EngineSearchResult::default();
    let count_sql = format!("SELECT COUNT(*) FROM {}", postgres_entry_union());
    let count_params: [&(dyn tokio_postgres::types::ToSql + Sync); 1] = [&pattern];
    let total = match client.query_one(&count_sql, &count_params).await {
        Ok(row) => match row.try_get::<_, i64>(0) {
            Ok(value) => usize::try_from(value).unwrap_or(0),
            Err(error) => {
                result.failures.push(postgres_search_failure(database, &error));
                return result;
            }
        },
        Err(error) => {
            result.failures.push(postgres_search_failure(database, &error));
            return result;
        }
    };
    if offset >= total {
        return result;
    }
    let take = limit.min(total - offset);
    let take_i = i64::try_from(take).unwrap_or(i64::MAX);
    let offset_i = i64::try_from(offset).unwrap_or(i64::MAX);
    let page_sql = format!(
        "SELECT grp::text AS g, db, sch, obj, objkind, sig, rel, col, typ FROM {} \
         ORDER BY g, db, sch, obj, objkind, sig, rel, col, typ LIMIT $2 OFFSET $3",
        postgres_entry_union()
    );
    let page_params: [&(dyn tokio_postgres::types::ToSql + Sync); 3] = [&pattern, &take_i, &offset_i];
    let rows = match client.query(&page_sql, &page_params).await {
        Ok(rows) => rows,
        Err(error) => {
            result.failures.push(postgres_search_failure(database, &error));
            return result;
        }
    };
    let mut skipped = 0usize;
    for row in &rows {
        let cells: Vec<String> = (0..9).map(|index| pg_text(row, index)).collect();
        match decode_hit_row(&cells) {
            Some(hit) => result.hits.push(hit),
            None => skipped += 1,
        }
    }
    if skipped > 0 {
        result.failures.push(SearchFailure::undecodable(database, skipped));
    }
    let remaining = total.saturating_sub(offset + take);
    if remaining > 0 {
        result.truncated.push(TruncatedScope {
            database: database.to_owned(),
            fetched: take,
            remaining: Some(remaining),
        });
    }
    result
}

/// 服务器拒绝读取元数据时的类别：SQLSTATE 42501 是权限不足；有服务器码但没映射到的算无法确定，
/// 没有服务器码（IO/协议层）算连接不可用。
pub(in crate::adapters) fn postgres_failure_kind(code: Option<&str>) -> SearchFailureKind {
    match code {
        Some("42501") => SearchFailureKind::Permission,
        Some(_) => SearchFailureKind::Unrecognized,
        None => SearchFailureKind::Unavailable,
    }
}

fn postgres_search_failure(database: &str, error: &tokio_postgres::Error) -> SearchFailure {
    let kind = postgres_failure_kind(error.code().map(|state| state.code()));
    SearchFailure::new(database, kind, Some(crate::error_text::chain(error)))
}
