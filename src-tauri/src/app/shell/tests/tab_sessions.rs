//! 结构、管理、Redis 与 MongoDB 标签各有自己的页面：切走、换侧、合并后原样还在，
//! 执行的回执只落到发起它的那一次，标签关掉也会说明结果。

use super::query_workspace::frame;
use super::split::{workbench, Cx, Two};
use super::*;
use crate::app::shell::side_host::ToolPane;
use crate::app::shell::split::PaneSide;
use crate::app::views::admin::{AdminOp, AdminPane};
use crate::app::views::connections::LinkStatus;

fn open_admin(cx: &mut Cx, two: &Two, connection: &str) -> (String, gpui_kit::Entity<AdminPane>) {
    two.act(cx, |view, cx| {
        assert!(view.model.open_item(WorkItemKind::Admin, format!("{connection}|{connection}|main||main|sqlite|dev")));
        view.settle(cx);
    });
    two.wait(cx, "清单没有读完", |view, cx| view.admin().read(cx).session.inventory.connected);
    (two.active(cx).unwrap(), two.act(cx, |view, _| view.admin()))
}

fn preview_version(cx: &mut Cx, two: &Two, pane: &gpui_kit::Entity<AdminPane>, value: &str) {
    pane.update(cx, |pane, cx| {
        pane.session.operation = AdminOp::SetPragma { pragma: "user_version".into(), value: value.into() };
        pane.preview(cx);
    });
    two.wait(cx, "没有预览", |_, cx| pane.read(cx).session.preview_open());
}

fn go(cx: &mut Cx, two: &Two, id: &str) {
    two.act(cx, |view, cx| view.pick_tab(id, cx));
    two.frames(cx);
    assert_eq!(two.active(cx).as_deref(), Some(id));
}

/// 执行中取消再预览另一份：第一次的回执不能把第二份说成已执行。
#[gpui_kit::test]
fn a_receipt_never_settles_a_different_preview(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let (_, pane) = open_admin(cx, &two, "west");
    preview_version(cx, &two, &pane, "7");
    two.act(cx, |_, cx| pane.update(cx, |pane, cx| pane.confirm(cx)));
    // 同一次更新之后立刻点取消、再要一份新的预览。
    cx.update_window(two.window, |_, window, cx| window.click("admin-cancel", cx)).unwrap();
    pane.update(cx, |pane, cx| {
        pane.session.operation = AdminOp::SetPragma { pragma: "user_version".into(), value: "9".into() };
        pane.preview(cx);
    });
    two.wait(cx, "没有执行完", |_, cx| !pane.read(cx).executing());
    two.frames(cx);
    cx.update(|cx| {
        let session = &pane.read(cx).session;
        let ran = session.receipt().expect("第一次的回执留着").steps[0].sql.clone();
        assert!(ran.contains('7'), "{ran}");
        assert!(session.preview_sql().join("").contains('7'), "执行的是哪一份，页面上就是哪一份：{:?}", session.preview_sql());
    });
    two.done(cx);
}

/// 一个管理标签执行时切到另一个：那边不受影响，回来看得到结果。
#[gpui_kit::test]
fn another_admin_tab_is_free_while_one_is_running(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let (first, west) = open_admin(cx, &two, "west");
    preview_version(cx, &two, &west, "7");
    west.update(cx, |pane, cx| pane.confirm(cx));
    let (second, east) = two.act(cx, |view, cx| {
        assert!(view.model.open_item(WorkItemKind::Admin, "east|east|main||main|sqlite|dev".into()));
        view.settle(cx);
        assert!(!view.admin().read(cx).executing(), "另一个标签不继承执行中");
        (view.model.active_tab.clone().unwrap(), view.admin())
    });
    two.wait(cx, "清单没有读完", |_, cx| east.read(cx).session.inventory.connected);
    assert_eq!(two.act(cx, |view, cx| view.admin().read(cx).session.note_text()), "", "没有别的标签的说明");
    go(cx, &two, &first);
    two.wait(cx, "没有执行完", |view, cx| !view.admin().read(cx).executing());
    two.act(cx, |view, cx| {
        let pane = view.admin();
        let session = &pane.read(cx).session;
        assert!(session.receipt().is_some_and(|receipt| receipt.steps[0].sql.contains('7')), "回来看得到结果");
        assert_eq!(session.target.connection_id, "west");
    });
    go(cx, &two, &second);
    two.done(cx);
}

/// 结构页改到一半、预览开着：切到另一张结构页再回来，原样还在。
#[gpui_kit::test]
fn structure_changes_survive_visiting_another_structure_tab(cx: &mut gpui_kit::TestAppContext) {
    for preview in [false, true] {
        let cx = &mut cx.new_app();
        let two = workbench(cx, 1360.);
        let mut tabs = Vec::new();
        for table in ["note", "item"] {
            two.perform(cx, &format!("open-structure-for:west|west|main||{table}|sqlite|dev"));
            two.wait(cx, "结构没有读完", |view, cx| !view.structure().read(cx).session.kept_columns.is_empty());
            tabs.push(two.active(cx).unwrap());
        }
        two.act(cx, |view, cx| {
            view.structure().update(cx, |pane, cx| {
                pane.session.kept_columns[1].name = "renamed".into();
                if preview {
                    pane.preview(cx);
                }
                cx.notify();
            })
        });
        two.wait(cx, "没有预览", |view, cx| view.structure().read(cx).preview_open() == preview);
        two.perform(cx, "prev-tab");
        assert_eq!(two.active(cx).as_deref(), Some(tabs[0].as_str()));
        assert_eq!(two.act(cx, |view, cx| (view.structure().read(cx).preview_open(), view.structure().read(cx).pending_changes())), (false, 0), "改动不跟到别的表");
        go(cx, &two, &tabs[1]);
        two.act(cx, |view, cx| {
            let pane = view.structure();
            let pane = pane.read(cx);
            assert_eq!((pane.preview_open(), pane.pending_changes()), (preview, 1), "预览={preview}：回来还在");
            assert_eq!(pane.session.target.table, "item");
        });
        two.done(cx);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Structure,
    Admin,
    Redis,
    Mongo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// 填到一半，还没预览或请求确认。
    Pending,
    /// 预览或确认开着。
    Preview,
    Executing,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Move {
    Back,
    OtherSide,
    Narrow,
    Close,
}

/// 页面上用户看得见、不能丢的东西。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Kept {
    text: String,
    asking: bool,
    writing: bool,
    unknown: bool,
}

struct Stage {
    two: Two,
    kind: Kind,
    /// 两个同类标签，第一个是被操作的。
    tabs: [String; 2],
}

impl Stage {
    fn new(cx: &mut Cx, kind: Kind) -> Self {
        let relational = matches!(kind, Kind::Structure | Kind::Admin);
        let two = if relational {
            workbench(cx, 1360.)
        } else {
            cx.executor().allow_parking();
            let dir = std::env::temp_dir().join(format!("rillsql-tab-sessions-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let services = super::super::ux_verification::matrix::pages::stores(&dir);
            let (window, view) = open_workbench_sized(cx, services, false, 1360., 800.);
            frame(cx, window);
            Two { window, view, dir }
        };
        two.act(cx, |view, _| {
            for (id, engine) in [("redis-west", Engine::Redis), ("redis-east", Engine::Redis), ("mongo-west", Engine::Mongodb), ("mongo-east", Engine::Mongodb)] {
                if !relational {
                    view.model.connections.rows.push(record_for(id, id, engine));
                    view.model.connections.status.insert(id.into(), LinkStatus::Connected);
                }
            }
        });
        let open = |cx: &mut Cx, at: usize| {
            match kind {
                Kind::Structure => two.perform(cx, &format!("open-structure-for:west|west|main||{}|sqlite|dev", ["item", "note"][at])),
                Kind::Admin => {
                    open_admin(cx, &two, ["west", "east"][at]);
                }
                Kind::Redis => two.perform(cx, ["open-redis:redis-west|redis-west|0", "open-redis:redis-east|redis-east|1"][at]),
                Kind::Mongo => two.perform(cx, ["open-mongo:mongo-west|mongo-west|shop|products", "open-mongo:mongo-east|mongo-east|archive|orders_2025"][at]),
            }
            two.wait(cx, "页面没有读完", |view, cx| match kind {
                Kind::Structure => !view.structure().read(cx).session.kept_columns.is_empty(),
                Kind::Admin => view.admin().read(cx).session.inventory.connected,
                Kind::Redis => !view.redis().read(cx).running(),
                Kind::Mongo => !view.mongo().read(cx).running(),
            });
            two.active(cx).unwrap()
        };
        let tabs = [open(cx, 0), open(cx, 1)];
        let stage = Self { two, kind, tabs };
        go(cx, &stage.two, &stage.tabs[0]);
        stage
    }

    fn pane(&self, cx: &mut Cx, tab: usize) -> ToolPane {
        self.two.act(cx, |view, _| view.tool_tab(&self.tabs[tab]).cloned()).expect("标签有自己的页面")
    }

    fn kept(cx: &mut Cx, pane: &ToolPane) -> Kept {
        cx.update(|cx| match pane {
            ToolPane::Structure(pane) => {
                let pane = pane.read(cx);
                Kept { text: pane.session.kept_columns[1].name.clone(), asking: pane.preview_open(), writing: pane.executing(), unknown: pane.outcome_unverified() }
            }
            ToolPane::Admin(pane) => {
                let pane = pane.read(cx);
                Kept { text: format!("{:?}", pane.session.operation), asking: pane.session.preview_open(), writing: pane.executing(), unknown: pane.outcome_unverified() }
            }
            ToolPane::Redis(pane) => {
                let pane = pane.read(cx);
                Kept { text: pane.command_input().to_owned(), asking: pane.confirm_open(), writing: pane.writing(), unknown: pane.outcome_unverified() }
            }
            ToolPane::Mongo(pane) => {
                let pane = pane.read(cx);
                Kept { text: pane.editor_text().to_owned(), asking: pane.confirm_open(), writing: pane.writing(), unknown: pane.outcome_unverified() }
            }
        })
    }

    /// 把第一个标签带到这个状态；执行中的那次停住，返回放行的信号。
    fn enter(&self, cx: &mut Cx, state: State) -> Option<tokio::sync::oneshot::Sender<()>> {
        let pane = self.pane(cx, 0);
        cx.update(|cx| match &pane {
            ToolPane::Structure(pane) => pane.update(cx, |pane, cx| {
                pane.session.kept_columns[1].name = "renamed".into();
                cx.notify();
            }),
            ToolPane::Admin(pane) => pane.update(cx, |pane, cx| {
                pane.session.operation = AdminOp::SetPragma { pragma: "user_version".into(), value: "7".into() };
                cx.notify();
            }),
            ToolPane::Redis(pane) => pane.update(cx, |pane, cx| {
                pane.set_command("SET tab-session kept");
                cx.notify();
            }),
            ToolPane::Mongo(pane) => pane.update(cx, |pane, cx| {
                pane.command("mongo-insert", cx);
                pane.set_editor("{\"name\": \"kept\"}");
                cx.notify();
            }),
        });
        self.two.frames(cx);
        if state == State::Pending {
            return None;
        }
        cx.update(|cx| match &pane {
            ToolPane::Structure(pane) => pane.update(cx, |pane, cx| pane.preview(cx)),
            ToolPane::Admin(pane) => pane.update(cx, |pane, cx| pane.preview(cx)),
            ToolPane::Redis(pane) => pane.update(cx, |pane, cx| pane.command("redis-exec", cx)),
            ToolPane::Mongo(pane) => pane.update(cx, |pane, cx| pane.command("mongo-save", cx)),
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !Self::kept(cx, &pane).asking {
            assert!(std::time::Instant::now() < deadline, "{:?} 没有进入确认", self.kind);
            self.two.frames(cx);
            cx.run_until_parked();
        }
        if state == State::Preview {
            return None;
        }
        let gate = cx.update(|cx| match &pane {
            ToolPane::Structure(pane) => pane.update(cx, |pane, cx| {
                let gate = pane.runs().hold();
                pane.confirm(cx);
                gate
            }),
            ToolPane::Admin(pane) => pane.update(cx, |pane, cx| {
                let gate = pane.runs().hold();
                pane.confirm(cx);
                gate
            }),
            ToolPane::Redis(pane) => pane.update(cx, |pane, cx| {
                let gate = pane.runs().hold();
                pane.command("redis-confirm", cx);
                gate
            }),
            ToolPane::Mongo(pane) => pane.update(cx, |pane, cx| {
                let gate = pane.runs().hold();
                pane.command("mongo-confirm", cx);
                gate
            }),
        });
        assert!(Self::kept(cx, &pane).writing, "{:?} 没有执行中", self.kind);
        if state == State::Executing {
            return Some(gate);
        }
        // 没有回执就结束。
        drop(gate);
        self.two.wait(cx, "没有收到中断", |_, cx| match &pane {
            ToolPane::Structure(pane) => pane.read(cx).outcome_unverified(),
            ToolPane::Admin(pane) => pane.read(cx).outcome_unverified(),
            ToolPane::Redis(pane) => pane.read(cx).outcome_unverified(),
            ToolPane::Mongo(pane) => pane.read(cx).outcome_unverified(),
        });
        None
    }
}

/// 页面类型 × 状态 × 动作：没应用的内容、预览、执行中与结果未知都跟着自己的标签。
#[gpui_kit::test]
fn every_tool_tab_keeps_its_own_session(cx: &mut gpui_kit::TestAppContext) {
    for kind in [Kind::Structure, Kind::Admin, Kind::Redis, Kind::Mongo] {
        for state in [State::Pending, State::Preview, State::Executing, State::Unknown] {
            for action in [Move::Back, Move::OtherSide, Move::Narrow, Move::Close] {
                let cx = &mut cx.new_app();
                let what = format!("{kind:?} {state:?} {action:?}");
                let stage = Stage::new(cx, kind);
                let two = &stage.two;
                let other = stage.pane(cx, 1);
                let clean = Stage::kept(cx, &other);
                if action == Move::Narrow {
                    two.perform(cx, "split-move-tab");
                }
                let gate = stage.enter(cx, state);
                let pane = stage.pane(cx, 0);
                let kept = Stage::kept(cx, &pane);
                assert_eq!((kept.writing, kept.unknown), (state == State::Executing, state == State::Unknown), "{what}: 前提");

                match action {
                    Move::Back => {}
                    Move::OtherSide => {
                        two.act(cx, |view, _| view.model.notice_key = None);
                        two.perform(cx, "split-move-tab");
                        let (side, notice) = two.act(cx, |view, _| (view.model.side_of(&stage.tabs[0]), view.model.notice_key));
                        // 确认层开着时不换侧（分屏的既有规则）：说明原因，内容留在原处。
                        let expected = if notice.is_some() { PaneSide::Left } else { PaneSide::Right };
                        assert_eq!(side, Some(expected), "{what}: {notice:?}");
                        match state {
                            State::Pending => assert!(notice.is_none(), "{what}: {notice:?}"),
                            State::Preview => assert!(notice.is_some(), "{what}"),
                            State::Executing | State::Unknown => {}
                        }
                    }
                    Move::Narrow => {
                        two.act(cx, |view, cx| {
                            view.model.set_width(900);
                            cx.notify();
                        });
                        two.frames(cx);
                        assert!(two.act(cx, |view, _| view.model.split_on() && !view.model.split_shown()), "{what}: 合并显示");
                    }
                    Move::Close => {
                        close(cx, &stage, state, gate, &what);
                        two_done(cx, stage);
                        continue;
                    }
                }
                assert_eq!(Stage::kept(cx, &other), clean, "{what}: 另一个标签不受影响");
                // 确认开着时按规则不能切走，处理完再说；其余状态切走再回来。
                two.act(cx, |view, cx| {
                    view.pick_tab(&stage.tabs[1], cx);
                });
                two.frames(cx);
                two.act(cx, |view, cx| {
                    view.pick_tab(&stage.tabs[0], cx);
                });
                two.frames(cx);
                assert_eq!(two.active(cx).as_deref(), Some(stage.tabs[0].as_str()), "{what}");
                assert_eq!(stage.pane(cx, 0).id(), pane.id(), "{what}: 还是同一个页面");
                assert_eq!(Stage::kept(cx, &pane), kept, "{what}: 回来原样还在");
                if let Some(gate) = gate {
                    let _ = gate.send(());
                    two.wait(cx, &what, |_, cx| !pane.writing(cx));
                    assert!(!Stage::kept(cx, &pane).unknown, "{what}: 有回执就不是未知");
                }
                two_done(cx, stage);
            }
        }
    }
}

fn two_done(cx: &mut Cx, stage: Stage) {
    stage.two.done(cx);
}

/// 关标签：按原来的规则询问；关掉后放掉页面，执行中的等结果回来通知，结果未知的当场通知。
fn close(cx: &mut Cx, stage: &Stage, state: State, gate: Option<tokio::sync::oneshot::Sender<()>>, what: &str) {
    let two = &stage.two;
    let pane = stage.pane(cx, 0).id();
    two.perform(cx, "close-tab");
    if two.act(cx, |view, _| view.model.close_prompt.is_some()) {
        two.perform(cx, "close-leave");
    }
    two.act(cx, |view, _| {
        assert!(!view.model.tabs.iter().any(|tab| tab.id == stage.tabs[0]), "{what}: 关掉了，提示 {:?}", view.model.notice_key);
        assert!(view.tool_tab(&stage.tabs[0]).is_none(), "{what}: 页面放掉了");
    });
    let expected = match state {
        State::Pending | State::Preview => return assert!(!two.act(cx, |view, _| view.holds_pane(pane)), "{what}: 不再留着"),
        State::Executing => {
            assert!(two.act(cx, |view, _| view.model.tools_writing), "{what}: 还在执行");
            let _ = gate.expect("执行中").send(());
            ["writes.closed.done", "writes.closed.failed"]
        }
        State::Unknown => ["writes.closed.unknown"; 2],
    };
    two.wait(cx, what, |view, _| view.model.notice_key.is_some_and(|key| expected.contains(&key)));
    assert!(!two.act(cx, |view, _| view.holds_pane(pane)), "{what}: 有了结果就不再留着");
}

/// 核对的两个办法。
#[derive(Clone, Copy)]
enum Check {
    Reload,
    Confirmed,
}

fn check(cx: &mut Cx, pane: &ToolPane, how: Check) {
    cx.update(|cx| match (pane, how) {
        (ToolPane::Structure(pane), Check::Reload) => pane.update(cx, |pane, cx| pane.reload_to_verify(cx)),
        (ToolPane::Structure(pane), Check::Confirmed) => pane.update(cx, |pane, _| pane.verified()),
        (ToolPane::Admin(pane), Check::Reload) => pane.update(cx, |pane, cx| pane.reload_to_verify(cx)),
        (ToolPane::Admin(pane), Check::Confirmed) => pane.update(cx, |pane, cx| pane.mark_verified(cx)),
        (ToolPane::Redis(pane), Check::Reload) => pane.update(cx, |pane, cx| pane.command("redis-outcome-refresh", cx)),
        (ToolPane::Redis(pane), Check::Confirmed) => pane.update(cx, |pane, cx| pane.command("redis-outcome-verified", cx)),
        (ToolPane::Mongo(pane), Check::Reload) => pane.update(cx, |pane, cx| pane.command("mongo-outcome-refresh", cx)),
        (ToolPane::Mongo(pane), Check::Confirmed) => pane.update(cx, |pane, cx| pane.command("mongo-outcome-verified", cx)),
    });
}

/// 多画几帧，等可能到来的回执或读取结果。
fn linger(cx: &mut Cx, two: &Two) {
    for _ in 0..8 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        cx.run_until_parked();
        two.frames(cx);
    }
}

/// 第一次写入没了消息，用户核对后又发出第二次；这时第一次的回执才到：不能把第二次说成已经结束。
#[gpui_kit::test]
fn a_late_receipt_never_settles_the_next_write(cx: &mut gpui_kit::TestAppContext) {
    for kind in [Kind::Structure, Kind::Admin, Kind::Redis, Kind::Mongo] {
        let cx = &mut cx.new_app();
        let stage = Stage::new(cx, kind);
        let pane = stage.pane(cx, 0);
        let first = stage.enter(cx, State::Executing).expect("停在执行中");
        cx.update(|cx| match &pane {
            ToolPane::Structure(pane) => pane.update(cx, |pane, _| pane.runs().lose()),
            ToolPane::Admin(pane) => pane.update(cx, |pane, _| pane.runs().lose()),
            // 重新打开同一个目标，页面不再等第一次。
            ToolPane::Redis(pane) => pane.update(cx, |pane, cx| {
                pane.runs().lose();
                pane.open_spec("redis-west|redis-west|0", cx);
            }),
            ToolPane::Mongo(pane) => pane.update(cx, |pane, cx| {
                pane.runs().lose();
                pane.open_spec("mongo-west|mongo-west|shop|products", cx);
            }),
        });
        linger(cx, &stage.two);
        assert!(Stage::kept(cx, &pane).unknown, "{kind:?}");
        check(cx, &pane, Check::Confirmed);
        let second = stage.enter(cx, State::Executing).expect("停在执行中");
        let _ = first.send(());
        linger(cx, &stage.two);
        let kept = Stage::kept(cx, &pane);
        assert!(kept.writing && !kept.unknown, "{kind:?}: 第二次还在执行：{kept:?}");
        let _ = second.send(());
        stage.two.wait(cx, "第二次没有结束", |_, cx| !pane.writing(cx));
        two_done(cx, stage);
    }
}

/// 重新加载核对：回到那次写入所在的库、集合或对象，读到了才解除；目标不同或读不到时不解除。
#[gpui_kit::test]
fn reloading_verifies_only_the_target_of_the_write(cx: &mut gpui_kit::TestAppContext) {
    for kind in [Kind::Structure, Kind::Admin, Kind::Redis, Kind::Mongo] {
        let cx = &mut cx.new_app();
        let stage = Stage::new(cx, kind);
        let two = &stage.two;
        let pane = stage.pane(cx, 0);
        assert!(stage.enter(cx, State::Unknown).is_none());
        // 页面换到同类的另一个目标：不解除，并说出原来的目标。
        let said = match &pane {
            ToolPane::Structure(pane) => cx.update(|cx| {
                pane.update(cx, |pane, cx| {
                    let mut other = pane.session.target.clone();
                    other.table = "note".into();
                    let home = std::mem::replace(&mut pane.session.target, other);
                    pane.reload_to_verify(cx);
                    pane.session.target = home;
                    pane.session.note()
                })
            }),
            ToolPane::Admin(pane) => cx.update(|cx| {
                pane.update(cx, |pane, cx| {
                    let mut other = pane.session.target.clone();
                    other.connection_id = "east".into();
                    let home = std::mem::replace(&mut pane.session.target, other);
                    pane.reload_to_verify(cx);
                    pane.session.target = home;
                    pane.session.note_text()
                })
            }),
            // 同一次更新里换走再换回来：外壳按标签的连接画页面，中间不画帧。
            ToolPane::Redis(pane) => pane.update(cx, |pane, cx| {
                pane.open_spec("redis-east|redis-east|1", cx);
                pane.reload_to_verify(cx);
                let said = pane.error().to_owned();
                pane.open_spec("redis-west|redis-west|1", cx);
                said
            }),
            ToolPane::Mongo(pane) => pane.update(cx, |pane, cx| {
                pane.open_spec("mongo-east|mongo-east|archive|orders_2025", cx);
                pane.reload_to_verify(cx);
                let said = pane.error().to_owned();
                pane.open_spec("mongo-west|mongo-west|archive|orders_2025", cx);
                said
            }),
        };
        linger(cx, two);
        assert!(said.contains("没有解除限制") && said.contains("west"), "{kind:?}: {said}");
        assert!(Stage::kept(cx, &pane).unknown, "{kind:?}: 目标不同，不解除");

        // 同一个目标，但没读到（连接断开，或者表不在了）：不解除。
        let unread = |cx: &mut Cx| {
            check(cx, &pane, Check::Reload);
            linger(cx, two);
            assert!(Stage::kept(cx, &pane).unknown, "{kind:?}: 没读到，不解除");
        };
        match kind {
            Kind::Structure => {
                two.alter("west", "ALTER TABLE item RENAME TO item_away");
                unread(cx);
                two.alter("west", "ALTER TABLE item_away RENAME TO item");
            }
            Kind::Admin => {
                let services = two.act(cx, |view, _| {
                    view.model.connections.status.insert("west".into(), LinkStatus::Disconnected);
                    std::sync::Arc::clone(&view.services)
                });
                services.connections.disconnect("west");
                unread(cx);
                let (tx, rx) = std::sync::mpsc::channel();
                crate::app::views::grid::runtime_for_views().spawn(async move { tx.send(services.connections.open("west", Default::default()).await.map(|opened| opened.connected)) });
                assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap(), Ok(true));
                two.act(cx, |view, _| {
                    view.model.connections.status.insert("west".into(), LinkStatus::Connected);
                });
            }
            Kind::Redis | Kind::Mongo => {}
        }

        check(cx, &pane, Check::Reload);
        two.wait(cx, "核对没有完成", |_, cx| match &pane {
            ToolPane::Structure(pane) => !pane.read(cx).outcome_unverified(),
            ToolPane::Admin(pane) => !pane.read(cx).outcome_unverified(),
            ToolPane::Redis(pane) => !pane.read(cx).outcome_unverified() && !pane.read(cx).running(),
            ToolPane::Mongo(pane) => !pane.read(cx).outcome_unverified() && !pane.read(cx).running(),
        });
        cx.update(|cx| match &pane {
            ToolPane::Redis(pane) => assert_eq!(pane.read(cx).database(), "0", "回到写入所在的库"),
            ToolPane::Mongo(pane) => assert_eq!((pane.read(cx).database(), pane.read(cx).collection()), ("shop", "products"), "回到写入所在的集合"),
            _ => {}
        });
        two_done(cx, stage);
    }
}

/// 对象树的删除、清空、重命名：执行中收起确认层不丢结果；没有回执不说成失败，重新预览之前不能再执行。
#[test]
fn a_closed_or_interrupted_tree_operation_still_reports() {
    use crate::app::shell::danger::{DangerKind, DangerPrompt};
    let object = |name: &str| crate::catalog::hierarchy::ObjectKey {
        connection_id: "pg".into(),
        connection_name: "Atlas".into(),
        engine: Engine::Postgres,
        database: "app".into(),
        schema: "public".into(),
        name: name.into(),
        kind: crate::catalog::ObjectKind::Table,
    };
    let running = |name: &str| {
        let mut prompt = DangerPrompt::new(DangerKind::Truncate, "node", object(name), "dev");
        prompt.take_request();
        prompt.running = true;
        prompt
    };
    let mut model = seeded_model(vec![record_for("pg", "Atlas", Engine::Postgres)]);

    let first = running("orders");
    let epoch = first.epoch;
    model.danger = Some(first);
    let _ = model.dispatch("danger-cancel");
    assert!(model.danger.is_none());
    assert_eq!(model.notice_key, Some("catalog.danger.inBackground"), "收起时说明还在执行");
    // 收起之后开了另一个对象的确认层：迟到的结果不动它。
    let second = running("lines");
    let second_epoch = second.epoch;
    model.danger = Some(second);
    assert!(!model.danger_finished(epoch, Err("lock timeout".into())));
    assert_eq!(model.notice_key, Some("catalog.danger.failedLater"));
    assert!(model.notice_detail.contains("orders") && model.notice_detail.contains("lock timeout"), "{}", model.notice_detail);
    assert!(model.danger.as_ref().is_some_and(|prompt| prompt.running && prompt.error.is_none()));

    model.danger_interrupted(second_epoch);
    let prompt = model.danger.as_ref().expect("确认层还开着");
    assert!(prompt.unknown && !prompt.running && !prompt.execute_ready());
    assert!(prompt.error.as_deref().is_some_and(|text| text.contains("可能已经执行")), "{:?}", prompt.error);
    let _ = model.dispatch("danger-preview");
    assert!(!model.danger.as_ref().unwrap().unknown, "按服务器现状重新预览后放开");

    let third = running("items");
    let epoch = third.epoch;
    model.danger = Some(third);
    let _ = model.dispatch("danger-cancel");
    model.danger_interrupted(epoch);
    assert_eq!(model.notice_key, Some("catalog.danger.unknownLater"));
    assert!(model.danger_background.is_empty());
}

/// 改到一半时对象在别处改了名：没应用的改动不套到新对象上，并说明原因；别的标签不受影响。
#[gpui_kit::test]
fn a_renamed_object_does_not_inherit_unapplied_changes(cx: &mut gpui_kit::TestAppContext) {
    let stage = Stage::new(cx, Kind::Structure);
    stage.enter(cx, State::Pending);
    let two = &stage.two;
    two.act(cx, |view, cx| {
        view.model.table_renamed("west", "main", "", "item", "goods");
        view.settle(cx);
        cx.notify();
    });
    two.frames(cx);
    two.act(cx, |view, cx| {
        let pane = view.structure();
        let pane = pane.read(cx);
        assert_eq!(pane.session.target.table, "goods");
        assert_eq!(pane.pending_changes(), 0, "原来的改动不带过来");
        let note = pane.session.note();
        assert!(note.contains("item") && note.contains("goods"), "{note}");
    });
    go(cx, two, &stage.tabs[1]);
    assert_eq!(two.act(cx, |view, cx| view.structure().read(cx).session.target.table.clone()), "note");
    two_done(cx, stage);
}
