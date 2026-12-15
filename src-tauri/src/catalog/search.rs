//! 统一对象与列搜索（R2 / ADR-4）：搜索请求、命中、覆盖报告与状态判定。
//!
//! 这里只有引擎无关的领域类型与拼装：搜索 SQL 与结果解析在
//! `adapters/<engine>/catalog_read.rs`，按引擎取入口见 [`crate::adapters::catalog::search_entries`]。
//! 异步调度、并发上限、取消与代次丢弃由调用方（UI 层）沿用现有安全边界处理；
//! 本模块只在调用方已经打开的会话上查询，不新开连接、不改业务会话、不执行写操作。
//! 旧的树搜索接口（`catalog/read.rs` 的 `search_catalog_objects` 等）保留到 UI 切换到本模块。

#![allow(dead_code)] // 搜索服务由 object-search-backend 先落地；UI（object-search-ui）随后接入并消费这些类型与入口。

use crate::catalog::model::{parse_kind, Engine, ObjectKind};
use crate::connections::CatalogSession;

use super::read::{like_pattern, SEARCH_PER_DATABASE};

/// 一次对象与列搜索的请求：检索词。每库/每连接名额沿用
/// [`super::read::SEARCH_PER_DATABASE`] 与 [`super::read::SEARCH_PER_CONNECTION`]。
/// 取消、代次与异步并发由调用方（UI 层）按现有安全边界处理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchRequest {
    pub query: String,
}

impl SearchRequest {
    pub fn new(query: impl Into<String>) -> Self {
        Self { query: query.into() }
    }

    pub fn trimmed(&self) -> &str {
        self.query.trim()
    }

    pub fn is_empty(&self) -> bool {
        self.trimmed().is_empty()
    }
}

/// 一条命中的位置：连接身份与库/模式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitScope {
    pub connection_id: String,
    pub connection: String,
    pub database: String,
    pub schema: String,
}

impl HitScope {
    fn new(connection_id: &str, connection: &str, database: &str, schema: &str) -> Self {
        Self {
            connection_id: connection_id.to_owned(),
            connection: connection.to_owned(),
            database: database.to_owned(),
            schema: schema.to_owned(),
        }
    }

    /// 连接 / 库 / 模式，空段不参与拼接。
    pub fn path(&self) -> String {
        join_path(&[&self.connection, &self.database, &self.schema])
    }
}

fn join_path(parts: &[&str]) -> String {
    parts.iter().filter(|part| !part.is_empty()).copied().collect::<Vec<_>>().join(" / ")
}

/// 引擎适配器返回的命中（不含连接身份），由 [`assemble_search_report`] 补上连接 id 与连接名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogHit {
    Object {
        database: String,
        schema: String,
        name: String,
        kind: ObjectKind,
        /// 函数/过程的参数类型，或事件的启停状态；没有时为空。
        signature: String,
        /// 触发器所属的表；没有时为空。
        relation: String,
    },
    Column {
        database: String,
        schema: String,
        object: String,
        object_kind: ObjectKind,
        column: String,
        data_type: String,
    },
}

impl CatalogHit {
    /// 补上连接身份，成为界面用的命中。
    pub fn into_search_hit(self, connection_id: &str, connection: &str) -> SearchHit {
        match self {
            CatalogHit::Object {
                database,
                schema,
                name,
                kind,
                signature,
                relation,
            } => SearchHit::Object {
                scope: HitScope::new(connection_id, connection, &database, &schema),
                name,
                kind,
                signature,
                relation,
            },
            CatalogHit::Column {
                database,
                schema,
                object,
                object_kind,
                column,
                data_type,
            } => SearchHit::Column {
                scope: HitScope::new(connection_id, connection, &database, &schema),
                object,
                object_kind,
                column,
                data_type,
            },
        }
    }
}

/// 界面用的搜索命中：树里的对象，或表/视图的列。
/// 两类都带连接、库、模式、对象名与类型（列命中另带列名与列类型）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchHit {
    Object {
        scope: HitScope,
        name: String,
        kind: ObjectKind,
        signature: String,
        relation: String,
    },
    Column {
        scope: HitScope,
        object: String,
        object_kind: ObjectKind,
        column: String,
        data_type: String,
    },
}

impl SearchHit {
    pub fn scope(&self) -> &HitScope {
        match self {
            SearchHit::Object { scope, .. } | SearchHit::Column { scope, .. } => scope,
        }
    }

    /// 命中的对象名：列命中时是所属对象。
    pub fn object_name(&self) -> &str {
        match self {
            SearchHit::Object { name, .. } => name,
            SearchHit::Column { object, .. } => object,
        }
    }

    /// 命中的对象种类：列命中时是所属对象（表或视图）的种类。
    pub fn kind(&self) -> ObjectKind {
        match self {
            SearchHit::Object { kind, .. } => *kind,
            SearchHit::Column { object_kind, .. } => *object_kind,
        }
    }

    /// 命中的名字：对象名或列名。
    pub fn name(&self) -> &str {
        match self {
            SearchHit::Object { name, .. } => name,
            SearchHit::Column { column, .. } => column,
        }
    }

    /// 列命中的列名；对象命中为 None。
    pub fn column(&self) -> Option<&str> {
        match self {
            SearchHit::Object { .. } => None,
            SearchHit::Column { column, .. } => Some(column),
        }
    }

    /// 完整路径：连接 / 库 / 模式 / 对象（列命中再加列名），空段不参与拼接。
    pub fn path(&self) -> String {
        let scope = self.scope();
        match self {
            SearchHit::Object { name, .. } => {
                join_path(&[&scope.connection, &scope.database, &scope.schema, name])
            }
            SearchHit::Column { object, column, .. } => {
                join_path(&[&scope.connection, &scope.database, &scope.schema, object, column])
            }
        }
    }
}

/// 逐范围失败的原因类别：界面按类别本地化，服务器/驱动原文放在 `raw` 里供查看与复制。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchFailureKind {
    /// 权限不足，服务器拒绝读取这个范围的元数据。
    Permission,
    /// 连接或会话不可用（断线、超时、会话与引擎不一致或没有会话）。
    Unavailable,
    /// 元数据行读不出来而跳过（行数在 `skipped`）。
    Undecodable,
    /// 无法确定类别；原文在 `raw`。
    Unrecognized,
}

/// 某个范围的搜索失败：范围、类别与原文分开，避免把程序文案拼进英文界面。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchFailure {
    /// 失败范围：库名；空串表示整条连接。
    pub database: String,
    pub kind: SearchFailureKind,
    /// 服务器或驱动的原始消息，不翻译；没有时不填。
    pub raw: Option<String>,
    /// 无法读取而跳过的行数（只有 `Undecodable` 时非零）。
    pub skipped: usize,
}

impl SearchFailure {
    pub fn new(database: &str, kind: SearchFailureKind, raw: Option<String>) -> Self {
        Self {
            database: database.to_owned(),
            kind,
            raw,
            skipped: 0,
        }
    }

    pub fn undecodable(database: &str, skipped: usize) -> Self {
        Self {
            database: database.to_owned(),
            kind: SearchFailureKind::Undecodable,
            raw: None,
            skipped,
        }
    }
}

/// 没有搜索的范围及原因。未搜/失败/截断与“无匹配”分开，只有覆盖完整时才可能无匹配。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsearchedScope {
    /// 库名；空串表示连接级或库内范围。
    pub database: String,
    /// 库内的范围名（系统模式等）；库级未搜时为空。
    pub scope: String,
    pub reason: UnsearchedReason,
}

impl UnsearchedScope {
    /// 库里的系统模式按设计不在对象搜索范围。
    pub fn system_scope(database: &str, scope: &str) -> Self {
        Self {
            database: database.to_owned(),
            scope: scope.to_owned(),
            reason: UnsearchedReason::SystemScope,
        }
    }

    /// 整个库按设计不在对象搜索范围（系统库）。
    pub fn system_database(database: &str) -> Self {
        Self {
            database: database.to_owned(),
            scope: String::new(),
            reason: UnsearchedReason::SystemScope,
        }
    }

    /// 会话不能一次覆盖这个库：没有另开连接，因此没搜。
    pub fn cross_database(database: &str) -> Self {
        Self {
            database: database.to_owned(),
            scope: String::new(),
            reason: UnsearchedReason::CrossDatabase,
        }
    }

    /// 当前用户没有读取这个库元数据的权限。
    pub fn no_access(database: &str) -> Self {
        Self {
            database: database.to_owned(),
            scope: String::new(),
            reason: UnsearchedReason::NoAccess,
        }
    }

    /// 引擎不在对象搜索范围内（键值、文档引擎）。
    pub fn unsupported_engine() -> Self {
        Self {
            database: String::new(),
            scope: String::new(),
            reason: UnsearchedReason::UnsupportedEngine,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsearchedReason {
    /// 连接没有连上；搜索不自动连接。
    NotConnected,
    /// 引擎不在对象搜索范围内（键值、文档引擎）。
    UnsupportedEngine,
    /// 会话不能一次覆盖这个库，没有另开连接。
    CrossDatabase,
    /// 当前用户没有读取这个库元数据的权限。
    NoAccess,
    /// 系统库/系统模式按设计不在对象搜索范围。
    SystemScope,
}

impl UnsearchedReason {
    /// 是否让覆盖不完整、不能下无匹配结论。
    /// 系统范围是设计上排除在对象搜索之外的，不算缺口；其余都算。
    pub fn blocks_no_match(self) -> bool {
        !matches!(self, UnsearchedReason::SystemScope)
    }
}

/// 命中超过名额的范围：已取回多少、还剩多少。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncatedScope {
    /// 库名；空串表示整条连接。
    pub database: String,
    /// 这一范围已取回的行数（含解不出而跳过的行）；展开下一页时作为偏移。
    pub fetched: usize,
    /// 还有多少命中没有给出；None 表示数量未知。
    pub remaining: Option<usize>,
}

/// 一个已打开会话上的搜索结果：不含连接身份，由 [`assemble_search_report`] 补上。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EngineSearchResult {
    pub hits: Vec<CatalogHit>,
    pub truncated: Vec<TruncatedScope>,
    pub failures: Vec<SearchFailure>,
    pub unsearched: Vec<UnsearchedScope>,
    /// 实际搜索过的库：元数据计数/查询成功执行的库；没搜成的库只进 `failures`，不计入这里。
    pub databases: Vec<String>,
    /// 本次搜索覆盖到的对象种类。
    pub kinds: Vec<ObjectKind>,
}

impl EngineSearchResult {
    /// 整条连接搜索失败：给定失败范围与类别，不产生命中。
    pub fn failed(failure: SearchFailure) -> Self {
        Self {
            failures: vec![failure],
            ..Self::default()
        }
    }
}

/// 这条连接本轮是否搜索了。
#[derive(Debug, Clone, PartialEq)]
pub enum ConnectionSearchOutcome {
    /// 没有可用的已连接会话（连接未连上）：搜索不自动连接，记录原因。
    NotSearched(UnsearchedReason),
    /// 在已打开的会话上搜索完（可能带截断、失败与未搜范围）。
    Searched(EngineSearchResult),
}

/// 本轮搜索里一条连接的输入：身份、引擎与搜索结果。
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectionSearchPart {
    pub connection_id: String,
    pub connection: String,
    pub engine: Engine,
    pub outcome: ConnectionSearchOutcome,
}

impl ConnectionSearchPart {
    pub fn searched(
        connection_id: &str,
        connection: &str,
        engine: Engine,
        result: EngineSearchResult,
    ) -> Self {
        Self {
            connection_id: connection_id.to_owned(),
            connection: connection.to_owned(),
            engine,
            outcome: ConnectionSearchOutcome::Searched(result),
        }
    }

    pub fn not_searched(
        connection_id: &str,
        connection: &str,
        engine: Engine,
        reason: UnsearchedReason,
    ) -> Self {
        Self {
            connection_id: connection_id.to_owned(),
            connection: connection.to_owned(),
            engine,
            outcome: ConnectionSearchOutcome::NotSearched(reason),
        }
    }
}

/// 没有搜索的连接及原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsearchedConnection {
    pub connection_id: String,
    pub connection: String,
    pub engine: Engine,
    pub reason: UnsearchedReason,
}

/// 一条连接在本轮搜索里的报告：是否搜索、命中数、截断、失败与未搜范围。
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectionReport {
    pub connection_id: String,
    pub connection: String,
    pub engine: Engine,
    /// 是否真的在这条连接的会话上搜索过。
    pub searched: bool,
    /// 给出的命中数。
    pub hits: usize,
    /// 实际搜索过的库（计数/查询成功执行的库；失败的范围在 `failures`）。
    pub databases: Vec<String>,
    pub truncated: Vec<TruncatedScope>,
    pub failures: Vec<SearchFailure>,
    pub unsearched: Vec<UnsearchedScope>,
    pub kinds: Vec<ObjectKind>,
}

/// 覆盖报告的汇总：已搜/未搜连接、截断与失败计数、覆盖的对象种类。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchCoverage {
    /// 实际搜索过的连接 id。
    pub searched_connections: Vec<String>,
    /// 没有搜索的连接及原因（未连接连接、不在对象搜索范围的引擎）。
    pub unsearched_connections: Vec<UnsearchedConnection>,
    /// 有命中被截断的范围数。
    pub truncated: usize,
    /// 逐范围失败数。
    pub failures: usize,
    /// 覆盖到的对象种类（已搜连接的并集，按首次出现去重）。
    pub kinds: Vec<ObjectKind>,
    /// 覆盖是否完整：至少搜索了一条连接，且没有未搜连接/未搜范围缺口、截断与失败。
    pub complete: bool,
}

/// 搜索响应的状态。只有覆盖完整、没有失败/截断/未搜范围时，没有命中才是确实的无匹配。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchStatus {
    /// 检索词为空：没有发起搜索，也不是无匹配。
    Idle,
    /// 覆盖完整且有命中。
    Complete,
    /// 覆盖完整且确实没有命中。
    NoMatch,
    /// 覆盖不完整，且已有部分命中。
    Partial,
    /// 覆盖不完整且没有命中：不能显示为无匹配。
    Incomplete,
}

/// 一次对象与列搜索的完整响应。
#[derive(Debug, Clone, PartialEq)]
pub struct SearchReport {
    pub query: String,
    pub hits: Vec<SearchHit>,
    pub connections: Vec<ConnectionReport>,
    pub coverage: SearchCoverage,
    pub status: SearchStatus,
}

impl SearchReport {
    /// 是否为确实的无匹配：只有覆盖完整且没有任何命中。
    pub fn no_match(&self) -> bool {
        self.status == SearchStatus::NoMatch
    }
}

/// 引擎是否在对象搜索范围内：关系型引擎在内；键值、文档引擎不在。
pub fn engine_in_scope(engine: Engine) -> bool {
    engine.is_relational()
}

/// 在一条已经打开的会话上执行对象与列搜索（不新开连接、不改业务会话、不执行写操作）。
/// 检索词为空时不查询；不在对象搜索范围的引擎如实报告未搜索。
pub async fn search_session(
    session: &CatalogSession,
    engine: Engine,
    request: &SearchRequest,
) -> EngineSearchResult {
    let query = request.trimmed();
    if query.is_empty() {
        return EngineSearchResult::default();
    }
    if !engine_in_scope(engine) {
        return EngineSearchResult {
            unsearched: vec![UnsearchedScope::unsupported_engine()],
            ..EngineSearchResult::default()
        };
    }
    let pattern = like_pattern(query);
    crate::adapters::catalog::search_entries(session, engine, &pattern).await
}

/// 展开一个被截断的范围：同样的检索词，从 `offset` 起再取 `limit` 条（0 用每库默认名额）。
pub async fn search_session_more(
    session: &CatalogSession,
    engine: Engine,
    request: &SearchRequest,
    database: &str,
    offset: usize,
    limit: usize,
) -> EngineSearchResult {
    let query = request.trimmed();
    if query.is_empty() {
        return EngineSearchResult::default();
    }
    if !engine_in_scope(engine) {
        return EngineSearchResult {
            unsearched: vec![UnsearchedScope::unsupported_engine()],
            ..EngineSearchResult::default()
        };
    }
    let limit = if limit == 0 { SEARCH_PER_DATABASE } else { limit };
    let pattern = like_pattern(query);
    crate::adapters::catalog::search_entries_more(session, engine, &pattern, database, offset, limit).await
}

/// 组装一次完整搜索的响应：按连接补上连接身份、汇总命中与覆盖报告，并判定状态。
///
/// 覆盖不完整（有未搜连接/未搜范围缺口、截断或失败）时不会产生无匹配结论：
/// 未连接的连接、Redis/Mongo 等不在对象搜索范围的引擎都进入未搜报告，不静默跳过。
pub fn assemble_search_report(
    query: &str,
    parts: Vec<ConnectionSearchPart>,
) -> SearchReport {
    let trimmed = query.trim().to_owned();
    let mut hits: Vec<SearchHit> = Vec::new();
    let mut connections: Vec<ConnectionReport> = Vec::new();
    let mut searched_connections: Vec<String> = Vec::new();
    let mut unsearched_connections: Vec<UnsearchedConnection> = Vec::new();
    let mut kinds: Vec<ObjectKind> = Vec::new();
    let mut truncated_total = 0usize;
    let mut failure_total = 0usize;
    let mut gap = false;

    for part in parts {
        let ConnectionSearchPart {
            connection_id,
            connection,
            engine,
            outcome,
        } = part;
        // 非关系型引擎不在对象搜索范围内：不论调用方交来什么，都按未搜索报告。
        let outcome = if engine_in_scope(engine) {
            outcome
        } else {
            ConnectionSearchOutcome::NotSearched(UnsearchedReason::UnsupportedEngine)
        };
        match outcome {
            ConnectionSearchOutcome::NotSearched(reason) => {
                if reason.blocks_no_match() {
                    gap = true;
                }
                unsearched_connections.push(UnsearchedConnection {
                    connection_id: connection_id.clone(),
                    connection: connection.clone(),
                    engine,
                    reason,
                });
                connections.push(ConnectionReport {
                    connection_id,
                    connection,
                    engine,
                    searched: false,
                    hits: 0,
                    databases: Vec::new(),
                    truncated: Vec::new(),
                    failures: Vec::new(),
                    unsearched: vec![UnsearchedScope {
                        database: String::new(),
                        scope: String::new(),
                        reason,
                    }],
                    kinds: Vec::new(),
                });
            }
            ConnectionSearchOutcome::Searched(result) => {
                searched_connections.push(connection_id.clone());
                let mut count = 0usize;
                for hit in result.hits {
                    hits.push(hit.into_search_hit(&connection_id, &connection));
                    count += 1;
                }
                for kind in &result.kinds {
                    if !kinds.contains(kind) {
                        kinds.push(*kind);
                    }
                }
                if !result.truncated.is_empty() || !result.failures.is_empty() {
                    gap = true;
                }
                if result
                    .unsearched
                    .iter()
                    .any(|scope| scope.reason.blocks_no_match())
                {
                    gap = true;
                }
                truncated_total += result.truncated.len();
                failure_total += result.failures.len();
                connections.push(ConnectionReport {
                    connection_id,
                    connection,
                    engine,
                    searched: true,
                    hits: count,
                    databases: result.databases,
                    truncated: result.truncated,
                    failures: result.failures,
                    unsearched: result.unsearched,
                    kinds: result.kinds,
                });
            }
        }
    }

    let complete = !gap && !searched_connections.is_empty();
    let status = if trimmed.is_empty() {
        SearchStatus::Idle
    } else if !complete {
        if hits.is_empty() {
            SearchStatus::Incomplete
        } else {
            SearchStatus::Partial
        }
    } else if hits.is_empty() {
        SearchStatus::NoMatch
    } else {
        SearchStatus::Complete
    };
    SearchReport {
        query: trimmed,
        hits,
        connections,
        coverage: SearchCoverage {
            searched_connections,
            unsearched_connections,
            truncated: truncated_total,
            failures: failure_total,
            kinds,
            complete,
        },
        status,
    }
}

/// 引擎返回的命中行统一是 9 个文本格：`(组, 库, 模式, 对象名, 类型, 签名/状态, 所属表, 列名, 列类型)`。
/// 组 0 = 对象命中，1 = 列命中（列名必须非空）。对象名或类型为空的行还原不出命中，返回 None，
/// 由调用方计入跳过的行并作为逐范围失败报告。
pub fn decode_hit_row(cells: &[String]) -> Option<CatalogHit> {
    let [group, database, schema, object, kind, signature, relation, column, data_type] = cells else {
        return None;
    };
    if object.is_empty() || kind.is_empty() {
        return None;
    }
    let object_kind = parse_kind(kind);
    if group == "1" {
        if column.is_empty() {
            return None;
        }
        Some(CatalogHit::Column {
            database: database.clone(),
            schema: schema.clone(),
            object: object.clone(),
            object_kind,
            column: column.clone(),
            data_type: data_type.clone(),
        })
    } else {
        Some(CatalogHit::Object {
            database: database.clone(),
            schema: schema.clone(),
            name: object.clone(),
            kind: object_kind,
            signature: signature.clone(),
            relation: relation.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::model::ObjectKind;

    fn object_result() -> EngineSearchResult {
        EngineSearchResult {
            hits: vec![CatalogHit::Object {
                database: "shop".to_owned(),
                schema: "public".to_owned(),
                name: "map_region".to_owned(),
                kind: ObjectKind::View,
                signature: String::new(),
                relation: String::new(),
            }],
            databases: vec!["shop".to_owned()],
            kinds: vec![ObjectKind::Table, ObjectKind::View],
            ..EngineSearchResult::default()
        }
    }

    #[test]
    fn decode_hit_row_maps_object_and_column_hits_with_scope_and_type() {
        let object = ["0", "shop", "public", "map_region", "view", "", "", "", ""].map(str::to_owned);
        let hit = decode_hit_row(&object).expect("object hit");
        let hit = hit.into_search_hit("c1", "Demo");
        assert_eq!(hit.object_name(), "map_region");
        assert_eq!(hit.kind(), ObjectKind::View);
        assert_eq!(hit.name(), "map_region");
        assert_eq!(hit.column(), None);
        assert_eq!(hit.scope().connection_id, "c1");
        assert_eq!(hit.path(), "Demo / shop / public / map_region");
        assert_eq!(hit.scope().path(), "Demo / shop / public");

        let column = ["1", "shop", "public", "map_region", "view", "", "", "map_id", "integer"].map(str::to_owned);
        let hit = decode_hit_row(&column).expect("column hit");
        let hit = hit.into_search_hit("c1", "Demo");
        assert_eq!(hit.object_name(), "map_region");
        assert_eq!(hit.kind(), ObjectKind::View);
        assert_eq!(hit.column(), Some("map_id"));
        assert_eq!(hit.name(), "map_id");
        assert_eq!(hit.path(), "Demo / shop / public / map_region / map_id");
        match hit {
            SearchHit::Column { data_type, .. } => assert_eq!(data_type, "integer"),
            SearchHit::Object { .. } => panic!("列命中不该成为对象命中"),
        }
    }

    #[test]
    fn decode_hit_row_drops_rows_without_identity() {
        let no_object = ["0", "shop", "", "", "table", "", "", "", ""].map(str::to_owned);
        assert!(decode_hit_row(&no_object).is_none());
        let no_kind = ["0", "shop", "", "map_a", "", "", "", "", ""].map(str::to_owned);
        assert!(decode_hit_row(&no_kind).is_none());
        let column_without_name = ["1", "shop", "", "map_a", "table", "", "", "", ""].map(str::to_owned);
        assert!(decode_hit_row(&column_without_name).is_none(), "列命中必须有列名");
        assert!(decode_hit_row(&["0".to_owned()]).is_none(), "格数不对的行还原不出命中");
    }

    #[test]
    fn hit_scope_path_skips_empty_segments() {
        let scope = HitScope::new("c1", "Demo", "main", "");
        assert_eq!(scope.path(), "Demo / main");
    }

    #[test]
    fn complete_coverage_with_hits_and_empty_result_are_distinguished() {
        let hit = assemble_search_report(
            "map",
            vec![ConnectionSearchPart::searched("c1", "Demo", Engine::Mysql, object_result())],
        );
        assert_eq!(hit.status, SearchStatus::Complete);
        assert!(hit.coverage.complete);
        assert!(!hit.no_match());
        assert_eq!(hit.hits.len(), 1);
        assert_eq!(hit.coverage.searched_connections, vec!["c1".to_owned()]);
        assert_eq!(hit.coverage.kinds, vec![ObjectKind::Table, ObjectKind::View]);
        assert_eq!(hit.connections[0].hits, 1);
        assert_eq!(hit.connections[0].databases, vec!["shop".to_owned()]);

        let empty = assemble_search_report(
            "map",
            vec![ConnectionSearchPart::searched("c1", "Demo", Engine::Mysql, EngineSearchResult::default())],
        );
        assert_eq!(empty.status, SearchStatus::NoMatch);
        assert!(empty.no_match());
        assert!(empty.coverage.complete);
    }

    #[test]
    fn gaps_in_coverage_never_become_no_match() {
        // 有命中但同时有未搜连接：部分结果，不能当作覆盖完整。
        let partial = assemble_search_report(
            "map",
            vec![
                ConnectionSearchPart::searched("c1", "Demo", Engine::Mysql, object_result()),
                ConnectionSearchPart::not_searched("c2", "Closed", Engine::Postgres, UnsearchedReason::NotConnected),
            ],
        );
        assert_eq!(partial.status, SearchStatus::Partial);
        assert!(!partial.coverage.complete);
        assert_eq!(partial.coverage.unsearched_connections.len(), 1);
        assert_eq!(partial.coverage.unsearched_connections[0].reason, UnsearchedReason::NotConnected);
        assert!(!partial.connections[1].searched);
        assert!(partial.connections[1].unsearched[0].reason.blocks_no_match());

        // 没有命中但有未搜连接：未覆盖，不是无匹配。
        let uncovered = assemble_search_report(
            "map",
            vec![ConnectionSearchPart::not_searched("c2", "Closed", Engine::Postgres, UnsearchedReason::NotConnected)],
        );
        assert_eq!(uncovered.status, SearchStatus::Incomplete);
        assert!(!uncovered.no_match());

        // Redis/Mongo 不在对象搜索范围：即使调用方给了“已搜索”，也按未搜索报告。
        let outside = assemble_search_report(
            "map",
            vec![ConnectionSearchPart::searched("c3", "Cache", Engine::Redis, EngineSearchResult::default())],
        );
        assert_eq!(outside.status, SearchStatus::Incomplete);
        assert!(outside.hits.is_empty());
        assert_eq!(outside.coverage.unsearched_connections[0].reason, UnsearchedReason::UnsupportedEngine);
        assert!(!outside.connections[0].searched);

        // 没有连接时也没有无匹配可言。
        let none = assemble_search_report("map", Vec::new());
        assert_eq!(none.status, SearchStatus::Incomplete);
        assert!(!none.coverage.complete);
    }

    #[test]
    fn truncation_and_failures_mark_partial_and_keep_scopes() {
        let mut result = object_result();
        result.truncated.push(TruncatedScope {
            database: "shop".to_owned(),
            fetched: 1,
            remaining: Some(4),
        });
        result.failures.push(SearchFailure::new(
            "shop_archive",
            SearchFailureKind::Permission,
            Some("SELECT command denied".to_owned()),
        ));
        result.unsearched.push(UnsearchedScope::system_database("mysql"));
        let report = assemble_search_report(
            "map",
            vec![ConnectionSearchPart::searched("c1", "Demo", Engine::Mysql, result)],
        );
        assert_eq!(report.status, SearchStatus::Partial);
        assert!(!report.coverage.complete);
        assert_eq!(report.coverage.truncated, 1);
        assert_eq!(report.coverage.failures, 1);
        let connection = &report.connections[0];
        assert_eq!(connection.truncated[0].fetched, 1);
        assert_eq!(connection.truncated[0].remaining, Some(4));
        assert_eq!(connection.failures[0].kind, SearchFailureKind::Permission);
        assert_eq!(connection.failures[0].raw.as_deref(), Some("SELECT command denied"));
    }

    #[test]
    fn system_scopes_are_reported_but_do_not_block_no_match() {
        let mut result = EngineSearchResult::default();
        result.unsearched.push(UnsearchedScope::system_database("mysql"));
        result.unsearched.push(UnsearchedScope::system_scope("main", "pg_catalog"));
        let report = assemble_search_report(
            "map",
            vec![ConnectionSearchPart::searched("c1", "Demo", Engine::Mysql, result)],
        );
        assert_eq!(report.connections[0].unsearched.len(), 2);
        assert!(report.coverage.complete);
        assert_eq!(report.status, SearchStatus::NoMatch, "系统范围按设计排除，不阻止确实的无匹配");

        // 但跨库未搜是缺口：同一库结构换成因跨库边界未搜，就不再是完整覆盖。
        let mut result = EngineSearchResult::default();
        result.unsearched.push(UnsearchedScope::cross_database("other"));
        let report = assemble_search_report(
            "map",
            vec![ConnectionSearchPart::searched("c1", "Demo", Engine::Postgres, result)],
        );
        assert!(!report.coverage.complete);
        assert_eq!(report.status, SearchStatus::Incomplete);
    }

    #[test]
    fn empty_query_is_idle_not_no_match() {
        let report = assemble_search_report(
            "   ",
            vec![ConnectionSearchPart::searched("c1", "Demo", Engine::Mysql, EngineSearchResult::default())],
        );
        assert_eq!(report.status, SearchStatus::Idle);
        assert!(!report.no_match());
        assert!(report.query.is_empty());
    }

    #[test]
    fn failure_kinds_keep_raw_text_separate_from_program_text() {
        let failure = SearchFailure::new("shop", SearchFailureKind::Unrecognized, Some("relation does not exist".to_owned()));
        assert_eq!(failure.database, "shop");
        assert_eq!(failure.raw.as_deref(), Some("relation does not exist"));
        let skipped = SearchFailure::undecodable("shop", 3);
        assert_eq!(skipped.kind, SearchFailureKind::Undecodable);
        assert_eq!(skipped.skipped, 3);
        assert!(skipped.raw.is_none());
    }
}
