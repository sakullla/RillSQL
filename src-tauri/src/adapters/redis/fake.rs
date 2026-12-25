//! 测试用的进程内 Redis：每条网络连接各有自己的当前库，和真实服务器一样；
//! 记下每条命令是在哪条连接、哪个库上执行的。

use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex};

/// 一条落了地的命令。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ran {
    pub conn: usize,
    pub db: u8,
    pub args: Vec<String>,
}

#[derive(Default)]
struct State {
    dbs: BTreeMap<u8, BTreeMap<String, String>>,
    ran: Vec<Ran>,
    conns: usize,
    live: Vec<TcpStream>,
    /// 收到这个命令时先执行，再不回答就断开：客户端不知道结果。
    drop_on: Option<String>,
    /// 没有权限切过去的库。
    denied: HashSet<u8>,
    refuse: bool,
    /// 作为集群节点应答时自己的端口：只有一个主节点，管全部槽。
    cluster: Option<u16>,
    /// 收到这个命令时不执行，回这句错误，只回一次。
    reject: Option<(String, String)>,
    /// 这个命令执行之后先扣住回执，等用例放行。
    hold: Option<String>,
    /// 正扣着的回执数。
    holding: usize,
    /// 还没有断开的连接。
    open: HashSet<usize>,
}

#[derive(Clone)]
pub(crate) struct FakeRedis {
    state: Arc<Mutex<State>>,
    released: Arc<Condvar>,
    pub port: u16,
}

/// 真实 Redis 默认 16 个库。
const DATABASES: u8 = 16;

impl FakeRedis {
    /// 每个库里都有同名的键，值写着自己是哪个库。
    pub fn start(dbs: &[u8]) -> Self {
        let mut state = State::default();
        for db in dbs {
            let keys = ["alpha", "beta"].map(|key| (key.to_owned(), format!("db{db}-{key}")));
            state.dbs.insert(*db, keys.into_iter().collect());
        }
        let state = Arc::new(Mutex::new(state));
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
        let port = listener.local_addr().expect("address").port();
        let released = Arc::new(Condvar::new());
        let shared = (Arc::clone(&state), Arc::clone(&released));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (state, released) = shared.clone();
                let id = {
                    let mut state = state.lock().unwrap();
                    if state.refuse {
                        continue;
                    }
                    state.conns += 1;
                    let id = state.conns;
                    state.open.insert(id);
                    state.live.push(stream.try_clone().expect("clone"));
                    state.conns
                };
                std::thread::spawn(move || {
                    // 客户端断开时读写会报错，这个连接到此结束。
                    let _ = serve(id, stream, &state, &released);
                    state.lock().unwrap().open.remove(&id);
                });
            }
        });
        Self { state, released, port }
    }

    pub fn ran(&self) -> Vec<Ran> {
        self.state.lock().unwrap().ran.clone()
    }

    /// 某个命令落在哪些库。
    pub fn dbs_of(&self, word: &str) -> Vec<u8> {
        self.ran().into_iter().filter(|ran| ran.args[0].eq_ignore_ascii_case(word)).map(|ran| ran.db).collect()
    }

    pub fn forget(&self) {
        self.state.lock().unwrap().ran.clear();
    }

    pub fn value(&self, db: u8, key: &str) -> Option<String> {
        self.state.lock().unwrap().dbs.get(&db).and_then(|keys| keys.get(key).cloned())
    }

    /// 建过多少条网络连接。
    pub fn conns(&self) -> usize {
        self.state.lock().unwrap().conns
    }

    /// 执行这个命令，但先不给回执，直到 [`Self::release`]。
    pub fn hold(&self, word: &str) {
        self.state.lock().unwrap().hold = Some(word.to_owned());
    }

    /// 已经执行、回执还扣着的命令数。
    pub fn holding(&self) -> usize {
        self.state.lock().unwrap().holding
    }

    pub fn release(&self) {
        self.state.lock().unwrap().hold = None;
        self.released.notify_all();
    }

    /// 还没有断开的连接数。
    pub fn open_conns(&self) -> usize {
        self.state.lock().unwrap().open.len()
    }

    pub fn deny(&self, db: u8) {
        self.state.lock().unwrap().denied.insert(db);
    }

    /// 改成单主节点的集群。
    pub fn cluster(&self) {
        self.state.lock().unwrap().cluster = Some(self.port);
    }

    /// 下一次收到这个命令时不执行，只回这句错误。
    pub fn reject_once(&self, word: &str, error: &str) {
        self.state.lock().unwrap().reject = Some((word.to_owned(), error.to_owned()));
    }

    pub fn drop_on(&self, word: &str) {
        self.state.lock().unwrap().drop_on = Some(word.to_owned());
    }

    /// 不再接受新连接。
    pub fn refuse(&self, refuse: bool) {
        self.state.lock().unwrap().refuse = refuse;
    }

    /// 切断现有的全部连接。
    pub fn cut(&self) {
        for stream in self.state.lock().unwrap().live.drain(..) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

fn read_command(reader: &mut BufReader<TcpStream>) -> std::io::Result<Vec<String>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    let count: usize = line.trim().trim_start_matches('*').parse().unwrap_or(0);
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
        let mut head = String::new();
        reader.read_line(&mut head)?;
        let len: usize = head.trim().trim_start_matches('$').parse().unwrap_or(0);
        let mut body = vec![0u8; len + 2];
        reader.read_exact(&mut body)?;
        body.truncate(len);
        args.push(String::from_utf8_lossy(&body).into_owned());
    }
    Ok(args)
}

fn bulk(text: &str) -> String {
    format!("${}\r\n{text}\r\n", text.len())
}

const TRANSACTION_WORDS: [&str; 5] = ["MULTI", "EXEC", "DISCARD", "WATCH", "UNWATCH"];

fn serve(id: usize, stream: TcpStream, state: &Mutex<State>, released: &Condvar) -> std::io::Result<()> {
    let mut out = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let mut db = 0u8;
    let mut queue: Option<Vec<Vec<String>>> = None;
    // WATCH 时记下的值：EXEC 时对不上就整批放弃。
    let mut watched: Vec<(u8, String, Option<String>)> = Vec::new();
    let mut poisoned = false;
    loop {
        let args = read_command(&mut reader)?;
        if args.is_empty() {
            continue;
        }
        let word = args[0].to_ascii_uppercase();
        let (reply, dropped) = {
            let mut state = state.lock().unwrap();
            let dropped = state.drop_on.as_deref() == Some(word.as_str());
            if TRANSACTION_WORDS.contains(&word.as_str()) {
                state.ran.push(Ran { conn: id, db, args: args.clone() });
            }
            let value_of = |state: &State, db: u8, key: &str| state.dbs.get(&db).and_then(|keys| keys.get(key).cloned());
            let reply = match (word.as_str(), queue.as_mut()) {
                ("WATCH", None) => {
                    watched.extend(args[1..].iter().map(|key| (db, key.clone(), value_of(&state, db, key))));
                    "+OK\r\n".to_owned()
                }
                ("WATCH", Some(_)) => "-ERR WATCH inside MULTI is not allowed\r\n".to_owned(),
                ("MULTI", Some(_)) => "-ERR MULTI calls can not be nested\r\n".to_owned(),
                ("UNWATCH", None) => {
                    watched.clear();
                    "+OK\r\n".to_owned()
                }
                ("MULTI", None) => {
                    poisoned = false;
                    queue = Some(Vec::new());
                    "+OK\r\n".to_owned()
                }
                ("EXEC", Some(_)) => {
                    let queued = queue.take().unwrap_or_default();
                    let changed = watched.drain(..).any(|(db, key, value)| value_of(&state, db, &key) != value);
                    if poisoned || changed {
                        let reply = if poisoned { "-EXECABORT Transaction discarded because of previous errors.\r\n" } else { "*-1\r\n" };
                        out.write_all(reply.as_bytes())?;
                        continue;
                    }
                    let replies: Vec<String> = queued.iter().map(|args| run(id, &mut db, args, &mut state)).collect();
                    format!("*{}\r\n{}", replies.len(), replies.concat())
                }
                ("EXEC", None) => "-ERR EXEC without MULTI\r\n".to_owned(),
                ("DISCARD", None) => "-ERR DISCARD without MULTI\r\n".to_owned(),
                ("DISCARD", Some(_)) => {
                    queue = None;
                    watched.clear();
                    "+OK\r\n".to_owned()
                }
                ("NOSUCH", Some(_)) => {
                    poisoned = true;
                    "-ERR unknown command\r\n".to_owned()
                }
                (_, Some(queued)) => {
                    queued.push(args.clone());
                    "+QUEUED\r\n".to_owned()
                }
                _ => run(id, &mut db, &args, &mut state),
            };
            if dropped {
                state.drop_on = None;
            }
            (reply, dropped)
        };
        if dropped {
            return out.shutdown(std::net::Shutdown::Both);
        }
        let mut held = state.lock().unwrap();
        if held.hold.as_deref() == Some(word.as_str()) {
            held.holding += 1;
            held = released.wait_while(held, |state| state.hold.as_deref() == Some(word.as_str())).unwrap();
            held.holding -= 1;
        }
        drop(held);
        out.write_all(reply.as_bytes())?;
    }
}

fn run(conn: usize, db: &mut u8, args: &[String], state: &mut State) -> String {
    let word = args[0].to_ascii_uppercase();
    let arg = |index: usize| args.get(index).cloned().unwrap_or_default();
    if word == "SELECT" {
        return match arg(1).parse::<i64>() {
            Err(_) => "-ERR invalid DB index\r\n".to_owned(),
            Ok(next) if !(0..i64::from(DATABASES)).contains(&next) => "-ERR DB index is out of range\r\n".to_owned(),
            Ok(next) if state.denied.contains(&(next as u8)) => "-NOPERM No permissions to access database\r\n".to_owned(),
            Ok(next) => {
                *db = next as u8;
                "+OK\r\n".to_owned()
            }
        };
    }
    if state.reject.as_ref().is_some_and(|(rejected, _)| *rejected == word) {
        let (_, error) = state.reject.take().expect("刚判断过");
        return format!("-{error}\r\n");
    }
    state.ran.push(Ran { conn, db: *db, args: args.to_vec() });
    if let (Some(port), "CLUSTER") = (state.cluster, word.as_str()) {
        return if arg(1).eq_ignore_ascii_case("SLOTS") {
            format!("*1\r\n*3\r\n:0\r\n:16383\r\n*3\r\n{}:{port}\r\n{}", bulk("127.0.0.1"), bulk("node-a"))
        } else {
            bulk(&format!("node-a 127.0.0.1:{port}@1{port} myself,master - 0 0 1 connected 0-16383\n"))
        };
    }
    if word == "INFO" {
        let enabled = i32::from(state.cluster.is_some());
        let mut text = format!("redis_version:7.4.1\r\nredis_mode:standalone\r\ncluster_enabled:{enabled}\r\n");
        for (index, keys) in &state.dbs {
            text.push_str(&format!("db{index}:keys={},expires=0,avg_ttl=0\r\n", keys.len()));
        }
        return bulk(&text);
    }
    let keys = state.dbs.entry(*db).or_default();
    match word.as_str() {
        "PING" => "+PONG\r\n".into(),
        "RESET" => {
            *db = 0;
            "+RESET\r\n".into()
        }
        "DBSIZE" => format!(":{}\r\n", keys.len()),
        "SCAN" => {
            let names: String = keys.keys().map(|key| bulk(key)).collect();
            format!("*2\r\n{}*{}\r\n{names}", bulk("0"), keys.len())
        }
        "TYPE" => if keys.contains_key(&arg(1)) { "+string\r\n".into() } else { "+none\r\n".into() },
        "PTTL" => ":-1\r\n".into(),
        "STRLEN" => format!(":{}\r\n", keys.get(&arg(1)).map_or(0, String::len)),
        "GET" => keys.get(&arg(1)).map_or_else(|| "$-1\r\n".to_owned(), |value| bulk(value)),
        "EXISTS" => format!(":{}\r\n", i32::from(keys.contains_key(&arg(1)))),
        "SET" => {
            keys.insert(arg(1), arg(2));
            "+OK\r\n".into()
        }
        "DEL" | "UNLINK" => format!(":{}\r\n", args[1..].iter().filter(|key| keys.remove(*key).is_some()).count()),
        "RENAME" => match keys.remove(&arg(1)) {
            Some(value) => {
                keys.insert(arg(2), value);
                "+OK\r\n".into()
            }
            None => "-ERR no such key\r\n".into(),
        },
        "INCR" => match keys.get(&arg(1)).map_or(Ok(0), |value| value.parse::<i64>()) {
            Ok(count) => {
                keys.insert(arg(1), (count + 1).to_string());
                format!(":{}\r\n", count + 1)
            }
            Err(_) => "-ERR value is not an integer or out of range\r\n".into(),
        },
        "EXPIRE" | "PERSIST" => format!(":{}\r\n", i32::from(keys.contains_key(&arg(1)))),
        "MEMORY" => ":64\r\n".into(),
        "OBJECT" => bulk("embstr"),
        _ => "+OK\r\n".into(),
    }
}
