//! 写入只落在正在看的那个键上：换键、换库、读取失败之后，旧内容和草稿都不能写到别的键。

use super::ux_tests::{hash_detail, key, open};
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

/// 新键读取失败：上一个键的内容不能留在新键名下继续编辑，也不能写出去。
#[gpui_kit::test]
fn a_failed_read_never_leaves_the_previous_value_under_the_new_key(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let initial = hash_detail(&[("z", "old"), ("a", "selected")]);
    let (window, view, dir) = open(cx, 1280., showing("a", initial));
    frame(window, cx);
    let assert_entry = |cx: &mut TestAppContext, indices: &[usize], expected: &str| {
        cx.update(|cx| {
            let pane = view.read(cx);
            assert_eq!(pane.entry_rows, indices);
            let table = pane.tables[tables::ENTRY_TABLE].table.read(cx);
            let row = table.selection(cx).unwrap().focus.0;
            assert_eq!(pane.entry_rows.get(row).copied(), pane.entry_focus);
            assert_eq!(pane.entry_viewer.as_ref().unwrap().read(cx).source(), expected);
        });
    };
    assert_entry(cx, &[0, 1], "old");
    cx.update(|cx| view.update(cx, |pane, _| {
        pane.entry_sort = 1;
        pane.entry_focus = Some(1);
    }));
    frame(window, cx);
    assert_entry(cx, &[1, 0], "selected");
    // 有排序时追加页会插到前面，表格选中和右栏都必须跟着原条目。
    cx.update(|cx| view.update(cx, |pane, _| {
        let next = Arc::new(hash_detail(&[("z", "old"), ("a", "selected"), ("0", "first")]));
        let previous = pane.detail.replace(Arc::clone(&next)).unwrap();
        pane.entry_append = Some((previous, next));
    }));
    frame(window, cx);
    assert_entry(cx, &[2, 1, 0], "selected");
    cx.update(|cx| view.update(cx, |pane, _| pane.hash_query = "selected".into()));
    frame(window, cx);
    assert_entry(cx, &[1], "selected");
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
    // 重试成功后沿用相同的筛选与行号，内容必须来自 b。
    cx.update(|cx| view.update(cx, |pane, cx| {
        let generation = pane.begin_read();
        let replacement = hash_detail(&[("z", "other"), ("a", "selected-new")]);
        assert!(pane.deliver_read(generation, "b".into(), Ok(replacement), cx));
    }));
    frame(window, cx);
    assert_entry(cx, &[1], "selected-new");
    let _ = std::fs::remove_dir_all(dir);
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
