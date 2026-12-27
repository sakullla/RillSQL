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

/// 检查重连和待确认时切库后，命令仍落在发起标签自己的库。
#[gpui_kit::test]
fn redis_commands_land_in_the_database_of_their_tab(cx: &mut gpui_kit::TestAppContext) {
    use Act::*;
    for (act, split, tab, reconnect) in [
        (Read, false, 1, true),
        (Write, true, 0, false),
        (Batch, false, 0, true),
        (Console, true, 1, true),
        (SwitchWhilePending, false, 1, false),
        (SwitchWhilePending, true, 0, true),
    ] {
        let cx = &mut cx.new_app();
        let bench = bench(cx, split);
        let result = lands(cx, &bench, tab, act, reconnect);
        bench.two.done(cx);
        if let Err(reason) = result {
            panic!("分屏={split} 标签{tab} {act:?} 重连={reconnect}: {reason}");
        }
    }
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

type Exec = Result<crate::application::redis::ExecOutcome, crate::application::redis::WriteError>;

fn exec(services: &Arc<AppServices>, db: u8, line: &str) -> Exec {
    let services = Arc::clone(services);
    let mut words = line.split(' ').map(str::to_owned);
    let command = words.next().unwrap();
    let args = words.collect();
    block(async move { crate::application::redis::exec(&services.connections, "cache", "live#1", db, command, args, true).await })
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
