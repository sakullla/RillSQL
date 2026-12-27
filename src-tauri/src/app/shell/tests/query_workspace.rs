//! 查询工作区的外壳级测试：运行按钮与下拉、事务控件、结果区开合与保存、从侧栏打开后的键盘归属。

use super::*;
use crate::app::views::query::ResultLayout;
pub(super) fn layout(view: &gpui_kit::Entity<super::super::view::Workbench>, cx: &gpui_kit::App) -> ResultLayout {
    view.read(cx).query().read(cx).result_layout()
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
