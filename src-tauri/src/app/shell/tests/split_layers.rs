//! 确认层开着时它独占操作：分屏命令、切换标签、点另一侧、拖标签都不生效，先处理完再走。

use super::split::{workbench, Cx, Page, Two};
use super::*;
use crate::app::shell::split::PaneSide;
/// 同一侧里换标签不受确认影响：确认留在原来的标签上，标签上写着“等待执行确认”，回来还能处理。
/// 单栏、分屏的一侧、窗口太窄合并成一栏时都一样。
#[gpui_kit::test]
fn switching_tabs_inside_a_side_leaves_the_confirmation_on_its_tab(cx: &mut gpui_kit::TestAppContext) {
    type Go = fn(&mut Cx, &Two, PaneSide, &str);
    let ways: [(&str, Go); 4] = [
        ("点标签", |cx, two, side, id| {
            if two.act(cx, |view, _| view.model.split_shown()) {
                two.click_in(cx, side, &format!("tab-{id}"));
            } else {
                let id = gpui_kit::SharedString::from(format!("tab-{id}"));
                cx.update_window(two.window, |_, window, cx| window.click(id, cx)).unwrap();
                two.render(cx);
            }
        }),
        ("标签列表", |cx, two, _, id| {
            two.act(cx, |view, cx| view.pick_tab(id, cx));
            two.render(cx);
        }),
        ("上一个标签", |cx, two, _, _| two.perform(cx, "prev-tab")),
        ("Alt+序号", |cx, two, _, id| {
            let index = two.act(cx, |view, _| view.model.tabs.iter().filter(|tab| view.model.in_strip(tab)).position(|tab| tab.id == id)).unwrap();
            two.perform(cx, &format!("select-tab-{}", index + 1));
        }),
    ];
    for layout in ["单栏", "分屏", "合并"] {
        for (name, go) in ways {
            let cx = &mut cx.new_app();
            let what = format!("{layout} {name}");
            let two = workbench(cx, if layout == "合并" { 760. } else { 1360. });
            let beside = two.open(cx, Page::Query, "west", "note");
            let holder = two.open(cx, Page::Query, "west", "item");
            if layout != "单栏" {
                let other = two.open(cx, Page::Table, "east", "item");
                two.act(cx, |view, cx| assert!(view.move_tab(&other, cx)));
                two.render(cx);
                two.act(cx, |view, cx| view.pick_tab(&holder, cx));
                two.render(cx);
                assert_eq!(two.act(cx, |view, _| view.model.split_shown()), layout == "分屏", "{what}");
            }
            two.act(cx, |view, cx| {
                view.model.tabs.iter_mut().find(|tab| tab.id == holder).unwrap().draft = "DELETE FROM item".to_owned();
                view.settle(cx);
            });
            two.render(cx);
            two.perform(cx, "run-script");
            two.wait(cx, "没有等确认", |view, cx| view.query().read(cx).awaiting_risk_confirmation());
            let side = two.side(cx);
            two.act(cx, |view, _| view.model.notice_key = None);
            go(cx, &two, side, &beside);
            assert_eq!(two.active(cx).as_deref(), Some(beside.as_str()), "{what}: 换过去了");
            assert_eq!(two.act(cx, |view, _| view.model.notice_key), None, "{what}: 没有拦截说明");
            assert!(two.act(cx, |view, cx| !view.query().read(cx).awaiting_risk_confirmation()), "{what}: 确认不跟到别的标签");
            assert!(
                two.act(cx, |view, cx| {
                    let tab = view.model.tabs.iter().find(|tab| tab.id == holder).unwrap().clone();
                    view.tab_awaits_risk(&tab, cx)
                }),
                "{what}: 标签上写着等待执行确认"
            );
            two.act(cx, |view, cx| view.pick_tab(&holder, cx));
            two.render(cx);
            assert!(two.act(cx, |view, cx| view.query().read(cx).awaiting_risk_confirmation()), "{what}: 回来还在等确认");
            assert_eq!(two.label("west", "item", 1), "west-item-1", "{what}: 没有执行");
            two.done(cx);
        }
    }
}
