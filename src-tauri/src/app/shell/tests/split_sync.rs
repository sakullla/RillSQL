//! 每侧一套视图宿主：两侧共有的状态只有一份，改动、回执与后台整理都到得了另一侧，也只落在该落的一侧。

use super::split::{connection, workbench, Cx, Page};
use crate::app::shell::split::PaneSide;
use crate::transaction::TransactionState;

fn idle_transaction(view: &super::super::view::Workbench, connection: &str) -> bool {
    !view.transaction_busy() && view.services.connections.transaction_snapshot(connection).is_none_or(|snapshot| snapshot.state == TransactionState::Idle)
}

/// 一侧结束事务：另一侧同一条连接上的查询结果标为可能过期，别的连接不动；没提交的修改留着。
#[gpui_kit::test]
fn ending_a_transaction_marks_the_other_sides_results(cx: &mut gpui_kit::TestAppContext) {
    for same in [true, false] {
        for side in PaneSide::BOTH {
            let cx = &mut cx.new_app();
            let what = format!("{side:?} 同连接={same}");
            let two = workbench(cx, 1360.);
            let tabs = two.split(cx, Page::Query, Page::Query, same, side);
            let other = side.other();
            for at in PaneSide::BOTH {
                two.click_in(cx, at, "context-act-run");
                two.wait(cx, &what, |view, cx| !view.host_at(at).query.read(cx).busy() && !view.host_at(at).query.read(cx).cell(0, 1, cx).is_empty());
            }
            two.focus(cx, side);
            two.perform(cx, "tx-begin");
            two.wait(cx, &what, |view, _| !idle_transaction(view, connection(side, same)) && !view.transaction_busy());
            two.perform(cx, "tx-commit");
            two.wait(cx, &what, |view, _| idle_transaction(view, connection(side, same)));
            let stale = |cx: &mut Cx, at: PaneSide| {
                let tab = if at == PaneSide::Left { &tabs.0 } else { &tabs.1 };
                two.act(cx, |view, cx| view.host_at(at).query.read(cx).results_stale(tab))
            };
            assert!(stale(cx, side), "{what}: 自己这一侧");
            assert_eq!(stale(cx, other), same, "{what}: 另一侧只在同一条连接时标记");
            two.done(cx);
        }
    }
}
