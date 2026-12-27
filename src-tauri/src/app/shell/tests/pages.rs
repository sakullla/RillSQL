//! 欢迎、连接、历史、设置与命令面板这些整页的共同规则：读取与失败不冒充空清单，
//! 没画出来的操作拿不到焦点，做不了的命令写明原因且不执行。

use super::*;
fn page(cx: &mut gpui_kit::TestAppContext, width: f32) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<super::super::view::Workbench>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("rillsql-pages-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (window, view) = open_workbench_sized(cx, services_at(&dir), false, width, 800.);
    (window, view, dir)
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
