//! 表数据页的键盘不变量，与查询页同一条：没有弹层时，焦点一定在本帧画出来的控件上，并且按键有作用。
//! 起始焦点 × 动作逐格验证；每一格用一个新应用，原因见 `query_focus`。

use super::query_workspace::{click, frame, press, Shell};
use super::*;
use crate::app::views::grid::GridPane;
type Pane = gpui_kit::Entity<GridPane>;

const ACTIONS: [&str; 12] = [
    "收起详情", "展开详情", "展开筛选条", "收起筛选条", "清除筛选", "展开查找栏", "收起查找栏", "放弃修改", "打开预览", "取消预览", "筛到没有行", "切走再切回",
];

/// `wide` 有十列（够出现字段搜索）、三行，已打开并读完。
fn wide_table(cx: &mut gpui_kit::TestAppContext, width: f32) -> (gpui_kit::AnyWindowHandle, Shell, Pane, std::path::PathBuf) {
    let (window, view, dir) = sqlite_notes_workbench_sized(cx, false, width, 800.);
    exec_outside(
        &dir.join("items.sqlite"),
        "CREATE TABLE wide (id INTEGER PRIMARY KEY, name TEXT, born DATE, active BOOLEAN, a TEXT, b TEXT, c TEXT, d TEXT, e TEXT, note TEXT);
         INSERT INTO wide (id, name, born, active, note) VALUES (1, 'ann', '2026-01-02', 1, 'x'), (2, 'ben', NULL, 0, ''), (3, 'cat', '2026-03-04', 1, NULL)",
    );
    cx.update(crate::app::bind_keys);
    cx.update(|cx| crate::app::install_workbench_actions(cx, &view));
    cx.update(|cx| view.update(cx, |view, cx| view.perform("open-table:notes|笔记|main||wide|sqlite|dev", cx)));
    frame(cx, window);
    assert!(pump_until(cx, window, &view, |view, cx| view.table_pane(cx).is_some_and(|pane| !pane.read(cx).fetching() && pane.read(cx).loaded_len() == 3)), "读取没有落地");
    frame(cx, window);
    frame(cx, window);
    let pane = cx.update(|cx| view.read(cx).table_pane(cx)).unwrap();
    (window, view, pane, dir)
}

fn command(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell, pane: &Pane, id: &str) {
    cx.update(|cx| pane.update(cx, |pane, cx| {
        let _ = pane.command(id, cx);
    }));
    assert!(pump_until(cx, window, view, |_, cx| !pane.read(cx).fetching()));
    frame(cx, window);
    frame(cx, window);
}

fn on_screen(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell) -> bool {
    cx.update_window(window, |_, window, cx| view.read(cx).keyboard_on_screen(window)).unwrap()
}

fn shown(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, id: &'static str) -> bool {
    cx.update_window(window, |_, window, _| window.try_find(id).is_some()).unwrap()
}

fn previewing(cx: &mut gpui_kit::TestAppContext, pane: &Pane) -> bool {
    cx.update(|cx| pane.read(cx).preview_open())
}

fn in_grid(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, pane: &Pane) -> bool {
    cx.update_window(window, |_, window, cx| pane.read(cx).focus_handle().is_focused(window)).unwrap()
}

/// 焦点画在界面上，并且按键有看得见的作用。
fn assert_keyboard_works(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell, pane: &Pane, what: &str) {
    assert!(on_screen(cx, window, view), "{what}: 键盘所在的控件没有画出来");
    let cell = |cx: &mut gpui_kit::TestAppContext| cx.update(|cx| pane.read(cx).focus_cell());
    if in_grid(cx, window, pane) && cx.update(|cx| pane.read(cx).loaded_len() > 0) {
        let before = cell(cx);
        press(cx, window, "down");
        if cell(cx) == before {
            press(cx, window, "up");
        }
        assert_ne!(cell(cx), before, "{what}: 方向键移动当前格");
        return;
    }
    let focused = |cx: &mut gpui_kit::TestAppContext| cx.update_window(window, |_, window, cx| window.focused(cx).map(|focus| focus.downgrade())).unwrap();
    let before = focused(cx);
    press(cx, window, "tab");
    assert!(focused(cx) != before && on_screen(cx, window, view), "{what}: Tab 走到下一个控件");
}

/// 共享按钮自己持有焦点，测试看不到它的焦点绑定：从表格起按停靠点数走到。
/// `the_named_stops_are_the_named_buttons` 按下回车核对那一站确实是这个按钮。
const DISCARD_STOP: usize = 9;
/// 宽窗口里工具与目标同一行，排在表格前面：从表格往回走。
const RECORD_TOGGLE_BACK: usize = 3;
fn step_to(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, stop: usize) {
    for _ in 0..stop {
        cx.update_window(window, |_, window, cx| window.focus_next(cx)).unwrap();
        frame(cx, window);
    }
}

fn start(cx: &mut gpui_kit::TestAppContext, from: &str) -> (gpui_kit::AnyWindowHandle, Shell, Pane, std::path::PathBuf) {
    let (window, view, pane, dir) = wide_table(cx, 1360.);
    cx.update(|cx| pane.update(cx, |pane, cx| {
        pane.choose_cell(1, 1);
        assert!(pane.stage_cell(1, 4, "改过"));
        pane.request_focus();
        cx.notify();
    }));
    frame(cx, window);
    frame(cx, window);
    match from {
        "查找框" => command(cx, window, &view, &pane, "grid-find-toggle"),
        "筛选值" => {
            cx.update(|cx| pane.update(cx, |pane, cx| {
                pane.with_session(|grid| grid.set_filter("name", "ne", "zed"));
                pane.apply_filters(cx).unwrap();
            }));
            assert!(pump_until(cx, window, &view, |_, cx| !pane.read(cx).fetching()));
            frame(cx, window);
            click(cx, window, "grid-filter-value-0");
        }
        "详情搜索" => click(cx, window, "grid-record-search"),
        "详情编辑" => {
            cx.update(|cx| pane.update(cx, |pane, cx| pane.record_field_press(1, cx)));
            frame(cx, window);
            frame(cx, window);
            assert!(shown(cx, window, "grid-record-input"), "前提：字段正在就地编辑");
        }
        "改动栏" => step_to(cx, window, DISCARD_STOP),
        "预览" => command(cx, window, &view, &pane, "grid-preview"),
        "工具栏" => super::query_workspace::step_back(cx, window, RECORD_TOGGLE_BACK),
        "表格" => assert!(in_grid(cx, window, &pane), "前提：键盘在表格里"),
        other => panic!("没有这个起点：{other}"),
    }
    assert!(on_screen(cx, window, &view), "前提：{from}画在界面上");
    (window, view, pane, dir)
}

/// 从网格进入面板再返回，覆盖主键盘路径。
#[gpui_kit::test]
fn keyboard_survives_every_panel_from_the_grid(cx: &mut gpui_kit::TestAppContext) {
    every_action_keeps_the_keyboard(cx, "表格");
}

fn every_action_keeps_the_keyboard(cx: &mut gpui_kit::TestAppContext, from: &str) {
    for action in ACTIONS {
        let what = format!("{from} × {action}");
        let cx = &mut cx.new_app();
        let (window, view, pane, dir) = start(cx, from);
        match action {
            "收起详情" => {
                command(cx, window, &view, &pane, "grid-record-close");
                assert!(!shown(cx, window, "grid-record"), "{what}");
            }
            "展开详情" => {
                command(cx, window, &view, &pane, "grid-record-close");
                command(cx, window, &view, &pane, "grid-record-toggle");
                assert!(shown(cx, window, "grid-record"), "{what}");
            }
            "展开筛选条" | "收起筛选条" => {
                let open = cx.update(|cx| pane.read(cx).filters_shown());
                if open != (action == "收起筛选条") {
                    command(cx, window, &view, &pane, "grid-filter-toggle");
                }
                command(cx, window, &view, &pane, "grid-filter-toggle");
                // 新开的筛选条带着字段选择器：它自己管键盘，Esc 收起后回到页面上。
                press(cx, window, "escape");
                let open = cx.update(|cx| pane.read(cx).filters_shown());
                assert_eq!(open, action == "展开筛选条", "{what}");
            }
            "清除筛选" => command(cx, window, &view, &pane, "grid-filter-clear"),
            "展开查找栏" | "收起查找栏" => {
                let open = shown(cx, window, "grid-find-bar");
                if open != (action == "收起查找栏") {
                    command(cx, window, &view, &pane, "grid-find-toggle");
                }
                command(cx, window, &view, &pane, "grid-find-toggle");
                assert_eq!(shown(cx, window, "grid-find-bar"), action == "展开查找栏", "{what}");
            }
            "放弃修改" => {
                command(cx, window, &view, &pane, "grid-discard");
                assert!(!shown(cx, window, "grid-staged-summary"), "{what}");
            }
            "打开预览" => {
                command(cx, window, &view, &pane, "grid-preview");
                assert!(previewing(cx, &pane), "{what}");
            }
            "取消预览" => {
                command(cx, window, &view, &pane, "grid-preview");
                press(cx, window, "escape");
                assert!(!previewing(cx, &pane), "{what}");
                assert!(in_grid(cx, window, &pane), "{what}: 关掉预览回到表格");
            }
            "筛到没有行" => {
                cx.update(|cx| pane.update(cx, |pane, cx| {
                    pane.with_session(|grid| grid.set_filter("name", "eq", "nobody"));
                    pane.apply_filters(cx).unwrap();
                }));
                assert!(pump_until(cx, window, &view, |_, cx| !pane.read(cx).fetching() && pane.read(cx).loaded_len() == 0), "{what}");
                frame(cx, window);
                frame(cx, window);
            }
            _ => {
                let home = cx.update(|cx| view.read(cx).model.active_tab.clone());
                cx.update(|cx| view.update(cx, |view, cx| view.perform("open-table:notes|笔记|main||item|sqlite|dev", cx)));
                assert!(pump_until(cx, window, &view, |view, cx| view.active_table_pane(cx).is_some_and(|pane| !pane.read(cx).fetching())), "{what}");
                frame(cx, window);
                frame(cx, window);
                assert!(on_screen(cx, window, &view), "{what}: 另一张表上");
                cx.update(|cx| view.update(cx, |view, cx| {
                    view.model.active_tab = home;
                    cx.notify();
                }));
                frame(cx, window);
                frame(cx, window);
                frame(cx, window);
            }
        }
        if previewing(cx, &pane) {
            assert!(on_screen(cx, window, &view), "{what}: 预览打开时键盘在预览里");
            press(cx, window, "escape");
        }
        assert_keyboard_works(cx, window, &view, &pane, &what);
        close_window(cx, window);
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// 变更预览打开时，与目标同一行的表格工具也挡在遮罩后面：点不到，关掉预览才恢复。
#[gpui_kit::test]
fn table_tools_in_the_target_row_are_blocked_while_the_preview_is_open(cx: &mut gpui_kit::TestAppContext) {
    let (window, _view, pane, dir) = start(cx, "预览");
    assert!(previewing(cx, &pane), "前提：预览打开");
    let rows = |cx: &mut gpui_kit::TestAppContext| cx.update(|cx| pane.read(cx).loaded_len());
    let before = rows(cx);
    for id in ["grid-insert", "grid-filter-add", "grid-record-toggle"] {
        let at = cx.update_window(window, |_, window, _| window.find(id).bounds().center()).unwrap();
        let mut visual = gpui_kit::VisualTestContext::from_window(window, cx);
        visual.simulate_click(at, gpui_kit::Modifiers::default());
        frame(cx, window);
    }
    assert_eq!(rows(cx), before, "没有插入行");
    assert!(previewing(cx, &pane) && shown(cx, window, "grid-record"), "预览与详情都没变");
    cx.update(|cx| pane.update(cx, |pane, cx| pane.cancel_preview(cx)));
    frame(cx, window);
    frame(cx, window);
    assert!(!previewing(cx, &pane), "预览已关闭");
    click(cx, window, "grid-insert");
    assert_eq!(rows(cx), before + 1, "关掉预览后可以插入");
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}
