//! 第三轮表格编辑回归（R1、R2）：编辑器内按键、复制不带表头、整行/越界粘贴成新增行、
//! 新增行的插入位置、焦点、横向跟随、整行标识与撤销、双击进编辑、放大编辑器。
//! 夹具只用通用名称（people / wide_orders）。

use super::session::{self, GridTarget};
use super::*;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{AnyWindowHandle, Bounds, Point, TestAppContext, VisualTestContext, WindowBounds, WindowOptions, size};

fn target(table: &str) -> GridTarget {
    GridTarget {
        connection_id: "demo".to_owned(),
        connection_name: "demo-uat".to_owned(),
        database: "shop".to_owned(),
        schema: String::new(),
        table: table.to_owned(),
        engine: "sqlite".to_owned(),
        environment: "dev".to_owned(),
    }
}

fn open(cx: &mut TestAppContext, width: f32, height: f32) -> (AnyWindowHandle, Entity<GridPane>) {
    let dir = std::env::temp_dir().join(format!("rillsql-grid-round3-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
    cx.update(gpui_kit::init);
    cx.update(|cx| {
        let bounds = Bounds { origin: Point::default(), size: size(px(width), px(height)) };
        gpui_kit::open_window(
            WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
            cx,
            |window, cx| cx.new(|cx| GridPane::new(services, window, cx)),
        )
        .expect("grid pane")
    })
}

/// people(id 自增主键, name, note)，三行。
fn plant_people(pane: &Entity<GridPane>, cx: &mut App) {
    pane.update(cx, |pane, cx| {
        pane.plant_writable(
            target("people"),
            vec![("id", "integer"), ("name", "text"), ("note", "text")],
            vec![vec![Some("1"), Some("甲"), Some("一")], vec![Some("2"), Some("乙"), Some("二")], vec![Some("3"), Some("丙"), Some("三")]],
            "id",
            cx,
        );
    });
}

/// people(id 自增主键, code 非空, note 可空)：新增行里 code 必填。
fn plant_required(pane: &Entity<GridPane>, cx: &mut App) {
    pane.update(cx, |pane, cx| {
        let columns = vec![
            session::column_of("id", "integer", true),
            crate::grid::Column { name: "code".into(), type_name: "varchar(8)".into(), nullable: false, ..crate::grid::Column::default() },
            crate::grid::Column { name: "note".into(), type_name: "text".into(), nullable: true, ..crate::grid::Column::default() },
        ];
        let schema = session::schema_from_parts("sqlite", "", "people", "table", columns, vec!["id".to_owned()]).unwrap();
        let rows = vec![session::GridRow {
            id: "1".into(),
            values: vec![Some("1".into()), Some("A1".into()), None],
            located: true,
            locator: vec![("id".into(), Some("1".into()))],
            inserted: false,
        }];
        pane.session.mode = GridMode::Table;
        pane.session.switch_target(target("people"));
        pane.session.load_local(columns_from_schema(&schema, true), rows, Some(1), Some(schema));
        pane.sync_table(cx);
    });
}

/// wide_orders：id 自增主键加 24 个文本列，一共 25 列。
fn plant_wide(pane: &Entity<GridPane>, cx: &mut App) {
    let names: Vec<String> = (1..=24).map(|index| format!("field_{index:02}")).collect();
    pane.update(cx, |pane, cx| {
        let mut columns = vec![("id", "integer")];
        columns.extend(names.iter().map(|name| (name.as_str(), "text")));
        let row: Vec<Option<&str>> = std::iter::once(Some("1")).chain(names.iter().map(|_| Some("value"))).collect();
        pane.plant_writable(target("wide_orders"), columns, vec![row], "id", cx);
    });
}

/// 选中一格进入编辑，并把输入框里的文字换成 `text`（光标在末尾）。
fn start_edit(window: AnyWindowHandle, pane: &Entity<GridPane>, row: usize, column: usize, text: &str, cx: &mut TestAppContext) {
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, cx| {
            pane.session.select(row, column, false);
            let _ = pane.command("edit-cell", cx);
        });
        window.render_frame(cx);
        let input = pane.read(cx).edit_input.clone();
        input.update(cx, |state, cx| state.set_value(text.to_owned(), window, cx));
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}

/// 新增行里用户显式设为 NULL 的格子：再进编辑、什么都不输就离开，NULL 暂存保留，不被当成“先不填”撤掉。
#[gpui_kit::test]
fn leaving_an_explicit_null_on_a_new_row_keeps_it(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, window, cx| {
        plant_required(&pane, cx);
        pane.update(cx, |pane, cx| {
            let _ = pane.command("grid-insert", cx);
            pane.cancel_edit();
            pane.session.select(0, 2, false);
            let _ = pane.command("grid-set-null", cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    let row_id = cx.update(|cx| pane.read(cx).session.row_id(0).map(str::to_owned).expect("新增行"));
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert!(pane.session.can_revert_cell(&row_id, 2), "note 显式暂存为 NULL");
        assert_eq!(pane.session.raw_value_of(&row_id, 2), Some(None));
    });
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, _| pane.apply_table_event(&TableEvent::DoubleClickedCell(0, 3)));
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update(|cx| assert_eq!(pane.read(cx).edit_target.as_ref().map(|target| target.column), Some(2)));
    cx.update_window(window, |_, window, cx| window.press("enter", cx)).unwrap();
    settle(cx);
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert!(!pane.editing(), "离开后编辑结束：{}", pane.notice);
        assert!(pane.session.can_revert_cell(&row_id, 2), "显式 NULL 的暂存仍在");
        assert_eq!(pane.session.raw_value_of(&row_id, 2), Some(None));
    });
}

fn settle(cx: &mut TestAppContext) {
    cx.run_until_parked();
}

fn clipboard(cx: &mut TestAppContext) -> Option<String> {
    cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
}

// ---------------------------------------------------------------- R1 编辑器内按键

/// 编辑中 ⌘C 只复制输入框里选中的文字；←/→ 在文字两端也不会跳到别的单元格。
#[gpui_kit::test]
fn editing_copy_takes_only_the_selected_text_and_arrows_stay_in_the_cell(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update(|cx| plant_people(&pane, cx));
    start_edit(window, &pane, 0, 2, "长文本内容", cx);
    cx.update(|cx| assert!(pane.read(cx).editing(), "进入编辑"));
    // 光标在末尾时按 →：输入框交还按键，但编辑格接住，不会移到下一格。
    cx.update_window(window, |_, window, cx| window.press("right", cx)).unwrap();
    settle(cx);
    cx.update(|cx| {
        assert!(pane.read(cx).editing(), "→ 在文字末尾不结束编辑");
        assert_eq!(pane.read(cx).session.focus_cell(), Some((0, 2)), "→ 不切换单元格");
    });
    // 选中最后两个字（Shift+←×2）后 ⌘C：剪贴板只有这两个字。
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("旧内容".to_owned())));
    cx.update_window(window, |_, window, cx| {
        window.press("shift-left", cx);
        window.press("shift-left", cx);
        window.press("secondary-c", cx);
    })
    .unwrap();
    settle(cx);
    assert_eq!(clipboard(cx).as_deref(), Some("内容"), "编辑中 ⌘C 只复制选中的文字");
    cx.update(|cx| assert!(pane.read(cx).editing(), "复制不结束编辑"));
    // 回到开头再按 ←：同样停在原格。Home/End 由输入框处理。
    cx.update_window(window, |_, window, cx| {
        window.press("home", cx);
        window.press("left", cx);
        window.press("left", cx);
    })
    .unwrap();
    settle(cx);
    cx.update(|cx| {
        assert!(pane.read(cx).editing(), "← 在文字开头不结束编辑");
        assert_eq!(pane.read(cx).session.focus_cell(), Some((0, 2)), "← 不切换单元格");
        assert_eq!(pane.read(cx).edit_value(cx), "长文本内容", "方向键没有改动文字");
    });
    // ⌘A 全选、⌘X 剪切归输入框。
    cx.update_window(window, |_, window, cx| {
        window.press("secondary-a", cx);
        window.press("secondary-x", cx);
    })
    .unwrap();
    settle(cx);
    assert_eq!(clipboard(cx).as_deref(), Some("长文本内容"));
    cx.update(|cx| {
        assert_eq!(pane.read(cx).edit_value(cx), "", "⌘X 剪走输入框里的文字");
        assert_eq!(pane.read(cx).session.selection_count(), 1, "⌘A 没有选中整张表");
    });
    // Tab 仍是“保存并到下一格”。
    cx.update_window(window, |_, window, cx| {
        window.input("新备注", cx);
        window.press("tab", cx);
    })
    .unwrap();
    settle(cx);
    cx.update(|cx| {
        assert_eq!(pane.read(cx).cell(0, 2), "新备注");
        assert_eq!(pane.read(cx).session.focus_cell(), Some((1, 0)), "末列 Tab 换到下一行首列");
    });
}

/// 编辑时不浮出快捷键提示面板，提示在状态区；NULL / 放大收在格子里的图标组。
#[gpui_kit::test]
fn editing_a_plain_cell_keeps_the_rows_below_uncovered(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, window, cx| {
        plant_people(&pane, cx);
        pane.update(cx, |pane, cx| {
            pane.session.select(0, 1, false);
            let _ = pane.command("edit-cell", cx);
        });
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(window.try_find("grid-edit-panel").is_none(), "普通文本列不浮出面板");
        assert!(window.try_find("grid-edit-hint").is_some(), "快捷键提示在状态区");
        assert!(window.try_find("grid-edit-null").is_some() && window.try_find("grid-edit-expand").is_some());
    })
    .unwrap();
    let mut visual = VisualTestContext::from_window(window, cx);
    let editing = visual.debug_bounds("grid-cell-0-2").expect("编辑中的格子");
    let below = visual.debug_bounds("grid-cell-1-2").expect("下一行同列");
    let actions = visual.debug_bounds("grid-edit-actions").expect("格内图标组");
    assert!(actions.bottom() <= editing.bottom() + px(0.5) && actions.top() >= editing.top() - px(0.5), "图标组在格子里面：{actions:?} {editing:?}");
    assert!(actions.bottom() <= below.top() + px(0.5), "下一行没有被遮挡");
    // 结束编辑后提示消失。
    visual.update(|window, cx| {
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.try_find("grid-edit-hint").is_none(), "编辑结束提示消失");
    });
}

/// 放大编辑器：可以换行、⌘F 打开编辑器自己的查找（不是网格的查找栏）、⌘A ⌘C 复制全部文字。
#[gpui_kit::test]
fn expanded_editor_supports_newlines_search_and_select_all(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update(|cx| plant_people(&pane, cx));
    start_edit(window, &pane, 0, 2, "第一行", cx);
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, cx| pane.expand_edit_to_viewer(window, cx));
        window.render_frame(cx);
        let editor = pane.read(cx).expand.as_ref().map(|expand| expand.viewer.read(cx).editor().clone()).expect("放大编辑器");
        editor.update(cx, |state, cx| state.focus(window, cx));
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update_window(window, |_, window, cx| {
        window.press("end", cx);
        window.press("enter", cx);
        window.input("第二行", cx);
    })
    .unwrap();
    settle(cx);
    let editor = cx.update(|cx| pane.read(cx).expand.as_ref().map(|expand| expand.viewer.read(cx).editor().clone()).expect("放大编辑器"));
    cx.update(|cx| assert_eq!(editor.read(cx).value().to_string(), "第一行\n第二行", "Enter 在放大编辑器里换行"));
    cx.update_window(window, |_, window, cx| {
        window.press("secondary-a", cx);
        window.press("secondary-c", cx);
    })
    .unwrap();
    settle(cx);
    assert_eq!(clipboard(cx).as_deref(), Some("第一行\n第二行"), "全选复制得到全部文字");
    cx.update_window(window, |_, window, cx| window.press("secondary-f", cx)).unwrap();
    settle(cx);
    cx.update(|cx| {
        assert!(editor.read(cx).search_session().open, "⌘F 打开放大编辑器里的查找");
        assert!(!pane.read(cx).find_open, "网格的查找栏不抢 ⌘F");
        assert!(pane.read(cx).expand.is_some(), "放大编辑器仍开着");
    });
}

// ---------------------------------------------------------------- R1 复制与粘贴

/// ⌘C 多格不带表头，⇧⌘C 带表头；单格都只复制值。
#[gpui_kit::test]
fn copy_has_no_header_by_default_and_shift_adds_it(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, window, cx| {
        plant_people(&pane, cx);
        window.render_frame(cx);
    })
    .unwrap();
    assert_eq!(grid_shortcut("c", true, false), Some("copy-region"));
    assert_eq!(grid_shortcut("c", true, true), Some("grid-copy-with-header"));
    assert_eq!(grid_shortcut_with("c", true, true, true), Some("copy-sql-value"));
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.session.select(0, 1, false);
            pane.session.select(1, 2, true);
            let _ = pane.command("copy-region", cx);
        })
    });
    assert_eq!(clipboard(cx).as_deref(), Some("甲\t一\n乙\t二"));
    cx.update(|cx| pane.update(cx, |pane, cx| pane.command("grid-copy-with-header", cx)));
    assert_eq!(clipboard(cx).as_deref(), Some("name\tnote\n甲\t一\n乙\t二"));
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.session.select(2, 1, false);
            let _ = pane.command("grid-copy-with-header", cx);
        })
    });
    assert_eq!(clipboard(cx).as_deref(), Some("丙"), "单格只复制值本身");
}

/// 点行号选中两行 ⌘C 得到两行 TSV；⌘V 粘贴后出现两条新增行（插在选中行下方），一次撤销全部回退。
#[gpui_kit::test]
fn pasting_whole_rows_stages_new_rows_below_the_selection(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, window, cx| {
        plant_people(&pane, cx);
        window.render_frame(cx);
    })
    .unwrap();
    // 行头选中第 1、2 行。
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.apply_table_event(&TableEvent::SelectRow(0));
            pane.session.select(1, 2, true);
            let _ = pane.command("copy-region", cx);
        })
    });
    assert_eq!(clipboard(cx).as_deref(), Some("1\t甲\t一\n2\t乙\t二"), "两行 TSV，不带表头");
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            assert_eq!(pane.session.whole_rows_selected(), Some((0, 1)));
            let _ = pane.command("grid-paste", cx);
        })
    });
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert_eq!(pane.loaded_len(), 5, "{}", pane.notice);
        assert!(pane.session.row_inserted(2) && pane.session.row_inserted(3), "新行紧跟在选中的第 2 行下方");
        assert_eq!(pane.session.staged_summary().inserts, 2, "两条新增行，标记为待提交");
        assert_eq!(pane.cell(2, 1), "甲");
        assert_eq!(pane.cell(3, 2), "二");
        assert_eq!(pane.cell(2, 0), i18n::text(Locale::ZhCn, "grid.value.autoLabel"), "自增主键不跟着复制过来，交给数据库");
        assert_eq!(pane.session.row_number(2), i18n::text(Locale::ZhCn, "grid.row.new"), "行号区显示“新”");
        assert_eq!(pane.notice, i18n::fill(&i18n::text(Locale::ZhCn, "grid.write.pastedRows"), &[("count", "2")]));
        assert_eq!(pane.session.whole_rows_selected(), Some((2, 3)), "选中刚粘贴的新行");
    });
    // 一次撤销把两条新行和它们的值一起去掉。
    cx.update(|cx| pane.update(cx, |pane, cx| pane.command("grid-undo", cx)));
    cx.update(|cx| {
        assert_eq!(pane.read(cx).loaded_len(), 3);
        assert!(!pane.read(cx).session.uncommitted());
    });
}

/// 整行粘贴：第一行和列名完全一致时当作表头跳过；列数不符时说出具体是哪一列；只读结果说明原因。
#[gpui_kit::test]
fn whole_row_paste_skips_the_header_and_names_the_mismatched_column(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, window, cx| {
        plant_people(&pane, cx);
        window.render_frame(cx);
    })
    .unwrap();
    let paste = |cx: &mut TestAppContext, text: &str| {
        cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned())));
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                pane.apply_table_event(&TableEvent::SelectRow(2));
                let _ = pane.command("grid-paste", cx);
            })
        });
    };
    paste(cx, "id\tname\tnote\n7\t丁\t四");
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert_eq!(pane.loaded_len(), 4, "表头行被跳过，只多一行：{}", pane.notice);
        assert_eq!(pane.cell(3, 1), "丁");
    });
    cx.update(|cx| pane.update(cx, |pane, cx| pane.command("grid-undo", cx)));
    // 只有两列：缺少第 3 列 note。
    paste(cx, "8\t戊");
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert_eq!(pane.loaded_len(), 3, "列数不符整次拒绝");
        let expected = BatchReject::MissingColumn { position: 3, column: "note".into(), pasted: 2 }.message(Locale::ZhCn);
        assert_eq!(pane.notice, expected);
        assert!(pane.notice.contains("note") && pane.notice.contains('3'));
    });
    // 四列：第 4 列没有对应的列。
    paste(cx, "8\t戊\t五\t多余");
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert_eq!(pane.loaded_len(), 3);
        assert_eq!(pane.notice, BatchReject::ExtraColumn { position: 4, last: "note".into() }.message(Locale::ZhCn));
    });
    // 只读查询结果：可以复制，粘贴被拒并给出原因。
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            let sheet = QuerySheet { sql: "select count(*) from people".into(), columns: vec!["n".into()], rows: vec![vec![Some("3".into())]], truncated: false, full_count: Some(1) };
            pane.show_query(target("people"), sheet, cx);
            pane.session.select(0, 0, false);
            let _ = pane.command("copy-region", cx);
        })
    });
    assert_eq!(clipboard(cx).as_deref(), Some("3"), "只读结果可以复制");
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            let _ = pane.command("grid-paste", cx);
            let reason = pane.session.gate_text(Gate::Readonly);
            assert!(!reason.is_empty());
            assert_eq!(pane.notice, BatchReject::Readonly(reason).message(Locale::ZhCn), "粘贴被拒并说明只读原因");
            assert!(!pane.session.uncommitted());
        })
    });
}

/// 从焦点格粘贴的行超出已加载行：多出来的行接在末尾成为新增行；列越界说出是第几列。
#[gpui_kit::test]
fn pasting_past_the_last_row_adds_new_rows(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, window, cx| {
        plant_people(&pane, cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("改\t改一\n新甲\t新一\n新乙\t新二".to_owned())));
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.session.select(2, 1, false);
            let _ = pane.command("grid-paste", cx);
        })
    });
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert_eq!(pane.loaded_len(), 5, "{}", pane.notice);
        assert_eq!(pane.cell(2, 1), "改", "已有行按单元格覆盖");
        assert!(pane.session.row_inserted(3) && pane.session.row_inserted(4));
        assert_eq!((pane.cell(3, 1), pane.cell(4, 2)), ("新甲".to_owned(), "新二".to_owned()));
        let summary = pane.session.staged_summary();
        assert_eq!((summary.inserts, summary.updates), (2, 2));
    });
}

// ---------------------------------------------------------------- R2 新增行

/// 新增行插在选中行下方（没有选中时在顶部），焦点落在第一个可编辑列并直接进入编辑。
#[gpui_kit::test]
fn insert_goes_below_the_selected_row_and_starts_editing(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, window, cx| {
        plant_people(&pane, cx);
        pane.update(cx, |pane, cx| {
            pane.session.select(1, 2, false);
            let _ = pane.command("grid-insert", cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert!(pane.session.row_inserted(2), "插在选中的第 2 行下方");
        assert_eq!(pane.session.focus_cell(), Some((2, 1)), "自增 id 跳过，焦点在第一个可编辑列 name");
        assert!(pane.editing(), "直接进入编辑");
        assert_eq!(pane.edit_target.as_ref().map(|target| target.column), Some(1));
    });
    cx.update_window(window, |_, window, cx| {
        window.input("新人", cx);
        window.press("enter", cx);
    })
    .unwrap();
    settle(cx);
    cx.update(|cx| assert_eq!(pane.read(cx).cell(2, 1), "新人"));
    // 没有选择时插在顶部。
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, cx| {
            pane.session.clear_selection();
            let _ = pane.command("grid-insert", cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert!(pane.session.row_inserted(0), "没有选中行时插在顶部");
        assert_eq!(pane.session.focus_cell(), Some((0, 1)));
        assert!(pane.editing());
    });
}

/// 新增行整行标识：行号区写“新”、整行浅色底、左侧色条只在行号格；一键撤销这一行。
#[gpui_kit::test]
fn new_rows_are_marked_and_can_be_discarded_one_by_one(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, window, cx| {
        plant_people(&pane, cx);
        pane.update(cx, |pane, cx| {
            pane.session.select(0, 1, false);
            let _ = pane.command("grid-insert", cx);
            pane.cancel_edit();
            let _ = pane.command("grid-insert", cx);
            pane.cancel_edit();
        });
        window.render_frame(cx);
    })
    .unwrap();
    {
        let mut visual = VisualTestContext::from_window(window, cx);
        let mark = visual.debug_bounds("grid-row-new-1").expect("行号区显示“新”");
        let number = visual.debug_bounds("grid-cell-1-0").expect("行号格");
        assert!(number.contains(&mark.center()), "“新”在行号格里");
        assert!(visual.debug_bounds("grid-row-new-2").is_some());
        assert!(visual.debug_bounds("grid-row-new-0").is_none(), "已有行不显示“新”");
    }
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert_eq!(pane.session.row_number(1), "新");
        assert!(pane.session.row_inserted(1) && pane.session.row_inserted(2));
    });
    // 只撤销其中一行，另一行留着。
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, cx| pane.discard_inserted_row(1, cx));
        window.render_frame(cx);
    })
    .unwrap();
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert_eq!(pane.loaded_len(), 4);
        assert_eq!(pane.session.staged_summary().inserts, 1, "只撤销了一条新增行");
    });
}

/// 新增行里双击任一格都能编辑：哪怕上一格是没填的必填列（直接离开不算输入 NULL，不会卡住编辑框）。
#[gpui_kit::test]
fn double_click_edits_any_cell_of_a_new_row(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, window, cx| {
        plant_required(&pane, cx);
        pane.update(cx, |pane, cx| {
            let _ = pane.command("grid-insert", cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update(|cx| {
        assert!(pane.read(cx).editing(), "新增后直接编辑 code");
        assert_eq!(pane.read(cx).session.focus_cell(), Some((0, 1)));
    });
    // 什么都没填就双击同一行的 note：编辑移过去，不因 code 必填卡在原格。
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, _| pane.apply_table_event(&TableEvent::DoubleClickedCell(0, 3)));
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert!(pane.editing(), "双击新增行的另一格进入编辑：{}", pane.notice);
        assert_eq!(pane.edit_target.as_ref().map(|target| target.column), Some(2));
        assert!(pane.session.staged_summary().updates == 0 && pane.session.row_inserted(0));
    });
    cx.update_window(window, |_, window, cx| {
        window.input("备注", cx);
        window.press("enter", cx);
    })
    .unwrap();
    settle(cx);
    // 再双击已填的格子：照样进入编辑，原值在输入框里。
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, _| pane.apply_table_event(&TableEvent::DoubleClickedCell(0, 3)));
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update(|cx| {
        assert!(pane.read(cx).editing());
        assert_eq!(pane.read(cx).edit_value(cx), "备注");
    });
    // 真实鼠标双击另一格（必填 code）。
    let mut visual = VisualTestContext::from_window(window, cx);
    let code = visual.debug_bounds("grid-cell-0-2").expect("code 格");
    for click_count in [1, 2] {
        visual.simulate_event(MouseDownEvent { position: code.center(), button: MouseButton::Left, click_count, ..Default::default() });
        visual.simulate_event(gpui_kit::MouseUpEvent { position: code.center(), button: MouseButton::Left, click_count, ..Default::default() });
    }
    visual.run_until_parked();
    visual.update(|window, cx| window.render_frame(cx));
    visual.update(|_, cx| {
        let pane = pane.read(cx);
        assert!(pane.editing(), "真实双击新增行进入编辑：{}", pane.notice);
        assert_eq!(pane.edit_target.as_ref().map(|target| target.column), Some(1));
    });
}

/// 25 列宽表：新增行里连续 Tab 填到最后一列，每一步当前单元格都完整可见，行号列固定在左侧。
#[gpui_kit::test]
fn tab_through_a_wide_new_row_keeps_the_cell_fully_visible(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 900., 600.);
    cx.update_window(window, |_, window, cx| {
        plant_wide(&pane, cx);
        pane.update(cx, |pane, cx| {
            let _ = pane.command("grid-insert", cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    let row = cx.update(|cx| pane.read(cx).session.focus_cell().map(|(row, _)| row)).expect("新增行");
    let mut visual = VisualTestContext::from_window(window, cx);
    visual.update(|window, cx| window.render_frame(cx));
    for step in 1..=24usize {
        let (focus_row, column) = visual.update(|_, cx| pane.read(cx).session.focus_cell()).expect("焦点");
        assert_eq!((focus_row, column), (row, step), "第 {step} 步");
        visual.update(|_, cx| assert!(pane.read(cx).editing(), "第 {step} 列在编辑"));
        visual.update(|window, cx| window.render_frame(cx));
        let body = visual.debug_bounds("grid-body").expect("网格主体");
        // 有纵向滚动条时，可视区到它为止。
        let right = visual.debug_bounds("grid-vscroll").map_or(body.right(), |rail| rail.left());
        let number_selector: &'static str = format!("grid-cell-{row}-0").leak();
        let number = visual.debug_bounds(number_selector).expect("行号格");
        let selector: &'static str = format!("grid-cell-{row}-{}", step + 1).leak();
        let cell = visual.debug_bounds(selector).unwrap_or_else(|| panic!("第 {step} 列的格子画出来了"));
        assert!(cell.left() >= number.right() - px(0.5), "第 {step} 列没有钻到固定的行号列下面：{cell:?} {number:?}");
        assert!(cell.right() <= right + px(0.5), "第 {step} 列右缘完整可见：{cell:?} {body:?}");
        assert!(number.right() <= body.left() + px(72.), "行号列固定在左侧：{number:?} {body:?} {cell:?}");
        visual.update(|window, cx| {
            window.input(&format!("v{step}"), cx);
            window.press("tab", cx);
        });
        visual.run_until_parked();
    }
    visual.update(|_, cx| {
        let pane = pane.read(cx);
        assert_eq!(pane.cell(row, 24), "v24", "最后一列也填上了");
        assert_eq!(pane.cell(row, 1), "v1");
    });
}

// ---------------------------------------------------------------- R3 列操作与列布局记忆

fn layout_key(table: &str) -> crate::state::ColumnLayoutKey {
    let target = target(table);
    crate::state::ColumnLayoutKey { connection_id: target.connection_id, database: target.database, schema: target.schema, table: target.table }
}

fn visible_names(pane: &Entity<GridPane>, cx: &mut TestAppContext) -> Vec<String> {
    cx.update(|cx| {
        let pane = pane.read(cx);
        let names = pane.session.column_names();
        pane.session.visible_columns().into_iter().map(|index| names[index].clone()).collect()
    })
}

/// orders(id, total)：另一张表，用来确认布局按表区分。
fn plant_orders(pane: &Entity<GridPane>, cx: &mut App) {
    pane.update(cx, |pane, cx| {
        pane.plant_writable(target("orders"), vec![("id", "integer"), ("total", "text")], vec![vec![Some("7"), Some("9.50")]], "id", cx);
    });
}

/// 调整顺序、隐藏、冻结、拉宽后换表再回来：布局保持；文件里也记下了同一份；恢复默认后清掉记忆。
#[gpui_kit::test]
fn column_layout_round_trips_per_table_and_restore_default_clears_it(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, window, cx| {
        plant_people(&pane, cx);
        pane.update(cx, |pane, cx| {
            pane.column_move_to(1, 0, cx);
            pane.column_command(2, "column-hide", cx);
            pane.column_command(1, "column-pin-toggle", cx);
            pane.session.set_column_width(0, 210.);
            pane.sync_table(cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    let expected = crate::state::ColumnLayout {
        order: vec!["name".into(), "id".into(), "note".into()],
        hidden: vec!["note".into()],
        frozen: Some("name".into()),
        widths: [("id".to_owned(), 210.0)].into_iter().collect(),
    };
    let store = cx.update(|cx| Arc::clone(pane.read(cx).services.state.column_layouts()));
    assert_eq!(store.get(&layout_key("people")), Some(expected.clone()), "内存里按表记住");
    assert_eq!(visible_names(&pane, cx), vec!["name", "id"]);

    // 换到另一张表：那张表是默认布局，不带上一张表的设置。
    cx.update_window(window, |_, window, cx| {
        plant_orders(&pane, cx);
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    assert_eq!(visible_names(&pane, cx), vec!["id", "total"]);
    cx.update(|cx| assert_eq!(pane.read(cx).session.frozen_count(), 0));
    assert_eq!(store.get(&layout_key("orders")), None, "默认布局不留记录");

    // 回到 people：顺序、隐藏、冻结和列宽都回来了。
    cx.update_window(window, |_, window, cx| {
        plant_people(&pane, cx);
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    assert_eq!(visible_names(&pane, cx), vec!["name", "id"]);
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert_eq!(pane.session.frozen_count(), 1);
        assert_eq!(pane.session.column_width(0), 210.);
        assert_eq!(pane.session.column_layout(), expected);
    });

    // 后台写盘：同目录新开一份存储读到同样的布局（往返一致）。
    let path = store.path().to_path_buf();
    let mut reread = None;
    for _ in 0..100 {
        let fresh = crate::state::ColumnLayoutStore::new(path.parent().unwrap());
        reread = fresh.get(&layout_key("people"));
        if reread.as_ref() == Some(&expected) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(reread, Some(expected), "文件往返一致");

    // 恢复默认：全部显示、原始顺序、不冻结，记忆被清除。
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, cx| pane.column_command(0, "column-reset-layout", cx));
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    assert_eq!(visible_names(&pane, cx), vec!["id", "name", "note"]);
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert_eq!(pane.session.frozen_count(), 0);
        assert!(pane.session.column_layout().is_default());
    });
    assert_eq!(store.get(&layout_key("people")), None);
}

/// 表结构变化：已删除的列被忽略，新增的列追加到末尾并显示。
#[gpui_kit::test]
fn remembered_layout_aligns_with_added_and_dropped_columns(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    let store = cx.update(|cx| Arc::clone(pane.read(cx).services.state.column_layouts()));
    store
        .put_and_write(
            layout_key("people"),
            crate::state::ColumnLayout {
                order: vec!["note".into(), "legacy_code".into(), "name".into(), "id".into()],
                hidden: vec!["legacy_code".into(), "name".into()],
                frozen: Some("legacy_code".into()),
                widths: [("legacy_code".to_owned(), 300.0), ("note".to_owned(), 222.0)].into_iter().collect(),
            },
        )
        .unwrap();
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, cx| {
            pane.plant_writable(
                target("people"),
                vec![("id", "integer"), ("name", "text"), ("note", "text"), ("added_at", "text")],
                vec![vec![Some("1"), Some("甲"), Some("一"), Some("2026-01-01")]],
                "id",
                cx,
            );
        });
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    assert_eq!(visible_names(&pane, cx), vec!["note", "id", "added_at"], "name 仍隐藏，新增列在末尾显示");
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert_eq!(pane.session.frozen_count(), 0, "冻结的列已不存在");
        assert_eq!(pane.session.column_width(2), 222.);
        let layout = pane.session.column_layout();
        assert_eq!(layout.order, vec!["note", "name", "id", "added_at"]);
        assert_eq!(layout.hidden, vec!["name"]);
        assert!(!layout.widths.contains_key("legacy_code"));
    });
    // 对齐后的布局写回记忆，不再带着已删除的列。
    let stored = store.get(&layout_key("people")).expect("对齐后的布局");
    assert!(!stored.order.iter().any(|name| name == "legacy_code"));
    assert_eq!(stored.frozen, None);
}

/// 隐藏主键列只影响显示：改一格后预览的 UPDATE 仍按主键定位。
#[gpui_kit::test]
fn hidden_primary_key_still_locates_the_preview_update(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, window, cx| {
        plant_people(&pane, cx);
        pane.update(cx, |pane, cx| pane.column_command(0, "column-hide", cx));
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    assert_eq!(visible_names(&pane, cx), vec!["name", "note"]);
    let sql = cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            let row_id = pane.session.row_id(1).map(str::to_owned).expect("第二行");
            let _ = pane.session.stage_text_by_id(&row_id, 1, Some("改".into()));
            pane.preview(cx)
        })
    });
    let sql = sql.expect("可以预览").join("\n");
    assert!(sql.contains("UPDATE"), "{sql}");
    assert!(sql.contains("WHERE id = 2"), "隐藏主键后仍按主键定位：{sql}");
    assert!(!sql.contains("note ="), "只写改过的列：{sql}");
}

/// 列头菜单：仅显示此列、全不选保留一列、固定开关、自适应全部列宽、打开列面板。
#[gpui_kit::test]
fn header_menu_and_panel_commands_change_the_layout(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, window, cx| {
        plant_people(&pane, cx);
        pane.update(cx, |pane, cx| pane.column_command(1, "column-show-only", cx));
        window.render_frame(cx);
    })
    .unwrap();
    assert_eq!(visible_names(&pane, cx), vec!["name"]);
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, cx| {
            pane.column_command(0, "column-show-all", cx);
            pane.column_command(0, "column-hide-all", cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    assert_eq!(visible_names(&pane, cx), vec!["id"], "全不选时保留第一列");
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, cx| {
            pane.column_command(0, "column-show-all", cx);
            pane.column_command(1, "column-pin-toggle", cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert_eq!(pane.session.frozen_count(), 2, "固定到 name：id 与 name 都固定");
        assert!(pane.session.column_pinned(0) && pane.session.column_pinned(1));
    });
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, cx| pane.column_command(1, "column-pin-toggle", cx));
        window.render_frame(cx);
    })
    .unwrap();
    cx.update(|cx| assert_eq!(pane.read(cx).session.frozen_count(), 1, "取消固定 name 后边界退到 id"));
    // 自适应全部列宽：排进全部可见列，下一帧量完清空。
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.column_command(0, "column-fit-all", cx);
            assert_eq!(pane.pending_fit, vec![0, 1, 2]);
        })
    });
    // 打开列面板：菜单回调没有窗口，下一帧打开。
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, cx| pane.column_command(1, "column-open-panel", cx));
        window.render_frame(cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.update(|cx| assert!(pane.read(cx).pending_fit.is_empty()));
    cx.update_window(window, |_, window, cx| {
        assert!(pane.read(cx).column_manager.is_some(), "列面板已打开");
        for id in ["grid-col-mgr-grip", "grid-col-mgr-pin", "grid-col-mgr-name", "grid-col-mgr-toggle"] {
            assert!(window.try_find((id, 1usize)).is_some(), "{id}-1 可见");
        }
        for id in ["grid-col-mgr-show-all", "grid-col-mgr-hide-all", "grid-col-mgr-reset"] {
            assert!(window.try_find(id).is_some(), "{id} 可见");
        }
        assert!(window.try_find("grid-jump-column").is_none(), "工具栏不再有单独的跳到列图标");
    })
    .unwrap();
    // 拖动排序：把 note 拖到 id 的位置。
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, cx| pane.column_move_to(2, 0, cx));
        window.render_frame(cx);
    })
    .unwrap();
    assert_eq!(visible_names(&pane, cx), vec!["note", "id", "name"]);
}

/// 只拖宽一列（表格发来列宽事件），不经过 sync_table 就换表：列宽仍记住，回到这张表时恢复。
/// 换表前的布局由 prepare_table 先记下：只在会话里改过的列宽也不会因为换表丢失。
#[gpui_kit::test]
fn width_only_changes_are_remembered_across_table_switches(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, window, cx| {
        plant_people(&pane, cx);
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    let store = cx.update(|cx| Arc::clone(pane.read(cx).services.state.column_layouts()));
    // 拖宽 name（表格列 2 = 行号列之后的第二列）。
    cx.update(|cx| {
        pane.update(cx, |pane, _| {
            pane.apply_table_event(&TableEvent::ColumnWidthsChanged(vec![px(56.), px(80.), px(240.), px(140.)]));
        })
    });
    let stored = store.get(&layout_key("people")).expect("拖宽后立即记下");
    assert_eq!(stored.widths.get("name"), Some(&240.0));
    // 换表，不手动 sync_table。
    cx.update_window(window, |_, window, cx| {
        plant_orders(&pane, cx);
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update_window(window, |_, window, cx| {
        plant_people(&pane, cx);
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update(|cx| assert_eq!(pane.read(cx).session.column_width(1), 240.0, "回到 people 时列宽恢复"));

    // 只改了会话里的列宽（例如自适应的量宽结果刚写回）就经 prepare_table 换表：换表前先落下。
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.session.set_column_width(2, 260.);
            pane.prepare_table(target("orders"), 200, cx);
        })
    });
    let stored = store.get(&layout_key("people")).expect("换表前记下");
    assert_eq!(stored.widths.get("note"), Some(&260.0));
    assert_eq!(stored.widths.get("name"), Some(&240.0));
}

/// 换表时同名列（id）的宽度不从上一张表带过来：新表的列宽只来自估宽和它自己的记忆。
#[gpui_kit::test]
fn same_named_column_width_does_not_leak_into_another_table(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, window, cx| {
        plant_orders(&pane, cx);
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    let fresh = cx.update(|cx| pane.read(cx).session.column_width(0));
    cx.update_window(window, |_, window, cx| {
        plant_people(&pane, cx);
        pane.update(cx, |pane, _| {
            pane.apply_table_event(&TableEvent::ColumnWidthsChanged(vec![px(56.), px(333.), px(80.), px(140.)]));
        });
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update(|cx| assert_eq!(pane.read(cx).session.column_width(0), 333.0));
    cx.update_window(window, |_, window, cx| {
        plant_orders(&pane, cx);
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert_eq!(pane.session.column_width(0), fresh, "orders.id 用自己的估宽，不是 people.id 的 333");
        assert!(pane.session.column_layout().widths.is_empty());
    });
    let store = cx.update(|cx| Arc::clone(pane.read(cx).services.state.column_layouts()));
    assert_eq!(store.get(&layout_key("orders")), None);
}

/// 插入线与落点一致：往下拖画在目标下沿，往上拖画在上沿，拖回自身不画。
#[test]
fn drop_indicator_matches_where_the_column_lands() {
    use super::column_pick::{drop_edge, DropEdge};
    let ordered = [2, 0, 1];
    assert_eq!(drop_edge(&ordered, 2, 1), Some(DropEdge::Bottom), "往下拖：落在目标之后");
    assert_eq!(drop_edge(&ordered, 1, 0), Some(DropEdge::Top), "往上拖：落在目标之前");
    assert_eq!(drop_edge(&ordered, 0, 0), None);
    assert_eq!(drop_edge(&ordered, 7, 0), None);
}

/// 插入线所示与 move_column_to 的实际落点一致。
#[gpui_kit::test]
fn drop_indicator_side_agrees_with_move_column_to(cx: &mut TestAppContext) {
    use super::column_pick::{drop_edge, DropEdge};
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, window, cx| {
        plant_people(&pane, cx);
        window.render_frame(cx);
    })
    .unwrap();
    let ordered = cx.update(|cx| pane.read(cx).session.ordered_columns());
    assert_eq!(drop_edge(&ordered, 0, 1), Some(DropEdge::Bottom));
    cx.update(|cx| pane.update(cx, |pane, cx| pane.column_move_to(0, 1, cx)));
    assert_eq!(visible_names(&pane, cx), vec!["name", "id", "note"], "id 往下拖到 name：落在 name 之后（下沿）");
    let ordered = cx.update(|cx| pane.read(cx).session.ordered_columns());
    assert_eq!(drop_edge(&ordered, 2, 0), Some(DropEdge::Top));
    cx.update(|cx| pane.update(cx, |pane, cx| pane.column_move_to(2, 0, cx)));
    assert_eq!(visible_names(&pane, cx), vec!["name", "note", "id"], "note 往上拖到 id：落在 id 之前（上沿）");
}

/// 列面板每行的“更多”：升序/降序/取消排序、自适应此列与全部列宽、复制列名，与列头菜单同一组命令。
#[gpui_kit::test]
fn column_panel_rows_offer_sort_fit_and_copy_name(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, window, cx| {
        plant_people(&pane, cx);
        pane.update(cx, |pane, cx| pane.column_command(1, "column-open-panel", cx));
        window.render_frame(cx);
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update_window(window, |_, window, cx| {
        assert!(window.try_find(("grid-col-mgr-more", 1usize)).is_some());
        assert!(window.try_find(("grid-col-mgr-actions", 1usize)).is_none(), "默认收起");
        window.click(("grid-col-mgr-more", 1usize), cx);
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update_window(window, |_, window, cx| {
        assert!(window.try_find(("grid-col-mgr-actions", 1usize)).is_some(), "展开操作条");
        for (command, _, _) in super::column_pick::MANAGER_ROW_ACTIONS {
            assert!(window.try_find((*command, 1usize)).is_some(), "{command} 可见");
        }
        window.click(("column-copy-name", 1usize), cx);
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    assert_eq!(clipboard(cx).as_deref(), Some("name"));
    cx.update_window(window, |_, window, cx| {
        window.click(("column-sort-desc", 1usize), cx);
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update(|cx| assert_eq!(pane.read(cx).session.sort_index(), Some((1, true))));
    cx.update_window(window, |_, window, cx| {
        window.click(("column-clear-sort", 1usize), cx);
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update(|cx| assert_eq!(pane.read(cx).session.sort_index(), None));
    // 自适应：点击后的那一帧就量宽，量出的列宽经列宽事件记进这张表的布局；面板仍开着。
    let store = cx.update(|cx| Arc::clone(pane.read(cx).services.state.column_layouts()));
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, _| pane.session.set_column_width(1, 400.));
        window.click(("column-fit", 1usize), cx);
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert!(pane.pending_fit.is_empty(), "量完清空");
        assert!(pane.session.column_width(1) < 400., "按内容收窄：{}", pane.session.column_width(1));
        assert!(pane.column_manager.is_some(), "操作后面板仍开着");
    });
    let fitted = cx.update(|cx| pane.read(cx).session.column_width(1));
    assert_eq!(store.get(&layout_key("people")).and_then(|layout| layout.widths.get("name").copied()), Some(fitted), "自适应的列宽被记住");
    cx.update_window(window, |_, window, cx| {
        window.click(("column-fit-all", 1usize), cx);
        window.render_frame(cx);
    })
    .unwrap();
    settle(cx);
    cx.update(|cx| assert!(pane.read(cx).pending_fit.is_empty()));
}

// ---------------------------------------------------------------- 查询结果上下文快照（ADR-3）

fn query_schema() -> crate::grid::TableSchema {
    let columns = vec![
        session::column_of("id", "integer", true),
        session::column_of("name", "text", false),
        session::column_of("note", "text", false),
    ];
    session::schema_from_parts("sqlite", "main", "people", "table", columns, vec!["id".to_owned()]).unwrap()
}

fn unlocked_query_grid(rows: Vec<Vec<Option<String>>>) -> (SharedGrid, u64) {
    let mut grid = SharedGrid::new();
    grid.target = target("people");
    let token = grid.show_query_sheet_typed(
        "SELECT id, name, note FROM people",
        vec!["id".into(), "name".into(), "note".into()],
        vec!["integer".into(), "text".into(), "text".into()],
        rows,
        false,
        None,
    );
    assert!(grid.begin_unlock(true).is_ok());
    assert!(grid.finish_locate(token, query_schema()));
    (grid, token)
}

fn sample_query_rows() -> Vec<Vec<Option<String>>> {
    vec![
        vec![Some("1".into()), Some("甲".into()), Some("一".into())],
        vec![Some("2".into()), Some("乙".into()), Some("二".into())],
        vec![Some("3".into()), Some("丙".into()), Some("三".into())],
    ]
}

#[test]
fn grid_context_snapshot_round_trips_selection_scroll_filters_sort_columns_and_staging() {
    let (mut grid, _) = unlocked_query_grid(sample_query_rows());
    // 暂存一格并打开变更预览。
    assert_eq!(grid.stage_text(0, 1, Some("甲改".into())), Gate::Writable);
    let preview = grid.open_preview().unwrap();
    // 选择、滚动、筛选、排序与列状态。
    grid.set_filter("name", "ne", "丙");
    assert_eq!(grid.loaded_len(), 2);
    grid.set_sort("name", true);
    grid.select(1, 1, false);
    grid.scroll_to(1);
    grid.set_column_width(1, 321.0);
    assert!(grid.move_column(1, 1));
    assert!(grid.freeze_to(1));
    assert!(grid.hide_column(2));
    let snapshot = grid.snapshot_context();
    assert!(snapshot.has_uncommitted());

    // 真实切换路径：新建结果时 QueryPane 给的目标 table/schema 还是空的，后台 locate 尚未重跑；
    // 快照必须把 finish_locate 补全的真实表名/模式、结构、列编辑元数据与行 locator 一起恢复。
    let mut restored = SharedGrid::new();
    restored.target = target("people");
    restored.target.table.clear();
    restored.target.schema.clear();
    let _ = restored.show_query_sheet_typed(
        "SELECT id, name, note FROM people",
        vec!["id".into(), "name".into(), "note".into()],
        vec!["integer".into(), "text".into(), "text".into()],
        sample_query_rows(),
        false,
        None,
    );
    assert!(restored.restore_context(&snapshot), "同一结果必须能恢复上下文（定位补全的 target 字段不阻断恢复）");
    assert_eq!(restored.target.table, "people", "恢复真实表名，预览提交/写入不产生空表名");
    assert_eq!(restored.target.schema, "main", "恢复定位补全的真实模式");
    assert!(restored.writable(), "恢复已解锁结果的结构与列编辑元数据后保持可写");
    assert!(!restored.unlockable(), "已解锁结果不应退回未解锁状态");
    assert!(restored.uncommitted(), "暂存覆盖层按行 id/列名恢复");
    assert_eq!(restored.cell_label(0, 1), "甲改");
    assert!(restored.preview_open(), "暂存与预览状态一起恢复");
    assert_eq!(restored.preview_sql(), preview.as_slice());
    assert_eq!(restored.sort_text(), grid.sort_text());
    assert_eq!(restored.filters(), grid.filters());
    assert_eq!(restored.applied_filter_count(), grid.applied_filter_count());
    assert_eq!(restored.hidden_columns(), grid.hidden_columns());
    assert_eq!(restored.frozen_column(), grid.frozen_column());
    assert_eq!(restored.column_width(1), 321.0);
    assert_eq!(restored.visible_columns(), grid.visible_columns());
    assert_eq!(restored.selection_ids(), grid.selection_ids());
    assert_eq!(restored.visible_bounds(), grid.visible_bounds());
    assert_eq!(restored.loaded_len(), grid.loaded_len());
    let request = restored.confirm_request().expect("恢复后的预览可直接确认写入");
    assert_eq!((request.table.schema.as_str(), request.table.table.as_str()), ("main", "people"), "确认请求使用真实表名/模式");
    assert_eq!(request.changes.len(), 1);
    assert_eq!(request.changes[0].locator.len(), 1);
    assert_eq!(request.changes[0].locator[0].column, "id");
    assert_eq!(request.changes[0].locator[0].value.as_deref(), Some("1"), "恢复行 locator");
    // 取消后仍能按恢复的列元数据重新暂存/预览（不依赖后台 locate 重跑）。
    restored.cancel_preview();
    assert_eq!(restored.stage_text(1, 2, Some("二改".into())), Gate::Writable, "恢复后可继续编辑");
    let sql = restored.open_preview().expect("重新生成预览");
    assert!(sql.iter().any(|statement| statement.contains("people") && statement.contains("main")), "{sql:?}");

    // 同一语句的新批次数据不同：旧快照不能套到新结果上。
    let (mut changed, _) = unlocked_query_grid(vec![
        vec![Some("1".into()), Some("新数据".into()), Some("一".into())],
        vec![Some("2".into()), Some("乙".into()), Some("二".into())],
        vec![Some("3".into()), Some("丙".into()), Some("三".into())],
    ]);
    assert!(!changed.restore_context(&snapshot), "数据内容变化后旧上下文必须被拒绝");
    assert!(!changed.uncommitted(), "拒绝时当前状态不变");
    assert_eq!(changed.cell_label(0, 1), "新数据");
}

#[gpui_kit::test]
fn grid_pane_result_contexts_switch_restore_and_cleanup(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update(|cx| plant_people(&pane, cx));
    let sheet_a = QuerySheet {
        sql: "SELECT id, name FROM people".into(),
        columns: vec!["id".into(), "name".into()],
        rows: vec![
            vec![Some("1".into()), Some("甲".into())],
            vec![Some("2".into()), Some("乙".into())],
            vec![Some("3".into()), Some("丙".into())],
        ],
        truncated: false,
        full_count: Some(3),
    };
    let sheet_b = QuerySheet {
        sql: "SELECT id, name FROM people WHERE id <= 2".into(),
        columns: vec!["id".into(), "name".into()],
        rows: vec![vec![Some("1".into()), Some("甲".into())], vec![Some("2".into()), Some("乙".into())]],
        truncated: false,
        full_count: Some(2),
    };
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.activate_result_context("tab-1:0:0", target("people"), sheet_a.clone(), Vec::new(), cx);
            pane.session.set_filter("name", "ne", "丙");
            pane.session.hide_column(1);
            pane.session.freeze_to(0);
            pane.session.set_column_width(0, 233.0);
            pane.session.select(1, 0, false);
            pane.session.scroll_to(1);
            let expected_a = (
                pane.session.loaded_len(),
                pane.session.hidden_columns().len(),
                pane.session.frozen_column(),
                pane.session.column_width(0),
                pane.session.selection_ids().map(|(a, b)| (a.to_owned(), b.to_owned())),
                pane.session.visible_bounds(),
            );
            pane.activate_result_context("tab-1:0:1", target("people"), sheet_b.clone(), Vec::new(), cx);
            assert_eq!(pane.session.loaded_len(), 2, "新结果默认不带旧筛选");
            pane.session.set_sort("name", true);
            pane.session.select(0, 1, false);
            let expected_b = (
                pane.session.sort_text(),
                pane.session.selection_ids().map(|(a, b)| (a.to_owned(), b.to_owned())),
            );
            // 切回结果 A：先保存 B，再恢复 A 的筛选/列/选择/滚动。
            pane.activate_result_context("tab-1:0:0", target("people"), sheet_a.clone(), Vec::new(), cx);
            assert_eq!(
                (
                    pane.session.loaded_len(),
                    pane.session.hidden_columns().len(),
                    pane.session.frozen_column(),
                    pane.session.column_width(0),
                    pane.session.selection_ids().map(|(a, b)| (a.to_owned(), b.to_owned())),
                    pane.session.visible_bounds(),
                ),
                expected_a,
                "结果 A 的筛选/列/选择/滚动随上下文恢复"
            );
            // 切回结果 B：B 的排序与选择也保留。
            pane.activate_result_context("tab-1:0:1", target("people"), sheet_b.clone(), Vec::new(), cx);
            assert_eq!(
                (
                    pane.session.sort_text(),
                    pane.session.selection_ids().map(|(a, b)| (a.to_owned(), b.to_owned())),
                ),
                expected_b,
                "结果 B 的排序与选择保留"
            );
            assert_eq!(
                pane.context_keys(),
                vec!["tab-1:0:0".to_owned(), "tab-1:0:1".to_owned()],
                "两份结果上下文各存一份快照"
            );
            // 新批次结果数据不同且复用键：旧快照过期被清理，更新后的结果保持默认状态。
            let changed = QuerySheet { rows: vec![vec![Some("9".into()), Some("新".into())]], ..sheet_b.clone() };
            assert!(!pane.activate_result_context("tab-1:0:1", target("people"), changed, Vec::new(), cx));
            assert!(!pane.context_keys().iter().any(|key| key == "tab-1:0:1"), "过期快照要清掉");
            // 关闭页签清理前缀：该页签所有上下文快照与当前键一并移除。
            assert_eq!(pane.forget_contexts_with_prefix("tab-1:"), 1);
            assert!(pane.context_keys().is_empty());
            assert!(!pane.context_uncommitted());
        });
    });
    let _ = window;
    settle(cx);
}

// ---------------------------------------------------------------- 暂存校验英文文案（A2）

#[gpui_kit::test]
fn validation_messages_and_edit_panel_render_english_without_program_chinese(cx: &mut TestAppContext) {
    let (window, pane) = open(cx, 1100., 720.);
    cx.update_window(window, |_, _window, cx| {
        pane.update(cx, |pane, cx| {
            pane.set_locale(Locale::En);
            pane.plant_writable(
                target("people"),
                vec![
                    ("id", "integer"),
                    ("payload", "jsonb"),
                    ("flag", "boolean"),
                    ("shape", "geometry"),
                    ("blob", "blob"),
                    ("note", "text"),
                    ("mystery", ""),
                    ("raw_value", "interval"),
                ],
                vec![vec![Some("1"), None, None, None, None, None, None, None]],
                "id",
                cx,
            );
        });
    }).unwrap();
    let cases: Vec<(usize, Option<&str>, &str)> = vec![
        (1, Some("{"), "grid.failure.local.invalidJson"),
        (2, Some("not-bool"), "grid.failure.local.notBool"),
        (3, None, "grid.failure.local.geometry"),
        (4, Some("zz"), "grid.failure.local.notHex"),
        (5, Some("\u{1}b:12"), "grid.failure.local.previewContent"),
        (6, Some("a"), "grid.failure.local.unknownType"),
        (7, None, "grid.failure.local.unmappedWrite"),
    ];
    cx.update(|cx| {
        pane.update(cx, |pane, _| {
            for (column, value, key) in &cases {
                let localized = pane.session.edit_problem(*column, *value);
                let expected = i18n::text(Locale::En, key);
                assert_eq!(localized.as_deref(), Some(expected.as_str()), "column {column} {key}");
                let text = localized.unwrap();
                assert!(!text.chars().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch)), "英文界面出现程序中文：{text}");
            }
            // 中文界面保持原有程序文案逐字不变。
            pane.set_locale(Locale::ZhCn);
            assert_eq!(pane.session.edit_problem(1, Some("{")).as_deref(), Some("JSON 不合法，不能写回"));
            assert_eq!(pane.session.edit_problem(3, None).as_deref(), Some("几何类型不能从格子保存"));
            pane.set_locale(Locale::En);
        });
    });

    // 原位编辑渲染路径：非法 JSON 留在编辑框并就地显示英文错误。
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, cx| {
            pane.session.select(0, 1, false);
            let _ = pane.command("edit-cell", cx);
        });
        window.render_frame(cx);
        let input = pane.read(cx).edit_input.clone();
        input.update(cx, |state, cx| state.set_value("{".to_owned(), window, cx));
        window.render_frame(cx);
        window.press("enter", cx);
    }).unwrap();
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let error = pane.read(cx).edit_error.clone().expect("edit error");
        assert_eq!(error, i18n::text(Locale::En, "grid.failure.local.invalidJson"));
        assert!(!error.chars().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch)));
        assert!(window.find("grid-edit-error").visible(), "英文错误就地渲染");
        pane.update(cx, |pane, cx| {
            pane.cancel_edit();
            let _ = pane.command("grid-record-toggle", cx);
        });
        window.render_frame(cx);
        pane.update(cx, |pane, cx| pane.record_field_press(1, cx));
        window.render_frame(cx);
        pane.update(cx, |pane, cx| {
            pane.record_input.update(cx, |input, cx| input.set_value("{".to_owned(), window, cx));
            pane.finish_record_edit(cx);
        });
        window.render_frame(cx);
        let record_error = pane.read(cx).record_error.clone().expect("record error");
        assert_eq!(record_error, i18n::text(Locale::En, "grid.failure.local.invalidJson"));
        assert!(!record_error.chars().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch)), "记录面板英文错误无程序中文：{record_error}");
        assert!(window.try_find("grid-record-error").is_some(), "记录面板英文错误渲染");
    }).unwrap();
}
