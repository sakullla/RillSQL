//! 左右分屏：两侧的目标、执行、暂存、事务与键盘互不串用。
//!
//! 左右各连一个库，同名表里的数据不同：动作落错一侧时，读到的行或写进的库马上对不上。
//! 每一格用一个新应用，原因见 `query_focus`。

use super::query_workspace::{frame, press, Shell, SLOW_SQL};
use super::*;
use crate::app::shell::split::{PaneSide, SIDE_MIN, SPLIT_GAP};
use crate::app::views::grid::GridPane;
use crate::app::views::query::QueryPane;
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
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("runtime");
        runtime.block_on(async move {
            let services = Arc::new(AppServices::new(Arc::new(Service::new_for_test(folder.join("connections.sqlite")))));
            for name in ["west", "east"] {
                let database = folder.join(format!("{name}.sqlite"));
                let pool = sqlx::sqlite::SqlitePoolOptions::new()
                    .max_connections(1)
                    .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
                    .await
                    .unwrap();
                for table in ["item", "note"] {
                    sqlx::query(leak(format!("CREATE TABLE {table} (id INTEGER PRIMARY KEY, label TEXT NOT NULL)"))).execute(&pool).await.unwrap();
                    for id in 1..=3 {
                        sqlx::query(leak(format!("INSERT INTO {table} VALUES ({id}, '{name}-{table}-{id}')"))).execute(&pool).await.unwrap();
                    }
                }
                pool.close().await;
                services.connections.open_sqlite_for_test(name, name, &database).await.unwrap();
            }
            let _ = tx.send(services);
        });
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
        self.frames(cx);
    }

    pub fn frames(&self, cx: &mut Cx) {
        frame(cx, self.window);
        frame(cx, self.window);
    }

    pub fn wait(&self, cx: &mut Cx, what: &str, done: impl Fn(&super::super::view::Workbench, &gpui_kit::App) -> bool) {
        if !pump_until(cx, self.window, &self.view, done) {
            let sides = PaneSide::BOTH.map(|side| self.facts(cx, side));
            panic!("{what}\n当前{:?}\n左 {}\n右 {}", self.side(cx), sides[0], sides[1]);
        }
        self.frames(cx);
    }

    pub fn open(&self, cx: &mut Cx, page: Page, connection: &str, table: &str) -> String {
        match page {
            Page::Table => {
                self.perform(cx, &format!("open-table:{connection}|{connection}|main||{table}|sqlite|dev"));
                self.wait(cx, "表没有读完", |view, cx| view.active_table_pane(cx).is_some_and(|pane| !pane.read(cx).fetching() && pane.read(cx).loaded_len() == 3));
            }
            Page::Query => {
                let sql = LEFT_ROWS.replace("item", table);
                self.act(cx, |view, cx| {
                    view.model.open_bound_query(sql, Some(connection.into()), Some(connection.into()), Some("main".into()), Some("sqlite".into()));
                    view.settle(cx);
                });
                self.frames(cx);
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
        self.frames(cx);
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

    pub fn query(&self, cx: &mut Cx, side: PaneSide) -> gpui_kit::Entity<QueryPane> {
        self.act(cx, |view, _| view.host_at(side).query.clone())
    }

    pub fn state(&self, cx: &mut Cx, connection: &str) -> TransactionState {
        self.act(cx, |view, _| view.services.connections.transaction_snapshot(connection).map_or(TransactionState::Idle, |snapshot| snapshot.state))
    }

    pub fn label(&self, connection: &str, table: &str, id: i64) -> String {
        let path = self.dir.join(format!("{connection}.sqlite"));
        let sql = format!("SELECT label FROM {table} WHERE id = {id}");
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async move {
                let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&path).busy_timeout(std::time::Duration::from_secs(10));
                let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect_with(options).await.unwrap();
                let text: String = sqlx::query_scalar(leak(sql)).fetch_one(&pool).await.unwrap();
                pool.close().await;
                text
            })
        })
        .join()
        .unwrap()
    }

    /// 绕过应用直接改库。
    pub fn alter(&self, connection: &str, sql: &'static str) {
        let path = self.dir.join(format!("{connection}.sqlite"));
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async move {
                let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&path).busy_timeout(std::time::Duration::from_secs(10));
                let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect_with(options).await.unwrap();
                sqlx::query(sql).execute(&pool).await.unwrap();
                pool.close().await;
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

pub(super) fn leak(sql: String) -> &'static str {
    Box::leak(sql.into_boxed_str())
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

const COMBOS: [(Page, Page); 4] = [(Page::Query, Page::Table), (Page::Table, Page::Query), (Page::Query, Page::Query), (Page::Table, Page::Table)];

/// 侧 × 页面组合 × 是否同一条连接 × 回执前要不要点到另一侧。
fn every_layout(cx: &mut Cx, mut check: impl FnMut(&mut Cx, &Two, PaneSide, Page, bool, bool, &str)) {
    for (left, right) in COMBOS {
        for side in PaneSide::BOTH {
            for same in [false, true] {
                for leave in [false, true] {
                    let what = format!("{left:?}+{right:?} 在{side:?} 同连接={same} 先走开={leave}");
                    let cx = &mut cx.new_app();
                    let two = workbench(cx, 1360.);
                    two.split(cx, left, right, same, side);
                    let page = if side == PaneSide::Left { left } else { right };
                    check(cx, &two, side, page, same, leave, &what);
                    two.done(cx);
                }
            }
        }
    }
}

fn table_of(side: PaneSide, same: bool) -> &'static str {
    if same && side == PaneSide::Right { "note" } else { "item" }
}

/// 运行与刷新只读、只改点了的那一侧；回执回来之前点到另一侧，也不会把结果或当前侧带偏。
#[gpui_kit::test]
fn running_and_refreshing_stay_on_the_side_that_started_them(cx: &mut gpui_kit::TestAppContext) {
    every_layout(cx, |cx, two, side, page, same, leave, what| {
        let other = side.other();
        let before = two.facts(cx, other);
        let origin = connection(side, same);
        let expected = format!("{origin}-{}-1", table_of(side, same));
        let changed = format!("{origin} 改过");
        if page == Page::Table {
            let sql = leak(format!("UPDATE {} SET label = '{changed}' WHERE id = 1", table_of(side, same)));
            exec_outside(&two.dir.join(format!("{origin}.sqlite")), sql);
        }
        let button = if page == Page::Table { "context-act-refresh" } else { "context-act-run" };
        cx.update_window(two.window, |_, window, cx| window.within(card(side)).click(button, cx)).unwrap();
        if leave {
            two.focus(cx, other);
        }
        two.wait(cx, what, |view, cx| match page {
            Page::Table => {
                let pane = view.model.active_on(side).and_then(|tab| view.table_panes_for(&tab.id)).unwrap();
                !pane.read(cx).fetching() && pane.read(cx).cell(0, 1) == changed
            }
            Page::Query => view.host_at(side).query.read(cx).cell(0, 1, cx) == expected,
        });
        assert_eq!(two.facts(cx, other), before, "{what}: 另一侧不变");
        assert_eq!(two.side(cx), if leave { other } else { side }, "{what}: 当前侧由用户决定");
    });
}

/// 停止只停点了的那一侧；另一侧同时在执行也不受影响。
#[gpui_kit::test]
fn stopping_one_side_leaves_the_other_running(cx: &mut gpui_kit::TestAppContext) {
    for side in PaneSide::BOTH {
        let cx = &mut cx.new_app();
        let two = workbench(cx, 1360.);
        two.split(cx, Page::Query, Page::Query, false, side);
        for at in PaneSide::BOTH {
            let query = two.query(cx, at);
            cx.update(|cx| {
                let id = query.read(cx).active_id_for_test();
                two.view.update(cx, |view, cx| {
                    view.model.tabs.iter_mut().find(|tab| tab.id == id).unwrap().draft = SLOW_SQL.to_owned();
                    view.settle(cx);
                });
            });
            two.frames(cx);
            two.click_in(cx, at, "context-act-run");
        }
        two.wait(cx, "两侧都在执行", |view, cx| PaneSide::BOTH.iter().all(|at| view.host_at(*at).query.read(cx).statement_executing()));
        two.click_in(cx, side, "context-act-stop");
        two.wait(cx, "停下来", |view, cx| !view.host_at(side).query.read(cx).busy());
        assert!(cx.update(|cx| two.view.read(cx).host_at(side.other()).query.read(cx).busy()), "{side:?}: 另一侧还在执行");
        two.click_in(cx, side.other(), "context-act-stop");
        two.wait(cx, "另一侧也停下来", |view, cx| !view.host_at(side.other()).query.read(cx).busy());
        two.done(cx);
    }
}

/// 筛选、暂存、放弃与提交只动发起的那张表；写进的是那一侧自己的库。
#[gpui_kit::test]
fn staging_filtering_and_committing_write_only_their_own_side(cx: &mut gpui_kit::TestAppContext) {
    every_layout(cx, |cx, two, side, page, same, leave, what| {
        if page != Page::Table {
            return;
        }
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
            two.frames(cx);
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
            two.frames(cx);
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

/// 导出取点了的那一侧：对象、列与行都来自它。
#[gpui_kit::test]
fn exporting_takes_the_side_it_was_opened_from(cx: &mut gpui_kit::TestAppContext) {
    for (left, right) in COMBOS {
        for side in PaneSide::BOTH {
            let cx = &mut cx.new_app();
            let two = workbench(cx, 1360.);
            let tabs = two.split(cx, left, right, false, side);
            let what = format!("{left:?}+{right:?} 在{side:?}");
            for at in PaneSide::BOTH {
                if (if at == PaneSide::Left { left } else { right }) == Page::Query {
                    two.click_in(cx, at, "context-act-run");
                    two.wait(cx, &what, |view, cx| !view.host_at(at).query.read(cx).busy() && !view.host_at(at).query.read(cx).cell(0, 1, cx).is_empty());
                }
            }
            two.focus(cx, side);
            two.perform(cx, "open-exchange");
            let (item, first) = cx.update(|cx| {
                let source = two.view.read(cx).exchange.read(cx).source();
                (source.item.clone(), source.rows.first().and_then(|row| row[1].clone()))
            });
            assert_eq!(item.as_deref(), Some(if side == PaneSide::Left { tabs.0.as_str() } else { tabs.1.as_str() }), "{what}");
            assert_eq!(first, Some(format!("{}-item-1", connection(side, false))), "{what}");
            two.done(cx);
        }
    }
}

/// 事务命令作用于点了的那一侧的连接；不同连接互不影响，同一条连接两侧一起变。
#[gpui_kit::test]
fn transactions_follow_the_side_and_are_shared_only_on_one_connection(cx: &mut gpui_kit::TestAppContext) {
    every_layout(cx, |cx, two, side, _, same, leave, what| {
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

/// 关掉一侧的标签：另一侧的内容与宿主都不动，回到单栏；有未提交修改时先确认。
#[gpui_kit::test]
fn closing_a_side_returns_to_a_single_pane_and_keeps_the_other(cx: &mut gpui_kit::TestAppContext) {
    for (left, right) in COMBOS {
        for side in PaneSide::BOTH {
            let cx = &mut cx.new_app();
            let two = workbench(cx, 1360.);
            let tabs = two.split(cx, left, right, false, side);
            let what = format!("{left:?}+{right:?} 关{side:?}");
            let (closing, kept) = if side == PaneSide::Left { (tabs.0, tabs.1) } else { (tabs.1, tabs.0) };
            let other = side.other();
            let query = two.query(cx, other);
            let page = if side == PaneSide::Left { left } else { right };
            let before = two.facts(cx, other);
            if page == Page::Table {
                two.pane(cx, &closing).update(cx, |pane, cx| {
                    pane.choose_cell(0, 1);
                    assert!(pane.stage_cell(0, 1, "还没提交"));
                    cx.notify();
                });
                two.frames(cx);
                two.click_in(cx, side, &format!("tab-close-{closing}"));
                assert!(two.act(cx, |view, _| view.model.close_prompt.is_some()), "{what}: 有修改先问");
                two.perform(cx, "close-stay");
                assert!(two.act(cx, |view, _| view.model.split_on()), "{what}: 留下时不变");
                two.pane(cx, &closing).update(cx, |pane, cx| {
                    let _ = pane.command("grid-discard", cx);
                });
                two.frames(cx);
            } else {
                two.act(cx, |view, cx| {
                    view.model.tabs.iter_mut().find(|tab| tab.id == closing).unwrap().draft.clear();
                    view.settle(cx);
                });
                two.frames(cx);
            }
            two.click_in(cx, side, &format!("tab-close-{closing}"));
            two.act(cx, |view, _| {
                assert!(!view.model.split_on() && !view.model.split_shown(), "{what}: 回到单栏");
                assert_eq!(view.model.active_tab.as_deref(), Some(kept.as_str()), "{what}");
                assert_eq!(view.query().entity_id(), query.entity_id(), "{what}: 留下的一侧沿用自己的宿主");
            });
            assert_eq!(two.facts(cx, PaneSide::Left), before, "{what}: 留下的内容不变");
            assert!(cx.update_window(two.window, |_, window, _| window.try_find("pane-left").is_none() && window.try_find("tab-list").is_some()).unwrap());
            two.done(cx);
        }
    }
}

/// 同一张表已经在另一侧打开：切过去，不会出现两份互相覆盖的待提交修改。
#[gpui_kit::test]
fn a_table_open_on_the_other_side_is_focused_instead_of_opened_twice(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let (query, table) = two.split(cx, Page::Query, Page::Table, false, PaneSide::Right);
    let pane = two.pane(cx, &table);
    pane.update(cx, |pane, cx| {
        pane.choose_cell(0, 1);
        assert!(pane.stage_cell(0, 1, "改了一半"));
        cx.notify();
    });
    two.focus(cx, PaneSide::Left);
    two.perform(cx, "open-table:east|east|main||item|sqlite|dev");
    two.act(cx, |view, cx| {
        assert_eq!(view.model.tabs.iter().filter(|tab| tab.kind == WorkItemKind::Table).count(), 1);
        assert_eq!((view.model.side(), view.model.active_tab.as_deref()), (PaneSide::Right, Some(table.as_str())));
        assert_eq!(view.model.active_on(PaneSide::Left).map(|tab| tab.id.as_str()), Some(query.as_str()), "左侧还是查询");
        assert!(pane.read(cx).uncommitted(), "修改还在");
    });
    two.done(cx);
}

/// 搬动标签：草稿、撤销记录、结果、未提交修改与固定状态都跟着走；执行中的不能搬并说明原因。
#[gpui_kit::test]
fn moving_a_query_carries_everything_and_a_running_one_stays(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let first = two.open(cx, Page::Query, "west", "item");
    let second = two.open(cx, Page::Query, "east", "item");
    cx.update_window(two.window, |_, window, cx| window.click("context-act-run", cx)).unwrap();
    two.wait(cx, "先有结果", |view, cx| view.query().read(cx).cell(0, 1, cx) == "east-item-1" && !view.query().read(cx).busy());
    two.act(cx, |view, cx| view.query().update(cx, |pane, cx| {
        pane.request_focus();
        cx.notify();
    }));
    two.frames(cx);
    cx.update_window(two.window, |_, window, cx| window.input("-- 新增\n", cx)).unwrap();
    two.frames(cx);
    two.act(cx, |view, _| {
        let _ = view.model.set_pinned(&second, true);
    });
    let (draft, editor) = two.act(cx, |view, cx| (view.query().read(cx).editor_text(cx), view.query().read(cx).active_editor_for_test()));
    assert!(draft.contains("-- 新增") && editor.is_some(), "前提：改过草稿");

    for target in [PaneSide::Right, PaneSide::Left, PaneSide::Right] {
        if target == PaneSide::Left {
            // 右侧只有它：搬回左侧就回到单栏。
            two.perform(cx, "split-move-tab");
            assert!(two.act(cx, |view, _| !view.model.split_on()), "右侧空了，回到单栏");
        } else {
            two.perform(cx, "split-move-tab");
            assert!(two.act(cx, |view, _| view.model.split_shown()));
        }
        two.act(cx, |view, cx| {
            let pane = view.query();
            let pane = pane.read(cx);
            assert_eq!(view.model.active_tab.as_deref(), Some(second.as_str()));
            assert_eq!(pane.editor_text(cx), draft, "草稿跟着走");
            assert_eq!(pane.active_editor_for_test(), editor, "还是同一个编辑器：撤销记录、折叠与滚动都在");
            assert_eq!(pane.cell(0, 1, cx), "east-item-1", "结果跟着走");
            assert!(view.model.is_pinned(&second), "固定状态不变");
            assert_eq!(view.model.side_of(&first), Some(PaneSide::Left));
        });
    }
    assert!(cx.update_window(two.window, |_, window, cx| two.view.read(cx).query_editor_focused(window, cx)).unwrap(), "键盘跟到了编辑器");
    cx.update_window(two.window, |_, window, cx| window.input("-- 接着写\n", cx)).unwrap();
    two.frames(cx);
    assert!(two.act(cx, |view, _| view.model.active_tab().unwrap().draft.contains("-- 接着写")), "搬过去以后打字照常进草稿");

    two.act(cx, |view, cx| {
        view.model.tabs.iter_mut().find(|tab| tab.id == second).unwrap().draft = SLOW_SQL.to_owned();
        view.settle(cx);
    });
    two.frames(cx);
    two.click_in(cx, PaneSide::Right, "context-act-run");
    two.wait(cx, "执行中", |view, cx| view.query().read(cx).statement_executing());
    two.perform(cx, "split-move-tab");
    two.act(cx, |view, _| {
        assert_eq!(view.model.side_of(&second), Some(PaneSide::Right), "没有搬走");
        assert_eq!(view.model.notice_key, Some("shell.split.running"), "说明原因");
    });
    two.click_in(cx, PaneSide::Right, "context-act-stop");
    two.wait(cx, "停下来", |view, cx| !view.query().read(cx).busy());
    two.done(cx);
}

/// 查询结果里没提交的修改跟着标签换侧，从新的一侧提交仍写进原来的库。
#[gpui_kit::test]
fn staged_result_edits_move_with_their_tab(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let stays = two.open(cx, Page::Query, "west", "item");
    let moved = two.open(cx, Page::Query, "east", "item");
    cx.update_window(two.window, |_, window, cx| window.click("context-act-run", cx)).unwrap();
    two.wait(cx, "先有结果", |view, cx| view.query().read(cx).cell(0, 1, cx) == "east-item-1" && !view.query().read(cx).busy());
    // 结果能不能改由产品自己判定：读完主键后才接受暂存。
    let staged = std::cell::Cell::new(false);
    cx.update_window(two.window, |_, window, cx| window.click("grid-unlock", cx)).unwrap();
    two.wait(cx, "结果没有变成可改", |view, cx| view.query().read(cx).grid_writable(cx));
    two.act(cx, |view, cx| view.query().update(cx, |pane, cx| staged.set(pane.stage_active_result_cell_for_test(0, 1, "搬走的修改", cx))));
    assert!(staged.get());
    two.act(cx, |view, cx| view.settle(cx));
    two.frames(cx);
    assert!(two.act(cx, |view, _| view.model.tabs.iter().any(|tab| tab.id == moved && tab.uncommitted_cells)));
    two.perform(cx, "split-move-tab");
    two.act(cx, |view, cx| {
        assert!(view.model.tabs.iter().find(|tab| tab.id == moved).unwrap().uncommitted_cells, "修改跟着走，关闭时仍会先问");
        assert_eq!(view.host_at(PaneSide::Right).query.read(cx).cell(0, 1, cx), "搬走的修改");
        assert!(!view.host_at(PaneSide::Left).query.read(cx).grid_uncommitted(cx), "原来那一侧不留");
    });
    // 在新的一侧提交，回执前点回原来那一侧：写的仍是它自己的库。
    two.perform(cx, "commit");
    two.click_in(cx, PaneSide::Right, "grid-preview-confirm");
    two.focus(cx, PaneSide::Left);
    two.wait(cx, "没有提交完", |view, cx| !view.host_at(PaneSide::Right).query.read(cx).grid_uncommitted(cx));
    two.wait(cx, "标签没有回到已提交", |view, _| !view.model.tabs.iter().any(|tab| tab.uncommitted_cells));
    assert_eq!(two.active(cx).as_deref(), Some(stays.as_str()));
    assert_eq!(two.label("east", "item", 1), "搬走的修改");
    assert_eq!(two.label("west", "item", 1), "west-item-1", "没有写进另一侧的库");
    two.done(cx);
}

/// 等连接期间点到另一侧：连上以后在发起的那一侧执行，不把用户拉回来，也不在他正看的一侧执行。
#[gpui_kit::test]
fn a_run_waiting_for_its_connection_lands_where_it_started(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = two_sqlite_connections(cx);
    let two = Two { window, view, dir };
    assert!(pump_until(cx, window, &two.view, |view, _| view.model.connections.rows.iter().any(|row| row.saved.id == "audit")), "连接清单没有读到");
    for (connection, name, sql) in [("notes", "笔记", "SELECT 'notes' AS who"), ("audit", "审计", "SELECT 'audit' AS who")] {
        two.act(cx, |view, cx| {
            view.model.open_bound_query(sql.into(), Some(connection.into()), Some(name.into()), Some("main".into()), Some("sqlite".into()));
            view.settle(cx);
        });
        two.frames(cx);
    }
    two.perform(cx, "split-move-tab");
    // 同一轮里点运行再点另一侧：连接回执一定在换侧之后才到。
    cx.update_window(window, |_, window, cx| {
        window.within("pane-right").click("context-act-run", cx);
    })
    .unwrap();
    two.act(cx, |view, cx| {
        assert!(!view.model.connect_intents.is_empty(), "前提：还在等连接");
        view.focus_side(PaneSide::Left, cx);
    });
    two.wait(cx, "没有在发起的一侧执行", |view, cx| view.host_at(PaneSide::Right).query.read(cx).cell(0, 0, cx) == "audit");
    two.act(cx, |view, cx| {
        assert_eq!(view.model.side(), PaneSide::Left, "用户留在他点的那一侧");
        assert_eq!(view.host_at(PaneSide::Left).query.read(cx).run_count(), 0, "没有在他正看的一侧执行");
    });
    two.done(cx);
}

/// 键盘：焦点所在的一侧就是当前侧；另一侧的回执不抢键盘；快捷键切侧后按键落在新的一侧。
#[gpui_kit::test]
fn the_keyboard_decides_the_current_side(cx: &mut gpui_kit::TestAppContext) {
    for (left, right) in COMBOS {
        let cx = &mut cx.new_app();
        let two = workbench(cx, 1360.);
        two.split(cx, left, right, false, PaneSide::Left);
        let what = format!("{left:?}+{right:?}");
        let inside = |cx: &mut Cx, side: PaneSide| {
            cx.update_window(two.window, |_, window, cx| {
                let focus = two.view.read(cx).host_at(side).focus.clone();
                focus.contains_focused(window, cx) && two.view.read(cx).keyboard_on_screen(window)
            })
            .unwrap()
        };
        assert!(inside(cx, PaneSide::Left), "{what}: 点了标签，键盘在左侧");
        for side in [PaneSide::Right, PaneSide::Left] {
            press(cx, two.window, "shift-f6");
            two.frames(cx);
            assert_eq!(two.side(cx), side, "{what}: 快捷键切侧");
            assert!(inside(cx, side), "{what}: 键盘跟过去");
        }
        // 只用 Tab 走到另一侧：当前侧跟着换。
        let mut crossed = false;
        for _ in 0..150 {
            cx.update_window(two.window, |_, window, cx| window.focus_next(cx)).unwrap();
            two.frames(cx);
            for side in PaneSide::BOTH {
                if inside(cx, side) {
                    assert_eq!(two.side(cx), side, "{what}: 键盘在哪一侧，哪一侧就是当前侧");
                    crossed |= side == PaneSide::Right;
                }
            }
            if crossed {
                break;
            }
        }
        assert!(crossed, "{what}: Tab 走得到另一侧");
        two.done(cx);
    }
}

/// 窗口变窄时合并成单栏，什么都不丢；变宽后照原样并排。
#[gpui_kit::test]
fn narrowing_merges_both_sides_and_widening_restores_them(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let (query, table) = two.split(cx, Page::Query, Page::Table, false, PaneSide::Right);
    let pane = two.pane(cx, &table);
    pane.update(cx, |pane, cx| {
        pane.choose_cell(0, 1);
        assert!(pane.stage_cell(0, 1, "改了一半"));
        cx.notify();
    });
    two.act(cx, |view, _| assert!(view.model.drag_split(480.)));
    two.frames(cx);
    let (left, right) = (two.facts(cx, PaneSide::Left), two.facts(cx, PaneSide::Right));
    let widths = |cx: &mut Cx| two.act(cx, |view, _| (view.model.side_width(PaneSide::Left), view.model.side_width(PaneSide::Right)));
    let wide = widths(cx);
    assert_eq!(wide.0, 480);

    two.act(cx, |view, cx| {
        view.model.set_width(900);
        cx.notify();
    });
    two.frames(cx);
    two.act(cx, |view, _| assert!(view.model.split_on() && !view.model.split_shown(), "合并显示，归属还在"));
    let on_strip = |cx: &mut Cx, id: &str| {
        let id = gpui_kit::SharedString::from(format!("tab-{id}"));
        cx.update_window(two.window, |_, window, _| window.try_find(id).is_some()).unwrap()
    };
    assert!(on_strip(cx, &query) && on_strip(cx, &table), "一条标签条里是全部标签");
    let chip = gpui_kit::SharedString::from(format!("tab-{query}"));
    cx.update_window(two.window, |_, window, cx| window.click(chip, cx)).unwrap();
    two.frames(cx);
    assert_eq!(two.active(cx).as_deref(), Some(query.as_str()));
    assert_eq!((two.facts(cx, PaneSide::Left), two.facts(cx, PaneSide::Right)), (left.clone(), right.clone()));

    two.act(cx, |view, cx| {
        view.model.set_width(1360);
        cx.notify();
    });
    two.frames(cx);
    assert!(two.act(cx, |view, _| view.model.split_shown()), "变宽后并排");
    assert_eq!(widths(cx), wide, "比例还在");
    assert_eq!((two.facts(cx, PaneSide::Left), two.facts(cx, PaneSide::Right)), (left, right));
    two.done(cx);
}

/// 会话记住分屏、比例与两侧各自显示的标签；没有这一项的旧会话按单栏读。
#[gpui_kit::test]
fn the_session_restores_both_sides_and_old_sessions_stay_single(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let (query, table) = two.split(cx, Page::Query, Page::Table, false, PaneSide::Left);
    two.act(cx, |view, _| assert!(view.model.drag_split(520.)));
    let saved = two.act(cx, |view, _| view.model.snapshot().session);
    let bytes = crate::state::to_bytes(&crate::state::AppState::new(Default::default(), saved.clone())).unwrap();
    let saved = crate::state::parse_stored(&bytes).unwrap().session;
    two.act(cx, |view, _| {
        let mut model = view.model.clone();
        model.restore_session(&saved);
        assert!(model.split_on());
        assert_eq!((model.side(), model.active_tab.as_deref()), (PaneSide::Left, Some(query.as_str())));
        assert_eq!(model.active_on(PaneSide::Right).map(|tab| tab.id.as_str()), Some(table.as_str()));
        assert_eq!(model.side_width(PaneSide::Left), 520);

        let mut old = saved.clone();
        old.split = None;
        model.restore_session(&old);
        assert!(!model.split_on());
        assert_eq!(model.active_tab.as_deref(), Some(query.as_str()));
        assert!(model.tabs.iter().all(|tab| tab.side == PaneSide::Left));
    });
    two.done(cx);
}

/// 外键跳转在分屏里：新表落在发起的那一侧，返回回到来处；对面正开着的表被借用后也照原样还回去。
#[gpui_kit::test]
fn foreign_jumps_keep_their_way_back_across_sides(cx: &mut gpui_kit::TestAppContext) {
    for borrowed in [false, true] {
        let cx = &mut cx.new_app();
        let two = workbench(cx, 1360.);
        exec_outside(
            &two.dir.join("west.sqlite"),
            "CREATE TABLE owner (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE pet (id INTEGER PRIMARY KEY, owner_id INTEGER REFERENCES owner(id), name TEXT);
             INSERT INTO owner VALUES (1, 'ann'), (2, 'ben'), (3, 'cat');
             INSERT INTO pet VALUES (1, 2, 'a'), (2, 3, 'b'), (3, 1, 'c')",
        );
        let pet = two.open(cx, Page::Table, "west", "pet");
        let beside = if borrowed { two.open(cx, Page::Table, "west", "owner") } else { two.open(cx, Page::Query, "east", "item") };
        two.perform(cx, "split-move-tab");
        if borrowed {
            two.pane(cx, &beside).update(cx, |pane, _| pane.choose_cell(2, 1));
            two.frames(cx);
        }
        let owner_before = borrowed.then(|| two.facts(cx, PaneSide::Right));
        two.focus(cx, PaneSide::Left);
        two.pane(cx, &pet).update(cx, |pane, _| pane.choose_cell(0, 1));
        two.frames(cx);
        two.click_in(cx, PaneSide::Left, "grid-cell-jump-0-2");
        two.wait(cx, "跳转没有落地", |view, cx| view.active_table_pane(cx).is_some_and(|pane| !pane.read(cx).fetching() && pane.read(cx).loaded_len() == 1));
        let landed = two.active(cx).unwrap();
        assert_eq!(cx.update(|cx| two.view.read(cx).table_panes_for(&landed).unwrap().read(cx).cell(0, 1)), "ben");
        let side = two.side(cx);
        assert_eq!(side, if borrowed { PaneSide::Right } else { PaneSide::Left }, "已打开的表在它那一侧看，新开的落在发起的一侧");
        assert_eq!(landed == beside, borrowed);
        two.click_in(cx, side, "grid-fk-return");
        two.wait(cx, "返回没有落地", |view, cx| view.active_table_pane(cx).is_some_and(|pane| !pane.read(cx).fetching()));
        assert_eq!((two.side(cx), two.active(cx)), (PaneSide::Left, Some(pet.clone())), "回到来处那一侧");
        if let Some(before) = owner_before {
            two.wait(cx, "借用的表没有还原", |view, cx| !view.table_panes_for(&beside).unwrap().read(cx).fetching());
            assert_eq!(two.facts(cx, PaneSide::Right), before, "借用的表照原样还回去");
        }
        two.done(cx);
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

/// 结构页还没应用的改动随标签换侧；对面有未应用的改动时两份都在，各归各的标签。
#[gpui_kit::test]
fn unapplied_structure_changes_survive_moving(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let query = two.open(cx, Page::Query, "west", "item");
    two.perform(cx, "open-structure-for:west|west|main||item|sqlite|dev");
    two.wait(cx, "结构没有读完", |view, cx| !view.structure().read(cx).session.kept_columns.is_empty());
    two.act(cx, |view, cx| view.structure().update(cx, |pane, cx| {
        pane.session.column_name = "extra".to_owned();
        cx.notify();
    }));
    let structure = two.act(cx, |view, _| view.structure().entity_id());
    let kept = two.active(cx).unwrap();
    two.perform(cx, "split-move-tab");
    two.act(cx, |view, cx| {
        assert_eq!(view.model.side(), PaneSide::Right);
        assert_eq!(view.structure().entity_id(), structure, "整个页面搬过去");
        assert_eq!(view.structure().read(cx).session.column_name, "extra", "填到一半的内容还在");
        assert_eq!(view.model.active_on(PaneSide::Left).map(|tab| tab.id.as_str()), Some(query.as_str()));
    });
    two.focus(cx, PaneSide::Left);
    two.focus(cx, PaneSide::Right);
    assert_eq!(two.act(cx, |view, cx| view.structure().read(cx).session.column_name.clone()), "extra", "来回切侧不重置");

    // 左侧再开一张结构页也搬过去：右侧那张没应用的改动留在它自己的标签里。
    two.act(cx, |view, cx| view.structure().update(cx, |pane, cx| {
        pane.session.kept_columns[1].name = "改到一半".to_owned();
        cx.notify();
    }));
    two.focus(cx, PaneSide::Left);
    two.perform(cx, "open-structure-for:west|west|main||note|sqlite|dev");
    let moved = two.active(cx).unwrap();
    two.wait(cx, "结构没有读完", |view, cx| !view.structure().read(cx).session.kept_columns.is_empty());
    assert!(two.act(cx, |view, cx| view.host_at(PaneSide::Right).structure.read(cx).pending_changes()) > 0, "前提：右侧有未应用的改动");
    two.perform(cx, "split-move-tab");
    two.act(cx, |view, cx| {
        assert_eq!(view.model.side_of(&moved), Some(PaneSide::Right), "搬过去了");
        assert_eq!(view.structure().read(cx).session.target.table, "note");
        assert_eq!(view.structure().read(cx).pending_changes(), 0, "改动不跟到别的表");
        view.pick_tab(&kept, cx);
    });
    two.frames(cx);
    two.act(cx, |view, cx| {
        let pane = view.structure();
        let pane = pane.read(cx);
        assert_eq!((pane.session.target.table.as_str(), pane.session.column_name.as_str()), ("item", "extra"));
        assert!(pane.pending_changes() > 0, "回来还在");
    });
    two.done(cx);
}

/// 标签右键菜单、拖到右缘、拖到另一侧的标签栏：三条路径都只搬被点中的那个标签。
#[gpui_kit::test]
fn menu_and_drag_move_the_tab_they_point_at(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let first = two.open(cx, Page::Query, "west", "item");
    let second = two.open(cx, Page::Query, "east", "item");
    let third = two.open(cx, Page::Table, "west", "item");
    let sides = |cx: &mut Cx| two.act(cx, |view, _| [&first, &second, &third].map(|id| view.model.side_of(id).unwrap()));
    use PaneSide::{Left, Right};

    // 右键点的是没有激活的标签：搬走的是它，不是当前标签。
    two.act(cx, |view, cx| {
        assert!(view.model.tab_menu_for(&first));
        view.perform("split-move-tab", cx);
    });
    two.frames(cx);
    assert_eq!(sides(cx), [Right, Left, Left]);

    // 拖到另一侧的标签上。
    let drag = |cx: &mut Cx, from: &str, to: &str| {
        let (from, to) = (gpui_kit::SharedString::from(from.to_owned()), gpui_kit::SharedString::from(to.to_owned()));
        cx.update_window(two.window, |_, window, cx| window.drag_to(from, to, cx)).unwrap();
        two.frames(cx);
    };
    drag(cx, &format!("tab-{second}"), &format!("tab-{first}"));
    assert_eq!(sides(cx), [Right, Right, Left]);
    // 左侧最后一个标签搬走：回到单栏。
    drag(cx, &format!("tab-{third}"), &format!("tab-{first}"));
    assert!(!two.act(cx, |view, _| view.model.split_on()), "一侧空了就是单栏");
    assert_eq!(two.active(cx).as_deref(), Some(third.as_str()));
    two.done(cx);
}

/// 同类的 Redis 或 MongoDB 并排：筛选、刷新、翻页、放弃、关闭都只作用在发起的一侧，回执前换侧也一样。
/// 停止、导出与事务在这两种页面里没有对应动作。
#[gpui_kit::test]
fn redis_actions_stay_on_their_side(cx: &mut gpui_kit::TestAppContext) {
    every_store(cx, true);
}

#[gpui_kit::test]
fn mongo_actions_stay_on_their_side(cx: &mut gpui_kit::TestAppContext) {
    every_store(cx, false);
}

fn every_store(cx: &mut Cx, redis: bool) {
    for same in [false, true] {
        for side in PaneSide::BOTH {
            let cx = &mut cx.new_app();
            store_actions(cx, redis, same, side);
        }
    }
}

fn store_actions(cx: &mut Cx, redis: bool, same: bool, side: PaneSide) {
    let what = format!("{} {side:?} 同连接={same}", if redis { "redis" } else { "mongo" });
    cx.executor().allow_parking();
    let dir = std::env::temp_dir().join(format!("rillsql-shell-split-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let services = super::super::ux_verification::matrix::pages::stores(&dir);
    let (window, view) = open_workbench_sized(cx, services, false, 1360., 800.);
    cx.update(crate::app::bind_keys);
    frame(cx, window);
    let two = Two { window, view, dir };
    let kind = if redis { "redis" } else { "mongo" };
    two.act(cx, |view, _| {
        for id in ["west", "east"].map(|at| format!("{kind}-{at}")) {
            view.model.connections.rows.push(record_for(&id, &id, if redis { Engine::Redis } else { Engine::Mongodb }));
            view.model.connections.status.insert(id, crate::app::views::connections::LinkStatus::Connected);
        }
    });
    let places = if redis { ["0", "1"] } else { ["shop|products", "archive|orders_2025"] };
    let idle = |view: &super::super::view::Workbench, cx: &gpui_kit::App, at: PaneSide| {
        let host = view.host_at(at);
        if redis {
            let pane = host.redis.read(cx);
            !pane.running() && pane.scan_done() && !pane.keys().is_empty()
        } else {
            let pane = host.mongo.read(cx);
            !pane.running() && !pane.documents().is_empty()
        }
    };
    for (at, place) in places.into_iter().enumerate() {
        let connection = format!("{kind}-{}", if at == 0 || same { "west" } else { "east" });
        two.perform(cx, &format!("open-{kind}:{connection}|{connection}|{place}"));
        // 读完才能搬：忙着的标签不许换侧。
        two.wait(cx, &what, |view, cx| if redis { idle(view, cx, view.model.side()) } else { !view.mongo().read(cx).running() });
        if !redis {
            two.perform(cx, "mongo-refresh");
            two.wait(cx, &what, |view, cx| idle(view, cx, view.model.side()));
        }
    }
    two.perform(cx, "split-move-tab");
    two.wait(cx, &what, |view, cx| PaneSide::BOTH.iter().all(|at| idle(view, cx, *at)));
    let facts = |cx: &mut Cx, at: PaneSide| {
        two.act(cx, |view, cx| {
            let host = view.host_at(at);
            if redis {
                let pane = host.redis.read(cx);
                let keys: Vec<&str> = pane.keys().iter().map(|key| key.name.as_str()).collect();
                format!("{} {:?} 选中{} 确认{} 错误{} {keys:?}", pane.connection_id(), pane.pattern(), pane.selected(), pane.confirm_open(), pane.error())
            } else {
                let pane = host.mongo.read(cx);
                let ids: Vec<String> = pane.documents().iter().map(|doc| format!("{doc:?}")).collect();
                format!("{} {} {} 条件{:?} 跳过{} 确认{} 编辑{} 错误{} {ids:?}", pane.connection_id(), pane.database(), pane.collection(), pane.applied_filter(), pane.skip(), pane.confirm_open(), pane.editor_open(), pane.error())
            }
        })
    };
    let other = side.other();
    let before = facts(cx, other);
    // 发起后按需换侧，等回执落定，再核对另一侧一个字都没变。
    let act = |cx: &mut Cx, id: &str, leave: bool| {
        two.focus(cx, side);
        two.perform(cx, id);
        if leave {
            let confirming = two.act(cx, |view, cx| if redis { view.host_at(side).redis.read(cx).confirm_open() } else { view.host_at(side).mongo.read(cx).confirm_open() });
            if confirming {
                // 删除还在等确认：点另一侧不会换过去，确认也不会丢。
                let tab = two.act(cx, |view, _| view.model.active_on(other).map(|tab| tab.id.clone())).unwrap();
                two.click_in(cx, other, &format!("tab-{tab}"));
                assert_eq!(two.side(cx), side, "{what}: {id} 先处理确认");
                assert_eq!(two.act(cx, |view, _| view.model.notice_key), Some("shell.split.layerOpen"), "{what}: {id}");
            } else {
                two.focus(cx, other);
            }
        }
        two.wait(cx, &format!("{what} 换侧={leave} {id}"), |view, cx| idle(view, cx, side));
        assert_eq!(facts(cx, other), before, "{what} 换侧={leave}: {id}");
    };
    for leave in [false, true] {
        if redis {
            two.act(cx, |view, cx| view.host_at(side).redis.clone().update(cx, |pane, _| pane.set_pattern("cart:*")));
            act(cx, "redis-filter", leave);
            let carts = |cx: &mut Cx| two.act(cx, |view, cx| view.host_at(side).redis.read(cx).keys().iter().filter(|key| key.name.starts_with("cart:")).count() == 8 && view.host_at(side).redis.read(cx).keys().len() == 8);
            assert!(carts(cx), "{what}: 只剩筛选命中的键");
            act(cx, "redis-refresh", leave);
            assert!(carts(cx), "{what}: 刷新保留条件");
            act(cx, "redis-select:0", leave);
            two.wait(cx, &what, |view, cx| view.host_at(side).redis.read(cx).selected().starts_with("cart:"));
            act(cx, "redis-delete", leave);
            assert!(two.act(cx, |view, cx| view.host_at(side).redis.read(cx).confirm_open()), "{what}: 删除先确认");
            act(cx, "redis-cancel", leave);
            assert!(!two.act(cx, |view, cx| view.host_at(side).redis.read(cx).confirm_open()), "{what}: 已放弃");
            act(cx, "redis-clear-filter", leave);
            assert!(!carts(cx), "{what}: 条件已清除");
        } else {
            two.act(cx, |view, cx| view.host_at(side).mongo.clone().update(cx, |pane, _| pane.set_filter("{\"_id\": {\"$gt\": 0}}")));
            act(cx, "mongo-filter", leave);
            assert!(two.act(cx, |view, cx| view.host_at(side).mongo.read(cx).applied_filter().contains("$gt")), "{what}: 条件只在这一侧 {}", facts(cx, side));
            act(cx, "mongo-refresh", leave);
            act(cx, "mongo-delete:0", leave);
            assert!(two.act(cx, |view, cx| view.host_at(side).mongo.read(cx).confirm_open()), "{what}: 删除先确认");
            act(cx, "mongo-cancel", leave);
            assert!(!two.act(cx, |view, cx| view.host_at(side).mongo.read(cx).confirm_open()), "{what}: 已放弃");
            act(cx, "mongo-clear-filter", leave);
            assert!(two.act(cx, |view, cx| view.host_at(side).mongo.read(cx).applied_filter().is_empty()));
        }
    }
    two.focus(cx, side);
    let kept = two.act(cx, |view, _| view.model.active_on(other).map(|tab| tab.id.clone()));
    two.perform(cx, "close-tab");
    assert!(!two.act(cx, |view, _| view.model.split_on()), "{what}: 关掉一侧回到单栏");
    assert_eq!(two.active(cx), kept);
    let remaining = two.side(cx);
    assert_eq!(facts(cx, remaining), before, "{what}: 留下的一侧没有重读");
    two.done(cx);
}

/// 卡片宽度：两侧加间隙正好占满，拖到头也不窄于最小宽度；工具按自己那一侧的宽度收合。
#[gpui_kit::test]
fn each_side_lays_out_by_its_own_width(cx: &mut gpui_kit::TestAppContext) {
    for (locale, left, right) in [("zh", Page::Table, Page::Table), ("en", Page::Query, Page::Table), ("en", Page::Query, Page::Query)] {
        let cx = &mut cx.new_app();
        sides_fit(cx, locale, left, right);
    }
}

fn sides_fit(cx: &mut Cx, locale: &str, left: Page, right: Page) {
    // 渲染会把模型语言写进进程级界面语言，结束时恢复。
    let _interface_locale = InterfaceLocaleGuard::new();
    let two = workbench(cx, 1360.);
    // 同一条连接、事务进行中：事务条里多一个“两侧共用”，是最挤的时候。
    two.split(cx, left, right, true, PaneSide::Left);
    two.perform(cx, &format!("locale-{locale}"));
    two.act(cx, |view, cx| view.perform("tx-begin", cx));
    two.wait(cx, "事务没有开始", |view, _| view.services.connections.transaction_snapshot("west").is_some_and(|snapshot| snapshot.state == TransactionState::Active));
    for wanted in [0., 460., 5000.] {
        two.act(cx, |view, cx| {
            view.model.drag_split(wanted);
            cx.notify();
        });
        two.frames(cx);
        let (left, right, content) = cx
            .update_window(two.window, |_, window, _| {
                let width = |id: &'static str| f32::from(window.find(id).bounds().size.width);
                (width("pane-left"), width("pane-right"), width("split-row"))
            })
            .unwrap();
        assert!(left >= SIDE_MIN as f32 && right >= SIDE_MIN as f32, "{wanted}: {left} {right}");
        assert!((left + right + SPLIT_GAP as f32 - content).abs() <= 1., "{wanted}: {left}+{right} 占满 {content}");
        for side in PaneSide::BOTH {
            let (commit, strip) = cx
                .update_window(two.window, |_, window, _| {
                    let scope = window.within(card(side));
                    (scope.find("tx-commit").bounds(), scope.find("transaction-bar").bounds())
                })
                .unwrap();
            assert!(commit.right() <= strip.right(), "{locale} {wanted} {side:?}: 提交按钮没有被挤出去");
            let (bar, last) = cx
                .update_window(two.window, |_, window, _| {
                    let scope = window.within(card(side));
                    (scope.find("context-bar").bounds(), scope.find("context-bar-actions").bounds())
                })
                .unwrap();
            assert!(last.right() <= bar.right() + gpui_kit::px(0.5), "{locale} {left:?}+{right:?} {wanted} {side:?}: 动作没有超出这一侧 {last:?} {bar:?}");
        }
    }
    two.perform(cx, "split-reset");
    assert!(two.act(cx, |view, _| (view.model.side_width(PaneSide::Left) - view.model.side_width(PaneSide::Right)).abs() <= 1), "恢复等宽");
    two.done(cx);
}
