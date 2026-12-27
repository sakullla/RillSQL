//! R4 工作台：后台扫描事件、模板视图与批量预览、分隔符分组、生产确认、集群跨槽提示、诊断页与页签。
//! 只注入模型状态，不发网络请求；渲染走 GPUI 无头窗口。

use super::*;
fn services(name: &str) -> (Arc<AppServices>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("rillsql-redis-wb-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
    (services, dir)
}

/// 等后台任务（tokio 上的读写）把结果交回界面。
fn settle(cx: &mut gpui_kit::TestAppContext, view: &Entity<RedisPane>, mut ready: impl FnMut(&RedisPane) -> bool) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        cx.run_until_parked();
        if cx.update(|app| ready(view.read(app))) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn key(name: &str, key_type: &str) -> RedisKeyInfo {
    RedisKeyInfo { name: name.into(), key_type: key_type.into(), ttl_ms: Some(-1) }
}

fn pane(name: &str) -> (RedisPane, std::path::PathBuf) {
    let (services, dir) = services(name);
    let mut pane = RedisPane::new(services);
    pane.connection_id = "cache".into();
    pane.connection_name = "订单缓存".into();
    (pane, dir)
}

/// 后台扫描：事件按批并入索引（同名键原位更新），进度总数、结束状态与上限都记下；旧一轮扫描的事件被丢弃。
#[gpui_kit::test]
fn scan_events_fill_the_index_report_progress_and_ignore_stale_runs(cx: &mut gpui_kit::TestAppContext) {
    let (pane, dir) = pane("scan");
    let view = cx.update(|cx| cx.new(|_| pane));
    cx.update(|cx| {
        view.update(cx, |pane, cx| {
            pane.scan.epoch = 7;
            pane.scan.running = true;
            pane.apply_scan_events(
                vec![
                    (7, ScanEvent::Total(Some(2500))),
                    (7, ScanEvent::Batch(vec![key("a:b:1", "string"), key("a:b:2", "hash")])),
                    (6, ScanEvent::Batch(vec![key("stale", "string")])),
                    (7, ScanEvent::Batch(vec![key("a:b:1", "list")])),
                ],
                cx,
            );
            assert_eq!(pane.keys().len(), 2, "旧一轮的批次丢弃，同名键不重复");
            assert_eq!(pane.keys()[0].key_type, "list", "同名键原位更新");
            assert_eq!(pane.scan.total, Some(2500));
            assert!(pane.scan_running());
            pane.apply_scan_events(vec![(7, ScanEvent::Finished { resume: ScanResume { cursors: vec![Some(42)] }, cancelled: false, capped: true })], cx);
            assert!(!pane.scan_running());
            assert!(pane.scan_capped(), "达到上限要停下并提示模式搜索");
            assert!(!pane.scan_done(), "还有游标没读完");
            assert_eq!(pane.scan.resume.cursors, vec![Some(42)]);
            pane.apply_scan_events(vec![(7, ScanEvent::Finished { resume: ScanResume { cursors: vec![None] }, cancelled: false, capped: false })], cx);
            assert!(pane.scan_done());
            // 取消：已读结果保留，可以继续。
            pane.scan.running = true;
            pane.command("redis-scan-cancel", cx);
            assert!(!pane.scan_running());
            assert!(pane.scan.cancelled);
            assert!(pane.scan.cancel.load(Ordering::SeqCst), "后台任务收到取消标志");
            assert_eq!(pane.keys().len(), 2);
        });
    });
    let _ = std::fs::remove_dir_all(dir);
}

/// 生产标签接入所有写入确认：单键删除、命令行写命令都要输入连接名；非生产库照常一次确认。
#[gpui_kit::test]
fn production_target_requires_typing_the_connection_name(cx: &mut gpui_kit::TestAppContext) {
    cx.executor().allow_parking();
    assert!(confirm_gate(false, "", "x"));
    assert!(!confirm_gate(true, "", "x"));
    assert!(!confirm_gate(true, "y", "x"));
    assert!(confirm_gate(true, " x ", "x"));
    assert!(!confirm_gate(true, "", ""), "没有可核对的名字时不放行");
    let (pane, dir) = pane("prod");
    let view = cx.update(|cx| cx.new(|_| pane));
    cx.update(|cx| {
        view.update(cx, |pane, cx| {
            pane.plant_key("user:1");
            pane.connection_name = "订单缓存".into();
            pane.set_prod_target(true);
            pane.set_command("SET user:1 v");
            pane.command("redis-exec", cx);
            assert!(pane.confirm_open());
            pane.command("redis-confirm", cx);
            assert!(pane.confirm_open(), "生产库写命令没输入连接名不执行");
            pane.command("redis-cancel", cx);
            assert!(pane.confirm_typed.is_empty(), "取消后清掉已输入的名字");
            pane.command("redis-delete", cx);
            pane.confirm_typed = "订单缓存".into();
            pane.command("redis-confirm", cx);
            assert!(!pane.confirm_open(), "输入一致后执行");
        });
    });
    assert!(settle(cx, &view, |pane| !pane.running()));
    cx.update(|cx| {
        view.update(cx, |pane, cx| {
            // 只读命令不需要确认。
            pane.set_command("GET user:1");
            pane.command("redis-exec", cx);
            assert!(!pane.confirm_open());
        });
    });
    assert!(settle(cx, &view, |pane| !pane.running()));
    let _ = std::fs::remove_dir_all(dir);
}
