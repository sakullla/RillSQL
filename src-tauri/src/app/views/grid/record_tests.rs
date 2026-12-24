//! 右侧详情（R6）：跟着当前行走、宽表只画看得见的字段、搜索、展开长值、按类型给选择器。

use super::commit_safety_tests::{command, frame, open, plant_people, press, target};
use super::*;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{AnyWindowHandle, TestAppContext};

fn drawn(cx: &mut TestAppContext, window: AnyWindowHandle, id: impl Into<gpui_kit::ElementId>) -> bool {
    let id = id.into();
    cx.update_window(window, |_, window, _| window.try_find(id).is_some()).unwrap()
}

fn show(cx: &mut TestAppContext, window: AnyWindowHandle, pane: &Entity<GridPane>) {
    if !cx.update(|cx| pane.read(cx).record_shown()) {
        command(cx, window, pane, "grid-record-toggle");
    }
    frame(cx, window);
    frame(cx, window);
}

#[gpui_kit::test]
fn the_details_follow_the_current_row(cx: &mut TestAppContext) {
    let (window, pane) = open(cx);
    plant_people(cx, window, &pane);
    show(cx, window, &pane);
    let name = |cx: &mut TestAppContext| cx.update(|cx| pane.read(cx).record_label(1));
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.choose_cell(0, 1);
            pane.request_focus();
            cx.notify();
        })
    });
    frame(cx, window);
    assert_eq!(name(cx).as_deref(), Some("甲"));
    press(cx, window, "down");
    assert_eq!(name(cx).as_deref(), Some("乙"), "方向键");
    command(cx, window, &pane, "grid-record-next");
    assert_eq!(name(cx).as_deref(), Some("丙"), "下一行按钮");
    cx.update(|cx| pane.update(cx, |pane, cx| pane.select_for_menu(0, 2, cx)));
    frame(cx, window);
    assert_eq!(name(cx).as_deref(), Some("甲"), "鼠标点到另一行");
}

/// 三百列：只画看得见的字段；当前格换到很后面的列时滚过去；搜索只留命中的列。
#[gpui_kit::test]
fn wide_rows_draw_only_the_fields_in_view(cx: &mut TestAppContext) {
    const COLUMNS: usize = 300;
    let (window, pane) = open(cx);
    let names: Vec<String> = (0..COLUMNS).map(|index| if index == 0 { "id".to_owned() } else { format!("field_{index}") }).collect();
    let values: Vec<String> = (0..COLUMNS).map(|index| index.to_string()).collect();
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            let columns = names.iter().map(|name| (name.as_str(), "text")).collect();
            pane.plant_writable(target("wide"), columns, vec![values.iter().map(|value| Some(value.as_str())).collect()], "id", cx);
        })
    });
    frame(cx, window);
    show(cx, window, &pane);
    assert!(drawn(cx, window, ("grid-record-field", 0usize)));
    let count = (0..COLUMNS).filter(|column| drawn(cx, window, ("grid-record-field", *column))).count();
    assert!(count < 60, "三百列只画了 {count} 个字段");
    cx.update(|cx| pane.update(cx, |pane, cx| pane.select_for_menu(0, 250, cx)));
    for _ in 0..3 {
        frame(cx, window);
    }
    assert!(drawn(cx, window, ("grid-record-field", 250usize)), "滚到当前字段");
    cx.update_window(window, |_, window, cx| {
        let search = pane.read(cx).record_search.clone();
        search.update(cx, |state, cx| state.set_value("FIELD_29", window, cx));
    })
    .unwrap();
    cx.run_until_parked();
    for _ in 0..3 {
        frame(cx, window);
    }
    assert!(drawn(cx, window, ("grid-record-field", 29usize)) && drawn(cx, window, ("grid-record-field", 299usize)));
    assert!(!drawn(cx, window, ("grid-record-field", 28usize)), "没命中的字段不列");
}

/// 长值默认收成几行，展开后写出全部文字，再按一次收起。
#[gpui_kit::test]
fn long_values_expand_in_place(cx: &mut TestAppContext) {
    let (window, pane) = open(cx);
    let long = "一段很长的说明。".repeat(60);
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.plant_writable(target("notes"), vec![("id", "integer"), ("body", "text")], vec![vec![Some("1"), Some(&long)]], "id", cx);
        })
    });
    frame(cx, window);
    show(cx, window, &pane);
    let height = |cx: &mut TestAppContext| cx.update_window(window, |_, window, _| window.find(("grid-record-field", 1usize)).bounds().size.height).unwrap();
    let folded = height(cx);
    for grown in [true, false] {
        cx.update_window(window, |_, window, cx| window.click(("grid-record-expand", 1usize), cx)).unwrap();
        cx.run_until_parked();
        frame(cx, window);
        frame(cx, window);
        assert_eq!(height(cx) > folded, grown, "展开写全，收起复原");
    }
}

/// 布尔与日期字段在详情里给对应的选择器；点选即暂存，与表格里编辑同一条路径。
#[gpui_kit::test]
fn fields_offer_the_picker_of_their_type(cx: &mut TestAppContext) {
    let (window, pane) = open(cx);
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.plant_writable(
                target("people"),
                vec![("id", "integer"), ("active", "boolean"), ("born", "date"), ("name", "text")],
                vec![vec![Some("1"), Some("true"), Some("2026-01-02"), Some("甲")]],
                "id",
                cx,
            );
        })
    });
    frame(cx, window);
    show(cx, window, &pane);
    let edit = |cx: &mut TestAppContext, column: usize| {
        cx.update(|cx| pane.update(cx, |pane, cx| pane.record_field_press(column, cx)));
        frame(cx, window);
        frame(cx, window);
    };
    edit(cx, 3);
    assert!(!drawn(cx, window, "grid-edit-panel"), "普通文本只有输入框");
    edit(cx, 2);
    assert!(drawn(cx, window, "grid-edit-temporal-status"), "日期给日期面板");
    edit(cx, 1);
    assert!(drawn(cx, window, "grid-edit-bool"), "布尔给两档");
    cx.update_window(window, |_, window, cx| window.click("grid-edit-false", cx)).unwrap();
    cx.run_until_parked();
    frame(cx, window);
    assert_eq!(cx.update(|cx| pane.read(cx).record_label(1)).as_deref(), Some("false"));
    assert_eq!(cx.update(|cx| pane.read(cx).session.staged_count()), 1);
}
