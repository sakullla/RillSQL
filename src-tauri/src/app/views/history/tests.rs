use super::*;
use crate::app::shell::WorkbenchModel;
use crate::app::{AppPage, Shell};

fn run(id: &str, connection: &str, status: &str) -> HistoryEntry {
    HistoryEntry {
        id: id.into(),
        sql: format!("SELECT '{id}'"),
        connection_id: connection.into(),
        connection_name: format!("demo-{connection}"),
        database_name: "shop".into(),
        engine: "sqlite".into(),
        started_at: "2026-01-01T00:00:00Z".into(),
        finished_at: None,
        status: status.into(),
        elapsed_ms: Some(20),
        summary: "example".into(),
    }
}

fn saved(id: &str) -> SavedQuery {
    SavedQuery {
        id: id.into(),
        name: format!("query-{id}"),
        sql: format!("SELECT '{id}'"),
        connection_id: id.into(),
        connection_name: format!("demo-{id}"),
        database_name: "shop".into(),
        engine: "sqlite".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
    }
}

#[test]
fn history_status_filters_separate_failures_cancellations_and_unknown_results() {
    let mut model = WorkbenchModel::new(Shell::default());
    model.shell.page = AppPage::History;
    let states = [("ok", "ok"), ("error", "failed"), ("cancelled", "cancelled"), ("unknown", "unknown"), ("running", "running")];
    model.history.apply_list(states.iter().map(|(status, _)| run(status, "one", status)).collect(), vec![]);
    for (status, filter) in states {
        assert!(model.dispatch(&format!("history-status-{filter}")).is_some());
        assert_eq!(model.history.visible_ids(), [status]);
        assert_eq!(model.history.selected_run.as_deref(), Some(status));
        assert_eq!(model.history.preview_error().is_some(), matches!(status, "unknown" | "cancelled" | "error"));
    }
    let _ = model.dispatch("history-status-all");
    assert_eq!(model.history.visible_ids().len(), states.len());
    assert!(status_matches("success", "ok"));
    assert!(status_matches("done", "ok"));
    assert!(status_matches("failed", "failed"));
    assert!(status_matches("new-wire-status", "unknown"));
}

#[test]
fn history_search_and_reload_never_leave_a_hidden_action_target() {
    let mut model = WorkbenchModel::new(Shell::default());
    model.shell.page = AppPage::History;
    let rows = vec![run("a", "first", "ok"), run("b", "removed", "error"), run("c", "first", "ok")];
    model.history.apply_list(rows.clone(), vec![]);
    assert_eq!(model.history.connection_choices(), [("first", "demo-first"), ("removed", "demo-removed")]);
    model.history.pick("c", RowPick::Extend);
    assert!(model.history.multi_selected());
    let _ = model.dispatch("history-copy-preview");
    assert_eq!(model.copied, "SELECT 'c'");
    let _ = model.dispatch("history-copy");
    assert!(model.copied.contains("SELECT 'a'") && model.copied.contains("SELECT 'c'"));
    model.history.preview_open = false;
    assert!(model.history.focus_for_action(HistorySection::Runs, "a"));
    assert!(!model.history.preview_open);
    assert_eq!(model.history.marked_ids(), ["a"]);
    model.history.pick("c", RowPick::Extend);
    let _ = model.dispatch("history-connection:removed");
    model.history.section = HistorySection::Saved;
    assert_eq!(model.history.filtered_connection_name(), Some("demo-removed"));
    model.history.section = HistorySection::Runs;
    // 过滤之前的行可能还有一个点击事件排队，不能恢复为当前记录。
    assert!(!model.history.focus_for_action(HistorySection::Runs, "a"));
    let _ = model.dispatch("history-pick:a");
    assert_eq!(model.history.marked_ids(), ["b"]);
    let _ = model.dispatch("history-copy");
    assert_eq!(model.copied, "SELECT 'b'");
    model.history.set_filter_text("not present".into());
    assert!(model.history.preview_plan(&model.known_ids()).is_none());
    assert_eq!(model.history.enter_command(), None);
    assert_eq!(model.history.delete_command(), None);
    for command in ["history-load", "history-copy", "history-delete"] {
        let _ = model.dispatch(command);
    }
    assert_eq!(model.loads, 0);
    assert_eq!(model.pending_len(), 0);
    assert!(model.copied.is_empty());
    let _ = model.dispatch("history-filter-reset");
    assert_eq!(model.history.marked_ids(), ["a"]);
    model.history.set_filter_text("first".into());
    let mut changed = rows;
    changed[0].connection_name = "another".into();
    model.history.apply_list(changed, vec![]);
    assert_eq!(model.history.selected_run.as_deref(), Some("c"));
    let _ = model.dispatch("history-load");
    assert_eq!(model.active_tab().unwrap().draft, "SELECT 'c'");
    assert_eq!(model.history.executions, 0);
}

#[test]
fn history_saved_filter_changes_keep_pinned_rename_and_delete_targets() {
    let mut model = WorkbenchModel::new(Shell::default());
    model.shell.page = AppPage::History;
    model.history.section = HistorySection::Saved;
    model.history.apply_list(vec![], vec![saved("a"), saved("b")]);
    assert!(model.history.begin_rename());
    model.history.rename_text = "updated".into();
    model.history.set_filter_text("query-b".into());
    assert_eq!(model.history.selected_saved.as_deref(), Some("b"));
    assert_eq!(model.history.rename_request().unwrap().id, "a");
    model.history.cancel_rename();
    let _ = model.dispatch("saved-delete");
    assert!(model.history.confirm_delete);
    model.history.set_filter_text("not present".into());
    assert_eq!(model.history.selected_saved, None);
    assert_eq!(model.history.delete_command(), None);
    assert!(!model.history.begin_rename());
    let _ = model.dispatch("saved-delete");
    assert!(!model.history.confirm_delete);
    assert_eq!(model.history.delete_target().as_deref(), Some("b"));
    assert_eq!(model.pending_len(), 1);
}
