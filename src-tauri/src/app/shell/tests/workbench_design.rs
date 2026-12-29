use super::*;

#[gpui_kit::test]
fn first_run_engine_buttons_open_an_unmodified_form_without_connecting(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rillsql-welcome-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (window, view) = open_workbench(cx, services_at(&dir), false);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.model.connections.loaded = true;
            cx.notify();
        });
        for engine in crate::app::views::connections::engines() {
            window.render_frame(cx);
            let id = gpui_kit::SharedString::from(format!("welcome-engine-{}", engine.as_str()));
            assert!(window.find(id.clone()).visible());
            window.click(id, cx);
            window.render_frame(cx);
            let model = &view.read(cx).model;
            assert!(model.conn_modal.open);
            assert_eq!(model.connections.editor.as_ref().unwrap().engine, engine);
            assert!(!model.conn_dirty());
            assert!(model.pending.is_empty());
            view.update(cx, |view, cx| view.perform("conn-cancel", cx));
            assert!(!view.read(cx).model.conn_modal.open);
        }
    }).unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[gpui_kit::test]
fn explorer_actions_stay_visible_at_the_end_of_a_long_list(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rillsql-explorer-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (window, view) = open_workbench_sized(cx, services_at(&dir), false, 1100., 620.);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.model.connections.loaded = true;
            view.model.connections.rows = (0..90).map(|n| {
                let name = format!("demo-{n:02}");
                record_for(&name, &name, Engine::Sqlite)
            }).collect();
            cx.notify();
        });
        window.render_frame(cx);
        window.render_frame(cx);
        let before = window.find("explorer-actions").bounds();
        window.scroll("explorer-list", gpui_kit::ScrollDelta::Pixels(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(-4500.))), cx);
        window.render_frame(cx);
        assert!(window.find("side-demo-89").visible());
        assert_eq!(window.find("explorer-actions").bounds(), before);
        window.click("explorer-filter-toggle", cx);
        window.render_frame(cx);
        assert!(window.find("explorer-tree-filter").visible());
    }).unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[gpui_kit::test]
fn sidebar_filters_match_before_limiting_and_enter_only_loads_the_visible_sql(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rillsql-quick-search-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (window, view) = open_workbench_sized(cx, services_at(&dir), false, 1200., 720.);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.model.connections.loaded = true;
            view.model.history.runs = (0..65).map(|i| history_run(&format!("run-{i}"), &format!("SELECT {i}"), "demo", "ok")).collect();
            view.model.history.saved = vec![saved_query_row("s1", "Monthly totals", "SELECT sum(amount) FROM orders")];
            view.model.history.set_filter_text("unrelated".into());
            cx.notify();
        });
        window.render_frame(cx);
        window.click("sidebar-tab-history", cx);
        window.render_frame(cx);
        window.click("field-RunQuickFilter", cx);
        window.input("64 DEMO", cx);
    }).unwrap();
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("sidebar-run-run-64").visible());
        assert!(window.try_find("sidebar-run-run-0").is_none());
        window.click("sidebar-tab-queries", cx);
        window.render_frame(cx);
        window.click("field-SavedQuickFilter", cx);
        window.input("no-match", cx);
    }).unwrap();
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("sidebar-quick-empty").visible());
        window.press("enter", cx);
        assert_eq!(view.read(cx).model.loads, 0);
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.find("sidebar-saved-s1").visible());
        window.click("sidebar-tab-history", cx);
        window.render_frame(cx);
        assert!(window.find("sidebar-run-run-64").visible());
        window.click("field-RunQuickFilter", cx);
        window.press("enter", cx);
        window.render_frame(cx);
        let model = &view.read(cx).model;
        assert_eq!(model.active_tab().map(|tab| tab.draft.as_str()), Some("SELECT 64"));
        assert_eq!(model.loads, 1);
        assert_eq!(model.executions, 0);
        assert_eq!(model.history.filter_text, "unrelated");
        assert!(!model.sidebar_search_active());
    }).unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[gpui_kit::test]
fn settings_tiles_and_status_actions_fit_when_the_sidebar_is_docked(cx: &mut gpui_kit::TestAppContext) {
    use crate::app::shell::update::UpdateStage;
    use crate::app::views::settings::SaveState;
    use crate::ui::kit::ThemePreset;
    let dir = std::env::temp_dir().join(format!("rillsql-settings-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    for width in [640., 820., 970., 1100., 1360.] {
        let (window, view) = open_workbench_sized(cx, services_at(&dir), false, width, 820.);
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.perform("settings", cx);
                view.model.shell.locale = crate::app::Locale::En;
                view.model.settings_save = SaveState::Failed { detail: "Demo failure".into() };
                view.model.update.stage = UpdateStage::Available;
                view.model.notice_key = Some("ui.status.ready");
                view.model.notice_detail = "A long notification ".repeat(20);
                cx.notify();
            });
            window.render_frame(cx);
            window.render_frame(cx);
            let status = window.find("status").bounds();
            let mut edge = status.left();
            for id in ["status-notice", "status-update", "status-settings-save", "status-help"] {
                let action = window.find(id);
                let rect = action.bounds();
                assert!(action.visible() && rect.left() >= edge && rect.right() <= status.right(), "{width} {id} {rect:?}");
                edge = rect.right();
            }
            let grid = window.find("settings-theme-presets").bounds();
            let tiles = ThemePreset::ALL.map(|preset| {
                let id = gpui_kit::SharedString::from(format!("editor-theme-set-{}", preset.code()));
                let rect = window.find(id).bounds();
                assert!(rect.left() >= grid.left() && rect.right() <= grid.right() && rect.bottom() <= grid.bottom(), "{width}: {rect:?}");
                rect
            });
            assert_eq!(tiles[0].top(), tiles[1].top());
            assert_eq!(tiles[2].top(), tiles[3].top());
            assert!(tiles.iter().all(|tile| (f32::from(tile.size.width - tiles[0].size.width)).abs() <= 1.));
        }).unwrap();
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn shrinking_a_working_editor_does_not_cover_it_or_forget_sidebar_preference() {
    let mut model = WorkbenchModel::new(Shell::default());
    model.set_width(1280);
    model.shortcuts.open_pref = Some(true);
    model.shell.sidebar_open = true;
    model.shell.focus = crate::app::FocusTarget::Editor;
    model.set_width(640);
    assert!(!model.sidebar_overlay_open());
    model.set_width(900);
    assert!(model.shell.sidebar_open);
    model.shell.focus = crate::app::FocusTarget::Sidebar;
    model.set_width(640);
    assert!(model.sidebar_overlay_open());
    model.set_width(1280);
    assert!(model.shell.sidebar_open);
}

#[test]
fn welcome_work_tab_respects_explicit_choices_even_when_empty() {
    use crate::app::views::welcome::WelcomeWorkTab;
    let mut model = WorkbenchModel::new(Shell::default());
    assert_eq!(model.welcome.effective_work_tab(false, true), WelcomeWorkTab::Saved);
    assert_eq!(model.welcome.effective_work_tab(true, false), WelcomeWorkTab::Recent);
    model.welcome.work_tab = Some(WelcomeWorkTab::Saved);
    assert_eq!(model.welcome.effective_work_tab(true, false), WelcomeWorkTab::Saved);
}

#[test]
fn overview_filter_keeps_selection_actions_and_sizes_in_sync() {
    use crate::app::views::overview::{OverviewLoad, OverviewTarget};
    use crate::catalog::{model::ObjectKind, StatRow};
    let mut model = WorkbenchModel::new(Shell::default());
    model.open_overview_preview(OverviewTarget::new("demo", "demo", "", "", Engine::Sqlite, "dev"));
    let state = model.active_overview_mut().unwrap();
    state.load = OverviewLoad::Ready;
    state.rows = [("orders", Some(20)), ("items", Some(30)), ("archive", None), ("empty", Some(0))]
        .map(|(name, size)| StatRow { size, ..StatRow::named(name, Some(ObjectKind::Table)) }).into();
    assert_eq!(state.sizes(&state.visible_indices()), (Some(50), 30));
    model.overview_command("overview-select:orders");
    model.overview_command("overview-select-toggle:items");
    model.set_overview_filter("ORD".into());
    let state = model.active_overview().unwrap();
    assert_eq!(state.sizes(&state.visible_indices()), (Some(20), 20));
    assert_eq!(state.selected.as_deref(), Some("orders"));
    model.set_overview_filter("archive".into());
    model.overview_command("overview-select:orders");
    model.overview_command("overview-activate-selected");
    model.overview_command("overview-activate:orders");
    let state = model.active_overview().unwrap();
    assert!(state.selected_rows().is_empty());
    assert_eq!(state.sizes(&state.visible_indices()), (None, 0));
    model.set_overview_filter("empty".into());
    let state = model.active_overview().unwrap();
    assert_eq!(state.sizes(&state.visible_indices()), (Some(0), 0));
    model.set_overview_filter(String::new());
    assert!(model.active_overview().unwrap().selected_rows().is_empty());
}

#[gpui_kit::test]
fn document_tab_picker_uses_the_current_collection_without_changing_identity(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rillsql-doc-tabs-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (window, view) = open_workbench(cx, services_at(&dir), false);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.model.connections.loaded = true;
            view.model.connections.rows.push(record_for("docs", "docs", Engine::Mongodb));
            view.perform("open-mongo:docs|docs|shop|customers", cx);
            view.settle(cx);
            let original = view.model.active_tab().unwrap().spec.clone();
            assert_eq!(view.tab_picker_items(cx)[0].label.as_ref(), "customers");
            view.mongo().update(cx, |pane, cx| {
                pane.plant_documents("demo", "orders", vec![]);
                cx.notify();
            });
            let items = view.tab_picker_items(cx);
            assert_eq!(items[0].label.as_ref(), "orders");
            assert_eq!(items[0].detail.as_deref(), Some("docs / demo"));
            assert_eq!(view.model.active_tab().unwrap().spec, original);
        });
        window.render_frame(cx);
    }).unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[gpui_kit::test]
fn overview_keyboard_and_sort_reveal_the_current_object_in_a_long_list(cx: &mut gpui_kit::TestAppContext) {
    use crate::app::views::overview::{OverviewLoad, OverviewTarget};
    use crate::catalog::{model::ObjectKind, StatRow};
    let dir = std::env::temp_dir().join(format!("rillsql-overview-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (window, view) = open_workbench_sized(cx, services_at(&dir), false, 760., 540.);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.model.connections.loaded = true;
            view.model.open_overview_preview(OverviewTarget::new("demo", "demo", "", "", Engine::Sqlite, "dev"));
            let state = view.model.active_overview_mut().unwrap();
            state.load = OverviewLoad::Ready;
            state.rows = (0..100).map(|index| StatRow {
                size: Some(index * 4096),
                ..StatRow::named(format!("orders_{index:02}"), Some(ObjectKind::Table))
            }).collect();
            cx.notify();
        });
        window.render_frame(cx);
        window.render_frame(cx);
        window.click("overview-row-0", cx);
        window.render_frame(cx);
        for _ in 0..23 {
            window.press("down", cx);
            window.render_frame(cx);
        }
        window.render_frame(cx);
        assert_eq!(view.read(cx).model.active_overview().unwrap().selected.as_deref(), Some("orders_23"));
        assert!(window.find("overview-row-23").visible());
        window.click("overview-sort-size", cx);
        window.render_frame(cx);
        window.render_frame(cx);
        let selected = window.find("overview-row-76");
        assert!(selected.visible());
        assert_eq!(selected.label(), Some("orders_23"));
        view.update(cx, |view, cx| {
            view.model.set_overview_filter("orders_99".into());
            cx.notify();
        });
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(view.read(cx).model.active_overview().unwrap().selected.is_none());
        assert_eq!(window.find("overview-row-0").label(), Some("orders_99"));
    }).unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[gpui_kit::test]
fn palette_leaves_room_for_results_and_shortcuts_at_minimum_height(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rillsql-small-palette-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (window, view) = open_workbench_sized(cx, services_at(&dir), false, 640., 420.);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.perform("locale-en", cx);
            view.perform("density-relaxed", cx);
            view.perform("command-palette", cx);
        });
        window.render_frame(cx);
        window.render_frame(cx);
        let panel = window.find("palette").bounds();
        assert!(panel.top() > gpui_kit::px(0.) && panel.bottom() < window.viewport_size().height);
        let list = window.find("palette-list").bounds();
        assert!(list.size.height > gpui_kit::px(145.));
        assert!(list.bottom() <= panel.bottom());
    }).unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[gpui_kit::test]
fn switching_connections_resets_the_detail_panel_but_preserves_normal_scrolling(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rillsql-connection-scroll-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (window, view) = open_workbench_sized(cx, services_at(&dir), false, 640., 420.);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.model.connections.loaded = true;
            view.model.connections.rows = ["demo-a", "demo-b"].map(|id| record_for(id, id, Engine::Postgres)).to_vec();
            view.model.connections.selected = Some("demo-a".into());
            view.perform("connections", cx);
        });
        window.render_frame(cx);
        window.render_frame(cx);
        window.scroll("conn-detail", gpui_kit::ScrollDelta::Pixels(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(-220.))), cx);
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(view.read(cx).conn_detail_scroll.offset().y < gpui_kit::px(0.));
        window.click("conn-row-demo-b", cx);
        window.render_frame(cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).model.connections.selected.as_deref(), Some("demo-b"));
        assert_eq!(view.read(cx).conn_detail_scroll.offset().y, gpui_kit::px(0.));
        assert!(window.find("conn-detail-open").visible());
    }).unwrap();
    let _ = std::fs::remove_dir_all(dir);
}
