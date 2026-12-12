//! 只读连接守卫（R1）。
//!
//! 六个写入落点（查询执行、网格提交与导入、结构/库级/对象树/对象编辑器、迁移目标端、Redis、MongoDB）
//! 在发出任何语句之前都过这里一次：连接被标记为只读时拦截；判定不出是否只读时同样拦截
//! （配置库打不开，或这个 id 根本不在配置库里），只有确认配置库里存在这条连接且没有开只读才放行。
//!
//! 拦截时不向服务器发送任何内容，也不改变已暂存的编辑：调用方把原因原样交回界面。
//! 文案走 i18n（[`crate::i18n::interface_locale`]），中英文都有。

use crate::connections::Service;
use crate::i18n::{fill, interface_locale, text, Locale};

/// 被守卫拦下的操作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operation {
    /// 查询窗口执行 SQL（含批量脚本与执行计划）。
    Query,
    /// 表数据网格提交与数据导入。
    GridCommit,
    /// 结构变更、库级管理、对象树危险操作与对象编辑器保存。
    Structure,
    /// 跨库迁移的目标端写入。
    Migrate,
    /// Redis 类型化写入口（键值编辑、TTL、删除、改名、批量、慢日志重置、CLIENT KILL、PUBLISH）。
    Redis,
    /// Redis 查询台里的任意命令。
    RedisConsole,
    /// MongoDB 文档增删改。
    Mongo,
}

impl Operation {
    fn key(self) -> &'static str {
        match self {
            Operation::Query => "guard.op.query",
            Operation::GridCommit => "guard.op.grid",
            Operation::Structure => "guard.op.structure",
            Operation::Migrate => "guard.op.migrate",
            Operation::Redis => "guard.op.redis",
            Operation::RedisConsole => "guard.op.redisConsole",
            Operation::Mongo => "guard.op.mongo",
        }
    }
}

/// 拦截的具体原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Reason {
    /// 连接配置里开了只读。
    ConnectionReadOnly,
    /// 判定不出：配置库打不开，或配置库里没有这条连接。
    Undetermined,
    /// 这批语句里的第 n 条（从 1 起）会写入或无法判定，整批拒绝。
    Statement(usize),
    /// Redis 命令不在只读命令白名单里。
    RedisCommand(String),
}

/// 一次拦截：哪个操作、因为什么。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReadOnly {
    pub operation: Operation,
    pub reason: Reason,
}

impl ReadOnly {
    /// 给界面看的原因，按当前界面语言。
    pub(crate) fn message(&self) -> String {
        self.message_in(interface_locale())
    }

    pub(crate) fn message_in(&self, locale: Locale) -> String {
        let operation = text(locale, self.operation.key());
        match &self.reason {
            Reason::ConnectionReadOnly => fill(&text(locale, "guard.readOnly.connection"), &[("op", &operation)]),
            Reason::Undetermined => fill(&text(locale, "guard.readOnly.undetermined"), &[("op", &operation)]),
            Reason::Statement(index) => fill(&text(locale, "guard.readOnly.statement"), &[("n", &index.to_string())]),
            Reason::RedisCommand(command) => fill(&text(locale, "guard.readOnly.redisCommand"), &[("command", command)]),
        }
    }
}

impl std::fmt::Display for ReadOnly {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

/// 这条连接在配置库里的只读状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// 配置库里确有这条连接，且没有开只读。
    Writable,
    /// 配置库里开了只读。
    ReadOnly,
    /// 判定不出（配置库打不开，或配置库里没有这条连接）。
    Undetermined,
}

/// 守卫等一次判定的时间上限。超时按「无法判定」拦截，绝不让界面或导入任务无限等配置库
/// （配置库被占用时 SQLite 会一直重试到自己的 busy 超时）。
const GUARD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// 守卫读配置库用的独立运行时：读取不占用业务运行时，也不和业务会话抢连接池。
fn guard_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("rillsql-guard")
            .enable_all()
            .build()
            .expect("守卫运行时")
    })
}

/// 已打开的配置库句柄（按路径缓存）。守卫每次判定只做一次按 id 的只读读取，
/// 不再每次重新打开配置库（建目录、建连接池、跑完整迁移）。数据导入逐行提交时尤其明显。
fn opened_stores() -> &'static std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, crate::connections::store::Store>> {
    static STORES: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, crate::connections::store::Store>>> =
        std::sync::OnceLock::new();
    STORES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

async fn store_for(path: &std::path::Path) -> Option<crate::connections::store::Store> {
    if let Some(store) = opened_stores().lock().ok().and_then(|cache| cache.get(path).cloned()) {
        return Some(store);
    }
    // 打开失败不缓存：配置库稍后建好或恢复后，下一次判定会重新尝试。
    let store = crate::connections::store::Store::open(path).await.ok()?;
    if let Ok(mut cache) = opened_stores().lock() {
        cache.insert(path.to_path_buf(), store.clone());
    }
    Some(store)
}

async fn state_at(path: &std::path::Path, connection_id: &str) -> State {
    let Some(store) = store_for(path).await else {
        return State::Undetermined;
    };
    match store.read_only(connection_id).await {
        Ok(Some(true)) => State::ReadOnly,
        Ok(Some(false)) => State::Writable,
        _ => State::Undetermined,
    }
}

/// 读配置库判定这条连接的只读状态。
///
/// 守卫必须在业务操作发出之前完成判定，而判定不能给执行链路加一段异步往返（查询执行在界面任务里
/// 发起，多一次等待就会把界面任务拖到下一帧之后）。所以这里把读取丢到守卫自己的运行时上，
/// 调用方同步等结果，最多等 [`GUARD_TIMEOUT`]：超时、配置库打不开、连接 id 不在配置库里都按
/// 「无法判定」拦截（不存在的 id 不能当成可写放行），只有确认存在且没有开只读的连接才放行。
pub(crate) fn state_sync(service: &Service, connection_id: &str) -> State {
    let (tx, rx) = std::sync::mpsc::channel();
    let path = service.config_path().to_path_buf();
    let id = connection_id.to_owned();
    guard_runtime().spawn(async move {
        let _ = tx.send(state_at(&path, &id).await);
    });
    rx.recv_timeout(GUARD_TIMEOUT).unwrap_or(State::Undetermined)
}

/// 发起查询执行前的只读状态：以配置库为准同步读一次。
///
/// 应用内改变只读状态的路径不都经过应用服务（profile 导入自己生成连接 id），所以守卫不只信界面快照：
/// 快照只用来画只读标识，写入是否放行每次都回读配置库。调用方（查询视图）在发起执行任务之前调用，
/// 所以不会给执行链路加一段等待。
pub(crate) fn state_for_run(service: &Service, connection_id: &str) -> State {
    state_sync(service, connection_id)
}

/// 按已知状态预检一批语句：整批都是只读语句时放行；含一条不可放行的语句就整批拒绝，
/// 并指出第一条被拦语句的序号（从 1 起）。Redis 查询台按命令白名单逐行看。
pub(crate) fn run_refusal(current: State, engine: &str, sql: &str) -> Option<ReadOnly> {
    if current == State::Writable {
        return None;
    }
    let reason = |blocked: Option<String>| match current {
        State::Undetermined => Reason::Undetermined,
        _ => match blocked {
            Some(command) => Reason::RedisCommand(command),
            None => Reason::Statement(1),
        },
    };
    if crate::adapters::query::workbench_named(engine) == Some(crate::adapters::Workbench::Redis) {
        return match crate::adapters::redis::exec::read_only_console_script(sql) {
            Ok(()) => None,
            Err(command) => Some(ReadOnly { operation: Operation::RedisConsole, reason: reason(Some(command)) }),
        };
    }
    let report = crate::query::split::split_sql(engine, sql);
    if report.refusal.is_some() || report.pieces.is_empty() {
        return None;
    }
    let blocked = report.pieces.iter().position(|piece| !crate::query::split::is_guarded_read_only(engine, &piece.text));
    blocked.map(|index| ReadOnly {
        operation: Operation::Query,
        reason: match current {
            State::Undetermined => Reason::Undetermined,
            _ => Reason::Statement(index + 1),
        },
    })
}

/// 这个操作整体会写入：连接只读或无法判定时拦截。
pub(crate) async fn ensure_writable(service: &Service, connection_id: &str, operation: Operation) -> Result<(), ReadOnly> {
    match state_sync(service, connection_id) {
        State::Writable => Ok(()),
        State::ReadOnly => Err(ReadOnly { operation, reason: Reason::ConnectionReadOnly }),
        State::Undetermined => Err(ReadOnly { operation, reason: Reason::Undetermined }),
    }
}

/// 按已知状态判断一条 Redis 命令是否放行：只读连接上只放行显式只读命令白名单里的命令，
/// 其余（含认不出的命令）一律拦截；判定不出是否只读时一律拦截。
pub(crate) fn redis_command_refusal(current: State, word: &str, args: &[String]) -> Option<ReadOnly> {
    match current {
        State::Writable => None,
        State::Undetermined => Some(ReadOnly { operation: Operation::Redis, reason: Reason::Undetermined }),
        State::ReadOnly => (!crate::adapters::redis::exec::read_only_invocation(word, args))
            .then(|| ReadOnly { operation: Operation::Redis, reason: Reason::RedisCommand(word.trim().to_ascii_uppercase()) }),
    }
}

/// Redis 任意命令：只读连接上只放行显式只读命令白名单里的命令，其余（含认不出的命令）一律拦截。
pub(crate) async fn ensure_redis_command_writable(
    service: &Service,
    connection_id: &str,
    word: &str,
    args: &[String],
) -> Result<(), ReadOnly> {
    match redis_command_refusal(state_sync(service, connection_id), word, args) {
        Some(refusal) => Err(refusal),
        None => Ok(()),
    }
}
