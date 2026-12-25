//! 每侧一套视图宿主：两侧共有的状态只有一份，改动、回执与后台整理都到得了另一侧，也只落在该落的一侧。

use super::query_workspace::frame;
use super::split::{connection, workbench, Cx, Page, Two, LEFT_ROWS};
use super::*;
use crate::app::shell::split::PaneSide;
use crate::app::shell::view::JumpSource;
use crate::app::views::grid::{GridJump, GridNavigation};
use crate::connections::model::ConnectionDraft;
use crate::ddl::templates::{ColumnTemplate, TemplateColumn, TemplateStore, BUILTIN_TIMESTAMPS, BUILTIN_UUID};
use crate::transaction::TransactionState;

fn template(name: &str) -> ColumnTemplate {
    ColumnTemplate {
        id: format!("custom:{name}"),
        name: name.to_owned(),
        engines: Vec::new(),
        columns: vec![TemplateColumn { name: "created_by".into(), type_name: "bigint".into(), nullable: true, ..TemplateColumn::default() }],
    }
}

fn structures(cx: &mut Cx, two: &Two) -> [TemplateStore; 2] {
    two.act(cx, |view, cx| PaneSide::BOTH.map(|side| view.host_at(side).structure.read(cx).templates().clone()))
}

/// 常用字段模板只有外壳那一份：两侧都看得到，各改一处不互相覆盖，重启后还在。
#[gpui_kit::test]
fn column_templates_are_one_store_for_both_sides(cx: &mut gpui_kit::TestAppContext) {
    cx.executor().allow_parking();
    let dir = std::env::temp_dir().join(format!("rillsql-shell-split-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let services = services_at(&dir);
    let mut expected = TemplateStore::default();
    expected.upsert(template("审计字段")).unwrap();
    let state = AppState::new(ShellSettings::default(), SessionState::default()).with_templates(expected.clone());
    std::fs::write(services.state.path(), crate::state::to_bytes(&state).unwrap()).unwrap();
    let path = services.state.path().to_path_buf();
    let on_disk = |expected: &TemplateStore| std::fs::read(&path).ok().and_then(|bytes| crate::state::parse_stored(&bytes).ok()).is_some_and(|state| &state.column_templates == expected);

    let (window, view) = open_workbench_sized(cx, Arc::clone(&services), true, 1360., 800.);
    let two = Two { window, view, dir: dir.clone() };
    two.wait(cx, "模板没有读回来", |view, _| view.model.column_templates == expected);
    for table in ["item", "note"] {
        two.perform(cx, &format!("open-structure-for:west|west|main||{table}|sqlite|dev"));
    }
    two.perform(cx, "split-move-tab");
    assert!(two.act(cx, |view, _| view.model.split_shown()), "前提：左右各一张结构页");
    assert_eq!(structures(cx, &two), [expected.clone(), expected.clone()], "两侧都拿到保存过的模板");

    // 两侧先后各改一处：都只交出自己改的那一处。
    for (side, id) in [(PaneSide::Left, BUILTIN_UUID), (PaneSide::Right, BUILTIN_TIMESTAMPS)] {
        two.focus(cx, side);
        let pane = two.act(cx, |view, _| view.host_at(side).structure.clone());
        pane.update(cx, |pane, cx| pane.toggle_builtin_hidden(id, cx));
        two.frames(cx);
        expected.set_hidden(id, true);
        assert_eq!(two.act(cx, |view, _| view.model.column_templates.clone()), expected, "{side:?}: 外壳那一份");
        assert_eq!(structures(cx, &two), [expected.clone(), expected.clone()], "{side:?}: 另一侧立即看到");
    }
    // 在右侧新建一个，左侧马上能删掉它。
    let right = two.act(cx, |view, _| view.host_at(PaneSide::Right).structure.clone());
    right.update(cx, |pane, cx| {
        pane.new_template();
        pane.write_draft(8, "操作人".into());
        pane.write_draft(50_000, "operator".into());
        pane.write_draft(60_000, "bigint".into());
        pane.save_template(cx).unwrap();
        pane.close_template_manager();
    });
    two.frames(cx);
    let [left, _] = structures(cx, &two);
    let created = left.custom.iter().find(|item| item.name == "操作人").expect("右侧新建的在左侧也有").id.clone();
    assert_eq!(left.custom.len(), 2);
    two.act(cx, |view, _| view.host_at(PaneSide::Left).structure.clone()).update(cx, |pane, cx| pane.delete_template(&created, cx));
    two.frames(cx);
    assert_eq!(structures(cx, &two), [expected.clone(), expected.clone()]);
    two.wait(cx, "没有写盘", |_, _| on_disk(&expected));
    cx.update_window(window, |_, window, _| window.remove_window()).unwrap();
    cx.run_until_parked();

    // 重启：会话里的分屏一并恢复，两侧仍是同一份模板。
    let (window, view) = open_workbench_sized(cx, services, true, 1360., 800.);
    let two = Two { window, view, dir };
    two.wait(cx, "重启后没有恢复分屏", |view, _| view.model.split_shown());
    assert_eq!(structures(cx, &two), [expected.clone(), expected.clone()], "重启后两侧都在");
    assert!(on_disk(&expected));
    two.done(cx);
}

/// 从连接页把一条连接存成只读或可写，走真实的保存任务。
fn save_read_only(cx: &mut Cx, two: &Two, id: &str, read_only: bool) {
    let mut draft = ConnectionDraft::blank(Engine::Sqlite);
    draft.id = Some(id.to_owned());
    draft.name = id.to_owned();
    draft.file_path = two.dir.join(format!("{id}.sqlite")).display().to_string();
    draft.read_only = read_only;
    two.act(cx, |view, cx| {
        view.model.connections.editor = Some(draft);
        view.perform("conn-save", cx);
    });
    two.wait(cx, "连接没有存好", |view, _| view.services.query.cached_read_only(id) == Some(read_only) && view.model.running_jobs == 0);
    two.act(cx, |view, cx| {
        view.model.shell.page = crate::app::AppPage::Workspace;
        cx.notify();
    });
    two.frames(cx);
}

/// 连接改成只读或改回可写：两侧已打开的表与查询结果都跟着变，只读时说明原因，发出前的拦截不变。
#[gpui_kit::test]
fn read_only_follows_the_connection_on_both_sides(cx: &mut gpui_kit::TestAppContext) {
    for page in [Page::Query, Page::Table] {
        for side in PaneSide::BOTH {
            let cx = &mut cx.new_app();
            let what = format!("{page:?} 在{side:?}");
            let two = workbench(cx, 1360.);
            let (left, right) = if side == PaneSide::Left { (page, Page::Query) } else { (Page::Query, page) };
            let tabs = two.split(cx, left, right, false, side);
            let tab = if side == PaneSide::Left { tabs.0 } else { tabs.1 };
            let origin = connection(side, false);
            if page == Page::Query {
                two.click_in(cx, side, "context-act-run");
                two.wait(cx, &what, |view, cx| view.query().read(cx).cell(0, 1, cx) == format!("{origin}-item-1") && !view.query().read(cx).busy());
                two.click_in(cx, side, "grid-unlock");
            }
            let writable = |view: &super::super::view::Workbench, cx: &gpui_kit::App| match page {
                Page::Query => view.host_at(side).query.read(cx).grid_writable(cx),
                Page::Table => view.table_panes_for(&tab).unwrap().read(cx).writable(),
            };
            two.wait(cx, &what, writable);
            let reason = |cx: &mut Cx| cx.update_window(two.window, |_, window, _| window.within(super::split::card(side)).try_find("grid-readonly-reason").is_some()).unwrap();
            assert!(!reason(cx), "{what}: 可写时没有只读说明");

            // 用户停在另一侧时改的配置。
            two.focus(cx, side.other());
            save_read_only(cx, &two, origin, true);
            assert!(!two.act(cx, |view, cx| writable(view, cx)), "{what}: 变只读");
            assert!(reason(cx), "{what}: 说明只读原因");
            two.focus(cx, side);
            let staged = two.act(cx, |view, cx| match page {
                Page::Query => view.query().update(cx, |pane, cx| pane.stage_active_result_cell_for_test(0, 1, "只读后写入", cx)),
                Page::Table => view.table_panes_for(&tab).unwrap().update(cx, |pane, _| pane.stage_cell(0, 1, "只读后写入")),
            });
            assert!(!staged, "{what}: 只读时不再接受修改");

            two.focus(cx, side.other());
            save_read_only(cx, &two, origin, false);
            assert!(two.act(cx, |view, cx| writable(view, cx)), "{what}: 改回可写");
            assert!(!reason(cx), "{what}: 只读说明一起消失");
            assert_eq!(two.label(origin, "item", 1), format!("{origin}-item-1"));
            two.done(cx);
        }
    }
}

/// 右侧查询结果已解锁、可以暂存。返回（左标签, 右标签）。
fn unlocked_on_right(cx: &mut Cx, two: &Two) -> (String, String) {
    let tabs = two.split(cx, Page::Query, Page::Query, false, PaneSide::Right);
    two.click_in(cx, PaneSide::Right, "context-act-run");
    two.wait(cx, "没有结果", |view, cx| view.query().read(cx).cell(0, 1, cx) == "east-item-1" && !view.query().read(cx).busy());
    two.click_in(cx, PaneSide::Right, "grid-unlock");
    two.wait(cx, "没有解锁", |view, cx| view.query().read(cx).grid_writable(cx));
    tabs
}

/// 另一侧结果里没提交的修改、正在写入的结果：人在这一侧时，关标签与关窗口照样先问或拦下。
#[gpui_kit::test]
fn the_other_sides_unsaved_and_submitting_results_still_guard_closing(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let (left, right) = unlocked_on_right(cx, &two);
    assert!(two.act(cx, |view, cx| view.query().update(cx, |pane, cx| pane.stage_active_result_cell_for_test(0, 1, "写进去的", cx))));
    two.focus(cx, PaneSide::Left);
    let flags = |cx: &mut Cx| two.act(cx, |view, _| view.model.tabs.iter().find(|tab| tab.id == right).map(|tab| (tab.uncommitted_cells, tab.submitting_cells)).unwrap());
    assert_eq!(flags(cx), (true, false), "人在左侧，右侧的未提交标记还在");
    assert!(!two.act(cx, |view, cx| view.allow_close(cx)), "关窗口先问");
    two.perform(cx, "close-stay");
    two.act(cx, |view, cx| {
        view.model.request_close_tab(&right);
        view.settle(cx);
    });
    assert!(two.act(cx, |view, _| view.model.close_prompt.is_some()), "关那个标签先问");
    two.perform(cx, "close-stay");
    assert_eq!((two.side(cx), two.active(cx)), (PaneSide::Left, Some(left)));

    // 确认写入后立刻回到左侧：写完之前标记为提交中，关闭被拦下。
    two.focus(cx, PaneSide::Right);
    two.perform(cx, "commit");
    cx.update_window(two.window, |_, window, cx| window.within("pane-right").click("grid-preview-confirm", cx)).unwrap();
    two.act(cx, |view, cx| {
        view.focus_side(PaneSide::Left, cx);
        view.settle(cx);
        assert_eq!(view.model.side(), PaneSide::Left);
        assert!(view.model.tabs.iter().any(|tab| tab.id == right && tab.submitting_cells), "右侧仍标记为正在写入");
        view.model.request_close_tab(&right);
        assert!(view.model.tabs.iter().any(|tab| tab.id == right), "写入途中不能关");
        assert_eq!(view.model.notice_key, Some("shell.closeGuard.submitting"));
    });
    two.wait(cx, "没有写完", |view, _| !view.model.tabs.iter().any(|tab| tab.submitting_cells || tab.uncommitted_cells));
    assert_eq!(two.label("east", "item", 1), "写进去的");
    two.done(cx);
}

/// 刚打开的表还没有网格：命令不执行，也不落到别的表上。
#[gpui_kit::test]
fn commands_without_a_target_do_not_reach_another_table(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let (staged, other) = two.split(cx, Page::Table, Page::Table, false, PaneSide::Left);
    for (tab, text) in [(&staged, "左侧的修改"), (&other, "右侧的修改")] {
        two.pane(cx, tab).update(cx, |pane, cx| {
            pane.choose_cell(0, 1);
            assert!(pane.stage_cell(0, 1, text));
            cx.notify();
        });
    }
    two.frames(cx);
    let shown = |cx: &mut Cx| {
        [&staged, &other].map(|tab| {
            let pane = two.pane(cx, tab);
            cx.update(|cx| {
                let pane = pane.read(cx);
                (pane.cell(0, 1), pane.uncommitted(), pane.preview_open(), pane.committing(), pane.active_conditions(), pane.loaded_len(), pane.fetching())
            })
        })
    };
    let before = shown(cx);
    // 同一轮里打开新表并发命令：这时还没有画过，新表没有网格。
    two.act(cx, |view, cx| {
        view.perform("open-table:west|west|main||note|sqlite|dev", cx);
        let opened = view.model.active_tab.clone().unwrap();
        assert!(view.table_panes_for(&opened).is_none(), "前提：网格还没建");
        assert!(view.active_table_pane(cx).is_none(), "没有目标就是没有目标");
        for command in ["grid-filter-value", "mark-delete", "grid-undo", "commit", "grid-discard", "grid-refresh", "grid-page-next"] {
            view.perform(command, cx);
        }
    });
    assert_eq!(shown(cx), before, "两侧原有的表都没有动");
    two.frames(cx);
    two.wait(cx, "新表没有读完", |view, cx| view.active_table_pane(cx).is_some_and(|pane| !pane.read(cx).fetching()));
    assert_eq!(shown(cx), before);
    assert_eq!((two.label("west", "item", 1), two.label("east", "item", 1)), ("west-item-1".to_owned(), "east-item-1".to_owned()));
    two.done(cx);
}

fn idle_transaction(view: &super::super::view::Workbench, connection: &str) -> bool {
    !view.transaction_busy() && view.services.connections.transaction_snapshot(connection).is_none_or(|snapshot| snapshot.state == TransactionState::Idle)
}

/// 事务回执回到发起的一侧：人已经点到另一侧也一样，不会一直显示忙碌；同一条连接两侧都收到。
#[gpui_kit::test]
fn transaction_receipts_reach_every_side_on_that_connection(cx: &mut gpui_kit::TestAppContext) {
    for same in [false, true] {
        for side in PaneSide::BOTH {
            let cx = &mut cx.new_app();
            let what = format!("{side:?} 同连接={same}");
            let two = workbench(cx, 1360.);
            two.split(cx, Page::Table, Page::Table, same, side);
            let own = connection(side, same);
            let bar = |cx: &mut Cx, at: PaneSide| two.act(cx, |view, _| view.at_side(at, |view| (view.model.transactions.busy, view.model.transactions.effect)));
            two.act(cx, |view, cx| {
                view.perform("tx-begin", cx);
                view.focus_side(side.other(), cx);
            });
            two.wait(cx, &what, |view, _| view.services.connections.transaction_snapshot(own).is_some_and(|snapshot| snapshot.state == TransactionState::Active) && !view.transaction_busy());
            let began = (false, Some(crate::transaction::TransactionEffect::Began));
            assert_eq!(bar(cx, side), began, "{what}: 发起的一侧收到回执");
            assert_eq!(bar(cx, side.other()), if same { began } else { (false, None) }, "{what}: 另一侧");
            two.focus(cx, side);
            two.perform(cx, "tx-rollback");
            two.wait(cx, &what, |view, _| idle_transaction(view, own));
            two.done(cx);
        }
    }
}

/// 一侧结束事务：另一侧同一条连接上的查询结果标为可能过期，别的连接不动；没提交的修改留着。
#[gpui_kit::test]
fn ending_a_transaction_marks_the_other_sides_results(cx: &mut gpui_kit::TestAppContext) {
    for same in [true, false] {
        for side in PaneSide::BOTH {
            let cx = &mut cx.new_app();
            let what = format!("{side:?} 同连接={same}");
            let two = workbench(cx, 1360.);
            let tabs = two.split(cx, Page::Query, Page::Query, same, side);
            let other = side.other();
            for at in PaneSide::BOTH {
                two.click_in(cx, at, "context-act-run");
                two.wait(cx, &what, |view, cx| !view.host_at(at).query.read(cx).busy() && !view.host_at(at).query.read(cx).cell(0, 1, cx).is_empty());
            }
            two.focus(cx, side);
            two.perform(cx, "tx-begin");
            two.wait(cx, &what, |view, _| !idle_transaction(view, connection(side, same)) && !view.transaction_busy());
            two.perform(cx, "tx-commit");
            two.wait(cx, &what, |view, _| idle_transaction(view, connection(side, same)));
            let stale = |cx: &mut Cx, at: PaneSide| {
                let tab = if at == PaneSide::Left { &tabs.0 } else { &tabs.1 };
                two.act(cx, |view, cx| view.host_at(at).query.read(cx).results_stale(tab))
            };
            assert!(stale(cx, side), "{what}: 自己这一侧");
            assert_eq!(stale(cx, other), same, "{what}: 另一侧只在同一条连接时标记");
            two.done(cx);
        }
    }
}

/// 关另一侧的标签：那一侧换成邻居，当前侧不动；批量关闭只管自己这一侧。
#[gpui_kit::test]
fn closing_tabs_never_reaches_across_sides(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let (left, right) = two.split(cx, Page::Table, Page::Table, false, PaneSide::Right);
    let extra = two.open(cx, Page::Table, "east", "note");
    assert_eq!(two.act(cx, |view, _| view.model.side_of(&extra)), Some(PaneSide::Right));
    two.focus(cx, PaneSide::Left);
    let before = two.facts(cx, PaneSide::Left);
    two.act(cx, |view, cx| {
        view.model.request_close_tab(&extra);
        view.settle(cx);
    });
    two.frames(cx);
    assert_eq!((two.side(cx), two.active(cx)), (PaneSide::Left, Some(left.clone())), "用户留在左侧");
    assert_eq!(two.act(cx, |view, _| view.model.active_on(PaneSide::Right).map(|tab| tab.id.clone())), Some(right.clone()), "右侧换成邻居");
    assert_eq!(two.facts(cx, PaneSide::Left), before);

    let open = |cx: &mut Cx| two.act(cx, |view, _| view.model.tabs.iter().map(|tab| tab.id.clone()).collect::<Vec<_>>());
    for command in ["tab-close-others", "tab-close-right", "tab-close-unmodified", "tab-close-all"] {
        two.focus(cx, PaneSide::Left);
        let extra = two.open(cx, Page::Table, "west", "note");
        assert_eq!(two.act(cx, |view, _| view.model.side_of(&extra)), Some(PaneSide::Left));
        if command == "tab-close-right" {
            // 右侧的标签排在后面：只按顺序关就会把它带走。
            let first = two.act(cx, |view, _| view.model.tabs.iter().find(|tab| tab.side == PaneSide::Left).map(|tab| tab.id.clone())).unwrap();
            two.click_in(cx, PaneSide::Left, &format!("tab-{first}"));
        }
        two.perform(cx, command);
        assert!(open(cx).contains(&right), "{command}: 右侧的标签还在");
        assert!(!two.act(cx, |view, _| view.model.close_prompt.is_some()), "{command}");
        if !two.act(cx, |view, _| view.model.split_on()) {
            break;
        }
    }
    assert_eq!(open(cx), std::slice::from_ref(&right), "全部关闭只清空了左侧");
    two.done(cx);
}

/// 另一侧的查询页或表格请求键盘：不从用户正在用的一侧抢走。
#[gpui_kit::test]
fn a_background_side_never_takes_the_keyboard(cx: &mut gpui_kit::TestAppContext) {
    for (left, right) in [(Page::Query, Page::Query), (Page::Table, Page::Table), (Page::Query, Page::Table), (Page::Table, Page::Query)] {
        for side in PaneSide::BOTH {
            let cx = &mut cx.new_app();
            let what = format!("{left:?}+{right:?} 当前{side:?}");
            let two = workbench(cx, 1360.);
            let tabs = two.split(cx, left, right, false, side);
            let other = side.other();
            let (tab, page) = if other == PaneSide::Left { (&tabs.0, left) } else { (&tabs.1, right) };
            let holds = |cx: &mut Cx| {
                cx.update_window(two.window, |_, window, cx| {
                    let focus = two.view.read(cx).host_at(side).focus.clone();
                    focus.contains_focused(window, cx)
                })
                .unwrap()
            };
            assert!(holds(cx), "{what}: 前提");
            match page {
                Page::Query => two.query(cx, other).update(cx, |pane, cx| {
                    pane.request_focus();
                    cx.notify();
                }),
                Page::Table => two.pane(cx, tab).update(cx, |pane, cx| {
                    pane.request_focus();
                    cx.notify();
                }),
            }
            for _ in 0..6 {
                two.frames(cx);
            }
            assert!(holds(cx), "{what}: 键盘还在原来的一侧");
            assert_eq!(two.side(cx), side, "{what}: 当前侧不变");
            two.done(cx);
        }
    }
}

/// 结构页改完表、人已经点到另一侧：标签名与另一侧的表照样跟上，不用等用户回来。
#[gpui_kit::test]
fn structure_receipts_land_while_the_user_is_on_the_other_side(cx: &mut gpui_kit::TestAppContext) {
    for side in PaneSide::BOTH {
        let cx = &mut cx.new_app();
        let two = workbench(cx, 1360.);
        let spec = "open-structure-for:west|west|main||item|sqlite|dev";
        let mut opened = Vec::new();
        for at in PaneSide::BOTH {
            if at == side {
                two.perform(cx, spec);
                two.wait(cx, "结构没有读完", |view, cx| !view.structure().read(cx).session.kept_columns.is_empty());
            } else {
                two.open(cx, Page::Table, "west", "item");
            }
            opened.push(two.active(cx).unwrap());
        }
        two.perform(cx, "split-move-tab");
        two.focus(cx, side);
        let pane = two.act(cx, |view, _| view.host_at(side).structure.clone());
        pane.update(cx, |pane, cx| {
            pane.session.section = crate::app::views::structure::Section::Danger;
            pane.session.danger = crate::app::views::structure::DangerKind::Rename;
            pane.session.rename_to = "renamed".into();
            pane.preview(cx);
        });
        two.wait(cx, "没有生成预览", |_, cx| !pane.read(cx).session.preview_sql().is_empty());
        // 确认后立刻换侧：回执一定在换侧之后才到。
        pane.update(cx, |pane, cx| {
            pane.confirm(cx);
            if !pane.executing() {
                pane.confirm(cx);
            }
            assert!(pane.executing(), "前提：正在执行");
        });
        two.act(cx, |view, _| assert!(view.model.focus_side(side.other())));
        two.wait(cx, "标签没有跟着改名", |view, _| view.model.tabs.iter().all(|tab| tab.title == "renamed"));
        assert_eq!(two.side(cx), side.other(), "{side:?}: 用户留在他点的一侧");
        two.done(cx);
    }
}

/// 打开 SQL 文件：读文件期间点到另一侧，文件仍在发起的一侧打开。
#[gpui_kit::test]
fn an_opened_file_lands_on_the_side_that_asked(cx: &mut gpui_kit::TestAppContext) {
    for side in PaneSide::BOTH {
        let cx = &mut cx.new_app();
        let two = workbench(cx, 1360.);
        two.split(cx, Page::Table, Page::Table, false, side);
        let file = two.dir.join("report.sql");
        std::fs::write(&file, "SELECT 'from file'").unwrap();
        two.act(cx, |view, cx| {
            view.open_dropped_or_picked_paths(&[file], false, cx);
            view.focus_side(side.other(), cx);
        });
        two.wait(cx, "文件没有打开", |view, _| view.model.tabs.iter().any(|tab| tab.draft.contains("from file")));
        two.act(cx, |view, _| {
            let tab = view.model.tabs.iter().find(|tab| tab.draft.contains("from file")).unwrap();
            assert_eq!(tab.side, side, "落在发起的一侧");
            assert_eq!(view.model.side(), side.other(), "用户留在他点的一侧");
        });
        two.done(cx);
    }
}

/// 手动收起过的结果区各记各的：在一侧操作不会清掉另一侧的，重启后都还在。
#[gpui_kit::test]
fn both_sides_keep_their_own_result_layout(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let tabs = two.split(cx, Page::Query, Page::Query, false, PaneSide::Left);
    for side in PaneSide::BOTH {
        two.click_in(cx, side, "context-act-run");
        two.wait(cx, "没有结果", |view, cx| !view.host_at(side).query.read(cx).busy() && !view.host_at(side).query.read(cx).cell(0, 1, cx).is_empty());
        two.focus(cx, side);
        two.perform(cx, "toggle-results");
    }
    let saved = |cx: &mut Cx| {
        two.act(cx, |view, _| {
            let session = view.model.snapshot().session;
            [&tabs.0, &tabs.1].map(|id| session.tabs.iter().find(|tab| &tab.id == id).and_then(|tab| tab.result_pane).and_then(|pane| pane.open))
        })
    };
    assert_eq!(saved(cx), [Some(false), Some(false)], "两侧都记下手动收起");
    for side in PaneSide::BOTH {
        two.focus(cx, side);
        two.act(cx, |view, cx| view.save_query_layout(cx));
        assert_eq!(saved(cx), [Some(false), Some(false)], "{side:?}: 存一侧不丢另一侧");
    }
    two.done(cx);
}

/// 正在读取的 Redis、MongoDB 页面整个搬过去，读到的内容落在它自己的页面；正在写入的表不能搬，并说明原因。
#[gpui_kit::test]
fn busy_pages_stay_on_their_side(cx: &mut gpui_kit::TestAppContext) {
    for redis in [true, false] {
        for side in PaneSide::BOTH {
            let cx = &mut cx.new_app();
            cx.executor().allow_parking();
            let kind = if redis { "redis" } else { "mongo" };
            let what = format!("{kind} {side:?}");
            let dir = std::env::temp_dir().join(format!("rillsql-shell-split-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let services = super::super::ux_verification::matrix::pages::stores(&dir);
            let (window, view) = open_workbench_sized(cx, services, false, 1360., 800.);
            frame(cx, window);
            let two = Two { window, view, dir };
            two.act(cx, |view, _| {
                for id in ["west", "east"].map(|at| format!("{kind}-{at}")) {
                    view.model.connections.rows.push(record_for(&id, &id, if redis { Engine::Redis } else { Engine::Mongodb }));
                    view.model.connections.status.insert(id, crate::app::views::connections::LinkStatus::Connected);
                }
            });
            let idle = |view: &super::super::view::Workbench, cx: &gpui_kit::App| {
                PaneSide::BOTH.iter().all(|at| if redis { !view.host_at(*at).redis.read(cx).running() } else { !view.host_at(*at).mongo.read(cx).running() })
            };
            for (at, place) in (if redis { ["0", "1"] } else { ["shop|products", "archive|orders_2025"] }).into_iter().enumerate() {
                let connection = format!("{kind}-{}", ["west", "east"][at]);
                two.perform(cx, &format!("open-{kind}:{connection}|{connection}|{place}"));
                two.wait(cx, &what, idle);
            }
            two.perform(cx, "split-move-tab");
            two.wait(cx, &what, idle);
            two.focus(cx, side);
            let tab = two.active(cx).unwrap();
            // 同一轮里刷新再搬：读取的回执还没轮到。
            two.act(cx, |view, cx| {
                view.perform(&format!("{kind}-refresh"), cx);
                assert!(!idle(view, cx), "{what}: 前提：正在读取");
                view.perform("split-move-tab", cx);
                assert_eq!(view.model.active_tab.as_deref(), Some(tab.as_str()), "{what}: 搬过去后还是当前标签");
            });
            two.wait(cx, &what, idle);
            two.act(cx, |view, cx| {
                let read = if redis { view.redis().read(cx).keys().len() } else { view.mongo().read(cx).documents().len() };
                assert!(read > 0, "{what}: 读到的内容在它自己的页面里");
            });
            assert!(!two.act(cx, |view, _| view.model.split_on()), "{what}: 读完以后搬得动，一侧空了回到单栏");
            two.done(cx);
        }
    }

    let cx = &mut cx.new_app();
    let two = workbench(cx, 1360.);
    let (_, right) = two.split(cx, Page::Query, Page::Table, false, PaneSide::Right);
    two.pane(cx, &right).update(cx, |pane, cx| {
        pane.choose_cell(0, 1);
        assert!(pane.stage_cell(0, 1, "写入途中"));
        cx.notify();
    });
    two.frames(cx);
    two.perform(cx, "commit");
    cx.update_window(two.window, |_, window, cx| window.within("pane-right").click("grid-preview-confirm", cx)).unwrap();
    two.act(cx, |view, cx| {
        assert!(view.table_panes_for(&right).unwrap().read(cx).committing(), "前提：正在写入");
        view.perform("split-move-tab", cx);
        assert_eq!(view.model.side_of(&right), Some(PaneSide::Right), "写入途中没有搬走");
        assert_eq!(view.model.notice_key, Some("shell.split.submitting"));
    });
    two.wait(cx, "没有写完", |view, cx| !view.table_panes_for(&right).unwrap().read(cx).committing());
    assert_eq!(two.label("east", "item", 1), "写入途中");
    two.done(cx);
}

/// 不在当前侧的页面发回外壳的命令、跳转与导出：都算在它自己那一侧，不算在用户正看的一侧。
#[gpui_kit::test]
fn requests_from_a_page_belong_to_its_own_side(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    two.split(cx, Page::Query, Page::Query, false, PaneSide::Left);
    for side in PaneSide::BOTH {
        two.focus(cx, side);
        two.perform(cx, "tx-begin");
        two.wait(cx, "事务没有开始", |view, _| !view.transaction_busy() && !idle_transaction(view, connection(side, false)));
    }
    // 查询页把回滚交回外壳：右侧发的只回滚右侧的连接。
    two.focus(cx, PaneSide::Left);
    two.query(cx, PaneSide::Right).update(cx, |pane, cx| pane.command("query-tx-rollback", cx));
    two.wait(cx, "右侧没有回滚", |view, _| view.services.connections.transaction_snapshot("east").is_none_or(|snapshot| snapshot.state == TransactionState::Idle));
    assert_eq!(two.state(cx, "west"), TransactionState::Active, "左侧的事务还在");
    assert_eq!(two.side(cx), PaneSide::Left);
    two.perform(cx, "tx-rollback");
    two.wait(cx, "左侧没有回滚", |view, _| idle_transaction(view, "west"));

    // 右侧结果里的外键跳转：新表落在右侧，返回回到右侧的查询。
    let origin = two.act(cx, |view, _| view.model.active_on(PaneSide::Right).map(|tab| tab.id.clone())).unwrap();
    let host = two.act(cx, |view, _| view.model.host_of(PaneSide::Right));
    two.act(cx, |view, cx| {
        assert_eq!(view.model.side(), PaneSide::Left, "前提：用户在左侧");
        let navigation = GridNavigation {
            connection_id: "east".into(),
            connection_name: "east".into(),
            database: "main".into(),
            schema: String::new(),
            table: "note".into(),
            engine: "sqlite".into(),
            environment: "dev".into(),
            keys: vec![("id".into(), "2".into())],
        };
        view.follow_jump(JumpSource::Host(host), GridJump::Open(navigation), cx);
    });
    two.wait(cx, "跳转没有落地", |view, cx| view.active_table_pane(cx).is_some_and(|pane| !pane.read(cx).fetching() && pane.read(cx).loaded_len() == 1));
    assert_eq!(two.side(cx), PaneSide::Right, "新表落在发出跳转的一侧");
    let landed = two.active(cx).unwrap();
    assert_eq!(cx.update(|cx| two.view.read(cx).table_panes_for(&landed).unwrap().read(cx).cell(0, 1)), "east-note-2");

    // 表标签发出的跳转按标签找来处，用户在哪一侧都一样。
    two.focus(cx, PaneSide::Left);
    two.act(cx, |view, cx| view.follow_jump(JumpSource::Tab(landed.clone()), GridJump::Back(origin.clone()), cx));
    two.frames(cx);
    assert_eq!((two.side(cx), two.active(cx)), (PaneSide::Right, Some(origin)));
    assert_eq!(LEFT_ROWS, two.act(cx, |view, _| view.model.active_on(PaneSide::Left).map(|tab| tab.draft.clone())).unwrap(), "左侧的草稿不变");
    two.done(cx);
}

/// 选过的执行计划视图只有一份：一侧换了，另一侧跟着换，不等重启。
#[gpui_kit::test]
fn the_plan_view_choice_is_shared(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let (left, right) = two.split(cx, Page::Query, Page::Query, false, PaneSide::Left);
    two.act(cx, |view, cx| {
        for id in [&left, &right] {
            view.model.tabs.iter_mut().find(|tab| &tab.id == id).unwrap().draft = "EXPLAIN QUERY PLAN SELECT * FROM item a JOIN note b ON a.id = b.id".to_owned();
        }
        view.settle(cx);
    });
    two.frames(cx);
    for side in PaneSide::BOTH {
        two.click_in(cx, side, "context-act-run");
        two.wait(cx, "没有执行计划", |view, cx| !view.host_at(side).query.read(cx).busy() && view.host_at(side).query.read(cx).run_count() == 1);
    }
    let raw = |cx: &mut Cx, side: PaneSide| cx.update_window(two.window, |_, window, _| window.within(super::split::card(side)).find("plan-view-raw").selected()).unwrap();
    assert_eq!(PaneSide::BOTH.map(|side| raw(cx, side)), [Some(false), Some(false)], "前提：都是默认视图");
    two.click_in(cx, PaneSide::Left, "plan-view-raw");
    assert_eq!(PaneSide::BOTH.map(|side| raw(cx, side)), [Some(true), Some(true)]);
    two.done(cx);
}

/// 同一条 Redis 连接两侧各开一个库：键空间偏好各改一处，都留下来，也都存进连接。
#[gpui_kit::test]
fn keyspace_preferences_are_not_overwritten_from_the_other_side(cx: &mut gpui_kit::TestAppContext) {
    cx.executor().allow_parking();
    let dir = std::env::temp_dir().join(format!("rillsql-shell-split-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let services = super::super::ux_verification::matrix::pages::stores(&dir);
    let (window, view) = open_workbench_sized(cx, Arc::clone(&services), false, 1360., 800.);
    frame(cx, window);
    let two = Two { window, view, dir };
    two.act(cx, |view, _| {
        view.model.connections.rows.push(record_for("redis-west", "redis-west", Engine::Redis));
        view.model.connections.status.insert("redis-west".into(), crate::app::views::connections::LinkStatus::Connected);
    });
    let idle = |view: &super::super::view::Workbench, cx: &gpui_kit::App| PaneSide::BOTH.iter().all(|at| !view.host_at(*at).redis.read(cx).running());
    for database in ["0", "1"] {
        two.perform(cx, &format!("open-redis:redis-west|redis-west|{database}"));
        two.wait(cx, "没有读完", idle);
    }
    two.perform(cx, "split-move-tab");
    two.wait(cx, "没有读完", idle);
    assert!(two.act(cx, |view, _| view.model.split_shown()));
    let panes = two.act(cx, |view, _| PaneSide::BOTH.map(|side| view.host_at(side).redis.clone()));
    panes[0].update(cx, |pane, cx| pane.save_prefs_for_test(": |", cx));
    two.frames(cx);
    panes[1].update(cx, |pane, cx| pane.command("redis-inspector-toggle", cx));
    two.frames(cx);
    for pane in &panes {
        let prefs = cx.update(|cx| pane.read(cx).prefs().clone());
        assert_eq!((prefs.separators, prefs.inspector_hidden), (vec![":".to_owned(), "|".to_owned()], true), "两处改动都在");
    }
    let stored = || {
        let connections = Arc::clone(&services.connections);
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async move { crate::application::redis::load_prefs(connections.as_ref(), "redis-west").await })
        })
        .join()
        .unwrap()
    };
    let expected = cx.update(|cx| panes[0].read(cx).prefs().clone());
    two.wait(cx, "没有存下来", |_, _| stored() == expected);
    two.done(cx);
}
