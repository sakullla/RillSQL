//! 同一条 Redis 连接的两个标签各在自己的库：命令落在哪个库，只看发起它的标签。
//! 进程内假服务器记下每条命令实际落在哪个库。

use super::split::{Cx, Two};
use super::*;
use crate::adapters::redis::fake::FakeRedis;
use crate::app::views::redis::RedisPane;
use crate::connections::model::{ConnectionDraft, SecretInput, TlsMode};

pub(super) type Pane = gpui_kit::Entity<RedisPane>;

/// 在单独的线程里等一段异步工作，界面线程不参与。
pub(super) fn block<T: Send + 'static>(work: impl std::future::Future<Output = T> + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    crate::app::views::grid::runtime_for_views().spawn(async move {
        let _ = tx.send(work.await);
    });
    rx.recv_timeout(std::time::Duration::from_secs(60)).expect("后台没有完成")
}

fn reopen(services: &Arc<AppServices>) {
    let services = Arc::clone(services);
    block(async move {
        services.connections.disconnect("cache");
        assert!(services.connections.open("cache", SecretInput::default()).await.expect("open").connected);
    });
}

struct Bench {
    two: Two,
    fake: FakeRedis,
    services: Arc<AppServices>,
    /// 两个标签：（标签, 页面, 库）。
    tabs: [(String, Pane, u8); 2],
}

fn bench(cx: &mut Cx, split: bool) -> Bench {
    cx.executor().allow_parking();
    let dir = std::env::temp_dir().join(format!("rillsql-shell-redis-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let fake = FakeRedis::start(&[0, 3, 5]);
    let services = Arc::new(AppServices::new(Arc::new(Service::new_for_test(dir.join("connections.sqlite")))));
    let (setup, port) = (Arc::clone(&services), fake.port);
    block(async move {
        let mut draft = ConnectionDraft::blank(Engine::Redis);
        draft.id = Some("cache".into());
        draft.name = "cache".into();
        draft.host = "127.0.0.1".into();
        draft.port = port.to_string();
        draft.save_password = false;
        draft.tls_mode = TlsMode::Off;
        setup.connections.save(draft, SecretInput::default()).await.map_err(|error| error.message()).unwrap();
    });
    reopen(&services);
    let (window, view) = open_workbench_sized(cx, Arc::clone(&services), false, 1360., 800.);
    let two = Two { window, view, dir };
    two.act(cx, |view, _| {
        view.model.connections.rows.push(record_for("cache", "cache", Engine::Redis));
        view.model.connections.status.insert("cache".into(), LinkStatus::Connected);
    });
    let tabs = [0u8, 3].map(|db| {
        two.perform(cx, &format!("open-redis:cache|cache|{db}"));
        let pane = two.act(cx, |view, _| view.redis());
        idle(cx, &two, &pane);
        (two.active(cx).unwrap(), pane, db)
    });
    if split {
        two.perform(cx, "split-move-tab");
        assert!(two.act(cx, |view, _| view.model.split_shown()));
    }
    assert_ne!(tabs[0].1.entity_id(), tabs[1].1.entity_id(), "每个标签自己的页面");
    fake.forget();
    Bench { two, fake, services, tabs }
}

pub(super) fn idle(cx: &mut Cx, two: &Two, pane: &Pane) {
    let pane = pane.clone();
    two.wait(cx, "Redis 还没忙完", move |_, cx| {
        let pane = pane.read(cx);
        !pane.running() && !pane.writing() && !pane.batch_active()
    });
}

impl Bench {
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

    fn pick(&self, cx: &mut Cx, tab: usize, key: &str) {
        let index = cx.update(|cx| self.tabs[tab].1.read(cx).keys().iter().position(|item| item.name == key)).unwrap_or_else(|| panic!("{key} 不在列表里"));
        self.run(cx, tab, &format!("redis-select:{index}"));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
    Read,
    Write,
    Batch,
    Console,
    /// 待确认时另一个标签换到别的库，再回来确认。
    SwitchWhilePending,
}

/// 布局 × 发起的标签 × 动作 × 中途断线重连：命令只落在发起标签自己的库。
#[gpui_kit::test]
fn redis_commands_land_in_the_database_of_their_tab(cx: &mut gpui_kit::TestAppContext) {
    let mut wrong = Vec::new();
    for split in [false, true] {
        for tab in [0usize, 1] {
            for act in [Act::Read, Act::Write, Act::Batch, Act::Console, Act::SwitchWhilePending] {
                for reconnect in [false, true] {
                    let what = format!("分屏={split} 标签{tab} {act:?} 重连={reconnect}");
                    let cx = &mut cx.new_app();
                    let bench = bench(cx, split);
                    if let Err(reason) = lands(cx, &bench, tab, act, reconnect) {
                        wrong.push(format!("{what}: {reason}"));
                    }
                    bench.two.done(cx);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} 处落错库:\n{}", wrong.len(), wrong.join("\n"));
}

fn lands(cx: &mut Cx, bench: &Bench, tab: usize, act: Act, reconnect: bool) -> Result<(), String> {
    let other = 1 - tab;
    let (home, away) = (bench.tabs[tab].2, bench.tabs[other].2);
    // 另一个标签刚在自己的库里读过。
    bench.go(cx, other);
    bench.run(cx, other, &format!("redis-db-pick:{away}"));
    bench.go(cx, tab);
    if reconnect {
        bench.fake.cut();
        reopen(&bench.services);
    }
    if act != Act::Console {
        bench.pick(cx, tab, "alpha");
    }
    let word = match act {
        Act::Read => {
            let text = cx.update(|cx| bench.tabs[tab].1.read(cx).detail_text());
            return if text.contains(&format!("db{home}-alpha")) { Ok(()) } else { Err(format!("读到 {text}")) };
        }
        Act::Write => {
            bench.run(cx, tab, "redis-delete");
            "DEL"
        }
        Act::Batch => {
            bench.run(cx, tab, "redis-tpl-delete:alpha");
            "UNLINK"
        }
        Act::Console => {
            cx.update(|cx| bench.tabs[tab].1.update(cx, |pane, _| pane.set_command("SET alpha changed")));
            bench.run(cx, tab, "redis-exec");
            "SET"
        }
        Act::SwitchWhilePending => {
            bench.run(cx, tab, "redis-delete");
            // 分屏时确认没处理完不能换侧，这里直接让另一个标签的页面切库。
            bench.run(cx, other, "redis-db-pick:5");
            "DEL"
        }
    };
    assert!(cx.update(|cx| bench.tabs[tab].1.read(cx).confirm_open()), "写入先确认");
    bench.run(cx, tab, "redis-confirm");
    let landed = bench.fake.dbs_of(word);
    let kept = bench.fake.value(away, "alpha");
    if landed != [home] {
        return Err(format!("{word} 落在 {landed:?}，应为 [{home}]"));
    }
    (kept == Some(format!("db{away}-alpha"))).then_some(()).ok_or(format!("动了 {away} 号库：{kept:?}"))
}

fn console(cx: &mut Cx, bench: &Bench, tab: usize, line: &str) {
    cx.update(|cx| bench.tabs[tab].1.update(cx, |pane, _| pane.set_command(line)));
    bench.run(cx, tab, "redis-exec");
    if cx.update(|cx| bench.tabs[tab].1.read(cx).confirm_open()) {
        bench.run(cx, tab, "redis-confirm");
    }
}

/// 控制台 SELECT 只换本标签的库；库不存在或没有权限时给服务器的原话，标签留在原来的库。
#[gpui_kit::test]
fn console_select_moves_only_its_own_tab(cx: &mut gpui_kit::TestAppContext) {
    let bench = bench(cx, false);
    let shown = |cx: &mut Cx, tab: usize| cx.update(|cx| bench.tabs[tab].1.read(cx).database().to_owned());
    let reply = |cx: &mut Cx, tab: usize| cx.update(|cx| bench.tabs[tab].1.read(cx).console_log().back().map(|entry| entry.output.clone()).unwrap_or_default());

    bench.fake.deny(5);
    for (line, reason) in [("SELECT 99", "out of range"), ("SELECT 5", "No permissions"), ("SELECT abc", "invalid DB index")] {
        console(cx, &bench, 1, line);
        let text = reply(cx, 1);
        assert!(text.contains(reason), "{line}: {text}");
        assert_eq!(shown(cx, 1), "3", "{line} 失败后留在原来的库");
    }
    console(cx, &bench, 1, "SELECT 0");
    assert_eq!(shown(cx, 1), "0");
    console(cx, &bench, 1, "SELECT 3");
    assert_eq!((shown(cx, 0), shown(cx, 1)), ("0".into(), "3".into()), "只换发起的标签");
    bench.fake.forget();
    console(cx, &bench, 0, "SET alpha changed");
    assert_eq!(bench.fake.dbs_of("SET"), [0], "另一个标签的库不受影响");
    bench.two.done(cx);
}

/// 写入发出后断线：结果未知，不重发，核对之前不能再确认；重新读取之后才放开。
#[gpui_kit::test]
fn a_write_cut_off_midway_is_unknown_and_never_resent(cx: &mut gpui_kit::TestAppContext) {
    for (stage, word) in [("redis-delete", "DEL"), ("redis-tpl-delete:alpha", "UNLINK")] {
        let cx = &mut cx.new_app();
        let bench = bench(cx, false);
        bench.go(cx, 1);
        bench.pick(cx, 1, "alpha");
        bench.run(cx, 1, stage);
        bench.fake.forget();
        bench.fake.drop_on(word);
        bench.run(cx, 1, "redis-confirm");
        let unverified = |cx: &mut Cx| cx.update(|cx| bench.tabs[1].1.read(cx).outcome_unverified());
        assert!(unverified(cx), "{word}: 结果未知");
        assert_eq!(bench.fake.dbs_of(word), [3], "{word}: 只发一次");

        bench.pick(cx, 1, "beta");
        bench.run(cx, 1, "redis-delete");
        bench.run(cx, 1, "redis-confirm");
        assert!(!bench.fake.ran().iter().any(|ran| ran.args.iter().any(|arg| arg == "beta") && ran.args[0].eq_ignore_ascii_case("DEL")), "{word}: 核对之前不发新的写入");
        bench.run(cx, 1, "redis-cancel");
        bench.run(cx, 1, "redis-outcome-refresh");
        assert!(!unverified(cx), "{word}: 重新读取后放开");
        assert_eq!(bench.fake.dbs_of(word), [3], "{word}: 重连后也不重发");
        assert!(bench.fake.ran().iter().filter(|ran| ran.args[0].eq_ignore_ascii_case("SCAN")).all(|ran| ran.db == 3), "重连后还在 3 号库");
        bench.two.done(cx);
    }
}

type Exec = Result<crate::application::redis::ExecOutcome, crate::application::redis::WriteError>;

fn exec(services: &Arc<AppServices>, db: u8, line: &str) -> Exec {
    let services = Arc::clone(services);
    let mut words = line.split(' ').map(str::to_owned);
    let command = words.next().unwrap();
    let args = words.collect();
    block(async move { crate::application::redis::exec(&services.connections, "cache", "live#1", db, command, args, true).await })
}

/// 集群客户端自己会重试：写入发出后断线不能再发一次；服务器明确没执行（MOVED / ASK / TRYAGAIN）才转发。
#[gpui_kit::test]
fn a_cluster_write_is_resent_only_when_the_server_refused_it(cx: &mut gpui_kit::TestAppContext) {
    use crate::application::redis::WriteError;
    let bench = bench(cx, false);
    let (fake, services) = (&bench.fake, &bench.services);
    fake.cluster();
    reopen(services);
    let sent = |word: &str| fake.dbs_of(word).len();

    fake.forget();
    fake.drop_on("INCR");
    assert!(matches!(exec(services, 0, "INCR counter"), Err(WriteError::Unknown(_))), "断线后结果未知");
    assert_eq!(sent("INCR"), 1, "只发一次");
    exec(services, 0, "SET alpha next").expect("重连后照常写入");
    assert_eq!((sent("INCR"), sent("SET")), (1, 1), "重连后也不补发");

    // 空闲时连接被切断：写入之前就发现，换好连接再发。
    fake.cut();
    exec(services, 0, "SET alpha idle").expect("先确认连接再写入");
    assert_eq!(sent("SET"), 2);

    let port = fake.port;
    for error in [format!("MOVED 1 127.0.0.1:{port}"), format!("ASK 1 127.0.0.1:{port}"), "TRYAGAIN Multiple keys request during rehashing of slot".to_owned()] {
        fake.forget();
        fake.reject_once("SET", &error);
        exec(services, 0, "SET alpha moved").unwrap_or_else(|failed| panic!("{error}: {failed:?}"));
        assert_eq!(sent("SET"), 1, "{error}: 执行一次");
        let ran = fake.ran();
        let at = ran.iter().position(|ran| ran.args[0] == "SET").unwrap();
        assert_eq!(at > 0 && ran[at - 1].args[0] == "ASKING" && ran[at - 1].conn == ran[at].conn, error.starts_with("ASK "), "{error}");
    }

    // 批量改有效期逐键发送：断线的那个键结果未知，后面的不再发。
    fake.forget();
    fake.drop_on("EXPIRE");
    let services = Arc::clone(services);
    let progress = block(async move {
        let (handle, _) = services.connections.redis_handle("cache").expect("session");
        let conn = handle.db_for_write(0).await.expect("conn");
        let keys = vec!["{t}a".to_owned(), "{t}b".to_owned(), "{t}c".to_owned()];
        crate::adapters::redis::batch::run_batch(conn, keys, crate::adapters::redis::batch::BatchOp::Ttl(Some(60)), true, Default::default(), |_| true).await.expect("batch")
    });
    assert_eq!((sent("EXPIRE"), progress.done, progress.unknown), (1, 0, 1), "{progress:?}");
    assert_eq!(progress.failed, 0, "没发出的不算失败");
    bench.two.done(cx);
}

/// 某个库的连接建不起来：报错，不借主连接也不落到 0 号库；恢复后照常。
#[gpui_kit::test]
fn a_database_that_cannot_be_reached_never_falls_back(cx: &mut gpui_kit::TestAppContext) {
    use crate::application::redis::WriteError;
    let bench = bench(cx, false);
    bench.fake.refuse(true);
    assert!(matches!(exec(&bench.services, 7, "SET alpha x"), Err(WriteError::Failed(_))), "没有发出，不算结果未知");
    bench.fake.refuse(false);
    bench.fake.deny(9);
    let denied = exec(&bench.services, 9, "SET alpha x").unwrap_err();
    assert!(denied.message().contains("No permissions"), "{denied}");
    assert_eq!(bench.fake.dbs_of("SET"), Vec::<u8>::new());
    exec(&bench.services, 7, "SET alpha x").unwrap();
    assert_eq!(bench.fake.dbs_of("SET"), [7]);
    bench.two.done(cx);
}

/// 按库复用、数量封顶；保存连接配置后全部重建；断开后拿着旧句柄也开不了新连接。
#[gpui_kit::test]
fn database_connections_are_reused_capped_and_invalidated(cx: &mut gpui_kit::TestAppContext) {
    use crate::adapters::redis::conn::MAX_DB_CONNS;
    let bench = bench(cx, false);
    let handle = || bench.services.connections.redis_handle("cache").unwrap().0;
    exec(&bench.services, 0, "GET alpha").unwrap();
    let before = bench.fake.conns();
    for _ in 0..3 {
        exec(&bench.services, 0, "GET alpha").unwrap();
    }
    assert_eq!(bench.fake.conns(), before, "同一个库复用一条连接");
    for db in 0..16 {
        exec(&bench.services, db, "GET alpha").unwrap();
        assert!(handle().open_dbs().len() <= MAX_DB_CONNS);
    }
    assert_eq!(handle().open_dbs(), (8..16).collect::<Vec<u8>>(), "放掉最久没用的");
    assert_eq!(bench.fake.dbs_of("GET")[4..], (0..16).collect::<Vec<u8>>());

    let services = Arc::clone(&bench.services);
    let port = bench.fake.port;
    block(async move {
        let mut draft = ConnectionDraft::blank(Engine::Redis);
        draft.id = Some("cache".into());
        draft.name = "cache".into();
        draft.host = "127.0.0.1".into();
        draft.port = port.to_string();
        draft.save_password = false;
        draft.tls_mode = TlsMode::Off;
        draft.read_only = true;
        services.connections.save(draft, SecretInput::default()).await.map_err(|error| error.message()).unwrap();
    });
    if let Some((handle, _)) = bench.services.connections.redis_handle("cache") {
        assert!(handle.open_dbs().is_empty(), "配置变了，旧连接作废");
    }
    bench.fake.forget();
    assert!(exec(&bench.services, 3, "SET alpha x").is_err(), "只读在发送前拦下");
    assert!(bench.fake.dbs_of("SET").is_empty());

    reopen(&bench.services);
    let old = handle();
    bench.services.connections.disconnect("cache");
    assert!(block(async move { old.db(3).await.is_err() }), "断开后旧句柄不再建连");
    bench.two.done(cx);
}

/// 事务、RESET 与脚本：连接状态不漏给同一个库的其他命令，也不改变库。
#[gpui_kit::test]
fn stateful_commands_do_not_leak_into_other_commands(cx: &mut gpui_kit::TestAppContext) {
    let bench = bench(cx, false);
    for line in ["RESET", "EVAL return 0"] {
        exec(&bench.services, 3, line).unwrap();
        exec(&bench.services, 3, "SET alpha x").unwrap();
        assert_eq!(bench.fake.dbs_of("SET"), [3], "{line} 之后仍在 3 号库");
        bench.fake.forget();
    }
    exec(&bench.services, 3, "MULTI").unwrap();
    exec(&bench.services, 3, "SET beta queued").unwrap();
    assert!(exec(&bench.services, 3, "SELECT 0").unwrap_err().message().contains("事务"));
    let services = Arc::clone(&bench.services);
    let full = block(async move { crate::application::redis::read_full_string(&services.connections, "cache", 3, "beta".into()).await });
    assert_eq!(full.unwrap(), "db3-beta", "浏览不排进事务里");
    exec(&bench.services, 3, "EXEC").unwrap();
    assert_eq!(bench.fake.value(3, "beta").as_deref(), Some("queued"));
    assert_eq!(bench.fake.dbs_of("SET"), [3]);
    exec(&bench.services, 3, "SELECT 0").unwrap();
    bench.two.done(cx);
}

/// 真实 Redis：两个标签在不同的库里交替写入。docker/compose.yaml 的 redis 服务，密码 rillsql-redis。
#[gpui_kit::test]
#[ignore = "requires the Redis development fixture"]
fn live_two_tabs_alternate_writes_in_their_own_databases(cx: &mut gpui_kit::TestAppContext) {
    use crate::connections::model::Secret;
    cx.executor().allow_parking();
    let dir = std::env::temp_dir().join(format!("rillsql-live-redis-dbs-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let services = Arc::new(AppServices::new(Arc::new(Service::new_for_test(dir.join("connections.sqlite")))));
    let setup = Arc::clone(&services);
    block(async move {
        let mut draft = ConnectionDraft::blank(Engine::Redis);
        draft.id = Some("cache".into());
        draft.name = "cache".into();
        draft.host = "127.0.0.1".into();
        draft.port = std::env::var("RILLSQL_REDIS_PORT").unwrap_or_else(|_| "6379".into());
        draft.save_password = false;
        draft.tls_mode = TlsMode::Off;
        setup.connections.save(draft, SecretInput::default()).await.map_err(|error| error.message()).unwrap();
        let secret = SecretInput { password: Some(Secret::new("rillsql-redis")), ..Default::default() };
        let opened = setup.connections.open("cache", secret).await.unwrap();
        assert!(opened.connected, "{:?}", opened.report);
    });
    let (window, view) = open_workbench_sized(cx, Arc::clone(&services), false, 1360., 800.);
    let two = Two { window, view, dir };
    two.act(cx, |view, _| {
        view.model.connections.rows.push(record_for("cache", "cache", Engine::Redis));
        view.model.connections.status.insert("cache".into(), LinkStatus::Connected);
    });
    let tabs = [14u8, 15].map(|db| {
        two.perform(cx, &format!("open-redis:cache|cache|{db}"));
        let pane = two.act(cx, |view, _| view.redis());
        idle(cx, &two, &pane);
        (pane, db)
    });
    let key = format!("rillsql:two-tabs:{}", uuid::Uuid::new_v4());
    for round in 0..5 {
        for (pane, db) in &tabs {
            cx.update(|cx| pane.update(cx, |pane, cx| {
                pane.set_command(&format!("SET {key} db{db}-{round}"));
                pane.command("redis-exec", cx);
                assert!(pane.confirm_open());
                pane.command("redis-confirm", cx);
            }));
            idle(cx, &two, pane);
        }
        for (_, db) in &tabs {
            let (services, name, db) = (Arc::clone(&services), key.clone(), *db);
            let value = block(async move { crate::application::redis::read_full_string(&services.connections, "cache", db, name).await });
            assert_eq!(value.unwrap(), format!("db{db}-{round}"));
        }
    }
    for (_, db) in &tabs {
        exec(&services, *db, &format!("DEL {key}")).unwrap();
    }
    services.connections.disconnect("cache");
    two.done(cx);
}
