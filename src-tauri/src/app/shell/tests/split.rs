//! 左右分屏：两侧的目标、执行、暂存、事务与键盘互不串用。
//!
//! 左右各连一个库，同名表里的数据不同：动作落错一侧时，读到的行或写进的库马上对不上。
//! 每个场景用一个新应用，原因见 `query_focus`。

use super::query_workspace::{frame, Shell};
use super::*;
use crate::app::shell::split::PaneSide;
use crate::app::views::grid::GridPane;
use crate::transaction::TransactionState;

pub(super) type Pane = gpui_kit::Entity<GridPane>;
pub(super) type Win = gpui_kit::AnyWindowHandle;
pub(super) type Cx = gpui_kit::TestAppContext;

pub(super) const LEFT_ROWS: &str = "SELECT id, label FROM item ORDER BY id";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Page {
    Query,
    Table,
}

pub(super) struct Two {
    pub window: Win,
    pub view: Shell,
    pub dir: std::path::PathBuf,
}

pub(super) fn connection(side: PaneSide, same: bool) -> &'static str {
    if side == PaneSide::Left || same { "west" } else { "east" }
}

/// 两个库各有 `item(id, label)`，标签带库名；`note` 表供同一条连接的两侧各开一张。
pub(super) fn workbench(cx: &mut Cx, width: f32) -> Two {
    cx.executor().allow_parking();
    let dir = std::env::temp_dir().join(format!("rillsql-shell-split-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let folder = dir.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    // 共用工作台的 I/O 线程池。每个场景仍有独立的文件、连接和窗口。
    crate::app::shell::jobs::runtime().spawn(async move {
        let services = Arc::new(AppServices::new(Arc::new(Service::new_for_test(folder.join("connections.sqlite")))));
        for name in ["west", "east"] {
            let database = folder.join(format!("{name}.sqlite"));
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
                .await
                .unwrap();
            // 测试数据一次提交；独立连接打开后能读到完整的两张表。
            let mut seed = pool.begin().await.unwrap();
            for (table, create, insert) in [
                ("item", "CREATE TABLE item (id INTEGER PRIMARY KEY, label TEXT NOT NULL)", "INSERT INTO item VALUES (?, ?)"),
                ("note", "CREATE TABLE note (id INTEGER PRIMARY KEY, label TEXT NOT NULL)", "INSERT INTO note VALUES (?, ?)"),
            ] {
                sqlx::query(create).execute(&mut *seed).await.unwrap();
                for id in 1..=3 {
                    sqlx::query(insert).bind(id).bind(format!("{name}-{table}-{id}")).execute(&mut *seed).await.unwrap();
                }
            }
            seed.commit().await.unwrap();
            pool.close().await;
            services.connections.open_sqlite_for_test(name, name, &database).await.unwrap();
        }
        let _ = tx.send(services);
    });
    let services = rx.recv_timeout(std::time::Duration::from_secs(120)).expect("sqlite setup");
    let (window, view) = open_workbench_sized(cx, services, false, width, 800.);
    cx.update(crate::app::bind_keys);
    frame(cx, window);
    Two { window, view, dir }
}

impl Two {
    pub fn act<R>(&self, cx: &mut Cx, run: impl FnOnce(&mut super::super::view::Workbench, &mut gpui_kit::Context<super::super::view::Workbench>) -> R) -> R {
        cx.update(|cx| self.view.update(cx, run))
    }

    pub fn perform(&self, cx: &mut Cx, id: &str) {
        self.act(cx, |view, cx| view.perform(id, cx));
        self.render(cx);
    }

    pub fn render(&self, cx: &mut Cx) {
        frame(cx, self.window);
    }

    pub fn wait(&self, cx: &mut Cx, what: &str, done: impl Fn(&super::super::view::Workbench, &gpui_kit::App) -> bool) {
        if !pump_until(cx, self.window, &self.view, done) {
            let sides = PaneSide::BOTH.map(|side| self.facts(cx, side));
            panic!("{what}\n当前{:?}\n左 {}\n右 {}", self.side(cx), sides[0], sides[1]);
        }
        // pump_until 已画过完成帧，只需处理该帧产生的回调。
        cx.run_until_parked();
    }

    pub fn open(&self, cx: &mut Cx, page: Page, connection: &str, table: &str) -> String {
        match page {
            Page::Table => {
                // wait 会驱动首帧并等到真实行数据可见，无需在等待之前额外绘制。
                self.act(cx, |view, cx| view.perform(&format!("open-table:{connection}|{connection}|main||{table}|sqlite|dev"), cx));
                self.wait(cx, "表没有读完", |view, cx| view.active_table_pane(cx).is_some_and(|pane| !pane.read(cx).fetching() && pane.read(cx).loaded_len() == 3));
            }
            Page::Query => {
                let sql = LEFT_ROWS.replace("item", table);
                self.act(cx, |view, cx| {
                    view.model.open_bound_query(sql, Some(connection.into()), Some(connection.into()), Some("main".into()), Some("sqlite".into()));
                    view.settle(cx);
                });
                self.render(cx);
            }
        }
        self.active(cx).expect("打开的标签")
    }

    /// 左右各开一个标签并分屏，当前侧停在 `current`。返回（左标签, 右标签）。
    pub fn split(&self, cx: &mut Cx, left: Page, right: Page, same: bool, current: PaneSide) -> (String, String) {
        let first = self.open(cx, left, "west", "item");
        let second = self.open(cx, right, connection(PaneSide::Right, same), if same { "note" } else { "item" });
        self.perform(cx, "split-move-tab");
        self.act(cx, |view, _| {
            assert!(view.model.split_shown(), "分成了两侧");
            assert_eq!((view.model.side_of(&first), view.model.side_of(&second)), (Some(PaneSide::Left), Some(PaneSide::Right)));
            assert_eq!(view.model.side(), PaneSide::Right, "刚放过去的那一侧成为当前侧");
        });
        self.focus(cx, current);
        (first, second)
    }

    /// 像用户那样点这一侧的当前标签。
    pub fn focus(&self, cx: &mut Cx, side: PaneSide) {
        let id = self.act(cx, |view, _| view.model.active_on(side).map(|tab| tab.id.clone())).expect("这一侧有标签");
        self.click_in(cx, side, &format!("tab-{id}"));
        assert_eq!(self.side(cx), side);
    }

    pub fn click_in(&self, cx: &mut Cx, side: PaneSide, id: &str) {
        let id = gpui_kit::SharedString::from(id.to_owned());
        cx.update_window(self.window, |_, window, cx| window.within(card(side)).click(id, cx)).unwrap();
        self.render(cx);
    }

    pub fn side(&self, cx: &mut Cx) -> PaneSide {
        self.act(cx, |view, _| view.model.side())
    }

    pub fn active(&self, cx: &mut Cx) -> Option<String> {
        self.act(cx, |view, _| view.model.active_tab.clone())
    }

    pub fn pane(&self, cx: &mut Cx, tab: &str) -> Pane {
        self.act(cx, |view, _| view.table_panes_for(tab)).expect("表网格")
    }

    pub fn state(&self, cx: &mut Cx, connection: &str) -> TransactionState {
        self.act(cx, |view, _| view.services.connections.transaction_snapshot(connection).map_or(TransactionState::Idle, |snapshot| snapshot.state))
    }

    pub fn label(&self, connection: &str, table: &str, id: i64) -> String {
        let path = self.dir.join(format!("{connection}.sqlite"));
        let sql = match table {
            "item" => "SELECT label FROM item WHERE id = ?",
            "note" => "SELECT label FROM note WHERE id = ?",
            other => panic!("unknown fixture table {other}"),
        };
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async move {
                let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&path).busy_timeout(std::time::Duration::from_secs(10));
                let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect_with(options).await.unwrap();
                let text: String = sqlx::query_scalar(sql).bind(id).fetch_one(&pool).await.unwrap();
                pool.close().await;
                text
            })
        })
        .join()
        .unwrap()
    }

    /// 一侧此刻的全部可观察状态：动作落在另一侧时这一份必须一个字都不变。
    pub fn facts(&self, cx: &mut Cx, side: PaneSide) -> String {
        self.act(cx, |view, cx| {
            let Some(tab) = view.model.active_on(side).cloned() else { return "没有标签".to_owned() };
            let body = match tab.kind {
                WorkItemKind::Table => {
                    let pane = view.table_panes_for(&tab.id).expect("表网格");
                    let pane = pane.read(cx);
                    let rows: Vec<String> = (0..pane.loaded_len()).map(|row| pane.cell(row, 1)).collect();
                    format!("{:?} 条件{} 预览{} 提交中{} {:?} {rows:?}", pane.session_target(), pane.active_conditions(), pane.preview_open(), pane.committing(), pane.state_snapshot())
                }
                _ => {
                    let query = view.host_at(side).query.read(cx);
                    format!("执行{} 说明{:?} 草稿{:?} 首格{:?} 忙{}", query.run_count(), query.note(), query.draft(), query.cell(0, 1, cx), query.busy())
                }
            };
            format!("{} {:?} {:?} {body}", tab.id, tab.connection_id, tab.uncommitted_cells)
        })
    }

    pub fn done(self, cx: &mut Cx) {
        cx.update_window(self.window, |_, window, _| window.remove_window()).unwrap();
        cx.run_until_parked();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(super) fn card(side: PaneSide) -> &'static str {
    match side {
        PaneSide::Left => "pane-left",
        PaneSide::Right => "pane-right",
    }
}

fn shown_in(cx: &mut Cx, two: &Two, side: PaneSide, id: &'static str) -> bool {
    cx.update_window(two.window, |_, window, _| window.within(card(side)).try_find(id).is_some()).unwrap()
}

/// 每个发起侧都覆盖同库与跨库，轮流停留或在收到回执前切走。
fn split_cases(cx: &mut Cx, source: Page, mut check: impl FnMut(&mut Cx, &Two, PaneSide, bool, bool, &str)) {
    use PaneSide::{Left, Right};
    use Page::{Query, Table};
    for (side, neighbour, same, leave) in [
        (Left, Table, false, true),
        (Right, Table, true, true),
        (Left, Query, true, false),
        (Right, Query, false, false),
    ] {
        let (left, right) = if side == Left { (source, neighbour) } else { (neighbour, source) };
        let what = format!("{left:?}+{right:?} 在{side:?} 同连接={same} 先走开={leave}");
        let cx = &mut cx.new_app();
        let two = workbench(cx, 1360.);
        two.split(cx, left, right, same, side);
        check(cx, &two, side, same, leave, &what);
        two.done(cx);
    }
}

fn table_of(side: PaneSide, same: bool) -> &'static str {
    if same && side == PaneSide::Right { "note" } else { "item" }
}

/// 筛选、暂存、放弃与提交只动发起的那张表；写进的是那一侧自己的库。
#[gpui_kit::test]
fn staging_filtering_and_committing_write_only_their_own_side(cx: &mut gpui_kit::TestAppContext) {
    split_cases(cx, Page::Table, |cx, two, side, same, leave, what| {
        let other = side.other();
        let tab = two.active(cx).unwrap();
        let pane = two.pane(cx, &tab);
        let (origin, table) = (connection(side, same), table_of(side, same));
        // 另一侧是表时也留一处自己的暂存：不能被这一侧放弃、提交或覆盖。
        let neighbour = two.act(cx, |view, _| view.model.active_on(other).cloned()).unwrap();
        if neighbour.kind == WorkItemKind::Table {
            two.pane(cx, &neighbour.id).update(cx, |pane, cx| {
                pane.choose_cell(2, 1);
                assert!(pane.stage_cell(2, 1, "另一侧的修改"));
                cx.notify();
            });
            two.render(cx);
        }
        let before = two.facts(cx, other);

        pane.update(cx, |pane, _| pane.choose_cell(1, 1));
        two.perform(cx, "grid-filter-value");
        two.wait(cx, what, |_, cx| !pane.read(cx).fetching() && pane.read(cx).loaded_len() == 1);
        assert_eq!(two.facts(cx, other), before, "{what}: 筛选");
        two.perform(cx, "grid-clear-conditions");
        two.wait(cx, what, |_, cx| !pane.read(cx).fetching() && pane.read(cx).loaded_len() == 3);

        let stage = |cx: &mut Cx, text: &str| {
            pane.update(cx, |pane, cx| {
                pane.choose_cell(0, 1);
                assert!(pane.stage_cell(0, 1, text), "可写");
                cx.notify();
            });
            two.render(cx);
        };
        stage(cx, "放弃的值");
        two.click_in(cx, side, "grid-discard");
        assert!(!cx.update(|cx| pane.read(cx).uncommitted()), "{what}: 已放弃");
        assert_eq!(two.facts(cx, other), before, "{what}: 放弃");

        stage(cx, "写进去的值");
        two.perform(cx, "commit");
        assert!(cx.update(|cx| pane.read(cx).preview_open()), "{what}: 先预览");
        cx.update_window(two.window, |_, window, cx| window.within(card(side)).click("grid-preview-confirm", cx)).unwrap();
        if leave {
            two.focus(cx, other);
        }
        two.wait(cx, what, |_, cx| !pane.read(cx).committing() && !pane.read(cx).uncommitted());
        assert_eq!(two.label(origin, table, 1), "写进去的值", "{what}");
        for (connection, name) in [("west", "item"), ("west", "note"), ("east", "item"), ("east", "note")] {
            if (connection, name) != (origin, table) {
                assert_eq!(two.label(connection, name, 1), format!("{connection}-{name}-1"), "{what}: 没有写到别处");
            }
        }
        assert_eq!(two.facts(cx, other), before, "{what}: 提交");
    });
}

/// 事务命令作用于点了的那一侧的连接；不同连接互不影响，同一条连接两侧一起变。
#[gpui_kit::test]
fn transactions_follow_the_side_and_are_shared_only_on_one_connection(cx: &mut gpui_kit::TestAppContext) {
    for source in [Page::Query, Page::Table] {
        split_cases(cx, source, |cx, two, side, same, leave, what| {
            let other = side.other();
            let (own, theirs) = (connection(side, same), connection(other, same));
            for end in ["tx-commit", "tx-rollback"] {
                for (command, state) in [("tx-begin", TransactionState::Active), (end, TransactionState::Idle)] {
                    two.focus(cx, side);
                    two.act(cx, |view, cx| view.perform(command, cx));
                    if leave {
                        two.focus(cx, other);
                    }
                    two.wait(cx, &format!("{what} {command}"), |view, _| {
                        !view.transaction_busy() && view.services.connections.transaction_snapshot(own).map_or(TransactionState::Idle, |snapshot| snapshot.state) == state
                    });
                    assert_eq!(two.state(cx, theirs), if same { state } else { TransactionState::Idle }, "{what} {command}: 另一侧");
                    if state == TransactionState::Active {
                        assert!(shown_in(cx, two, side, "transaction-bar"), "{what}: 这一侧画出事务条");
                        assert_eq!(shown_in(cx, two, other, "transaction-bar"), same, "{what}: 另一侧只在同一条连接时画出");
                        assert_eq!(shown_in(cx, two, side, "transaction-shared"), same, "{what}: 共用事务要标明");
                    }
                }
            }
        });
    }
}

/// Redis 与 MongoDB：两侧各一个页面实体，命令只到点了的那一侧。
#[gpui_kit::test]
fn redis_and_mongo_sides_keep_their_own_page(cx: &mut gpui_kit::TestAppContext) {
    for (kind, open) in [("redis", ["open-redis:one|一号|0", "open-redis:two|二号|3"]), ("mongo", ["open-mongo:one|一号|app|orders", "open-mongo:two|二号|crm|leads"])] {
        for side in PaneSide::BOTH {
            let cx = &mut cx.new_app();
            let two = workbench(cx, 1360.);
            two.act(cx, |view, _| {
                let engine = if kind == "redis" { Engine::Redis } else { Engine::Mongodb };
                view.model.connections.rows.push(record_for("one", "一号", engine));
                view.model.connections.rows.push(record_for("two", "二号", engine));
            });
            for command in open {
                two.perform(cx, command);
            }
            two.perform(cx, "split-move-tab");
            let bound = |cx: &mut Cx, at: PaneSide| {
                two.act(cx, |view, cx| {
                    let host = view.host_at(at);
                    if kind == "redis" { host.redis.read(cx).connection_id().to_owned() } else { host.mongo.read(cx).connection_id().to_owned() }
                })
            };
            assert_eq!((bound(cx, PaneSide::Left), bound(cx, PaneSide::Right)), ("one".to_owned(), "two".to_owned()), "{kind}: 各连各的");
            two.focus(cx, side);
            let opened = |cx: &mut Cx, at: PaneSide| {
                two.act(cx, |view, cx| {
                    let host = view.host_at(at);
                    if kind == "redis" { host.redis.read(cx).ttl_open_for_test() } else { host.mongo.read(cx).editor_open() }
                })
            };
            assert!(!opened(cx, PaneSide::Left) && !opened(cx, PaneSide::Right));
            two.wait(cx, "页面还在读", |view, cx| {
                PaneSide::BOTH.iter().all(|at| if kind == "redis" { !view.host_at(*at).redis.read(cx).running() } else { !view.host_at(*at).mongo.read(cx).running() })
            });
            two.perform(cx, if kind == "redis" { "redis-ttl-toggle" } else { "mongo-insert" });
            assert!(opened(cx, side), "{kind} {side:?}: 命令落在点了的一侧");
            assert!(!opened(cx, side.other()), "{kind} {side:?}: 另一侧不动");
            assert_eq!((bound(cx, PaneSide::Left), bound(cx, PaneSide::Right)), ("one".to_owned(), "two".to_owned()));
            // 换侧焦点不重新打开页面，编辑到一半的内容还在。
            two.focus(cx, side.other());
            two.focus(cx, side);
            assert!(opened(cx, side), "{kind} {side:?}: 来回切换后还在");
            two.done(cx);
        }
    }
}
