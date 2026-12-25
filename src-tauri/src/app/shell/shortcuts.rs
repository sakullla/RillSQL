//! 侧栏的切换项、固定对象与最近对象。
//!
//! 身份只认 `ObjectTarget`（连接、库、模式、对象名）。打开前先确认连接可用、对象仍在：
//! 任何一步不成立都把原因留在这一行下面，不改开别的对象。界面画法在 `sidebar.rs`。

use std::collections::{BTreeMap, VecDeque};

use crate::app::model::ObjectTarget;
use crate::app::{AppPage, FocusTarget};
use crate::app::views::connections::LinkStatus;
use crate::catalog::hierarchy::NavKind;
use crate::catalog::model::Engine;
use crate::state::{SidebarState, StoredObject};

use super::conn_modal::ConnectIntent;
use super::explorer::{ExplorerItem, ExplorerRow};
use super::layout::{clamp_sidebar, SIDEBAR_DEFAULT, SIDEBAR_OVERLAY_MAX};
use super::menus::{MenuPlace, MenuTarget, NavKey, OpenMenu};
use super::model::{WorkItemKind, WorkbenchModel, WorkTool};

/// 最近对象最多记这么多条；固定的对象不在“最近”里重复显示，多记几条才补得满显示名额。
pub const RECENT_KEEP: usize = 20;
/// 侧栏“最近”一次显示的条数。
pub const RECENT_SHOWN: usize = 5;
/// 固定对象的上限：防止会话文件无限增长。
pub const PINNED_KEEP: usize = 100;
/// 侧栏“查询 / 历史”只做快速打开，最多列这么多条，完整列表在历史页。
pub const QUICK_LIST_SHOWN: usize = 50;
/// 没有记录过侧栏开合时，窗口不宽于它就默认收起。
pub const SIDEBAR_AUTO_HIDE_MAX: i32 = 960;
/// 执行结束后最多再补读几次历史：执行记录的最终状态晚于界面看到的“已结束”落库。
const HISTORY_FOLLOW_READS: u8 = 5;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SidebarSection {
    #[default]
    Objects,
    Queries,
    History,
}

impl SidebarSection {
    pub const ALL: [SidebarSection; 3] = [Self::Objects, Self::Queries, Self::History];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Objects => "objects",
            Self::Queries => "queries",
            Self::History => "history",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|section| section.as_str() == text)
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::Objects => "ui.sidebar.objects",
            Self::Queries => "ui.sidebar.queries",
            Self::History => "ui.sidebar.history",
        }
    }
}

/// 打不开的原因。三种情况分开说明，都能重试或移除。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShortcutFailure {
    ObjectMissing,
    ConnectionDeleted,
    ConnectionFailed(String),
    /// 连接在、但读不出对象是否存在（权限、超时）：不当成“已不存在”。
    CheckFailed(String),
}

impl ShortcutFailure {
    pub fn label_key(&self) -> &'static str {
        match self {
            Self::ObjectMissing => "ui.sidebar.objectMissing",
            Self::ConnectionDeleted => "ui.sidebar.connectionDeleted",
            Self::ConnectionFailed(_) => "ui.sidebar.connectionFailed",
            Self::CheckFailed(_) => "ui.sidebar.checkFailed",
        }
    }

    pub fn detail(&self) -> &str {
        match self {
            Self::ConnectionFailed(detail) | Self::CheckFailed(detail) => detail,
            _ => "",
        }
    }

    /// 连接已经删掉时重试没有意义，只给移除。
    pub fn can_retry(&self) -> bool {
        !matches!(self, Self::ConnectionDeleted)
    }
}

/// 一次“对象还在不在”的核对。视图取走后在后台读目录，结果按 `epoch` 认领。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShortcutCheck {
    pub key: String,
    pub epoch: u64,
    pub target: ObjectTarget,
    pub engine: Engine,
    kind: WorkItemKind,
}

#[derive(Clone, Debug, Default)]
pub struct SidebarShortcuts {
    pub section: SidebarSection,
    /// 用户在停靠状态下最后一次的开合；覆盖式侧栏的开合是临时的，不记在这里。
    pub open_pref: Option<bool>,
    pub pinned: Vec<ObjectTarget>,
    /// 最近打开的排在最前。
    pub recent: Vec<ObjectTarget>,
    /// “查询 / 历史”列表里键盘停着的那一行。
    pub list_cursor: Option<String>,
    failures: BTreeMap<String, ShortcutFailure>,
    queue: VecDeque<ShortcutCheck>,
    in_flight: BTreeMap<String, ShortcutCheck>,
    epoch: u64,
    /// 执行结束后还要补读几次历史。
    history_follow: u8,
    history_due: bool,
    /// 历史页自己的读写每发起或结束一次加一，用来认出过期的补读。
    history_epoch: u64,
}

/// 一个对象在侧栏里的稳定 id。
pub fn shortcut_key(target: &ObjectTarget) -> String {
    [&target.connection_id, &target.database, &target.schema, &target.name].map(String::as_str).join("\u{1}")
}

/// 工作项规格 → 对象身份。查询、概览、管理页与 Redis 没有可固定的对象。
fn item_target(kind: WorkItemKind, spec: &str) -> Option<ObjectTarget> {
    match kind {
        WorkItemKind::Table | WorkItemKind::Structure => ObjectTarget::parse(spec),
        WorkItemKind::Mongo => {
            // 集合名里允许出现 `|`，最后一段不再拆。
            let mut parts = spec.splitn(4, '|');
            let mut next = || parts.next().unwrap_or_default().to_owned();
            let (connection_id, connection_name, database, name) = (next(), next(), next(), next());
            (!connection_id.is_empty() && !name.is_empty()).then(|| ObjectTarget {
                connection_id,
                connection_name,
                database,
                name,
                ..ObjectTarget::default()
            })
        }
        _ => None,
    }
}

fn stored(target: &ObjectTarget) -> StoredObject {
    StoredObject {
        connection_id: target.connection_id.clone(),
        connection_name: target.connection_name.clone(),
        database: target.database.clone(),
        schema: target.schema.clone(),
        name: target.name.clone(),
        engine: target.engine.clone(),
    }
}

/// 会话文件里的对象清单：丢掉没有身份的条目，去重后按上限截断。
fn restored(items: &[StoredObject], keep: usize) -> Vec<ObjectTarget> {
    let mut out: Vec<ObjectTarget> = Vec::new();
    for item in items {
        if item.connection_id.trim().is_empty() || item.name.trim().is_empty() {
            continue;
        }
        let target = ObjectTarget::new(&item.connection_id, &item.connection_name, &item.database, &item.schema, &item.name, &item.engine, "");
        if !out.iter().any(|known| known.same_target(&target)) {
            out.push(target);
        }
        if out.len() == keep {
            break;
        }
    }
    out
}

impl WorkbenchModel {
    // ------------------------------------------------------------ 偏好

    pub(super) fn sidebar_snapshot(&self) -> SidebarState {
        SidebarState {
            open: self.shortcuts.open_pref,
            width: (self.sidebar_width != SIDEBAR_DEFAULT).then(|| self.sidebar_width.round() as i64),
            section: (self.shortcuts.section != SidebarSection::Objects).then(|| self.shortcuts.section.as_str().to_owned()),
            pinned_objects: self.shortcuts.pinned.iter().map(stored).collect(),
            recent_objects: self.shortcuts.recent.iter().map(stored).collect(),
        }
    }

    pub fn restore_sidebar(&mut self, state: &SidebarState) {
        self.sidebar_width = state.width.map_or(SIDEBAR_DEFAULT, |width| clamp_sidebar(width as f32));
        self.shortcuts.section = state.section.as_deref().and_then(SidebarSection::parse).unwrap_or_default();
        self.shortcuts.open_pref = state.open;
        self.shortcuts.pinned = restored(&state.pinned_objects, PINNED_KEEP);
        self.shortcuts.recent = restored(&state.recent_objects, RECENT_KEEP);
        self.shell.sidebar_open = self.sidebar_opens_at(self.viewport_width);
    }

    /// 启动或窗口变宽时侧栏该不该开着。覆盖宽度下总是收起，不一上来就盖住内容。
    pub(super) fn sidebar_opens_at(&self, width: i32) -> bool {
        width > SIDEBAR_OVERLAY_MAX && self.shortcuts.open_pref.unwrap_or(width > SIDEBAR_AUTO_HIDE_MAX)
    }

    pub fn sidebar_overlay_open(&self) -> bool {
        self.shell.sidebar_open && self.viewport_width <= SIDEBAR_OVERLAY_MAX
    }

    /// 打开侧栏并切到对象树：定位、搜索这类命令要让目标行看得见。
    pub(super) fn show_object_tree(&mut self) {
        self.shell.sidebar_open = true;
        self.shortcuts.section = SidebarSection::Objects;
    }

    /// 焦点从侧栏进到内容区：键盘跟着到当前页面，按键与命令不再作用于侧栏当前行。
    pub(super) fn leave_sidebar_focus(&mut self) {
        if self.shell.focus == FocusTarget::Sidebar {
            self.shell.focus = match self.shell.page {
                AppPage::Connections => FocusTarget::Connections,
                AppPage::Settings => FocusTarget::Settings,
                AppPage::Workspace if self.tool == WorkTool::Table => FocusTarget::Grid,
                _ => FocusTarget::Editor,
            };
        }
    }

    // ------------------------------------------------------------ 固定与最近

    pub(super) fn note_recent(&mut self, kind: WorkItemKind, spec: &str) {
        let Some(target) = item_target(kind, spec).map(|target| self.with_engine(target)) else { return };
        self.shortcuts.failures.remove(&shortcut_key(&target));
        self.shortcuts.recent.retain(|known| !known.same_target(&target));
        self.shortcuts.recent.insert(0, target);
        self.shortcuts.recent.truncate(RECENT_KEEP);
    }

    /// 集合的规格不带引擎：按连接清单补上，图标与打开方式都要用。
    fn with_engine(&self, mut target: ObjectTarget) -> ObjectTarget {
        if target.engine.is_empty() {
            if let Some(row) = self.connections.rows.iter().find(|row| row.saved.id == target.connection_id) {
                target.engine = row.saved.engine.as_str().to_owned();
            }
        }
        target
    }

    pub fn is_object_pinned(&self, target: &ObjectTarget) -> bool {
        self.shortcuts.pinned.iter().any(|known| known.same_target(target))
    }

    /// “最近”里显示的对象：已固定的不重复出现。
    pub fn recent_shown(&self) -> Vec<&ObjectTarget> {
        self.shortcuts.recent.iter().filter(|target| !self.is_object_pinned(target)).take(RECENT_SHOWN).collect()
    }

    pub fn toggle_object_pin(&mut self, target: ObjectTarget) {
        if self.is_object_pinned(&target) {
            self.shortcuts.pinned.retain(|known| !known.same_target(&target));
        } else if self.shortcuts.pinned.len() < PINNED_KEEP {
            self.shortcuts.pinned.push(target);
        }
        self.forget_stale_failures();
    }

    pub fn shortcut_target(&self, key: &str) -> Option<&ObjectTarget> {
        self.shortcuts.pinned.iter().chain(&self.shortcuts.recent).find(|target| shortcut_key(target) == key)
    }

    fn remove_shortcut(&mut self, key: &str) {
        self.shortcuts.pinned.retain(|target| shortcut_key(target) != key);
        self.shortcuts.recent.retain(|target| shortcut_key(target) != key);
        self.forget_stale_failures();
    }

    /// Delete 键：侧栏当前行是快捷对象时移除它。
    pub(super) fn shortcut_remove_command(&self) -> Option<String> {
        match self.explorer_current_row()? {
            ExplorerRow::Shortcut(key) if self.shortcuts.section == SidebarSection::Objects => Some(format!("shortcut-remove:{key}")),
            _ => None,
        }
    }

    /// 列表里已经没有的对象不再留着失败原因，也不再等它的核对结果。
    fn forget_stale_failures(&mut self) {
        let keys: std::collections::BTreeSet<String> =
            self.shortcuts.pinned.iter().chain(&self.shortcuts.recent).map(shortcut_key).collect();
        self.shortcuts.failures.retain(|key, _| keys.contains(key));
        self.shortcuts.in_flight.retain(|key, _| keys.contains(key));
        self.shortcuts.queue.retain(|check| keys.contains(&check.key));
    }

    /// 应用内删除了对象：固定与最近里的同一对象一起拿掉。
    pub(super) fn shortcuts_dropped(&mut self, connection_id: &str, database: &str, schema: &str, name: &str) {
        let doomed = |target: &ObjectTarget| target.matches_parts(connection_id, database, schema, name);
        self.shortcuts.pinned.retain(|target| !doomed(target));
        self.shortcuts.recent.retain(|target| !doomed(target));
        self.forget_stale_failures();
    }

    /// 应用内改名：同一对象换成新名字，固定顺序与最近顺序都不变。
    pub(super) fn shortcuts_renamed(&mut self, connection_id: &str, database: &str, schema: &str, old_name: &str, new_name: &str) {
        for list in [&mut self.shortcuts.pinned, &mut self.shortcuts.recent] {
            for target in list.iter_mut().filter(|target| target.matches_parts(connection_id, database, schema, old_name)) {
                target.name = new_name.to_owned();
            }
            // 新名字原来就在列表里时只留一条。
            let mut seen: Vec<ObjectTarget> = Vec::with_capacity(list.len());
            list.retain(|target| {
                let fresh = !seen.iter().any(|known| known.same_target(target));
                if fresh {
                    seen.push(target.clone());
                }
                fresh
            });
        }
        self.forget_stale_failures();
    }

    /// 连接改名后，记下的展示名跟着换；连接删除后仍能说出它原来叫什么。
    pub(super) fn shortcuts_refresh_names(&mut self) {
        let rows = &self.connections.rows;
        for target in self.shortcuts.pinned.iter_mut().chain(self.shortcuts.recent.iter_mut()) {
            if let Some(row) = rows.iter().find(|row| row.saved.id == target.connection_id) {
                if target.connection_name != row.saved.name {
                    target.connection_name = row.saved.name.clone();
                }
            }
        }
    }

    // ------------------------------------------------------------ 打开

    fn shortcut_connection_missing(&self, connection_id: &str) -> bool {
        self.connections.loaded && !self.connections.rows.iter().any(|row| row.saved.id == connection_id)
    }

    /// 这一行此刻该显示的失败原因。连接是否还在按当前清单现算，连上之后旧的连接失败自动消失。
    pub fn shortcut_failure(&self, key: &str) -> Option<ShortcutFailure> {
        let target = self.shortcut_target(key)?;
        if self.shortcut_connection_missing(&target.connection_id) {
            return Some(ShortcutFailure::ConnectionDeleted);
        }
        let failure = self.shortcuts.failures.get(key)?;
        if matches!(failure, ShortcutFailure::ConnectionFailed(_)) && self.connections.row_status(&target.connection_id) != LinkStatus::Failed {
            return None;
        }
        Some(failure.clone())
    }

    /// 正在连接或核对：行尾画转圈，重复点击不再排一次。
    pub fn shortcut_busy(&self, key: &str) -> bool {
        self.shortcuts.in_flight.contains_key(key)
            || self.connect_intents.iter().any(|intent| intent.replay.as_deref().and_then(shortcut_open_key).is_some_and(|(_, open)| open == key))
    }

    /// 打开快捷对象要先有连接：没连上时排队，连上后原样重放。
    pub(super) fn shortcut_intent(&self, id: &str) -> Option<ConnectIntent> {
        let (_, key) = shortcut_open_key(id)?;
        let target = self.shortcut_target(key)?;
        Some(ConnectIntent::new(target.connection_id.clone(), super::conn_modal::ConnectAction::Run, None).with_replay(id))
    }

    /// 连接失败：把原因记到发起这次连接的快捷对象上。
    pub(super) fn shortcuts_connect_failed(&mut self, failed: &[ConnectIntent]) {
        for intent in failed {
            let Some((_, key)) = intent.replay.as_deref().and_then(shortcut_open_key) else { continue };
            let reason = self.connections.failures.get(&intent.connection_id).cloned().unwrap_or_default();
            self.shortcuts.failures.insert(key.to_owned(), ShortcutFailure::ConnectionFailed(reason));
        }
    }

    fn begin_shortcut(&mut self, key: &str, structure: bool) {
        if self.shortcut_busy(key) {
            return;
        }
        let Some(mut target) = self.shortcut_target(key).cloned() else { return };
        let Some(row) = self.connections.rows.iter().find(|row| row.saved.id == target.connection_id) else {
            // 连接清单还没读到时先不下结论；读到之后仍没有，这一行自己会说明“连接已删除”。
            return;
        };
        let engine = row.saved.engine;
        target.connection_name = row.saved.name.clone();
        target.engine = engine.as_str().to_owned();
        target.environment = row.saved.env.clone();
        let kind = if engine.workbench() == crate::adapters::Workbench::Mongo {
            WorkItemKind::Mongo
        } else if structure {
            WorkItemKind::Structure
        } else {
            WorkItemKind::Table
        };
        self.shortcuts.failures.remove(key);
        self.shortcuts.epoch += 1;
        let check = ShortcutCheck { key: key.to_owned(), epoch: self.shortcuts.epoch, target, engine, kind };
        self.shortcuts.in_flight.insert(key.to_owned(), check.clone());
        self.shortcuts.queue.push_back(check);
    }

    pub fn take_shortcut_check(&mut self) -> Option<ShortcutCheck> {
        self.shortcuts.queue.pop_front()
    }

    /// 核对结果。只有对象确实还在才打开；移除、改名或重新发起过的旧结果直接丢掉。
    pub fn finish_shortcut_check(&mut self, key: &str, epoch: u64, result: Result<bool, String>) -> bool {
        if self.shortcuts.in_flight.get(key).is_none_or(|check| check.epoch != epoch) {
            return false;
        }
        let Some(check) = self.shortcuts.in_flight.remove(key) else { return false };
        match result {
            Ok(true) if !self.shortcut_connection_missing(&check.target.connection_id) => {
                let spec = match check.kind {
                    WorkItemKind::Mongo => super::nav::mongo_spec(
                        &check.target.connection_id,
                        &check.target.connection_name,
                        &check.target.database,
                        &check.target.name,
                    ),
                    _ => check.target.spec(),
                };
                if self.open_item(check.kind, spec) {
                    self.close_overlay_sidebar();
                }
            }
            Ok(true) => {}
            Ok(false) => {
                self.shortcuts.failures.insert(key.to_owned(), ShortcutFailure::ObjectMissing);
            }
            Err(detail) => {
                self.shortcuts.failures.insert(key.to_owned(), ShortcutFailure::CheckFailed(detail));
            }
        }
        true
    }

    /// 从覆盖式侧栏里打开了内容：收起侧栏，让打开的内容露出来。停靠时不动。
    pub(super) fn close_overlay_sidebar(&mut self) {
        if self.sidebar_overlay_open() {
            self.shell.sidebar_open = false;
        }
    }

    // ------------------------------------------------------------ 命令

    /// 固定命令作用的对象。右键时只认被点的那一行；焦点在侧栏时只看侧栏当前行，
    /// 否则只看活动工作项；没有对象就由调用方说明，不借另一边的目标。
    pub(super) fn pin_candidate(&self) -> Option<ObjectTarget> {
        let from_node = |id: &str| {
            let node = self.nav.node(id).filter(|node| node.kind == NavKind::Object)?;
            node.object().filter(|object| object.opens_data())?;
            let environment = self.nav_environment(&node.connection_id);
            let mut target = super::nav::target_for(node, &environment)?;
            target.connection_name = self.nav_connection_name(&node.connection_id);
            Some(target)
        };
        if let Some(node) = self.nav_menu_node.as_deref() {
            return from_node(node);
        }
        let from_sidebar = || match &self.explorer_current {
            Some(ExplorerRow::Shortcut(key)) => self.shortcut_target(key).cloned(),
            _ => self.nav.focus().and_then(from_node),
        };
        let from_tab = || {
            let tab = self.active_tab()?;
            item_target(tab.kind, tab.spec.as_deref()?).map(|target| self.with_engine(target))
        };
        if self.shell.focus == FocusTarget::Sidebar {
            from_sidebar()
        } else {
            from_tab()
        }
    }

    pub(super) fn toggle_pin_candidate(&mut self) {
        let candidate = self.pin_candidate();
        self.nav_menu_node = None;
        match candidate {
            Some(target) => self.toggle_object_pin(target),
            None => {
                self.notice_key = Some("ui.sidebar.pinNeedsObject");
                self.notice_detail.clear();
            }
        }
    }

    pub(super) fn sidebar_command(&mut self, id: &str) -> bool {
        if let Some(section) = id.strip_prefix("sidebar-section:").and_then(SidebarSection::parse) {
            self.shortcuts.section = section;
            self.shortcuts.list_cursor = None;
            self.shell.sidebar_open = true;
            self.shell.focus = FocusTarget::Sidebar;
            // “对象”同时是回到工作台的入口；另外两项只换列表，不动当前页面。
            if section == SidebarSection::Objects && matches!(self.shell.page, AppPage::Connections | AppPage::History | AppPage::Settings) {
                self.return_to_work();
                self.shell.focus = FocusTarget::Sidebar;
            }
            return true;
        }
        if let Some((structure, key)) = shortcut_open_key(id) {
            let key = key.to_owned();
            self.explorer_current = Some(ExplorerRow::Shortcut(key.clone()));
            self.begin_shortcut(&key, structure);
            return true;
        }
        if let Some(key) = id.strip_prefix("shortcut-pin:") {
            if let Some(target) = self.shortcut_target(key).cloned() {
                self.toggle_object_pin(target);
            }
            return true;
        }
        if let Some(key) = id.strip_prefix("shortcut-remove:") {
            self.remove_shortcut(key);
            return true;
        }
        if let Some(run) = id.strip_prefix("sidebar-run:") {
            let Some(entry) = self.history.runs.iter().find(|entry| entry.id == run) else { return true };
            let plan = crate::app::views::history::plan_from_run(entry, &self.known_ids());
            self.apply_load(plan);
            self.close_overlay_sidebar();
            return true;
        }
        if let Some(saved) = id.strip_prefix("sidebar-saved:") {
            let Some(item) = self.history.saved.iter().find(|item| item.id == saved) else { return true };
            let plan = crate::app::views::history::plan_from_saved(item, &self.known_ids());
            self.apply_load(plan);
            self.close_overlay_sidebar();
            return true;
        }
        match id {
            "tree-pin-object" => self.toggle_pin_candidate(),
            "menu-app" => {
                let dark = matches!(self.shell.resolved_theme(), crate::app::ResolvedTheme::Dark);
                self.open_menu(MenuPlace::App, MenuTarget::QueryTab);
                self.menu = Some(OpenMenu::with_items(MenuPlace::App, super::menus::app_menu_items(dark)));
            }
            _ => return false,
        }
        true
    }

    /// 快捷对象的右键菜单。
    pub fn open_shortcut_menu(&mut self, key: &str) -> bool {
        let Some(target) = self.shortcut_target(key).cloned() else { return false };
        self.explorer_current = Some(ExplorerRow::Shortcut(key.to_owned()));
        self.shell.focus = FocusTarget::Sidebar;
        let pinned = self.is_object_pinned(&target);
        self.open_menu(MenuPlace::ObjectTree, MenuTarget::Object);
        self.menu = Some(OpenMenu::with_items(MenuPlace::ObjectTree, super::menus::shortcut_items(key, pinned, target.is_relational())));
        true
    }

    // ------------------------------------------------------------ 行与键盘

    /// “对象”页的完整可见行：固定、最近、连接标题，然后是原来的对象树。
    /// 筛选树时只留树：筛的是已加载对象，快捷对象不参与。
    pub fn sidebar_rows(&self) -> Vec<ExplorerItem> {
        let mut items = Vec::new();
        if !self.nav_searching() {
            let pinned: Vec<&ObjectTarget> = self.shortcuts.pinned.iter().collect();
            for (title, targets) in [("ui.sidebar.pinned", pinned), ("ui.sidebar.recent", self.recent_shown())] {
                if targets.is_empty() {
                    continue;
                }
                items.push(ExplorerItem::Section { key: title });
                for target in targets {
                    let key = shortcut_key(target);
                    let failure = self.shortcut_failure(&key);
                    items.push(ExplorerItem::Shortcut { key: key.clone() });
                    if let Some(failure) = failure {
                        items.push(ExplorerItem::ShortcutFailed { key, failure });
                    }
                }
            }
        }
        items.push(ExplorerItem::Section { key: "ui.sidebar.connections" });
        items.extend(self.explorer_rows());
        items
    }

    /// “查询 / 历史”里显示的条目 id，键盘与渲染共用同一份顺序。
    pub fn quick_list_ids(&self) -> Vec<&str> {
        match self.shortcuts.section {
            SidebarSection::Objects => Vec::new(),
            SidebarSection::Queries => self.history.saved.iter().take(QUICK_LIST_SHOWN).map(|item| item.id.as_str()).collect(),
            SidebarSection::History => self.history.runs.iter().take(QUICK_LIST_SHOWN).map(|entry| entry.id.as_str()).collect(),
        }
    }

    /// “查询 / 历史”列表的键盘：上下、Home/End 移动，回车载入编辑器（不执行）。
    pub fn quick_list_key(&mut self, key: NavKey) -> Option<String> {
        let ids: Vec<String> = self.quick_list_ids().into_iter().map(str::to_owned).collect();
        let last = ids.len().checked_sub(1)?;
        let current = self.shortcuts.list_cursor.as_ref().and_then(|cursor| ids.iter().position(|id| id == cursor));
        let next = match key {
            NavKey::ArrowDown => current.map_or(0, |index| (index + 1).min(last)),
            NavKey::ArrowUp => current.map_or(last, |index| index.saturating_sub(1)),
            NavKey::Home => 0,
            NavKey::End => last,
            NavKey::Enter => {
                let id = &ids[current?];
                let prefix = if self.shortcuts.section == SidebarSection::Queries { "sidebar-saved" } else { "sidebar-run" };
                return Some(format!("{prefix}:{id}"));
            }
            _ => return None,
        };
        self.shortcuts.list_cursor = Some(ids[next].clone());
        None
    }

    // ------------------------------------------------------------ 执行后的历史

    /// 有语句刚执行完：在后台重读历史，并在最终状态落库前再补读几次。
    /// 不走任务队列：它不算在途工作，不挡关闭窗口，也不顶掉用户正在做的保存、重命名或删除。
    pub fn follow_history(&mut self) {
        self.shortcuts.history_follow = HISTORY_FOLLOW_READS;
        self.shortcuts.history_due = true;
    }

    /// 取走一次待发起的补读，返回此刻的历史版本。
    pub(super) fn take_history_follow(&mut self) -> Option<u64> {
        std::mem::take(&mut self.shortcuts.history_due).then_some(self.shortcuts.history_epoch)
    }

    pub(super) fn request_history_follow(&mut self) {
        self.shortcuts.history_due = true;
    }

    /// 历史页自己的读写发起或结束：此前发起的补读可能读到旧内容，不再写回。
    pub(super) fn bump_history_epoch(&mut self) {
        self.shortcuts.history_epoch += 1;
    }

    /// 补读的结果。返回 true 表示最终状态还没落库，要稍后再读一次。
    pub(super) fn finish_history_follow(
        &mut self,
        epoch: u64,
        result: Result<(Vec<crate::query::HistoryEntry>, Vec<crate::query::SavedQuery>), String>,
    ) -> bool {
        if self.shortcuts.history_epoch != epoch {
            self.shortcuts.history_due = true;
            return false;
        }
        // 读不到时保留现有列表：用户没有主动刷新，不用失败块盖掉它。
        let Ok((runs, saved)) = result else { return false };
        self.history.apply_list(runs, saved);
        let settled = !self.history.runs.iter().any(|entry| entry.status == "running");
        if settled || self.shortcuts.history_follow == 0 || self.tabs.iter().any(|tab| tab.running) {
            return false;
        }
        self.shortcuts.history_follow -= 1;
        true
    }
}

/// `shortcut-open:` / `shortcut-structure:` 命令：(是否打开结构, 对象 id)。
fn shortcut_open_key(id: &str) -> Option<(bool, &str)> {
    id.strip_prefix("shortcut-open:").map(|key| (false, key)).or_else(|| id.strip_prefix("shortcut-structure:").map(|key| (true, key)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::shell::tests::record_for;
    use crate::app::Shell;
    use crate::state::{parse_stored, to_bytes, AppState};

    fn target(connection: &str, name: &str) -> ObjectTarget {
        ObjectTarget::new(connection, connection, "shop", "public", name, "postgres", "dev")
    }

    fn model() -> WorkbenchModel {
        let mut model = WorkbenchModel::new(Shell::default());
        model.connections.rows = vec![record_for("pg", "pg", Engine::Postgres), record_for("other", "other", Engine::Postgres)];
        model.connections.loaded = true;
        model
    }

    /// 最近对象按身份去重、新的在前、总数有上限；已固定的不在“最近”里重复。
    #[test]
    fn recent_objects_are_unique_newest_first_and_limited() {
        let mut model = model();
        for index in 0..RECENT_KEEP + 5 {
            model.note_recent(WorkItemKind::Table, &target("pg", &format!("t{index}")).spec());
        }
        model.note_recent(WorkItemKind::Structure, &target("pg", "t20").spec());
        model.note_recent(WorkItemKind::Table, &target("other", "t20").spec());
        assert_eq!(model.shortcuts.recent.len(), RECENT_KEEP);
        assert_eq!(model.shortcuts.recent[0].connection_id, "other", "同名对象在不同连接上是两条");
        assert_eq!(model.shortcuts.recent.iter().filter(|item| item.same_target(&target("pg", "t20"))).count(), 1);
        assert_eq!(model.recent_shown().len(), RECENT_SHOWN);
        model.toggle_object_pin(target("other", "t20"));
        assert!(model.recent_shown().iter().all(|item| item.connection_id == "pg"));
        assert_eq!(model.recent_shown().len(), RECENT_SHOWN, "固定的不占“最近”的名额");
        model.toggle_object_pin(target("other", "t20"));
        assert!(model.shortcuts.pinned.is_empty());
    }

    /// 固定命令只看焦点所在的一边：表格里固定的是当前标签，侧栏里固定的是侧栏当前行，没有对象就说明。
    #[test]
    fn pin_command_never_borrows_the_target_from_the_other_side() {
        let mut model = model();
        model.toggle_object_pin(target("pg", "orders"));
        model.explorer_current = Some(ExplorerRow::Shortcut(shortcut_key(&target("pg", "orders"))));
        model.open_item(WorkItemKind::Table, target("pg", "customers").spec());
        let names = |model: &WorkbenchModel| model.shortcuts.pinned.iter().map(|item| item.name.clone()).collect::<Vec<_>>();
        assert_eq!(model.shell.focus, FocusTarget::Grid);
        let _ = model.dispatch("toggle-pin-object");
        assert_eq!(names(&model).len(), 2, "表格里固定当前标签，侧栏那一行不变：{:?}", names(&model));
        model.shell.focus = FocusTarget::Sidebar;
        let _ = model.dispatch("toggle-pin-object");
        assert_eq!(names(&model), ["customers"], "侧栏里只动侧栏当前行");
        model.explorer_current = Some(ExplorerRow::Connection("pg".into()));
        let _ = model.dispatch("toggle-pin-object");
        assert_eq!(names(&model), ["customers"], "侧栏当前行不是对象时不动当前标签");
        assert_eq!(model.notice_key, Some("ui.sidebar.pinNeedsObject"));
    }

    /// 应用内改名与删除只影响同一个对象，固定顺序不变。
    #[test]
    fn rename_and_drop_follow_only_the_same_object() {
        let mut model = model();
        for (connection, name) in [("pg", "orders"), ("other", "orders"), ("pg", "customers")] {
            model.toggle_object_pin(target(connection, name));
            model.note_recent(WorkItemKind::Table, &target(connection, name).spec());
        }
        model.shortcuts_renamed("pg", "shop", "public", "orders", "orders_2026");
        let names = |model: &WorkbenchModel| model.shortcuts.pinned.iter().map(|item| format!("{}.{}", item.connection_id, item.name)).collect::<Vec<_>>();
        assert_eq!(names(&model), ["pg.orders_2026", "other.orders", "pg.customers"]);
        assert!(model.shortcuts.recent.iter().any(|item| item.name == "orders_2026"));
        model.shortcuts_dropped("pg", "shop", "public", "orders_2026");
        assert_eq!(names(&model), ["other.orders", "pg.customers"]);
        assert!(model.shortcuts.recent.iter().all(|item| item.name != "orders_2026"));
    }

    /// 读不出对象是否存在不等于“已不存在”；移除之后迟到的核对结果不再打开任何东西。
    #[test]
    fn check_results_open_only_the_object_they_were_started_for() {
        let mut model = model();
        let key = shortcut_key(&target("pg", "orders"));
        model.toggle_object_pin(target("pg", "orders"));
        model.begin_shortcut(&key, false);
        let first = model.take_shortcut_check().expect("check");
        assert!(model.finish_shortcut_check(&key, first.epoch, Err("permission denied".into())));
        assert_eq!(model.shortcut_failure(&key), Some(ShortcutFailure::CheckFailed("permission denied".into())));
        model.begin_shortcut(&key, false);
        let second = model.take_shortcut_check().expect("retry");
        assert!(!model.finish_shortcut_check(&key, first.epoch, Ok(true)), "旧结果不认领");
        model.remove_shortcut(&key);
        assert!(!model.finish_shortcut_check(&key, second.epoch, Ok(true)));
        assert!(model.tabs.iter().all(|tab| tab.kind == WorkItemKind::Query));
    }

    /// 停靠时的开合记成偏好，窄窗口的覆盖式开合不记；从窄变宽时恢复偏好。
    #[test]
    fn only_docked_toggles_become_the_saved_preference() {
        let mut model = model();
        model.set_width(1360);
        model.shell.sidebar_open = true;
        let _ = model.dispatch("sidebar");
        assert_eq!(model.shortcuts.open_pref, Some(false));
        model.set_width(640);
        let _ = model.dispatch("sidebar");
        assert!(model.sidebar_overlay_open());
        assert_eq!(model.shortcuts.open_pref, Some(false));
        model.set_width(1360);
        assert!(!model.shell.sidebar_open);
    }

    /// 没有保存过偏好：窗口变宽时按宽度恢复默认，拖动途中经过中等宽度也一样；保存过的偏好优先。
    #[test]
    fn widening_the_window_restores_the_default_or_saved_sidebar() {
        for steps in [&[1360][..], &[721, 800, 960, 961, 1360]] {
            let mut model = model();
            model.set_width(1360);
            model.shell.sidebar_open = true;
            model.set_width(640);
            model.close_overlay_sidebar();
            assert!(!model.shell.sidebar_open);
            for width in steps {
                model.set_width(*width);
                assert_eq!(model.shell.sidebar_open, model.sidebar_opens_at(*width), "{steps:?} 到 {width}");
            }
            assert!(model.shell.sidebar_open, "{steps:?}: 回到宽窗口后默认展开");
            assert_eq!(model.shortcuts.open_pref, None, "自动恢复不算用户偏好");
        }
        for pref in [true, false] {
            let mut model = model();
            model.shortcuts.open_pref = Some(pref);
            model.set_width(640);
            model.shell.sidebar_open = !pref;
            for width in [800, 1360] {
                model.set_width(width);
                assert_eq!(model.shell.sidebar_open, pref, "{width}: 保存过的开合优先");
            }
        }
    }

    /// 侧栏状态写入再读出不变；没有这一节的旧会话照常读取；未知版本拒绝。
    #[test]
    fn sidebar_state_round_trips_and_old_sessions_still_parse() {
        let mut model = model();
        model.set_width(1360);
        model.set_sidebar_width(300.);
        model.shortcuts.open_pref = Some(false);
        model.shortcuts.section = SidebarSection::Queries;
        model.toggle_object_pin(target("pg", "orders"));
        model.note_recent(WorkItemKind::Table, &target("other", "orders").spec());
        let bytes = to_bytes(&model.snapshot()).unwrap();
        let parsed: AppState = parse_stored(&bytes).unwrap();
        let mut restored = self::model();
        restored.set_width(1360);
        restored.restore_sidebar(&parsed.sidebar);
        assert_eq!(restored.sidebar_snapshot(), model.sidebar_snapshot());
        assert!(!restored.shell.sidebar_open, "收起的侧栏重启后仍收起");

        let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        value.as_object_mut().unwrap().remove("sidebar").expect("sidebar 已写出");
        let old = parse_stored(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(old.sidebar, SidebarState::default());
        value["version"] = 99.into();
        assert!(parse_stored(&serde_json::to_vec(&value).unwrap()).is_err());
    }

    /// 手工改坏的清单：没有身份的条目丢掉，重复的只留一条，宽度夹回允许范围。
    #[test]
    fn damaged_sidebar_entries_are_dropped_instead_of_failing_the_session() {
        let item = |connection: &str, name: &str| StoredObject { connection_id: connection.into(), name: name.into(), ..StoredObject::default() };
        let mut model = model();
        model.restore_sidebar(&SidebarState {
            width: Some(99_999),
            section: Some("nowhere".into()),
            pinned_objects: vec![item("", "orders"), item("pg", ""), item("pg", "orders"), item("pg", "orders")],
            ..SidebarState::default()
        });
        assert_eq!(model.shortcuts.pinned.len(), 1);
        assert_eq!(model.shortcuts.section, SidebarSection::Objects);
        assert_eq!(model.sidebar_width, clamp_sidebar(99_999.));
    }

    /// 历史页自己的读写与补读撞上时，过期的补读不写回，改为再读一次。
    #[test]
    fn stale_history_follow_is_read_again_instead_of_applied() {
        let mut model = model();
        model.follow_history();
        let epoch = model.take_history_follow().expect("due");
        assert!(model.take_history_follow().is_none());
        model.bump_history_epoch();
        assert!(!model.finish_history_follow(epoch, Ok((Vec::new(), Vec::new()))));
        assert!(model.take_history_follow().is_some());
    }
}
