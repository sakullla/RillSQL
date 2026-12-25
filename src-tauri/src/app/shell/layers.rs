//! 确认层开着时它独占操作：要先处理完，才能切换标签、换侧、搬动标签或改变导出来源。
//! 用户的每个入口（快捷键、命令、点击、拖动、键盘走位）都先问这里。后台回执不受影响。

use gpui_kit::{App, Context};

use super::model::{same_item_identity, WorkItemKind};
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
            WorkItemKind::Admin => host.admin.read(cx).session.preview_open(),
            WorkItemKind::Redis => host.redis.read(cx).confirm_open(),
            WorkItemKind::Mongo => host.mongo.read(cx).confirm_open(),
            WorkItemKind::Overview => false,
        }
    }

    /// 现在离不开当前标签和当前侧。
    fn layer_holds(&self, cx: &App) -> bool {
        let work = matches!(self.model.shell.page, AppPage::Workspace | AppPage::Structure);
        self.window_layer_open(cx) || (work && self.side_layer_open(self.model.side(), cx))
    }

    fn refuse_for_layer(&mut self, cx: &mut Context<Self>) -> bool {
        self.model.close_menu();
        self.model.notice_key = Some("shell.split.layerOpen");
        self.model.notice_detail.clear();
        cx.notify();
        false
    }

    /// 用户要到某一侧去：已经在那里或换过去了返回 true；被确认层拦下返回 false，什么都不动。
    pub(super) fn reach_side(&mut self, side: PaneSide, cx: &mut Context<Self>) -> bool {
        if !self.model.split_on() || side == self.model.side() {
            return true;
        }
        if self.layer_holds(cx) {
            return self.refuse_for_layer(cx);
        }
        self.focus_side(side, cx)
    }

    /// 用户点了一个标签。
    pub(super) fn reach_tab(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        if self.model.active_tab.as_deref() == Some(id) || !self.layer_holds(cx) {
            return true;
        }
        self.refuse_for_layer(cx)
    }

    /// 搬动标签会同时改变两侧显示的内容，哪一侧有确认都不行。
    pub(super) fn may_move_tabs(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.layer_holds(cx) && !PaneSide::BOTH.into_iter().any(|side| self.side_layer_open(side, cx)) {
            return true;
        }
        self.refuse_for_layer(cx)
    }

    /// 离开当前标签或当前侧的命令被确认层拦下。整理状态时接着执行的后台动作不拦。
    pub(super) fn command_held(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let leaves = matches!(id, "next-tab" | "prev-tab" | "split-move-tab" | "split-focus-other") || id.starts_with("select-tab-") || self.opens_across(id);
        if !leaves || self.is_settling() || !self.layer_holds(cx) {
            return false;
        }
        !self.refuse_for_layer(cx)
    }

    /// 要打开的对象已经在另一侧有标签：执行它就等于换侧。
    fn opens_across(&self, id: &str) -> bool {
        const OPENERS: [(&str, WorkItemKind); 4] = [
            ("open-table:", WorkItemKind::Table),
            ("open-structure-for:", WorkItemKind::Structure),
            ("open-redis:", WorkItemKind::Redis),
            ("open-mongo:", WorkItemKind::Mongo),
        ];
        let Some((kind, spec)) = OPENERS.into_iter().find_map(|(prefix, kind)| Some((kind, id.strip_prefix(prefix)?))) else { return false };
        let side = self.model.side();
        self.model.split_on() && self.model.tabs.iter().any(|tab| tab.side != side && tab.kind == kind && same_item_identity(kind, tab.spec.as_deref(), spec))
    }

    /// 导出面板认的那一侧：面板开着时是打开它的那一侧，之后当前侧怎么变都不影响。
    pub(super) fn exchange_side(&self) -> PaneSide {
        let origin = self.exchange_origin().and_then(|tab| self.model.side_of(tab));
        origin.filter(|_| self.model.exchange_open).unwrap_or(self.model.side())
    }
}
