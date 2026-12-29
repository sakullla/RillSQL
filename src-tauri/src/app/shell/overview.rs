//! 对象概览（ADR-2 / R3）的外壳接线：预览标签的打开/替换/固定、概览命令与绘制。
//!
//! 纯状态（过滤、排序、格式化）在 `app/views/overview`；这里把它挂到工作项与对象树上：
//! 单击连接/库/模式 → 打开或就地替换“预览标签”；双击、排序、过滤、打开对象等操作把它转为固定标签。

use gpui_kit::assets::IconName;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    div, px, relative, AnyElement, ClickEvent, Context, ElementId, FontWeight, InteractiveElement as _, IntoElement as _, MouseButton, MouseDownEvent,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window,
};

use crate::app::views::connections::LinkStatus;
use crate::app::views::overview::{columns, format_size, OverviewColumn, OverviewLoad, OverviewState, OverviewTarget, MISSING};
use crate::catalog::hierarchy::NavKind;
use crate::catalog::{StatRow, StatsLevel};
use crate::ui::kit::{self, Palette, Radius, Space, Tip as _, TypeScale};
use crate::ui::read_table::RowPick;

use super::conn_modal::{ConnectAction, ConnectIntent};
use super::model::{next_epoch, same_item_identity, DraftField, WorkItemKind, WorkbenchModel};
use super::chrome::act;
use super::view::Workbench;

impl WorkbenchModel {
    /// 连接行的概览目标；Redis/MongoDB 等非关系型连接没有概览。
    pub fn overview_target_for_connection(&self, connection_id: &str) -> Option<OverviewTarget> {
        let (name, engine, env) = match self.connections.rows.iter().find(|row| row.saved.id == connection_id) {
            Some(row) => (row.saved.name.clone(), row.saved.engine, row.saved.env.clone()),
            None => {
                let root = self.nav.node(&crate::catalog::hierarchy::connection_node_id(connection_id))?;
                (root.connection_name.clone(), root.engine, String::new())
            }
        };
        engine.is_relational().then(|| OverviewTarget::new(connection_id, name, "", "", engine, env))
    }

    /// 树节点的概览目标：连接、库与模式节点有概览，其余（分组、对象、列）没有。
    pub fn overview_target_for_node(&self, node_id: &str) -> Option<OverviewTarget> {
        let node = self.nav.node(node_id).filter(|node| !node.stale && !node.connection_id.is_empty())?;
        if !node.engine.is_relational() {
            return None;
        }
        let environment = self.nav_environment(&node.connection_id);
        let (database, schema) = match node.kind {
            NavKind::Connection => return self.overview_target_for_connection(&node.connection_id),
            NavKind::Database => (node.database.clone(), String::new()),
            NavKind::Schema => (node.database.clone(), node.name.clone()),
            _ => return None,
        };
        // 连接名以当前连接清单为准：树节点快照里的展示名可能是改名前的旧值，不能写回页签。
        let connection_name = self
            .connections
            .rows
            .iter()
            .find(|row| row.saved.id == node.connection_id)
            .map(|row| row.saved.name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| node.connection_name.clone());
        Some(OverviewTarget::new(node.connection_id.clone(), connection_name, database, schema, node.engine, environment))
    }

    /// 单击打开概览预览：同一范围已有标签就切过去；否则复用（就地替换）当前预览标签，没有才新开一个。
    pub fn open_overview_preview(&mut self, target: OverviewTarget) {
        // 展示段以当前连接清单为准：连接改名/换环境后，任何入口带来的旧名都不能写回页签。
        let target = self.normalized_overview_target(target);
        let spec = target.spec();
        // 同一范围按身份匹配（不按整串规格）：改名/换环境后既有标签与读取状态仍认得出，不重置。
        if let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.kind == WorkItemKind::Overview && same_item_identity(WorkItemKind::Overview, tab.spec.as_deref(), &spec))
        {
            let id = self.tabs[index].id.clone();
            if self.side_refused(self.tabs[index].side) {
                return;
            }
            if self.tabs[index].spec.as_deref() != Some(spec.as_str()) {
                let (name, environment) = (target.connection_name.clone(), target.environment.clone());
                self.refresh_tab_display(index, &name, &environment);
            }
            self.overviews.entry(spec).or_insert_with(|| OverviewState::new(target));
            let _ = self.activate_item(&id);
            return;
        }
        let preview = self
            .preview_tab
            .clone()
            .filter(|id| self.tabs.iter().any(|tab| &tab.id == id && tab.kind == WorkItemKind::Overview));
        // 预览标签在另一侧且换不过去：不替换它的内容。
        if preview.as_deref().and_then(|id| self.side_of(id)).is_some_and(|side| self.side_refused(side)) {
            return;
        }
        self.overviews.entry(spec.clone()).or_insert_with(|| OverviewState::new(target.clone()));
        match preview {
            Some(id) => {
                let title = target.title();
                let mut replaced = None;
                if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
                    replaced = tab.spec.replace(spec.clone());
                    tab.title = title;
                    tab.epoch = next_epoch();
                    tab.connection_id = Some(target.connection_id.clone());
                    tab.connection_name = Some(target.connection_name.clone()).filter(|name| !name.is_empty());
                    tab.database = Some(target.database.clone()).filter(|database| !database.is_empty());
                    tab.engine = Some(target.engine.as_str().to_owned());
                }
                if let Some(old) = replaced.filter(|old| old != &spec) {
                    self.overviews.remove(&old);
                }
                let _ = self.activate_item(&id);
            }
            None => {
                self.open_item(WorkItemKind::Overview, spec);
                self.preview_tab = self.active_tab.clone().filter(|id| self.tabs.iter().any(|tab| &tab.id == id && tab.kind == WorkItemKind::Overview));
            }
        }
    }

    /// 概览目标的展示段（连接名、环境）对齐到当前连接清单；清单里没有这条连接时原样保留。
    fn normalized_overview_target(&self, mut target: OverviewTarget) -> OverviewTarget {
        if let Some(row) = self.connections.rows.iter().find(|row| row.saved.id == target.connection_id) {
            target.connection_name = row.saved.name.clone();
            target.environment = row.saved.env.clone();
        }
        target
    }

    /// 把预览标签转为固定标签（双击、排序、过滤、打开对象等操作之后）。
    pub fn pin_overview(&mut self) {
        if self.preview_tab.is_some() && self.preview_tab == self.active_tab {
            self.preview_tab = None;
        }
    }

    /// 这个标签是不是预览标签（标题斜体）。
    pub fn is_preview_tab(&self, id: &str) -> bool {
        self.preview_tab.as_deref() == Some(id)
    }

    /// 对象树连接行的单击/双击：已连接与未连接都打开概览（未连接的按需连接后再读）；双击固定。
    pub fn overview_click_connection(&mut self, connection_id: &str, double: bool) -> bool {
        let Some(target) = self.overview_target_for_connection(connection_id) else { return false };
        self.open_overview_preview(target);
        if double {
            self.pin_overview();
        }
        true
    }

    /// 对象树库/模式行的单击/双击。
    pub fn overview_click_node(&mut self, node_id: &str, double: bool) -> bool {
        if !self.nav.node(node_id).is_some_and(|node| matches!(node.kind, NavKind::Connection | NavKind::Database | NavKind::Schema)) {
            return false;
        }
        let Some(target) = self.overview_target_for_node(node_id) else { return false };
        self.open_overview_preview(target);
        if double {
            self.pin_overview();
        }
        true
    }

    pub fn active_overview(&self) -> Option<&OverviewState> {
        let spec = self.active_overview_spec()?;
        self.overviews.get(&spec)
    }

    pub fn active_overview_mut(&mut self) -> Option<&mut OverviewState> {
        let spec = self.active_overview_spec()?;
        let target = OverviewTarget::parse(&spec)?;
        Some(self.overviews.entry(spec).or_insert_with(|| OverviewState::new(target)))
    }

    fn active_overview_spec(&self) -> Option<String> {
        self.active_tab().filter(|tab| tab.kind == WorkItemKind::Overview).and_then(|tab| tab.spec.clone())
    }

    pub(super) fn set_overview_filter(&mut self, value: String) {
        let Some(state) = self.active_overview_mut() else { return };
        if state.filter == value {
            return;
        }
        state.set_filter(value);
        self.pin_overview();
    }

    /// 关闭的概览标签不再保留读取结果；预览标签被关掉后，下一次单击新开一个。
    pub fn sync_overviews(&mut self) {
        let open: std::collections::BTreeSet<String> = self
            .tabs
            .iter()
            .filter(|tab| tab.kind == WorkItemKind::Overview)
            .filter_map(|tab| tab.spec.clone())
            .collect();
        self.overviews.retain(|spec, _| open.contains(spec));
        for spec in &open {
            if !self.overviews.contains_key(spec) {
                if let Some(target) = OverviewTarget::parse(spec) {
                    self.overviews.insert(spec.clone(), OverviewState::new(target));
                }
            }
        }
        if self.preview_tab.as_ref().is_some_and(|id| !self.tabs.iter().any(|tab| &tab.id == id && tab.kind == WorkItemKind::Overview)) {
            self.preview_tab = None;
        }
    }

    /// 活动概览这一帧要不要发起读取：已连接且待读时返回目标与代数；未连接时按需排队连接。
    pub fn overview_read_request(&mut self) -> Option<(OverviewTarget, u64)> {
        let spec = self.active_overview_spec()?;
        let connection_id = self.active_overview()?.target.connection_id.clone();
        let connected = self.connections.row_status(&connection_id) == LinkStatus::Connected;
        let state = self.active_overview_mut()?;
        if connected && state.connect_failed {
            // 按需连接失败后，用户经密码框或对象树连上了：不必再点“重试”，直接重读。
            state.reload();
        }
        if !matches!(state.load, OverviewLoad::Pending | OverviewLoad::Connecting) {
            return None;
        }
        let target = state.target.clone();
        let status = self.connections.row_status(&target.connection_id);
        let known = self.connections.rows.iter().any(|row| row.saved.id == target.connection_id);
        match status {
            LinkStatus::Connected => {
                let state = self.overviews.get_mut(&spec)?;
                let generation = state.begin_load();
                Some((target, generation))
            }
            LinkStatus::Connecting => {
                if let Some(state) = self.overviews.get_mut(&spec) {
                    state.load = OverviewLoad::Connecting;
                }
                None
            }
            LinkStatus::Disconnected | LinkStatus::Failed => {
                if !known {
                    return None;
                }
                let waiting = self.overviews.get(&spec).is_some_and(|state| state.load == OverviewLoad::Connecting);
                if status == LinkStatus::Failed && waiting {
                    // 连接失败：停在失败说明上，等用户重试，不反复自动重连。
                    let reason = self.connections.failures.get(&target.connection_id).cloned().unwrap_or_default();
                    if let Some(state) = self.overviews.get_mut(&spec) {
                        state.load = OverviewLoad::Failed(if reason.is_empty() { "catalog.overview.connectFailed".to_owned() } else { reason });
                        state.connect_failed = true;
                    }
                    return None;
                }
                if !waiting {
                    // 未连接的连接先按需连接，连上后再读；与对象树、查询页共用同一条连接流程。
                    self.queue_connect(ConnectIntent::new(target.connection_id.clone(), ConnectAction::ConnectOnly, None));
                    if let Some(state) = self.overviews.get_mut(&spec) {
                        state.load = OverviewLoad::Connecting;
                    }
                }
                None
            }
        }
    }

    /// 读取结果回填到对应范围（标签已关闭或期间刷新过的迟到结果丢弃）。
    pub fn finish_overview_read(&mut self, spec: &str, generation: u64, result: Result<crate::catalog::StatsBody, String>) -> bool {
        self.overviews.get_mut(spec).is_some_and(|state| state.finish_load(generation, result))
    }

    fn overview_row(&self, name: &str) -> Option<(OverviewTarget, StatRow)> {
        let state = self.active_overview()?;
        Some((state.target.clone(), state.row(name)?.clone()))
    }

    /// 概览行对应的树节点（已读进对象树的表/视图）：右键复用对象树的同一册菜单。
    fn overview_nav_node(&self, target: &OverviewTarget, row: &StatRow) -> Option<String> {
        let kind = row.kind?;
        let database = target.object_database();
        self.nav
            .object_by_key(&target.connection_id, &database, &target.schema, &row.name, kind)
            .filter(|node| !node.stale)
            .map(|node| node.id.clone())
    }

    pub(super) fn overview_command(&mut self, id: &str) -> bool {
        if let Some(node) = id.strip_prefix("overview-open-node:") {
            self.overview_click_node(node, false);
            return true;
        }
        if let Some(connection) = id.strip_prefix("overview-open-connection:") {
            self.overview_click_connection(connection, false);
            return true;
        }
        if id == "overview-pin" {
            self.pin_overview();
            return true;
        }
        if id == "overview-refresh" {
            if let Some(state) = self.active_overview_mut() {
                state.reload();
            }
            self.pin_overview();
            return true;
        }
        if id == "overview-connect" {
            if let Some(state) = self.active_overview_mut() {
                state.reload();
                let connection = state.target.connection_id.clone();
                self.queue_connect(ConnectIntent::new(connection, ConnectAction::ConnectOnly, None));
                if let Some(state) = self.active_overview_mut() {
                    state.load = OverviewLoad::Connecting;
                }
            }
            return true;
        }
        if let Some(column) = id.strip_prefix("overview-sort:") {
            let Some(column) = OverviewColumn::parse(column) else { return true };
            if let Some(state) = self.active_overview_mut() {
                state.toggle_sort(column);
            }
            self.pin_overview();
            return true;
        }
        if id == "overview-next" || id == "overview-prev" {
            if let Some(state) = self.active_overview_mut() {
                state.step_selection(if id == "overview-next" { 1 } else { -1 });
            }
            return true;
        }
        if id == "overview-extend-next" || id == "overview-extend-prev" {
            if let Some(state) = self.active_overview_mut() {
                state.extend_selection(if id == "overview-extend-next" { 1 } else { -1 });
            }
            return true;
        }
        // R13：普通单击替换选区，Shift 扩展到这一行，⌘/Ctrl 切换这一行。
        for (prefix, how) in [
            ("overview-select:", RowPick::Replace),
            ("overview-select-extend:", RowPick::Extend),
            ("overview-select-toggle:", RowPick::Toggle),
        ] {
            if let Some(name) = id.strip_prefix(prefix) {
                if let Some(state) = self.active_overview_mut() {
                    state.pick(name, how);
                }
                return true;
            }
        }
        if let Some(name) = id.strip_prefix("overview-activate:") {
            // 双击（或回车）：库/模式行进入下一层，表/视图打开数据。
            let Some((target, row)) = self.overview_row(name) else { return true };
            self.pin_overview();
            match target.child(&row) {
                Some(child) => self.open_overview_preview(child),
                None if OverviewState::opens_data(&row) => {
                    self.open_item(WorkItemKind::Table, target.object_spec(&row.name));
                }
                None => {}
            }
            return true;
        }
        if id == "overview-activate-selected" {
            let Some(name) = self.active_overview().and_then(|state| state.selected.clone()) else { return true };
            return self.overview_command(&format!("overview-activate:{name}"));
        }
        if let Some(name) = id.strip_prefix("overview-menu:") {
            let Some((target, row)) = self.overview_row(name) else { return true };
            if let Some(state) = self.active_overview_mut() {
                // 点在多选之外先只选中这一行；点在多选里则保留多选，当前行移到这一行。
                let visible = state.visible_names();
                if state.is_marked(&visible, name) {
                    state.selected = Some(name.to_owned());
                } else {
                    state.pick(name, RowPick::Replace);
                }
            }
            self.pin_overview();
            // 对象树里已经有这一行：用对象树同一册菜单（结构、DDL、模板、危险操作都在）。
            let opened = match self.overview_nav_node(&target, &row) {
                Some(node) => self.open_nav_menu(&node),
                None => {
                    let items = super::menus::overview_menu_items(name, row.kind.is_some(), target.engine.is_relational());
                    self.open_menu(super::menus::MenuPlace::ObjectTree, super::menus::MenuTarget::Object);
                    self.menu = Some(super::menus::OpenMenu::with_items(super::menus::MenuPlace::ObjectTree, items));
                    true
                }
            };
            // R13：列表里的右键都带上只读表的复制方式（值 / 行 / 列 / TSV / CSV / JSON）。
            if let Some(menu) = self.menu.as_mut() {
                menu.items.extend(super::menus::row_copy_items("overview-copy"));
            }
            return opened;
        }
        if let Some(name) = id.strip_prefix("overview-open-data:") {
            let Some((target, row)) = self.overview_row(name) else { return true };
            self.pin_overview();
            if OverviewState::opens_data(&row) {
                self.open_item(WorkItemKind::Table, target.object_spec(&row.name));
            }
            return true;
        }
        if let Some(name) = id.strip_prefix("overview-open-structure:") {
            let Some((target, row)) = self.overview_row(name) else { return true };
            self.pin_overview();
            if OverviewState::opens_data(&row) {
                self.open_item(WorkItemKind::Structure, target.object_spec(&row.name));
            }
            return true;
        }
        if let Some(name) = id.strip_prefix("overview-open-child:") {
            let Some((target, row)) = self.overview_row(name) else { return true };
            self.pin_overview();
            if let Some(child) = target.child(&row) {
                self.open_overview_preview(child);
            }
            return true;
        }
        if let Some(name) = id.strip_prefix("overview-new-query:") {
            let Some((target, row)) = self.overview_row(name) else { return true };
            self.pin_overview();
            let database = match target.level() {
                StatsLevel::Databases => row.name.clone(),
                StatsLevel::Schemas | StatsLevel::Objects => target.object_database(),
            };
            self.open_bound_query(
                String::new(),
                Some(target.connection_id.clone()),
                Some(target.connection_name.clone()),
                Some(database).filter(|database| !database.is_empty()),
                Some(target.engine.as_str().to_owned()),
            );
            return true;
        }
        if id == "overview-copy-selected" || id.starts_with("overview-copy:") {
            // R13：⌘C 一行复制这一行（制表符分隔），多行复制含表头的 TSV；右键按所选方式复制。
            let kind = id.strip_prefix("overview-copy:").and_then(super::menus::parse_row_copy_kind);
            if id != "overview-copy-selected" && kind.is_none() {
                return true;
            }
            let Some(state) = self.active_overview() else { return true };
            let titles: Vec<String> = columns(state.level()).iter().map(|column| self.text(column.label_key())).collect();
            let Some(text) = state.copy_text(&titles, kind) else { return true };
            self.copied = text.clone();
            self.clipboard_out = Some(text);
            return true;
        }
        if id == "overview-copy-names" || id == "overview-copy-full-names" {
            let full = id == "overview-copy-full-names";
            let Some(state) = self.active_overview() else { return true };
            let target = state.target.clone();
            let names: Vec<String> = state
                .selected_rows()
                .iter()
                .map(|row| {
                    if full && row.kind.is_some() {
                        crate::adapters::qualified_object(target.engine, &target.object_database(), &target.schema, &row.name)
                    } else {
                        row.name.clone()
                    }
                })
                .collect();
            if !names.is_empty() {
                self.copy_to_clipboard(names.join("\n"));
            }
            return true;
        }
        if let Some(name) = id.strip_prefix("overview-copy-name:") {
            let Some((target, row)) = self.overview_row(name) else { return true };
            let text = if row.kind.is_some() {
                crate::adapters::qualified_object(target.engine, &target.object_database(), &target.schema, &row.name)
            } else {
                row.name.clone()
            };
            self.copied = text.clone();
            self.clipboard_out = Some(text);
            return true;
        }
        false
    }
}

impl Workbench {
    /// 概览页：标题与汇总、过滤框、可排序的列头和虚拟列表。
    pub(super) fn overview_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = Palette::of(cx);
        let m = self.metrics();
        let Some(state) = self.model.active_overview().cloned() else {
            return div().size_full().into_any_element();
        };
        let level = state.level();
        let has_rows = !state.rows.is_empty();
        let target = state.target.clone();
        let visible = state.visible_indices();
        let cols = columns(level);
        let heading_key = match level {
            StatsLevel::Databases => "catalog.overview.databases",
            StatsLevel::Schemas => "catalog.overview.schemas",
            StatsLevel::Objects => "catalog.overview.objects",
        };
        let path = [target.connection_name.as_str(), target.database.as_str(), target.schema.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" / ");
        let count_text = if state.filter.trim().is_empty() {
            crate::i18n::fill(&self.model.text("catalog.overview.count"), &[("count", &state.rows.len().to_string())])
        } else {
            crate::i18n::fill(
                &self.model.text("catalog.overview.filtered"),
                &[("shown", &visible.len().to_string()), ("count", &state.rows.len().to_string())],
            )
        };
        let (total, peak) = state.sizes(&visible);
        let size_text = total.map(|size| format!(" · {}", crate::i18n::fill(
            &self.model.text("catalog.overview.knownSize"), &[("size", &format_size(Some(size)))],
        ))).unwrap_or_default();
        // 一个值都没有的列（SQLite 没有注释、大小与更新时间）不占位置；还没读到行时先按整套列画表头。
        let shown: Vec<usize> = (0..cols.len()).filter(|index| state.rows.is_empty() || cols[*index].has_data(&state.rows)).collect();
        let total_width: f32 = shown.iter().map(|index| cols[*index].width()).sum();
        let width = self.model.layout().content_width as f32;
        let filter_w = if width < 820. { 160. } else { 240. };
        let filter = self.input_for(DraftField::OverviewFilter, &self.model.text("catalog.overview.filter"), false, window, cx);
        let header = kit::PageHeader::new("overview-header", path)
            .width(width)
            .subtitle(format!("{} · {count_text}{size_text}", self.model.text(heading_key)))
            .action(div().w(px(filter_w)).child(filter.prefix(kit::input_prefix(IconName::Search, kit::IconSize::INLINE, p.text_muted)).cleanable(true)))
            .action(kit::icon_button("overview-refresh", IconName::RefreshCw, self.t("catalog.overview.refresh"), act("overview-refresh", cx)).small());
        let missing_banner = state.missing.as_ref().map(|reason| {
            let text = format!("{}：{}", self.model.text("catalog.overview.statsMissing"), self.model.text(reason));
            div()
                .id("overview-stats-missing")
                .test_support()
                .px(px(m.page_pad_for(width)))
                .pb(px(Space::MD))
                .child(kit::banner(kit::BannerTone::Warn, IconName::TriangleAlert, SharedString::from(text), None, &p))
                .into_any_element()
        });
        // 与页头同一条左边线；单元格自带的内边距在这里扣掉。
        let pad = m.page_pad_for(width) - Space::SM;
        // 统计值来自引擎缓存（如 MySQL 8 的 information_schema_stats_expiry、PG 的 ANALYZE 估算）：滞后的提示挂在这些列头上。
        let stats_hint = (level == StatsLevel::Objects && state.missing.is_none()).then(|| self.t("catalog.overview.statsCached"));
        let column_header = {
            let mut row = div().flex_none().flex().items_center().bg(p.chrome).h(px(m.grid_row_h())).px(px(pad)).border_b_1().border_color(p.line);
            for index in &shown {
                let column = cols[*index];
                let active = state.sort == column;
                let arrow = if !active {
                    None
                } else if state.descending {
                    Some(IconName::ArrowDown)
                } else {
                    Some(IconName::ArrowUp)
                };
                let cell = kit::interactive_states(div().id(SharedString::from(format!("overview-sort-{}", column.id()))), &p, false)
                    .test_support()
                    .role(gpui_kit::Role::Button)
                    .aria_label(self.t(column.label_key()))
                    .flex_none()
                    .w(relative(column.width() / total_width))
                    .min_w(px(column.min_width()))
                    .h_full()
                    .px(px(Space::SM))
                    .flex()
                    .items_center()
                    .gap(px(Space::XS))
                    .when(column.numeric(), |this| this.justify_end())
                    .text_size(px(TypeScale::XS))
                    .font_weight(FontWeight::MEDIUM)
                    .rounded(px(Radius::TAG))
                    .hover(|style| style.bg(p.hover))
                    .when_some(stats_hint.clone().filter(|_| column.from_stats()), |this, hint| this.tooltip_text(hint))
                    .text_color(if active { p.accent_text } else { p.text_muted })
                    .child(div().truncate().child(self.t(column.label_key())))
                    .when_some(arrow, |this, arrow| this.child(kit::icon(arrow, 11., p.accent_text)))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.perform(&format!("overview-sort:{}", column.id()), cx);
                    }));
                row = row.child(cell);
            }
            row
        };
        let body: AnyElement = match &state.load {
            OverviewLoad::Pending | OverviewLoad::Loading if state.rows.is_empty() => {
                div().flex_1().child(crate::ui::loading::loading_state(self.spinners.element("overview-loading", gpui_kit::component::Size::Small, Some(p.accent), cx), self.t("catalog.overview.loading"), &p)).into_any_element()
            }
            OverviewLoad::Connecting => div().flex_1().child(crate::ui::loading::loading_state(self.spinners.element("overview-connecting", gpui_kit::component::Size::Small, Some(p.accent), cx), self.t("catalog.overview.connecting"), &p)).into_any_element(),
            OverviewLoad::Failed(reason) => {
                let retry = kit::secondary_button("overview-retry", Some(IconName::RefreshCw), self.t("common.retry"), act("overview-connect", cx));
                div()
                    .id("overview-error")
                    .test_support()
                    .flex_1()
                    .child(kit::error_state_with_action(self.t("catalog.overview.failed"), SharedString::from(self.model.text(reason)), retry, &p))
                    .into_any_element()
            }
            _ if state.rows.is_empty() => {
                let again = kit::secondary_button("overview-empty-refresh", Some(IconName::RefreshCw), self.t("catalog.overview.refresh"), act("overview-refresh", cx));
                div()
                    .flex_1()
                    .child(kit::empty_state_with_action(IconName::Database, self.t("catalog.overview.empty"), self.t("catalog.overview.emptyHint"), again, &p))
                    .into_any_element()
            }
            _ if visible.is_empty() => div()
                .flex_1()
                .child(kit::no_match_state(IconName::Search, self.t("catalog.overview.noMatch"), SharedString::from(state.filter.clone()), &p))
                .into_any_element(),
            _ => {
                let row_h = m.grid_row_h();
                let shown = std::rc::Rc::new(shown);
                let owner = cx.entity().downgrade();
                let rows = &state.rows;
                let selected_index = state.selected.as_ref().and_then(|name| visible.iter().position(|&i| &rows[i].name == name));
                let size_width = (width - 2. * pad) * OverviewColumn::Size.width() / total_width;
                let show_sizes = peak > 0 && size_width >= 156.;
                // 只在筛选、选择或排序变化时定位，避免普通滚动被重绘拉回选中项。
                let scroll_key = SharedString::from(format!("overview-list-scroll:{}", target.spec()));
                let scroll = window.use_keyed_state(ElementId::Name(scroll_key), cx, |_, _| {
                    (gpui_kit::UniformListScrollHandle::new(), None)
                }).update(cx, |(handle, previous), _| {
                    let next = (state.filter.clone(), state.sort, state.descending, selected_index);
                    if previous.as_ref() != Some(&next) {
                        handle.scroll_to_item(selected_index.unwrap_or(0), gpui_kit::ScrollStrategy::Nearest);
                        *previous = Some(next);
                    }
                    handle.clone()
                });
                let list = gpui_kit::uniform_list("overview-list", visible.len(), move |range, _, cx| {
                    owner
                        .update(cx, |this, cx| {
                            range
                                .map(|index| {
                                    let row = &state.rows[visible[index]];
                                    let selected = state.marks.contains_visible(state.selected.as_deref(), &row.name);
                                    let ratio = row.size.filter(|_| show_sizes).map(|size| size as f32 / peak as f32);
                                    this.overview_row_element(row, index, cols, &shown, total_width, pad, row_h, selected, ratio, cx)
                                })
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default()
                })
                .track_scroll(&scroll)
                .size_full();
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(list)
                    .child(kit::scrollbar_overlay("overview-list-bar", &scroll, kit::ScrollbarAxis::Vertical))
                    .into_any_element()
            }
        };
        div()
            .id("overview-page")
            .test_support()
            .track_focus(&self.host().overview_focus)
            // R14：回车 = 双击（库/模式进入下一层，表/视图打开数据）；上下方向键移动选中。都不触发破坏性操作。
            .on_key_down(cx.listener(|this, event: &gpui_kit::KeyDownEvent, _, cx| {
                let mods = event.keystroke.modifiers;
                // R5：⌘C 复制选中对象的名称（多选时每行一个），⌥⌘C 复制完整名称；行数据走右键“复制为 TSV”。
                if event.keystroke.key == "c" && mods.secondary(cx) && !mods.shift {
                    if this.model.active_overview().is_some_and(|state| state.selected.is_some()) {
                        cx.stop_propagation();
                        this.perform(if mods.alt { "overview-copy-full-names" } else { "overview-copy-names" }, cx);
                    }
                    return;
                }
                // Shift+上下扩展多选（R13）。
                if mods.shift && !mods.secondary(cx) && !mods.alt && matches!(event.keystroke.key.as_str(), "up" | "down") {
                    cx.stop_propagation();
                    this.perform(if event.keystroke.key == "down" { "overview-extend-next" } else { "overview-extend-prev" }, cx);
                    return;
                }
                if mods.modified() {
                    return;
                }
                let command = match event.keystroke.key.as_str() {
                    "enter" => "overview-activate-selected",
                    "down" => "overview-next",
                    "up" => "overview-prev",
                    _ => return,
                };
                cx.stop_propagation();
                this.perform(command, cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(p.surface)
            .child(header)
            .children(missing_banner)
            .when(has_rows, |this| this.child(column_header))
            .child(div().flex_1().min_h_0().flex().flex_col().child(body))
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn overview_row_element(&self, row: &StatRow, index: usize, cols: &'static [OverviewColumn], shown: &[usize], total_width: f32, pad: f32, row_h: f32, selected: bool, size_ratio: Option<f32>, cx: &mut Context<Self>) -> AnyElement {
        let p = Palette::of(cx);
        const SIZE_LABEL_WIDTH: f32 = 80.;
        let name = row.name.clone();
        let click_name = name.clone();
        let menu_name = name.clone();
        let icon = match row.kind {
            Some(crate::catalog::model::ObjectKind::View) => IconName::Eye,
            Some(_) => IconName::Table,
            None => IconName::Database,
        };
        let mut element = kit::row_states(div().id(SharedString::from(format!("overview-row-{index}"))), &p)
            .test_support()
            .role(gpui_kit::Role::Row)
            .aria_label(SharedString::from(name.clone()))
            .aria_selected(selected)
            // 虚拟列表的行按内容宽度布局：不写满宽时各列按百分比算不出宽度，整行挤在左边、与列头对不齐。
            .w_full()
            .h(px(row_h))
            .px(px(pad))
            .flex()
            .items_center()
            .when(selected, |this| this.bg(p.selection))
            .when(!selected, |this| this.hover(|style| style.bg(p.hover)))
            .text_size(px(TypeScale::SM));
        // `column_ix` 是整套列里的位置：“复制列”按它取值，与隐藏了哪些列无关。
        for column_ix in shown.iter().copied() {
            let column = &cols[column_ix];
            let text = column.text(row);
            let faint = text == MISSING || (*column == OverviewColumn::Comment && text.is_empty());
            // 右键先到单元格：记下所在的列，“复制值 / 列”取这一列；事件继续冒泡到行上打开菜单。
            let mut cell = div()
                .on_mouse_down(MouseButton::Right, cx.listener(move |this, _: &MouseDownEvent, _, _| {
                    if let Some(state) = this.model.active_overview_mut() {
                        state.menu_column = column_ix;
                    }
                }))
                .flex_none()
                .w(relative(column.width() / total_width))
                .min_w(px(column.min_width()))
                .px(px(Space::SM))
                .flex()
                .items_center()
                .gap(px(Space::SM))
                .text_color(if faint { p.text_faint } else if *column == OverviewColumn::Name { p.text } else { p.text_muted })
                .when(column.numeric(), |this| this.justify_end().font_features(kit::tabular_figures()));
            if *column == OverviewColumn::Name {
                let tint = if icon == IconName::Eye { p.ok } else { p.accent_text };
                cell = cell.child(kit::icon(icon, kit::IconSize::CONTROL, tint));
            }
            if let Some(ratio) = size_ratio.filter(|_| *column == OverviewColumn::Size) {
                cell = cell.child(
                    div().id(("overview-size-bar", index)).flex_1().h(px(Space::SM)).rounded(px(Radius::TAG))
                        .bg(p.line_soft).overflow_hidden().tooltip_text(self.t("catalog.overview.sizeBar"))
                        .when(ratio > 0., |bar| bar.child(div().h_full().w(relative(ratio)).bg(p.accent).rounded(px(Radius::TAG)))),
                );
            }
            cell = cell.child(div().min_w_0().truncate()
                .when(*column == OverviewColumn::Size && size_ratio.is_some(), |label| label.w(px(SIZE_LABEL_WIDTH)).text_right())
                .child(SharedString::from(text)));
            element = element.child(cell);
        }
        element
            .on_mouse_down(MouseButton::Right, cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.menu_at = event.position;
                this.perform(&format!("overview-menu:{menu_name}"), cx);
            }))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                window.focus(&this.host().overview_focus, cx);
                let mods = event.modifiers();
                let prefix = match RowPick::from_modifiers(mods.shift, mods.secondary(cx)) {
                    RowPick::Replace => "overview-select",
                    RowPick::Extend => "overview-select-extend",
                    RowPick::Toggle => "overview-select-toggle",
                };
                this.perform(&format!("{prefix}:{click_name}"), cx);
                if event.click_count() >= 2 && !mods.modified() {
                    this.perform(&format!("overview-activate:{click_name}"), cx);
                }
                cx.notify();
            }))
            .into_any_element()
    }
}
