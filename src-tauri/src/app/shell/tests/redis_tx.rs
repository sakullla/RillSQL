//! 控制台事务归发起它的标签，覆盖同库、跨库、分屏与集群。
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
        self.two.render(cx);
        cx.update_window(self.two.window, |_, window, _| window.try_find(id).is_some()).unwrap()
    }

    fn click(&self, cx: &mut Cx, id: &'static str) {
        self.two.render(cx);
        cx.update_window(self.two.window, |_, window, cx| window.click(id, cx)).unwrap();
        self.two.render(cx);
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
        bench.two.render(cx);
        assert_eq!(bench.guard(cx), Some(GuardCause::SwitchDb), "控制台={by_console}");
        bench.click(cx, "tx-guard-cancel");
        assert_eq!(shown(cx), home.to_string());
        assert!(bench.tx(cx, 0).is_some());
    }
    bench.run(cx, 0, &format!("redis-db-pick:{away}"));
    bench.two.render(cx);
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

fn transaction_cases(cx: &mut Cx, live: bool) {
    use Layout::*;
    // 同库验证队列隔离，跨库验证落库，分屏验证焦点和生命周期。
    type Case = (&'static str, Layout, fn(&mut Cx, &Bench));
    let cases: &[Case] = &[
        ("别的标签 MULTI", SameDb, other_multi),
        ("别的标签写入", OtherDb, other_write),
        ("别的标签 EXEC", Split, other_exec),
        ("别的标签 DISCARD", SameDb, other_discard),
        ("WATCH 的键被别的标签改了", SameDb, watch_conflict),
        ("只有 WATCH", Split, watch_only),
        ("EXEC 里个别命令出错", OtherDb, exec_partly),
        ("服务器拒绝排队", SameDb, exec_aborted),
        ("同标签的键浏览写入", Split, browse_write),
        ("关闭标签", OtherDb, close_tab),
        ("批量关闭", Split, close_many),
        ("移动与窄窗合并", Split, move_tab),
        ("切库", OtherDb, switch_db),
        ("改名", SameDb, rename),
        ("断开连接", OtherDb, disconnect),
        ("关闭窗口", Split, close_window),
        ("删除连接", SameDb, delete_connection),
        ("改成只读", Split, read_only),
        ("事务连接断线", OtherDb, cut),
        ("改变连接状态的命令", SameDb, stateful),
    ];
    for &(name, layout, case) in cases {
        println!("单机 {layout:?} {name}");
        let cx = &mut cx.new_app();
        let bench = bench(cx, live, false, layout);
        case(cx, &bench);
        bench.done(cx);
    }
    // 集群只有 0 号库。
    let cx = &mut cx.new_app();
    let bench = bench(cx, live, true, Split);
    cluster_refuses(cx, &bench);
    bench.done(cx);
}

#[gpui_kit::test]
fn a_console_transaction_belongs_to_its_tab(cx: &mut gpui_kit::TestAppContext) {
    transaction_cases(cx, false);
}

#[gpui_kit::test]
#[ignore = "requires the Redis and Redis Cluster development fixtures"]
fn live_a_console_transaction_belongs_to_its_tab(cx: &mut gpui_kit::TestAppContext) {
    let _one = LIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    transaction_cases(cx, true);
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
#[ignore = "requires the Redis development fixture"]
fn live_stateful_commands_stay_on_their_own_connection(cx: &mut gpui_kit::TestAppContext) {
    let _one = LIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    stateful_commands_stay_apart(cx, true);
}
