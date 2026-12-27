//! 结构、管理、Redis 与 MongoDB 标签各有自己的页面：切走、换侧、合并后原样还在，
//! 执行的回执只落到发起它的那一次，标签关掉也会说明结果。

use super::split::{workbench, Cx, Two};
fn go(cx: &mut Cx, two: &Two, id: &str) {
    two.act(cx, |view, cx| view.pick_tab(id, cx));
    two.render(cx);
    assert_eq!(two.active(cx).as_deref(), Some(id));
}

/// 结构页改到一半、预览开着：切到另一张结构页再回来，原样还在。
#[gpui_kit::test]
fn structure_changes_survive_visiting_another_structure_tab(cx: &mut gpui_kit::TestAppContext) {
    for preview in [false, true] {
        let cx = &mut cx.new_app();
        let two = workbench(cx, 1360.);
        let mut tabs = Vec::new();
        for table in ["note", "item"] {
            two.perform(cx, &format!("open-structure-for:west|west|main||{table}|sqlite|dev"));
            two.wait(cx, "结构没有读完", |view, cx| !view.structure().read(cx).session.kept_columns.is_empty());
            tabs.push(two.active(cx).unwrap());
        }
        two.act(cx, |view, cx| {
            view.structure().update(cx, |pane, cx| {
                pane.session.kept_columns[1].name = "renamed".into();
                if preview {
                    pane.preview(cx);
                }
                cx.notify();
            })
        });
        two.wait(cx, "没有预览", |view, cx| view.structure().read(cx).preview_open() == preview);
        two.perform(cx, "prev-tab");
        assert_eq!(two.active(cx).as_deref(), Some(tabs[0].as_str()));
        assert_eq!(two.act(cx, |view, cx| (view.structure().read(cx).preview_open(), view.structure().read(cx).pending_changes())), (false, 0), "改动不跟到别的表");
        go(cx, &two, &tabs[1]);
        two.act(cx, |view, cx| {
            let pane = view.structure();
            let pane = pane.read(cx);
            assert_eq!((pane.preview_open(), pane.pending_changes()), (preview, 1), "预览={preview}：回来还在");
            assert_eq!(pane.session.target.table, "item");
        });
        two.done(cx);
    }
}
