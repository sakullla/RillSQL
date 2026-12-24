//! 表数据页的键盘不变量，与查询页同一条：没有弹层时，焦点一定在本帧画出来的控件上，并且按键有作用。
//! 起始焦点 × 动作逐格验证；每一格用一个新应用，原因见 `query_focus`。

use super::query_workspace::{click, frame, layout, press, Shell, SLOW_SQL};
use super::*;
use crate::app::views::grid::GridPane;
use crate::app::views::query::ResultLayout;

type Pane = gpui_kit::Entity<GridPane>;

const ACTIONS: [&str; 12] = [
    "收起详情", "展开详情", "展开筛选条", "收起筛选条", "清除筛选", "展开查找栏", "收起查找栏", "放弃修改", "打开预览", "取消预览", "筛到没有行", "切走再切回",
];

/// `wide` 有十列（够出现字段搜索）、三行，已打开并读完。
fn wide_table(cx: &mut gpui_kit::TestAppContext, width: f32) -> (gpui_kit::AnyWindowHandle, Shell, Pane, std::path::PathBuf) {
    let (window, view, dir) = sqlite_notes_workbench_sized(cx, false, width, 800.);
    exec_outside(
        &dir.join("items.sqlite"),
        "CREATE TABLE wide (id INTEGER PRIMARY KEY, name TEXT, born DATE, active BOOLEAN, a TEXT, b TEXT, c TEXT, d TEXT, e TEXT, note TEXT);
         INSERT INTO wide (id, name, born, active, note) VALUES (1, 'ann', '2026-01-02', 1, 'x'), (2, 'ben', NULL, 0, ''), (3, 'cat', '2026-03-04', 1, NULL)",
    );
    cx.update(crate::app::bind_keys);
    cx.update(|cx| crate::app::install_workbench_actions(cx, &view));
    cx.update(|cx| view.update(cx, |view, cx| view.perform("open-table:notes|笔记|main||wide|sqlite|dev", cx)));
    frame(cx, window);
    assert!(pump_until(cx, window, &view, |view, cx| view.table_pane(cx).is_some_and(|pane| !pane.read(cx).fetching() && pane.read(cx).loaded_len() == 3)), "读取没有落地");
    frame(cx, window);
    frame(cx, window);
    let pane = cx.update(|cx| view.read(cx).table_pane(cx)).unwrap();
    (window, view, pane, dir)
}

fn command(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell, pane: &Pane, id: &str) {
    cx.update(|cx| pane.update(cx, |pane, cx| {
        let _ = pane.command(id, cx);
    }));
    assert!(pump_until(cx, window, view, |_, cx| !pane.read(cx).fetching()));
    frame(cx, window);
    frame(cx, window);
}

fn on_screen(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell) -> bool {
    cx.update_window(window, |_, window, cx| view.read(cx).keyboard_on_screen(window)).unwrap()
}

fn shown(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, id: &'static str) -> bool {
    cx.update_window(window, |_, window, _| window.try_find(id).is_some()).unwrap()
}

fn previewing(cx: &mut gpui_kit::TestAppContext, pane: &Pane) -> bool {
    cx.update(|cx| pane.read(cx).preview_open())
}

fn in_grid(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, pane: &Pane) -> bool {
    cx.update_window(window, |_, window, cx| pane.read(cx).focus_handle().is_focused(window)).unwrap()
}

/// 焦点画在界面上，并且按键有看得见的作用。
fn assert_keyboard_works(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell, pane: &Pane, what: &str) {
    assert!(on_screen(cx, window, view), "{what}: 键盘所在的控件没有画出来");
    let cell = |cx: &mut gpui_kit::TestAppContext| cx.update(|cx| pane.read(cx).focus_cell());
    if in_grid(cx, window, pane) && cx.update(|cx| pane.read(cx).loaded_len() > 0) {
        let before = cell(cx);
        press(cx, window, "down");
        if cell(cx) == before {
            press(cx, window, "up");
        }
        assert_ne!(cell(cx), before, "{what}: 方向键移动当前格");
        return;
    }
    let focused = |cx: &mut gpui_kit::TestAppContext| cx.update_window(window, |_, window, cx| window.focused(cx).map(|focus| focus.downgrade())).unwrap();
    let before = focused(cx);
    press(cx, window, "tab");
    assert!(focused(cx) != before && on_screen(cx, window, view), "{what}: Tab 走到下一个控件");
}

/// 共享按钮自己持有焦点，测试看不到它的焦点绑定：从表格起按停靠点数走到。
/// `the_named_stops_are_the_named_buttons` 按下回车核对那一站确实是这个按钮。
const DISCARD_STOP: usize = 9;
const PREVIEW_STOP: usize = 10;
/// 宽窗口里工具与目标同一行，排在表格前面：从表格往回走。
const RECORD_TOGGLE_BACK: usize = 3;
/// 预览打开后从预览容器起。
const PREVIEW_CANCEL_STOP: usize = 2;

fn step_to(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, stop: usize) {
    for _ in 0..stop {
        cx.update_window(window, |_, window, cx| window.focus_next(cx)).unwrap();
        frame(cx, window);
    }
}

/// 只用键盘：停在按钮上按回车就是按那个按钮，不会变成编辑单元格，也不会替人确认写入。
#[gpui_kit::test]
fn the_named_stops_are_the_named_buttons(cx: &mut gpui_kit::TestAppContext) {
    for (stop, name) in [(RECORD_TOGGLE_BACK, "详情"), (DISCARD_STOP, "放弃"), (PREVIEW_STOP, "预览"), (PREVIEW_STOP, "预览里的取消")] {
        let cx = &mut cx.new_app();
        let (window, _view, pane, dir) = start(cx, "表格");
        if name == "详情" {
            super::query_workspace::step_back(cx, window, stop);
        } else {
            step_to(cx, window, stop);
        }
        press(cx, window, "enter");
        if name == "预览里的取消" {
            step_to(cx, window, PREVIEW_CANCEL_STOP);
            press(cx, window, "enter");
            assert!(!cx.update(|cx| pane.read(cx).committing()), "停在取消上按回车不写入");
        }
        let seen = (shown(cx, window, "grid-record"), shown(cx, window, "grid-staged-summary"), previewing(cx, &pane));
        let expected = match name {
            "详情" => (false, true, false),
            "放弃" => (true, false, false),
            "预览" => (true, true, true),
            _ => (true, true, false),
        };
        assert_eq!(seen, expected, "{name}（详情开着、有改动、预览开着）");
        close_window(cx, window);
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn start(cx: &mut gpui_kit::TestAppContext, from: &str) -> (gpui_kit::AnyWindowHandle, Shell, Pane, std::path::PathBuf) {
    let (window, view, pane, dir) = wide_table(cx, 1360.);
    cx.update(|cx| pane.update(cx, |pane, cx| {
        pane.choose_cell(1, 1);
        assert!(pane.stage_cell(1, 4, "改过"));
        pane.request_focus();
        cx.notify();
    }));
    frame(cx, window);
    frame(cx, window);
    match from {
        "查找框" => command(cx, window, &view, &pane, "grid-find-toggle"),
        "筛选值" => {
            cx.update(|cx| pane.update(cx, |pane, cx| {
                pane.with_session(|grid| grid.set_filter("name", "ne", "zed"));
                pane.apply_filters(cx).unwrap();
            }));
            assert!(pump_until(cx, window, &view, |_, cx| !pane.read(cx).fetching()));
            frame(cx, window);
            click(cx, window, "grid-filter-value-0");
        }
        "详情搜索" => click(cx, window, "grid-record-search"),
        "详情编辑" => {
            cx.update(|cx| pane.update(cx, |pane, cx| pane.record_field_press(1, cx)));
            frame(cx, window);
            frame(cx, window);
            assert!(shown(cx, window, "grid-record-input"), "前提：字段正在就地编辑");
        }
        "改动栏" => step_to(cx, window, DISCARD_STOP),
        "预览" => command(cx, window, &view, &pane, "grid-preview"),
        "工具栏" => super::query_workspace::step_back(cx, window, RECORD_TOGGLE_BACK),
        "表格" => assert!(in_grid(cx, window, &pane), "前提：键盘在表格里"),
        other => panic!("没有这个起点：{other}"),
    }
    assert!(on_screen(cx, window, &view), "前提：{from}画在界面上");
    (window, view, pane, dir)
}

/// 起始焦点各占一个用例，可以并行跑。
macro_rules! keyboard_survives_from {
    ($($name:ident => $from:literal),+ $(,)?) => {$(
        #[gpui_kit::test]
        fn $name(cx: &mut gpui_kit::TestAppContext) {
            every_action_keeps_the_keyboard(cx, $from);
        }
    )+};
}

keyboard_survives_from! {
    keyboard_survives_every_panel_from_the_grid => "表格",
    keyboard_survives_every_panel_from_find => "查找框",
    keyboard_survives_every_panel_from_a_filter => "筛选值",
    keyboard_survives_every_panel_from_field_search => "详情搜索",
    keyboard_survives_every_panel_from_a_field_editor => "详情编辑",
    keyboard_survives_every_panel_from_the_change_bar => "改动栏",
    keyboard_survives_every_panel_from_the_preview => "预览",
    keyboard_survives_every_panel_from_the_toolbar => "工具栏",
}

fn every_action_keeps_the_keyboard(cx: &mut gpui_kit::TestAppContext, from: &str) {
    for action in ACTIONS {
        let what = format!("{from} × {action}");
        let cx = &mut cx.new_app();
        let (window, view, pane, dir) = start(cx, from);
        match action {
            "收起详情" => {
                command(cx, window, &view, &pane, "grid-record-close");
                assert!(!shown(cx, window, "grid-record"), "{what}");
            }
            "展开详情" => {
                command(cx, window, &view, &pane, "grid-record-close");
                command(cx, window, &view, &pane, "grid-record-toggle");
                assert!(shown(cx, window, "grid-record"), "{what}");
            }
            "展开筛选条" | "收起筛选条" => {
                let open = cx.update(|cx| pane.read(cx).filters_shown());
                if open != (action == "收起筛选条") {
                    command(cx, window, &view, &pane, "grid-filter-toggle");
                }
                command(cx, window, &view, &pane, "grid-filter-toggle");
                // 新开的筛选条带着字段选择器：它自己管键盘，Esc 收起后回到页面上。
                press(cx, window, "escape");
                let open = cx.update(|cx| pane.read(cx).filters_shown());
                assert_eq!(open, action == "展开筛选条", "{what}");
            }
            "清除筛选" => command(cx, window, &view, &pane, "grid-filter-clear"),
            "展开查找栏" | "收起查找栏" => {
                let open = shown(cx, window, "grid-find-bar");
                if open != (action == "收起查找栏") {
                    command(cx, window, &view, &pane, "grid-find-toggle");
                }
                command(cx, window, &view, &pane, "grid-find-toggle");
                assert_eq!(shown(cx, window, "grid-find-bar"), action == "展开查找栏", "{what}");
            }
            "放弃修改" => {
                command(cx, window, &view, &pane, "grid-discard");
                assert!(!shown(cx, window, "grid-staged-summary"), "{what}");
            }
            "打开预览" => {
                command(cx, window, &view, &pane, "grid-preview");
                assert!(previewing(cx, &pane), "{what}");
            }
            "取消预览" => {
                command(cx, window, &view, &pane, "grid-preview");
                press(cx, window, "escape");
                assert!(!previewing(cx, &pane), "{what}");
                assert!(in_grid(cx, window, &pane), "{what}: 关掉预览回到表格");
            }
            "筛到没有行" => {
                cx.update(|cx| pane.update(cx, |pane, cx| {
                    pane.with_session(|grid| grid.set_filter("name", "eq", "nobody"));
                    pane.apply_filters(cx).unwrap();
                }));
                assert!(pump_until(cx, window, &view, |_, cx| !pane.read(cx).fetching() && pane.read(cx).loaded_len() == 0), "{what}");
                frame(cx, window);
                frame(cx, window);
            }
            _ => {
                let home = cx.update(|cx| view.read(cx).model.active_tab.clone());
                cx.update(|cx| view.update(cx, |view, cx| view.perform("open-table:notes|笔记|main||item|sqlite|dev", cx)));
                assert!(pump_until(cx, window, &view, |view, cx| view.active_table_pane(cx).is_some_and(|pane| !pane.read(cx).fetching())), "{what}");
                frame(cx, window);
                frame(cx, window);
                assert!(on_screen(cx, window, &view), "{what}: 另一张表上");
                cx.update(|cx| view.update(cx, |view, cx| {
                    view.model.active_tab = home;
                    cx.notify();
                }));
                frame(cx, window);
                frame(cx, window);
                frame(cx, window);
            }
        }
        if previewing(cx, &pane) {
            assert!(on_screen(cx, window, &view), "{what}: 预览打开时键盘在预览里");
            press(cx, window, "escape");
        }
        assert_keyboard_works(cx, window, &view, &pane, &what);
        close_window(cx, window);
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// 宽窗口默认开着详情；关掉以后别的表、查询结果都照做，写进会话的是这次选择。
#[gpui_kit::test]
fn the_details_choice_is_shared_and_saved(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, pane, dir) = wide_table(cx, 1360.);
    assert!(shown(cx, window, "grid-record"), "宽窗口默认打开");
    assert_eq!(cx.update(|cx| view.read(cx).model.settings.record_panel), None, "默认打开不算用户的选择");
    click(cx, window, "grid-record-close");
    frame(cx, window);
    assert_eq!(cx.update(|cx| view.read(cx).model.settings.to_settings().record_panel), Some(false));
    cx.update(|cx| view.update(cx, |view, cx| view.perform("open-table:notes|笔记|main||item|sqlite|dev", cx)));
    assert!(pump_until(cx, window, &view, |view, cx| view.active_table_pane(cx).is_some_and(|other| other != pane && !other.read(cx).fetching())));
    frame(cx, window);
    frame(cx, window);
    assert!(!cx.update(|cx| view.read(cx).active_table_pane(cx).unwrap().read(cx).record_shown()), "新开的表照上次的选择");
    let _ = std::fs::remove_dir_all(dir);
}

/// 窄窗口默认收起；打开时浮在表格上，Esc 收起，也不改动宽窗口里的选择。
#[gpui_kit::test]
fn narrow_windows_float_the_details_on_demand(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, _pane, dir) = wide_table(cx, 640.);
    assert!(!shown(cx, window, "grid-record"), "窄窗口默认收起");
    let body = cx.update_window(window, |_, window, _| window.find("grid-body").bounds()).unwrap();
    click(cx, window, "grid-record-toggle");
    let panel = cx.update_window(window, |_, window, _| window.find("grid-record").bounds()).unwrap();
    assert!(panel.right() <= body.right() + gpui_kit::px(0.5) && panel.left() > body.left(), "不越界，左边还看得到表格");
    press(cx, window, "escape");
    assert!(!shown(cx, window, "grid-record"));
    assert_eq!(cx.update(|cx| view.read(cx).model.settings.record_panel), None);
    let _ = std::fs::remove_dir_all(dir);
}

/// 查找、筛选、列与导出就在结果标题条里；窄了收进菜单，同样能用。
#[gpui_kit::test]
fn result_tools_live_in_the_results_head(cx: &mut gpui_kit::TestAppContext) {
    for width in [1360., 640.] {
        let cx = &mut cx.new_app();
        let (window, view, dir) = sqlite_notes_workbench_sized(cx, false, width, 800.);
        cx.update(|cx| view.update(cx, |view, cx| {
            view.model.open_bound_query("SELECT id FROM item".into(), Some("notes".into()), Some("笔记".into()), Some("main".into()), Some("sqlite".into()));
            view.settle(cx);
            view.plant_query_result(vec!["id".into()], vec![vec!["1".into()], vec!["2".into()]], cx);
        }));
        for _ in 0..3 {
            frame(cx, window);
        }
        assert!(!shown(cx, window, "grid-tools"), "{width}: 不单独占一行");
        // 标题条里常驻筛选与导出；查找、列、详情在“更多”里，窄窗口全部进“更多”。
        let tools = ["grid-filter-add", "grid-export-menu"];
        for id in ["grid-find-toggle", "grid-columns-manage", "grid-record-toggle"] {
            assert!(!shown(cx, window, id), "{width}: {id} 不占标题条");
        }
        if width > 1000. {
            cx.update_window(window, |_, window, _| {
                let head = window.find("query-results-head").bounds();
                for id in tools {
                    assert!(inside_bounds(window.find(id).bounds(), head), "{id} 在标题条里");
                }
            })
            .unwrap();
        } else {
            for id in tools {
                assert!(!shown(cx, window, id), "{id} 收进菜单");
            }
        }
        click(cx, window, "query-results-more");
        for id in ["grid-find-toggle", "grid-columns-open", "grid-record-toggle"] {
            assert!(shown(cx, window, id), "{width}: 菜单里有 {id}");
        }
        assert_eq!(shown(cx, window, "grid-export"), width < 1000., "导出只在标题条放不下时进菜单");
        click(cx, window, "grid-find-toggle");
        assert!(shown(cx, window, "grid-find-bar"), "{width}: 查找可用");
        close_window(cx, window);
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// 全屏看诊断时按 Esc：先退出全屏，键盘还在诊断里；再按一次才回编辑器。
#[gpui_kit::test]
fn escape_in_a_maximized_diagnostic_leaves_full_screen_first(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = super::query_workspace::keyboard_query(cx, "SELECT * FROM missing_table");
    press(cx, window, "secondary-enter");
    assert!(pump_until(cx, window, &view, |view, cx| view.query().read(cx).run_count() > 0 && !view.query().read(cx).busy()));
    frame(cx, window);
    let act = |cx: &mut gpui_kit::TestAppContext, id: &str| {
        cx.update(|cx| view.update(cx, |view, cx| view.perform(id, cx)));
        frame(cx, window);
        frame(cx, window);
    };
    act(cx, "query-view:diagnostic");
    act(cx, "result-maximize");
    let at = |cx: &mut gpui_kit::TestAppContext| cx.update_window(window, |_, window, cx| view.read(cx).query().read(cx).keyboard_spot(window, cx)).unwrap();
    assert_eq!((cx.update(|cx| layout(&view, cx)), at(cx)), (ResultLayout::Maximized, "诊断"), "前提");
    press(cx, window, "escape");
    assert_eq!((cx.update(|cx| layout(&view, cx)), at(cx)), (ResultLayout::Normal, "诊断"));
    press(cx, window, "escape");
    assert_eq!(at(cx), "编辑器");
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

/// 从结果表格执行较慢的语句：执行期间键盘停在画出来的结果区容器上，结束后落到结果内容。
#[gpui_kit::test]
fn a_slow_run_from_the_grid_parks_the_keyboard_in_the_results(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = super::query_workspace::keyboard_query(cx, SLOW_SQL);
    cx.update(|cx| view.update(cx, |view, cx| view.plant_query_result(vec!["id".into()], vec![vec!["1".into()]], cx)));
    frame(cx, window);
    press(cx, window, "f6");
    let at = |cx: &mut gpui_kit::TestAppContext| cx.update_window(window, |_, window, cx| view.read(cx).query().read(cx).keyboard_spot(window, cx)).unwrap();
    assert_eq!(at(cx), "表格", "前提");
    press(cx, window, "secondary-enter");
    frame(cx, window);
    frame(cx, window);
    assert!(cx.update(|cx| view.read(cx).query().read(cx).busy()), "前提：仍在执行");
    assert!(on_screen(cx, window, &view), "执行期间键盘画在界面上");
    let results = cx.update(|cx| view.read(cx).query().read(cx).results_focus_handle());
    assert!(cx.update_window(window, |_, window, cx| results.contains_focused(window, cx)).unwrap(), "停在结果区里");
    cx.update(|cx| view.update(cx, |view, cx| view.perform("request-cancel", cx)));
    assert!(pump_until(cx, window, &view, |view, cx| !view.query().read(cx).busy()));
    frame(cx, window);
    frame(cx, window);
    frame(cx, window);
    assert!(on_screen(cx, window, &view));
    assert_ne!(at(cx), "其他", "结束后落到结果内容，不停在容器上");
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

/// 数据库拒绝其中一条：修改都还在，当前格停在出错的那一格，改动条仍可再次预览。
#[gpui_kit::test]
fn a_rejected_change_stays_and_becomes_the_current_cell(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, _pane, dir) = wide_table(cx, 1360.);
    exec_outside(
        &dir.join("items.sqlite"),
        "CREATE TABLE stock (id INTEGER PRIMARY KEY, label TEXT, amount INTEGER CHECK (amount < 10)); INSERT INTO stock VALUES (1, 'a', 1), (2, 'b', 2), (3, 'c', 3)",
    );
    cx.update(|cx| view.update(cx, |view, cx| view.perform("open-table:notes|笔记|main||stock|sqlite|dev", cx)));
    assert!(pump_until(cx, window, &view, |view, cx| view.active_table_pane(cx).is_some_and(|pane| !pane.read(cx).fetching() && pane.read(cx).loaded_len() == 3)));
    let pane = cx.update(|cx| view.read(cx).active_table_pane(cx)).unwrap();
    cx.update(|cx| pane.update(cx, |pane, _| {
        assert!(pane.stage_cell(2, 2, "50"));
        pane.choose_cell(0, 1);
    }));
    command(cx, window, &view, &pane, "grid-preview");
    assert!(previewing(cx, &pane));
    press(cx, window, "enter");
    assert!(pump_until(cx, window, &view, |_, cx| !pane.read(cx).committing() && !pane.read(cx).fetching()));
    frame(cx, window);
    assert_eq!(cx.update(|cx| pane.read(cx).focus_cell()), Some((2, 2)));
    assert!(previewing(cx, &pane), "预览留着，写明原因");
    press(cx, window, "escape");
    assert!(shown(cx, window, "grid-staged-summary"), "修改保留");
    assert!(in_grid(cx, window, &pane));
    assert_eq!(cx.update(|cx| pane.read(cx).focus_cell()), Some((2, 2)));
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

/// 表数据页的工具：宽窗口与目标同一行，放不下时在表格上方单独一行；两种摆法都不重叠、不出界，按钮只有一份。
#[gpui_kit::test]
fn table_tools_share_the_target_row_when_there_is_room(cx: &mut gpui_kit::TestAppContext) {
    for (width, together) in [(1360., true), (900., false), (640., false)] {
        let cx = &mut cx.new_app();
        let (window, _view, _pane, dir) = wide_table(cx, width);
        frame(cx, window);
        assert_eq!(!shown(cx, window, "grid-tools"), together, "{width}: 单独的工具行");
        cx.update_window(window, |_, window, _| {
            let bar = window.find("context-bar").bounds();
            let mut right = f32::from(bar.left());
            for id in ["grid-find-toggle", "grid-filter-add", "grid-columns-manage", "grid-insert", "grid-record-toggle"] {
                let bounds = window.find(id).bounds();
                assert_eq!(inside_bounds(bounds, bar), together, "{width}: {id} 与目标同一行");
                assert!(f32::from(bounds.left()) >= right - 0.5, "{width}: {id} 不与前一个重叠");
                right = f32::from(bounds.right());
            }
            assert!(right <= width + 0.5, "{width}: 工具不出界");
        })
        .unwrap();
        close_window(cx, window);
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// 变更预览打开时，与目标同一行的表格工具也挡在遮罩后面：点不到，关掉预览才恢复。
#[gpui_kit::test]
fn table_tools_in_the_target_row_are_blocked_while_the_preview_is_open(cx: &mut gpui_kit::TestAppContext) {
    let (window, _view, pane, dir) = start(cx, "预览");
    assert!(previewing(cx, &pane), "前提：预览打开");
    let rows = |cx: &mut gpui_kit::TestAppContext| cx.update(|cx| pane.read(cx).loaded_len());
    let before = rows(cx);
    for id in ["grid-insert", "grid-filter-add", "grid-record-toggle"] {
        let at = cx.update_window(window, |_, window, _| window.find(id).bounds().center()).unwrap();
        let mut visual = gpui_kit::VisualTestContext::from_window(window, cx);
        visual.simulate_click(at, gpui_kit::Modifiers::default());
        frame(cx, window);
    }
    assert_eq!(rows(cx), before, "没有插入行");
    assert!(previewing(cx, &pane) && shown(cx, window, "grid-record"), "预览与详情都没变");
    cx.update(|cx| pane.update(cx, |pane, cx| pane.cancel_preview(cx)));
    frame(cx, window);
    frame(cx, window);
    assert!(!previewing(cx, &pane), "预览已关闭");
    click(cx, window, "grid-insert");
    assert_eq!(rows(cx), before + 1, "关掉预览后可以插入");
    close_window(cx, window);
    let _ = std::fs::remove_dir_all(dir);
}

/// 单元格展开编辑打开时，两种摆法的表格工具都挡在遮罩后面：点不到，关掉才恢复。
#[gpui_kit::test]
fn table_tools_are_blocked_while_a_cell_is_expanded(cx: &mut gpui_kit::TestAppContext) {
    for width in [1360., 900.] {
        let cx = &mut cx.new_app();
        let (window, _view, pane, dir) = wide_table(cx, width);
        cx.update(|cx| pane.update(cx, |pane, cx| {
            pane.choose_cell(1, 1);
            pane.request_focus();
            cx.notify();
        }));
        frame(cx, window);
        frame(cx, window);
        press(cx, window, "enter");
        press(cx, window, "shift-enter");
        assert!(shown(cx, window, "grid-expand"), "{width}: 前提：展开编辑已打开");
        let state = |cx: &mut gpui_kit::TestAppContext| cx.update(|cx| (pane.read(cx).loaded_len(), pane.read(cx).uncommitted(), pane.read(cx).find_open(), pane.read(cx).filters_shown()));
        let before = state(cx);
        for id in ["grid-insert", "mark-delete", "grid-filter-add", "grid-find-toggle"] {
            let at = cx.update_window(window, |_, window, _| window.try_find(id).map(|item| item.bounds().center())).unwrap();
            let Some(at) = at else { continue };
            let mut visual = gpui_kit::VisualTestContext::from_window(window, cx);
            visual.simulate_click(at, gpui_kit::Modifiers::default());
            frame(cx, window);
            assert_eq!(state(cx), before, "{width}: {id} 点不到");
        }
        assert!(shown(cx, window, "grid-expand"), "{width}: 展开编辑还开着");
        assert!(!shown(cx, window, "grid-find-input") && !shown(cx, window, "grid-filter-bar"), "{width}: 查找与筛选没有打开");
        click(cx, window, "grid-expand-cancel");
        assert!(!shown(cx, window, "grid-expand"), "{width}: 已关闭");
        click(cx, window, "grid-insert");
        assert_eq!(state(cx).0, before.0 + 1, "{width}: 关掉之后可以插入");
        close_window(cx, window);
        let _ = std::fs::remove_dir_all(dir);
    }
}
