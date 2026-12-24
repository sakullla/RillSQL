//! 写入安全与四项疑似缺陷的复现：任务中断、结果未知后的再次提交、详情里的旧单元格、查询结果上的外键入口。
//! 夹具只用通用名称（people / orders）。

use super::session::{self, GridTarget, WrittenScope};
use super::*;
use crate::error_info::WriteOutcome;
use crate::grid::commands::{CommitDto, FailedDto};
use gpui_kit::test::TestWindowExt;
use gpui_kit::{size, AnyWindowHandle, Bounds, Point, TestAppContext, WindowBounds, WindowOptions};

pub(super) fn target(table: &str) -> GridTarget {
    GridTarget {
        connection_id: "demo".to_owned(),
        connection_name: "demo-uat".to_owned(),
        database: "main".to_owned(),
        schema: String::new(),
        table: table.to_owned(),
        engine: "sqlite".to_owned(),
        environment: "dev".to_owned(),
    }
}

pub(super) fn open(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<GridPane>) {
    let dir = std::env::temp_dir().join(format!("rillsql-grid-safety-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
    cx.update(gpui_kit::init);
    cx.update(|cx| {
        let bounds = Bounds { origin: Point::default(), size: size(px(1200.), px(720.)) };
        gpui_kit::open_window(
            WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
            cx,
            |window, cx| cx.new(|cx| GridPane::new(services, window, cx)),
        )
        .expect("grid pane")
    })
}

/// people(id 主键, name, note)，三行；非生产库。
pub(super) fn plant_people(cx: &mut TestAppContext, window: AnyWindowHandle, pane: &Entity<GridPane>) {
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_prod_target(false);
            pane.plant_writable(
                target("people"),
                vec![("id", "integer"), ("name", "text"), ("note", "text")],
                vec![vec![Some("1"), Some("甲"), Some("一")], vec![Some("2"), Some("乙"), Some("二")], vec![Some("3"), Some("丙"), Some("三")]],
                "id",
                cx,
            );
        });
    });
    frame(cx, window);
}

pub(super) fn frame(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
    cx.run_until_parked();
}

pub(super) fn press(cx: &mut TestAppContext, window: AnyWindowHandle, key: &str) {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.press(key, cx);
    })
    .unwrap();
    cx.run_until_parked();
    frame(cx, window);
}

pub(super) fn command(cx: &mut TestAppContext, window: AnyWindowHandle, pane: &Entity<GridPane>, id: &str) {
    cx.update(|cx| pane.update(cx, |pane, cx| {
        let _ = pane.command(id, cx);
    }));
    cx.run_until_parked();
    frame(cx, window);
}

/// 改一格并打开预览。
fn staged_preview(cx: &mut TestAppContext, window: AnyWindowHandle, pane: &Entity<GridPane>) {
    cx.update(|cx| pane.update(cx, |pane, _| assert!(pane.stage_cell(1, 1, "乙改"))));
    command(cx, window, pane, "commit");
    assert!(cx.update(|cx| pane.read(cx).preview_open()), "前提：预览已打开");
}

/// 写入任务没交回结果就结束。
fn drop_commit_task(cx: &mut TestAppContext, window: AnyWindowHandle, pane: &Entity<GridPane>) {
    cx.update(|cx| pane.update(cx, |pane, cx| {
        let (tx, rx) = tokio::sync::oneshot::channel();
        pane.committing = true;
        pane.await_commit(rx, cx);
        drop(tx);
    }));
    cx.run_until_parked();
    frame(cx, window);
    assert!(!cx.update(|cx| pane.read(cx).committing()), "写入中状态已结束");
}

/// 自动提交下连接在写入途中断开：数据库有没有执行这条语句无从得知。
pub(super) fn unknown_report(id: &str, sql: &str) -> CommitDto {
    let message = "connection closed";
    let error = crate::grid::database_failure_info(sql, message);
    assert_eq!(error.write_outcome, WriteOutcome::Unknown, "前提：诊断把它归为结果未知");
    CommitDto {
        applied: Vec::new(),
        affected_rows: 0,
        failed: Some(FailedDto { id: id.to_owned(), sql: sql.to_owned(), label: String::new(), message: message.to_owned(), error }),
        pending_ids: vec![id.to_owned()],
        rolled_back: false,
        rule: String::new(),
        effect: crate::transaction::TransactionEffect::Unchanged,
        transaction: None,
        applied_not_committed: false,
        committed: false,
    }
}

fn finish_unknown(cx: &mut TestAppContext, window: AnyWindowHandle, pane: &Entity<GridPane>) {
    cx.update(|cx| pane.update(cx, |pane, cx| {
        let id = pane.session.confirm_request().expect("可确认的预览").changes[0].id.clone();
        let sql = pane.session.preview_sql()[0].clone();
        pane.finish_commit(Ok(unknown_report(&id, &sql)), cx);
    }));
    cx.run_until_parked();
    frame(cx, window);
}

/// 疑似缺陷 2：任务中断时没人知道写没写进去，不能说“未写入任何数据”。
#[gpui_kit::test]
fn a_dropped_commit_task_is_reported_as_an_unknown_outcome(cx: &mut TestAppContext) {
    let (window, pane) = open(cx);
    plant_people(cx, window, &pane);
    staged_preview(cx, window, &pane);
    drop_commit_task(cx, window, &pane);
    cx.update(|cx| {
        let pane = pane.read(cx);
        let failure = pane.session.commit_error().expect("预览里说明原因");
        assert_eq!(failure.written, WrittenScope::Unconfirmed(0), "结果未知：{failure:?}");
        assert!(pane.session.uncommitted(), "修改保留");
        assert!(pane.preview_open(), "预览留着，说明发生了什么");
    });
}

/// 疑似缺陷 3：结果未知时，确认按钮、Enter、Mod+S 都不能把同一批修改再写一次。
#[gpui_kit::test]
fn an_unknown_outcome_cannot_be_submitted_again_by_any_route(cx: &mut TestAppContext) {
    for dropped in [false, true] {
        for route in ["确认按钮", "Enter", "Mod+S 后 Enter", "关掉预览再提交", "再改一格后提交", "撤销后重新修改再提交"] {
            let what = format!("{route}（任务中断：{dropped}）");
            let cx = &mut cx.new_app();
            let (window, pane) = open(cx);
            plant_people(cx, window, &pane);
            staged_preview(cx, window, &pane);
            if dropped {
                drop_commit_task(cx, window, &pane);
            } else {
                finish_unknown(cx, window, &pane);
            }
            match route {
                "Enter" => {}
                "确认按钮" => {
                    cx.update_window(window, |_, window, cx| {
                        window.render_frame(cx);
                        window.click("grid-preview-confirm", cx);
                    })
                    .unwrap();
                }
                "Mod+S 后 Enter" => press(cx, window, "secondary-s"),
                "关掉预览再提交" => {
                    press(cx, window, "escape");
                    command(cx, window, &pane, "commit");
                }
                "再改一格后提交" => {
                    press(cx, window, "escape");
                    cx.update(|cx| pane.update(cx, |pane, _| assert!(pane.stage_cell(0, 1, "甲改"))));
                    command(cx, window, &pane, "commit");
                }
                _ => {
                    press(cx, window, "escape");
                    command(cx, window, &pane, "grid-discard");
                    cx.update(|cx| pane.update(cx, |pane, _| assert!(pane.stage_cell(1, 1, "乙改"))));
                    command(cx, window, &pane, "commit");
                }
            }
            if route != "确认按钮" {
                press(cx, window, "enter");
            }
            cx.update(|cx| pane.update(cx, |pane, cx| {
                assert!(!pane.committing(), "{what}: 又发出了一次写入");
                pane.confirm(cx);
                assert!(!pane.committing(), "{what}: 确认入口仍能写入");
                assert!(pane.session.confirm_request().is_err(), "{what}: 不给出提交请求");
                assert!(pane.session.uncommitted(), "{what}: 修改保留");
            }));
        }
    }
}

/// 疑似缺陷 1：详情里打开了一格的完整值，换行之后显示的必须是当前行。
#[gpui_kit::test]
fn the_open_value_follows_the_current_row(cx: &mut TestAppContext) {
    for way in ["鼠标", "键盘", "下一行按钮"] {
        let cx = &mut cx.new_app();
        let (window, pane) = open(cx);
        plant_people(cx, window, &pane);
        cx.update(|cx| pane.update(cx, |pane, cx| pane.inspect_cell_in_record(0, 2, cx)));
        frame(cx, window);
        assert_eq!(cx.update(|cx| pane.read(cx).session.viewer_cell()), Some((0, 2)), "{way}: 前提");
        match way {
            "鼠标" => cx.update(|cx| pane.update(cx, |pane, cx| pane.cell_press(1, 2, PressMode::Plain, cx))),
            "键盘" => {
                cx.update_window(window, |_, window, cx| {
                    let focus = pane.read(cx).focus_handle();
                    window.focus(&focus, cx);
                })
                .unwrap();
                press(cx, window, "down");
            }
            _ => command(cx, window, &pane, "grid-record-next"),
        }
        frame(cx, window);
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert_eq!(pane.session.focus_cell(), Some((1, 2)), "{way}: 前提：当前格已换行");
            assert_eq!(pane.session.viewer_cell(), Some((1, 2)), "{way}: 完整值停在旧单元格");
        });
    }
}

/// 疑似缺陷 4：查询结果上显示了外键入口，点下去就要能跳；不能跳就不显示。
#[test]
fn a_query_result_never_offers_a_jump_it_cannot_make() {
    let mut grid = located_orders("SELECT id, customer_id FROM orders");
    grid.select(0, 1, false);
    assert!(grid.has_reference(), "来源表确定时给出入口");
    let reference = grid.reference(0, 1).expect("显示了入口就能跳转");
    assert_eq!((reference.table.as_str(), reference.values.clone()), ("customers", vec![Some("7".to_owned())]));
    // 同名但算出来的列不是外键本身。
    let mut grid = located_orders("SELECT id, customer_id + 1 AS customer_id FROM orders");
    grid.select(0, 1, false);
    assert!(!grid.has_reference(), "算出来的列不给入口");
    assert!(grid.reference(0, 1).is_err());
}

/// 查询结果已在后台读到来源表 orders(id, customer_id → customers.id)。
fn located_orders(sql: &str) -> session::SharedGrid {
    let schema = session::schema_from_parts(
        "sqlite",
        "",
        "orders",
        "table",
        vec![session::column_of("id", "integer", true), session::column_of("customer_id", "integer", false)],
        vec!["id".to_owned()],
    )
    .unwrap();
    let mut grid = session::SharedGrid::new();
    grid.target = GridTarget { table: String::new(), ..target("orders") };
    let token = grid.show_query_sheet(sql, vec!["id".into(), "customer_id".into()], vec![vec![Some("1".into()), Some("7".into())]], false, Some(1));
    grid.set_foreign_keys(vec![ForeignKeyInfo {
        name: "fk_customer".into(),
        columns: vec!["customer_id".into()],
        ref_schema: String::new(),
        ref_table: "customers".into(),
        ref_columns: vec!["id".into()],
    }]);
    assert!(!grid.finish_locate(token, schema), "没点解锁就不打开编辑");
    grid
}

/// 用户核对或刷新之后可以再次提交；刷新失败、写入后自动发起的重读都不算核对。
#[gpui_kit::test]
fn checking_or_refreshing_allows_the_commit_again(cx: &mut TestAppContext) {
    let (window, pane) = open(cx);
    plant_people(cx, window, &pane);
    staged_preview(cx, window, &pane);
    finish_unknown(cx, window, &pane);
    // 按 id 点得到，说明按钮画出来了。
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("grid-outcome-refresh").visible(), "表数据给出刷新");
        window.click("grid-outcome-verified", cx);
    })
    .unwrap();
    frame(cx, window);
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert!(pane.preview_open() && pane.session.commit_error().is_none(), "说明收起，预览还在");
        assert!(pane.session.confirm_request().is_ok(), "核对之后可以提交");
    });

    finish_unknown(cx, window, &pane);
    let read = |cx: &mut TestAppContext, refresh: bool, ok: bool| {
        cx.update(|cx| pane.update(cx, |pane, cx| {
            pane.verify_refresh = refresh;
            let result = if ok { Ok(people_page()) } else { Err("connection closed".to_owned()) };
            pane.apply_page_result(0, true, false, result, cx);
        }));
    };
    read(cx, true, false);
    assert!(cx.update(|cx| pane.read(cx).session.outcome_unverified()), "刷新失败仍锁着");
    read(cx, false, true);
    assert!(cx.update(|cx| pane.read(cx).session.outcome_unverified()), "不是用户发起的重读不算核对");
    read(cx, true, true);
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert!(!pane.session.outcome_unverified(), "刷新读回来就算核对过");
        assert!(pane.session.uncommitted(), "修改仍保留");
    });
    command(cx, window, &pane, "commit");
    assert!(cx.update(|cx| pane.read(cx).session.confirm_request().is_ok()));
}

fn people_page() -> (SchemaDto, PageDto, Result<CountDto, String>) {
    use crate::grid::commands::{ColumnDto, RowDto};
    let column = |name: &str, type_name: &str, primary: bool| ColumnDto {
        name: name.to_owned(),
        type_name: type_name.to_owned(),
        nullable: !primary,
        primary,
        unique: primary,
        auto: false,
        default: None,
        generated: false,
        choices: Vec::new(),
    };
    let schema = SchemaDto {
        engine: "sqlite".into(),
        database: "main".into(),
        schema: String::new(),
        name: "people".into(),
        kind: "table".into(),
        key: vec!["id".into()],
        foreign_keys: None,
        columns: vec![column("id", "integer", true), column("name", "text", false), column("note", "text", false)],
    };
    let rows = [("1", "甲", "一"), ("2", "乙", "二"), ("3", "丙", "三")]
        .into_iter()
        .map(|(id, name, note)| RowDto {
            id: id.to_owned(),
            cells: vec![("id".to_owned(), Some(id.to_owned())), ("name".to_owned(), Some(name.to_owned())), ("note".to_owned(), Some(note.to_owned()))].into_iter().collect(),
            located: true,
            locator_columns: vec!["id".to_owned()],
            locator_values: vec![Some(id.to_owned())],
        })
        .collect();
    (schema, PageDto { rows, sql: String::new(), truncated: false }, Ok(CountDto { matched: 3 }))
}

fn orders_sheet(sql: &str) -> QuerySheet {
    QuerySheet {
        sql: sql.to_owned(),
        columns: vec!["id".into(), "label".into()],
        rows: vec![vec![Some("1".into()), Some("first".into())], vec![Some("2".into()), Some("second".into())]],
        truncated: false,
        full_count: Some(2),
    }
}

/// 写入途中切到另一份查询结果：回执记到原来那份上，既不落到眼前这份，切回来也不能把写过的再写一次。
#[gpui_kit::test]
fn a_receipt_returns_to_the_result_that_sent_it(cx: &mut TestAppContext) {
    for outcome in ["成功", "失败", "结果未知", "任务中断", "写入前被拒绝"] {
        let cx = &mut cx.new_app();
        let (window, pane) = open(cx);
        let show = |cx: &mut TestAppContext, key: &str| {
            cx.update(|cx| pane.update(cx, |pane, cx| {
                pane.set_prod_target(false);
                pane.activate_result_context(key, GridTarget { table: String::new(), ..target("orders") }, orders_sheet(&format!("SELECT id, label FROM {key}")), Vec::new(), cx);
            }));
            frame(cx, window);
        };
        let stage = |cx: &mut TestAppContext, value: &str| {
            cx.update(|cx| pane.update(cx, |pane, cx| {
                pane.make_query_result_writable_for_test("id", cx);
                assert!(pane.stage_cell(0, 1, value));
            }));
        };
        show(cx, "orders");
        stage(cx, "one");
        command(cx, window, &pane, "commit");
        let (id, sql) = cx.update(|cx| pane.update(cx, |pane, _| {
            pane.committing = true;
            pane.commit_context = pane.current_context_key.clone();
            (pane.session.confirm_request().unwrap().changes[0].id.clone(), pane.session.preview_sql()[0].clone())
        }));
        show(cx, "refunds");
        stage(cx, "other");
        let mut report = unknown_report(&id, &sql);
        cx.update(|cx| pane.update(cx, |pane, cx| match outcome {
            "成功" => {
                report.failed = None;
                report.committed = true;
                report.applied.push(crate::grid::commands::StepDto { id: id.clone(), sql: sql.clone(), label: String::new(), affected: Some(1) });
                pane.finish_commit(Ok(report), cx);
            }
            "失败" => {
                let message = "UNIQUE constraint failed: orders.label";
                let failed = report.failed.as_mut().unwrap();
                failed.message = message.into();
                failed.error = crate::grid::database_failure_info(&sql, message);
                pane.finish_commit(Ok(report), cx);
            }
            "结果未知" => pane.finish_commit(Ok(report), cx),
            "任务中断" => pane.commit_interrupted(cx),
            _ => pane.finish_commit(Err("当前连接已断开".into()), cx),
        }));
        frame(cx, window);
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert!(!pane.committing());
            assert_eq!(pane.cell(0, 1), "other", "{outcome}: 眼前这份的修改不受影响");
            assert!(pane.session.uncommitted() && !pane.session.outcome_unverified(), "{outcome}");
            assert_eq!(pane.session.staged_summary().failed, 0, "{outcome}: 不在眼前这份上记失败");
        });
        show(cx, "orders");
        command(cx, window, &pane, "commit");
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert_eq!(pane.session.uncommitted(), outcome != "成功", "{outcome}: 写过的不再待提交，没写进去的保留");
            assert_eq!(pane.session.outcome_unverified(), matches!(outcome, "结果未知" | "任务中断"), "{outcome}");
            assert_eq!(pane.session.confirm_request().is_ok(), matches!(outcome, "失败" | "写入前被拒绝"), "{outcome}: 能不能再次提交");
        });
    }
}

/// 只有能证明是原列的结果列才可定位、编辑和跳转。
#[test]
fn computed_columns_are_never_taken_for_the_source_columns() {
    for (sql, usable) in [
        ("SELECT id, customer_id FROM orders", true),
        ("SELECT * FROM orders", true),
        ("SELECT o.* FROM orders o", true),
        ("SELECT DISTINCT o.id, o.\"customer_id\" AS customer_id FROM orders o", true),
        ("SELECT ID, Customer_Id FROM orders", true),
        ("SELECT id, id AS customer_id FROM orders", false),
        ("SELECT id, id customer_id FROM orders", false),
        ("SELECT id, 7 AS customer_id FROM orders", false),
        ("SELECT id, 'a, b' AS customer_id FROM orders", false),
        ("SELECT id, -customer_id AS customer_id FROM orders", false),
        ("SELECT id, \"Customer_Id\" AS customer_id FROM orders", false),
    ] {
        let mut grid = located_orders(sql);
        grid.select(0, 1, false);
        assert_eq!(grid.has_reference(), usable, "{sql}");
        assert_eq!(grid.reference(0, 1).is_ok(), usable, "{sql}");
    }
    // 主键是算出来的：按它定位会改到别的行，整份结果不可编辑。
    let grid = located_orders("SELECT id + 1 AS id, customer_id FROM orders");
    assert!(grid.row_unlocated(0));
    assert_eq!(grid.readonly_reason(), "grid.status.unlocated");
}

/// 认得行数上限和修饰词，不等于把后面算出来的列当成原列；别的方言里同一个词是列名。
#[test]
fn modifiers_do_not_hide_a_computed_column() {
    use super::unlock_parity_tests::editable_after_unlock;
    for (engine, sql, editable) in [
        ("sqlserver", "SELECT TOP 5 id, id AS label FROM orders", Some(vec!["id"])),
        ("sqlserver", "SELECT DISTINCT TOP 5 PERCENT label AS id, label FROM orders", None),
        ("mysql", "SELECT SQL_NO_CACHE id, 'x' AS label FROM orders", Some(vec!["id"])),
        ("mysql", "SELECT HIGH_PRIORITY id, label FROM orders", Some(vec!["id", "label"])),
        // MySQL 里 SQL_CACHE 是列名，id 是它的别名，不是主键；MariaDB 里才是修饰词。
        ("mysql", "SELECT SQL_CACHE id, label FROM orders", None),
        ("mariadb", "SELECT SQL_CACHE id, label FROM orders", Some(vec!["id", "label"])),
        ("postgres", "SELECT high_priority id, label FROM orders", None),
        ("sqlite", "SELECT top id, label FROM orders", None),
    ] {
        assert_eq!(editable_after_unlock(engine, sql), editable, "{engine}: {sql}");
    }
}
