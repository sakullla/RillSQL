//! Redis 能力的类型化入口。确认、会话和健康标记不依赖 Tauri command。

pub use super::write_error::WriteError;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::connections::{Service, SessionHealth};
use serde::Serialize;

use crate::adapters::redis::batch::{self, BatchOp, BatchProgress};
use crate::adapters::redis::conn::{dropped, NodeTarget, RedisConn, RedisHandle, Topology};
use crate::adapters::redis::diag::{self, BigKeyEvent, ClientInfo, InfoSection, PubSubMessage, SlowEntry};
use crate::adapters::redis::exec::{self, RespReply};
use crate::adapters::redis::keys::{self, RedisKeyDetail, RedisMutation, ScanPage, ValuePage};
use crate::adapters::redis::keyspace::KeyspacePrefs;
use crate::adapters::redis::scan::{self, ScanEvent, ScanOptions, ScanResume};
use crate::adapters::redis::transactions::{TxView, BREAKS_TRANSACTION, TRANSACTION_COMMANDS};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TtlOutcome {
    pub applied: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteOutcome {
    pub deleted: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameOutcome {
    pub renamed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyspaceDb {
    pub db: u8,
    pub keys: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecOutcome {
    pub command: String,
    pub reply: RespReply,
    /// 服务器只是把它排进了事务，还没有执行。
    pub queued: bool,
}

/// 命令已经发出之后的错误。
fn sent(err: &redis::RedisError) -> WriteError {
    if err.is_io_error() { WriteError::Unknown(err.to_string()) } else { WriteError::Failed(err.to_string()) }
}

const NOT_OPEN: &str = "这条连接还没有打开，无法浏览键空间。";

/// IO 错误记为疑似断线，交给探活。
fn note_io(health: &SessionHealth, err: &redis::RedisError) {
    if matches!(err.kind(), redis::ErrorKind::IoError) {
        health.note_disconnect();
    }
}

fn handle(service: &Service, connection_id: &str) -> Result<(RedisHandle, Arc<SessionHealth>), String> {
    service.redis_handle(connection_id).ok_or_else(|| NOT_OPEN.to_owned())
}

/// R1：类型化写入口在只读连接上一律拦截（这些入口本身就是写操作），不向 Redis 发送任何命令。
///
/// 连接没打开时本来就不会发出任何命令：先让既有的「还没有打开」原因生效，再过守卫。
async fn ensure_writable(service: &Service, connection_id: &str) -> Result<(), String> {
    if service.redis_handle(connection_id).is_none() {
        return Ok(());
    }
    crate::application::guard::ensure_writable(service, connection_id, crate::application::guard::Operation::Redis)
        .await
        .map_err(|refusal| refusal.message())
}

/// 按库扫描的目标。
async fn scan_targets(handle: &RedisHandle, health: &SessionHealth, db: u8) -> Result<Vec<NodeTarget>, String> {
    handle.scan_targets(db).await.map_err(|err| {
        note_io(health, &err);
        crate::error_text::chain(&err)
    })
}

/// 诊断写入的目标：指定节点（集群），或全部节点（空串）。单机的主连接先确认还活着。
async fn targets_for_write(handle: &RedisHandle, health: &SessionHealth, node: &str) -> Result<Vec<NodeTarget>, String> {
    let outcome = match handle.server_for_write().await {
        Ok(_) => node_targets(handle, node).await,
        Err(err) => Err(err),
    };
    outcome.map_err(|err| {
        note_io(health, &err);
        crate::error_text::chain(&err)
    })
}

async fn node_targets(handle: &RedisHandle, node: &str) -> redis::RedisResult<Vec<NodeTarget>> {
    if node.trim().is_empty() { handle.node_targets().await } else { handle.node_target(node).await.map(|target| vec![target]) }
}

/// 与库无关的读取：走主连接或各节点的直连。断线时换掉主连接再读一次。
async fn read_nodes<T, F, Fut>(service: &Service, connection_id: &str, node: &str, run: F) -> Result<T, String>
where
    F: Fn(RedisHandle, Vec<NodeTarget>) -> Fut,
    Fut: std::future::Future<Output = Result<T, redis::RedisError>>,
{
    let (handle, health) = handle(service, connection_id)?;
    let read = || async {
        let targets = node_targets(&handle, node).await?;
        run(handle.clone(), targets).await
    };
    let outcome = match read().await {
        Err(err) if dropped(&err) => match handle.renew_server().await {
            Ok(()) => read().await,
            Err(err) => Err(err),
        },
        settled => settled,
    };
    outcome.map_err(|err| {
        note_io(&health, &err);
        crate::error_text::chain(&err)
    })
}

/// 在指定库上读。断线时丢掉旧连接，重新建立并切库后自动再读一次；只用于没有副作用的命令。
async fn read_in<T, F, Fut>(service: &Service, connection_id: &str, db: u8, run: F) -> Result<T, String>
where
    F: Fn(RedisConn) -> Fut,
    Fut: std::future::Future<Output = Result<T, redis::RedisError>>,
{
    let (handle, health) = handle(service, connection_id)?;
    read_again(&handle, &health, db, run).await.map_err(|err| err.to_string())
}

async fn read_again<T, F, Fut>(handle: &RedisHandle, health: &SessionHealth, db: u8, run: F) -> Result<T, redis::RedisError>
where
    F: Fn(RedisConn) -> Fut,
    Fut: std::future::Future<Output = Result<T, redis::RedisError>>,
{
    let read = || async { run(handle.db(db).await?).await };
    let outcome = match read().await {
        Err(err) if dropped(&err) => {
            handle.discard(db);
            read().await
        }
        settled => settled,
    };
    if let Err(err) = &outcome {
        note_io(health, err);
        if err.is_io_error() {
            handle.discard(db);
        }
    }
    outcome
}

/// 在指定库上写。连接建不起来就是没有发出；发出之后断开则结果未知，不重发也不换连接。
async fn write_in<T, F, Fut>(service: &Service, connection_id: &str, db: u8, run: F) -> Result<T, WriteError>
where
    F: FnOnce(RedisConn) -> Fut,
    Fut: std::future::Future<Output = Result<T, redis::RedisError>>,
{
    let (handle, health) = handle(service, connection_id)?;
    let conn = handle.db_for_write(db).await.map_err(|err| {
        note_io(&health, &err);
        WriteError::Failed(err.to_string())
    })?;
    run(conn).await.map_err(|err| {
        note_io(&health, &err);
        if err.is_io_error() {
            handle.discard(db);
        }
        sent(&err)
    })
}

pub async fn scan_keys(service: &Service, connection_id: &str, db: u8, cursor: Option<u64>, pattern: Option<String>, count: Option<usize>) -> Result<ScanPage, String> {
    let cursor = cursor.unwrap_or(0);
    let count = count.unwrap_or(keys::DEFAULT_SCAN_COUNT);
    read_in(service, connection_id, db, |mut conn| {
        let pattern = pattern.clone();
        async move { keys::scan_keys(&mut conn, cursor, pattern.as_deref(), count).await }
    })
    .await
}

pub async fn read_key(service: &Service, connection_id: &str, db: u8, key: String) -> Result<RedisKeyDetail, String> {
    read_in(service, connection_id, db, |mut conn| {
        let key = key.clone();
        async move { keys::read_key(&mut conn, &key).await }
    })
    .await
}

pub async fn set_ttl(service: &Service, connection_id: &str, db: u8, key: String, seconds: Option<i64>, confirmed: bool) -> Result<TtlOutcome, WriteError> {
    let applied = mutate(service, connection_id, db, RedisMutation::SetTtl { key, seconds }, confirmed).await?;
    Ok(TtlOutcome { applied })
}

/// 类型化写入口。未确认时在取会话之前拒绝，不会向 Redis 发送写命令。
pub async fn mutate(service: &Service, connection_id: &str, db: u8, mutation: RedisMutation, confirmed: bool) -> Result<i64, WriteError> {
    keys::prepare_mutation(&mutation, confirmed)?;
    ensure_writable(service, connection_id).await?;
    let outcome = write_in(service, connection_id, db, move |mut conn| async move {
        match keys::apply_mutation(&mut conn, &mutation, confirmed).await {
            Err(keys::MutationFault::Io(err)) => Err(err),
            other => Ok(other),
        }
    })
    .await?;
    outcome.map_err(|fault| WriteError::Failed(fault.to_string()))
}

/// 带核对的写回：确认之后、写入之前再读一次当前值，指纹与读取时不一致就不写（返回 `Ok(None)`）。
/// 确认框开着的时候别人改了值，这里会拦下；剩下的窗口只有这一次读与写之间的一次往返。
#[allow(clippy::too_many_arguments)]
pub async fn mutate_unchanged(
    service: &Service,
    connection_id: &str,
    db: u8,
    mutation: RedisMutation,
    probe: keys::ValueProbe,
    expected: u64,
    confirmed: bool,
) -> Result<Option<i64>, WriteError> {
    keys::prepare_mutation(&mutation, confirmed)?;
    let current = probe_value(service, connection_id, db, probe).await?;
    if keys::value_fingerprint(current.as_deref()) != expected {
        return Ok(None);
    }
    mutate(service, connection_id, db, mutation, confirmed).await.map(Some)
}

pub async fn delete_keys(service: &Service, connection_id: &str, db: u8, keys: Vec<String>, confirmed: bool) -> Result<DeleteOutcome, WriteError> {
    keys::require_delete(&keys, confirmed)?;
    ensure_writable(service, connection_id).await?;
    let deleted = write_in(service, connection_id, db, move |mut conn| async move { keys::delete_keys(&mut conn, &keys).await }).await?;
    Ok(DeleteOutcome { deleted })
}

pub async fn rename_key(service: &Service, connection_id: &str, db: u8, from: String, to: String, confirmed: bool) -> Result<RenameOutcome, WriteError> {
    keys::require_rename(&from, &to, confirmed)?;
    ensure_writable(service, connection_id).await?;
    write_in(service, connection_id, db, move |mut conn| async move { keys::rename_key(&mut conn, &from, &to).await }).await?;
    Ok(RenameOutcome { renamed: true })
}

/// 执行后会留下连接状态的命令：换用户、协议、回复方式、订阅，以及把当前库改回 0 的 RESET。
/// 单独开一条连接执行，用完就丢，状态不会带给同一个库的其他命令。
///
/// 脚本也在这里：Redis 2.8.12 起脚本里的 SELECT 只在脚本内有效，更早的版本会把库留在调用它的连接上。
/// 会阻塞的命令也单独开：它等待期间，同一条连接上别的标签的命令都排在后面。
const ISOLATED_COMMANDS: &[&str] = &[
    "RESET", "HELLO", "AUTH", "CLIENT", "READONLY", "READWRITE", "MONITOR", "SUBSCRIBE", "PSUBSCRIBE", "SSUBSCRIBE", "UNSUBSCRIBE", "PUNSUBSCRIBE",
    "SUNSUBSCRIBE", "EVAL", "EVALSHA", "EVAL_RO", "EVALSHA_RO", "FCALL", "FCALL_RO", "BLPOP", "BRPOP", "BLMOVE", "BRPOPLPUSH", "BLMPOP", "BZPOPMIN",
    "BZPOPMAX", "BZMPOP", "XREAD", "XREADGROUP",
];

/// 会一直等到有数据或超时的命令，和它要等的第一个键。不带 BLOCK 的 XREAD 立即返回，不算。
fn waits_on<'a>(head: &str, args: &'a [String]) -> Option<&'a str> {
    let streams = |from: usize| {
        let options = args.get(from..)?;
        let at = options.iter().position(|arg| arg.eq_ignore_ascii_case("STREAMS"))?;
        options[..at].iter().any(|arg| arg.eq_ignore_ascii_case("BLOCK")).then(|| options.get(at + 1))?
    };
    match head {
        "BLPOP" | "BRPOP" | "BZPOPMIN" | "BZPOPMAX" | "BLMOVE" | "BRPOPLPUSH" => args.first(),
        // 超时、键数、键……
        "BLMPOP" | "BZMPOP" => args.get(2),
        "XREAD" => streams(0),
        // GROUP 组名 消费者：组名可能就叫 STREAMS。
        "XREADGROUP" => streams(3),
        _ => None,
    }
    .map(String::as_str)
}

/// 事务连接已经断开。
fn lost_text(queued: usize) -> String {
    format!("事务连接已断开，事务作废：排队的 {queued} 条命令没有执行，这一条也没有。先确认事务已结束，再继续。")
}

/// 放弃一个标签的事务：发 DISCARD（只有 WATCH 时是 UNWATCH）再放掉连接。
/// 连接断了或迟迟不回也算放弃：没有 EXEC 的队列随连接一起被服务器丢弃。没有打开的事务时返回 `None`。
/// EXEC 已经发出时不能放弃：它可能已经执行。
pub async fn discard_transaction(service: &Service, connection_id: &str, owner: &str) -> Result<Option<TxView>, String> {
    let book = service.redis_transactions();
    if book.view(connection_id, owner).is_some_and(|view| view.executing) {
        return Err("EXEC 已经发出，结果还没回来，这时不能放弃事务。".to_owned());
    }
    let Some((view, conn)) = book.take(connection_id, owner) else { return Ok(None) };
    if let Some(mut conn) = conn {
        let word = if view.multi { "DISCARD" } else { "UNWATCH" };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), redis::cmd(word).query_async::<redis::Value>(&mut conn)).await;
    }
    Ok(Some(view))
}

/// 会话已经断开之后，还等 EXEC 的回执多久。网络断得不干净时回执永远不会来，不能让标签一直关不掉。
const EXEC_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

/// 等 EXEC 的回执。会话还在就一直等；会话没有了再等 `grace`，仍没有就当断线，由调用方按结果未知处理。
async fn exec_receipt<T>(reply: impl std::future::Future<Output = redis::RedisResult<T>>, dropped: &tokio::sync::Notify, grace: std::time::Duration) -> redis::RedisResult<T> {
    tokio::pin!(reply);
    tokio::select! {
        biased;
        settled = &mut reply => return settled,
        () = dropped.notified() => {}
    }
    tokio::time::timeout(grace, reply)
        .await
        .unwrap_or_else(|_| Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "连接已断开，EXEC 的回执没有回来").into()))
}

/// 在标签自己的事务连接上执行。这里的命令不重发，也不会改到别的连接上执行。
async fn exec_in_transaction(
    service: &Service,
    health: &SessionHealth,
    held: crate::adapters::redis::transactions::Held,
    head: &str,
    word: String,
    args: &[String],
) -> Result<ExecOutcome, WriteError> {
    let book = service.redis_transactions();
    let crate::adapters::redis::transactions::Held { id, mut conn, view, dropped } = held;
    book.update(id, |view| view.executing = head == "EXEC");
    let sent = exec::run_command(&mut conn, &word, args);
    let settled = if head == "EXEC" { exec_receipt(sent, &dropped, EXEC_GRACE).await } else { sent.await };
    match settled {
        Ok(reply) => {
            let queued = view.multi && reply.kind == "status" && reply.text.as_deref() == Some("QUEUED");
            match head {
                "EXEC" | "DISCARD" | "RESET" => book.finish(id),
                "UNWATCH" if !view.multi => book.finish(id),
                "MULTI" => book.update(id, |view| view.multi = true),
                _ if queued => {
                    let line = std::iter::once(word.as_str()).chain(args.iter().map(String::as_str)).collect::<Vec<_>>().join(" ");
                    book.update(id, |view| view.queued.push(line));
                }
                _ => {}
            }
            Ok(ExecOutcome { command: word, reply, queued })
        }
        Err(err) if err.is_io_error() => {
            note_io(health, &err);
            if view.multi && head == "EXEC" {
                // 发出去了却没有回执：可能已经整批执行。
                book.finish(id);
                return Err(WriteError::Unknown(err.to_string()));
            }
            if view.multi && head == "DISCARD" {
                book.finish(id);
                return Err(WriteError::Failed("连接已断开。事务没有提交，排队的命令没有执行。".to_owned()));
            }
            book.lose(id);
            // 只有 WATCH 时命令是立即执行的：写入断在半路，结果未知。
            let direct = !view.multi && !TRANSACTION_COMMANDS.contains(&head) && !exec::read_only_invocation(&word, args);
            Err(if direct { WriteError::Unknown(err.to_string()) } else { WriteError::Failed(lost_text(view.queued.len())) })
        }
        Err(err) => {
            // EXEC 被服务器拒绝（EXECABORT）时事务已经结束。
            if view.multi && head == "EXEC" {
                book.finish(id);
            } else if view.multi && !matches!(head, "MULTI" | "WATCH") {
                book.update(id, |view| view.refused = true);
            }
            Err(WriteError::Failed(err.to_string()))
        }
    }
}

/// 控制台命令。`owner` 是发起它的标签（工作项加代次）：事务只归它，别的标签看不到也动不了。
/// `SELECT` 只确认能不能切过去：切库是标签的事，由调用方在成功后改自己的库。
pub async fn exec(service: &Service, connection_id: &str, owner: &str, db: u8, command: String, args: Vec<String>, confirmed: bool) -> Result<ExecOutcome, WriteError> {
    let word = command.trim().to_string();
    if word.is_empty() {
        return Err("请输入要执行的命令。".to_owned().into());
    }
    exec::guard_invocation(&word, &args, confirmed)?;
    // R1：只读连接上只放行显式只读命令白名单里的命令，其余（含认不出的命令）一律拦截。
    // 连接没打开时先让既有的「还没有打开」原因生效。
    if service.redis_handle(connection_id).is_some() {
        crate::application::guard::ensure_redis_command_writable(service, connection_id, &word, &args)
            .await
            .map_err(|refusal| refusal.message())?;
    }
    let (handle, health) = handle(service, connection_id)?;
    let (head, expanded) = exec::expand_command(&word, &args);
    let head = head.to_ascii_uppercase();
    if handle.is_cluster() {
        if let Some(reason) = crate::adapters::redis::console::cluster_refusal(&head, expanded.first().map(String::as_str)) {
            return Err(reason.into());
        }
        if let Some(message) = exec::crossslot_message(&head, &expanded) {
            return Err(message.into());
        }
    }
    let book = service.redis_transactions();
    let view = book.view(connection_id, owner);
    if let Some(view) = view.as_ref().filter(|view| view.lost) {
        return Err(lost_text(view.queued.len()).into());
    }
    if view.as_ref().is_some_and(|view| view.executing) {
        return Err("EXEC 已经发出，结果还没回来，这一条没有发送。".to_owned().into());
    }
    let fail = |err: redis::RedisError| {
        note_io(&health, &err);
        WriteError::Failed(err.to_string())
    };
    if head == "SELECT" && !handle.is_cluster() && expanded.len() == 1 {
        // 事务留在原来的库：换走之后 EXEC 会找不到它。
        if let Some(view) = &view {
            return Err(format!("{} 号库的事务还没有结束，先执行 EXEC 或 DISCARD 再切库。", view.db).into());
        }
        handle.select(&expanded[0]).await.map_err(fail)?;
        return Ok(ExecOutcome { command: word, reply: exec::classify_reply(&redis::Value::Okay), queued: false });
    }
    if let Some(held) = book.held(connection_id, owner) {
        if BREAKS_TRANSACTION.contains(&head.as_str()) {
            return Err(format!("事务进行中不能执行 {head}：它会改变这条连接的状态。先 EXEC 或 DISCARD。").into());
        }
        if held.view.db != db {
            return Err(format!("这个标签的事务在 {} 号库，先 EXEC 或 DISCARD。", held.view.db).into());
        }
        return exec_in_transaction(service, &health, held, &head, word, &args).await;
    }
    let single = !handle.is_cluster();
    if single && matches!(head.as_str(), "MULTI" | "WATCH") {
        if owner.is_empty() {
            return Err("事务要在一个打开的标签里开始。".to_owned().into());
        }
        let Some(opening) = book.opening_for(connection_id, owner) else {
            return Err("标签已关闭，事务没有开始。".to_owned().into());
        };
        let begun = async {
            let conn = handle.open_transaction(db).await?;
            let reply = exec::run_command(&mut RedisConn::Single(conn.clone()), &word, &args).await?;
            // 断开可能正好落在占号之前。
            if handle.is_closed() {
                return Err(std::io::Error::from(std::io::ErrorKind::NotConnected).into());
            }
            Ok((conn, reply))
        };
        // 没有成功就没有开始：连接随手放掉，不留登记。
        let (conn, reply) = begun.await.map_err(|err| {
            book.not_opened(opening);
            fail(err)
        })?;
        if !book.begin(opening, db, head == "MULTI", conn) {
            return Err("标签已关闭或连接已断开，事务没有开始。".to_owned().into());
        }
        return Ok(ExecOutcome { command: word, reply, queued: false });
    }
    let isolated = single && ISOLATED_COMMANDS.contains(&head.as_str());
    let outcome = if isolated {
        let mut conn = handle.pinned(db).await.map_err(fail)?;
        exec::run_command(&mut conn, &word, &args).await
    } else if let Some(key) = waits_on(&head, &expanded).filter(|_| handle.is_cluster()) {
        // 集群连接由所有标签共用：等待期间，发往同一个节点的命令都会排在后面。
        handle.wait_on_node(key, &exec::command(&word, &args)).await.map(|value| exec::classify_reply(&value))
    } else if exec::read_only_invocation(&word, &args) {
        let run = |mut conn: RedisConn| {
            let (word, args) = (word.clone(), args.clone());
            async move { exec::run_command(&mut conn, &word, &args).await }
        };
        let reply = read_again(&handle, &health, db, run).await.map_err(|err| WriteError::Failed(err.to_string()))?;
        return Ok(ExecOutcome { command: word, reply, queued: false });
    } else {
        let mut conn = handle.db_for_write(db).await.map_err(fail)?;
        exec::run_command(&mut conn, &word, &args).await
    };
    match outcome {
        Ok(reply) => Ok(ExecOutcome { command: word, reply, queued: false }),
        Err(err) => {
            note_io(&health, &err);
            if err.is_io_error() && !isolated {
                handle.discard(db);
            }
            Err(if exec::read_only_invocation(&word, &args) { WriteError::Failed(err.to_string()) } else { sent(&err) })
        }
    }
}

/// 解析 `INFO keyspace` 输出里的 `dbN:keys=K,...` 行。
pub fn parse_info_keyspace(info: &str) -> Vec<KeyspaceDb> {
    let mut list = Vec::new();
    for line in info.lines() {
        let trimmed = line.trim();
        let Some((db_part, stats)) = trimmed.split_once(':') else { continue };
        let Some(num) = db_part.strip_prefix("db") else { continue };
        let Ok(db) = num.parse::<u8>() else { continue };
        let mut count = 0u64;
        for pair in stats.split(',') {
            if let Some(val) = pair.trim().strip_prefix("keys=") {
                if let Ok(parsed) = val.parse::<u64>() {
                    count = parsed;
                }
            }
        }
        list.push(KeyspaceDb { db, keys: count });
    }
    list.sort_by_key(|item| item.db);
    list
}

/// 读取实例各逻辑库（db0–db15）的键数量统计。
pub async fn list_keyspaces(service: &Service, connection_id: &str) -> Result<Vec<KeyspaceDb>, String> {
    read_nodes(service, connection_id, "", |handle, targets| async move {
        if handle.is_cluster() {
            // 集群只有 0 号库：各主节点 DBSIZE 之和。
            let keys = scan::dbsize_total(&targets).await.unwrap_or(0);
            return Ok(vec![KeyspaceDb { db: 0, keys }]);
        }
        let info = redis::cmd("INFO").arg("keyspace").query_async::<String>(&mut handle.server()).await;
        match info {
            // 断线不能看成“没有键”；被 ACL 拒绝时按没有统计处理。
            Err(err) if err.is_io_error() => Err(err),
            info => Ok(parse_info_keyspace(&info.unwrap_or_default())),
        }
    })
    .await
}

/// 切换 Redis 会话当前逻辑库（SELECT db），并返回最新的键空间统计。
/// 确认这条连接能用这个库，并给出各库键数。别的标签与主连接都不受影响。
pub async fn select_db(service: &Service, connection_id: &str, db: u8) -> Result<Vec<KeyspaceDb>, String> {
    let (handle, health) = handle(service, connection_id)?;
    if handle.is_cluster() {
        if db != 0 {
            return Err("集群只有 0 号库。".to_owned());
        }
    } else {
        handle.select(&db.to_string()).await.map_err(|err| {
            note_io(&health, &err);
            err.to_string()
        })?;
    }
    list_keyspaces(service, connection_id).await
}

// ------------------------------------------------------------------ 拓扑与偏好

/// 当前拓扑（集群时重读节点表）。
pub async fn topology(service: &Service, connection_id: &str) -> Result<Topology, String> {
    let (handle, health) = handle(service, connection_id)?;
    handle.refresh_topology().await.map_err(|err| {
        note_io(&health, &err);
        crate::error_text::chain(&err)
    })
}

/// 本连接的键空间偏好（分隔符、模板规则、扫描参数）。读不到时用默认。
pub async fn load_prefs(service: &Service, connection_id: &str) -> KeyspacePrefs {
    let text = service.connection_prefs(connection_id, KeyspacePrefs::NS).await.ok().flatten();
    KeyspacePrefs::from_json(text.as_deref())
}

pub async fn save_prefs(service: &Service, connection_id: &str, prefs: &KeyspacePrefs) -> Result<(), String> {
    service.save_connection_prefs(connection_id, KeyspacePrefs::NS, &prefs.to_json()).await
}

/// 各主节点的键数（集群节点页）。
pub async fn node_key_counts(service: &Service, connection_id: &str) -> Result<Vec<(String, u64)>, String> {
    read_nodes(service, connection_id, "", |_, targets| async move {
        let mut out = Vec::new();
        for target in targets {
            let mut conn = target.conn.clone();
            let size: u64 = redis::cmd("DBSIZE").query_async(&mut conn).await.unwrap_or(0);
            out.push((target.addr, size));
        }
        Ok(out)
    })
    .await
}

// ------------------------------------------------------------------ 扫描与值

/// 后台全量扫描：逐节点连续 SCAN，事件经 `send` 交回；`send` 返回 false 表示接收方已不在，扫描就此停下。
pub async fn scan_keyspace(
    service: &Service,
    connection_id: &str,
    db: u8,
    resume: ScanResume,
    options: ScanOptions,
    cancel: Arc<AtomicBool>,
    send: impl Fn(ScanEvent) -> bool,
) {
    let (handle, health) = match handle(service, connection_id) {
        Ok(found) => found,
        Err(message) => {
            send(ScanEvent::Failed(message));
            send(ScanEvent::Finished { resume, cancelled: false, capped: false });
            return;
        }
    };
    let (mut resume, mut options) = (resume, options);
    // 断线时换好连接，从断开的游标接着扫，只换一次。
    for may_reopen in [true, false] {
        let targets = match scan_targets(&handle, &health, db).await {
            Ok(targets) => targets,
            Err(message) => {
                send(ScanEvent::Failed(message));
                send(ScanEvent::Finished { resume, cancelled: false, capped: false });
                return;
            }
        };
        let Some(broken) = scan::scan_keyspace(targets, resume, options.clone(), Arc::clone(&cancel), &send, may_reopen).await else { return };
        handle.discard(db);
        options.budget = options.budget.saturating_sub(broken.read);
        resume = broken.resume;
    }
}

/// 读当前值（写回前核对是否被别人改过）。
pub async fn probe_value(service: &Service, connection_id: &str, db: u8, probe: keys::ValueProbe) -> Result<Option<String>, String> {
    read_in(service, connection_id, db, |mut conn| {
        let probe = probe.clone();
        async move { keys::probe_value(&mut conn, &probe).await }
    })
    .await
}

/// 大字符串「加载全部」：GET 整个值。
pub async fn read_full_string(service: &Service, connection_id: &str, db: u8, key: String) -> Result<String, String> {
    read_in(service, connection_id, db, |mut conn| {
        let key = key.clone();
        async move { keys::read_full_string(&mut conn, &key).await }
    })
    .await
}

/// 读下一页值。
pub async fn read_page(service: &Service, connection_id: &str, db: u8, key: String, key_type: String, token: Option<String>) -> Result<ValuePage, String> {
    read_in(service, connection_id, db, |mut conn| {
        let (key, key_type, token) = (key.clone(), key_type.clone(), token.clone());
        async move { keys::read_page(&mut conn, &key, &key_type, token.as_deref(), keys::VALUE_PAGE_SIZE).await }
    })
    .await
}

/// 抽样 MEMORY USAGE。
pub async fn memory_samples(service: &Service, connection_id: &str, db: u8, keys: Vec<String>) -> Result<Vec<i64>, String> {
    read_in(service, connection_id, db, |mut conn| {
        let keys = keys.clone();
        async move { diag::memory_usage(&mut conn, &keys).await }
    })
    .await
}

/// 一次模板批量操作：发起时的逻辑库、键与操作。
#[derive(Debug, Clone)]
pub struct BatchRequest {
    pub db: u8,
    pub keys: Vec<String>,
    pub op: BatchOp,
}

/// 模板批量操作（UNLINK / EXPIRE / PERSIST）。未确认时在取会话之前拒绝。
///
/// `db` 是发起时的逻辑库：批量操作在一条固定于该库的独占连接上执行。
pub async fn batch(
    service: &Service,
    connection_id: &str,
    request: BatchRequest,
    confirmed: bool,
    cancel: Arc<AtomicBool>,
    send: impl Fn(BatchProgress) -> bool,
) -> Result<BatchProgress, WriteError> {
    let BatchRequest { db, keys, op } = request;
    batch::require_batch(&keys, op, confirmed)?;
    ensure_writable(service, connection_id).await?;
    let (handle, health) = handle(service, connection_id)?;
    let conn = handle.pinned(db).await.map_err(|err| {
        note_io(&health, &err);
        crate::error_text::chain(&err)
    })?;
    Ok(batch::run_batch(conn, keys, op, confirmed, cancel, send).await?)
}

// ------------------------------------------------------------------ 诊断

pub async fn slowlog(service: &Service, connection_id: &str, node: String, count: usize) -> Result<Vec<SlowEntry>, String> {
    read_nodes(service, connection_id, &node, |_, targets| async move { diag::slowlog(&targets, count).await }).await
}

pub async fn slowlog_reset(service: &Service, connection_id: &str, node: String, confirmed: bool) -> Result<(), WriteError> {
    exec::guard_invocation("SLOWLOG RESET", &[], confirmed)?;
    ensure_writable(service, connection_id).await?;
    let (handle, health) = handle(service, connection_id)?;
    let targets = targets_for_write(&handle, &health, &node).await?;
    diag::slowlog_reset(&targets).await.map_err(|err| sent(&err))
}

/// 单个节点的 INFO（空串 = 单机或第一个主节点）。
pub async fn info(service: &Service, connection_id: &str, node: String) -> Result<Vec<InfoSection>, String> {
    read_nodes(service, connection_id, &node, |_, targets| async move {
        match targets.first() {
            Some(target) => diag::info(target).await,
            None => Err(redis::RedisError::from((redis::ErrorKind::ClientError, "没有可读取的节点。"))),
        }
    })
    .await
}

pub async fn clients(service: &Service, connection_id: &str, node: String) -> Result<Vec<ClientInfo>, String> {
    read_nodes(service, connection_id, &node, |_, targets| async move { diag::clients(&targets).await }).await
}

pub async fn client_kill(service: &Service, connection_id: &str, node: String, client_id: String, confirmed: bool) -> Result<i64, WriteError> {
    exec::guard_invocation("CLIENT KILL", &[], confirmed)?;
    ensure_writable(service, connection_id).await?;
    let (handle, health) = handle(service, connection_id)?;
    let targets = targets_for_write(&handle, &health, &node).await?;
    let target = targets.first().ok_or_else(|| "没有可操作的节点。".to_owned())?;
    diag::client_kill(target, &client_id).await.map_err(|err| sent(&err))
}

pub async fn big_keys(
    service: &Service,
    connection_id: &str,
    db: u8,
    top: usize,
    with_memory: bool,
    cancel: Arc<AtomicBool>,
    send: impl Fn(BigKeyEvent) -> bool,
) {
    let found = match handle(service, connection_id) {
        Ok((handle, health)) => {
            // 扫描很长，先把空闲时断掉的连接换掉；建不起来由下一步报出原因。
            let _ = handle.db_for_write(db).await;
            scan_targets(&handle, &health, db).await
        }
        Err(message) => Err(message),
    };
    match found {
        Ok(targets) => diag::big_keys(targets, top, with_memory, cancel, send).await,
        Err(message) => {
            send(BigKeyEvent::Failed(message));
        }
    }
}

pub async fn publish(service: &Service, connection_id: &str, channel: String, message: String) -> Result<i64, WriteError> {
    ensure_writable(service, connection_id).await?;
    let (handle, health) = handle(service, connection_id)?;
    let mut conn = handle.server_for_write().await.map_err(|err| {
        note_io(&health, &err);
        WriteError::Failed(err.to_string())
    })?;
    diag::publish(&mut conn, &channel, &message).await.map_err(|err| {
        note_io(&health, &err);
        sent(&err)
    })
}

/// Pub/Sub：专用连接订阅频道/模式，直到取消或接收方不在。订阅成功后先发一条空频道的就绪事件。
pub async fn subscribe(
    service: &Service,
    connection_id: &str,
    channels: Vec<String>,
    cancel: Arc<AtomicBool>,
    send: impl Fn(Result<PubSubMessage, String>) -> bool,
) {
    use futures::StreamExt as _;
    let (handle, _) = match handle(service, connection_id) {
        Ok(found) => found,
        Err(message) => {
            send(Err(message));
            return;
        }
    };
    let mut pubsub = match handle.pubsub().await {
        Ok(pubsub) => pubsub,
        Err(err) => {
            send(Err(crate::error_text::chain(&err)));
            return;
        }
    };
    for channel in &channels {
        let outcome = if diag::is_pattern(channel) { pubsub.psubscribe(channel).await } else { pubsub.subscribe(channel).await };
        if let Err(err) = outcome {
            send(Err(crate::error_text::chain(&err)));
            return;
        }
    }
    if !send(Ok(PubSubMessage { channel: String::new(), pattern: None, payload: String::new() })) {
        return;
    }
    let mut stream = pubsub.on_message();
    loop {
        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        match tokio::time::timeout(std::time::Duration::from_millis(250), stream.next()).await {
            Ok(Some(msg)) => {
                let payload: String = msg.get_payload().unwrap_or_default();
                let pattern: Option<String> = msg.get_pattern().ok();
                if !send(Ok(PubSubMessage { channel: msg.get_channel_name().to_owned(), pattern, payload })) {
                    return;
                }
            }
            Ok(None) => {
                send(Err("订阅连接已断开。".to_owned()));
                return;
            }
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod receipt_tests {
    use super::{exec_receipt, waits_on};
    use std::time::Duration;

    fn on_runtime<T>(work: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(work)
    }

    #[test]
    fn a_receipt_that_never_comes_ends_as_a_dropped_connection() {
        let gone = tokio::sync::Notify::new();
        gone.notify_one();
        let silent = std::future::pending::<redis::RedisResult<()>>();
        let err = on_runtime(exec_receipt(silent, &gone, Duration::from_millis(1))).unwrap_err();
        assert!(err.is_io_error(), "按断线处理，才会标成结果未知：{err}");
    }

    #[test]
    fn a_receipt_still_counts_after_the_session_is_gone() {
        let gone = tokio::sync::Notify::new();
        gone.notify_one();
        let late = async {
            tokio::task::yield_now().await;
            Ok(7)
        };
        assert_eq!(on_runtime(exec_receipt(late, &gone, Duration::from_secs(30))).unwrap(), 7);
    }

    #[test]
    fn only_commands_that_wait_get_their_own_connection() {
        for (line, key) in [
            ("BLPOP a b 0", Some("a")),
            ("BRPOPLPUSH a b 0", Some("a")),
            ("BLMPOP 0 2 a b LEFT", Some("a")),
            ("XREAD COUNT 1 BLOCK 0 STREAMS a 0", Some("a")),
            ("XREADGROUP GROUP streams me BLOCK 0 streams a >", Some("a")),
            ("XREAD STREAMS a 0", None),
            ("XREADGROUP GROUP block streams STREAMS a >", None),
            ("XREAD BLOCK 0", None),
            ("BLPOP", None),
            ("LPOP a", None),
        ] {
            let mut words = line.split(' ').map(str::to_owned);
            let head = words.next().unwrap();
            let args: Vec<String> = words.collect();
            assert_eq!(waits_on(&head, &args), key, "{line}");
        }
    }
}
