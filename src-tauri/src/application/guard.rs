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
const GUARD_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

/// 实际等待时间。产品就是上面的预算；测试构建放宽，几十个用例并行抢核时守卫线程排不上队不算「无法判定」。
/// 时间预算本身由 `reopening_while_the_app_writes_needs_no_write_lock` 按 2 秒检验。
const GUARD_TIMEOUT: std::time::Duration = if cfg!(test) { std::time::Duration::from_secs(30) } else { GUARD_BUDGET };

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

/// 配置库文件此刻的指纹：身份（设备与 inode；Windows 上没有稳定接口，留空）、长度、修改时间与文件头
/// 前 100 字节（SQLite 的变更计数器就在里头）。缓存里的句柄连同它打开时的指纹一起存：文件被删除、
/// 被另一份替换或被整体改写之后指纹对不上，旧句柄作废、下一次判定重新打开，不要求重启进程。
/// `head` 为 `None` 表示文件头此刻读不到（共享冲突、权限、文件正被重写）：内容无法确认，不当作文件变了。
#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    identity: Option<(u64, u64)>,
    len: u64,
    modified: Option<std::time::SystemTime>,
    head: Option<Vec<u8>>,
}

#[cfg(unix)]
fn file_identity(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_identity(_: &std::fs::Metadata) -> Option<(u64, u64)> {
    // Windows 的文件索引要 `windows_by_handle`（未稳定）；长度、修改时间与文件头已经够判断替换。
    None
}

/// 读不到元数据（文件不存在）时为 `None`：缓存里的句柄随之作废。
fn file_stamp(path: &std::path::Path) -> Option<FileStamp> {
    use std::io::Read;
    let meta = std::fs::metadata(path).ok()?;
    let head = std::fs::File::open(path).ok().and_then(|mut file| {
        let mut head = vec![0u8; 100];
        file.read(&mut head).ok().map(|read| {
            head.truncate(read);
            head
        })
    });
    Some(FileStamp { identity: file_identity(&meta), len: meta.len(), modified: meta.modified().ok(), head })
}

/// 缓存时的指纹与此刻的指纹是否说明「还是同一个文件」。
/// 身份、长度、修改时间任一不同就是确认被替换或改写；文件头有一边读不到时内容无法确认，
/// 只要身份、长度与修改时间没变就保留旧句柄，不做无谓的重开。
fn unchanged(cached: &FileStamp, now: &FileStamp) -> bool {
    if cached.identity != now.identity || cached.len != now.len || cached.modified != now.modified {
        return false;
    }
    match (&cached.head, &now.head) {
        (Some(cached), Some(now)) => cached == now,
        _ => true,
    }
}

/// 缓存里的一条：已打开的句柄，以及它打开时那个文件的指纹。
struct CachedStore {
    store: crate::connections::store::Store,
    stamp: Option<FileStamp>,
}

/// 已打开的配置库句柄（按路径缓存）。守卫每次判定只做一次按 id 的只读读取，
/// 不再每次重新打开配置库（建目录、建连接池、跑完整迁移）。数据导入逐行提交时尤其明显。
fn opened_stores() -> &'static std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, CachedStore>> {
    static STORES: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, CachedStore>>> =
        std::sync::OnceLock::new();
    STORES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 丢弃这条路径的缓存句柄（连同它的连接池）。文件被删除或替换、或者读句柄出错时调用。
fn forget_store(path: &std::path::Path) {
    if let Ok(mut cache) = opened_stores().lock() {
        cache.remove(path);
    }
}

#[cfg(test)]
fn store_opens() -> usize {
    STORE_OPENS.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(test)]
static STORE_OPENS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

async fn store_for(path: &std::path::Path) -> Option<crate::connections::store::Store> {
    let stamp = file_stamp(path);
    // 文件不存在（读不到元数据）或确认被替换/改写：旧句柄作废，重新打开。
    // 指纹读不到内容（文件头打不开）而身份、长度、修改时间都没变：保留旧句柄，不重开。
    let cached = opened_stores().lock().ok().and_then(|mut cache| match cache.get(path) {
        Some(entry) if matches!((&entry.stamp, &stamp), (Some(cached), Some(now)) if unchanged(cached, now)) => Some(entry.store.clone()),
        _ => {
            cache.remove(path);
            None
        }
    });
    if let Some(store) = cached {
        return Some(store);
    }
    // 只读打开：不建库、不迁移、不对配置库取写锁；文件不存在时打不开，按「无法判定」拦截。
    // 打开失败不缓存：配置库稍后恢复后，下一次判定会重新尝试。
    let store = crate::connections::store::Store::open_read_only(path).await.ok()?;
    #[cfg(test)]
    STORE_OPENS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if let Ok(mut cache) = opened_stores().lock() {
        cache.insert(path.to_path_buf(), CachedStore { store: store.clone(), stamp: file_stamp(path) });
    }
    Some(store)
}

async fn state_at(path: &std::path::Path, connection_id: &str) -> State {
    // 句柄读失败可能是它还指着被替换掉的旧文件：丢弃缓存重开一次再读；仍然失败按「无法判定」拦截。
    for _ in 0..2 {
        let Some(store) = store_for(path).await else {
            return State::Undetermined;
        };
        match store.read_only(connection_id).await {
            Ok(Some(true)) => return State::ReadOnly,
            Ok(Some(false)) => return State::Writable,
            // 配置库里没有这条连接：不能当成可写放行，也不值得为它重开一次。
            Ok(None) => return State::Undetermined,
            Err(_) => forget_store(path),
        }
    }
    State::Undetermined
}

/// 读配置库判定这条连接的只读状态。
///
/// 守卫必须在业务操作发出之前完成判定，而判定不能给执行链路加一段异步往返（查询执行在界面任务里
/// 发起，多一次等待就会把界面任务拖到下一帧之后）。所以这里把读取丢到守卫自己的运行时上，
/// 调用方同步等结果，最多等 [`GUARD_TIMEOUT`]：超时、配置库打不开、连接 id 不在配置库里都按
/// 「无法判定」拦截（不存在的 id 不能当成可写放行），只有确认存在且没有开只读的连接才放行。
///
/// 查询窗口在界面线程上、发起执行任务之前调用它（正常约 1 毫秒，配置库被占用时最多 2 秒）：
/// 把这次判定挪进执行任务会让查询视图这批用例偶发崩溃，所以刻意保留同步等待。
pub(crate) fn state_sync(service: &Service, connection_id: &str) -> State {
    let (tx, rx) = std::sync::mpsc::channel();
    let path = service.config_path().to_path_buf();
    let id = connection_id.to_owned();
    guard_runtime().spawn(async move {
        let _ = tx.send(state_at(&path, &id).await);
    });
    rx.recv_timeout(GUARD_TIMEOUT).unwrap_or(State::Undetermined)
}

/// 「实际执行分析」的前置判定（R6）：实际分析会真实执行语句，所以连接只读或判定不出是否只读时
/// 在发送任何语句之前本地拒绝；可写连接返回 None，行为不变（有后果的语句仍走现有风险确认）。
///
/// 查询窗口在视图里做这次判定（先看连接只读快照，快照没显示只读时再按配置库同步判定一次），
/// 拒绝时不弹风险确认、不发起执行。界面语言由调用方带进来（查询视图的界面语言可能与全局界面语言不同）。
pub(crate) fn analyze_refusal(current: State, locale: Locale) -> Option<String> {
    match current {
        State::Writable => None,
        State::ReadOnly => Some(text(locale, "query.plan.analyzeReadOnly")),
        State::Undetermined => Some(text(locale, "query.plan.analyzeReadOnlyUnknown")),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rillsql-guard-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("connections.sqlite")
    }

    /// 一份完整配置库的字节：只有一条 id 为 `c1` 的连接，只读开关按参数给。
    /// 用独立的连接池以 DELETE 日志写完再关闭，得到的就是一个自洽的单文件。
    fn config_bytes(read_only: bool) -> Vec<u8> {
        let path = temp_config("bytes");
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let options = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true)
                .journal_mode(sqlx::sqlite::SqliteJournalMode::Delete);
            let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect_with(options).await.unwrap();
            sqlx::query(
                "CREATE TABLE connections (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    engine TEXT NOT NULL,
                    env TEXT NOT NULL,
                    read_only INTEGER NOT NULL DEFAULT 0
                )",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("INSERT INTO connections (id, name, engine, env, read_only) VALUES ('c1', 'demo', 'sqlite', 'none', ?1)")
                .bind(i64::from(read_only))
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
        });
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        bytes
    }

    /// 把这个路径上的文件原地换成另一份内容。配置库的句柄可能还开着（Windows 上删不掉也改名不了），
    /// 所以主库文件重写、旁边的 `-wal`/`-shm` 清空：新句柄不会把旧库的日志套到新文件上。
    fn replace_file(path: &std::path::Path, bytes: &[u8]) {
        std::fs::write(path, bytes).unwrap();
        for suffix in ["-wal", "-shm"] {
            let side = std::path::PathBuf::from(format!("{}{suffix}", path.display()));
            if side.exists() {
                let file = std::fs::OpenOptions::new().write(true).truncate(true).open(&side).unwrap();
                drop(file);
            }
        }
    }

    #[test]
    fn a_replaced_config_store_is_reopened_and_the_new_config_decides() {
        let path = temp_config("replaced");
        std::fs::write(&path, config_bytes(false)).unwrap();
        let service = Service::new_for_test(path.clone());
        assert_eq!(state_sync(&service, "c1"), State::Writable, "替换前按旧配置放行");
        let opened = store_opens();

        replace_file(&path, &config_bytes(true));
        assert_eq!(state_sync(&service, "c1"), State::ReadOnly, "配置库被替换后要读到新配置，不要求重启进程");
        assert!(store_opens() > opened, "指纹变了必须丢弃缓存并重新打开句柄");

        // 再换回可写：同一个进程里同一个路径，判定跟着新文件走。
        replace_file(&path, &config_bytes(false));
        assert_eq!(state_sync(&service, "c1"), State::Writable);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_config_store_that_cannot_be_reopened_still_blocks() {
        let path = temp_config("reopen-fails");
        std::fs::write(&path, config_bytes(false)).unwrap();
        let service = Service::new_for_test(path.clone());
        assert_eq!(state_sync(&service, "c1"), State::Writable);

        // 换上去的不是配置库：缓存句柄作废后重开读不出配置，按「无法判定」拦截。
        replace_file(&path, b"not a database");
        assert_eq!(state_sync(&service, "c1"), State::Undetermined);
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let refusal = runtime.block_on(ensure_writable(&service, "c1", Operation::GridCommit)).expect_err("重开失败必须拦截");
        assert_eq!(refusal.reason, Reason::Undetermined);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn an_unreadable_store_and_an_unknown_id_still_block() {
        // 配置库打不开（这个路径是个目录）。
        let directory = temp_config("directory");
        std::fs::create_dir_all(&directory).unwrap();
        let blocked = Service::new_for_test(directory.clone());
        assert_eq!(state_sync(&blocked, "c1"), State::Undetermined);

        // 配置库打得开、但里面没有这条连接。
        let path = temp_config("unknown-id");
        std::fs::write(&path, config_bytes(false)).unwrap();
        let service = Service::new_for_test(path.clone());
        assert_eq!(state_sync(&service, "nobody"), State::Undetermined);
        assert_eq!(state_sync(&service, "c1"), State::Writable, "存在的可写连接照常放行");

        let _ = std::fs::remove_dir_all(&directory);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_missing_config_store_is_not_created_and_blocks() {
        let path = temp_config("missing");
        let service = Service::new_for_test(path.clone());
        assert_eq!(state_sync(&service, "c1"), State::Undetermined, "配置库不存在按无法判定拦截");
        assert!(!path.exists(), "守卫的只读判定不得在磁盘上新建配置库");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn reopening_while_the_app_writes_needs_no_write_lock() {
        let path = temp_config("busy");
        std::fs::write(&path, config_bytes(false)).unwrap();
        let service = Service::new_for_test(path.clone());
        assert_eq!(state_sync(&service, "c1"), State::Writable);

        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        runtime.block_on(async {
            // 应用自己正持有写事务（导入逐行保存、每次写后的 checkpoint 都在这条路上）。
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path).create_if_missing(false))
                .await
                .unwrap();
            let mut conn = pool.acquire().await.unwrap();
            sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await.unwrap();
            sqlx::query("INSERT INTO connections (id, name, engine, env, read_only) VALUES ('busy', 'demo', 'sqlite', 'none', 0)")
                .execute(&mut *conn)
                .await
                .unwrap();

            // 缓存作废后重开：只读连接、不跑迁移，判定留在时间预算内，本可放行的操作不被拦。
            forget_store(&path);
            let started = std::time::Instant::now();
            let state = state_sync(&service, "c1");
            let elapsed = started.elapsed();
            assert_eq!(state, State::Writable, "重开不得去取写锁");
            assert!(elapsed < GUARD_BUDGET, "判定要留在守卫的时间预算内，实际 {elapsed:?}");

            sqlx::query("ROLLBACK").execute(&mut *conn).await.unwrap();
            drop(conn);
            pool.close().await;
        });

        // 重开没有跑迁移：表结构与守卫读之前一样（迁移会补出 position 列）。
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path).read_only(true))
                .await
                .unwrap();
            let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('connections')").fetch_all(&pool).await.unwrap();
            assert!(!columns.iter().any(|name| name == "position"), "守卫重开不得对配置库执行迁移：{columns:?}");
            pool.close().await;
        });
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// 「实际执行分析」的前置判定只看连接状态：可写放行，只读与无法判定各自给出原因，中英文都有。
    #[test]
    fn analyze_is_refused_unless_the_connection_is_writable() {
        assert_eq!(analyze_refusal(State::Writable, Locale::ZhCn), None);
        assert_eq!(analyze_refusal(State::Writable, Locale::En), None);
        assert_eq!(
            analyze_refusal(State::ReadOnly, Locale::ZhCn).as_deref(),
            Some(text(Locale::ZhCn, "query.plan.analyzeReadOnly").as_str())
        );
        assert_eq!(
            analyze_refusal(State::ReadOnly, Locale::En).as_deref(),
            Some(text(Locale::En, "query.plan.analyzeReadOnly").as_str())
        );
        assert_eq!(
            analyze_refusal(State::Undetermined, Locale::ZhCn).as_deref(),
            Some(text(Locale::ZhCn, "query.plan.analyzeReadOnlyUnknown").as_str())
        );
        assert_eq!(
            analyze_refusal(State::Undetermined, Locale::En).as_deref(),
            Some(text(Locale::En, "query.plan.analyzeReadOnlyUnknown").as_str())
        );
        let en = analyze_refusal(State::ReadOnly, Locale::En).expect("只读要拒绝");
        assert!(!crate::ddl::english::has_cjk(&en), "{en}");
    }

    #[test]
    fn an_unreadable_file_head_does_not_invalidate_the_cached_handle() {
        let base = FileStamp { identity: Some((1, 2)), len: 10, modified: None, head: Some(vec![1, 2, 3]) };
        let unreadable = FileStamp { head: None, ..base.clone() };
        assert!(unchanged(&base, &unreadable), "读不到文件头时保留旧句柄，不重开");
        assert!(unchanged(&base, &base), "同一个文件不重开");
        assert!(!unchanged(&base, &FileStamp { len: 11, ..base.clone() }), "长度变了：确认被改写");
        assert!(!unchanged(&base, &FileStamp { identity: Some((1, 3)), ..base.clone() }), "身份变了：确认被替换");
        assert!(!unchanged(&base, &FileStamp { head: Some(vec![9, 9, 9]), ..base.clone() }), "文件头变了：确认被改写");
    }
}
