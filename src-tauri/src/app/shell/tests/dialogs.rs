//! 页面自己的预览与确认弹窗：打开时键盘进弹窗，Tab 出不去，Esc 等同取消，关掉后回到打开它的地方。

use super::query_workspace::press;
use super::split::{workbench, Cx, Page, Two};
use super::*;

/// 键盘在这个弹窗里面（弹窗本身或它的控件）。
fn inside(cx: &mut Cx, two: &Two, dialog: &'static str) -> bool {
    cx.update_window(two.window, |_, window, _| window.try_find(dialog).is_some_and(|found| found.focused() == Some(true))).unwrap()
}

/// 弹窗开着：键盘在里面，Tab 与 Shift+Tab 都出不去；Esc 收起。
fn holds_the_keyboard(cx: &mut Cx, two: &Two, dialog: &'static str) {
    two.render(cx);
    for key in ["tab", "shift-tab"] {
        for step in 0..14 {
            assert!(inside(cx, two, dialog), "{dialog}：第 {step} 次 {key} 后键盘仍在弹窗里");
            press(cx, two.window, key);
        }
    }
    press(cx, two.window, "escape");
    two.render(cx);
    let gone = cx.update_window(two.window, |_, window, _| window.try_find(dialog).is_none()).unwrap();
    assert!(gone, "{dialog}：Esc 收起");
}

/// 外壳自己的弹窗：关闭守卫、删除连接、标签管理、导入导出。
#[gpui_kit::test]
fn the_shell_dialogs_hold_the_keyboard(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let tab = two.open(cx, Page::Table, "west", "item");
    two.pane(cx, &tab).update(cx, |pane, cx| {
        pane.choose_cell(0, 1);
        assert!(pane.stage_cell(0, 1, "改过"));
        cx.notify();
    });
    two.render(cx);
    two.perform(cx, "close-tab");
    holds_the_keyboard(cx, &two, "close-guard");
    two.perform(cx, "open-exchange");
    holds_the_keyboard(cx, &two, "exchange-drawer");
    two.act(cx, |view, cx| {
        view.model.connections.rows = vec![record_for("west", "west", Engine::Sqlite)];
        // 环境与已开标签的规格一致，和真实的连接清单一样。
        view.model.connections.rows[0].saved.env = "dev".into();
        view.model.connections.selected = Some("west".into());
        view.model.connections.confirm_delete = true;
        cx.notify();
    });
    holds_the_keyboard(cx, &two, "delete-connection");
    two.perform(cx, "tags-manage");
    holds_the_keyboard(cx, &two, "tag-manager");
    two.done(cx);
}
