//! 查询工作区的外壳级测试：运行按钮与下拉、事务控件、结果区开合与保存、从侧栏打开后的键盘归属。

use super::*;
use crate::app::views::query::ResultLayout;
use crate::app::FocusTarget;

pub(super) fn layout(view: &gpui_kit::Entity<super::super::view::Workbench>, cx: &gpui_kit::App) -> ResultLayout {
    view.read(cx).query().read(cx).result_layout()
}

/// Mod+J 真的开合结果区，结果与焦点都还在。
#[gpui_kit::test]
fn mod_j_toggles_the_results_area(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rillsql-shell-mod-j-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (window, view) = open_workbench(cx, services_at(&dir), false);
    cx.update(crate::app::bind_keys);
    cx.update(|cx| crate::app::install_workbench_actions(cx, &view));
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.perform("new-query", cx));
        window.render_frame(cx);
        view.update(cx, |view, cx| view.plant_query_result(vec!["id".into()], vec![vec!["1".into()]], cx));
        window.render_frame(cx);
        assert_eq!(layout(&view, cx), ResultLayout::Normal);
        window.press("secondary-j", cx);
        window.render_frame(cx);
        assert_eq!(layout(&view, cx), ResultLayout::Collapsed, "Mod+J 收起结果区");
        window.press("secondary-j", cx);
        window.render_frame(cx);
        assert_eq!(layout(&view, cx), ResultLayout::Normal, "再按一次展开");
    })
    .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// 键盘在表格里、刚点过侧栏切换条：命令面板里的“固定对象”作用于当前表，不动侧栏那一行。
#[gpui_kit::test]
fn pinning_from_the_palette_follows_the_keyboard_not_the_last_sidebar_click(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir, _) = pinned_table_after_switching_sections(cx);
    cx.update(|cx| crate::app::install_workbench_actions(cx, &view));
    cx.update_window(window, |_, window, cx| {
        // 当前标签换成另一张表：两边目标不同，才分得清命令落在哪一边。
        view.update(cx, |view, cx| {
            view.model.open_item(WorkItemKind::Table, item_spec("notes", "笔记", "note"));
            cx.notify();
        });
        window.render_frame(cx);
        window.render_frame(cx);
        let grid = view.read(cx).table_pane(cx).expect("pane").read(cx).focus_handle();
        window.focus(&grid, cx);
        window.render_frame(cx);
        window.click("sidebar-tab-history", cx);
        window.render_frame(cx);
        window.click("sidebar-tab-objects", cx);
        window.render_frame(cx);
        assert!(grid.contains_focused(window, cx), "前提：点切换条不抢表格的键盘");
        assert_eq!(view.read(cx).model.shell.focus, FocusTarget::Sidebar, "前提：刚操作过侧栏");
        window.press("secondary-k", cx);
        window.render_frame(cx);
        assert!(view.read(cx).model.shell.palette_open);
        view.update(cx, |view, cx| {
            view.model.shell.close_overlay();
            view.perform("toggle-pin-object", cx);
        });
        let names: Vec<String> = view.read(cx).model.shortcuts.pinned.iter().map(|item| item.name.clone()).collect();
        assert_eq!(names, ["item", "note"], "固定的是当前表，侧栏原有的固定还在");
    })
    .unwrap();
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

/// 从侧栏打开表之后，真实键盘焦点在表格里：方向键移动选区，Delete 标记行，不动固定对象。
#[gpui_kit::test]
fn opening_a_table_from_the_sidebar_hands_the_keyboard_to_the_grid(cx: &mut gpui_kit::TestAppContext) {
    for path in ["click", "enter"] {
        let (window, view, dir) = sqlite_notes_workbench(cx, true);
        exec_outside(&dir.join("items.sqlite"), "INSERT INTO item (id, label) VALUES (1, 'first'), (2, 'second')");
        wait_for_shell_ready(cx, window, &view);
        cx.update(crate::app::bind_keys);
        cx.update(|cx| {
            view.update(cx, |view, cx| {
                view.model.toggle_object_pin(ObjectTarget::new("notes", "笔记", "main", "", "item", "sqlite", "dev"));
                cx.notify();
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            if path == "click" {
                window.click(shortcut_id("shortcut", "notes", "item"), cx);
            } else {
                view.update(cx, |view, _| {
                    let key = super::super::shortcuts::shortcut_key(&view.model.shortcuts.pinned[0].clone());
                    view.model.explorer_current = Some(super::super::explorer::ExplorerRow::Shortcut(key));
                    view.model.shell.focus = FocusTarget::Sidebar;
                });
                let nav = view.read(cx).nav_focus.clone();
                window.focus(&nav, cx);
                window.render_frame(cx);
                window.press("enter", cx);
            }
        })
        .unwrap();
        assert!(pump_until(cx, window, &view, |view, cx| view.table_cell(1, 1, cx) == "second"), "{path}: 数据没有读出来");
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            let pane = view.read(cx).table_pane(cx).expect("pane");
            let grid = pane.read(cx).focus_handle();
            assert!(grid.contains_focused(window, cx), "{path}: 打开后键盘在表格里");
            window.press("down", cx);
            window.render_frame(cx);
            assert!(pane.read(cx).focus_cell().is_some(), "{path}: 方向键落在表格");
            window.press("delete", cx);
            window.render_frame(cx);
            assert_eq!(view.read(cx).model.shortcuts.pinned.len(), 1, "{path}: 固定对象不受影响");
            assert!(view.read(cx).table_uncommitted(cx), "{path}: Delete 标记表格行");
        })
        .unwrap();
        close_window(cx, window);
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn open_two_statement_query(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &gpui_kit::Entity<super::super::view::Workbench>) {
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.model.open_bound_query("SELECT 1;\nSELECT 2;".into(), Some("notes".into()), Some("笔记".into()), Some("main".into()), Some("sqlite".into()));
            view.settle(cx);
        });
        window.render_frame(cx);
        window.render_frame(cx);
    })
    .unwrap();
}

/// 运行固定在最右端，下拉给出其他范围；从未执行时编辑器占满，执行后结果区出现；“运行全部”真的跑完两条。
#[gpui_kit::test]
fn the_run_menu_runs_the_whole_script_and_opens_the_results(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = sqlite_notes_workbench(cx, false);
    open_two_statement_query(cx, window, &view);
    cx.update_window(window, |_, window, cx| {
        assert_eq!(layout(&view, cx), ResultLayout::Hidden);
        assert!(window.try_find("query-results").is_none() && window.try_find("query-results-collapsed").is_none(), "编辑器占满");
        let run = window.find("context-act-run");
        assert_eq!(run.label(), Some("运行当前语句"), "无障碍名称不含快捷键");
        let menu = window.find("context-act-run-menu").bounds();
        for id in ["context-bar-target", "query-act-format", "query-act-explain", "query-more", "transaction-mode"] {
            assert!(window.find(id).bounds().right() <= run.bounds().left(), "{id} 在运行左边");
        }
        assert!(menu.left() >= run.bounds().right() && inside_bounds(menu, window.find("context-bar").bounds()));
        window.click("context-act-run-menu", cx);
        window.render_frame(cx);
        assert!(window.find("context-act-run-current").visible());
        assert!(window.try_find("context-act-run-selection").is_none(), "没有选区时不列运行选中");
        window.click("context-act-run-script", cx);
    })
    .unwrap();
    assert!(pump_until(cx, window, &view, |view, cx| { let pane = view.query().read(cx); !pane.busy() && pane.cell(0, 0, cx) == "1" }), "没有跑出结果");
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(layout(&view, cx), ResultLayout::Normal);
        assert!(window.find("query-results").visible());
        assert!(window.try_find("query-act-statement-1").is_some(), "两条语句各有一页");
    })
    .unwrap();
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

/// 自动提交时只有一个事务控件：按钮写明状态，菜单里是切换动作；切换后提交与回滚直接可见。
#[gpui_kit::test]
fn the_commit_mode_control_names_the_state_and_offers_the_switch(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = sqlite_notes_workbench(cx, false);
    open_two_statement_query(cx, window, &view);
    cx.update_window(window, |_, window, cx| {
        assert_eq!(window.find("transaction-mode").label(), Some("自动提交"));
        assert!(window.try_find("status-transaction").is_none(), "状态栏不再说第二遍");
        window.click("transaction-mode", cx);
        window.render_frame(cx);
        window.click("tx-begin", cx);
    })
    .unwrap();
    assert!(
        pump_until(cx, window, &view, |view, _| {
            view.services.connections.transaction_snapshot("notes").is_some_and(|snapshot| snapshot.state == crate::transaction::TransactionState::Active)
        }),
        "事务没有开始"
    );
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("transaction-mode").is_none(), "事务中由事务条接管");
        for id in ["tx-commit", "tx-rollback"] {
            assert!(window.find(id).visible(), "{id} 直接可见，不在菜单里");
        }
        view.update(cx, |view, cx| view.perform("tx-rollback", cx));
    })
    .unwrap();
    assert!(pump_until(cx, window, &view, |view, _| {
        view.services.connections.transaction_snapshot("notes").is_some_and(|snapshot| snapshot.state == crate::transaction::TransactionState::Idle)
    }));
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

/// 手动定过的开合、比例与方向随会话写盘，重启后原样回来；没动过的标签与旧会话按默认。
#[gpui_kit::test]
fn a_hand_sized_results_area_survives_a_restart(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rillsql-shell-result-pane-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let services = services_at(&dir);
    let (window, view) = open_workbench(cx, Arc::clone(&services), false);
    let (untouched, sized) = cx
        .update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| view.perform("new-query", cx));
            window.render_frame(cx);
            let untouched = view.read(cx).model.active_tab.clone().unwrap();
            view.update(cx, |view, cx| view.perform("new-query", cx));
            window.render_frame(cx);
            let sized = view.read(cx).model.active_tab.clone().unwrap();
            view.update(cx, |view, cx| view.plant_query_result(vec!["id".into()], vec![vec!["1".into()]], cx));
            window.render_frame(cx);
            let pane = view.read(cx).query().clone();
            pane.update(cx, |pane, cx| {
                pane.command("toggle-split-axis", cx);
                pane.command("toggle-results", cx);
            });
            (untouched, sized)
        })
        .unwrap();
    cx.run_until_parked();
    let stored = |id: &str, state: &crate::state::AppState| state.session.tabs.iter().find(|tab| tab.id == id).expect("tab").result_pane;
    let state = cx.update(|cx| view.read(cx).model.snapshot());
    assert_eq!(stored(&untouched, &state), None, "没动过的标签不写");
    let expected = crate::state::ResultPaneState { open: Some(false), ratio: None, side_by_side: true };
    assert_eq!(stored(&sized, &state), Some(expected));

    // 经过真实的写出与读回，再交给一个新窗口。
    let parsed = crate::state::parse_stored(&crate::state::to_bytes(&state).unwrap()).unwrap();
    close_window(cx, window);
    let (window, view) = open_workbench(cx, services, false);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.model.restore_session(&parsed.session);
            view.settle(cx);
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).model.active_tab.as_deref(), Some(sized.as_str()));
        assert_eq!(layout(&view, cx), ResultLayout::Hidden, "重启后没有结果：收起的标签不留细栏");
        view.update(cx, |view, cx| view.plant_query_result(vec!["id".into()], vec![vec!["1".into()]], cx));
        window.render_frame(cx);
        assert_eq!(layout(&view, cx), ResultLayout::Collapsed, "用户收起过的保持收起");
        assert_eq!(view.read(cx).query().read(cx).split_axis(), crate::app::views::query::SplitAxis::Horizontal);
        view.update(cx, |view, cx| view.settle(cx));
        assert_eq!(stored(&sized, &view.read(cx).model.snapshot()), Some(expected), "没有再改动时原样写回");
    })
    .unwrap();
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 从侧栏打开查询（点击或回车历史里的一条）：键盘随即在编辑器里，输入落进草稿。
#[gpui_kit::test]
fn opening_a_query_from_the_sidebar_hands_the_keyboard_to_the_editor(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = sqlite_notes_workbench(cx, true);
    wait_for_shell_ready(cx, window, &view);
    cx.update(crate::app::bind_keys);
    cx.update(|cx| view.update(cx, |view, cx| view.perform("sidebar-section:history", cx)));
    open_two_statement_query(cx, window, &view);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.perform("run-current", cx));
        window.render_frame(cx);
    })
    .unwrap();
    assert!(pump_until(cx, window, &view, |view, _| view.model.history.runs.first().is_some_and(|entry| entry.status != "running")), "历史没有更新");
    for path in ["click", "enter"] {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let id = view.read(cx).model.history.runs[0].id.clone();
            let nav = view.read(cx).nav_focus.clone();
            window.focus(&nav, cx);
            if path == "click" {
                window.click(format!("sidebar-run-{id}"), cx);
            } else {
                view.update(cx, |view, _| {
                    view.model.shell.focus = FocusTarget::Sidebar;
                    view.model.shortcuts.list_cursor = Some(id);
                });
                window.press("enter", cx);
            }
            window.render_frame(cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(view.read(cx).query_editor_focused(window, cx), "{path}: 键盘在编辑器里");
        })
        .unwrap();
    }
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

/// 只在对象树里点选一行：不打开内容，键盘留在侧栏，下一帧也不被带走。
#[gpui_kit::test]
fn selecting_a_tree_row_keeps_the_keyboard_in_the_sidebar(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir, ids) = object_tree_workbench(cx, 1360., false);
    cx.update(crate::app::bind_keys);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.perform("new-query", cx));
        window.render_frame(cx);
        window.render_frame(cx);
        window.click(format!("nav-{}", ids.orders), cx);
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(view.read(cx).nav_focus.is_focused(window), "点选后键盘留在对象树");
        assert_eq!(view.read(cx).model.shell.focus, FocusTarget::Sidebar);
    })
    .unwrap();
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

/// 右键菜单开着时，方向键与 Esc 归菜单，键盘还在表格里也一样（回车见 `deleting_a_grid_row_never_removes_the_pinned_object`）。
#[gpui_kit::test]
fn an_open_context_menu_takes_the_keys_before_the_focused_grid(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir, row) = pinned_table_after_switching_sections(cx);
    cx.update_window(window, |_, window, cx| {
        let pane = view.read(cx).table_pane(cx).expect("pane");
        let grid = pane.read(cx).focus_handle();
        window.focus(&grid, cx);
        window.right_click(crate::app::views::grid::cell_element_id(&row, 2), cx);
        window.render_frame(cx);
        assert!(view.read(cx).model.menu.is_some());
        let before = view.read(cx).model.menu.as_ref().map(|menu| menu.index);
        window.press("down", cx);
        window.render_frame(cx);
        assert_ne!(view.read(cx).model.menu.as_ref().map(|menu| menu.index), before, "方向键移动菜单项");
        assert!(!pane.read(cx).editing());
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(view.read(cx).model.menu.is_none(), "Esc 先关菜单");
    })
    .unwrap();
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

pub(super) type Shell = gpui_kit::Entity<super::super::view::Workbench>;

/// 键盘可用的工作台，打开一条绑定到 SQLite 夹具的查询，键盘在编辑器里。
pub(super) fn keyboard_query(cx: &mut gpui_kit::TestAppContext, sql: &str) -> (gpui_kit::AnyWindowHandle, Shell, std::path::PathBuf) {
    let (window, view, dir) = sqlite_notes_workbench(cx, false);
    cx.update(crate::app::bind_keys);
    cx.update(|cx| crate::app::install_workbench_actions(cx, &view));
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.model.open_bound_query(sql.into(), Some("notes".into()), Some("笔记".into()), Some("main".into()), Some("sqlite".into()));
            view.settle(cx);
        });
    });
    frame(cx, window);
    frame(cx, window);
    assert!(editor_has_keyboard(cx, window, &view), "前提：键盘在编辑器里");
    (window, view, dir)
}

/// 像真实窗口那样：事件的后续效果先跑完，再画一帧，焦点变化也跑完。
pub(super) fn frame(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle) {
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
    cx.run_until_parked();
}

pub(super) fn press(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, key: &str) {
    cx.update_window(window, |_, window, cx| window.press(key, cx)).unwrap();
    frame(cx, window);
    frame(cx, window);
}

pub(super) fn click(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, id: &'static str) {
    cx.update_window(window, |_, window, cx| window.click(id, cx)).unwrap();
    frame(cx, window);
    frame(cx, window);
}

/// 只用 Tab 走到某个控件。
pub(super) fn tab_to(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, id: &'static str) {
    for _ in 0..120 {
        if has_keyboard(cx, window, id) {
            return;
        }
        cx.update_window(window, |_, window, cx| window.focus_next(cx)).unwrap();
        frame(cx, window);
    }
    panic!("Tab 走不到 {id}");
}

/// 从当前位置往回走几个停靠点。共享按钮自己持有焦点，测试看不到它们的焦点绑定，只能按相邻位置走到。
pub(super) fn step_back(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, steps: usize) {
    for _ in 0..steps {
        cx.update_window(window, |_, window, cx| window.focus_prev(cx)).unwrap();
        frame(cx, window);
    }
}

pub(super) fn has_keyboard(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, id: &'static str) -> bool {
    cx.update_window(window, |_, window, _| window.try_find(id).is_some_and(|element| element.focused() == Some(true))).unwrap()
}

pub(super) fn editor_has_keyboard(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell) -> bool {
    cx.update_window(window, |_, window, cx| view.read(cx).query_editor_focused(window, cx)).unwrap()
}

/// 键盘真的在编辑器里：焦点在，打的字也进了草稿。
pub(super) fn assert_typing_lands_in_the_editor(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell, what: &str) {
    assert!(editor_has_keyboard(cx, window, view), "{what}: 键盘回到编辑器");
    let before = cx.update(|cx| view.read(cx).query_editor_text(cx));
    cx.update_window(window, |_, window, cx| window.input(" ", cx)).unwrap();
    frame(cx, window);
    assert_ne!(cx.update(|cx| view.read(cx).query_editor_text(cx)), before, "{what}: 打字进入编辑器");
}

fn idle_with_results(view: &super::super::view::Workbench, cx: &gpui_kit::App) -> bool {
    let pane = view.query().read(cx);
    !pane.busy() && !pane.cell(0, 0, cx).is_empty() && pane.cell(0, 0, cx) != "未设置"
}

pub(super) const SLOW_SQL: &str = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < 36000) SELECT count(*) FROM c a, c b";

/// 从运行下拉选“当前”“全部”：鼠标与键盘选完，键盘都回到编辑器；原来在侧栏也一样，被拒绝执行也一样。
#[gpui_kit::test]
fn the_run_menu_hands_the_keyboard_back_to_the_editor(cx: &mut gpui_kit::TestAppContext) {
    for (sql, runs) in [("SELECT 1;\nSELECT 2;", true), ("-- 只有注释", false)] {
        for (item, steps) in [("context-act-run-current", 1), ("context-act-run-script", 2)] {
            for path in ["mouse", "keys", "keys-from-trigger", "mouse-from-sidebar"] {
                let what = format!("{sql:?} {item} {path}");
                let (window, view, dir) = keyboard_query(cx, sql);
                match path {
                    "keys-from-trigger" => {
                        tab_to(cx, window, "context-act-run-menu");
                        press(cx, window, "enter");
                    }
                    "mouse-from-sidebar" => {
                        cx.update_window(window, |_, window, cx| {
                            let nav = view.read(cx).nav_focus.clone();
                            window.focus(&nav, cx);
                        })
                        .unwrap();
                        frame(cx, window);
                        click(cx, window, "context-act-run-menu");
                    }
                    _ => click(cx, window, "context-act-run-menu"),
                }
                if path.starts_with("keys") {
                    for _ in 0..steps {
                        press(cx, window, "down");
                    }
                    press(cx, window, "enter");
                } else {
                    click(cx, window, item);
                }
                if runs {
                    assert!(pump_until(cx, window, &view, idle_with_results), "{what}: 没有跑出结果");
                }
                frame(cx, window);
                cx.update_window(window, |_, window, _| assert!(window.try_find(item).is_none(), "{what}: 菜单已关")).unwrap();
                assert_typing_lands_in_the_editor(cx, window, &view, &what);
                close_window(cx, window);
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}

/// 从下拉执行遇到变量或风险确认：键盘落到输入框或确认框；确认、取消之后回到编辑器。
#[gpui_kit::test]
fn a_run_that_needs_an_answer_takes_the_keyboard_and_gives_it_back(cx: &mut gpui_kit::TestAppContext) {
    for (sql, target, answers) in [
        ("SELECT :answer AS answer", "query-var-answer", ["enter", "escape"]),
        ("DELETE FROM item", "query-risks", ["confirm", "escape"]),
    ] {
        for answer in answers {
            for keys in [false, true] {
                let what = format!("{sql} {answer} keys={keys}");
                let (window, view, dir) = keyboard_query(cx, sql);
                click(cx, window, "context-act-run-menu");
                if keys {
                    press(cx, window, "down");
                    press(cx, window, "enter");
                } else {
                    click(cx, window, "context-act-run-current");
                }
                cx.update_window(window, |_, window, cx| {
                    assert!(window.focused(cx).is_some(), "{what}: 有明确的焦点");
                    assert!(!view.read(cx).query_editor_focused(window, cx), "{what}: 键盘不留在编辑器");
                })
                .unwrap();
                if target == "query-var-answer" {
                    cx.update_window(window, |_, window, cx| window.input("7", cx)).unwrap();
                    frame(cx, window);
                    cx.update_window(window, |_, window, _| assert_eq!(window.find("query-var-answer").value(), Some("7"), "{what}: 直接输入变量值")).unwrap();
                } else {
                    cx.update(|cx| assert!(view.read(cx).query().read(cx).awaiting_risk_confirmation(), "{what}"));
                }
                match answer {
                    "confirm" => {
                        // 确认框里依次是取消、确认。
                        for _ in 0..2 {
                            cx.update_window(window, |_, window, cx| window.focus_next(cx)).unwrap();
                            frame(cx, window);
                        }
                        press(cx, window, "enter");
                        cx.update(|cx| assert!(!view.read(cx).query().read(cx).awaiting_risk_confirmation(), "{what}: 已确认"));
                        assert!(pump_until(cx, window, &view, |view, cx| view.query_executed(cx)), "{what}: 确认后真的执行");
                    }
                    key => press(cx, window, key),
                }
                assert!(pump_until(cx, window, &view, |view, cx| !view.query().read(cx).busy()), "{what}");
                frame(cx, window);
                cx.update_window(window, |_, window, cx| {
                    assert!(window.try_find("query-var-answer").is_none(), "{what}: 变量输入已收起");
                    assert!(!view.read(cx).query().read(cx).awaiting_risk_confirmation(), "{what}: 确认框已关");
                })
                .unwrap();
                assert_typing_lands_in_the_editor(cx, window, &view, &what);
                close_window(cx, window);
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}

/// 运行与停止在同一位置互换：用键盘按下的那个按钮消失后，键盘回到编辑器。
#[gpui_kit::test]
fn swapping_run_and_stop_keeps_the_keyboard(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = keyboard_query(cx, SLOW_SQL);
    tab_to(cx, window, "context-act-run-menu");
    step_back(cx, window, 1);
    press(cx, window, "enter");
    cx.update_window(window, |_, window, _| assert!(window.try_find("context-act-stop").is_some(), "前提：执行中")).unwrap();
    assert!(editor_has_keyboard(cx, window, &view), "运行按钮换成停止后键盘在编辑器里");
    // 停止是编辑器前面的那个停靠点。
    step_back(cx, window, 1);
    assert!(!editor_has_keyboard(cx, window, &view), "前提：键盘在停止按钮上");
    press(cx, window, "enter");
    cx.update(|cx| {
        use crate::app::views::query::ResultTiming;
        let timing = view.read(cx).query().read(cx).result_timing();
        assert!(matches!(timing, ResultTiming::Cancelling | ResultTiming::Cancelled), "前提：回车按下的是停止：{timing:?}");
    });
    assert!(pump_until(cx, window, &view, |view, cx| !view.query().read(cx).busy()), "没有停下来");
    frame(cx, window);
    assert_typing_lands_in_the_editor(cx, window, &view, "键盘停止");
    // 鼠标点停止不影响编辑器里的键盘。
    cx.update(|cx| view.update(cx, |view, cx| view.perform("execute-query", cx)));
    frame(cx, window);
    click(cx, window, "context-act-stop");
    assert!(pump_until(cx, window, &view, |view, cx| !view.query().read(cx).busy()), "没有停下来");
    assert_typing_lands_in_the_editor(cx, window, &view, "鼠标停止");
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

/// 全屏看结果时编辑器不在界面上：全屏、从下拉执行、退出全屏，键盘始终在看得见的地方。
#[gpui_kit::test]
fn a_maximized_result_keeps_the_keyboard_on_screen(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = keyboard_query(cx, "SELECT 1");
    cx.update(|cx| view.update(cx, |view, cx| view.plant_query_result(vec!["id".into()], vec![vec!["1".into()]], cx)));
    frame(cx, window);
    let results = cx.update(|cx| view.read(cx).query().read(cx).results_focus_handle());
    let inside = |cx: &mut gpui_kit::TestAppContext| cx.update_window(window, |_, window, cx| results.contains_focused(window, cx)).unwrap();
    click(cx, window, "query-act-result-maximize");
    cx.update(|cx| assert_eq!(layout(&view, cx), ResultLayout::Maximized));
    assert!(inside(cx), "全屏后键盘在结果区");
    click(cx, window, "context-act-run-menu");
    click(cx, window, "context-act-run-current");
    assert!(pump_until(cx, window, &view, |view, cx| view.query_executed(cx) && idle_with_results(view, cx)), "没有跑出结果");
    frame(cx, window);
    cx.update(|cx| assert_eq!(layout(&view, cx), ResultLayout::Maximized));
    assert!(inside(cx), "从下拉执行后键盘仍在结果区");
    press(cx, window, "escape");
    cx.update(|cx| assert_eq!(layout(&view, cx), ResultLayout::Normal));
    assert!(inside(cx) || editor_has_keyboard(cx, window, &view), "退出全屏后键盘仍有落点");
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

/// 事务控件从自己的按钮上用键盘操作：开始后按钮让位给事务条，回滚后事务条消失，键盘都回到编辑器。
#[gpui_kit::test]
fn the_transaction_controls_do_not_drop_the_keyboard(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = keyboard_query(cx, "SELECT 1");
    let state = |wanted: crate::transaction::TransactionState| {
        move |view: &super::super::view::Workbench, _: &gpui_kit::App| view.services.connections.transaction_snapshot("notes").is_some_and(|snapshot| snapshot.state == wanted)
    };
    tab_to(cx, window, "transaction-mode");
    press(cx, window, "enter");
    press(cx, window, "down");
    press(cx, window, "enter");
    assert!(pump_until(cx, window, &view, state(crate::transaction::TransactionState::Active)), "事务没有开始");
    frame(cx, window);
    frame(cx, window);
    assert_typing_lands_in_the_editor(cx, window, &view, "开始事务");
    // 编辑器前面依次是提交、回滚。
    step_back(cx, window, 2);
    press(cx, window, "enter");
    assert!(pump_until(cx, window, &view, state(crate::transaction::TransactionState::Idle)), "事务没有回滚");
    frame(cx, window);
    frame(cx, window);
    assert_typing_lands_in_the_editor(cx, window, &view, "回滚事务");
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

/// “更多”与“更多结果操作”：选完之后键盘回到打开菜单之前的地方；那里已经不在界面上时也有落点。
#[gpui_kit::test]
fn the_more_menus_leave_the_keyboard_somewhere_visible(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = keyboard_query(cx, "SELECT 1");
    cx.update(|cx| view.update(cx, |view, cx| view.plant_query_result(vec!["id".into()], vec![vec!["1".into()]], cx)));
    frame(cx, window);
    for (trigger, item) in [("query-more", "query-side-toggle"), ("query-results-more", "query-act-split-axis")] {
        click(cx, window, trigger);
        click(cx, window, item);
        assert_typing_lands_in_the_editor(cx, window, &view, &format!("鼠标 {item}"));
        tab_to(cx, window, trigger);
        // 查找、列、详情排在菜单最前面；左右分栏时标题条变窄，筛选与导出也收进来。
        let packed = cx.update_window(window, |_, window, _| window.try_find("grid-filter-add").is_none()).unwrap();
        press(cx, window, "enter");
        let steps = match trigger {
            "query-results-more" if packed => 7,
            "query-results-more" => 5,
            _ => 1,
        };
        for _ in 0..steps {
            press(cx, window, "down");
        }
        press(cx, window, "enter");
        assert!(has_keyboard(cx, window, trigger) || editor_has_keyboard(cx, window, &view), "键盘 {item}: 焦点仍在可见的控件上");
    }
    // 用键盘按全屏，再从菜单改分栏（同时退出全屏）：原来的按钮重建，键盘落进结果表格。
    let grid = cx.update(|cx| view.read(cx).query().read(cx).grid_focus_handle(cx));
    tab_to(cx, window, "query-results-more");
    step_back(cx, window, 2);
    press(cx, window, "enter");
    cx.update_window(window, |_, window, cx| {
        assert_eq!(layout(&view, cx), ResultLayout::Maximized);
        assert!(grid.contains_focused(window, cx), "全屏后键盘在结果表格里");
    })
    .unwrap();
    tab_to(cx, window, "query-results-more");
    press(cx, window, "enter");
    for _ in 0..5 {
        press(cx, window, "down");
    }
    press(cx, window, "enter");
    cx.update_window(window, |_, window, cx| {
        assert_eq!(layout(&view, cx), ResultLayout::Normal, "改分栏同时退出全屏");
        assert!(grid.contains_focused(window, cx), "退出全屏后键盘在结果表格里");
    })
    .unwrap();
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

/// 收起结果区：键盘在结果区任何控件里都交回编辑器；在侧栏或编辑器时原地不动。
#[gpui_kit::test]
fn collapsing_the_results_returns_the_keyboard_from_any_control_inside(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = keyboard_query(cx, "SELECT :answer AS answer");
    cx.update(|cx| view.update(cx, |view, cx| view.plant_query_result(vec!["id".into()], vec![vec!["1".into()]], cx)));
    frame(cx, window);
    // “更多结果操作”、收起、全屏、消息页签、结果页签。
    for steps in 0..5 {
        tab_to(cx, window, "query-results-more");
        step_back(cx, window, steps);
        assert!(!editor_has_keyboard(cx, window, &view), "前提：键盘在结果头的第 {steps} 个停靠点上");
        press(cx, window, "secondary-j");
        cx.update(|cx| assert_eq!(layout(&view, cx), ResultLayout::Collapsed, "{steps}"));
        assert_typing_lands_in_the_editor(cx, window, &view, &format!("结果头第 {steps} 个停靠点上按 Mod+J"));
        press(cx, window, "secondary-j");
    }
    tab_to(cx, window, "query-results-more");
    step_back(cx, window, 1);
    press(cx, window, "enter");
    cx.update(|cx| assert_eq!(layout(&view, cx), ResultLayout::Collapsed));
    assert_typing_lands_in_the_editor(cx, window, &view, "在收起按钮上回车");
    press(cx, window, "secondary-j");
    // 变量输入框。
    cx.update(|cx| view.update(cx, |view, cx| view.perform("execute-query", cx)));
    frame(cx, window);
    click(cx, window, "query-var-answer");
    assert!(!editor_has_keyboard(cx, window, &view), "前提：键盘在变量输入框里");
    press(cx, window, "secondary-j");
    cx.update(|cx| assert_eq!(layout(&view, cx), ResultLayout::Collapsed));
    assert_typing_lands_in_the_editor(cx, window, &view, "变量输入框里按 Mod+J");
    press(cx, window, "secondary-j");
    // 键盘在侧栏：收起不抢走。
    let nav = cx.update(|cx| view.read(cx).nav_focus.clone());
    cx.update_window(window, |_, window, cx| window.focus(&nav, cx)).unwrap();
    frame(cx, window);
    press(cx, window, "secondary-j");
    cx.update(|cx| assert_eq!(layout(&view, cx), ResultLayout::Collapsed));
    cx.update_window(window, |_, window, _| assert!(nav.is_focused(window), "收起不抢侧栏的键盘")).unwrap();
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

/// 从细栏展开结果区：键盘落进内容，表格里有看得见的当前格；在编辑器里按 Mod+J 或程序自动展开时留在编辑器。
#[gpui_kit::test]
fn opening_the_results_by_hand_lands_on_the_content(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = keyboard_query(cx, "SELECT 1");
    cx.update(|cx| view.update(cx, |view, cx| view.plant_query_result(vec!["id".into()], vec![vec!["1".into()], vec!["2".into()]], cx)));
    frame(cx, window);
    let grid = cx.update(|cx| view.read(cx).query().read(cx).grid_focus_handle(cx));
    for path in ["mod-j", "bar-click", "bar-enter"] {
        press(cx, window, "secondary-j");
        cx.update(|cx| assert_eq!(layout(&view, cx), ResultLayout::Collapsed, "{path}"));
        assert!(editor_has_keyboard(cx, window, &view), "{path}: 收起后在编辑器");
        match path {
            "mod-j" => press(cx, window, "secondary-j"),
            "bar-click" => click(cx, window, "query-results-collapsed"),
            _ => {
                tab_to(cx, window, "query-results-collapsed");
                press(cx, window, "enter");
            }
        }
        cx.update_window(window, |_, window, cx| {
            assert_eq!(layout(&view, cx), ResultLayout::Normal, "{path}");
            if path != "mod-j" {
                assert!(grid.contains_focused(window, cx), "{path}: 键盘在结果表格里");
                assert_eq!(view.read(cx).query().read(cx).grid_focus_cell(cx), Some((0, 0)), "{path}: 有看得见的当前格");
            }
        })
        .unwrap();
        if path == "mod-j" {
            assert_typing_lands_in_the_editor(cx, window, &view, "Mod+J 展开");
        }
    }
    // 收起后再执行：结果区自动展开，键盘不离开编辑器。
    press(cx, window, "secondary-j");
    cx.update(|cx| view.update(cx, |view, cx| view.perform("execute-query", cx)));
    assert!(pump_until(cx, window, &view, idle_with_results), "没有跑出结果");
    cx.update(|cx| assert_eq!(layout(&view, cx), ResultLayout::Normal));
    assert_typing_lands_in_the_editor(cx, window, &view, "自动展开");
    // 键盘停在细栏上时执行：细栏消失，键盘跟进结果区而不是丢掉。
    press(cx, window, "secondary-j");
    tab_to(cx, window, "query-results-collapsed");
    press(cx, window, "secondary-enter");
    assert!(pump_until(cx, window, &view, idle_with_results), "没有跑出结果");
    frame(cx, window);
    cx.update_window(window, |_, window, cx| {
        let results = view.read(cx).query().read(cx).results_focus_handle();
        assert!(results.contains_focused(window, cx), "细栏消失后键盘进了结果区");
    })
    .unwrap();
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}
