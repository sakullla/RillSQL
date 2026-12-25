//! 欢迎、连接、历史、设置与命令面板这些整页的共同规则：读取与失败不冒充空清单，
//! 没画出来的操作拿不到焦点，做不了的命令写明原因且不执行。

use super::*;
use crate::app::views::connections::ListState;

fn page(cx: &mut gpui_kit::TestAppContext, width: f32) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<super::super::view::Workbench>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("rillsql-pages-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (window, view) = open_workbench_sized(cx, services_at(&dir), false, width, 800.);
    (window, view, dir)
}

/// 清单正在读、读取失败、确实为空是三种画面；失败写出原因，重试后回到“正在读取”并重新排队。
#[gpui_kit::test]
fn an_unread_or_failed_connection_list_is_not_an_empty_one(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = page(cx, 1280.);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.perform("connections", cx));
        window.render_frame(cx);
        assert!(window.try_find("launcher-loading").is_some(), "还没读完：页面说正在读取");
        assert!(window.try_find("explorer-list-loading").is_some(), "侧栏同样");
        assert!(window.try_find("launcher-empty-new").is_none() && window.try_find("explorer-empty").is_none(), "不能说没有连接");

        view.update(cx, |view, cx| {
            view.model.connections.list_failure = Some("database is locked".into());
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("launcher-list-failed").is_some());
        assert!(window.try_find("explorer-list-failed").is_some());
        assert!(window.try_find("launcher-empty-new").is_none(), "读取失败也不是空清单");

        view.update(cx, |view, _| {
            let _ = view.model.dispatch("conn-refresh");
            assert_eq!(view.model.connections.list_state(), ListState::Loading, "重试时先回到读取中");
            assert!(view.model.pending.iter().any(|job| matches!(job, PendingJob::RefreshConnections)), "重试真的会再读一次");
            view.model.connections.loaded = true;
        });
        window.render_frame(cx);
        assert!(window.try_find("launcher-empty-new").is_some(), "读到空清单才说没有连接");
        assert!(window.try_find("explorer-empty").is_some());
    })
    .unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

/// 最后一条连接刚删掉、对象树还留着它的焦点时，顶部不再把它当作“目标缺失”警告。
#[test]
fn a_deleted_connection_is_not_offered_as_the_target() {
    let (mut model, _) = pg_orders_model();
    model.tabs.clear();
    model.active_tab = None;
    model.connections.loaded = true;
    let (id, ..) = model.nav_focus_connection_display().expect("夹具：对象树焦点在一条连接里");
    model.connections.rows = vec![record_for(&id, "shop", Engine::Postgres)];
    assert!(model.nav_focus_connection_display().is_some(), "夹具：对象树焦点还在这条连接上");
    assert!(model.visible_workspace_context().is_some(), "连接还在时照常显示目标");
    model.connections.rows.clear();
    assert!(model.nav_focus_connection_display().is_some());
    assert!(model.visible_workspace_context().is_none(), "没有连接时不显示目标");
}

/// 做不了的命令排在能用的之后并写明原因；回车不执行，面板也不关。
#[gpui_kit::test]
fn blocked_commands_come_last_with_a_reason_and_do_not_run(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = page(cx, 1280.);
    let mut blocked_at = 0;
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.perform("command-palette", cx);
            view.model.set_palette_scope(super::super::model::PaletteScope::Commands);
            let entries = view.model.palette_entries();
            let first = entries.iter().position(|entry| entry.blocked).expect("没有标签时有做不了的命令");
            assert!(entries[first..].iter().all(|entry| entry.blocked), "能用的都排在前面");
            assert!(entries[first..].iter().all(|entry| !entry.detail.trim().is_empty()), "每条都写明原因");
            let run = entries.iter().position(|entry| entry.id == "execute-query").unwrap();
            assert!(run >= first, "没有查询标签时执行不可用");
            blocked_at = run;
            cx.notify();
        });
        // 先画一帧让搜索框就位，再把当前行移到这条命令上。
        window.render_frame(cx);
        view.update(cx, |view, cx| {
            view.model.palette_index = blocked_at;
            cx.notify();
        });
        window.render_frame(cx);
        let before = view.read(cx).model.executions;
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(view.read(cx).model.shell.palette_open, "面板不关，原因仍看得到");
        assert_eq!(view.read(cx).model.executions, before, "没有执行");

        view.update(cx, |view, cx| {
            view.model.shell.close_overlay();
            view.perform("new-query", cx);
            assert!(view.model.command_blocked("execute-query").is_none(), "打开查询标签后可用");
        });
    })
    .unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

/// 输入 `>` 只看命令后按 End：当前行到末项，并滚进看得见的地方，原因读得到。
#[gpui_kit::test]
fn end_scrolls_to_the_last_blocked_command(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = page(cx, 1280.);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.perform("command-palette", cx));
        window.render_frame(cx);
        window.input(">", cx);
        window.render_frame(cx);
        let last = view.read(cx).model.palette_entries().len() - 1;
        window.press("end", cx);
        window.render_frame(cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).model.palette_index, last);
        let row = window.find(gpui_kit::SharedString::from(format!("pal-{last}"))).bounds();
        let list = window.find("palette-list").bounds();
        assert!(row.bottom() <= list.bottom() + gpui_kit::px(1.5) && row.top() >= list.top(), "末项在可视区里：{row:?} / {list:?}");
    })
    .unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

/// 目录还在读时搜索没有命中：说正在读取，读完才说没有匹配。
#[test]
fn the_palette_keeps_loading_apart_from_no_match() {
    let (mut model, _) = pg_orders_model();
    let _ = model.dispatch("command-palette");
    model.set_field(DraftField::PaletteQuery, "zzzz-nothing".into());
    model.nav_loading = 1;
    assert!(model.palette_entries().is_empty());
    assert_eq!(model.palette_empty_key(), "ui.objectSearch.loading");
    model.nav_loading = 0;
    assert_eq!(model.palette_empty_key(), "ui.palette.noMatch");
}

/// 两行列表，每行尾部一个操作；焦点句柄由外面持有，才能认出 Tab 停在谁身上。
struct RowsProbe {
    handles: [gpui_kit::FocusHandle; 2],
    current: usize,
}

impl gpui_kit::Render for RowsProbe {
    fn render(&mut self, _: &mut gpui_kit::Window, _: &mut gpui_kit::Context<Self>) -> impl gpui_kit::IntoElement {
        use crate::ui::kit;
        use gpui_kit::{InteractiveElement as _, ParentElement as _, Styled as _, TestSupportExt as _};
        let mut list = gpui_kit::div().id("rows").size_full();
        for (index, handle) in self.handles.iter().enumerate() {
            let group = format!("row-{index}");
            let action = kit::icon_button(("row-action", index), gpui_kit::assets::IconName::Copy, "Copy", |_, _, _| {}).track_focus(handle);
            list = list.child(
                gpui_kit::div()
                    .id(("row", index))
                    .test_support()
                    .group(group.clone())
                    .w_full()
                    .h(gpui_kit::px(32.))
                    .child(kit::row_actions(group, index == self.current).child(action)),
            );
        }
        list.child(gpui_kit::div().id("away").test_support().w_full().h(gpui_kit::px(32.)))
    }
}

/// 行尾操作只画在当前行和悬停行上：Tab 不会停在没画出来的按钮上；当前行换了，可达的操作跟着换。
#[gpui_kit::test]
fn tab_reaches_the_actions_of_the_current_row_only(cx: &mut gpui_kit::TestAppContext) {
    let (window, view) = cx.update(|cx| {
        gpui_kit::init(cx);
        let bounds = gpui_kit::Bounds { origin: gpui_kit::Point::default(), size: gpui_kit::size(gpui_kit::px(400.), gpui_kit::px(200.)) };
        let options = gpui_kit::WindowOptions { window_bounds: Some(gpui_kit::WindowBounds::Windowed(bounds)), ..Default::default() };
        gpui_kit::open_window(options, cx, |_, cx| {
            cx.new(|cx| RowsProbe { handles: [cx.focus_handle().tab_stop(true), cx.focus_handle().tab_stop(true)], current: 0 })
        })
        .expect("probe window")
    });
    cx.update_window(window, |_, window, cx| {
        for current in [0, 1] {
            view.update(cx, |probe, cx| {
                probe.current = current;
                cx.notify();
            });
            window.render_frame(cx);
            let handles = view.read(cx).handles.clone();
            let mut reached = false;
            // 指针离开两行：悬停行的操作本来就画出来，也可以拿到焦点。
            window.hover("away", cx);
            for _ in 0..4 {
                window.focus_next(cx);
                window.render_frame(cx);
                reached |= handles[current].is_focused(window);
                assert!(!handles[1 - current].is_focused(window), "另一行的操作没有画出来，不能拿到焦点");
            }
            assert!(reached, "当前行的操作键盘可达");
        }
    })
    .unwrap();
}

/// 焦点在历史页的按钮上时，回车只归那个按钮，不会顺带把当前行载入编辑器；没有停在按钮上时照常载入。
#[gpui_kit::test]
fn enter_on_a_page_button_does_not_also_load_the_current_row(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = page(cx, 1280.);
    let enter = || {
        gpui_kit::PlatformInput::KeyDown(gpui_kit::KeyDownEvent {
            keystroke: gpui_kit::Keystroke::parse("enter").unwrap(),
            is_held: false,
            prefer_character_input: false,
        })
    };
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.perform("history", cx);
            view.model.history.apply_list(vec![history_run("a", "select 1", "live", "ok"), history_run("b", "select 2", "live", "error")], Vec::new());
            view.model.history.selected_run = Some("a".into());
            view.model.history.preview_open = false;
            cx.notify();
        });
        window.render_frame(cx);
        let mut buttons = 0;
        for _ in 0..60 {
            window.press("tab", cx);
            window.render_frame(cx);
            let on_button = {
                let view = view.read(cx);
                view.content_holds_keyboard(window, cx) && window.find("field-HistorySearch").focused() != Some(true)
            };
            if on_button {
                buttons += 1;
                // 只发按下：按钮的点击在松开时才触发，这里只看页面有没有抢先载入。
                window.dispatch_event(enter(), cx);
                assert!(view.read(cx).model.tabs.is_empty(), "按钮上的回车不能载入当前行");
            }
        }
        assert!(buttons >= 5, "Tab 走到了页面上的按钮：{buttons}");
        let content = view.read(cx).content_focus();
        window.focus(&content, cx);
        window.render_frame(cx);
        window.press("enter", cx);
        assert_eq!(view.read(cx).model.tabs.len(), 1, "焦点不在按钮上时回车载入当前行");
    })
    .unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

/// 设置拆开重叠后一项不少：外观、编辑器、数据读取、本地数据各自的控件都在。
#[gpui_kit::test]
fn every_setting_is_still_on_exactly_one_page(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = page(cx, 1280.);
    let pages: [(&str, &[&str]); 4] = [
        ("settings-section-appearance", &["theme-light", "density-compact", "locale-zh", "editor-theme-set-studio"]),
        ("settings-section-editor", &["font-up", "hints-off", "alias-on", "settings-editor-preview", "snippet-new", "keybinding-reset-all"]),
        ("settings-section-data", &["tx-default-auto", "tx-adv-on", "field-IndexNamingNormal", "field-IndexNamingUnique", "field-IndexNamingJoiner", "page-size-up", "preview-up", "object-page-up", "null-NULL", "empty-hint", "timeout-0"]),
        ("settings-section-local", &["update-check", "settings-group-update", "settings-security"]),
    ];
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.perform("settings", cx));
        for (section, _) in &pages {
            view.update(cx, |view, cx| view.perform(section, cx));
            window.render_frame(cx);
            for (owner, ids) in &pages {
                for id in *ids {
                    assert_eq!(window.try_find(*id).is_some(), owner == section, "{id} 只该出现在 {owner}，现在看的是 {section}");
                }
            }
        }
    })
    .unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

/// 连接失败的完整原因只写在详情里：列表行给短状态，重试条不再重复同一段话。
#[gpui_kit::test]
fn the_failure_reason_is_written_out_once(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = page(cx, 1280.);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.perform("connections", cx);
            view.model.connections.loaded = true;
            view.model.connections.rows = vec![record_for("pg", "pg-demo", Engine::Postgres), record_for("my", "mysql-demo", Engine::Mysql)];
            view.model.connections.selected = Some("pg".into());
            view.model.connections.status.insert("pg".into(), LinkStatus::Failed);
            view.model.connections.failures.insert("pg".into(), "connection refused".into());
            view.model.connect_retry = Some(crate::app::shell::conn_modal::ConnectIntent::new("pg", crate::app::shell::conn_modal::ConnectAction::ConnectOnly, None));
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.find("conn-detail-failure").visible());
        let retry = window.find("launcher-connect-retry-text").label().unwrap_or_default().to_owned();
        assert!(retry.contains("pg-demo") && !retry.contains("connection refused"), "重试条只说是哪条连接：{retry}");
        // 选中别的连接时，详情里看不到这条的原因，重试条要写出来。
        view.update(cx, |view, cx| {
            view.model.connections.selected = Some("my".into());
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.find("launcher-connect-retry-text").label().unwrap_or_default().contains("connection refused"));
    })
    .unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

/// 多条连接同时失败、原因有好几行：每条都读得到自己的完整原因，只用键盘也一样。
#[gpui_kit::test]
fn every_failed_connection_can_be_read_in_full_at_every_width(cx: &mut gpui_kit::TestAppContext) {
    const REASONS: [(&str, &str); 2] = [("pg", "connection refused\n第二行：检查服务是否已启动"), ("my", "access denied\n第二行：核对用户名")];
    for width in [640., 760., 900., 1360.] {
        for board in [false, true] {
            for sidebar in [false, true] {
                let cx = &mut cx.new_app();
                let (window, view, dir) = page(cx, width);
                let what = format!("{width} 看板={board} 侧栏={sidebar}");
                cx.update_window(window, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        view.perform("connections", cx);
                        view.model.connections.loaded = true;
                        view.model.connections.rows = vec![record_for("pg", "pg-demo", Engine::Postgres), record_for("my", "mysql-demo", Engine::Mysql)];
                        for (id, reason) in REASONS {
                            view.model.connections.status.insert(id.into(), LinkStatus::Failed);
                            view.model.connections.failures.insert(id.into(), reason.into());
                        }
                        view.model.conn_board_cards = board;
                        view.model.shell.sidebar_open = sidebar && width > 720.;
                        cx.notify();
                    });
                    for (id, reason) in REASONS {
                        view.update(cx, |view, cx| {
                            view.model.connections.selected = Some(id.into());
                            cx.notify();
                        });
                        window.render_frame(cx);
                        if window.try_find("conn-detail-failure").is_none() {
                            window.click("launcher-show-detail", cx);
                            window.render_frame(cx);
                        }
                        let shown = window.find("conn-detail-failure-text").label().unwrap_or_default().to_owned();
                        assert_eq!(shown, reason, "{what} {id}");
                        for control in ["conn-detail-retry", "conn-detail-failure-edit", "conn-detail-copy-addr"] {
                            assert!(window.try_find(control).is_some(), "{what} {id}: 缺少 {control}");
                        }
                    }
                })
                .unwrap();
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}

/// 详情展开在下方时：键盘能走到开关并按下，Esc 收起；失败提示条直接带到那条连接的原因。
#[gpui_kit::test]
fn the_detail_below_opens_and_closes_from_the_keyboard(cx: &mut gpui_kit::TestAppContext) {
    let (window, view, dir) = page(cx, 760.);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.perform("connections", cx);
            view.model.connections.loaded = true;
            view.model.shell.sidebar_open = true;
            view.model.connections.rows = vec![record_for("pg", "pg-demo", Engine::Postgres), record_for("my", "mysql-demo", Engine::Mysql)];
            view.model.connections.selected = Some("my".into());
            for id in ["pg", "my"] {
                view.model.connections.status.insert(id.into(), LinkStatus::Failed);
                view.model.connections.failures.insert(id.into(), format!("{id} refused\n第二行"));
            }
            view.model.connect_retry = Some(crate::app::shell::conn_modal::ConnectIntent::new("pg", crate::app::shell::conn_modal::ConnectAction::ConnectOnly, None));
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("conn-detail").is_none(), "默认只有列表");
        let mut reached = false;
        for _ in 0..80 {
            window.press("tab", cx);
            window.render_frame(cx);
            if view.read(cx).conn_detail_focus.is_focused(window) {
                reached = true;
                break;
            }
        }
        assert!(reached, "键盘走得到开关");
        window.press("enter", cx);
        window.render_frame(cx);
        assert_eq!(window.find("conn-detail-failure-text").label().unwrap_or_default(), "my refused\n第二行");
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.try_find("conn-detail").is_none(), "Esc 收起");
        assert!(view.read(cx).conn_detail_focus.is_focused(window), "键盘回到开关上");

        window.click("launcher-connect-retry-detail", cx);
        window.render_frame(cx);
        assert_eq!(window.find("conn-detail-failure-text").label().unwrap_or_default(), "pg refused\n第二行", "带到失败的那条");
        window.click("conn-detail-failure-copy", cx);
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("pg refused\n第二行"));
        window.click("conn-detail-close", cx);
        window.render_frame(cx);
        assert!(window.try_find("conn-detail").is_none());
    })
    .unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

/// 分屏开着时，连接页与两侧的查询目标都读得到失败原因。
#[gpui_kit::test]
fn failure_reasons_stay_readable_with_a_split_workspace(cx: &mut gpui_kit::TestAppContext) {
    use super::split::{workbench, Page};
    use crate::app::shell::split::PaneSide;
    for side in PaneSide::BOTH {
        let cx = &mut cx.new_app();
        let two = workbench(cx, 1360.);
        two.split(cx, Page::Query, Page::Query, false, side);
        two.act(cx, |view, cx| {
            view.model.connections.loaded = true;
            view.model.connections.rows = vec![record_for("west", "west", Engine::Sqlite), record_for("pg", "pg-demo", Engine::Postgres)];
            view.model.connections.status.insert("pg".into(), LinkStatus::Failed);
            view.model.connections.failures.insert("pg".into(), "connection refused\n第二行".into());
            view.model.connections.selected = Some("pg".into());
            view.perform("connections", cx);
        });
        two.frames(cx);
        cx.update_window(two.window, |_, window, cx| {
            if window.try_find("conn-detail-failure").is_none() {
                window.click("launcher-show-detail", cx);
                window.render_frame(cx);
            }
            assert_eq!(window.find("conn-detail-failure-text").label().unwrap_or_default(), "connection refused\n第二行", "{side:?}");
        })
        .unwrap();
        two.done(cx);
    }
}
