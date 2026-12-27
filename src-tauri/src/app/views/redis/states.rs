//! T14：Redis 键浏览与值编辑的四态、窄宽重排与双主题双密度证据。
//! 这些用例只注入模型状态、不发网络请求；渲染走 GPUI 的无头测试窗口。

use super::*;

fn test_services(name: &str) -> (std::sync::Arc<crate::application::AppServices>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("rillsql-redis-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let services = std::sync::Arc::new(crate::application::AppServices::new(std::sync::Arc::new(
        crate::connections::Service::new_for_test(dir.join("connections.sqlite")),
    )));
    (services, dir)
}

/// 指定视口宽度开一个 Redis 面板；setup 在渲染前注入模型状态（不发网络请求）。
fn open_pane_at(
    cx: &mut gpui_kit::TestAppContext,
    services: std::sync::Arc<crate::application::AppServices>,
    width: f32,
    height: f32,
    setup: fn(&mut RedisPane),
) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<RedisPane>) {
    use gpui_kit::AppContext as _;
    cx.update(|cx| {
        let bounds = gpui_kit::Bounds {
            origin: gpui_kit::Point::default(),
            size: gpui_kit::size(gpui_kit::px(width), gpui_kit::px(height)),
        };
        let (window, pane) = gpui_kit::open_window(
            gpui_kit::WindowOptions { window_bounds: Some(gpui_kit::WindowBounds::Windowed(bounds)), ..Default::default() },
            cx,
            |_window, cx| {
                cx.new(|_| {
                    let mut pane = RedisPane::new(services);
                    setup(&mut pane);
                    pane
                })
            },
        )
        .expect("redis pane");
        (window, pane)
    })
}

/// 窄窗口：键列表与值区域交替占满整列，切换按钮在窗口内；宽窗口两栏并存且没有切换条。
#[gpui_kit::test]
fn narrow_window_swaps_the_key_list_and_the_value_area(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::test::TestWindowExt;
    let (services, dir) = test_services("narrow");
    cx.update(gpui_kit::init);

    // 注入选中键并断开连接 id：选中/切换只走本地状态，不会真的发出 READ。
    let (window, pane) = open_pane_at(cx, services.clone(), 640., 720., |pane| {
        pane.plant_key("user:1");
        pane.connection_id.clear();
    });
    let (keys, value, strip, toggle) = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            (
                window.try_find("redis-keys").is_some(),
                window.try_find("redis-value").is_some(),
                window.find("redis-nav-strip").visible(),
                window.find("redis-nav-toggle").bounds(),
            )
        })
        .unwrap();
    assert!(!keys, "窄窗口选中键后先看值区域，不把两栏挤成两条窄缝");
    assert!(value, "值区域占满整列");
    assert!(strip, "窄窗口要有切换条");
    assert!(
        f32::from(toggle.origin.x) >= -0.5 && f32::from(toggle.origin.x + toggle.size.width) <= 640.5,
        "切换按钮不能越出窗口"
    );

    cx.update_window(window, |_, window, cx| window.click("redis-nav-toggle", cx)).unwrap();
    let (keys, value, label) = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            (
                window.try_find("redis-keys").is_some(),
                window.try_find("redis-value").is_some(),
                window.find("redis-nav-toggle").label().unwrap_or_default().to_owned(),
            )
        })
        .unwrap();
    assert!(keys && !value, "切回来时键列表占满整列");
    assert_eq!(label, i18n::text(Locale::ZhCn, "redis.nav.value"), "切换按钮的文案指向要去的地方");

    // 选中键会让面板自动转到值区域（主从式：点行即看内容）。
    cx.update(|cx| pane.update(cx, |pane, cx| pane.command("redis-select:0", cx)));
    let (keys, value) = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            (window.try_find("redis-keys").is_some(), window.try_find("redis-value").is_some())
        })
        .unwrap();
    assert!(!keys && value, "窄窗口选中键后自动转到值区域");

    // 宽窗口不受这套切换影响：两栏都在，也没有切换条。
    let (window, _pane) = open_pane_at(cx, services, 1100., 720., |pane| pane.plant_key("user:1"));
    let (keys, value, strip) = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            (
                window.try_find("redis-keys").is_some(),
                window.try_find("redis-value").is_some(),
                window.try_find("redis-nav-strip").is_some(),
            )
        })
        .unwrap();
    assert!(keys && value, "宽窗口两栏并存");
    assert!(!strip, "宽窗口不需要切换条");
    let _ = std::fs::remove_dir_all(&dir);
}
