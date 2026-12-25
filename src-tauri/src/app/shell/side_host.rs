//! 分屏里每一侧的视图宿主、页签条状态，以及按侧执行命令、换侧和搬动标签的入口。
//! 归属规则见 `split`。

use std::sync::Arc;

use gpui_kit::{App, AppContext as _, Context, Entity, EntityId, FocusHandle, IntoElement, Render, Window};

use super::model::WorkItemKind;
use super::split::PaneSide;
use super::view::{jump_sink, record_choice_sink, Workbench};
use crate::app::model::ObjectTarget;
use crate::app::views::admin::AdminPane;
use crate::app::views::grid::{GridTarget, MenuSink};
use crate::app::views::mongo::MongoPane;
use crate::app::views::query::QueryPane;
use crate::app::views::redis::RedisPane;
use crate::app::views::structure::StructurePane;
use crate::app::{Effect, FocusTarget};
use crate::application::AppServices;

/// 一侧的视图宿主。表数据不在这里：每个表标签自己有一张网格。
pub(super) struct SideHost {
    pub query: Entity<QueryPane>,
    pub structure: Entity<StructurePane>,
    pub admin: Entity<AdminPane>,
    pub redis: Entity<RedisPane>,
    pub mongo: Entity<MongoPane>,
    pub applied_tool: Option<String>,
    pub applied_redis: Option<String>,
    pub applied_mongo: Option<String>,
    pub admin_link: Option<(String, bool)>,
    /// 上一次渲染时（活动查询工作项, 查询窄侧栏是否打开）：关闭时把焦点还给编辑器。
    pub query_side_seen: Option<(Option<String>, bool)>,
    /// 这一侧内容卡片的焦点容器：键盘在哪一侧里只看它。
    pub focus: FocusHandle,
    /// 库概览列表：单击行后获得焦点，方向键移动选中，回车执行主操作（与双击相同）。
    pub overview_focus: FocusHandle,
}

/// 一条页签条自己的滚动与列表按钮位置。跨帧保存，不能每帧新建句柄。
#[derive(Default)]
pub(super) struct StripState {
    /// 工作项页签条的横向滚动。跨帧保存偏移，不能每帧新建句柄；
    /// Ctrl+Tab、新建或关闭之后要把当前页签滚进可视区。
    pub scroll: gpui_kit::ScrollHandle,
    /// 上一次已经请求过滚动的（当前页签 id，页签数量）。两者都没变就不再新增请求。
    pub seen: Option<(String, usize)>,
    /// 还没确认进入视口的当前页签：几何要等下一帧才量得出来，所以请求会挂着，
    /// 直到它在列表视口里（或超过帧数上限——零宽视口确认不了，必须自己停下，
    /// 否则每帧都要一帧重绘）。确认之后不再动滚动位置，用户手动横向滚开不会被拉回。
    pub pending: Option<crate::ui::tabs::Reveal>,
    /// 标签列表按钮上一帧的位置：弹层贴着它弹出。
    pub anchor: std::rc::Rc<std::cell::Cell<Option<gpui_kit::Bounds<gpui_kit::Pixels>>>>,
}

/// 换侧后等键盘落进新的一侧，最多几帧。
const SIDE_KEYBOARD_FRAMES: u8 = 4;

impl SideHost {
    pub fn new(slot: usize, services: &Arc<AppServices>, menu: &MenuSink, window: &mut Window, cx: &mut Context<Workbench>) -> Self {
        let query = Self::build_query(slot, services, menu, window, cx);
        let structure = Self::build_structure(services, cx);
        Self {
            query,
            structure,
            admin: cx.new(|_| AdminPane::new(Arc::clone(services))),
            redis: Self::build_redis(services, cx),
            mongo: cx.new(|_| MongoPane::new(Arc::clone(services))),
            applied_tool: None,
            applied_redis: None,
            applied_mongo: None,
            admin_link: None,
            query_side_seen: None,
            focus: cx.focus_handle(),
            overview_focus: cx.focus_handle(),
        }
    }

    fn build_query(slot: usize, services: &Arc<AppServices>, menu: &MenuSink, window: &mut Window, cx: &mut Context<Workbench>) -> Entity<QueryPane> {
        let query = cx.new(|cx| QueryPane::new(Arc::clone(services), window, cx));
        let jump = jump_sink(cx.entity().downgrade(), super::view::JumpSource::Host(slot));
        let record = record_choice_sink(cx.entity().downgrade());
        let export_owner = cx.entity().downgrade();
        let export: crate::app::views::grid::ActionSink = Arc::new(move |cx: &mut App| {
            if let Some(owner) = export_owner.upgrade() {
                owner.update(cx, |view, cx| {
                    if view.focus_host(slot, cx) {
                        view.perform("open-exchange", cx);
                    }
                });
            }
        });
        // 编辑器里 Ctrl/⌘+点击对象的出口：查询页只解析出对象，树定位和结构页由外壳负责。
        let definition_owner = cx.entity().downgrade();
        let menu = menu.clone();
        query.update(cx, |pane, cx| {
            pane.set_grid_menu_sink(menu, cx);
            pane.set_grid_jump_sink(jump, cx);
            pane.set_record_choice(None, record, cx);
            pane.set_grid_export_sink(export, cx);
            pane.set_definition_sink(std::rc::Rc::new(move |link: crate::ui::ObjectLink, cx: &mut App| {
                if let Some(owner) = definition_owner.upgrade() {
                    owner.update(cx, |view, cx| {
                        if view.focus_host(slot, cx) {
                            view.go_to_definition(link, cx);
                        }
                    });
                }
            }));
        });
        query
    }

    fn build_structure(services: &Arc<AppServices>, cx: &mut Context<Workbench>) -> Entity<StructurePane> {
        let data_owner = cx.entity().downgrade();
        let struct_query_owner = cx.entity().downgrade();
        let struct_nav_owner = cx.entity().downgrade();
        let structure = cx.new(|pane_cx| {
            let host = pane_cx.entity_id();
            let mut pane = StructurePane::new(Arc::clone(services));
            pane.set_shell_overlay_host(true);
            pane.set_data_sink(Arc::new(move |cx: &mut App| {
                if let Some(owner) = data_owner.upgrade() {
                    owner.update(cx, |view, cx| {
                        if view.focus_structure(host, cx) {
                            view.perform("switch-to-data", cx);
                        }
                    });
                }
            }));
            pane.set_query_sink(Arc::new(move |target: GridTarget, sql: String, cx: &mut App| {
                if let Some(owner) = struct_query_owner.upgrade() {
                    owner.update(cx, |view, cx| {
                        if !view.focus_structure(host, cx) {
                            return;
                        }
                        view.model.open_bound_query(
                            sql,
                            (!target.connection_id.is_empty()).then_some(target.connection_id),
                            (!target.connection_name.is_empty()).then_some(target.connection_name),
                            (!target.database.is_empty()).then_some(target.database),
                            (!target.engine.is_empty()).then_some(target.engine),
                        );
                        view.model.shell.focus = crate::app::FocusTarget::Editor;
                        view.adopt_shell(Effect::None, cx);
                        view.query().update(cx, |q, _| q.request_focus());
                        view.persist_if_needed(cx);
                        cx.notify();
                    });
                }
            }));
            let templates_owner = struct_nav_owner.clone();
            pane.set_templates_sink(Arc::new(move |change: crate::ddl::templates::TemplateChange, cx: &mut App| {
                if let Some(owner) = templates_owner.upgrade() {
                    owner.update(cx, |view, cx| {
                        view.model.column_templates.apply(change);
                        view.persist_if_needed(cx);
                    });
                }
                // 发出改动的结构页还在更新中，等它结束再把结果发给两侧。
                let owner = templates_owner.clone();
                cx.defer(move |cx| {
                    if let Some(owner) = owner.upgrade() {
                        owner.update(cx, |view, cx| view.share_templates(cx));
                    }
                });
            }));
            pane.set_structure_nav_sink(Arc::new(move |target: GridTarget, cx: &mut App| {
                if let Some(owner) = struct_nav_owner.upgrade() {
                    owner.update(cx, |view, cx| {
                        if !view.focus_structure(host, cx) {
                            return;
                        }
                        let spec = ObjectTarget::new(
                            target.connection_id,
                            target.connection_name,
                            target.database,
                            target.schema,
                            target.table,
                            target.engine,
                            target.environment,
                        )
                        .spec();
                        view.perform(&format!("open-structure-for:{spec}"), cx);
                    });
                }
            }));
            pane
        });
        structure
    }

    /// 键空间偏好按连接保存：两侧开着同一条连接时，一侧改了另一侧马上用同一份，之后再存也不会带回旧值。
    fn build_redis(services: &Arc<AppServices>, cx: &mut Context<Workbench>) -> Entity<RedisPane> {
        let owner = cx.entity().downgrade();
        cx.new(|pane_cx| {
            let origin = pane_cx.entity_id();
            let mut pane = RedisPane::new(Arc::clone(services));
            pane.set_prefs_sink(Arc::new(move |connection: &str, prefs, cx: &mut App| {
                let (owner, connection) = (owner.clone(), connection.to_owned());
                cx.defer(move |cx| {
                    let Some(owner) = owner.upgrade() else { return };
                    let others: Vec<_> = owner.read(cx).hosts.iter().map(|host| host.redis.clone()).filter(|pane| pane.entity_id() != origin).collect();
                    for pane in others {
                        pane.update(cx, |pane, cx| pane.adopt_prefs(&connection, &prefs, cx));
                    }
                });
            }));
            pane
        })
    }
}

/// 页签条的缓存视图。内容仍由工作台构建（状态和命令都在工作台），这里只提供一个独立的实体边界：
/// 用 `.cached()` 挂进工作台后，只有它自己被通知（工作台被通知时转告、悬停变化）才重建。
/// 缓存视图在 prepaint 阶段才画，工作台的 render 已经结束，可以在这里借用工作台。
pub(super) struct TabStripHost {
    workbench: gpui_kit::WeakEntity<Workbench>,
    /// 分屏时画哪一侧的标签；None 是标题栏里的整条。
    side: Option<PaneSide>,
}

impl TabStripHost {
    pub fn build(side: Option<PaneSide>, cx: &mut Context<Workbench>) -> Entity<Self> {
        let workbench = cx.entity().downgrade();
        cx.new(|_| Self { workbench, side })
    }
}

impl Render for TabStripHost {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match self.workbench.upgrade() {
            Some(workbench) => {
                let side = self.side;
                workbench.update(cx, |workbench, cx| match side {
                    Some(side) => {
                        workbench.drawing_other_side = side != workbench.model.side();
                        let strip = workbench.at_side(side, |workbench| workbench.tab_strip(window, cx));
                        workbench.drawing_other_side = false;
                        strip
                    }
                    None => workbench.tab_strip(window, cx),
                })
            }
            None => gpui_kit::div().into_any_element(),
        }
    }
}


impl Workbench {
    pub(super) fn host(&self) -> &SideHost {
        &self.hosts[self.model.host_of(self.model.side())]
    }

    pub(super) fn host_mut(&mut self) -> &mut SideHost {
        &mut self.hosts[self.model.host_of(self.model.side())]
    }

    pub(super) fn host_at(&self, side: PaneSide) -> &SideHost {
        &self.hosts[self.model.host_of(side)]
    }

    /// 当前侧的查询页。
    pub(super) fn query(&self) -> Entity<QueryPane> {
        self.host().query.clone()
    }

    pub(super) fn structure(&self) -> Entity<StructurePane> {
        self.host().structure.clone()
    }

    pub(super) fn admin(&self) -> Entity<AdminPane> {
        self.host().admin.clone()
    }

    pub(super) fn redis(&self) -> Entity<RedisPane> {
        self.host().redis.clone()
    }

    pub(super) fn mongo(&self) -> Entity<MongoPane> {
        self.host().mongo.clone()
    }

    /// 某个标签所在那一侧的查询页。
    pub(super) fn query_of(&self, id: &str) -> Entity<QueryPane> {
        self.host_at(self.model.side_of(id).unwrap_or(self.model.side())).query.clone()
    }

    /// 替某一侧做一件事，做完当前侧不变。期间按当前侧解析的一切都指向 `side`。
    pub(super) fn at_side<R>(&mut self, side: PaneSide, run: impl FnOnce(&mut Self) -> R) -> R {
        if !self.model.split_on() || side == self.model.side() {
            return run(self);
        }
        self.model.swap_sides();
        let out = run(self);
        if self.model.split_on() && self.model.side() == side {
            self.model.swap_sides();
        }
        out
    }

    /// 一套宿主发回外壳的命令：在它自己那一侧执行，用户此刻在看哪一侧都不影响。
    pub(crate) fn perform_from(&mut self, host: usize, id: &str, cx: &mut Context<Self>) {
        let side = self.model.side_of_host(host);
        self.at_side(side, |this| this.perform_command(id, cx));
        self.settle(cx);
    }

    /// 切到某一侧：之后的命令、上下文栏与导出来源都归它。
    pub(super) fn focus_side(&mut self, side: PaneSide, cx: &mut Context<Self>) -> bool {
        if !self.model.focus_side(side) {
            return false;
        }
        if self.model.shell.focus == FocusTarget::Sidebar {
            self.model.shell.focus = self.model.active_tab().map_or(FocusTarget::Editor, |tab| tab.kind.focus());
        }
        self.side_keyboard = SIDE_KEYBOARD_FRAMES;
        self.settle(cx);
        cx.notify();
        true
    }

    /// 某套宿主里的动作：它那一侧先成为当前侧，动作随后落在那里。
    /// 返回 false 时没有换过去（当前侧的确认还没处理），动作不能继续，否则会落到别的一侧。
    pub(super) fn focus_host(&mut self, host: usize, cx: &mut Context<Self>) -> bool {
        let side = self.model.side_of_host(host);
        self.reach_side(side, cx)
    }

    /// 结构页实体换侧时整个搬走，按实体找它现在在哪一侧。
    pub(super) fn focus_structure(&mut self, structure: EntityId, cx: &mut Context<Self>) -> bool {
        match self.hosts.iter().position(|host| host.structure.entity_id() == structure) {
            Some(host) => self.focus_host(host, cx),
            None => false,
        }
    }

    /// 常用字段模板只有外壳这一份：启动读回与每次改动之后发给两侧的结构页。
    pub(super) fn share_templates(&mut self, cx: &mut Context<Self>) {
        for host in &self.hosts {
            if host.structure.read(cx).templates() != &self.model.column_templates {
                let templates = self.model.column_templates.clone();
                host.structure.update(cx, |pane, cx| {
                    pane.set_templates(templates);
                    cx.notify();
                });
            }
        }
    }

    pub(super) fn notify_strips(&mut self, cx: &mut Context<Self>) {
        self.tab_strip_host.update(cx, |_, cx| cx.notify());
        for strip in &self.side_strips {
            strip.update(cx, |_, cx| cx.notify());
        }
    }

    /// 此刻在画哪条页签条（`strips` 的下标）。
    pub(super) fn strip_index(&self) -> usize {
        if self.model.split_shown() { 1 + self.model.side().index() } else { 0 }
    }

    /// 分屏命令；认不出时返回 false。
    pub(super) fn split_command(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        match id {
            "split-move-tab" => {
                let target = self.model.tab_menu_target.take().or_else(|| self.model.active_tab.clone());
                self.model.close_menu();
                match target {
                    Some(id) => {
                        self.move_tab(&id, cx);
                    }
                    None => {
                        self.model.notice_key = Some("shell.split.needTwo");
                        self.model.notice_detail.clear();
                    }
                }
            }
            "split-focus-other" => {
                if self.model.split_on() {
                    let side = self.model.side().other();
                    self.reach_side(side, cx);
                } else {
                    self.model.notice_key = Some("shell.split.single");
                    self.model.notice_detail.clear();
                }
            }
            "split-reset" => {
                self.model.reset_split_ratio();
                self.persist_if_needed(cx);
            }
            _ => return false,
        }
        cx.notify();
        true
    }

    /// 把标签放到另一侧；没有分屏时就此分成左右两侧。做不到时说明原因，什么都不动。
    pub(super) fn move_tab(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        // 执行、提交与编辑状态以各页面此刻的为准。
        self.settle(cx);
        if !self.may_move_tabs(cx) {
            return false;
        }
        let Some(tab) = self.model.tabs.iter().find(|tab| tab.id == id).cloned() else { return false };
        let from = self.model.host_of(tab.side);
        let block = self.model.move_block(id).or_else(|| self.carry_tab(&tab, from, cx).err());
        if let Some(key) = block {
            self.model.notice_key = Some(key);
            self.model.notice_detail.clear();
            cx.notify();
            return false;
        }
        let fresh = !self.model.split_on();
        self.model.place_tab(id);
        // 目录还没读过时不补：空清单会让查询页以为连接已被删除。
        let known = self.hosts.iter().any(|host| host.query.read(cx).targets_known());
        if fresh && known && self.model.split_on() {
            // 另一套查询页平时不跟着目录刷新：启用时补上连接清单与对象索引。
            self.sync_navigation_index(cx);
        }
        if self.model.split_on() && !self.model.split_fits() {
            self.model.notice_key = Some("shell.split.merged");
            self.model.notice_detail.clear();
        }
        self.side_keyboard = SIDE_KEYBOARD_FRAMES;
        self.persist_if_needed(cx);
        self.settle(cx);
        cx.notify();
        true
    }

    /// 搬动标签在视图宿主里的状态；表数据与概览的状态不在宿主里，不用搬。
    fn carry_tab(&mut self, tab: &super::model::WorkItem, from: usize, cx: &mut Context<Self>) -> Result<(), &'static str> {
        let to = 1 - from;
        if tab.kind == WorkItemKind::Query {
            let query = self.hosts[from].query.clone();
            let moved = query.update(cx, |pane, cx| pane.detach_tab(&tab.id, cx)).ok_or("shell.split.editing")?;
            self.hosts[to].query.update(cx, |pane, cx| pane.attach_tab(moved, cx));
            return Ok(());
        }
        // 这几类页面每侧只有一个实体：正在画这个标签时整个实体换过去，否则到了那边再按规格打开。
        let spec = tab.spec.as_deref().unwrap_or_default();
        let identity = || super::model::item_identity(tab.kind, spec);
        let (left, right) = self.hosts.split_at_mut(1);
        let (source, dest) = if from == 0 { (&mut left[0], &mut right[0]) } else { (&mut right[0], &mut left[0]) };
        match tab.kind {
            WorkItemKind::Structure | WorkItemKind::Admin => {
                let item = format!("{}#{}", tab.id, tab.epoch);
                if tab.kind == WorkItemKind::Admin {
                    if source.admin.read(cx).bound_item() == item {
                        std::mem::swap(&mut source.admin, &mut dest.admin);
                        std::mem::swap(&mut source.admin_link, &mut dest.admin_link);
                    }
                } else {
                    if source.structure.read(cx).executing() || dest.structure.read(cx).executing() {
                        return Err("shell.split.running");
                    }
                    if dest.structure.read(cx).pending_changes() > 0 {
                        return Err("shell.split.structureDirty");
                    }
                    if source.structure.read(cx).bound_item() == item {
                        std::mem::swap(&mut source.structure, &mut dest.structure);
                    }
                }
                // 两边都按自己的活动标签重新核对绑定；已经绑着同一个标签时不会重置。
                source.applied_tool = None;
                dest.applied_tool = None;
            }
            WorkItemKind::Redis => {
                if source.redis.read(cx).running() || dest.redis.read(cx).running() {
                    return Err("shell.split.running");
                }
                if source.applied_redis.is_some() && source.applied_redis == identity() {
                    std::mem::swap(&mut source.redis, &mut dest.redis);
                    std::mem::swap(&mut source.applied_redis, &mut dest.applied_redis);
                }
            }
            WorkItemKind::Mongo => {
                if source.mongo.read(cx).running() || dest.mongo.read(cx).running() {
                    return Err("shell.split.running");
                }
                if dest.applied_mongo.is_some() && dest.mongo.read(cx).editor_open() {
                    return Err("shell.split.documentOpen");
                }
                if source.applied_mongo.is_some() && source.applied_mongo == identity() {
                    std::mem::swap(&mut source.mongo, &mut dest.mongo);
                    std::mem::swap(&mut source.applied_mongo, &mut dest.applied_mongo);
                }
            }
            WorkItemKind::Table | WorkItemKind::Overview | WorkItemKind::Query => {}
        }
        Ok(())
    }

    /// 另一侧也要跟着整理：对齐查询标签、按需打开工具页。它的查询页这时不接按键与命令。
    pub(super) fn settle_background(&mut self, cx: &mut Context<Self>) {
        let split = self.model.split_on();
        if split {
            let other = self.model.side().other();
            self.background_side = true;
            self.at_side(other, |this| {
                this.sync_query(cx);
                this.ensure_tool(cx);
                this.ensure_redis(cx);
                this.ensure_mongo(cx);
                this.ensure_overview(cx);
                this.note_admin_link(cx);
                this.consume_structure(cx);
            });
            self.background_side = false;
        } else {
            self.retire_idle_host(cx);
        }
        let current = self.model.host_of(self.model.side());
        for (slot, host) in self.hosts.iter().enumerate() {
            let background = split && slot != current;
            host.query.update(cx, |pane, cx| pane.set_background(background, cx));
        }
        for (id, pane) in &self.table_panes {
            let background = split && self.model.side_of(id) != Some(self.model.side());
            pane.update(cx, |pane, _| pane.set_background(background));
        }
    }

    /// 分屏收起后，空出来的那套宿主放掉已关闭标签的状态，下次分屏从头打开。
    fn retire_idle_host(&mut self, cx: &mut Context<Self>) {
        let idle = 1 - self.model.host_of(PaneSide::Left);
        let locale = self.model.locale();
        let host = &mut self.hosts[idle];
        host.applied_tool = None;
        host.applied_redis = None;
        host.applied_mongo = None;
        host.admin_link = None;
        if host.query.read(cx).holds_tabs() {
            host.query.update(cx, |pane, cx| {
                let _ = pane.prepare(&[], None, locale, false, cx);
            });
        }
    }

    /// 键盘走到哪一侧，哪一侧就是当前侧；反过来，点了另一侧的空白或按钮时键盘跟过去。
    pub(super) fn follow_side_keyboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut pending = std::mem::take(&mut self.side_keyboard);
        let side = self.model.side();
        let changed = std::mem::replace(&mut self.side_seen, side) != side;
        if !self.model.split_shown() {
            return;
        }
        let across = self.host_at(side.other()).focus.contains_focused(window, cx);
        // 打开了另一侧已有的标签、跳转返回等：键盘还在原来那一侧的内容里就跟过去；在侧栏里则不动。
        if changed && across {
            pending = pending.max(SIDE_KEYBOARD_FRAMES);
        }
        if pending > 0 {
            if self.host_at(side).focus.contains_focused(window, cx) {
                return;
            }
            // 焦点请求要等那一侧再画一帧才生效；几帧后仍没有控件接手，就停在卡片上。
            self.side_keyboard = pending - 1;
            if self.side_keyboard == 0 {
                window.focus(&self.host_at(side).focus.clone(), cx);
            } else {
                self.restore_focus(window, cx);
            }
            cx.notify();
        } else if across && !self.reach_side(side.other(), cx) {
            // 当前侧的确认还没处理：键盘送回去。
            self.side_keyboard = SIDE_KEYBOARD_FRAMES;
            self.restore_focus(window, cx);
        } else if across {
            self.side_keyboard = 0;
            self.side_seen = side.other();
        }
    }

    /// 没有具体控件可给时键盘落在哪个容器上：分屏时是当前侧的卡片，否则是整个内容区。
    pub(super) fn content_focus(&self) -> FocusHandle {
        if self.model.split_shown() { self.host().focus.clone() } else { self.focus.clone() }
    }
}
