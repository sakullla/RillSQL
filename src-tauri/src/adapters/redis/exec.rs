//! 命令执行通道：任意命令 + 参数，RESP 值结构化返回（status/int/bulk/array/nil 分类）。
//! 写删类命令必须有 confirmed 标记（前端二次确认后传递）；KEYS 全量扫描无条件禁用。

use serde::Serialize;

/// 命令风险分类：Blocked=无条件禁用；Dangerous=写删类需确认；Readonly=直通。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandRisk {
    Blocked,
    Dangerous,
    Readonly,
}

/// 无条件禁用的命令：KEYS 全量扫描会阻塞服务端，键浏览一律走 SCAN 分页。
pub const BLOCKED_COMMANDS: &[&str] = &["KEYS"];

/// 写删类命令（前端二次确认后才发 confirmed=true）。清单与前端 src/redis/danger.ts 保持一致。
pub const DANGEROUS_COMMANDS: &[&str] = &[
    // 键删除/清库
    "DEL", "UNLINK", "FLUSHDB", "FLUSHALL", "FLUSH", "SWAPDB", "SHUTDOWN",
    // 键改名/移动/覆盖
    "RENAME", "RENAMENX", "COPY", "MOVE", "MIGRATE", "RESTORE", "SORT", "GETDEL",
    // 过期
    "EXPIRE", "PEXPIRE", "EXPIREAT", "PEXPIREAT", "EXPIRETIME", "PERSIST",
    // string 写入
    "SET", "SETNX", "SETEX", "PSETEX", "SET_RANGE", "SETRANGE", "MSET", "MSETNX", "GETSET", "APPEND",
    "INCR", "INCRBY", "INCRBYFLOAT", "DECR", "DECRBY",
    // hash 写入
    "HSET", "HMSET", "HSETNX", "HDEL", "HINCRBY", "HINCRBYFLOAT",
    // list 写入
    "LPUSH", "RPUSH", "LPUSHX", "RPUSHX", "LPOP", "RPOP", "LREM", "LSET", "LINSERT", "LTRIM", "RPOPLPUSH", "LMOVE", "LMPOP", "BLPOP", "BRPOP",
    // set 写入
    "SADD", "SPOP", "SREM", "SMOVE", "SINTERSTORE", "SUNIONSTORE", "SDIFFSTORE", "SINTERCARD",
    // zset 写入
    "ZADD", "ZINCRBY", "ZREM", "ZPOPMIN", "ZPOPMAX", "ZREMRANGEBYRANK", "ZREMRANGEBYSCORE", "ZREMRANGEBYLEX", "ZMPOP", "BZPOPMIN", "BZPOPMAX",
    // stream 写入
    "XADD", "XDEL", "XTRIM", "XSETID",
    // 位图/几何/其它写入
    "SETBIT", "BITFIELD", "BITFIELD_RO", "GEOADD", "GEOSEARCHSTORE", "PFADD", "PFMERGE", "OBJECT_ENCONDING", "OBJECT_ENCODING",
    // 管理类
    "CONFIG_SET", "ACL_SETUSER", "ACL_DELUSER", "ACL_SAVE", "SCRIPT_FLUSH", "FUNCTION_FLUSH", "FUNCTION_DELETE", "FUNCTION_RESTORE", "CLIENT_KILL", "DEBUG",
    // 诊断与运维：清空统计/慢日志、改写配置、断开客户端、复制与集群拓扑变更
    "SLOWLOG_RESET", "CONFIG_RESETSTAT", "CONFIG_REWRITE", "LATENCY_RESET", "MEMORY_PURGE", "CLIENT_PAUSE", "CLIENT_NO_EVICT",
    "SCRIPT_KILL", "FUNCTION_KILL", "REPLICAOF", "SLAVEOF", "FAILOVER",
    "CLUSTER_RESET", "CLUSTER_FAILOVER", "CLUSTER_FORGET", "CLUSTER_FLUSHSLOTS", "CLUSTER_DELSLOTS", "CLUSTER_ADDSLOTS", "CLUSTER_SETSLOT",
    "CLUSTER_MEET", "CLUSTER_REPLICATE",
    // RedisJSON 写入
    "JSON.SET", "JSON.DEL", "JSON.FORGET", "JSON.CLEAR", "JSON.MERGE", "JSON.ARRAPPEND", "JSON.ARRINSERT", "JSON.ARRPOP", "JSON.NUMINCRBY", "JSON.STRAPPEND", "JSON.TOGGLE",
    // 事务/订阅会改变会话状态
    "MULTI", "EXEC", "DISCARD", "WATCH", "UNWATCH", "SELECT",
];

pub fn command_risk(word: &str) -> CommandRisk {
    let key = word.trim().to_ascii_uppercase().replace([' ', '-'], "_");
    if key.is_empty() {
        return CommandRisk::Readonly;
    }
    let head = key.split('_').next().unwrap_or("");
    if head == "KEYS" || BLOCKED_COMMANDS.contains(&key.as_str()) {
        return CommandRisk::Blocked;
    }
    if DANGEROUS_COMMANDS.contains(&key.as_str()) {
        return CommandRisk::Dangerous;
    }
    CommandRisk::Readonly
}

/// 只读连接上允许的命令（R1）。名字按 [`command_risk`] 同一规则规范化（大写、空格与连字符换成 `_`）。
///
/// 现有分级里没列出的命令默认 `Readonly`，只读连接不能沿用这个默认：认不出的命令可能写入。
/// 这里只收明确只读的命令，白名单之外一律拦截；带 STORE 之类写入选项的命令不收
/// （ZUNION/ZINTER/ZDIFF），现有确认分级里已列为写删类的命令也不收（由测试守住两表不相交）。
pub const READ_ONLY_COMMANDS: &[&str] = &[
    // 键与字符串读取
    "GET", "MGET", "STRLEN", "GETRANGE", "SUBSTR", "EXISTS", "TYPE", "TTL", "PTTL", "RANDOMKEY", "DBSIZE", "SCAN",
    "BITCOUNT", "BITPOS", "GETBIT",
    // hash
    "HGET", "HMGET", "HGETALL", "HKEYS", "HVALS", "HLEN", "HEXISTS", "HSTRLEN", "HRANDFIELD", "HSCAN",
    // list
    "LINDEX", "LLEN", "LPOS", "LRANGE",
    // set
    "SCARD", "SDIFF", "SINTER", "SUNION", "SISMEMBER", "SMISMEMBER", "SMEMBERS", "SRANDMEMBER", "SSCAN",
    // zset（不带 STORE 选项的写法）
    "ZCARD", "ZCOUNT", "ZLEXCOUNT", "ZMSCORE", "ZRANDMEMBER", "ZRANGE", "ZRANGEBYLEX", "ZRANGEBYSCORE", "ZRANK",
    "ZREVRANGE", "ZREVRANGEBYLEX", "ZREVRANGEBYSCORE", "ZREVRANK", "ZSCAN", "ZSCORE", "ZINTERCARD",
    // stream
    "XLEN", "XRANGE", "XREVRANGE", "XINFO_STREAM", "XINFO_GROUPS", "XINFO_CONSUMERS",
    // 地理与基数
    "GEOHASH", "GEOPOS", "GEODIST", "GEOSEARCH", "PFCOUNT",
    // RedisJSON 读取
    "JSON.GET", "JSON.MGET", "JSON.OBJKEYS", "JSON.OBJLEN", "JSON.ARRLEN", "JSON.STRLEN", "JSON.TYPE", "JSON.RESP",
    // 连接、诊断与拓扑
    "PING", "ECHO", "TIME", "INFO",
    "COMMAND", "COMMAND_COUNT", "COMMAND_INFO", "COMMAND_DOCS", "COMMAND_GETKEYS", "COMMAND_LIST",
    "CONFIG_GET", "CLIENT_LIST", "CLIENT_ID", "CLIENT_INFO", "CLIENT_GETNAME",
    "MEMORY_USAGE", "MEMORY_STATS", "MEMORY_DOCTOR",
    "SLOWLOG_GET", "SLOWLOG_LEN",
    "CLUSTER_INFO", "CLUSTER_NODES", "CLUSTER_SLOTS", "CLUSTER_SHARDS", "CLUSTER_KEYSLOT", "CLUSTER_COUNTKEYSINSLOT",
    "LATENCY_LATEST", "LATENCY_HISTORY", "LATENCY_DOCTOR", "LATENCY_GRAPH",
    "ACL_LIST", "ACL_WHOAMI", "ACL_CAT", "ACL_GETUSER", "ACL_USERS",
    "FUNCTION_LIST", "SCRIPT_EXISTS",
];

/// 子命令族：这些命令的写删与否取决于子命令，整条名字（`CONFIG GET`、`CLIENT KILL`）必须在白名单里，
/// 不能只凭第一个词放行。
const SUB_COMMAND_FAMILIES: &[&str] = &[
    "CONFIG", "CLIENT", "MEMORY", "SLOWLOG", "CLUSTER", "LATENCY", "XINFO", "ACL", "FUNCTION", "SCRIPT", "COMMAND",
];

fn normalized_command(word: &str) -> String {
    word.trim().to_ascii_uppercase().replace([' ', '-'], "_")
}

/// 这条调用是否落在只读白名单里。`word` 可以是单个命令，也可以是用户连着写出的双词命令（`CONFIG GET`）。
pub fn read_only_invocation(word: &str, args: &[String]) -> bool {
    let mut name = normalized_command(word);
    if name.is_empty() {
        return false;
    }
    let head = name.split('_').next().unwrap_or_default().to_owned();
    if SUB_COMMAND_FAMILIES.contains(&head.as_str()) && !name.contains('_') {
        if let Some(second) = args.first() {
            name = format!("{name}_{}", normalized_command(second));
        }
    }
    READ_ONLY_COMMANDS.contains(&name.as_str())
}

/// 查询台脚本是否整段只读：逐行按命令判定，返回第一条不可放行的命令。
/// 查询台把 `KEYS` 改写成游标 `SCAN`，那是读取，不拦。
pub fn read_only_console_script(script: &str) -> Result<(), String> {
    for line in script.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("--") {
            continue;
        }
        let tokens = console_tokens(trimmed);
        let Some(head) = tokens.first() else { continue };
        if head.eq_ignore_ascii_case("KEYS") {
            continue;
        }
        if !read_only_invocation(head, &tokens[1..]) {
            return Err(normalized_command(head));
        }
    }
    Ok(())
}

/// 查询台一行的词：与查询台执行时的切词一致（空白分隔，支持成对引号，行尾分号忽略）。
fn console_tokens(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in line.trim().trim_end_matches(';').trim().chars() {
        match quote {
            Some(mark) if ch == mark => quote = None,
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// RESP 值的结构化分类：前端按 kind 分派文本/整数/表格渲染。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RespReply {
    /// status | int | bulk | array | nil | error（只出现在 EXEC 的逐条结果里）
    pub kind: &'static str,
    pub text: Option<String>,
    pub int: Option<i64>,
    pub items: Option<Vec<RespReply>>,
}

pub fn classify_reply(value: &redis::Value) -> RespReply {
    match value {
        redis::Value::Nil => RespReply { kind: "nil", text: None, int: None, items: None },
        redis::Value::Int(number) => RespReply {
            kind: "int",
            text: None,
            int: Some(*number),
            items: None,
        },
        redis::Value::BulkString(bytes) => RespReply {
            kind: "bulk",
            text: Some(String::from_utf8_lossy(bytes).into_owned()),
            int: None,
            items: None,
        },
        redis::Value::SimpleString(text) => RespReply { kind: "status", text: Some(text.clone()), int: None, items: None },
        redis::Value::Okay => RespReply {
            kind: "status",
            text: Some("OK".to_owned()),
            int: None,
            items: None,
        },
        redis::Value::Array(items) => RespReply {
            kind: "array",
            text: None,
            int: None,
            items: Some(items.iter().map(classify_reply).collect()),
        },
        redis::Value::Map(pairs) => RespReply {
            kind: "array",
            text: None,
            int: None,
            items: Some(
                pairs
                    .iter()
                    .flat_map(|(field, value)| [classify_reply(field), classify_reply(value)])
                    .collect(),
            ),
        },
        redis::Value::ServerError(err) => RespReply {
            kind: "error",
            text: Some(format!("(error) {} {}", err.code(), err.details().unwrap_or_default()).trim_end().to_owned()),
            int: None,
            items: None,
        },
        other => RespReply {
            kind: "bulk",
            text: Some(format!("{other:?}")),
            int: None,
            items: None,
        },
    }
}

/// 第一个参数和第二个词能否组成清单里的危险或禁用命令（CONFIG SET、ACL SETUSER）。
pub fn is_compound_command(first: &str, second: &str) -> bool {
    !matches!(command_risk(&format!("{first} {second}")), CommandRisk::Readonly)
}

/// 风险判断用的命令名。双词危险命令不能只看第一个 token。
pub fn invocation_word(word: &str, args: &[String]) -> String {
    let trimmed = word.trim();
    if trimmed.split_whitespace().nth(1).is_some() {
        return trimmed.to_owned();
    }
    if let Some(second) = args.first() {
        if is_compound_command(trimmed, second) {
            return format!("{trimmed} {second}");
        }
    }
    trimmed.to_owned()
}

/// 集群里多键命令的键跨了槽：服务端会以 CROSSSLOT 拒绝，发送前就说明原因与 hash tag 写法。
pub fn crossslot_message(word: &str, args: &[String]) -> Option<String> {
    let found = super::cluster::cross_slot(word, args)?;
    let detail = found.keys.iter().map(|(key, slot)| format!("{key}→{slot}")).collect::<Vec<_>>().join(", ");
    Some(format!(
        "CROSSSLOT：{} 的 {} 个键分布在 {} 个槽（{detail}），集群会拒绝。把键写成同一个 hash tag（如 {{user:1}}:a、{{user:1}}:b）即可落在同一槽。",
        word.to_ascii_uppercase(),
        found.keys.len(),
        found.slot_count()
    ))
}

/// 执行前置检查：Blocked 无条件拒绝；Dangerous 必须带确认标记。
#[cfg(test)]
pub fn guard_command(word: &str, confirmed: bool) -> Result<(), String> {
    guard_invocation(word, &[], confirmed)
}

/// 同 `guard_command`，但会把 `CONFIG` + `SET` 这种拆开的参数重新拼回去再分类。
pub fn guard_invocation(word: &str, args: &[String], confirmed: bool) -> Result<(), String> {
    let word = invocation_word(word, args);
    match command_risk(&word) {
        CommandRisk::Blocked => Err(format!(
            "已禁用 {word}：全量扫描会阻塞 Redis，键空间浏览一律走 SCAN 分页。"
        )),
        CommandRisk::Dangerous if !confirmed => Err(format!("{word} 属于写删类命令，需要先在界面确认。")),
        _ => Ok(()),
    }
}

/// 把 `CONFIG SET` 这种风险名拆回 Redis 实际的命令和参数。单名命令原样返回。
pub fn expand_command(word: &str, args: &[String]) -> (String, Vec<String>) {
    let mut parts = word.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
    if parts.is_empty() {
        return (String::new(), args.to_vec());
    }
    let command = parts.remove(0);
    parts.extend(args.iter().cloned());
    (command, parts)
}

/// 用户写的命令拆成发给服务器的样子。
pub fn command(word: &str, args: &[String]) -> redis::Cmd {
    let (command, args) = expand_command(word, args);
    let mut cmd = redis::cmd(command.as_str());
    for arg in &args {
        cmd.arg(arg);
    }
    cmd
}

/// 执行一条命令并结构化返回。调用方必须先通过 guard_invocation。
pub async fn run_command(
    conn: &mut super::conn::RedisConn,
    word: &str,
    args: &[String],
) -> Result<RespReply, redis::RedisError> {
    let cmd = command(word, args);
    if word.trim().eq_ignore_ascii_case("EXEC") {
        return Ok(classify_reply(&exec_reply(conn, &cmd).await?));
    }
    let value: redis::Value = cmd.query_async(conn).await?;
    Ok(classify_reply(&value))
}

/// EXEC 的回复逐条对应排队的命令：其中一条报错时别的已经执行，不能把整个回复当成失败。
pub async fn exec_reply(conn: &mut super::conn::RedisConn, cmd: &redis::Cmd) -> Result<redis::Value, redis::RedisError> {
    use redis::aio::ConnectionLike as _;
    match conn.req_packed_command(cmd).await? {
        redis::Value::ServerError(err) => Err(err.into()),
        value => Ok(value),
    }
}
