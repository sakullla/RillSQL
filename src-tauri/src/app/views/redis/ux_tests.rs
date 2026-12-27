//! 2026-11-20 体验问题（R10–R14、R18、R19）：类型筛选立即生效、选键不闪、左表右值、诊断表、双击与高亮。
//! 只注入模型状态，不连真实 Redis；渲染走 GPUI 无头窗口。

use super::*;
use crate::adapters::redis::keys::KeyValuePair;
fn services(name: &str) -> (Arc<AppServices>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("rillsql-redis-ux-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
    (services, dir)
}

pub(super) fn key(name: &str, key_type: &str) -> RedisKeyInfo {
    RedisKeyInfo { name: name.into(), key_type: key_type.into(), ttl_ms: Some(-1) }
}

pub(super) fn hash_detail(pairs: &[(&str, &str)]) -> RedisKeyDetail {
    RedisKeyDetail {
        key_type: "hash".into(),
        ttl_ms: Some(-1),
        value: RedisValue::Hash { entries: pairs.iter().map(|(f, v)| KeyValuePair { field: (*f).into(), value: (*v).into() }).collect() },
        total: Some(pairs.len() as u64 + 300),
        next: Some("7".into()),
        memory: None,
        encoding: None,
    }
}

pub(super) fn open(cx: &mut gpui_kit::TestAppContext, width: f32, setup: impl FnOnce(&mut RedisPane) + 'static) -> (gpui_kit::AnyWindowHandle, Entity<RedisPane>, std::path::PathBuf) {
    let (services, dir) = services("render");
    cx.update(gpui_kit::init);
    let (window, view) = cx.update(|cx| {
        let bounds = gpui_kit::Bounds { origin: gpui_kit::Point::default(), size: gpui_kit::size(px(width), px(900.)) };
        gpui_kit::open_window(
            gpui_kit::WindowOptions { window_bounds: Some(gpui_kit::WindowBounds::Windowed(bounds)), ..Default::default() },
            cx,
            |_window, cx| {
                cx.new(|_| {
                    let mut pane = RedisPane::new(services);
                    pane.connection_id = "cache".into();
                    pane.connection_name = "订单缓存".into();
                    setup(&mut pane);
                    pane
                })
            },
        )
        .expect("window")
    });
    (window, view, dir)
}

/// R19：确认之后、写入之前再核对一次：发现值已被改过就不写，提示刷新。
#[gpui_kit::test]
fn a_write_rejected_by_the_second_check_reports_stale(cx: &mut gpui_kit::TestAppContext) {
    let (_window, view, dir) = open(cx, 1280., |pane| {
        pane.selected = "h".into();
        pane.detail_key = "h".into();
    });
    cx.update(|cx| {
        view.update(cx, |pane, cx| {
            pane.finish_mutate(Ok(None), cx);
            assert!(pane.stale_value, "标记为过期，给出刷新入口");
            assert!(pane.error().contains("没有写入"), "{}", pane.error());
            assert!(pane.note().is_empty() || !pane.note().contains("已执行"), "{}", pane.note());
        })
    });
    let _ = std::fs::remove_dir_all(dir);
}
