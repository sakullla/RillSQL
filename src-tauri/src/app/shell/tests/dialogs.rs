//! 页面自己的预览与确认弹窗：打开时键盘进弹窗，Tab 出不去，Esc 等同取消，关掉后回到打开它的地方。

use super::query_workspace::press;
use super::split::{workbench, Cx, Page, Two};
use super::*;

/// 管理页：整理数据库的预览。
#[gpui_kit::test]
fn the_admin_preview_holds_the_keyboard(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let pane = open_admin(cx, &two);
    let before = draft_of(cx, &pane);
    for close in ["escape", "admin-cancel"] {
        cx.update_window(two.window, |_, window, cx| window.click("admin-vacuum", cx)).unwrap();
        let button = keyboard(cx, &two);
        two.wait(cx, "没有预览", |_, cx| pane.read(cx).session.preview_open());
        two.frames(cx);
        for step in 0..12 {
            assert!(inside(cx, &two, "admin-preview-dialog"), "{close}：第 {step} 次 Tab 后键盘仍在弹窗里");
            press(cx, two.window, "tab");
        }
        cx.update_window(two.window, |_, window, cx| window.input("9", cx)).unwrap();
        assert_eq!(draft_of(cx, &pane), before, "打字不会改到后面的表单");
        if close == "escape" {
            press(cx, two.window, close);
        } else {
            cx.update_window(two.window, |_, window, cx| window.click(close, cx)).unwrap();
        }
        two.frames(cx);
        assert!(!cx.update(|cx| pane.read(cx).session.preview_open()), "{close}：弹窗关掉");
        assert_eq!(keyboard(cx, &two), button, "{close}：回到打开它的按钮");
    }
    two.done(cx);
}

/// 复审复现：预览开着按 Esc 没有反应。
#[gpui_kit::test]
fn escape_cancels_the_admin_preview(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let pane = open_admin(cx, &two);
    cx.update_window(two.window, |_, window, cx| window.click("admin-vacuum", cx)).unwrap();
    two.wait(cx, "没有预览", |_, cx| pane.read(cx).session.preview_open());
    two.frames(cx);
    press(cx, two.window, "escape");
    assert!(!cx.update(|cx| pane.read(cx).session.preview_open()), "Esc 等同取消");
    two.done(cx);
}

fn open_admin(cx: &mut Cx, two: &Two) -> gpui_kit::Entity<crate::app::views::admin::AdminPane> {
    two.act(cx, |view, cx| {
        assert!(view.model.open_item(WorkItemKind::Admin, "west|west|main||main|sqlite|dev".into()));
        view.settle(cx);
    });
    two.wait(cx, "清单没有读完", |view, cx| view.admin().read(cx).session.inventory.connected);
    two.act(cx, |view, _| view.admin())
}

fn draft_of(cx: &mut Cx, pane: &gpui_kit::Entity<crate::app::views::admin::AdminPane>) -> [String; 4] {
    cx.update(|cx| {
        let session = &pane.read(cx).session;
        [session.reindex_target.clone(), session.pragma_value.clone(), session.attach_path.clone(), session.attach_name.clone()]
    })
}

fn keyboard(cx: &mut Cx, two: &Two) -> Option<gpui_kit::FocusHandle> {
    cx.update_window(two.window, |_, window, cx| window.focused(cx)).unwrap()
}

/// 键盘在这个弹窗里面（弹窗本身或它的控件）。
fn inside(cx: &mut Cx, two: &Two, dialog: &'static str) -> bool {
    cx.update_window(two.window, |_, window, _| window.try_find(dialog).is_some_and(|found| found.focused() == Some(true))).unwrap()
}

/// 弹窗开着：键盘在里面，Tab 与 Shift+Tab 都出不去；Esc 收起。
fn holds_the_keyboard(cx: &mut Cx, two: &Two, dialog: &'static str) {
    two.frames(cx);
    for key in ["tab", "shift-tab"] {
        for step in 0..14 {
            assert!(inside(cx, two, dialog), "{dialog}：第 {step} 次 {key} 后键盘仍在弹窗里");
            press(cx, two.window, key);
        }
    }
    press(cx, two.window, "escape");
    two.frames(cx);
    let gone = cx.update_window(two.window, |_, window, _| window.try_find(dialog).is_none()).unwrap();
    assert!(gone, "{dialog}：Esc 收起");
}

/// 表数据：变更预览与展开编辑。
#[gpui_kit::test]
fn the_grid_dialogs_hold_the_keyboard(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let tab = two.open(cx, Page::Table, "west", "item");
    let pane = two.pane(cx, &tab);
    pane.update(cx, |pane, cx| {
        pane.choose_cell(0, 1);
        assert!(pane.stage_cell(0, 1, "改过"));
        cx.notify();
    });
    two.frames(cx);
    two.perform(cx, "commit");
    holds_the_keyboard(cx, &two, "grid-preview");
    pane.update(cx, |pane, cx| {
        let _ = pane.command("edit-cell", cx);
    });
    two.frames(cx);
    press(cx, two.window, "shift-enter");
    holds_the_keyboard(cx, &two, "grid-expand");
    assert!(cx.update(|cx| pane.read(cx).editing()), "取消后回到行内编辑");
    two.done(cx);
}

/// 结构页：变更预览与字段模板。
#[gpui_kit::test]
fn the_structure_dialogs_hold_the_keyboard(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    two.perform(cx, "open-structure-for:west|west|main||item|sqlite|dev");
    two.wait(cx, "结构没有读完", |view, cx| !view.structure().read(cx).session.kept_columns.is_empty());
    let pane = two.act(cx, |view, _| view.structure());
    pane.update(cx, |pane, cx| {
        pane.session.kept_columns[1].name = "renamed".into();
        pane.preview(cx);
    });
    two.wait(cx, "没有预览", |_, cx| pane.read(cx).preview_open());
    holds_the_keyboard(cx, &two, "structure-preview-dialog");
    // 停在“取消”上按回车就是取消，不能变成确认执行。
    pane.update(cx, |pane, cx| pane.preview(cx));
    two.wait(cx, "没有预览", |_, cx| pane.read(cx).preview_open());
    two.frames(cx);
    // 最后一个是确认，它前面是取消。
    press(cx, two.window, "shift-tab");
    press(cx, two.window, "shift-tab");
    press(cx, two.window, "enter");
    two.frames(cx);
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert!(!pane.preview_open() && !pane.executing(), "回车归取消按钮");
        assert_eq!(pane.session.kept_columns[1].name, "renamed", "没有执行，草稿还在");
    });
    pane.update(cx, |pane, cx| {
        pane.open_template_manager();
        cx.notify();
    });
    holds_the_keyboard(cx, &two, "structure-templates-dialog");
    two.done(cx);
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
    two.frames(cx);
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
