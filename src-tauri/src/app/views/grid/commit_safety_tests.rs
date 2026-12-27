//! 写入安全与四项疑似缺陷的复现：任务中断、结果未知后的再次提交、详情里的旧单元格、查询结果上的外键入口。
//! 夹具只用通用名称（people / orders）。

use super::session::GridTarget;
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
