//! 查询工作区的外壳级测试：运行按钮与下拉、事务控件、结果区开合与保存、从侧栏打开后的键盘归属。

use super::*;
use crate::app::views::query::ResultLayout;
use crate::app::FocusTarget;

fn layout(view: &gpui_kit::Entity<super::super::view::Workbench>, cx: &gpui_kit::App) -> ResultLayout {
    view.read(cx).query.read(cx).result_layout()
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
    assert!(pump_until(cx, window, &view, |view, cx| { let pane = view.query.read(cx); !pane.busy() && pane.cell(0, 0, cx) == "1" }), "没有跑出结果");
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
            let pane = view.read(cx).query.clone();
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
        assert_eq!(view.read(cx).query.read(cx).split_axis(), crate::app::views::query::SplitAxis::Horizontal);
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
