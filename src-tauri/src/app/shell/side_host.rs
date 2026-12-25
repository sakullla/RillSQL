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
use crate::app::views::writes::Report;
use crate::app::{Effect, FocusTarget};
use crate::application::AppServices;

/// 结构、管理、Redis 与 MongoDB 标签各自的页面。标签开着就留着，关掉就放掉。
#[derive(Clone)]
pub(super) enum ToolPane {
    Structure(Entity<StructurePane>),
    Admin(Entity<AdminPane>),
    Redis(Entity<RedisPane>),
    Mongo(Entity<MongoPane>),
}

impl ToolPane {
    fn kind(&self) -> WorkItemKind {
        match self {
            Self::Structure(_) => WorkItemKind::Structure,
            Self::Admin(_) => WorkItemKind::Admin,
            Self::Redis(_) => WorkItemKind::Redis,
            Self::Mongo(_) => WorkItemKind::Mongo,
        }
    }

    pub fn id(&self) -> EntityId {
        match self {
            Self::Structure(pane) => pane.entity_id(),
            Self::Admin(pane) => pane.entity_id(),
            Self::Redis(pane) => pane.entity_id(),
            Self::Mongo(pane) => pane.entity_id(),
        }
    }

    /// 已经发出、还没有结果的写入。
    pub fn writing(&self, cx: &App) -> bool {
        match self {
            Self::Structure(pane) => pane.read(cx).executing(),
            Self::Admin(pane) => pane.read(cx).executing(),
            Self::Redis(pane) => pane.read(cx).writing(),
            Self::Mongo(pane) => pane.read(cx).writing(),
        }
    }

    /// 有一次写入结果未知，还没核对。
    fn unverified(&self, cx: &App) -> bool {
        match self {
            Self::Structure(pane) => pane.read(cx).outcome_unverified(),
            Self::Admin(pane) => pane.read(cx).outcome_unverified(),
            Self::Redis(pane) => pane.read(cx).outcome_unverified(),
            Self::Mongo(pane) => pane.read(cx).outcome_unverified(),
        }
    }

    fn take_report(&self, cx: &mut App) -> Option<Report> {
        match self {
            Self::Structure(pane) => pane.update(cx, |pane, _| pane.runs().take_report()),
            Self::Admin(pane) => pane.update(cx, |pane, _| pane.runs().take_report()),
            Self::Redis(pane) => pane.update(cx, |pane, _| pane.runs().take_report()),
            Self::Mongo(pane) => pane.update(cx, |pane, _| pane.runs().take_report()),
        }
    }
}

/// 一个标签的页面。`epoch` 与标签一致：标签 id 会被回收，不能只按 id 认。
pub(super) struct ToolTab {
    pub epoch: u64,
    pub pane: ToolPane,
}

/// 一侧的视图宿主。表数据不在这里：每个表标签自己有一张网格。
/// 结构、管理、Redis 与 MongoDB 这四个是这一侧正在显示（或最近显示过）的页面，
/// 由 `show_tool_tab` 换成活动标签自己的那一个；还没有标签认领时是一个空页面。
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
    fn forget_applied(&mut self, kind: WorkItemKind) {
        match kind {
            WorkItemKind::Redis => self.applied_redis = None,
            WorkItemKind::Mongo => self.applied_mongo = None,
            _ => self.applied_tool = None,
        }
    }

    pub fn new(slot: usize, services: &Arc<AppServices>, menu: &MenuSink, window: &mut Window, cx: &mut Context<Workbench>) -> Self {
        let query = Self::build_query(slot, services, menu, window, cx);
        Self {
            query,
            structure: Self::build_structure(services, cx),
            admin: Self::build_admin(services, cx),
            redis: Self::build_redis(services, cx),
            mongo: Self::build_mongo(services, cx),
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

    fn build_admin(services: &Arc<AppServices>, cx: &mut Context<Workbench>) -> Entity<AdminPane> {
        let pane = cx.new(|_| AdminPane::new(Arc::clone(services)));
        // 页面释放时观察随之失效，不用另外保存订阅。
        cx.observe(&pane, |_, _, cx| cx.notify()).detach();
        pane
    }

    fn build_mongo(services: &Arc<AppServices>, cx: &mut Context<Workbench>) -> Entity<MongoPane> {
        let pane = cx.new(|_| MongoPane::new(Arc::clone(services)));
        cx.observe(&pane, |_, _, cx| cx.notify()).detach();
        pane
    }

    /// 这一侧现在指着的某类页面。
    fn tool(&self, kind: WorkItemKind) -> Option<ToolPane> {
        Some(match kind {
            WorkItemKind::Structure => ToolPane::Structure(self.structure.clone()),
            WorkItemKind::Admin => ToolPane::Admin(self.admin.clone()),
            WorkItemKind::Redis => ToolPane::Redis(self.redis.clone()),
            WorkItemKind::Mongo => ToolPane::Mongo(self.mongo.clone()),
            WorkItemKind::Table | WorkItemKind::Overview | WorkItemKind::Query => return None,
        })
    }

    fn point_at(&mut self, pane: &ToolPane) {
        match pane {
            ToolPane::Structure(pane) => self.structure = pane.clone(),
            ToolPane::Admin(pane) => self.admin = pane.clone(),
            ToolPane::Redis(pane) => self.redis = pane.clone(),
            ToolPane::Mongo(pane) => self.mongo = pane.clone(),
        }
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
        cx.observe(&structure, |_, _, cx| cx.notify()).detach();
        structure
    }

    /// 键空间偏好按连接保存：几个标签开着同一条连接时，一个改了其余马上用同一份，之后再存也不会带回旧值。
    fn build_redis(services: &Arc<AppServices>, cx: &mut Context<Workbench>) -> Entity<RedisPane> {
        let owner = cx.entity().downgrade();
        let redis = cx.new(|pane_cx| {
            let origin = pane_cx.entity_id();
            let mut pane = RedisPane::new(Arc::clone(services));
            pane.set_prefs_sink(Arc::new(move |connection: &str, prefs, cx: &mut App| {
                let (owner, connection) = (owner.clone(), connection.to_owned());
                cx.defer(move |cx| {
                    let Some(owner) = owner.upgrade() else { return };
                    let others: Vec<_> = owner.read(cx).redis_panes().into_iter().filter(|pane| pane.entity_id() != origin).collect();
                    for pane in others {
                        pane.update(cx, |pane, cx| pane.adopt_prefs(&connection, &prefs, cx));
                    }
                });
            }));
            pane
        });
        // 键浏览器里双击、回车或菜单「在新标签中固定打开」留下的请求：在这里取走并新建固定的 Redis 标签。
        cx.observe(&redis, |this, redis, cx| {
            this.drain_redis_open_requests(&redis, cx);
            this.drain_redis_leave(&redis, cx);
            cx.notify();
        })
        .detach();
        redis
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

    /// 结构页跟着自己的标签走，按实体找它现在在哪一侧。
    pub(super) fn focus_structure(&mut self, structure: EntityId, cx: &mut Context<Self>) -> bool {
        let tab = self.tool_tabs.iter().find(|(_, tab)| tab.pane.id() == structure).map(|(id, _)| id.clone());
        if let Some(side) = tab.and_then(|id| self.model.side_of(&id)) {
            return self.reach_side(side, cx);
        }
        match self.hosts.iter().position(|host| host.structure.entity_id() == structure) {
            Some(host) => self.focus_host(host, cx),
            None => false,
        }
    }

    /// 所有还在的工具页面：标签各自的、两侧还没有标签认领的，以及标签已关但写入没结束的。
    fn tool_panes(&self) -> Vec<ToolPane> {
        let idle = self.hosts.iter().flat_map(|host| [WorkItemKind::Structure, WorkItemKind::Admin, WorkItemKind::Redis, WorkItemKind::Mongo].into_iter().filter_map(|kind| host.tool(kind)));
        let mut panes: Vec<ToolPane> = self.tool_tabs.values().map(|tab| tab.pane.clone()).chain(self.departed.iter().cloned()).collect();
        for pane in idle {
            if panes.iter().all(|known| known.id() != pane.id()) {
                panes.push(pane);
            }
        }
        panes
    }

    pub(super) fn structure_panes(&self) -> Vec<Entity<StructurePane>> {
        self.tool_panes().into_iter().filter_map(|pane| if let ToolPane::Structure(pane) = pane { Some(pane) } else { None }).collect()
    }

    pub(super) fn admin_panes(&self) -> Vec<Entity<AdminPane>> {
        self.tool_panes().into_iter().filter_map(|pane| if let ToolPane::Admin(pane) = pane { Some(pane) } else { None }).collect()
    }

    pub(super) fn redis_panes(&self) -> Vec<Entity<RedisPane>> {
        self.tool_panes().into_iter().filter_map(|pane| if let ToolPane::Redis(pane) = pane { Some(pane) } else { None }).collect()
    }

    pub(super) fn mongo_panes(&self) -> Vec<Entity<MongoPane>> {
        self.tool_panes().into_iter().filter_map(|pane| if let ToolPane::Mongo(pane) = pane { Some(pane) } else { None }).collect()
    }

    /// 关窗口、装更新之前要等的事：任何标签里的读写，不只是眼前这一个。
    pub(super) fn note_tools_running(&mut self, cx: &App) {
        let (mut redis, mut mongo, mut writing) = (false, false, false);
        for pane in self.tool_panes() {
            writing |= pane.writing(cx);
            match &pane {
                ToolPane::Redis(pane) => redis |= pane.read(cx).running(),
                ToolPane::Mongo(pane) => mongo |= pane.read(cx).running(),
                ToolPane::Structure(_) | ToolPane::Admin(_) => {}
            }
        }
        self.model.redis_running = redis;
        self.model.mongo_running = mongo;
        self.model.tools_writing = writing;
    }

    fn build_tool(&mut self, kind: WorkItemKind, cx: &mut Context<Self>) -> Option<ToolPane> {
        let services = Arc::clone(&self.services);
        Some(match kind {
            WorkItemKind::Structure => {
                let pane = SideHost::build_structure(&services, cx);
                let (locale, naming, templates) = (self.model.locale(), self.model.settings.to_settings().index_naming, self.model.column_templates.clone());
                pane.update(cx, |pane, _| {
                    pane.set_locale(locale);
                    pane.set_index_naming(naming);
                    pane.set_templates(templates);
                });
                ToolPane::Structure(pane)
            }
            WorkItemKind::Admin => ToolPane::Admin(SideHost::build_admin(&services, cx)),
            WorkItemKind::Redis => ToolPane::Redis(SideHost::build_redis(&services, cx)),
            WorkItemKind::Mongo => ToolPane::Mongo(SideHost::build_mongo(&services, cx)),
            WorkItemKind::Table | WorkItemKind::Overview | WorkItemKind::Query => return None,
        })
    }

    /// 让当前侧显示这个标签自己的页面；第一次显示时才建立。
    pub(super) fn show_tool_tab(&mut self, id: &str, epoch: u64, kind: WorkItemKind, cx: &mut Context<Self>) {
        if self.tool_tabs.get(id).is_some_and(|tab| tab.epoch != epoch || tab.pane.kind() != kind) {
            self.release_tool_tab(id, cx);
        }
        let pane = match self.tool_tabs.get(id) {
            Some(tab) => tab.pane.clone(),
            None => {
                let idle = self.host().tool(kind).filter(|pane| !self.claimed(pane.id()));
                let Some(pane) = idle.or_else(|| self.build_tool(kind, cx)) else { return };
                self.tool_tabs.insert(id.to_owned(), ToolTab { epoch, pane: pane.clone() });
                pane
            }
        };
        self.host_mut().point_at(&pane);
    }

    fn claimed(&self, pane: EntityId) -> bool {
        self.tool_tabs.values().any(|tab| tab.pane.id() == pane) || self.departed.iter().any(|gone| gone.id() == pane)
    }

    /// 宿主不再指着这个页面：换成一个空的，免得同一个页面被两侧认作自己的。
    fn unpoint(&mut self, pane: &ToolPane, cx: &mut Context<Self>) {
        for slot in 0..self.hosts.len() {
            if self.hosts[slot].tool(pane.kind()).is_some_and(|shown| shown.id() == pane.id()) {
                if let Some(blank) = self.build_tool(pane.kind(), cx) {
                    self.hosts[slot].point_at(&blank);
                }
                self.hosts[slot].forget_applied(pane.kind());
            }
        }
    }

    /// 标签关掉了：放掉它的页面。写入还没结束的先留着，等结果回来用通知说明。
    fn release_tool_tab(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(ToolTab { pane, .. }) = self.tool_tabs.remove(id) else { return };
        if let ToolPane::Redis(redis) = &pane {
            redis.update(cx, |pane, _| pane.stop_background());
        }
        // 结果未知又没核对的，用户可能在别的标签上没看到过：关掉时也说一声。
        if pane.writing(cx) || pane.unverified(cx) {
            self.departed.push(pane.clone());
        }
        self.unpoint(&pane, cx);
    }

    /// 关掉的标签放掉页面；已经关掉的标签里，写入有了结果就通知。
    pub(super) fn settle_tool_tabs(&mut self, cx: &mut Context<Self>) {
        let gone: Vec<String> =
            self.tool_tabs.iter().filter(|(id, tab)| !self.model.tabs.iter().any(|open| &open.id == *id && open.epoch == tab.epoch)).map(|(id, _)| id.clone()).collect();
        for id in gone {
            self.release_tool_tab(&id, cx);
        }
        let mut departed = std::mem::take(&mut self.departed);
        departed.retain(|pane| {
            if pane.writing(cx) {
                return true;
            }
            if let Some(report) = pane.take_report(cx) {
                let (key, detail) = report.notice();
                // 同时回来几份结果时都要看得到，不能只剩最后一份。
                let earlier = std::mem::take(&mut self.closed_reports);
                self.closed_reports = if earlier.is_empty() { detail } else { format!("{earlier}; {detail}") };
                self.model.notice_key = Some(key);
                self.model.notice_detail = self.closed_reports.clone();
                cx.notify();
            }
            false
        });
        self.departed = departed;
        self.closed_reports.clear();
    }

    #[cfg(test)]
    pub(super) fn holds_pane(&self, pane: EntityId) -> bool {
        self.tool_panes().iter().any(|held| held.id() == pane)
    }

    /// 某个标签的页面。
    pub(super) fn tool_tab(&self, id: &str) -> Option<&ToolPane> {
        self.tool_tabs.get(id).map(|tab| &tab.pane)
    }

    /// 页面属于哪个标签。
    pub(super) fn tab_of_pane(&self, pane: EntityId) -> Option<String> {
        self.tool_tabs.iter().find(|(_, tab)| tab.pane.id() == pane).map(|(id, _)| id.clone())
    }

    /// 常用字段模板只有外壳这一份：启动读回与每次改动之后发给所有结构页。
    pub(super) fn share_templates(&mut self, cx: &mut Context<Self>) {
        for structure in self.structure_panes() {
            if structure.read(cx).templates() != &self.model.column_templates {
                let templates = self.model.column_templates.clone();
                structure.update(cx, |pane, cx| {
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
        // 页面跟着标签走：原来那一侧不再指着它，到了那边由 `show_tool_tab` 接上。
        // 没应用的改动、预览、正在执行的写入都在页面里，原样带过去。
        if let Some(pane) = self.tool_tab(&tab.id).cloned() {
            self.unpoint(&pane, cx);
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

    /// 分屏收起后，空出来的那套宿主重新核对该显示谁，下次分屏从头打开。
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
