//! 查询页的键盘不变量：空闲且没有弹层时，焦点一定在本帧画出来的控件上。
//!
//! 起始焦点 × 动作逐格验证：动作结束后焦点画在界面上，并且按键真的有作用。
//! 每一格用一个新应用：同一个应用里再开窗口会重装输入框的内建按键，盖住工作台的组合键。

use super::query_workspace::{assert_typing_lands_in_the_editor, click, frame, keyboard_query, layout, press, tab_to, Shell};
use super::*;
use crate::app::views::query::ResultLayout;
use crate::query::desk::StatementView;

const FAILS: &str = "SELECT * FROM missing_table";
const NO_ROWS: &str = "UPDATE item SET label = 'x' WHERE id = 1";
const ROWS: &str = "SELECT id, label FROM item ORDER BY id";

fn sheet(sql: &str, status: &str, columns: &[&str], rows: &[&[&str]], message: &str) -> StatementView {
    StatementView {
        sql: sql.to_owned(),
        sent_sql: None,
        rewrite: None,
        rewrite_anchor: None,
        status: status.to_owned(),
        message: message.to_owned(),
        columns: columns.iter().map(|name| (*name).to_owned()).collect(),
        rows: rows.iter().map(|row| row.iter().map(|value| Some((*value).to_owned())).collect()).collect(),
        truncated: false,
        affected: columns.is_empty().then_some(1),
        elapsed_ms: Some(5),
        error_at: None,
        error_code: None,
        error: None,
        range: None,
        error_mark: None,
        result_set: None,
    }
}

fn plan_sheet() -> StatementView {
    sheet("EXPLAIN QUERY PLAN SELECT * FROM item", "ok", &["id", "parent", "notused", "detail"], &[&["2", "0", "0", "SCAN a"], &["3", "0", "0", "SCAN b"], &["4", "0", "0", "SCAN c"]], "")
}

fn failed_sheet() -> StatementView {
    sheet(FAILS, "error", &[], &[], "no such table: missing_table")
}

fn update_sheet() -> StatementView {
    sheet(NO_ROWS, "ok", &[], &[], "")
}

fn plant(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell, results: Vec<StatementView>) {
    cx.update(|cx| view.update(cx, |view, cx| view.query().update(cx, |pane, cx| {
        pane.plant_run(results, cx);
        cx.notify();
    })));
    frame(cx, window);
    frame(cx, window);
}

fn perform(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell, command: &str) {
    cx.update(|cx| view.update(cx, |view, cx| view.perform(command, cx)));
    frame(cx, window);
    frame(cx, window);
}

fn spot(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell) -> &'static str {
    cx.update_window(window, |_, window, cx| view.read(cx).query().read(cx).keyboard_spot(window, cx)).unwrap()
}

fn on_screen(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell) -> bool {
    cx.update_window(window, |_, window, cx| view.read(cx).keyboard_on_screen(window)).unwrap()
}

/// 焦点画在界面上，并且按键有看得见的作用；返回键盘所在的位置。
fn assert_keyboard_works(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell, what: &str) -> &'static str {
    let at = spot(cx, window, view);
    assert!(on_screen(cx, window, view), "{what}: 键盘所在的控件没有画出来（{at}）");
    match at {
        "编辑器" => assert_typing_lands_in_the_editor(cx, window, view, what),
        "表格" => {
            let cell = |cx: &mut gpui_kit::TestAppContext| cx.update(|cx| view.read(cx).query().read(cx).grid_focus_cell(cx));
            let before = cell(cx);
            press(cx, window, "down");
            if cell(cx) == before {
                press(cx, window, "up");
            }
            assert_ne!(cell(cx), before, "{what}: 方向键移动当前格");
        }
        "计划" => {
            let node = |cx: &mut gpui_kit::TestAppContext| cx.update(|cx| view.read(cx).query().read(cx).plan_cursor());
            let before = node(cx);
            press(cx, window, "down");
            if node(cx) == before {
                press(cx, window, "up");
            }
            assert_ne!(node(cx), before, "{what}: 方向键移动计划节点");
        }
        "变量" => {
            let value = |cx: &mut gpui_kit::TestAppContext| cx.update_window(window, |_, window, _| window.find("query-var-answer").value().map(str::to_owned)).unwrap();
            let before = value(cx);
            cx.update_window(window, |_, window, cx| window.input("7", cx)).unwrap();
            frame(cx, window);
            assert_ne!(value(cx), before, "{what}: 打字进入变量输入框");
        }
        _ => {
            // 诊断、按钮与页签：Tab 走到下一个画出来的控件；诊断里再按 Esc 回到编辑器。
            let focused = |cx: &mut gpui_kit::TestAppContext| cx.update_window(window, |_, window, cx| window.focused(cx).map(|focus| focus.downgrade())).unwrap();
            let before = focused(cx);
            press(cx, window, "tab");
            assert!(focused(cx) != before && on_screen(cx, window, view), "{what}: Tab 走到下一个控件（{at}）");
            if at == "诊断" {
                press(cx, window, "escape");
                assert_typing_lands_in_the_editor(cx, window, view, &format!("{what}，再按 Esc"));
            }
        }
    }
    at
}

/// 从细栏点开后，计划、诊断、消息各有落点，没有可操作的内容时编辑器不动；收起后都回到编辑器。
#[gpui_kit::test]
fn each_kind_of_result_takes_and_returns_the_keyboard(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = keyboard_query(cx, ROWS);
    for (what, planted, messages, lands) in [
        ("计划", plan_sheet(), false, "计划"),
        ("诊断", failed_sheet(), false, "诊断"),
        ("消息", failed_sheet(), true, "诊断"),
        ("没有返回行", update_sheet(), false, "编辑器"),
        ("空表", sheet(ROWS, "ok", &["id", "label"], &[], ""), false, "编辑器"),
    ] {
        plant(cx, window, &view, vec![planted]);
        if messages {
            perform(cx, window, &view, "query-view:messages");
        }
        perform(cx, window, &view, "result-close");
        assert_eq!(spot(cx, window, &view), "编辑器", "{what}: 前提：收起时键盘在编辑器");
        click(cx, window, "query-results-collapsed");
        assert_eq!(assert_keyboard_works(cx, window, &view, what), lands, "{what}");
        press(cx, window, "secondary-j");
        assert_typing_lands_in_the_editor(cx, window, &view, &format!("{what}，收起之后"));
        press(cx, window, "secondary-j");
    }
    // 细栏上按回车、内容里又没有可操作的东西：落在收起按钮上，再按一次就收回去。
    plant(cx, window, &view, vec![update_sheet()]);
    press(cx, window, "secondary-j");
    tab_to(cx, window, "query-results-collapsed");
    press(cx, window, "enter");
    assert_eq!(spot(cx, window, &view), "收起按钮");
    assert!(on_screen(cx, window, &view));
    press(cx, window, "enter");
    assert_eq!(cx.update(|cx| layout(&view, cx)), ResultLayout::Collapsed);
    assert_typing_lands_in_the_editor(cx, window, &view, "收起按钮上按回车");
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}
