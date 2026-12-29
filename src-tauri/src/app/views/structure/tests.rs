use super::*;
use crate::ddl::{Column, DdlEngine, Snapshot};

fn column(name: &str, type_name: &str, primary: bool) -> Column {
    Column {
        name: name.to_owned(),
        type_name: type_name.to_owned(),
        nullable: !primary,
        default_sql: None,
        primary,
        auto: false,
        generated: false,
        default_constraint: None,
    }
}

fn target(engine: &str, table: &str) -> GridTarget {
    GridTarget {
        connection_id: "notes".into(),
        connection_name: "笔记".into(),
        database: "app".into(),
        schema: "public".into(),
        table: table.into(),
        engine: engine.into(),
        environment: "dev".into(),
    }
}

#[test]
fn production_danger_needs_the_object_name_and_a_failed_note_keeps_the_draft() {
    let mut session = StructureSession::new(target("sqlite", "customers"));
    session.target.environment = "prod".into();
    session.section = Section::Danger;
    assert!(!session.danger_name_ok());
    session.danger_name = "customers".into();
    assert!(session.danger_name_ok());
    session.danger_name = "other".into();
    assert!(!session.danger_name_ok());

    let dir = std::env::temp_dir().join(format!("rillsql-structure-keep-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let services = std::sync::Arc::new(crate::application::AppServices::new(std::sync::Arc::new(
        crate::connections::Service::new_for_test(dir.join("connections.sqlite")),
    )));
    let mut pane = StructurePane::new(services);
    pane.begin_create(target("sqlite", "customers"));
    assert_eq!(pane.session.mode, StructureMode::Create);
    assert_eq!(pane.session.kept_columns[0].name, "id");
    pane.type_into("table_name", "notes");
    pane.type_into("column_name", "nickname");
    pane.session.note = Note::raw("生成计划失败".into());
    assert_eq!(pane.session.table_name, "notes");
    assert_eq!(pane.session.column_name, "nickname");
    assert_eq!(pane.session.kept_columns[0].name, "id");
    match pane.session.action() {
        Action::CreateTable { name, columns, .. } => {
            assert_eq!(name, "notes");
            assert!(columns.iter().any(|column| column.name == "nickname"));
        }
        other => panic!("{other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn snapshot_with(columns: usize) -> Snapshot {
    let mut snapshot = Snapshot::bare(DdlEngine::Postgres, "app", "public", "orders");
    snapshot.kind = "table".into();
    for index in 0..columns {
        snapshot.columns.push(column(&format!("col_{index}"), if index == 0 { "bigint" } else { "integer" }, index == 0));
    }
    snapshot
}

fn offline_target(table: &str) -> GridTarget {
    GridTarget {
        connection_id: String::new(),
        connection_name: String::new(),
        database: "app".into(),
        schema: "public".into(),
        table: table.into(),
        engine: "postgres".into(),
        environment: "dev".into(),
    }
}

fn pane_with_snapshot(services: std::sync::Arc<crate::application::AppServices>, columns: usize) -> StructurePane {
    let mut pane = StructurePane::new(services);
    pane.bind(offline_target("orders"));
    let snapshot = snapshot_with(columns);
    pane.session.object_kind = snapshot.kind.clone();
    pane.session.kept_columns = column_drafts(&snapshot);
    pane.session.index_columns.clear();
    pane.drafts_ready = true;
    pane.snapshot = Some(snapshot);
    pane
}

fn offline_services(name: &str) -> (std::sync::Arc<crate::application::AppServices>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("rillsql-structure-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let services = std::sync::Arc::new(crate::application::AppServices::new(std::sync::Arc::new(
        crate::connections::Service::new_for_test(dir.join("connections.sqlite")),
    )));
    (services, dir)
}

#[test]
fn structure_lists_share_one_row_height_and_fit_the_narrowest_window() {
    for metrics in [kit::Metrics::compact(), kit::Metrics::standard(), kit::Metrics::relaxed()] {
        let spec = TableSpec::of(metrics, metrics.page_pad);
        assert_eq!(spec.row_h, metrics.grid_row_h(), "行高与表数据相同");
        assert_eq!(spec.pad_x, metrics.page_pad, "首列文字与页头对齐");
        for section in [Section::Columns, Section::Indexes, Section::ForeignKeys] {
            let columns = table_columns(section);
            assert!(columns.len() >= 3, "{section:?} 至少要能显示标识、内容与状态列");
            let total: f32 = columns.iter().map(|column| column.min_w).sum();
            let available = 640. - 2. * spec.pad_x;
            assert!(total <= available, "{section:?}: 最小列宽之和 {total} 超过 640 宽可用的 {available}");
            assert!(columns.iter().all(|column| column.weight > 0.), "{section:?}: 每列都要能伸缩");
        }
    }
    assert_ne!(TableSpec::of(kit::Metrics::compact(), 0.).row_h, TableSpec::of(kit::Metrics::standard(), 0.).row_h);
}

#[test]
fn production_warning_name_gates_the_confirm_button() {
    let mut session = StructureSession::new(target("postgres", "orders"));
    session.target.environment = "prod".into();
    session.section = Section::Danger;
    session.arm_fixture(&snapshot_with(1));
    assert!(session.confirm_blocked(), "生产环境未输入对象名时确认必须禁用");
    assert!(session.preview_dangerous());
    session.danger_name = "orders".into();
    assert!(!session.confirm_blocked());
    session.section = Section::Columns;
    assert!(!session.confirm_blocked(), "非危险页签不受对象名约束");
    assert_eq!(session.object_label(), "orders");

    session.mode = StructureMode::Create;
    session.table_name = "notes".into();
    assert_eq!(session.object_label(), "notes", "新建表确认层标题用输入的表名");
}

/// 字段筛选与“仅看已改”在大表上过滤显示，无命中时提供一键清除恢复。
#[gpui_kit::test]
fn column_filter_and_only_changed_narrow_large_tables_and_recover(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::AppContext as _;
    use gpui_kit::test::TestWindowExt;
    let (services, dir) = offline_services("col-filter");
    cx.update(gpui_kit::init);
    let (window, pane) = cx.update(|cx| {
        let bounds = gpui_kit::Bounds {
            origin: gpui_kit::Point::default(),
            size: gpui_kit::size(gpui_kit::px(1100.), gpui_kit::px(800.)),
        };
        gpui_kit::open_window(
            gpui_kit::WindowOptions { window_bounds: Some(gpui_kit::WindowBounds::Windowed(bounds)), ..Default::default() },
            cx,
            |_window, cx| {
                cx.new(|_| {
                    let mut pane = pane_with_snapshot(services.clone(), 12);
                    pane.session.kept_columns[5].name = "shipping_postal_code".into();
                    pane
                })
            },
        )
        .expect("structure pane")
    });

    // 按关键字筛选：只渲染命中的第 5 列（保持原始索引 id）。
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_column_filter("postal".into());
            cx.notify();
        })
    });
    let (hit_visible, other_visible) = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            (
                window.try_find("structure-row-columns-5").is_some(),
                window.try_find("structure-row-columns-0").is_some(),
            )
        })
        .unwrap();
    assert!(hit_visible && !other_visible, "筛选只留下匹配列且保留原始行下标");

    // 无命中：显示 no-match-state 与清除筛选按钮，点击恢复全部列。
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_column_filter("nonexistent_xyz".into());
            cx.notify();
        })
    });
    let no_match = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.try_find("no-match-state").is_some()
        })
        .unwrap();
    assert!(no_match, "筛选无命中显示无命中空态");
    cx.update_window(window, |_, window, cx| {
        window.click("structure-clear-col-filter", cx);
        window.render_frame(cx);
    })
    .unwrap();
    let recovered = cx
        .update_window(window, |_, window, _| window.try_find("structure-row-columns-0").is_some())
        .unwrap();
    assert!(recovered, "清除筛选后恢复全部字段");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn primary_columns_cannot_be_marked_for_drop_but_existing_marks_are_reversible() {
    let (services, dir) = offline_services("primary-drop");
    let mut pane = pane_with_snapshot(services, 3);
    let column = &pane.session.kept_columns[0];
    let menu = pane.column_menu_entries(0, column, ColumnChange::Clean, false);
    let drop_action = menu.iter().find(|entry| entry.id == "edit-drop-col-0").unwrap();
    assert!(drop_action.disabled && drop_action.reason.is_some());
    pane.toggle_column(0, "drop");
    assert!(!pane.session.kept_columns[0].dropped);
    pane.session.kept_columns[0].dropped = true;
    assert!(pane.drop_block(&pane.session.kept_columns[0], false).is_none());
    pane.toggle_column(0, "drop");
    assert!(!pane.session.kept_columns[0].dropped);
    pane.toggle_column(1, "drop");
    assert!(pane.session.kept_columns[1].dropped);
    let _ = std::fs::remove_dir_all(dir);
}

#[gpui_kit::test]
fn adding_columns_reveals_and_focuses_the_new_virtual_row_under_a_filter(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::AppContext as _;
    use gpui_kit::test::TestWindowExt;
    let (services, dir) = offline_services("reveal-added");
    cx.update(gpui_kit::init);
    let (window, pane) = cx.update(|cx| {
        let bounds = gpui_kit::Bounds {
            origin: gpui_kit::Point::default(),
            size: gpui_kit::size(gpui_kit::px(900.), gpui_kit::px(580.)),
        };
        gpui_kit::open_window(
            gpui_kit::WindowOptions { window_bounds: Some(gpui_kit::WindowBounds::Windowed(bounds)), ..Default::default() },
            cx,
            |_, cx| cx.new(|_| pane_with_snapshot(services, 90)),
        ).unwrap()
    });
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, cx| {
            pane.set_column_filter("no-match".into());
            cx.notify();
        });
        window.render_frame(cx);
        window.click("structure-add-column-top", cx);
        for _ in 0..3 {
            window.render_frame(cx);
        }
        assert!(pane.read(cx).column_filter().is_empty());
        assert_eq!(pane.read(cx).editing_row(), Some(90));
        assert!(window.find("structure-draft-10090").visible());
        assert!(pane.read(cx).draft_fields.is_focused(10_090, window, cx));
        pane.update(cx, |pane, cx| {
            pane.set_column_filter("no-match".into());
            let id = pane.available_templates()[0].id.clone();
            let (added, _) = pane.apply_template(&id);
            assert!(!added.is_empty());
            assert_eq!(pane.editing_row(), Some(91));
            assert!(pane.column_filter().is_empty());
            pane.set_column_filter("keep-this".into());
            let (added, _) = pane.apply_template(&id);
            assert!(added.is_empty());
            assert_eq!(pane.column_filter(), "keep-this");
            cx.notify();
        });
    }).unwrap();
    let _ = std::fs::remove_dir_all(dir);
}
