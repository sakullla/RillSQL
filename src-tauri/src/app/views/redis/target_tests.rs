//! 写入只落在正在看的那个键上：换键、换库、读取失败之后，旧内容和草稿都不能写到别的键。

use super::ux_tests::{hash_detail, key, open, string_detail};
use super::*;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, TestAppContext};

fn frame(window: AnyWindowHandle, cx: &mut TestAppContext) {
    cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
}

fn showing(name: &'static str, detail: RedisKeyDetail) -> impl FnOnce(&mut RedisPane) {
    move |pane| {
        pane.set_keys(vec![key("a", "hash"), key("b", "hash"), key("c", "string")]);
        pane.done = true;
        pane.selected = name.into();
        pane.detail_key = name.into();
        pane.detail = Some(Arc::new(detail));
        pane.entry_focus = Some(0);
    }
}

fn run(view: &Entity<RedisPane>, id: &str, cx: &mut TestAppContext) {
    cx.update(|cx| view.update(cx, |pane, cx| pane.command(id, cx)));
}

/// 在字符串查看器里打字。
fn type_draft(window: AnyWindowHandle, view: &Entity<RedisPane>, text: &str, cx: &mut TestAppContext) {
    frame(window, cx);
    cx.update_window(window, |_, window, cx| {
        let viewer = view.read(cx).string_viewer.clone().expect("查看器");
        let editor = viewer.read(cx).editor().clone();
        editor.update(cx, |state, cx| state.focus(window, cx));
        window.render_frame(cx);
        window.press("ctrl-a", cx);
        window.input(text, cx);
    })
    .unwrap();
    frame(window, cx);
    let (dirty, draft) = cx.update(|cx| {
        let viewer = view.read(cx).string_viewer.clone().unwrap();
        (viewer.read(cx).dirty(), viewer.read(cx).draft().to_owned())
    });
    assert!(dirty && draft == text, "草稿：{draft:?}");
}

/// 行菜单里删除别的键：正在看的键不变，取消之后表单仍写到原来的键。
#[gpui_kit::test]
fn deleting_another_row_does_not_retarget_the_open_value(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, view, dir) = open(cx, 1280., showing("a", hash_detail(&[("f", "v")])));
    frame(window, cx);
    run(&view, "redis-key-delete:1", cx);
    cx.update(|cx| {
        let pane = view.read(cx);
        assert_eq!(pane.confirm_preview(), "DEL b", "确认的是那一行");
        assert_eq!(pane.selected(), "a", "正在看的键没有变");
    });
    run(&view, "redis-cancel", cx);
    run(&view, "redis-hash-edit:0", cx);
    run(&view, "redis-hash-add", cx);
    assert_eq!(cx.update(|cx| view.read(cx).confirm_preview()), "HSET a f v");
    let _ = std::fs::remove_dir_all(dir);
}

/// 新键读取失败：上一个键的内容不能留在新键名下继续编辑，也不能写出去。
#[gpui_kit::test]
fn a_failed_read_never_leaves_the_previous_value_under_the_new_key(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, view, dir) = open(cx, 1280., showing("a", hash_detail(&[("f", "v")])));
    frame(window, cx);
    cx.update(|cx| {
        view.update(cx, |pane, cx| {
            pane.selected = "b".into();
            let generation = pane.begin_read();
            pane.deliver_read(generation, "b".into(), Err("timeout".into()), cx);
            // 任何一次别的操作都会清掉错误条。
            pane.command("redis-copy-key", cx);
            pane.command("redis-hash-edit:0", cx);
            pane.command("redis-hash-add", cx);
            assert_eq!(pane.confirm_preview(), "", "a 的内容不能写到 b");
        })
    });
    frame(window, cx);
    cx.update_window(window, |_, window, _| assert!(window.try_find("redis-entry-inspector").is_none(), "不再显示 a 的内容")).unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

/// 值改了没保存：换键、换库都先问；留下时草稿原样在，放弃才走。
#[gpui_kit::test]
fn switching_key_or_database_with_a_draft_asks_first(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    for command in ["redis-select:1", "redis-db-pick:3", "redis-open-tab:1"] {
        let (window, view, dir) = open(cx, 1280., showing("c", string_detail("old")));
        type_draft(window, &view, "new", cx);
        run(&view, command, cx);
        frame(window, cx);
        cx.update_window(window, |_, window, cx| {
            assert!(window.try_find("redis-leave").is_some(), "{command}：先问");
            assert_eq!(view.read(cx).selected(), "c");
            assert_eq!(view.read(cx).database(), "0");
            window.press("escape", cx);
        })
        .unwrap();
        frame(window, cx);
        cx.update_window(window, |_, window, cx| {
            assert!(window.try_find("redis-leave").is_none(), "{command}：Esc 等于留下");
            let viewer = view.read(cx).string_viewer.clone().unwrap();
            assert_eq!(viewer.read(cx).draft(), "new", "{command}：草稿还在");
        })
        .unwrap();
        if command == "redis-select:1" {
            run(&view, command, cx);
            frame(window, cx);
            cx.update_window(window, |_, window, cx| window.click("redis-leave-discard", cx)).unwrap();
            assert_eq!(cx.update(|cx| view.read(cx).selected().to_owned()), "b", "放弃之后才换键");
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// 条目表单里填了内容，换键同样先问；没改过的表单不打扰。
#[gpui_kit::test]
fn an_unsaved_entry_form_asks_before_leaving(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, view, dir) = open(cx, 1280., showing("a", hash_detail(&[("f", "v"), ("g", "w")])));
    frame(window, cx);
    run(&view, "redis-hash-edit:0", cx);
    cx.update(|cx| view.update(cx, |pane, _| pane.entry_value = "changed".into()));
    run(&view, "redis-select:1", cx);
    frame(window, cx);
    cx.update_window(window, |_, window, cx| {
        assert!(window.try_find("redis-leave").is_some());
        assert_eq!(view.read(cx).selected(), "a");
        window.click("redis-leave-stay", cx);
    })
    .unwrap();
    cx.update(|cx| view.update(cx, |pane, _| pane.entry_value = "v".into()));
    run(&view, "redis-select:1", cx);
    assert_eq!(cx.update(|cx| view.read(cx).selected().to_owned()), "b", "没有改动直接换");
    let _ = std::fs::remove_dir_all(dir);
}

/// 两个库里的同名键：换库之后看到的是新库的值，不是上一个库的草稿。
#[gpui_kit::test]
fn a_draft_does_not_follow_the_same_key_into_another_database(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, view, dir) = open(cx, 1280., showing("c", string_detail("zero")));
    type_draft(window, &view, "draft", cx);
    cx.update(|cx| {
        view.update(cx, |pane, cx| {
            pane.enter_db(1);
            pane.selected = "c".into();
            let generation = pane.begin_read();
            pane.deliver_read(generation, "c".into(), Ok(string_detail("one")), cx);
        })
    });
    frame(window, cx);
    let draft = cx.update(|cx| view.read(cx).string_viewer.clone().unwrap().read(cx).draft().to_owned());
    assert_eq!(draft, "one");
    let _ = std::fs::remove_dir_all(dir);
}
