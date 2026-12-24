//! 查询页的键盘不变量：空闲且没有弹层时，焦点一定在本帧画出来的控件上。
//!
//! 起始焦点 × 动作逐格验证：动作结束后焦点画在界面上，并且按键真的有作用。
//! 每一格用一个新应用：同一个应用里再开窗口会重装输入框的内建按键，盖住工作台的组合键。

use super::query_workspace::{assert_typing_lands_in_the_editor, click, editor_has_keyboard, frame, keyboard_query, layout, press, step_back, tab_to, Shell, SLOW_SQL};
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

fn rows_sheet() -> StatementView {
    sheet(ROWS, "ok", &["id", "label"], &[&["1", "first"], &["2", "second"], &["3", "third"]], "")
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

const STARTS: [&str; 7] = ["编辑器", "表格", "计划", "诊断", "变量", "结果头菜单", "结果头页签"];

/// 打开一条查询并把键盘放到起始位置；“变量”用带占位的同一条语句。
fn start(cx: &mut gpui_kit::TestAppContext, from: &str, sql: &str) -> (gpui_kit::AnyWindowHandle, Shell, std::path::PathBuf) {
    let sql = if from == "变量" { with_variable(sql) } else { sql.to_owned() };
    let (window, view, dir) = keyboard_query(cx, &sql);
    exec_outside(&dir.join("items.sqlite"), "INSERT INTO item (id, label) VALUES (1, 'first'), (2, 'second'), (3, 'third')");
    let first = match from {
        "计划" => plan_sheet(),
        "诊断" => failed_sheet(),
        _ => rows_sheet(),
    };
    plant(cx, window, &view, vec![first, update_sheet(), rows_sheet(), failed_sheet()]);
    match from {
        "表格" | "计划" => press(cx, window, "f6"),
        "诊断" => perform(cx, window, &view, "query-view:diagnostic"),
        "变量" => press(cx, window, "secondary-enter"),
        "结果头菜单" => tab_to(cx, window, "query-results-more"),
        // 往回依次是收起、全屏、消息页签、最后一条语句的页签。
        "结果头页签" => {
            tab_to(cx, window, "query-results-more");
            step_back(cx, window, 4);
        }
        _ => {}
    }
    let expected = if from.starts_with("结果头") { "其他" } else { from };
    assert_eq!(spot(cx, window, &view), expected, "前提：键盘在{from}");
    assert!(on_screen(cx, window, &view), "前提：{from}画在界面上");
    (window, view, dir)
}

fn with_variable(sql: &str) -> String {
    match sql {
        FAILS => "SELECT :answer FROM missing_table".to_owned(),
        NO_ROWS => "UPDATE item SET label = :answer WHERE id = 1".to_owned(),
        ROWS => "SELECT id, label, :answer AS answer FROM item ORDER BY id".to_owned(),
        SLOW_SQL => SLOW_SQL.replace("SELECT count(*)", "SELECT count(*), :answer"),
        other => panic!("没有带变量的写法：{other}"),
    }
}

/// 从键盘所在处执行；变量输入框里先填值再回车。
fn run_from(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell, from: &str, what: &str) {
    let before = cx.update(|cx| view.read(cx).query().read(cx).run_count());
    if from == "变量" {
        cx.update_window(window, |_, window, cx| window.input("7", cx)).unwrap();
        frame(cx, window);
        press(cx, window, "enter");
    } else {
        press(cx, window, "secondary-enter");
    }
    let started = pump_until(cx, window, view, |view, cx| view.query().read(cx).run_count() > before);
    let note = cx.update(|cx| view.read(cx).query().read(cx).note());
    assert!(started, "{what}: 没有开始执行：{note}");
}

/// 语句真的发到数据库、正在执行：取消先于首条语句发出时，那条语句是“未执行”，没有诊断可看。
fn wait_executing(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell, what: &str) {
    assert!(pump_until(cx, window, view, |view, cx| view.query().read(cx).statement_executing()), "{what}: 语句没有进入执行中");
}

fn wait_idle(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell, what: &str) {
    assert!(pump_until(cx, window, view, |view, cx| !view.query().read(cx).busy()), "{what}: 没有结束");
    frame(cx, window);
    frame(cx, window);
}

/// 起始焦点 × 执行的四种结局。
#[gpui_kit::test]
fn finishing_a_run_leaves_the_keyboard_on_something_drawn(cx: &mut gpui_kit::TestAppContext) {
    for from in STARTS {
        for (action, sql) in [("得到行", ROWS), ("失败", FAILS), ("没有返回行", NO_ROWS), ("取消", SLOW_SQL)] {
            let what = format!("{from} × 执行{action}");
            let cx = &mut cx.new_app();
            let (window, view, dir) = start(cx, from, sql);
            run_from(cx, window, &view, from, &what);
            if action == "取消" {
                wait_executing(cx, window, &view, &what);
                perform(cx, window, &view, "request-cancel");
            }
            wait_idle(cx, window, &view, &what);
            let at = assert_keyboard_works(cx, window, &view, &what);
            let expected: &[&str] = match (from, action) {
                ("编辑器" | "变量", _) | (_, "没有返回行") if !from.starts_with("结果头") => &["编辑器"],
                ("表格" | "计划" | "诊断", "得到行") => &["表格"],
                ("表格" | "计划" | "诊断", _) => &["诊断"],
                // 结果头的控件还在就不动；页签没了落到内容。
                _ => &["其他", "表格", "诊断", "编辑器"],
            };
            assert!(expected.contains(&at), "{what}: 键盘在{at}");
            close_window(cx, window);
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// 起始焦点 × 切换结果页签。
#[gpui_kit::test]
fn switching_result_tabs_leaves_the_keyboard_on_something_drawn(cx: &mut gpui_kit::TestAppContext) {
    check_changes(cx, &["切到没有返回行的语句", "切到有行的语句", "切到失败的语句", "切到消息"]);
}

/// 起始焦点 × 切换查询标签、关闭结果、收起、展开。
#[gpui_kit::test]
fn switching_queries_and_folding_the_results_leave_the_keyboard_on_something_drawn(cx: &mut gpui_kit::TestAppContext) {
    check_changes(cx, &["切换查询标签", "关闭结果", "收起", "展开"]);
}

fn check_changes(cx: &mut gpui_kit::TestAppContext, actions: &[&str]) {
    for from in STARTS {
        for action in actions.iter().copied() {
            let what = format!("{from} × {action}");
            let cx = &mut cx.new_app();
            let (window, view, dir) = start(cx, from, ROWS);
            match action {
                "切到没有返回行的语句" => perform(cx, window, &view, "statement:1"),
                "切到有行的语句" => perform(cx, window, &view, "statement:2"),
                "切到失败的语句" => perform(cx, window, &view, "statement:3"),
                "切到消息" => perform(cx, window, &view, "query-view:messages"),
                "切换查询标签" => {
                    // 另一个标签从未执行，没有结果区；直接换活动标签，不经过会主动要焦点的入口。
                    let home = cx.update(|cx| view.read(cx).model.active_tab.clone());
                    cx.update(|cx| view.update(cx, |view, cx| {
                        view.model.open_bound_query("SELECT 9".into(), Some("notes".into()), Some("笔记".into()), Some("main".into()), Some("sqlite".into()));
                        cx.notify();
                    }));
                    frame(cx, window);
                    frame(cx, window);
                    assert_eq!(cx.update(|cx| layout(&view, cx)), ResultLayout::Hidden, "{what}");
                    assert_eq!(assert_keyboard_works(cx, window, &view, &what), "编辑器", "{what}");
                    cx.update(|cx| view.update(cx, |view, cx| {
                        view.model.active_tab = home;
                        cx.notify();
                    }));
                    frame(cx, window);
                    frame(cx, window);
                }
                "关闭结果" => perform(cx, window, &view, "result-close"),
                "收起" => press(cx, window, "secondary-j"),
                _ => {
                    press(cx, window, "secondary-j");
                    press(cx, window, "secondary-j");
                }
            }
            let expected = match action {
                "关闭结果" | "收起" => ResultLayout::Collapsed,
                _ => ResultLayout::Normal,
            };
            assert_eq!(cx.update(|cx| layout(&view, cx)), expected, "{what}");
            let at = assert_keyboard_works(cx, window, &view, &what);
            match (from, action) {
                (_, "关闭结果" | "收起" | "展开") | ("编辑器", _) => assert_eq!(at, "编辑器", "{what}"),
                ("表格" | "计划" | "诊断", "切到没有返回行的语句") => assert_eq!(at, "编辑器", "{what}"),
                ("表格" | "计划" | "诊断", "切到有行的语句") => assert_eq!(at, "表格", "{what}"),
                ("表格" | "计划" | "诊断", "切到失败的语句" | "切到消息") => assert_eq!(at, "诊断", "{what}"),
                _ => {}
            }
            close_window(cx, window);
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// 关掉正在看的固定结果：露出来的当前结果有表格、是诊断或没有返回行，键盘各有落点。
#[gpui_kit::test]
fn closing_a_pinned_result_leaves_the_keyboard_on_something_drawn(cx: &mut gpui_kit::TestAppContext) {
    for (statement, lands) in [(2, "表格"), (3, "诊断"), (1, "编辑器")] {
        let cx = &mut cx.new_app();
        let what = format!("关掉固定结果，露出语句 {statement}");
        let (window, view, dir) = keyboard_query(cx, ROWS);
        plant(cx, window, &view, vec![rows_sheet(), update_sheet(), rows_sheet(), failed_sheet()]);
        perform(cx, window, &view, "pin-result");
        perform(cx, window, &view, &format!("statement:{statement}"));
        perform(cx, window, &view, "query-view:pinned:1");
        press(cx, window, "f6");
        assert_eq!(spot(cx, window, &view), "表格", "{what}: 前提");
        perform(cx, window, &view, "unpin:1");
        assert_eq!(assert_keyboard_works(cx, window, &view, &what), lands, "{what}");
        close_window(cx, window);
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// 批次停在失败语句上等决定：这时不算执行中，键盘已经在画出来的控件上；点继续、按钮消失之后也是。
#[gpui_kit::test]
fn a_paused_batch_keeps_the_keyboard_on_something_drawn(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = keyboard_query(cx, "SELECT id FROM item;\nSELECT * FROM missing_table;\nUPDATE item SET label = 'x' WHERE id = 1");
    plant(cx, window, &view, vec![rows_sheet()]);
    press(cx, window, "f6");
    press(cx, window, "secondary-alt-enter");
    let paused = |view: &super::super::view::Workbench, cx: &gpui_kit::App| view.model.active_tab.as_deref().is_some_and(|tab| view.query().read(cx).tab_awaits_batch_decision(tab));
    assert!(pump_until(cx, window, &view, paused), "批次没有停下来");
    frame(cx, window);
    frame(cx, window);
    assert_keyboard_works(cx, window, &view, "批次暂停");
    click(cx, window, "query-batch-continue");
    wait_idle(cx, window, &view, "继续批次");
    assert_keyboard_works(cx, window, &view, "继续批次之后");
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

/// 审查复现 rv2_escape_routes：键盘在表格里执行，结果换成诊断卡或语句状态之后，每个按键都有作用。
#[gpui_kit::test]
fn a_run_from_the_grid_that_ends_without_a_grid_keeps_every_key_alive(cx: &mut gpui_kit::TestAppContext) {
    for (sql, lands) in [(FAILS, "诊断"), (NO_ROWS, "编辑器")] {
        for key in ["tab", "shift-tab", "down", "escape", "f6", "secondary-j", "secondary-enter", "z"] {
            let what = format!("{sql} {key}");
            let cx = &mut cx.new_app();
            let (window, view, dir) = keyboard_query(cx, sql);
            plant(cx, window, &view, vec![rows_sheet()]);
            press(cx, window, "f6");
            assert_eq!(spot(cx, window, &view), "表格", "{what}");
            run_from(cx, window, &view, "表格", &what);
            wait_idle(cx, window, &view, &what);
            assert_eq!(spot(cx, window, &view), lands, "{what}");
            press(cx, window, key);
            wait_idle(cx, window, &view, &what);
            let at = assert_keyboard_works(cx, window, &view, &what);
            match key {
                "escape" | "secondary-j" => assert_eq!(at, "编辑器", "{what}"),
                "f6" => assert_eq!(at, "编辑器", "{what}: 没有表格可去时留在编辑器，从诊断回到编辑器"),
                _ => {}
            }
            close_window(cx, window);
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// 审查复现 rv2_reopen_then_run：编辑器里收起、展开、执行，接着打字仍进编辑器。
#[gpui_kit::test]
fn reopening_the_results_from_the_editor_keeps_typing_in_the_editor(cx: &mut gpui_kit::TestAppContext) {
    for sql in [FAILS, NO_ROWS, ROWS] {
        let cx = &mut cx.new_app();
        let (window, view, dir) = keyboard_query(cx, sql);
        plant(cx, window, &view, vec![rows_sheet()]);
        press(cx, window, "secondary-j");
        press(cx, window, "secondary-j");
        assert!(editor_has_keyboard(cx, window, &view), "{sql}: 展开后键盘留在编辑器");
        run_from(cx, window, &view, "编辑器", sql);
        wait_idle(cx, window, &view, sql);
        assert_typing_lands_in_the_editor(cx, window, &view, sql);
        close_window(cx, window);
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// 执行中收起：表格、计划、诊断此刻没有画出来，键盘仍算在结果区里，立刻交回编辑器。
#[gpui_kit::test]
fn collapsing_during_a_run_returns_the_keyboard_at_once(cx: &mut gpui_kit::TestAppContext) {
    for from in ["表格", "计划", "诊断", "结果头菜单"] {
        let cx = &mut cx.new_app();
        let (window, view, dir) = start(cx, from, SLOW_SQL);
        run_from(cx, window, &view, from, from);
        press(cx, window, "secondary-j");
        assert!(cx.update(|cx| view.read(cx).query().read(cx).busy()), "{from}: 前提：仍在执行");
        assert_eq!(cx.update(|cx| layout(&view, cx)), ResultLayout::Collapsed, "{from}");
        assert_typing_lands_in_the_editor(cx, window, &view, from);
        perform(cx, window, &view, "request-cancel");
        wait_idle(cx, window, &view, from);
        assert_typing_lands_in_the_editor(cx, window, &view, &format!("{from}，取消之后"));
        close_window(cx, window);
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// 从细栏展开：点击、回车、细栏右键菜单都进结果内容；键盘停在细栏上按 Mod+J 也一样。
#[gpui_kit::test]
fn opening_from_the_bar_enters_the_results(cx: &mut gpui_kit::TestAppContext) {
    for path in ["点击", "回车", "右键菜单", "Mod+J"] {
        let cx = &mut cx.new_app();
        let (window, view, dir) = keyboard_query(cx, ROWS);
        plant(cx, window, &view, vec![rows_sheet()]);
        press(cx, window, "secondary-j");
        match path {
            "点击" => click(cx, window, "query-results-collapsed"),
            "右键菜单" => {
                cx.update_window(window, |_, window, cx| window.right_click("query-results-collapsed", cx)).unwrap();
                frame(cx, window);
                frame(cx, window);
                cx.update(|cx| view.update(cx, |view, cx| {
                    let menu = view.model.menu.as_mut().expect("前提：菜单已打开");
                    menu.index = menu.items.iter().position(|item| item.id == "result-collapse").expect("展开");
                    cx.notify();
                }));
                press(cx, window, "enter");
            }
            _ => {
                tab_to(cx, window, "query-results-collapsed");
                press(cx, window, if path == "回车" { "enter" } else { "secondary-j" });
            }
        }
        assert_eq!(cx.update(|cx| layout(&view, cx)), ResultLayout::Normal, "{path}");
        assert_eq!(assert_keyboard_works(cx, window, &view, path), "表格", "{path}");
        close_window(cx, window);
        let _ = std::fs::remove_dir_all(dir);
    }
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

/// 没有表格时按 F6 不留下悬着的焦点请求：之后跑出表格，键盘仍在编辑器。
#[gpui_kit::test]
fn switching_panes_without_a_grid_does_not_steal_the_keyboard_later(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = keyboard_query(cx, "SELECT 1");
    plant(cx, window, &view, vec![update_sheet()]);
    press(cx, window, "f6");
    assert!(editor_has_keyboard(cx, window, &view), "没有可去的内容，键盘留在编辑器");
    run_from(cx, window, &view, "编辑器", "F6 之后执行");
    wait_idle(cx, window, &view, "F6 之后执行");
    assert_typing_lands_in_the_editor(cx, window, &view, "F6 之后执行");
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

/// 关掉窗口、放掉应用时目录与元数据还在读：晚到的回执不能再去碰已经释放的应用。
/// 同一个调度器接着跑下一个应用，直到上一个应用的后台读取全部收尾。
#[gpui_kit::test]
fn an_app_released_while_metadata_is_being_read_stays_quiet(cx: &mut gpui_kit::TestAppContext) {
    let services = {
        let cx = &mut cx.new_app();
        let (window, view, dir) = keyboard_query(cx, ROWS);
        let services = cx.update(|cx| {
            view.update(cx, |view, cx| view.perform("refresh-tree", cx));
            Arc::downgrade(&view.read(cx).services)
        });
        frame(cx, window);
        close_window(cx, window);
        let _ = std::fs::remove_dir_all(dir);
        services
    };
    // 后台读取各持一份服务；全部放掉说明没有回执还在路上。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while services.strong_count() > 0 && std::time::Instant::now() < deadline {
        cx.run_until_parked();
        std::thread::park_timeout(std::time::Duration::from_millis(10));
    }
    assert_eq!(services.strong_count(), 0, "后台读取没有收尾");
    cx.run_until_parked();
}
