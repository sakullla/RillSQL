//! 控制台事务归发起它的标签：标签布局 × 动作 × 单机 / 集群。
//!
//! 同一套用例在进程内假服务器上全部跑一遍，再在真实 Redis 上跑一遍（`live_` 开头，需要开发夹具）。
//! 真实用例连不上就失败，不跳过；只碰带随机前缀的键，结束时删掉。

use super::redis_dbs::{block, idle, Pane};
use super::split::{Cx, Two};
use super::super::transaction::GuardCause;
use super::*;
use crate::adapters::redis::fake::FakeRedis;
use crate::adapters::redis::transactions::TxView;
use crate::application::redis as app_redis;
use crate::connections::model::{ConnectionDraft, Secret, SecretInput, TlsMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    SameDb,
    OtherDb,
    Split,
}

/// 真实服务上的用例逐个跑：断线用例会切断它开始之后出现的全部客户端。
static LIVE: std::sync::Mutex<()> = std::sync::Mutex::new(());

const LAYOUTS: [Layout; 3] = [Layout::SameDb, Layout::OtherDb, Layout::Split];

/// 两个标签。0 号是打开事务的那个。
struct Bench {
    two: Two,
    services: Arc<AppServices>,
    fake: Option<FakeRedis>,
    port: u16,
    tabs: [(String, Pane, u8); 2],
    prefix: String,
}

fn draft(port: u16) -> ConnectionDraft {
    let mut draft = ConnectionDraft::blank(Engine::Redis);
    draft.id = Some("cache".into());
    draft.name = "cache".into();
    draft.host = "127.0.0.1".into();
    draft.port = port.to_string();
    draft.save_password = false;
    draft.tls_mode = TlsMode::Off;
    draft
}

fn secret(live: bool) -> SecretInput {
    SecretInput { password: live.then(|| Secret::new("rillsql-redis")), ..Default::default() }
}

fn live_port(cluster: bool) -> u16 {
    let (name, port) = if cluster { ("RILLSQL_REDIS_CLUSTER_PORT", 7001) } else { ("RILLSQL_REDIS_PORT", 6379) };
    std::env::var(name).ok().map_or(port, |text| text.parse().expect("端口"))
}

fn bench(cx: &mut Cx, live: bool, cluster: bool, layout: Layout) -> Bench {
    cx.executor().allow_parking();
    let dir = std::env::temp_dir().join(format!("rillsql-shell-redis-tx-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let homes = if cluster { [0u8, 0] } else if live { [14, 15] } else { [3, 5] };
    let fake = (!live).then(|| FakeRedis::start(&homes));
    if let Some(fake) = fake.as_ref().filter(|_| cluster) {
        fake.cluster();
    }
    let port = fake.as_ref().map_or_else(|| live_port(cluster), |fake| fake.port);
    let services = Arc::new(AppServices::new(Arc::new(Service::new_for_test(dir.join("connections.sqlite")))));
    let setup = Arc::clone(&services);
    block(async move {
        setup.connections.save(draft(port), SecretInput::default()).await.map_err(|error| error.message()).unwrap();
        let opened = setup.connections.open("cache", secret(live)).await.expect("夹具没有连上");
        assert!(opened.connected, "夹具没有连上：{:?}", opened.report);
    });
    assert_eq!(services.connections.redis_handle("cache").unwrap().0.is_cluster(), cluster);
    let prefix = format!("rillsql:tx:{}", uuid::Uuid::new_v4());
    let (window, view) = open_workbench_sized(cx, Arc::clone(&services), false, 1360., 800.);
    let two = Two { window, view, dir };
    two.act(cx, |view, _| {
        view.model.connections.rows.push(record_for("cache", "cache", Engine::Redis));
        view.model.connections.status.insert("cache".into(), LinkStatus::Connected);
    });
    let second = if layout == Layout::OtherDb { homes[1] } else { homes[0] };
    let blank = cx.update(|cx| cx.new(|_| crate::app::views::redis::RedisPane::new(Arc::clone(&services))));
    let tabs = [(); 2].map(|_| (String::new(), blank.clone(), 0));
    let mut out = Bench { two, services, fake, port, tabs, prefix };
    for db in [homes[0], second] {
        out.server(db, &format!("SET {} old", out.key("alpha"))).unwrap();
        out.server(db, &format!("SET {} old", out.key("beta"))).unwrap();
    }
    // 同一个库的第二个标签：固定打开其中一个键。
    let specs = [format!("{}", homes[0]), if layout == Layout::OtherDb { second.to_string() } else { format!("{second}|{}", out.key("beta")) }];
    for (index, spec) in specs.iter().enumerate() {
        out.two.perform(cx, &format!("open-redis:cache|cache|{spec}"));
        let pane = out.two.act(cx, |view, _| view.redis());
        idle(cx, &out.two, &pane);
        out.tabs[index] = (out.two.active(cx).unwrap(), pane, [homes[0], second][index]);
    }
    assert_ne!(out.tabs[0].0, out.tabs[1].0, "{layout:?}: 两个标签");
    if layout == Layout::Split {
        out.two.perform(cx, "split-move-tab");
        assert!(out.two.act(cx, |view, _| view.model.split_shown()));
    }
    if let Some(fake) = &out.fake {
        fake.forget();
    }
    out
}

impl Bench {
    fn key(&self, name: &str) -> String {
        // 集群上让几个键落在同一个槽。
        format!("{{{}}}:{name}", self.prefix)
    }

    /// 不经过任何标签，直接在服务器上执行。
    fn server(&self, db: u8, line: &str) -> Result<app_redis::ExecOutcome, app_redis::WriteError> {
        let services = Arc::clone(&self.services);
        let mut words = line.split(' ').map(str::to_owned);
        let command = words.next().unwrap();
        let args = words.collect();
        block(async move { app_redis::exec(&services.connections, "cache", "server#0", db, command, args, true).await })
    }

    fn value(&self, tab: usize, name: &str) -> Option<String> {
        self.server(self.tabs[tab].2, &format!("GET {}", self.key(name))).unwrap().reply.text
    }

    fn go(&self, cx: &mut Cx, tab: usize) {
        let id = self.tabs[tab].0.clone();
        self.two.act(cx, |view, cx| {
            view.pick_tab(&id, cx);
        });
        self.two.frames(cx);
        idle(cx, &self.two, &self.tabs[tab].1);
    }

    fn run(&self, cx: &mut Cx, tab: usize, id: &str) {
        cx.update(|cx| self.tabs[tab].1.update(cx, |pane, cx| pane.command(id, cx)));
        idle(cx, &self.two, &self.tabs[tab].1);
    }

    /// 在标签的控制台里执行（`@x` 换成本次用例的键），返回写进记录的结果。
    fn console(&self, cx: &mut Cx, tab: usize, line: &str) -> String {
        let line = line.split(' ').map(|word| word.strip_prefix('@').map_or_else(|| word.to_owned(), |name| self.key(name))).collect::<Vec<_>>().join(" ");
        cx.update(|cx| self.tabs[tab].1.update(cx, |pane, _| pane.set_command(&line)));
        self.run(cx, tab, "redis-exec");
        if cx.update(|cx| self.tabs[tab].1.read(cx).confirm_open()) {
            self.run(cx, tab, "redis-confirm");
        }
        self.last(cx, tab)
    }

    fn last(&self, cx: &mut Cx, tab: usize) -> String {
        cx.update(|cx| self.tabs[tab].1.read(cx).console_log().back().map(|entry| entry.output.clone()).unwrap_or_default())
    }

    fn tx(&self, cx: &mut Cx, tab: usize) -> Option<TxView> {
        cx.update(|cx| self.tabs[tab].1.read(cx).transaction())
    }

    fn error(&self, cx: &mut Cx, tab: usize) -> String {
        cx.update(|cx| self.tabs[tab].1.read(cx).error().to_owned())
    }

    fn unverified(&self, cx: &mut Cx, tab: usize) -> bool {
        cx.update(|cx| self.tabs[tab].1.read(cx).outcome_unverified())
    }

    /// 画面上有没有这个控件。
    fn shows(&self, cx: &mut Cx, id: &'static str) -> bool {
        self.two.frames(cx);
        cx.update_window(self.two.window, |_, window, _| window.try_find(id).is_some()).unwrap()
    }

    fn click(&self, cx: &mut Cx, id: &'static str) {
        self.two.frames(cx);
        cx.update_window(self.two.window, |_, window, cx| window.click(id, cx)).unwrap();
        self.two.frames(cx);
    }

    fn guard(&self, cx: &mut Cx) -> Option<GuardCause> {
        self.two.act(cx, |view, _| view.model.transaction_guard.as_ref().map(|guard| guard.cause))
    }

    fn discard_from_guard(&self, cx: &mut Cx) {
        self.click(cx, "tx-guard-rollback");
        self.two.wait(cx, "事务没有放弃", |view, _| view.model.transaction_guard.is_none());
    }

    fn tab_open(&self, cx: &mut Cx, tab: usize) -> bool {
        let id = self.tabs[tab].0.clone();
        self.two.act(cx, |view, _| view.model.tabs.iter().any(|open| open.id == id))
    }

    /// 0 号标签开一个事务，排进一条写入。
    fn begin(&self, cx: &mut Cx) {
        self.go(cx, 0);
        self.console(cx, 0, "MULTI");
        let queued = self.console(cx, 0, "SET @alpha mine");
        assert!(queued.contains("QUEUED"), "{queued}");
        assert_eq!(self.tx(cx, 0).map(|tx| (tx.multi, tx.queued.len(), tx.lost)), Some((true, 1, false)));
    }

    /// 只切断事务连接。
    fn cut_transaction(&self) {
        match &self.fake {
            Some(fake) => fake.cut(),
            None => {
                let list = self.server(0, "CLIENT LIST").unwrap().reply.text.unwrap();
                let db = format!(" db={} ", self.tabs[0].2);
                let held: Vec<_> = list.lines().filter(|line| line.contains(&db) && !line.contains(" multi=-1 ")).collect();
                assert_eq!(held.len(), 1, "只有这一条事务连接：{held:?}");
                let id = held[0].split(' ').find_map(|word| word.strip_prefix("id=")).unwrap();
                self.server(0, &format!("CLIENT KILL ID {id}")).unwrap();
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    fn done(self, cx: &mut Cx) {
        if self.fake.is_none() {
            let cluster = self.services.connections.redis_handle("cache").is_some_and(|(handle, _)| handle.is_cluster());
            for db in if cluster { vec![0] } else { vec![14, 15] } {
                for name in ["alpha", "beta", "gamma"] {
                    self.server(db, &format!("DEL {}", self.key(name))).unwrap();
                }
            }
        }
        self.services.connections.disconnect("cache");
        self.two.done(cx);
    }
}

type Case = (&'static str, fn(&mut Cx, &Bench));

/// 单机上的全部动作。
const CASES: &[Case] = &[
    ("别的标签 MULTI", other_multi),
    ("别的标签写入", other_write),
    ("别的标签 EXEC", other_exec),
    ("别的标签 DISCARD", other_discard),
    ("WATCH 的键被别的标签改了", watch_conflict),
    ("只有 WATCH", watch_only),
    ("EXEC 里个别命令出错", exec_partly),
    ("服务器拒绝排队", exec_aborted),
    ("同标签的键浏览写入", browse_write),
    ("关闭标签", close_tab),
    ("批量关闭", close_many),
    ("移动与窄窗合并", move_tab),
    ("切库", switch_db),
    ("改名", rename),
    ("断开连接", disconnect),
    ("关闭窗口", close_window),
    ("删除连接", delete_connection),
    ("改成只读", read_only),
    ("事务连接断线", cut),
    ("改变连接状态的命令", stateful),
];

fn other_multi(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    bench.go(cx, 1);
    bench.console(cx, 1, "MULTI");
    bench.console(cx, 1, "SET @beta theirs");
    assert_eq!((bench.tx(cx, 0).unwrap().queued.len(), bench.tx(cx, 1).unwrap().queued.len()), (1, 1), "各排各的");
    bench.console(cx, 1, "EXEC");
    assert_eq!(bench.value(1, "beta").as_deref(), Some("theirs"));
    assert_eq!(bench.value(0, "alpha").as_deref(), Some("old"), "别人的 EXEC 不执行我的命令");
    assert!(bench.tx(cx, 1).is_none() && bench.tx(cx, 0).is_some());
    bench.go(cx, 0);
    bench.console(cx, 0, "DISCARD");
    assert!(bench.tx(cx, 0).is_none());
    assert_eq!(bench.value(0, "alpha").as_deref(), Some("old"));
}

fn other_write(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    assert!(bench.shows(cx, "redis-transaction") && bench.shows(cx, "redis-tx-queued"), "看得到事务进行中");
    let report = cx.update(|cx| bench.tabs[0].1.update(cx, |pane, _| pane.runs().take_report()));
    assert!(report.is_none(), "只是排队，不记成写入完成：{report:?}");
    bench.go(cx, 1);
    let reply = bench.console(cx, 1, "SET @beta theirs");
    assert!(!reply.contains("QUEUED"), "{reply}");
    assert_eq!(bench.value(1, "beta").as_deref(), Some("theirs"), "立即执行");
    assert!(bench.tx(cx, 1).is_none());
    bench.go(cx, 0);
    bench.console(cx, 0, "EXEC");
    assert_eq!(bench.value(0, "alpha").as_deref(), Some("mine"));
    assert!(bench.tx(cx, 0).is_none() && !bench.shows(cx, "redis-transaction"));
}

fn other_exec(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    bench.go(cx, 1);
    let reply = bench.console(cx, 1, "EXEC");
    assert!(reply.contains("without MULTI"), "{reply}");
    assert_eq!(bench.value(0, "alpha").as_deref(), Some("old"));
    assert_eq!(bench.tx(cx, 0).unwrap().queued.len(), 1);
}

fn other_discard(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    bench.go(cx, 1);
    let reply = bench.console(cx, 1, "DISCARD");
    assert!(reply.contains("without MULTI"), "{reply}");
    bench.go(cx, 0);
    bench.console(cx, 0, "EXEC");
    assert_eq!(bench.value(0, "alpha").as_deref(), Some("mine"), "事务还在，能提交");
}

fn watch_conflict(cx: &mut Cx, bench: &Bench) {
    bench.go(cx, 0);
    bench.console(cx, 0, "WATCH @alpha");
    bench.begin(cx);
    bench.server(bench.tabs[0].2, &format!("SET {} theirs", bench.key("alpha"))).unwrap();
    let reply = bench.console(cx, 0, "EXEC");
    assert!(reply.contains("没有执行"), "{reply}");
    let ok = cx.update(|cx| bench.tabs[0].1.read(cx).console_log().back().unwrap().ok);
    assert!(!ok, "整批没执行不能显示成功");
    let report = cx.update(|cx| bench.tabs[0].1.update(cx, |pane, _| pane.runs().take_report())).unwrap();
    assert!(matches!(report.end, crate::app::views::writes::End::Failed(_)), "{report:?}");
    assert_eq!(bench.value(0, "alpha").as_deref(), Some("theirs"));
}

fn watch_only(cx: &mut Cx, bench: &Bench) {
    bench.go(cx, 0);
    bench.console(cx, 0, "WATCH @alpha");
    assert_eq!(bench.tx(cx, 0).map(|tx| tx.multi), Some(false));
    let reply = bench.console(cx, 0, "SET @beta now");
    assert!(!reply.contains("QUEUED"), "{reply}");
    assert_eq!(bench.value(0, "beta").as_deref(), Some("now"));
    bench.go(cx, 1);
    bench.console(cx, 1, "UNWATCH");
    assert!(bench.tx(cx, 0).is_some(), "别的标签取消不了我的监视");
    bench.go(cx, 0);
    bench.click(cx, "redis-tx-discard");
    bench.run(cx, 0, "redis-confirm");
    assert!(bench.tx(cx, 0).is_none());
}

fn exec_partly(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    bench.console(cx, 0, "INCR @beta");
    let reply = bench.console(cx, 0, "EXEC");
    assert!(reply.contains("not an integer"), "{reply}");
    assert_eq!(bench.value(0, "alpha").as_deref(), Some("mine"), "其余已生效");
    let note = cx.update(|cx| bench.tabs[0].1.read(cx).note().to_owned());
    assert!(note.contains("1 条出错"), "{note}");
    assert!(!bench.unverified(cx, 0) && bench.tx(cx, 0).is_none());
}

fn exec_aborted(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    bench.console(cx, 0, "NOSUCH x");
    assert!(bench.tx(cx, 0).unwrap().refused);
    let reply = bench.console(cx, 0, "EXEC");
    assert!(reply.contains("EXECABORT") || reply.contains("discarded"), "{reply}");
    assert!(bench.tx(cx, 0).is_none(), "服务器已经结束了事务");
    assert_eq!(bench.value(0, "alpha").as_deref(), Some("old"));
}

fn browse_write(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    let beta = bench.key("beta");
    let at = cx.update(|cx| bench.tabs[0].1.read(cx).keys().iter().position(|item| item.name == beta)).expect("键在列表里");
    bench.run(cx, 0, &format!("redis-select:{at}"));
    for id in ["redis-delete".to_owned(), format!("redis-tpl-delete:{beta}")] {
        bench.run(cx, 0, &id);
        if cx.update(|cx| bench.tabs[0].1.read(cx).confirm_open()) {
            bench.run(cx, 0, "redis-confirm");
        }
        let error = bench.error(cx, 0);
        assert!(error.contains("事务进行中"), "{id}: {error}");
    }
    assert_eq!(bench.value(0, "beta").as_deref(), Some("old"), "没有删");
    assert_eq!(bench.tx(cx, 0).unwrap().queued.len(), 1, "也没有排进事务");
}

fn close_tab(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    bench.two.perform(cx, "close-tab");
    assert_eq!(bench.guard(cx), Some(GuardCause::CloseTab));
    assert!(bench.shows(cx, "transaction-guard-dialog") && !bench.shows(cx, "tx-guard-commit"), "只能放弃，不能替用户 EXEC");
    bench.click(cx, "tx-guard-cancel");
    assert!(bench.tab_open(cx, 0) && bench.tx(cx, 0).is_some(), "取消后原样");
    bench.two.perform(cx, "close-tab");
    bench.discard_from_guard(cx);
    assert!(!bench.tab_open(cx, 0) && bench.tab_open(cx, 1));
    assert!(bench.services.connections.redis_transactions().open().is_empty());
    assert_eq!(bench.value(0, "alpha").as_deref(), Some("old"));
    if let Some(fake) = &bench.fake {
        assert_eq!(fake.dbs_of("DISCARD"), [bench.tabs[0].2], "发了 DISCARD 再放掉");
        assert!(fake.dbs_of("EXEC").is_empty());
    }
}

fn close_many(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    bench.two.act(cx, |view, _| view.model.close_unmodified());
    assert!(bench.tab_open(cx, 0), "“关闭未修改”留下有事务的标签");
    let ids: Vec<String> = bench.tabs.iter().map(|tab| tab.0.clone()).filter(|id| bench.two.act(cx, |view, _| view.model.tabs.iter().any(|tab| &tab.id == id))).collect();
    bench.two.act(cx, |view, _| view.model.close_sequence(ids));
    assert_eq!(bench.guard(cx), Some(GuardCause::CloseTab));
    bench.discard_from_guard(cx);
    assert!(!bench.tab_open(cx, 0) && !bench.tab_open(cx, 1));
}

fn move_tab(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    bench.two.perform(cx, "split-move-tab");
    assert_eq!(bench.tx(cx, 0).map(|tx| tx.queued.len()), Some(1), "跟着标签走");
    for width in [900, 1360] {
        bench.two.act(cx, |view, cx| {
            view.model.set_width(width);
            cx.notify();
        });
        bench.go(cx, 0);
        assert!(bench.shows(cx, "redis-transaction"), "{width}");
    }
    let holder = bench.two.act(cx, |view, _| view.redis());
    assert_eq!(holder.entity_id(), bench.tabs[0].1.entity_id(), "还是同一个页面");
    bench.console(cx, 0, "EXEC");
    assert_eq!(bench.value(0, "alpha").as_deref(), Some("mine"));
}

fn switch_db(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    let (home, away) = (bench.tabs[0].2, 7);
    let shown = |cx: &mut Cx| cx.update(|cx| bench.tabs[0].1.read(cx).database().to_owned());
    for by_console in [false, true] {
        if by_console {
            bench.console(cx, 0, &format!("SELECT {away}"));
        } else {
            bench.run(cx, 0, &format!("redis-db-pick:{away}"));
        }
        bench.two.frames(cx);
        assert_eq!(bench.guard(cx), Some(GuardCause::SwitchDb), "控制台={by_console}");
        bench.click(cx, "tx-guard-cancel");
        assert_eq!(shown(cx), home.to_string());
        assert!(bench.tx(cx, 0).is_some());
    }
    bench.run(cx, 0, &format!("redis-db-pick:{away}"));
    bench.two.frames(cx);
    bench.discard_from_guard(cx);
    idle(cx, &bench.two, &bench.tabs[0].1);
    assert_eq!(shown(cx), away.to_string());
    assert!(bench.tx(cx, 0).is_none());
    assert_eq!(bench.value(0, "alpha").as_deref(), Some("old"));
}

fn save(bench: &Bench, change: impl FnOnce(&mut ConnectionDraft)) {
    let services = Arc::clone(&bench.services);
    let mut draft = draft(bench.port);
    change(&mut draft);
    block(async move { services.connections.save(draft, SecretInput::default()).await.map(|_| ()).map_err(|error| error.message()).unwrap() });
}

fn rename(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    save(bench, |draft| {
        draft.name = "renamed".into();
        draft.env = "test".into();
    });
    let services = Arc::clone(&bench.services);
    block(async move {
        let group = services.connections.save_group(None, "team".into()).await.map_err(|error| error.message()).unwrap();
        services.connections.assign_group("cache", Some(&group.id)).await.unwrap();
    });
    assert_eq!(bench.tx(cx, 0).map(|tx| (tx.lost, tx.queued.len())), Some((false, 1)), "改名、换环境和分组不动事务");
    bench.console(cx, 0, "SET @beta mine");
    bench.console(cx, 0, "EXEC");
    assert_eq!((bench.value(0, "alpha").as_deref(), bench.value(0, "beta").as_deref()), (Some("mine"), Some("mine")));
}

fn disconnect(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    bench.two.act(cx, |view, _| view.model.connections.selected = Some("cache".into()));
    bench.two.perform(cx, "conn-disconnect");
    assert_eq!(bench.guard(cx), Some(GuardCause::Disconnect));
    bench.click(cx, "tx-guard-cancel");
    assert!(bench.services.connections.redis_handle("cache").is_some() && bench.tx(cx, 0).is_some());
    // 绕过界面直接断开（比如会话被重建）：事务标为失效，不会悄悄消失。
    let (services, live) = (Arc::clone(&bench.services), bench.fake.is_none());
    block(async move {
        services.connections.disconnect("cache");
        assert!(services.connections.open("cache", secret(live)).await.unwrap().connected);
    });
    lost_until_acknowledged(cx, bench);
}

fn close_window(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    assert!(!bench.two.act(cx, |view, cx| view.allow_close(cx)));
    assert_eq!(bench.guard(cx), Some(GuardCause::Quit));
    bench.click(cx, "tx-guard-cancel");
    assert!(bench.tx(cx, 0).is_some());
}

fn delete_connection(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    bench.two.act(cx, |view, _| view.model.connections.selected = Some("cache".into()));
    bench.two.perform(cx, "conn-delete");
    bench.two.perform(cx, "conn-delete-confirm");
    assert_eq!(bench.guard(cx), Some(GuardCause::DeleteConnection));
    bench.click(cx, "tx-guard-cancel");
    let services = Arc::clone(&bench.services);
    assert_eq!(block(async move { services.connections.list().await.unwrap().len() }), 1, "没有删");
    assert!(bench.tx(cx, 0).is_some());
}

/// 编辑器里的改动：只改名直接保存，改只读先问。
fn read_only(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    for (relink, expect) in [(false, None), (true, Some(GuardCause::SaveConnection))] {
        let port = bench.port;
        bench.two.act(cx, |view, _| {
            let mut edited = draft(port);
            edited.name = "cache".into();
            edited.read_only = relink;
            let row = view.model.connections.rows.iter_mut().find(|row| row.saved.id == "cache").unwrap();
            row.saved = crate::connections::model::normalize(&draft(port), "cache".into()).unwrap();
            view.model.connections.editor = Some(edited);
        });
        bench.two.perform(cx, "conn-save");
        assert_eq!(bench.guard(cx), expect, "只读={relink}");
        assert_eq!(bench.tx(cx, 0).map(|tx| tx.lost), Some(false));
    }
    bench.click(cx, "tx-guard-cancel");
    assert!(bench.tx(cx, 0).is_some());
}

fn lost_until_acknowledged(cx: &mut Cx, bench: &Bench) {
    assert_eq!(bench.tx(cx, 0).map(|tx| tx.lost), Some(true));
    assert!(bench.shows(cx, "redis-tx-ack"));
    for line in ["SET @beta direct", "EXEC", "GET @beta", "MULTI"] {
        let reply = bench.console(cx, 0, line);
        assert!(reply.contains("作废"), "{line}: {reply}");
    }
    assert_eq!((bench.value(0, "alpha").as_deref(), bench.value(0, "beta").as_deref()), (Some("old"), Some("old")), "没有变成直接执行");
    bench.click(cx, "redis-tx-ack");
    assert!(bench.tx(cx, 0).is_none());
    bench.console(cx, 0, "SET @beta direct");
    assert_eq!(bench.value(0, "beta").as_deref(), Some("direct"), "确认之后照常");
}

fn cut(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    bench.cut_transaction();
    let reply = bench.console(cx, 0, "SET @beta queued");
    assert!(reply.contains("作废") && reply.contains('1'), "{reply}");
    assert!(!bench.unverified(cx, 0), "排队的命令肯定没执行，不是结果未知");
    lost_until_acknowledged(cx, bench);
}

fn stateful(cx: &mut Cx, bench: &Bench) {
    bench.begin(cx);
    for line in ["CLIENT REPLY OFF", "HELLO 2", "SUBSCRIBE news", "AUTH nobody"] {
        let reply = bench.console(cx, 0, line);
        assert!(!reply.contains("QUEUED"), "{line}: {reply}");
        assert_eq!(bench.tx(cx, 0).map(|tx| (tx.queued.len(), tx.refused)), Some((1, false)), "{line}: 没有发到事务连接上");
    }
    bench.console(cx, 0, "EXEC");
    assert_eq!(bench.value(0, "alpha").as_deref(), Some("mine"));
}

/// 集群：五个命令都不发，共用连接上不留状态。
fn cluster_refuses(cx: &mut Cx, bench: &Bench) {
    for tab in [0, 1] {
        bench.go(cx, tab);
        for line in ["MULTI", "WATCH @alpha", "EXEC", "DISCARD", "UNWATCH"] {
            let reply = bench.console(cx, tab, line);
            assert!(reply.contains("集群") && reply.contains("没有发送"), "{line}: {reply}");
            // 绕过页面也一样。
            assert!(bench.server(0, line).unwrap_err().message().contains("集群"), "{line}");
        }
        // 其他只改变一条连接状态的命令也不发；读取客户端信息照常。
        for line in ["CLIENT REPLY OFF", "CLIENT SETNAME x", "HELLO 2", "AUTH nobody", "SUBSCRIBE news", "RESET", "READONLY"] {
            let reply = bench.console(cx, tab, line);
            assert!(reply.contains("没有发送"), "{line}: {reply}");
        }
        assert!(bench.server(0, "CLIENT ID").is_ok());
        assert!(bench.tx(cx, tab).is_none());
        for (index, name) in ["alpha", "beta", "gamma"].into_iter().enumerate() {
            let reply = bench.console(cx, tab, &format!("SET @{name} v{tab}{index}"));
            assert!(!reply.contains("QUEUED"), "{reply}");
            assert_eq!(bench.value(tab, name), Some(format!("v{tab}{index}")));
        }
    }
    if let Some(fake) = &bench.fake {
        for word in ["MULTI", "WATCH", "EXEC", "DISCARD", "UNWATCH", "HELLO", "AUTH", "SUBSCRIBE", "RESET", "READONLY"] {
            assert!(fake.dbs_of(word).is_empty(), "{word} 不能发出去");
        }
    }
    // 没有事务可保护：关标签、移动都不拦。
    bench.go(cx, 0);
    bench.two.perform(cx, "split-move-tab");
    bench.two.perform(cx, "close-tab");
    assert_eq!(bench.guard(cx), None);
}

fn matrix(cx: &mut Cx, live: bool) {
    let mut ran = 0;
    for layout in LAYOUTS {
        for (name, case) in CASES {
            println!("单机 {layout:?} {name}");
            let cx = &mut cx.new_app();
            let bench = bench(cx, live, false, layout);
            case(cx, &bench);
            bench.done(cx);
            ran += 1;
        }
        // 集群只有 0 号库。
        if layout != Layout::OtherDb {
            println!("集群 {layout:?}");
            let cx = &mut cx.new_app();
            let bench = bench(cx, live, true, layout);
            cluster_refuses(cx, &bench);
            bench.done(cx);
            ran += 1;
        }
    }
    println!("事务矩阵 真实={live} 跑完 {ran} 组");
    assert_eq!(ran, LAYOUTS.len() * CASES.len() + 2);
}

#[gpui_kit::test]
fn a_console_transaction_belongs_to_its_tab(cx: &mut gpui_kit::TestAppContext) {
    matrix(cx, false);
}

#[gpui_kit::test]
#[ignore = "requires the Redis and Redis Cluster development fixtures"]
fn live_a_console_transaction_belongs_to_its_tab(cx: &mut gpui_kit::TestAppContext) {
    let _one = LIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    matrix(cx, true);
}

/// EXEC 发出后断线：可能已经执行，按结果未知处理；核对时回到事务所在的库。
#[gpui_kit::test]
fn exec_cut_off_midway_is_unknown(cx: &mut gpui_kit::TestAppContext) {
    let bench = bench(cx, false, false, Layout::OtherDb);
    bench.begin(cx);
    let fake = bench.fake.as_ref().unwrap();
    fake.drop_on("EXEC");
    bench.console(cx, 0, "EXEC");
    assert!(bench.unverified(cx, 0) && bench.tx(cx, 0).is_none());
    assert_eq!(fake.dbs_of("EXEC").len(), 1, "不重发");
    bench.done(cx);
}

/// EXEC 已经发出、还没有回执：不能放弃，也不能关标签。
#[gpui_kit::test]
fn a_sent_exec_cannot_be_discarded(cx: &mut gpui_kit::TestAppContext) {
    let bench = bench(cx, false, false, Layout::SameDb);
    bench.begin(cx);
    let book = bench.services.connections.redis_transactions();
    let owner = cx.update(|cx| bench.tabs[0].1.read(cx).item().to_owned());
    let held = book.held("cache", &owner).unwrap();
    book.update(held.id, |view| view.executing = true);
    bench.two.perform(cx, "close-tab");
    assert!(bench.guard(cx).is_none() && bench.tab_open(cx, 0));
    assert_eq!(bench.two.act(cx, |view, _| view.model.notice_key), Some("transaction.guard.redisExecuting"));
    let services = Arc::clone(&bench.services);
    assert!(block(async move { app_redis::discard_transaction(&services.connections, "cache", &owner).await }).is_err());
    book.update(held.id, |view| view.executing = false);
    bench.done(cx);
}

impl Bench {
    /// 发出一条命令，停在服务器已经执行、回执还没回来的时候。
    fn send_held(&self, cx: &mut Cx, line: &str) {
        let fake = self.fake.as_ref().unwrap();
        let word = line.split(' ').next().unwrap();
        fake.hold(word);
        let line = line.replace('@', &format!("{{{}}}:", self.prefix));
        cx.update(|cx| self.tabs[0].1.update(cx, |pane, cx| {
            pane.set_command(&line);
            pane.command("redis-exec", cx);
            if pane.confirm_open() {
                pane.command("redis-confirm", cx);
            }
        }));
        self.two.wait(cx, &format!("{word} 没有发出"), |_, _| fake.holding() == 1);
    }
}

/// MULTI、WATCH 的回执回来之前标签已经关掉（或连接已经断开）：不登记，也不在服务器上留下连接。
#[gpui_kit::test]
fn a_transaction_opened_too_late_is_dropped(cx: &mut gpui_kit::TestAppContext) {
    for word in ["MULTI", "WATCH @alpha"] {
        for closing in [true, false] {
            let cx = &mut cx.new_app();
            let bench = bench(cx, false, false, Layout::SameDb);
            let fake = bench.fake.clone().unwrap();
            bench.go(cx, 0);
            let before = fake.open_conns();
            bench.send_held(cx, word);
            assert_eq!(fake.open_conns(), before + 1, "{word}: 事务用单独的连接");
            if closing {
                bench.two.perform(cx, "close-tab");
                assert!(!bench.tab_open(cx, 0) && bench.guard(cx).is_none(), "{word}: 还没有东西可丢，直接关掉");
            } else {
                bench.services.connections.disconnect("cache");
            }
            fake.release();
            bench.two.wait(cx, &format!("{word} 关标签={closing}: 事务连接没有放掉"), |_, _| fake.open_conns() <= if closing { before } else { 0 });
            assert_eq!(bench.services.connections.redis_transactions().open(), Vec::new(), "{word} 关标签={closing}");
            bench.done(cx);
        }
    }
}

/// 命令还在做发送前的检查，标签就关掉了：不发 MULTI、WATCH。
#[gpui_kit::test]
fn a_closed_tab_cannot_open_a_transaction(cx: &mut gpui_kit::TestAppContext) {
    let bench = bench(cx, false, false, Layout::SameDb);
    let fake = bench.fake.clone().unwrap();
    bench.go(cx, 0);
    let owner = cx.update(|cx| bench.tabs[0].1.read(cx).item().to_owned());
    bench.two.perform(cx, "close-tab");
    assert!(!bench.tab_open(cx, 0));
    for (word, args) in [("MULTI", vec![]), ("WATCH", vec![bench.key("alpha")])] {
        let (services, owner) = (Arc::clone(&bench.services), owner.clone());
        let sent = block(async move { app_redis::exec(&services.connections, "cache", &owner, 3, word.into(), args, true).await });
        assert!(sent.unwrap_err().message().contains("标签已关闭"), "{word}");
        assert!(fake.dbs_of(word).is_empty(), "{word}");
    }
    assert_eq!(bench.services.connections.redis_transactions().open(), Vec::new());
    bench.done(cx);
}

/// EXEC 已经发出时会话被判断开：结果待定，不能说没有执行，也不能确认作废；以最终回执为准。
#[gpui_kit::test]
fn a_sent_exec_stays_pending_when_the_session_drops(cx: &mut gpui_kit::TestAppContext) {
    for receipt in [true, false] {
        let cx = &mut cx.new_app();
        let bench = bench(cx, false, false, Layout::SameDb);
        let fake = bench.fake.clone().unwrap();
        bench.begin(cx);
        bench.send_held(cx, "EXEC");
        bench.services.connections.disconnect("cache");
        assert_eq!(bench.tx(cx, 0).map(|tx| (tx.executing, tx.lost)), Some((true, false)));
        for id in ["redis-tx-ack", "redis-tx-exec", "redis-tx-discard"] {
            assert!(!bench.shows(cx, id), "{id}: 等结果时没有可以做的");
        }
        cx.update(|cx| bench.tabs[0].1.update(cx, |pane, cx| pane.command("redis-tx-ack", cx)));
        assert!(bench.tx(cx, 0).is_some(), "不能确认作废");
        let text = cx.update_window(bench.two.window, |_, window, _| window.find("redis-transaction").label().unwrap_or_default().to_string()).unwrap();
        assert!(text.contains("EXEC 已发出") && !text.contains("没有执行"), "{text}");
        if !receipt {
            fake.cut();
        }
        fake.release();
        idle(cx, &bench.two, &bench.tabs[0].1);
        assert_eq!(bench.tx(cx, 0), None);
        assert_eq!(bench.unverified(cx, 0), !receipt);
        assert_eq!(bench.last(cx, 0).contains("OK"), receipt, "{}", bench.last(cx, 0));
        assert_eq!(fake.value(bench.tabs[0].2, &bench.key("alpha")).as_deref(), Some("mine"));
        assert_eq!(fake.dbs_of("EXEC").len(), 1, "不重发");
        bench.done(cx);
    }
}

/// 集群里的阻塞命令走键所在节点的单独连接：等待期间别的命令照常返回。
#[gpui_kit::test]
fn a_blocking_command_on_a_cluster_waits_alone(cx: &mut gpui_kit::TestAppContext) {
    for line in ["BLPOP @list 0", "BLMOVE @list @other LEFT RIGHT 0", "BLMPOP 0 1 @list LEFT", "XREAD BLOCK 0 STREAMS @stream 0", "XREADGROUP GROUP streams me BLOCK 0 STREAMS @stream >"] {
        let cx = &mut cx.new_app();
        let bench = bench(cx, false, true, Layout::SameDb);
        let fake = bench.fake.clone().unwrap();
        let word = line.split(' ').next().unwrap();
        bench.send_held(cx, line);
        // 共用连接被占住的话，这里一直等不到。
        assert_eq!(bench.value(1, "alpha").as_deref(), Some("old"), "{line}");
        let ran = fake.ran();
        let conn = |word: &str| ran.iter().rev().find(|ran| ran.args[0] == word).unwrap().conn;
        assert_ne!(conn(word), conn("GET"), "{line}");
        fake.release();
        idle(cx, &bench.two, &bench.tabs[0].1);
        assert!(bench.last(cx, 0).contains("OK"), "{line}: {}", bench.last(cx, 0));
        assert_eq!(fake.dbs_of(word).len(), 1, "{line}: 只发一次");

        // 槽搬走时服务器没有执行：按它给的地址再发。
        fake.forget();
        fake.reject_once(word, &format!("MOVED 1 127.0.0.1:{}", fake.port));
        let reply = bench.console(cx, 0, line);
        assert!(reply.contains("OK"), "{line}: {reply}");
        assert_eq!(fake.dbs_of(word).len(), 1, "{line}");

        // 断线：可能已经取走，结果未知，不重发。
        fake.forget();
        fake.drop_on(word);
        bench.console(cx, 0, line);
        assert!(bench.unverified(cx, 0), "{line}");
        assert_eq!(fake.dbs_of(word).len(), 1, "{line}: 不重发");
        bench.done(cx);
    }
}

/// 真实集群：一个标签阻塞着，另一个标签读写同一个节点上的键照常完成，写入正好把它唤醒。
#[gpui_kit::test]
#[ignore = "requires the Redis Cluster development fixture"]
fn live_a_blocking_command_on_a_cluster_waits_alone(cx: &mut gpui_kit::TestAppContext) {
    let _one = LIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let bench = bench(cx, true, true, Layout::SameDb);
    let gamma = bench.key("gamma");
    let (services, key) = (Arc::clone(&bench.services), gamma.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    crate::app::views::grid::runtime_for_views().spawn(async move {
        let _ = tx.send(app_redis::exec(&services.connections, "cache", "a#1", 0, "BLPOP".into(), vec![key, "0".into()], true).await);
    });
    // 等它真的在服务器上阻塞住。
    let blocked = || {
        let services = Arc::clone(&bench.services);
        let clients = block(async move { app_redis::clients(&services.connections, "cache", String::new()).await }).expect("CLIENT LIST");
        clients.iter().any(|client| client.cmd == "blpop")
    };
    let started = std::time::Instant::now();
    while !blocked() {
        assert!(started.elapsed().as_secs() < 20, "BLPOP 没有发出");
        std::thread::yield_now();
    }
    assert_eq!(bench.value(1, "alpha").as_deref(), Some("old"));
    assert!(rx.try_recv().is_err(), "BLPOP 还在等");
    bench.server(0, &format!("RPUSH {gamma} job")).unwrap();
    let reply = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("没有被唤醒").unwrap().reply;
    assert!(format!("{reply:?}").contains("job"), "{reply:?}");
    assert_eq!(bench.server(0, &format!("LLEN {gamma}")).unwrap().reply.int, Some(0), "只取一次");
    bench.done(cx);
}

/// 从旁边切断一个服务的全部连接。真实服务上只切断它开始之后新出现的客户端，不碰别人的。
struct Cutter {
    fake: Option<FakeRedis>,
    admin: Option<(Arc<AppServices>, Vec<String>, std::path::PathBuf)>,
}

fn clients(services: &Arc<AppServices>) -> Vec<(String, String)> {
    let services = Arc::clone(services);
    let found = block(async move { app_redis::clients(&services.connections, "cache", String::new()).await }).expect("CLIENT LIST");
    found.into_iter().map(|client| (client.node, client.id)).collect()
}

impl Cutter {
    fn live(cluster: bool) -> Self {
        let dir = std::env::temp_dir().join(format!("rillsql-shell-redis-admin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = Arc::new(AppServices::new(Arc::new(Service::new_for_test(dir.join("connections.sqlite")))));
        let (setup, port) = (Arc::clone(&services), live_port(cluster));
        block(async move {
            setup.connections.save(draft(port), SecretInput::default()).await.map_err(|error| error.message()).unwrap();
            assert!(setup.connections.open("cache", secret(true)).await.expect("夹具没有连上").connected);
        });
        // 先各处走一遍，管理连接自己的客户端也都进名单。
        clients(&services);
        let known = clients(&services).into_iter().map(|(node, id)| format!("{node}/{id}")).collect();
        Self { fake: None, admin: Some((services, known, dir)) }
    }

    fn cut(&self) {
        if let Some(fake) = &self.fake {
            fake.cut();
        }
        if let Some((services, known, _)) = &self.admin {
            let mine: Vec<_> = clients(services).into_iter().filter(|(node, id)| !known.contains(&format!("{node}/{id}"))).collect();
            assert!(!mine.is_empty(), "没有可切断的连接");
            for (node, id) in mine {
                let services = Arc::clone(services);
                block(async move { app_redis::client_kill(&services.connections, "cache", node, id, true).await }).expect("CLIENT KILL");
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
}

/// 读取断线后自动再读一次：只读命令、浏览、扫描与诊断都不用用户重试；写入先确认连接，只发一次。
fn reads_reopen(cx: &mut Cx, live: bool, cluster: bool) {
    let admin = live.then(|| Cutter::live(cluster));
    let bench = bench(cx, live, cluster, Layout::SameDb);
    let cutter = admin.unwrap_or_else(|| Cutter { fake: bench.fake.clone(), admin: None });
    let db = bench.tabs[0].2;
    let alpha = bench.key("alpha");
    let mut read = 0;
    for what in ["get", "value", "key", "page", "scan", "all", "info", "keyspaces", "slowlog", "clients", "topology"] {
        // 逐页 SCAN 只用于单机；单机的拓扑不读网络。
        if what == if cluster { "scan" } else { "topology" } {
            continue;
        }
        cutter.cut();
        let (services, key) = (Arc::clone(&bench.services), alpha.clone());
        let result: Result<bool, String> = block(async move {
            let connections = &services.connections;
            match what {
                "get" => app_redis::exec(connections, "cache", "a#1", db, "GET".into(), vec![key], false).await.map(|out| out.reply.text.as_deref() == Some("old")).map_err(String::from),
                "value" => app_redis::read_full_string(connections, "cache", db, key).await.map(|text| text == "old"),
                "key" => app_redis::read_key(connections, "cache", db, key).await.map(|detail| detail.key_type == "string"),
                "page" => app_redis::memory_samples(connections, "cache", db, vec![key]).await.map(|sizes| sizes.len() == 1),
                "scan" => app_redis::scan_keys(connections, "cache", db, None, None, None).await.map(|_| true),
                "all" => {
                    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
                    let sink = Arc::clone(&events);
                    let options = crate::adapters::redis::scan::ScanOptions { pattern: None, count: 500, budget: 1_000_000 };
                    app_redis::scan_keyspace(connections, "cache", db, Default::default(), options, Default::default(), move |event| {
                        sink.lock().unwrap().push(format!("{event:?}"));
                        true
                    })
                    .await;
                    let events = events.lock().unwrap();
                    match events.iter().find(|event| event.starts_with("Failed")) {
                        Some(failed) => Err(failed.clone()),
                        None => Ok(events.iter().any(|event| event.contains(&key))),
                    }
                }
                "info" => app_redis::info(connections, "cache", String::new()).await.map(|found| !found.is_empty()),
                "keyspaces" => app_redis::list_keyspaces(connections, "cache").await.map(|found| found.iter().any(|item| item.db == db && item.keys > 0)),
                "slowlog" => app_redis::slowlog(connections, "cache", String::new(), 5).await.map(|_| true),
                "clients" => app_redis::clients(connections, "cache", String::new()).await.map(|_| true),
                _ => app_redis::topology(connections, "cache").await.map(|_| true),
            }
        });
        assert_eq!(result, Ok(true), "真实={live} 集群={cluster} {what}");
        read += 1;
    }
    cutter.cut();
    bench.server(db, &format!("SET {alpha} 1")).expect("空闲断线后写入照常");
    cutter.cut();
    bench.server(db, &format!("INCR {alpha}")).expect("空闲断线后写入照常");
    assert_eq!(bench.value(0, "alpha").as_deref(), Some("2"), "只加一次");
    println!("断线重读 真实={live} 集群={cluster} {read} 种读取");
    bench.done(cx);
    if let Some((services, _, dir)) = cutter.admin {
        services.connections.disconnect("cache");
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[gpui_kit::test]
fn reads_reopen_a_dropped_connection_once(cx: &mut gpui_kit::TestAppContext) {
    for cluster in [false, true] {
        reads_reopen(&mut cx.new_app(), false, cluster);
    }
}

#[gpui_kit::test]
#[ignore = "requires the Redis and Redis Cluster development fixtures"]
fn live_reads_reopen_a_dropped_connection_once(cx: &mut gpui_kit::TestAppContext) {
    let _one = LIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for cluster in [false, true] {
        reads_reopen(&mut cx.new_app(), true, cluster);
    }
}

/// 单机：会改变连接状态的命令各用各的连接，两个标签的普通命令都不受影响。查询编辑器里的脚本也一样。
fn stateful_commands_stay_apart(cx: &mut Cx, live: bool) {
    for layout in LAYOUTS {
        let cx = &mut cx.new_app();
        let bench = bench(cx, live, false, layout);
        let set = format!("EVAL \"return redis.call('SET',KEYS[1],'lua')\" 1 {}", bench.key("gamma"));
        for tab in [0, 1] {
            bench.go(cx, tab);
            for line in ["CLIENT SETNAME mine", "CLIENT NO-EVICT ON", "SUBSCRIBE news", "HELLO 2", "RESET", set.as_str()] {
                bench.console(cx, tab, line);
                for (other, name) in [(0, "alpha"), (1, "beta")] {
                    bench.go(cx, other);
                    let reply = bench.console(cx, other, &format!("SET @{name} after"));
                    assert!(reply.contains("OK"), "真实={live} {layout:?} {line}: {reply}");
                    assert_eq!(bench.value(other, name).as_deref(), Some("after"), "{line}");
                }
                bench.go(cx, tab);
            }
            if live {
                assert_eq!(bench.value(tab, "gamma").as_deref(), Some("lua"));
                assert_eq!(bench.server(bench.tabs[tab].2, "CLIENT GETNAME").unwrap().reply.text.unwrap_or_default(), "");
            }
        }
        bench.done(cx);
    }
}

#[gpui_kit::test]
fn stateful_commands_stay_on_their_own_connection(cx: &mut gpui_kit::TestAppContext) {
    stateful_commands_stay_apart(cx, false);
}

#[gpui_kit::test]
#[ignore = "requires the Redis development fixture"]
fn live_stateful_commands_stay_on_their_own_connection(cx: &mut gpui_kit::TestAppContext) {
    let _one = LIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    stateful_commands_stay_apart(cx, true);
}
