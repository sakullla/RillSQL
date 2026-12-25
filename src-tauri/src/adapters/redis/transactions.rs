//! 控制台里打开的事务：MULTI / WATCH 之后的那条连接，归发起它的标签（工作项加代次）所有。
//!
//! 只能带着归属来取，别的标签、键浏览、写入与批量都拿不到它。登记在连接服务上，不随会话句柄走：
//! 会话断开、重连或改配置之后，这里仍记得哪个标签有过事务，标为失效，直到用户确认。

use std::collections::HashMap;
use std::sync::Mutex;

use redis::aio::MultiplexedConnection;

use super::conn::RedisConn;

/// 会结束、开始或查看事务的命令。集群上一律不发。
pub const TRANSACTION_COMMANDS: &[&str] = &["MULTI", "EXEC", "DISCARD", "WATCH", "UNWATCH"];

/// 会改掉连接本身状态的命令：不能发到事务连接上，否则 EXEC 的身份、协议或回复方式就变了。
pub const BREAKS_TRANSACTION: &[&str] = &[
    "HELLO", "AUTH", "CLIENT", "READONLY", "READWRITE", "MONITOR", "SUBSCRIBE", "PSUBSCRIBE", "SSUBSCRIBE", "UNSUBSCRIBE", "PUNSUBSCRIBE", "SUNSUBSCRIBE",
];

/// 一个标签的事务，给界面看的样子。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TxView {
    pub db: u8,
    /// 已经 MULTI：命令在服务器上排队。只有 WATCH 时命令仍立即执行。
    pub multi: bool,
    /// 服务器回了 QUEUED 的命令，按顺序。
    pub queued: Vec<String>,
    /// 排队时有命令被服务器拒绝：EXEC 会整体放弃。
    pub refused: bool,
    /// 连接没有了：事务已经作废，排队的命令没有执行。等用户确认。
    pub lost: bool,
    /// EXEC 已经发出、结果还没回来：这时谁也不能替它结束事务。
    pub executing: bool,
}

/// 一份还开着的事务和它的归属。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenTx {
    pub connection: String,
    pub owner: String,
    pub view: TxView,
}

struct Entry {
    id: u64,
    view: TxView,
    conn: Option<MultiplexedConnection>,
}

/// 事务里要用的连接，和这次事务的编号：迟到的结果不会改到下一次事务上。
pub(crate) struct Held {
    pub id: u64,
    pub conn: RedisConn,
    pub view: TxView,
}

type Key = (String, String);

#[derive(Default)]
pub struct Transactions {
    inner: Mutex<(u64, HashMap<Key, Entry>)>,
}

fn key(connection: &str, owner: &str) -> Key {
    (connection.to_owned(), owner.to_owned())
}

impl Transactions {
    fn with<R>(&self, run: impl FnOnce(&mut (u64, HashMap<Key, Entry>)) -> R) -> R {
        run(&mut self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    pub fn view(&self, connection: &str, owner: &str) -> Option<TxView> {
        self.with(|(_, entries)| entries.get(&key(connection, owner)).map(|entry| entry.view.clone()))
    }

    /// 还开着的事务，每个标签一份。已经失效的不算：没有东西可丢了。
    pub fn open(&self) -> Vec<OpenTx> {
        let mut found: Vec<_> = self.with(|(_, entries)| {
            entries
                .iter()
                .filter(|(_, entry)| !entry.view.lost)
                .map(|((connection, owner), entry)| OpenTx { connection: connection.clone(), owner: owner.clone(), view: entry.view.clone() })
                .collect()
        });
        found.sort_by(|left, right| (&left.connection, &left.owner).cmp(&(&right.connection, &right.owner)));
        found
    }

    pub(crate) fn held(&self, connection: &str, owner: &str) -> Option<Held> {
        self.with(|(_, entries)| {
            let entry = entries.get(&key(connection, owner))?;
            Some(Held { id: entry.id, conn: RedisConn::Single(entry.conn.clone()?), view: entry.view.clone() })
        })
    }

    pub(crate) fn begin(&self, connection: &str, owner: &str, db: u8, multi: bool, conn: MultiplexedConnection) {
        self.with(|(seq, entries)| {
            *seq += 1;
            entries.insert(key(connection, owner), Entry { id: *seq, view: TxView { db, multi, ..TxView::default() }, conn: Some(conn) });
        });
    }

    pub(crate) fn update(&self, id: u64, change: impl FnOnce(&mut TxView)) {
        self.with(|(_, entries)| {
            if let Some(entry) = entries.values_mut().find(|entry| entry.id == id) {
                change(&mut entry.view);
            }
        });
    }

    /// 这一次事务结束了。
    pub(crate) fn finish(&self, id: u64) {
        self.with(|(_, entries)| entries.retain(|_, entry| entry.id != id));
    }

    /// 事务连接断了：连接放掉，记录留着，等用户确认。
    pub(crate) fn lose(&self, id: u64) {
        self.with(|(_, entries)| {
            if let Some(entry) = entries.values_mut().find(|entry| entry.id == id) {
                entry.view.lost = true;
                entry.conn = None;
            }
        });
    }

    /// 会话断开、换掉或配置改了：这条连接上的事务全部失效。
    pub(crate) fn lose_all(&self, connection: &str) {
        self.with(|(_, entries)| {
            for (_, entry) in entries.iter_mut().filter(|((id, _), _)| id == connection) {
                entry.view.lost = true;
                entry.conn = None;
            }
        });
    }

    /// 取出并忘掉一个标签的事务。连接一放手，服务器就丢弃没有 EXEC 的队列。
    pub(crate) fn take(&self, connection: &str, owner: &str) -> Option<(TxView, Option<RedisConn>)> {
        self.with(|(_, entries)| entries.remove(&key(connection, owner)).map(|entry| (entry.view, entry.conn.map(RedisConn::Single))))
    }

    /// 标签没有了：它名下的事务一并放手，不管在哪条连接上。
    pub fn forget_owner(&self, owner: &str) {
        self.with(|(_, entries)| entries.retain(|(_, held), _| held != owner));
    }
}
