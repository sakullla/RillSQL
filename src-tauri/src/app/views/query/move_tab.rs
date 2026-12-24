//! 查询标签换到另一侧：草稿、编辑器（含撤销记录）、结果、固定结果、未提交修改与各项界面选择整套搬走。

use super::*;

/// 从一侧查询页取出、准备放进另一侧的一个标签。
pub struct DetachedQuery {
    id: String,
    tab: desk::DetachedTab,
    editor: Option<Entity<SqlEditor>>,
    link: Option<DraftLink>,
    contexts: crate::app::views::grid::DetachedContexts,
    run_transaction: Option<crate::query::commands::TransactionReport>,
    run_effects: Option<Vec<Option<crate::transaction::TransactionEffect>>>,
    stale: bool,
    side: Option<SideState>,
    file_path: Option<std::path::PathBuf>,
    diagnostic: Option<diagnostic::LocalDiagnostic>,
    layout: Option<ResultLayout>,
    axis: Option<SplitAxis>,
    ratio: Option<f32>,
    saved: Vec<(String, String)>,
}

impl QueryPane {
    /// 取出一个标签。执行中、正在写入或格子里的输入还不能落成修改时返回 None，什么都不动。
    pub fn detach_tab(&mut self, id: &str, cx: &mut Context<Self>) -> Option<DetachedQuery> {
        if self.desk.running_ids().iter().any(|running| running == id) || self.committing_tab(cx).as_deref() == Some(id) {
            return None;
        }
        let prefix = Desk::tab_context_prefix(id);
        let shown = self.grid.read(cx).current_context_key().is_some_and(|key| key.starts_with(&prefix));
        if shown && !self.grid.update(cx, |grid, cx| grid.settle_edit(cx)) {
            return None;
        }
        self.capture_tab(id, cx);
        let contexts = self.grid.update(cx, |grid, _| grid.detach_contexts(&prefix));
        let Some(tab) = self.desk.detach_tab(id) else {
            self.grid.update(cx, |grid, _| grid.attach_contexts(contexts));
            return None;
        };
        self.editor_watch.remove(id);
        self.run_clock.remove(id);
        self.batch_controls.remove(id);
        self.tab_connections.remove(id);
        self.tab_connection_names.remove(id);
        self.marks_seen.remove(id);
        let (saved, kept) = std::mem::take(&mut self.pending_saved).into_iter().partition(|(tab, _)| tab == id);
        self.pending_saved = kept;
        if self.captured.as_ref().is_some_and(|(tab, ..)| tab == id) {
            self.captured = None;
        }
        cx.notify();
        Some(DetachedQuery {
            id: id.to_owned(),
            tab,
            editor: self.editors.remove(id),
            link: self.links.remove(id),
            contexts,
            run_transaction: self.run_transactions.remove(id),
            run_effects: self.run_effects.remove(id),
            stale: self.stale_results.remove(id),
            side: self.side.remove(id),
            file_path: self.file_paths.remove(id),
            diagnostic: self.local_diagnostics.remove(id),
            layout: self.result_layout.remove(id),
            axis: self.split_axis.remove(id),
            ratio: self.split_ratios.remove(id),
            saved,
        })
    }

    /// 放进从另一侧取出的标签。
    pub fn attach_tab(&mut self, moved: DetachedQuery, cx: &mut Context<Self>) {
        let id = moved.id;
        self.desk.attach_tab(moved.tab);
        self.grid.update(cx, |grid, _| grid.attach_contexts(moved.contexts));
        if let Some(editor) = moved.editor {
            self.attach_editor(&id, editor, cx);
        }
        fn put<T>(map: &mut HashMap<String, T>, id: &str, value: Option<T>) {
            if let Some(value) = value {
                map.insert(id.to_owned(), value);
            }
        }
        put(&mut self.links, &id, moved.link);
        put(&mut self.run_transactions, &id, moved.run_transaction);
        put(&mut self.run_effects, &id, moved.run_effects);
        put(&mut self.side, &id, moved.side);
        put(&mut self.file_paths, &id, moved.file_path);
        put(&mut self.local_diagnostics, &id, moved.diagnostic);
        put(&mut self.result_layout, &id, moved.layout);
        put(&mut self.split_axis, &id, moved.axis);
        put(&mut self.split_ratios, &id, moved.ratio);
        if moved.stale {
            self.stale_results.insert(id.clone());
        }
        self.pending_saved.extend(moved.saved);
        cx.notify();
    }

    /// 编辑器里还没收回的输入先写进草稿。
    fn capture_tab(&mut self, id: &str, cx: &App) {
        let Some(editor) = self.editors.get(id) else { return };
        let text = editor.read(cx).value(cx);
        self.desk.set_tab_draft(id, &text);
        if let Some(link) = self.links.get_mut(id) {
            link.dirty |= link.editor != text;
            link.editor = text;
        }
    }

    /// 外壳已经送来过连接清单。
    pub fn targets_known(&self) -> bool {
        self.targets_known
    }

    /// 还有标签的状态留在这个查询页里。
    pub fn holds_tabs(&self) -> bool {
        !self.desk.tab_ids().is_empty()
    }

    /// 这一侧不是当前侧：键盘、输入焦点的请求都不生效，免得从用户正在用的那一侧抢走焦点。
    pub fn set_background(&mut self, background: bool, cx: &mut Context<Self>) {
        self.background = background;
        self.grid.update(cx, |grid, _| grid.set_background(background));
    }
}
