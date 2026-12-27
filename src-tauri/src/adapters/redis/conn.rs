//! Redis 连接形态：单机多路复用或集群自动路由（同一个 [`RedisConn`]），以及会话句柄 [`RedisHandle`]：
//! 拓扑（节点表）、按节点建连（逐主节点 SCAN / 诊断）与 Pub/Sub 专用连接。
//!
//! 多路复用连接可以克隆后并发使用：键扫描、值读取、控制台各拿一份克隆，不再串行共用一把锁。
//!
//! 当前库是整条网络连接的状态：单机下每个逻辑库各用一条连接，建好时就切到那个库，之后不再换。
//! 主连接只做与库无关的事（探活、INFO、慢日志、客户端列表）。`MultiplexedConnection` 自己不会重连，
//! 断开后只会一直报错；这里把它丢掉再建新连接并重新切库。读取自动重读一次，写入绝不重发。
//! 控制台事务的连接不在这里，归发起它的标签（见 [`super::transactions`]）。
//! 集群客户端会自己重连，但它的重试已经关掉：只有服务器明确没执行的命令才转发（见 [`send_to_cluster`]）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use redis::aio::{ConnectionLike, MultiplexedConnection};
use redis::cluster_async::ClusterConnection;
use redis::cluster_routing::SingleNodeRoutingInfo;
use redis::{Cmd, ConnectionAddr, Pipeline, RedisFuture, Value};
use serde::Serialize;

use super::cluster::{self, ClusterNode};
use crate::connections::model::{SavedConnection, TlsMode};

/// 单机或集群连接。实现 `ConnectionLike`，命令写法与单机一致；集群按键自动路由。
#[derive(Clone)]
pub enum RedisConn {
    Single(MultiplexedConnection),
    Cluster(ClusterConnection),
}

impl RedisConn {
    pub fn is_cluster(&self) -> bool {
        matches!(self, Self::Cluster(_))
    }
}

impl ConnectionLike for RedisConn {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        match self {
            Self::Single(conn) => conn.req_packed_command(cmd),
            Self::Cluster(conn) => Box::pin(send_to_cluster(conn, cmd)),
        }
    }

    fn req_packed_commands<'a>(&'a mut self, cmd: &'a Pipeline, offset: usize, count: usize) -> RedisFuture<'a, Vec<Value>> {
        match self {
            Self::Single(conn) => conn.req_packed_commands(cmd, offset, count),
            Self::Cluster(conn) => Box::pin(send_pipeline_to_cluster(conn, cmd, offset, count)),
        }
    }

    fn get_db(&self) -> i64 {
        match self {
            Self::Single(conn) => conn.get_db(),
            Self::Cluster(conn) => conn.get_db(),
        }
    }
}

/// 集群里一条命令最多转发几次。
const CLUSTER_ATTEMPTS: u32 = 8;

/// 服务器明确没有执行，或者根本没有发出去：再发一次不会执行两遍。断线不在其中，那时不知道执行了没有。
fn refused(err: &redis::RedisError) -> bool {
    use redis::ErrorKind;
    matches!(
        err.kind(),
        ErrorKind::Moved | ErrorKind::Ask | ErrorKind::TryAgain | ErrorKind::ClusterDown | ErrorKind::MasterDown | ErrorKind::BusyLoadingError | ErrorKind::ClusterConnectionNotFound
    )
}

/// 等槽位表刷新或节点恢复，间隔逐次加倍。
async fn before_resend(attempt: u32) {
    tokio::time::sleep(Duration::from_millis((20u64 << attempt).min(1000))).await;
}

/// 驱动会把这条命令拆到几个节点上：键分在不同槽的多键命令，以及发给每个节点的管理命令。
fn splits(cmd: &Cmd) -> bool {
    let words: Vec<String> = cmd
        .args_iter()
        .map(|arg| match arg {
            redis::Arg::Simple(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            redis::Arg::Cursor => String::new(),
        })
        .collect();
    let Some((word, args)) = words.split_first() else { return false };
    // 一条命令带多个词时（如 "CONFIG SET"）只看第一个。
    let step = match word.split(' ').next().unwrap_or_default().to_ascii_uppercase().as_str() {
        "DEL" | "UNLINK" | "TOUCH" | "EXISTS" | "MGET" | "WATCH" | "JSON.MGET" => 1,
        "MSET" => 2,
        "JSON.MSET" => 3,
        "FLUSHALL" | "FLUSHDB" | "FUNCTION" | "SCRIPT" | "MEMORY" | "CONFIG" | "SLOWLOG" | "LATENCY" | "ACL" | "CLIENT" => return true,
        _ => return false,
    };
    let mut slots = args.iter().step_by(step).map(|key| cluster::key_slot(key));
    let first = slots.next();
    slots.any(|slot| Some(slot) != first)
}

/// 集群里发一条命令。只有落在单个节点上的命令才转发：拆到几个节点的，可能有一部分已经执行。
async fn send_to_cluster(conn: &mut ClusterConnection, cmd: &Cmd) -> redis::RedisResult<Value> {
    let single = !splits(cmd);
    let mut attempt = 0;
    loop {
        let err = match conn.req_packed_command(cmd).await.and_then(Value::extract_error) {
            Err(err) if single && refused(&err) => err,
            settled => return settled,
        };
        let asked = match err.redirect_node() {
            Some((addr, _)) if err.kind() == redis::ErrorKind::Ask => addr.rsplit_once(':').and_then(|(host, port)| Some((host.to_owned(), port.parse::<u16>().ok()?))),
            _ => None,
        };
        if let Some((host, port)) = asked {
            // ASKING 只对同一条连接上的下一条命令有效，两条一起发，中间不会插进别的命令。
            let mut pipe = redis::pipe();
            pipe.cmd("ASKING").add_command(cmd.clone());
            match conn.route_pipeline(&pipe, 1, 1, SingleNodeRoutingInfo::ByAddress { host, port }).await.and_then(|mut values| values.pop().unwrap_or(Value::Nil).extract_error()) {
                Err(err) if refused(&err) => {}
                // 驱动还没有连上目标节点：没有发出，按原来的错误等一等再来。
                Err(err) if err.kind() == redis::ErrorKind::ClientError => {}
                settled => return settled,
            }
        }
        attempt += 1;
        if attempt >= CLUSTER_ATTEMPTS {
            return Err(err);
        }
        before_resend(attempt).await;
    }
}

/// 集群里发一组命令。只转发全是读取的：一组写入被拒时，前面几条可能已经执行。
async fn send_pipeline_to_cluster(conn: &mut ClusterConnection, pipe: &Pipeline, offset: usize, count: usize) -> redis::RedisResult<Vec<Value>> {
    let reads = pipe.cmd_iter().all(|cmd| match cmd.args_iter().next() {
        Some(redis::Arg::Simple(word)) => super::exec::command_risk(&String::from_utf8_lossy(word)) == super::exec::CommandRisk::Readonly,
        _ => false,
    });
    let mut attempt = 0;
    loop {
        match conn.req_packed_commands(pipe, offset, count).await {
            Err(err) if reads && refused(&err) && attempt + 1 < CLUSTER_ATTEMPTS => {
                attempt += 1;
                before_resend(attempt).await;
            }
            settled => return settled,
        }
    }
}

/// 拓扑：单机，或集群与节点表。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Topology {
    pub cluster: bool,
    pub nodes: Vec<ClusterNode>,
    /// 单机时的服务地址（展示用）。
    pub addr: String,
    /// 服务端是集群，但集群连接建不起来（节点公告的地址不可达、经 SSH 隧道），
    /// 退回种子节点上的单节点会话：只看得到该节点的槽。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<ClusterFallback>,
}

/// 集群退回单节点会话的原因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "kind", content = "detail")]
pub enum ClusterFallback {
    /// 经 SSH 隧道：节点公告的地址在本机不可达，不尝试。
    Tunnel,
    /// 尝试建立集群连接失败（原文）。
    Unreachable(String),
}

impl Topology {
    pub fn masters(&self) -> Vec<&ClusterNode> {
        self.nodes.iter().filter(|node| node.master).collect()
    }
}

/// 按地址建连所需的材料（认证、TLS 档位与证书）。只在会话内存里，不落盘。
#[derive(Clone)]
pub(crate) struct NodeFactory {
    pub config: SavedConnection,
    pub password: String,
    pub tls_mode: TlsMode,
}

impl NodeFactory {
    pub fn info(&self, host: &str, port: u16, db: i64) -> redis::ConnectionInfo {
        let addr = match self.tls_mode {
            TlsMode::Off => ConnectionAddr::Tcp(host.to_owned(), port),
            TlsMode::Require => ConnectionAddr::TcpTls { host: host.to_owned(), port, insecure: true, tls_params: None },
            TlsMode::Verify => ConnectionAddr::TcpTls { host: host.to_owned(), port, insecure: false, tls_params: None },
        };
        redis::ConnectionInfo {
            addr,
            redis: redis::RedisConnectionInfo {
                db,
                username: self.config.username.clone().filter(|user| !user.trim().is_empty()),
                password: if self.password.is_empty() { None } else { Some(self.password.clone()) },
                protocol: redis::ProtocolVersion::RESP2,
            },
        }
    }

    pub fn client(&self, host: &str, port: u16, db: i64) -> redis::RedisResult<redis::Client> {
        super::connect::build_redis_client(self.info(host, port, db), &self.config)
    }

    pub async fn connect(&self, host: &str, port: u16) -> redis::RedisResult<MultiplexedConnection> {
        let config = redis::AsyncConnectionConfig::new().set_connection_timeout(Duration::from_secs(15));
        self.client(host, port, 0)?.get_multiplexed_async_connection_with_config(&config).await
    }
}

/// 一个扫描/诊断目标：节点地址与它的连接。
#[derive(Clone)]
pub struct NodeTarget {
    pub addr: String,
    pub conn: RedisConn,
}

/// 最多同时留着几个库的连接；再要新的就放掉最久没用的。
pub const MAX_DB_CONNS: usize = 8;

type DbCell = Arc<tokio::sync::OnceCell<MultiplexedConnection>>;

/// 单机会话里按逻辑库分开的连接。
#[derive(Default)]
pub(crate) struct DbConns {
    closed: bool,
    clock: u64,
    shared: HashMap<u8, (u64, DbCell)>,
    /// 建会话时的主连接断了之后换上的那一条。
    server: Option<MultiplexedConnection>,
}

/// 会话句柄：克隆即得，供应用层在后台任务里并发使用。
#[derive(Clone)]
pub struct RedisHandle {
    pub(crate) conn: RedisConn,
    pub(crate) topology: Arc<std::sync::RwLock<Topology>>,
    pub(crate) factory: Arc<NodeFactory>,
    /// 单机：建会话用的客户端（各库的连接与 Pub/Sub 专用连接从它另开，地址、TLS、隧道与认证都沿用）。
    pub(crate) client: Option<redis::Client>,
    pub(crate) dbs: Arc<Mutex<DbConns>>,
}

/// 连接断了（不是超时）：换一条连接再读一次是安全的，也不会让人等两遍超时。
pub fn dropped(err: &redis::RedisError) -> bool {
    err.is_io_error() && !err.is_timeout()
}

fn client_error(text: &'static str) -> redis::RedisError {
    redis::RedisError::from((redis::ErrorKind::ClientError, text))
}

impl RedisHandle {
    /// 与库无关的命令用的主连接（单机多路复用 / 集群自动路由）。读写键一律用 [`Self::db`]。
    pub fn server(&self) -> RedisConn {
        self.pool().server.clone().map_or_else(|| self.conn.clone(), RedisConn::Single)
    }

    /// 主连接断了：换一条新的。集群客户端自己会重连，这里不动。
    pub async fn renew_server(&self) -> redis::RedisResult<()> {
        if self.is_cluster() {
            return Ok(());
        }
        let conn = self.open_db("0".to_owned()).await?;
        let mut pool = self.pool();
        if pool.closed {
            return Err(client_error("连接已断开"));
        }
        pool.server = Some(conn);
        Ok(())
    }

    /// 写入用的主连接：先确认还活着，断了就换掉，写入本身只发一次。
    pub async fn server_for_write(&self) -> redis::RedisResult<RedisConn> {
        let mut conn = self.server();
        if redis::cmd("PING").query_async::<redis::Value>(&mut conn).await.is_err_and(|err| err.is_io_error()) {
            self.renew_server().await?;
        }
        Ok(self.server())
    }

    fn pool(&self) -> std::sync::MutexGuard<'_, DbConns> {
        self.dbs.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn check_cluster_db(db: u8) -> redis::RedisResult<()> {
        if db == 0 { Ok(()) } else { Err(client_error("集群只有 0 号库")) }
    }

    /// 某个逻辑库的共用连接：第一次用时建立并切库，同一个库复用。建不起来就报错，不退回别的库。
    pub async fn db(&self, db: u8) -> redis::RedisResult<RedisConn> {
        if self.is_cluster() {
            Self::check_cluster_db(db)?;
            return Ok(self.conn.clone());
        }
        let cell = {
            let mut pool = self.pool();
            if pool.closed {
                return Err(client_error("连接已断开"));
            }
            pool.clock += 1;
            let now = pool.clock;
            if !pool.shared.contains_key(&db) && pool.shared.len() >= MAX_DB_CONNS {
                // 正在用它的命令手里有自己的克隆，不受影响。
                if let Some(oldest) = pool.shared.iter().min_by_key(|(_, (used, _))| *used).map(|(db, _)| *db) {
                    pool.shared.remove(&oldest);
                }
            }
            let slot = pool.shared.entry(db).or_default();
            slot.0 = now;
            Arc::clone(&slot.1)
        };
        let conn = cell.get_or_try_init(|| self.open_db(db.to_string())).await?.clone();
        // 建立期间会话可能已经断开：不能让迟到的连接继续发命令。
        if self.pool().closed {
            return Err(client_error("连接已断开"));
        }
        Ok(RedisConn::Single(conn))
    }

    /// 写入与长时间扫描用：先确认连接还活着。空闲时被服务器断开的连接在这里换掉，写入本身只发一次。
    pub async fn db_for_write(&self, db: u8) -> redis::RedisResult<RedisConn> {
        let mut conn = self.db(db).await?;
        if redis::cmd("PING").query_async::<redis::Value>(&mut conn).await.is_ok() {
            return Ok(conn);
        }
        if self.is_cluster() {
            // 驱动发现断线后会重连那个节点；再确认一次就用上新连接。个别节点仍不通时不拦别的节点上的写入。
            let _ = redis::cmd("PING").query_async::<redis::Value>(&mut conn).await;
            return Ok(conn);
        }
        self.discard(db);
        self.db(db).await
    }

    /// 另开一条连接并切到指定库。认证、TLS 与隧道沿用建会话时的设置；切库失败时原样给出服务器的错误。
    async fn open_db(&self, db: String) -> redis::RedisResult<MultiplexedConnection> {
        let base = self.client.as_ref().ok_or_else(|| client_error("单机会话缺少建连客户端"))?;
        let mut info = base.get_connection_info().clone();
        // 建连时带库号，驱动只回一句“拒绝切库”，丢掉服务器给的原因；这里自己切。
        info.redis.db = 0;
        let client = super::connect::build_redis_client(info, &self.factory.config)?;
        let config = redis::AsyncConnectionConfig::new().set_connection_timeout(Duration::from_secs(15));
        let mut conn = client.get_multiplexed_async_connection_with_config(&config).await?;
        let _: () = redis::cmd("SELECT").arg(db).query_async(&mut conn).await?;
        Ok(conn)
    }

    /// 确认能不能切到这个库；成功时连接留给之后的命令用。参数原样交给服务器，错误也与服务器一致。
    pub async fn select(&self, db: &str) -> redis::RedisResult<()> {
        let conn = self.open_db(db.to_owned()).await?;
        if let Ok(db) = db.trim().parse::<u8>() {
            self.discard(db);
            let mut pool = self.pool();
            if !pool.closed && pool.shared.len() < MAX_DB_CONNS {
                pool.clock += 1;
                let now = pool.clock;
                pool.shared.insert(db, (now, Arc::new(tokio::sync::OnceCell::new_with(Some(conn)))));
            }
        }
        Ok(())
    }

    /// 丢掉一个库的共用连接：断开了，或状态可能被改过。下一条命令重新建立并切库。
    pub fn discard(&self, db: u8) {
        self.pool().shared.remove(&db);
    }

    /// MULTI / WATCH：另开一条连接，由调用方登记到发起它的标签名下。
    pub async fn open_transaction(&self, db: u8) -> redis::RedisResult<MultiplexedConnection> {
        let conn = self.open_db(db.to_string()).await?;
        if self.is_closed() { Err(client_error("连接已断开")) } else { Ok(conn) }
    }

    pub fn is_closed(&self) -> bool {
        self.pool().closed
    }

    /// 地址、认证或只读设置改了：已有的各库连接全部作废，之后按需重建。
    pub fn retire(&self) {
        self.pool().shared.clear();
    }

    /// 会话结束：各库连接作废，还拿着句柄的后台任务也不能再开新连接。
    pub fn close(&self) {
        let mut pool = self.pool();
        pool.closed = true;
        pool.shared.clear();
        pool.server = None;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn open_dbs(&self) -> Vec<u8> {
        let mut dbs: Vec<u8> = self.pool().shared.keys().copied().collect();
        dbs.sort_unstable();
        dbs
    }

    pub fn topology(&self) -> Topology {
        self.topology.read().map(|topology| topology.clone()).unwrap_or_default()
    }

    pub fn is_cluster(&self) -> bool {
        self.conn.is_cluster()
    }

    /// 重读集群节点表（单机原样返回）。
    pub async fn refresh_topology(&self) -> redis::RedisResult<Topology> {
        if !self.is_cluster() {
            return Ok(self.topology());
        }
        // 只读命令，由驱动随便挑一个节点发：各节点的连接可能都断了，每个最多撞上一次。
        let mut spare = self.topology().masters().len().max(1);
        let text = loop {
            match redis::cmd("CLUSTER").arg("NODES").query_async::<String>(&mut self.server()).await {
                Err(err) if dropped(&err) && spare > 0 => spare -= 1,
                settled => break settled?,
            }
        };
        let nodes = cluster::parse_cluster_nodes(&text);
        if let Ok(mut topology) = self.topology.write() {
            topology.nodes = nodes;
        }
        Ok(self.topology())
    }

    /// 按库扫描的目标（SCAN / DBSIZE）：单机为那个库的连接，集群为每个主节点。
    pub async fn scan_targets(&self, db: u8) -> redis::RedisResult<Vec<NodeTarget>> {
        if self.is_cluster() {
            Self::check_cluster_db(db)?;
            return self.node_targets().await;
        }
        Ok(vec![NodeTarget { addr: self.topology().addr, conn: self.db(db).await? }])
    }

    /// 与库无关的逐节点诊断目标：单机为主连接本身；集群为每个主节点各开一条直连。
    pub async fn node_targets(&self) -> redis::RedisResult<Vec<NodeTarget>> {
        if !self.is_cluster() {
            return Ok(vec![NodeTarget { addr: self.topology().addr, conn: self.server() }]);
        }
        let topology = self.refresh_topology().await?;
        let mut targets = Vec::new();
        for node in topology.masters() {
            if node.status() == "fail" {
                continue;
            }
            let conn = self.factory.connect(&node.host, node.port).await?;
            targets.push(NodeTarget { addr: node.addr(), conn: RedisConn::Single(conn) });
        }
        Ok(targets)
    }

    /// 只连某一个节点（诊断页按节点查看）。空地址或单机时用主连接。
    pub async fn node_target(&self, addr: &str) -> redis::RedisResult<NodeTarget> {
        if !self.is_cluster() || addr.trim().is_empty() {
            return Ok(NodeTarget { addr: self.topology().addr, conn: self.server() });
        }
        let (host, port) = addr
            .rsplit_once(':')
            .and_then(|(host, port)| port.parse::<u16>().ok().map(|port| (host.to_owned(), port)))
            .ok_or_else(|| redis::RedisError::from((redis::ErrorKind::InvalidClientConfig, "节点地址无效", addr.to_owned())))?;
        let conn = self.factory.connect(&host, port).await?;
        Ok(NodeTarget { addr: addr.to_owned(), conn: RedisConn::Single(conn) })
    }

    /// 指定逻辑库上的独占连接，不与别的命令共用：批量操作，以及会改变连接状态的控制台命令。
    /// 集群只有 0 号库且按键路由，直接用集群连接。
    pub async fn pinned(&self, db: u8) -> redis::RedisResult<RedisConn> {
        if self.is_cluster() {
            Self::check_cluster_db(db)?;
            return Ok(self.server());
        }
        if self.pool().closed {
            return Err(client_error("连接已断开"));
        }
        self.open_db(db.to_string()).await.map(RedisConn::Single)
    }

    /// 集群里会一直等待的命令：在键所在的主节点上单独开一条连接执行，用完就丢，不占共用连接。
    /// 只有服务器明确没执行（槽搬走、节点还没就绪）才再发，断线不重发。
    pub async fn wait_on_node(&self, key: &str, cmd: &Cmd) -> redis::RedisResult<Value> {
        let slot = cluster::key_slot(key);
        let mut moved: Option<(String, bool)> = None;
        let mut attempt = 0;
        loop {
            let (addr, asking) = match moved.take() {
                Some(target) => target,
                None => {
                    let owner = |topology: Topology| cluster::node_for_slot(&topology.nodes, slot).map(ClusterNode::addr);
                    // 第一次用已知的节点表；被拒之后重读。
                    let known = if attempt == 0 { owner(self.topology()) } else { None };
                    let addr = match known {
                        Some(addr) => addr,
                        None => owner(self.refresh_topology().await?).ok_or_else(|| client_error("没有节点负责这个键所在的槽"))?,
                    };
                    (addr, false)
                }
            };
            let mut conn = self.node_target(&addr).await?.conn;
            if asking {
                let _: Value = redis::cmd("ASKING").query_async(&mut conn).await?;
            }
            let err = match cmd.query_async::<Value>(&mut conn).await {
                Err(err) if refused(&err) => err,
                settled => return settled,
            };
            attempt += 1;
            if attempt >= CLUSTER_ATTEMPTS {
                return Err(err);
            }
            match err.redirect_node() {
                Some((addr, _)) => moved = Some((addr.to_owned(), err.kind() == redis::ErrorKind::Ask)),
                None => before_resend(attempt).await,
            }
        }
    }

    /// Pub/Sub 专用连接：订阅态的连接不能再发普通命令，所以每次另开。
    pub async fn pubsub(&self) -> redis::RedisResult<redis::aio::PubSub> {
        if let Some(client) = &self.client {
            return client.get_async_pubsub().await;
        }
        let topology = self.topology();
        let node = topology
            .masters()
            .into_iter()
            .next()
            .cloned()
            .ok_or_else(|| redis::RedisError::from((redis::ErrorKind::ClientError, "集群没有可用的主节点")))?;
        self.factory.client(&node.host, node.port, 0)?.get_async_pubsub().await
    }
}
