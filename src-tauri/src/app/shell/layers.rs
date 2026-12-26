//! 分屏时，确认层开着就不能换侧、搬动标签或改变导出来源：要先处理完。
//! 单栏里换标签不受影响，确认留在原来的标签上。

use gpui_kit::{App, Context, Window};

use super::model::WorkItemKind;
use super::split::PaneSide;
use super::view::Workbench;
use crate::app::AppPage;

impl Workbench {
    /// 盖住整个窗口的确认、表单或面板。菜单、命令面板与帮助不算：命令正是从那里发出的。
    fn window_layer_open(&self, cx: &App) -> bool {
        let model = &self.model;
        model.exchange_open
            || model.tag_manager.is_some()
            || model.conn_modal.open
            || model.password_prompt.is_some()
            || model.close_prompt.is_some()
            || model.transaction_guard.is_some()
            || model.connections.confirm_delete
            || model.group_delete.is_some()
            || !model.open_choices.is_empty()
            || model.history.confirm_open()
            || model.ddl_view.as_ref().is_some_and(|view| !view.copy_only)
            || model.danger.is_some()
            || model.snippets.pending_delete.is_some()
            || self.object_editor_open(cx)
    }

    /// 只有按钮、自己不取焦点的确认层：打开那一刻键盘进去，否则回车还落在后面的编辑器或表格上。
    /// 关掉时键盘若还在层里，回到打开前的地方；命令已经把它放到别处就不动。
    pub(super) fn hold_dialog_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let model = &self.model;
        let open = model.close_prompt.is_some()
            || model.transaction_guard.is_some()
            || model.connections.confirm_delete
            || model.group_delete.is_some()
            || !model.open_choices.is_empty()
            || model.history.confirm_open()
            || model.ddl_view.as_ref().is_some_and(|view| !view.copy_only);
        if open && self.dialog_from.is_none() {
            self.dialog_from = Some(window.focused(cx));
            window.focus(&self.dialog_focus, cx);
        } else if !open {
            if let Some(from) = self.dialog_from.take() {
                if self.dialog_focus.contains_focused(window, cx) {
                    match from {
                        Some(from) => window.focus(&from, cx),
                        None => self.restore_focus(window, cx),
                    }
                }
            }
        }
    }

    /// 某一侧正在显示的页面里，有没有等用户拿主意的确认：风险确认、提交预览、结构变更预览、键与文档的写入确认。
    /// 已经确认、正在写入的不算，那时换侧由各页面自己的规则决定。
    fn side_layer_open(&self, side: PaneSide, cx: &App) -> bool {
        let Some(tab) = self.model.active_on(side) else { return false };
        let host = self.host_at(side);
        match tab.kind {
            WorkItemKind::Query => {
                let query = host.query.read(cx);
                query.awaiting_risk_confirmation() || query.awaiting_commit_confirmation(cx)
            }
            WorkItemKind::Table => self.table_panes.get(&tab.id).is_some_and(|pane| pane.read(cx).awaiting_commit_confirmation()),
            WorkItemKind::Structure => host.structure.read(cx).has_modal_overlay(),
            WorkItemKind::Admin => host.admin.read(cx).awaiting_confirmation(),
            WorkItemKind::Redis => host.redis.read(cx).confirm_open(),
            WorkItemKind::Mongo => host.mongo.read(cx).awaiting_choice(),
            WorkItemKind::Overview => false,
        }
    }

    /// 现在离不开当前侧。同一侧里换标签不受影响：确认留在原来的标签上，标签上有“等待执行确认”。
    /// 窗口太窄合并成一栏时，页面里的确认只属于它的标签，与单栏一样；盖住整个窗口的仍要先处理。
    fn layer_holds(&self, cx: &App) -> bool {
        let work = matches!(self.model.shell.page, AppPage::Workspace | AppPage::Structure);
        self.window_layer_open(cx) || (work && self.model.strips_split() && self.side_layer_open(self.model.side(), cx))
    }

    /// 把此刻能不能换侧告诉模型。打开对象的路很多，都在模型里到同一处激活标签，由那里拦。
    /// 命令执行前、整理前后各记一次：确认可能在页面自己的事件里打开或关上。
    pub(super) fn note_layers(&mut self, cx: &App) {
        let held = self.model.split_on() && self.layer_holds(cx);
        self.model.hold_side(held);
    }

    /// 用户要到某一侧去：已经在那里或换过去了返回 true；被确认层拦下返回 false，什么都不动。
    pub(super) fn reach_side(&mut self, side: PaneSide, cx: &mut Context<Self>) -> bool {
        self.note_layers(cx);
        if self.model.side_refused(side) {
            cx.notify();
            return false;
        }
        if self.model.split_on() && side != self.model.side() {
            return self.focus_side(side, cx);
        }
        true
    }

    /// 用户点了一个标签：激活它。被拦下时返回 false。
    pub(super) fn reach_tab(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        self.note_layers(cx);
        let reached = self.model.activate_item(id);
        cx.notify();
        reached
    }

    /// 搬动标签会同时改变两侧显示的内容，哪一侧有确认都不行。
    pub(super) fn may_move_tabs(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.window_layer_open(cx) && !PaneSide::BOTH.into_iter().any(|side| self.side_layer_open(side, cx)) {
            return true;
        }
        self.model.close_menu();
        self.model.notice_key = Some("shell.split.layerOpen");
        self.model.notice_detail.clear();
        cx.notify();
        false
    }

    /// 导出面板认的那一侧：面板开着时是打开它的那一侧，之后当前侧怎么变都不影响。
    pub(super) fn exchange_side(&self) -> PaneSide {
        let origin = self.exchange_origin().and_then(|tab| self.model.side_of(tab));
        origin.filter(|_| self.model.exchange_open).unwrap_or(self.model.side())
    }
}
