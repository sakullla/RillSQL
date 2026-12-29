//! 统一对象搜索面板与命令面板对象范围（R2 / ADR-4）。
//!
//! 侧栏搜索框和命令面板“对象”范围都使用同一份 `ObjectSearchModel`、
//! 同一套 `catalog::search` 请求/响应与同一套结果/覆盖/失败呈现。
//! 这里不自动连接：只搜索已经有会话的连接；未连接连接、Redis/Mongo 与
//! 引擎无法一次覆盖的范围都会如实进入未覆盖报告。

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, div, px,
};

use crate::app::model::ObjectTarget;
use crate::app::views::connections::LinkStatus;
use crate::catalog::hierarchy::kind_label_key;
use crate::catalog::model::{Engine, ObjectKind};
use crate::catalog::search::{
    self, ConnectionSearchOutcome, ConnectionSearchPart, EngineSearchResult, SearchFailureKind, SearchHit, SearchReport,
    SearchStatus, UnsearchedReason,
};
use crate::ui::kit::{self, Palette, Radius, Space, Tip as _, TypeScale};
use crate::ui::kit::ScrollAreaExt as _;

use super::chrome::act;
use super::model::{PaletteEntry, WorkbenchModel, WorkItemKind, next_epoch};
use super::nav::NavRequest;
use super::view::Workbench;

/// 两个共用同一模型的对象搜索入口。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchSlotKind {
    #[default]
    Sidebar,
    Palette,
}

impl SearchSlotKind {
    pub fn code(self) -> &'static str {
        match self {
            SearchSlotKind::Sidebar => "s",
            SearchSlotKind::Palette => "p",
        }
    }

    pub fn parse(code: &str) -> Option<Self> {
        match code {
            "s" => Some(SearchSlotKind::Sidebar),
            "p" => Some(SearchSlotKind::Palette),
            _ => None,
        }
    }

    /// 每个入口各自持有一份在途读取的取消句柄；一个入口起新查询或清空时只取消自己。
    pub fn index(self) -> usize {
        match self {
            SearchSlotKind::Sidebar => 0,
            SearchSlotKind::Palette => 1,
        }
    }
}

/// 一轮对象搜索在一条入口上的状态；侧栏与命令面板各持一份，共用同一套组装与判定。
#[derive(Clone, Debug, Default)]
pub struct SearchSlot {
    pub query: String,
    pub generation: u64,
    pub loading: bool,
    pub pending: usize,
    pub order: Vec<String>,
    pub parts: BTreeMap<String, ConnectionSearchPart>,
    pub report: Option<SearchReport>,
    pub selected: usize,
    pub more_loading: BTreeSet<(String, String)>,
}

impl SearchSlot {
    pub fn hits(&self) -> &[SearchHit] {
        self.report.as_ref().map(|report| report.hits.as_slice()).unwrap_or(&[])
    }

    pub fn report(&self) -> Option<&SearchReport> {
        self.report.as_ref()
    }

    pub fn active(&self) -> bool {
        !self.query.trim().is_empty() || self.loading || self.report.as_ref().is_some_and(|report| !report.query.is_empty())
    }

    pub fn status(&self) -> SearchStatus {
        if self.query.trim().is_empty() {
            return SearchStatus::Idle;
        }
        self.report.as_ref().map(|report| report.status).unwrap_or(SearchStatus::Incomplete)
    }

    pub fn selected_index(&self) -> usize {
        self.selected.min(self.hits().len().saturating_sub(1))
    }

    fn recompute(&mut self) {
        if self.query.trim().is_empty() {
            self.report = None;
            self.loading = false;
            self.selected = 0;
            return;
        }
        let parts: Vec<ConnectionSearchPart> =
            self.order.iter().filter_map(|id| self.parts.get(id).cloned()).collect();
        let report = search::assemble_search_report(&self.query, parts);
        let hits = report.hits.len();
        self.report = Some(report);
        if hits == 0 {
            self.selected = 0;
        } else if self.selected >= hits {
            self.selected = hits - 1;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchTarget {
    pub connection_id: String,
    pub connection_name: String,
    pub engine: Engine,
}

#[derive(Clone, Debug)]
pub struct SearchDispatch {
    pub kind: SearchSlotKind,
    pub generation: u64,
    pub query: String,
    pub targets: Vec<SearchTarget>,
}

#[derive(Clone, Debug)]
pub struct SearchMoreDispatch {
    pub kind: SearchSlotKind,
    pub generation: u64,
    pub query: String,
    pub connection_id: String,
    pub connection_name: String,
    pub engine: Engine,
    pub database: String,
    pub offset: usize,
}

/// 统一对象搜索模型：两个入口共享同一套状态机、请求队列与报告组装。
#[derive(Clone, Debug, Default)]
pub struct ObjectSearchModel {
    pub sidebar: SearchSlot,
    pub palette: SearchSlot,
    next_generation: u64,
    dispatches: VecDeque<SearchDispatch>,
    more_dispatches: VecDeque<SearchMoreDispatch>,
}

impl ObjectSearchModel {
    pub fn slot(&self, kind: SearchSlotKind) -> &SearchSlot {
        match kind {
            SearchSlotKind::Sidebar => &self.sidebar,
            SearchSlotKind::Palette => &self.palette,
        }
    }

    fn slot_mut(&mut self, kind: SearchSlotKind) -> &mut SearchSlot {
        match kind {
            SearchSlotKind::Sidebar => &mut self.sidebar,
            SearchSlotKind::Palette => &mut self.palette,
        }
    }

    fn next_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.next_generation
    }
}

impl WorkbenchModel {
    /// 开始一轮统一对象搜索：连接快照在这一刻确定；仅已连接的关系型引擎交给视图在现有会话上查询。
    pub fn begin_object_search(&mut self, kind: SearchSlotKind, query: String) {
        let trimmed = query.trim().to_owned();
        let generation = self.object_search.next_generation();
        let mut order = Vec::new();
        let mut parts = BTreeMap::new();
        let mut targets = Vec::new();
        let mut pending = 0usize;
        if !trimmed.is_empty() {
            for row in &self.connections.rows {
                let id = row.saved.id.clone();
                let name = row.saved.name.clone();
                let engine = row.saved.engine;
                order.push(id.clone());
                if !search::engine_in_scope(engine) {
                    parts.insert(
                        id.clone(),
                        ConnectionSearchPart::not_searched(&id, &name, engine, UnsearchedReason::UnsupportedEngine),
                    );
                } else if self.connections.row_status(&id) != LinkStatus::Connected {
                    parts.insert(
                        id.clone(),
                        ConnectionSearchPart::not_searched(&id, &name, engine, UnsearchedReason::NotConnected),
                    );
                } else {
                    pending += 1;
                    targets.push(SearchTarget { connection_id: id, connection_name: name, engine });
                }
            }
        }
        let slot = self.object_search.slot_mut(kind);
        slot.query = trimmed.clone();
        slot.generation = generation;
        slot.loading = pending > 0;
        slot.pending = pending;
        slot.order = order;
        slot.parts = parts;
        slot.selected = 0;
        slot.more_loading.clear();
        slot.recompute();
        self.object_search.dispatches.push_back(SearchDispatch {
            kind,
            generation,
            query: trimmed,
            targets,
        });
    }

    pub fn set_object_search_query(&mut self, kind: SearchSlotKind, value: String) {
        self.begin_object_search(kind, value);
    }

    pub fn clear_object_search(&mut self, kind: SearchSlotKind) {
        self.begin_object_search(kind, String::new());
    }

    pub fn retry_object_search(&mut self, kind: SearchSlotKind) {
        let query = self.object_search.slot(kind).query.clone();
        self.begin_object_search(kind, query);
    }

    pub fn take_object_search_dispatch(&mut self) -> Option<SearchDispatch> {
        self.object_search.dispatches.pop_front()
    }

    pub fn take_object_search_more(&mut self) -> Option<SearchMoreDispatch> {
        self.object_search.more_dispatches.pop_front()
    }

    /// 一条连接的搜索结果回到模型：按代次与当前入口匹配；迟到或已被替换的结果被丢弃。
    pub fn apply_object_search_part(&mut self, generation: u64, part: ConnectionSearchPart) -> bool {
        let kind = if self.object_search.sidebar.generation == generation && !self.object_search.sidebar.query.trim().is_empty() {
            SearchSlotKind::Sidebar
        } else if self.object_search.palette.generation == generation && !self.object_search.palette.query.trim().is_empty() {
            SearchSlotKind::Palette
        } else {
            return false;
        };
        let slot = self.object_search.slot_mut(kind);
        if slot.pending == 0 || slot.parts.contains_key(&part.connection_id) {
            return false;
        }
        slot.parts.insert(part.connection_id.clone(), part);
        slot.pending = slot.pending.saturating_sub(1);
        if slot.pending == 0 {
            slot.loading = false;
        }
        slot.recompute();
        if kind == SearchSlotKind::Palette {
            let len = self.object_search.palette.hits().len();
            self.palette_index = self.palette_index.min(len.saturating_sub(1));
        }
        true
    }

    /// 某个截断范围展开更多命中：同一范围一次只发一个请求。
    pub fn request_object_search_more(&mut self, kind: SearchSlotKind, connection_id: &str, database: &str) -> bool {
        let key = (connection_id.to_owned(), database.to_owned());
        let slot = self.object_search.slot(kind);
        if slot.loading || slot.more_loading.contains(&key) {
            return false;
        }
        let Some(report) = slot.report() else { return false };
        let Some(connection) = report.connections.iter().find(|item| item.connection_id == connection_id) else { return false };
        let Some(entry) = connection.truncated.iter().find(|entry| entry.database == database) else { return false };
        let Some(row) = self.connections.rows.iter().find(|row| row.saved.id == connection_id) else { return false };
        let dispatch = SearchMoreDispatch {
            kind,
            generation: slot.generation,
            query: slot.query.clone(),
            connection_id: connection_id.to_owned(),
            connection_name: connection.connection.clone(),
            engine: row.saved.engine,
            database: database.to_owned(),
            offset: entry.fetched,
        };
        self.object_search.slot_mut(kind).more_loading.insert(key);
        self.object_search.more_dispatches.push_back(dispatch);
        true
    }

    /// 展开结果回到模型：合入命中并更新截断/失败状态；代次不符直接丢弃。
    pub fn apply_object_search_more(
        &mut self,
        generation: u64,
        connection_id: &str,
        database: &str,
        result: EngineSearchResult,
    ) -> bool {
        let kind = if self.object_search.sidebar.generation == generation && !self.object_search.sidebar.query.trim().is_empty() {
            SearchSlotKind::Sidebar
        } else if self.object_search.palette.generation == generation && !self.object_search.palette.query.trim().is_empty() {
            SearchSlotKind::Palette
        } else {
            return false;
        };
        let slot = self.object_search.slot_mut(kind);
        slot.more_loading.remove(&(connection_id.to_owned(), database.to_owned()));
        let Some(part) = slot.parts.get_mut(connection_id) else { return false };
        let ConnectionSearchOutcome::Searched(existing) = &mut part.outcome else { return false };
        let EngineSearchResult { hits, truncated, failures, unsearched, databases, kinds } = result;
        let added = hits.len()
            + failures
                .iter()
                .filter(|failure| failure.database == database && failure.kind == crate::catalog::search::SearchFailureKind::Undecodable)
                .map(|failure| failure.skipped)
                .sum::<usize>();
        existing.hits.extend(hits);
        existing.failures.extend(failures);
        for database in databases {
            if !existing.databases.contains(&database) {
                existing.databases.push(database);
            }
        }
        for kind in kinds {
            if !existing.kinds.contains(&kind) {
                existing.kinds.push(kind);
            }
        }
        for scope in unsearched {
            if !existing.unsearched.contains(&scope) {
                existing.unsearched.push(scope);
            }
        }
        let failed = existing.failures.iter().any(|failure| {
            (failure.database.is_empty() || failure.database == database)
                && failure.kind != crate::catalog::search::SearchFailureKind::Undecodable
        });
        if let Some(next) = truncated.iter().find(|entry| entry.database == database).cloned() {
            match existing.truncated.iter_mut().find(|entry| entry.database == database) {
                Some(entry) => {
                    entry.fetched += added.max(next.fetched);
                    entry.remaining = next.remaining;
                }
                None => existing.truncated.push(next),
            }
        } else if let Some(position) = existing.truncated.iter().position(|entry| entry.database == database) {
            if !failed {
                existing.truncated.remove(position);
            }
        }
        slot.recompute();
        true
    }

    pub fn move_object_search_selection(&mut self, kind: SearchSlotKind, delta: isize) {
        let slot = self.object_search.slot_mut(kind);
        let len = slot.hits().len();
        if len == 0 {
            slot.selected = 0;
            return;
        }
        let current = slot.selected.min(len - 1) as isize;
        let next = (current + delta).rem_euclid(len as isize) as usize;
        slot.selected = next;
        if kind == SearchSlotKind::Palette {
            self.palette_index = next;
        }
    }

    pub fn set_object_search_selection(&mut self, kind: SearchSlotKind, index: usize) {
        let len = self.object_search.slot(kind).hits().len();
        let selected = if len == 0 { 0 } else { index.min(len - 1) };
        self.object_search.slot_mut(kind).selected = selected;
        if kind == SearchSlotKind::Palette {
            self.palette_index = selected;
        }
    }

    /// 在树中显示一条命中：定位真实树节点，不把命中合入临时树节点。
    pub fn reveal_object_search_hit(&mut self, kind: SearchSlotKind, index: usize) -> bool {
        let Some(hit) = self.object_search.slot(kind).hits().get(index).cloned() else { return false };
        if kind == SearchSlotKind::Sidebar {
            self.clear_object_search(SearchSlotKind::Sidebar);
        } else {
            self.shell.close_overlay();
        }
        let scope = hit.scope();
        let target = super::model::RevealTarget::Object {
            connection_id: scope.connection_id.clone(),
            database: scope.database.clone(),
            schema: scope.schema.clone(),
            name: hit.object_name().to_owned(),
            kinds: vec![hit.kind()],
        };
        self.pending_reveal = None;
        self.reveal_target(&target)
    }

    fn search_hit_object_spec(&self, hit: &SearchHit) -> Option<String> {
        let scope = hit.scope();
        let row = self.connections.rows.iter().find(|row| row.saved.id == scope.connection_id)?;
        let target = ObjectTarget::new(
            &scope.connection_id,
            &scope.connection,
            &scope.database,
            &scope.schema,
            hit.object_name(),
            row.saved.engine.as_str(),
            &row.saved.env,
        );
        Some(target.spec())
    }

    /// Enter 默认动作：表/视图打开数据，其它对象打开定义，列打开所属表并定位列。
    /// Shift+Enter 辅助动作：表/视图/列打开结构页；其它对象仍打开定义。
    pub fn open_object_search_hit(&mut self, kind: SearchSlotKind, index: usize, secondary: bool) -> bool {
        let Some(hit) = self.object_search.slot(kind).hits().get(index).cloned() else { return true };
        let Some(spec) = self.search_hit_object_spec(&hit) else { return true };
        match hit {
            SearchHit::Column { .. } => {
                if secondary {
                    self.open_item(WorkItemKind::Structure, spec);
                } else {
                    let focus = Some((spec.clone(), hit.name().to_owned()));
                    if self.open_item(WorkItemKind::Table, spec) {
                        self.pending_column_focus = focus;
                    }
                }
            }
            SearchHit::Object { kind: object_kind, .. } => {
                if matches!(object_kind, ObjectKind::Table | ObjectKind::View) {
                    if secondary {
                        self.open_item(WorkItemKind::Structure, spec);
                    } else {
                        self.open_item(WorkItemKind::Table, spec);
                    }
                } else {
                    self.open_search_definition(&hit);
                }
            }
        }
        true
    }

    fn open_search_definition(&mut self, hit: &SearchHit) -> bool {
        let scope = hit.scope();
        let target = ObjectTarget::new(
            &scope.connection_id,
            &scope.connection,
            &scope.database,
            &scope.schema,
            hit.object_name(),
            "",
            "",
        );
        let (signature, relation) = match hit {
            SearchHit::Object { signature, relation, .. } => (signature.clone(), relation.clone()),
            SearchHit::Column { .. } => (String::new(), String::new()),
        };
        self.open_definition_for_target(&target, hit.kind(), &signature, &relation);
        true
    }

    /// 从统一搜索或命令面板的本地索引打开任意对象定义（只读查看器，不执行写操作）。
    pub(super) fn open_definition_for_target(
        &mut self,
        target: &ObjectTarget,
        kind: ObjectKind,
        signature: &str,
        relation: &str,
    ) -> bool {
        let Some(row) = self.connections.rows.iter().find(|row| row.saved.id == target.connection_id).cloned() else {
            self.notice_key = Some("catalog.tree.staleObject");
            self.notice_detail.clear();
            return false;
        };
        if !row.saved.engine.is_relational() || !crate::catalog::definition::ddl_available(row.saved.engine, kind) {
            self.notice_key = Some("catalog.tree.noDefinition");
            self.notice_detail = target.name.clone();
            return false;
        }
        let epoch = next_epoch();
        let node_id = format!("object-search:{epoch}");
        let object = crate::catalog::hierarchy::ObjectKey {
            connection_id: target.connection_id.clone(),
            connection_name: row.saved.name.clone(),
            engine: row.saved.engine,
            database: target.database.clone(),
            schema: target.schema.clone(),
            name: target.name.clone(),
            kind,
        };
        self.ddl_view = Some(super::model::DdlView {
            epoch,
            node_id: node_id.clone(),
            object,
            signature: signature.to_owned(),
            relation: relation.to_owned(),
            copy_only: false,
            loading: true,
            text: None,
            rebuilt: false,
            missing: Vec::new(),
            error: None,
        });
        self.nav_requests.push_back(NavRequest::Definition(node_id));
        true
    }

    /// 命令面板对象范围使用统一搜索报告中的命中，带类型与完整路径。
    pub fn object_search_palette_entries(&self) -> Vec<PaletteEntry> {
        let slot = &self.object_search.palette;
        slot.hits()
            .iter()
            .enumerate()
            .map(|(index, hit)| {
                let group = hit_palette_group(hit);
                PaletteEntry {
                    id: format!("object-search-open:{}:{}", SearchSlotKind::Palette.code(), index),
                    group,
                    label_key: palette_hit_label_key(group, hit),
                    label: hit.name().to_owned(),
                    detail: hit.path(),
                    shortcut: None,
                    blocked: false,
                }
            })
            .collect()
    }

    /// 命令面板对象范围空态文案：加载中/无匹配/覆盖不完整/尚未输入分开。
    pub fn object_search_empty_key(&self, kind: SearchSlotKind) -> &'static str {
        let slot = self.object_search.slot(kind);
        if slot.query.trim().is_empty() {
            return "ui.objectSearch.prompt";
        }
        if slot.loading {
            return "ui.objectSearch.loading";
        }
        match slot.status() {
            SearchStatus::NoMatch => "ui.objectSearch.noMatch",
            SearchStatus::Incomplete => "ui.objectSearch.incomplete",
            SearchStatus::Partial => "ui.objectSearch.noMatch",
            SearchStatus::Complete | SearchStatus::Idle => "ui.objectSearch.noMatch",
        }
    }

    /// 侧栏搜索是否正在显示结果面板（输入非空或已有本轮报告）。
    pub fn sidebar_search_active(&self) -> bool {
        self.object_search.sidebar.active()
    }

    /// 统一搜索命令：侧栏/面板/覆盖报告的动作入口。
    pub fn object_search_command(&mut self, id: &str) -> bool {
        if id == "explorer-tree-filter-toggle" {
            self.tree_filter_open = !self.tree_filter_open;
            if !self.tree_filter_open {
                self.clear_object_filter();
            }
            return true;
        }
        if id == "explorer-search-clear" || id == "object-search-clear" {
            self.clear_object_search(SearchSlotKind::Sidebar);
            return true;
        }
        if let Some(rest) = id.strip_prefix("object-search-clear:") {
            if let Some(kind) = SearchSlotKind::parse(rest) {
                self.clear_object_search(kind);
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("object-search-retry:") {
            if let Some(kind) = SearchSlotKind::parse(rest) {
                self.retry_object_search(kind);
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("object-search-open:") {
            if let Some((code, index)) = rest.split_once(':') {
                if let (Some(kind), Ok(index)) = (SearchSlotKind::parse(code), index.parse::<usize>()) {
                    self.open_object_search_hit(kind, index, false);
                }
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("object-search-secondary:") {
            if let Some((code, index)) = rest.split_once(':') {
                if let (Some(kind), Ok(index)) = (SearchSlotKind::parse(code), index.parse::<usize>()) {
                    self.open_object_search_hit(kind, index, true);
                }
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("object-search-reveal:") {
            if let Some((code, index)) = rest.split_once(':') {
                if let (Some(kind), Ok(index)) = (SearchSlotKind::parse(code), index.parse::<usize>()) {
                    self.reveal_object_search_hit(kind, index);
                }
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("object-search-more:") {
            if let Some((code, payload)) = rest.split_once(':') {
                if let (Some(kind), Some((connection_id, database))) = (SearchSlotKind::parse(code), payload.split_once('\u{1}')) {
                    self.request_object_search_more(kind, connection_id, database);
                }
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("object-search-copy-raw:") {
            let Some((code, payload)) = rest.split_once(':') else { return true };
            let mut parts = payload.splitn(3, '\u{1}');
            let Some(connection_id) = parts.next() else { return true };
            let Some(database) = parts.next() else { return true };
            let Some(raw) = parts.next() else { return true };
            if let Some(kind) = SearchSlotKind::parse(code) {
                let found = self
                    .object_search
                    .slot(kind)
                    .report()
                    .and_then(|report| report.connections.iter().find(|item| item.connection_id == connection_id))
                    .and_then(|connection| {
                        connection
                            .failures
                            .iter()
                            .find(|failure| failure.database == database && failure.raw.as_deref() == Some(raw))
                    })
                    .is_some();
                if found {
                    self.copy_to_clipboard(raw.to_owned());
                }
            }
            return true;
        }
        false
    }
}

fn hit_palette_group(hit: &SearchHit) -> &'static str {
    match hit {
        SearchHit::Column { .. } => "column",
        SearchHit::Object { kind, .. } => match kind {
            ObjectKind::Table => "table",
            ObjectKind::View => "view",
            ObjectKind::Function => "function",
            ObjectKind::Procedure => "procedure",
            ObjectKind::Trigger => "trigger",
            ObjectKind::Sequence => "sequence",
            ObjectKind::Enum => "enum",
            ObjectKind::Domain => "domain",
            ObjectKind::Extension => "extension",
            ObjectKind::Event => "event",
        },
    }
}

fn palette_hit_label_key(group: &str, hit: &SearchHit) -> &'static str {
    if group == "column" {
        "catalog.kind.column"
    } else {
        kind_label_key(hit.kind())
    }
}

fn hit_kind_label(model: &WorkbenchModel, hit: &SearchHit) -> String {
    match hit {
        SearchHit::Column { object_kind, .. } => {
            format!("{} · {}", model.text(kind_label_key(*object_kind)), model.text("catalog.kind.column"))
        }
        SearchHit::Object { kind, .. } => model.text(kind_label_key(*kind)),
    }
}

fn unsearched_reason_key(reason: UnsearchedReason) -> &'static str {
    match reason {
        UnsearchedReason::NotConnected => "ui.objectSearch.reason.notConnected",
        UnsearchedReason::UnsupportedEngine => "ui.objectSearch.reason.unsupportedEngine",
        UnsearchedReason::CrossDatabase => "ui.objectSearch.reason.crossDatabase",
        UnsearchedReason::NoAccess => "ui.objectSearch.reason.noAccess",
        UnsearchedReason::SystemScope => "ui.objectSearch.reason.systemScope",
    }
}

/// 同一原因只显示一次，按报告顺序保留完整的连接、库和模式路径。
fn unsearched_groups(report: &SearchReport) -> Vec<(UnsearchedReason, Vec<String>)> {
    let mut groups: Vec<(UnsearchedReason, Vec<String>)> = Vec::new();
    for connection in &report.connections {
        let label = if connection.connection.trim().is_empty() { &connection.connection_id } else { &connection.connection };
        for scope in &connection.unsearched {
            let mut target = label.clone();
            if connection.searched {
                for part in [&scope.database, &scope.scope].into_iter().filter(|part| !part.is_empty()) {
                    target.push_str(" / ");
                    target.push_str(part);
                }
            }
            if let Some((_, targets)) = groups.iter_mut().find(|(reason, _)| *reason == scope.reason) {
                targets.push(target);
            } else {
                groups.push((scope.reason, vec![target]));
            }
        }
    }
    groups
}

fn failure_kind_key(kind: SearchFailureKind) -> &'static str {
    match kind {
        SearchFailureKind::Permission => "ui.objectSearch.failure.permission",
        SearchFailureKind::Unavailable => "ui.objectSearch.failure.unavailable",
        SearchFailureKind::Undecodable => "ui.objectSearch.failure.undecodable",
        SearchFailureKind::Unrecognized => "ui.objectSearch.failure.unrecognized",
    }
}

impl Workbench {
    fn search_summary_text(&self, kind: SearchSlotKind) -> SharedString {
        let slot = self.model.object_search.slot(kind);
        if slot.query.trim().is_empty() {
            return self.t("ui.objectSearch.prompt");
        }
        if slot.loading {
            return SharedString::from(i18n_fill(
                &self.model.text("ui.objectSearch.searching"),
                &[("n", &slot.pending.to_string())],
            ));
        }
        let Some(report) = slot.report() else { return self.t("ui.objectSearch.prompt") };
        match report.status {
            SearchStatus::Complete => SharedString::from(i18n_fill(
                &self.model.text("ui.objectSearch.matches"),
                &[("n", &report.hits.len().to_string())],
            )),
            SearchStatus::NoMatch => self.t("ui.objectSearch.noMatch"),
            SearchStatus::Partial => SharedString::from(i18n_fill(
                &self.model.text("ui.objectSearch.partial"),
                &[("n", &report.hits.len().to_string())],
            )),
            SearchStatus::Incomplete => self.t("ui.objectSearch.incomplete"),
            SearchStatus::Idle => self.t("ui.objectSearch.prompt"),
        }
    }

    fn search_coverage_text(&self, kind: SearchSlotKind) -> Option<SharedString> {
        let slot = self.model.object_search.slot(kind);
        let report = slot.report()?;
        if slot.loading {
            return None;
        }
        if report.query.is_empty() {
            return None;
        }
        let searched = report.coverage.searched_connections.len();
        let unsearched = report.coverage.unsearched_connections.len()
            + report
                .connections
                .iter()
                .filter(|connection| connection.searched)
                .map(|connection| connection.unsearched.iter().filter(|scope| scope.reason.blocks_no_match()).count())
                .sum::<usize>();
        let template = self.model.text("ui.objectSearch.coverage");
        Some(SharedString::from(i18n_fill(
            &template,
            &[("searched", &searched.to_string()), ("unsearched", &unsearched.to_string())],
        )))
    }

    /// 提交通用搜索结果条目：命中列表 + 覆盖/失败/截断/未覆盖说明。侧栏与命令面板共用。
    fn search_result_body(&self, kind: SearchSlotKind, include_hits: bool, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let slot = self.model.object_search.slot(kind);
        let mut out = Vec::new();
        let hits = slot.hits();
        if include_hits && !hits.is_empty() {
            let mut list = div()
                .id(SharedString::from(format!("search-hits-{}", kind.code())))
                .test_support()
                .role(Role::List)
                .flex()
                .flex_col()
                .gap(px(Space::XXS));
            for (index, hit) in hits.iter().enumerate() {
                let selected = index == slot.selected_index();
                let hit_id = SharedString::from(format!("search-hit-{}:{}", kind.code(), index));
                let open_cmd = format!("object-search-open:{}:{}", kind.code(), index);
                let type_label = SharedString::from(hit_kind_label(&self.model, hit));
                let label = SharedString::from(hit.name().to_owned());
                let path = SharedString::from(hit.path());
                let reveal_cmd = format!("object-search-reveal:{}:{}", kind.code(), index);
                let hit_icon = match hit {
                    SearchHit::Column { .. } => gpui_kit::assets::IconName::Columns3,
                    SearchHit::Object { kind: ObjectKind::View, .. } => gpui_kit::assets::IconName::Eye,
                    SearchHit::Object { kind: ObjectKind::Function | ObjectKind::Procedure, .. } => gpui_kit::assets::IconName::SquareCode,
                    _ => gpui_kit::assets::IconName::Table,
                };
                let row = kit::row_states(div().id(hit_id), p)
                    .test_support()
                    .role(Role::ListItem)
                    .aria_label(SharedString::from(format!("{} · {} · {}", label, type_label, path)))
                    .aria_selected(selected)
                    .relative()
                    .flex_none()
                    .px(px(Space::SM))
                    .py(px(Space::SM))
                    .flex()
                    .items_center()
                    .gap(px(Space::SM))
                    .rounded(px(Radius::CONTROL))
                    .when(selected, |this| this.bg(p.selection))
                    // 侧栏里的选中行只用浅底；命令面板另有左侧色条。
                    .when(selected && kind != SearchSlotKind::Sidebar, |this| {
                        this.child(
                            div()
                                .absolute()
                                .left_0()
                                .top(px(Space::XS))
                                .bottom(px(Space::XS))
                                .w(px(Space::XXS))
                                .rounded(px(Radius::TAG))
                                .bg(p.accent),
                        )
                    })
                    .when(!selected, |this| this.hover(|style| style.bg(p.hover)))
                    .child(kit::icon(hit_icon, kit::IconSize::CONTROL, if selected { p.accent_text } else { p.text_muted }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(Space::XXS))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(Space::XS))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("search-hit-name-{}:{}", kind.code(), index)))
                                            .test_support()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(TypeScale::SM))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text)
                                            .child(label),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("search-hit-kind-{}:{}", kind.code(), index)))
                                            .test_support()
                                            .role(Role::Status)
                                            .aria_label(type_label.clone())
                                            .flex_none()
                                            .px(px(Space::XS))
                                            .rounded(px(Radius::TAG))
                                            .bg(if selected { p.accent_soft } else { p.badge })
                                            .text_size(px(TypeScale::XS))
                                            .text_color(if selected { p.accent_text } else { p.text_muted })
                                            .child(type_label),
                                    ),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("search-hit-path-{}:{}", kind.code(), index)))
                                    .test_support()
                                    .min_w_0()
                                    .truncate()
                                    .tooltip_text(path.clone())
                                    .text_size(px(TypeScale::XS))
                                    .text_color(p.text_faint)
                                    .child(path),
                            ),
                    )
                    .child(
                        kit::icon_button(
                            SharedString::from(format!("search-hit-reveal-{}:{}", kind.code(), index)),
                            gpui_kit::assets::IconName::LocateFixed,
                            self.t("ui.explorer.locate"),
                            act(reveal_cmd, cx),
                        )
                        .xsmall()
                        .tooltip(self.t("ui.explorer.locate")),
                    )
                    .on_click(cx.listener(move |this, _: &gpui_kit::ClickEvent, _, cx| {
                        let cmd = open_cmd.clone();
                        this.perform(&cmd, cx);
                        cx.notify();
                    }));
                list = list.child(row);
            }
            out.push(list.into_any_element());
        }
        let Some(report) = slot.report() else { return out };
        if report.query.is_empty() {
            return out;
        }
        let mut notices = div()
            .id(SharedString::from(format!("search-notices-{}", kind.code())))
            .test_support()
            .mt(px(Space::XS))
            .pt(px(Space::SM))
            .border_t_1()
            .border_color(p.line_soft)
            .flex()
            .flex_col()
            .gap(px(Space::SM))
            .px(px(Space::XS))
            .pb(px(Space::XS))
            .text_size(px(TypeScale::XS));
        let mut failure_rows = 0usize;
        let mut more_rows = 0usize;
        let mut unsearched_items: Vec<AnyElement> = Vec::new();
        for connection in &report.connections {
            let label = if connection.connection.trim().is_empty() { connection.connection_id.as_str() } else { connection.connection.as_str() };
            for failure in &connection.failures {
                let target = if failure.database.is_empty() {
                    label.to_owned()
                } else {
                    format!("{label} / {}", failure.database)
                };
                let reason = self.model.text(failure_kind_key(failure.kind));
                let detail = match failure.kind {
                    SearchFailureKind::Undecodable => i18n_fill(
                        &self.model.text("ui.objectSearch.skippedRows"),
                        &[("n", &failure.skipped.to_string())],
                    ),
                    _ => reason.clone(),
                };
                let row = div()
                    .id(SharedString::from(format!("search-failure-{}:{}", kind.code(), failure_rows)))
                    .test_support()
                    .role(Role::Status)
                    .aria_label(SharedString::from(format!("{target} · {detail}")))
                    .rounded(px(Radius::CONTROL))
                    .bg(p.danger_soft.opacity(0.65))
                    .border_1()
                    .border_color(p.danger.opacity(0.24))
                    .px(px(Space::SM))
                    .py(px(Space::SM))
                    .flex()
                    .flex_col()
                    .gap(px(Space::XS))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(Space::XS))
                            .text_color(p.danger)
                            .child(kit::icon(gpui_kit::assets::IconName::TriangleAlert, kit::IconSize::INLINE, p.danger))
                            .child(
                                div()
                                    .id(SharedString::from(format!("search-failure-reason-{}:{}", kind.code(), failure_rows)))
                                    .test_support()
                                    .role(Role::Status)
                                    .flex_1()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .font_weight(FontWeight::MEDIUM)
                                    .aria_label(SharedString::from(format!("{target} · {detail}")))
                                    .child(kit::selectable_text(
                                        SharedString::from(format!("search-failure-reason-text-{}:{}", kind.code(), failure_rows)),
                                        SharedString::from(format!("{target} · {detail}")),
                                    )),
                            ),
                    );
                let row = if let Some(raw) = failure.raw.as_deref().filter(|raw| !raw.trim().is_empty()) {
                    let copy_cmd = format!(
                        "object-search-copy-raw:{}:{}\u{1}{}\u{1}{}",
                        kind.code(),
                        connection.connection_id,
                        failure.database,
                        raw
                    );
                    row.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(Space::XS))
                            .child(
                                div()
                                    .id(SharedString::from(format!("search-failure-raw-{}:{}", kind.code(), failure_rows)))
                                    .test_support()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .tooltip_text(SharedString::from(raw.to_owned()))
                                    .text_size(px(TypeScale::XS))
                                    .text_color(p.text_muted)
                                    .child(kit::selectable_text(
                                        SharedString::from(format!("search-failure-raw-text-{}:{}", kind.code(), failure_rows)),
                                        SharedString::from(raw.to_owned()),
                                    )),
                            )
                            .child(
                                kit::icon_button(
                                    SharedString::from(format!("search-failure-copy-{}:{}", kind.code(), failure_rows)),
                                    gpui_kit::assets::IconName::Copy,
                                    self.t("ui.objectSearch.copyRaw"),
                                    act(copy_cmd, cx),
                                )
                                .xsmall()
                                .tooltip(self.t("ui.objectSearch.copyRaw")),
                            ),
                    )
                } else {
                    row
                };
                notices = notices.child(row);
                failure_rows += 1;
            }
            for entry in &connection.truncated {
                let target = if entry.database.is_empty() {
                    label.to_owned()
                } else {
                    format!("{label} / {}", entry.database)
                };
                let loading = slot.more_loading.contains(&(connection.connection_id.clone(), entry.database.clone()));
                let text = match entry.remaining {
                    Some(remaining) => i18n_fill(
                        &self.model.text("ui.objectSearch.more"),
                        &[("target", &target), ("n", &remaining.to_string())],
                    ),
                    None => i18n_fill(&self.model.text("ui.objectSearch.moreUnknown"), &[("target", &target)]),
                };
                let more_cmd = format!(
                    "object-search-more:{}:{}\u{1}{}",
                    kind.code(),
                    connection.connection_id,
                    entry.database
                );
                notices = notices.child(
                    div()
                        .id(SharedString::from(format!("search-more-{}:{}", kind.code(), more_rows)))
                        .test_support()
                        .rounded(px(Radius::CONTROL))
                        .bg(p.accent_soft.opacity(0.45))
                        .px(px(Space::SM))
                        .py(px(Space::XS))
                        .flex()
                        .items_center()
                        .gap(px(Space::XS))
                        .tooltip_text(SharedString::from(text.clone()))
                        .child(div().flex_1().min_w_0().truncate().text_color(p.text_muted).child(SharedString::from(text)))
                        .child(
                            kit::tool_button(
                                SharedString::from(format!("search-more-btn-{}:{}", kind.code(), more_rows)),
                                Some(gpui_kit::assets::IconName::ChevronDown),
                                self.t(if loading { "ui.objectSearch.moreLoading" } else { "ui.objectSearch.moreExpand" }),
                                act(more_cmd, cx),
                            )
                            .xsmall()
                            .disabled(loading),
                        ),
                );
                more_rows += 1;
            }
        }
        for (index, (reason, targets)) in unsearched_groups(report).into_iter().enumerate() {
            let reason_text = self.model.text(unsearched_reason_key(reason));
            let targets = targets.join(", ");
            let full_text = format!("{reason_text} · {targets}");
            let dot_color = if reason.blocks_no_match() { p.warn } else { p.text_faint };
            unsearched_items.push(
                div()
                    .id(SharedString::from(format!("search-unsearched-{}:{}", kind.code(), index)))
                    .test_support()
                    .tooltip_text(SharedString::from(full_text.clone()))
                    .flex()
                    .items_center()
                    .gap(px(Space::SM))
                    .py(px(Space::XXS))
                    .child(kit::status_dot(dot_color))
                    .child(
                        div()
                            .id(SharedString::from(format!("search-unsearched-text-{}:{}", kind.code(), index)))
                            .test_support()
                            .role(Role::Status)
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(p.text_muted)
                            .aria_label(SharedString::from(full_text.clone()))
                            .child(kit::selectable_text(
                                SharedString::from(format!("search-unsearched-selectable-{}:{}", kind.code(), index)),
                                SharedString::from(full_text),
                            )),
                    )
                    .into_any_element(),
            );
        }
        let unsearched_rows = unsearched_items.len();
        if !unsearched_items.is_empty() {
            notices = notices.child(
                div()
                    .rounded(px(Radius::CONTROL))
                    .bg(p.sunken.opacity(0.7))
                    .border_1()
                    .border_color(p.line_soft)
                    .px(px(Space::SM))
                    .py(px(Space::XS))
                    .flex()
                    .flex_col()
                    .gap(px(Space::XXS))
                    .children(unsearched_items),
            );
        }
        if failure_rows + more_rows + unsearched_rows > 0 || report.coverage.failures > 0 || report.coverage.truncated > 0 {
            if failure_rows > 0 {
                notices = notices.child(
                    div()
                        .flex()
                        .items_center()
                        .child(
                            kit::secondary_button(
                                SharedString::from(format!("search-retry-{}", kind.code())),
                                Some(gpui_kit::assets::IconName::RefreshCw),
                                self.t("ui.objectSearch.retry"),
                                act(format!("object-search-retry:{}", kind.code()), cx),
                            )
                            .xsmall(),
                        ),
                );
            }
            out.push(notices.into_any_element());
        }
        out
    }

    /// 侧栏统一搜索面板：替换树列表显示，Esc 清除并回到树；本地过滤仍由独立入口承担。
    pub(super) fn sidebar_search_panel(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let slot_kind = SearchSlotKind::Sidebar;
        let slot = self.model.object_search.slot(slot_kind);
        let summary = self.search_summary_text(slot_kind);
        let coverage = self.search_coverage_text(slot_kind);
        let panel = div()
            .id("sidebar-search-panel")
            .test_support()
            .role(Role::List)
            .aria_label(self.t("ui.objectSearch.title"))
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .px(px(Space::MD))
                    .py(px(Space::XS))
                    .flex()
                    .flex_col()
                    .gap(px(Space::XXS))
                    .border_b_1()
                    .border_color(p.line_soft)
                    .child(
                        div()
                            .id("sidebar-search-summary")
                            .test_support()
                            .role(Role::Status)
                            .aria_label(summary.clone())
                            .min_w_0()
                            .whitespace_normal()
                            .text_size(px(TypeScale::SM))
                            .font_weight(FontWeight::MEDIUM)
                            .child(summary.clone()),
                    )
                    .when_some(coverage, |this, coverage| {
                        this.child(
                            div()
                                .id("sidebar-search-coverage")
                                .test_support()
                                .role(Role::Status)
                                .aria_label(coverage.clone())
                                .min_w_0()
                                .whitespace_normal()
                                .text_size(px(TypeScale::XS))
                                .text_color(p.text_faint)
                                .child(coverage),
                        )
                    }),
            );
        let mut body = div()
            .id("sidebar-search-scroll")
            .flex_1()
            .min_h_0()
            .scroll_area_y()
            .p(px(Space::XS))
            .flex()
            .flex_col()
            .gap(px(Space::XS));
        if slot.query.trim().is_empty() {
            body = body.child(
                div()
                    .id("sidebar-search-prompt")
                    .test_support()
                    .px(px(Space::MD))
                    .py(px(Space::MD))
                    .text_size(px(TypeScale::SM))
                    .text_color(p.text_muted)
                    .child(self.t("ui.objectSearch.promptHint")),
            );
        } else {
            if slot.loading {
                body = body.child(
                    div()
                        .id("sidebar-search-loading")
                        .test_support()
                        .flex()
                        .items_center()
                        .gap(px(Space::SM))
                        .px(px(Space::MD))
                        .py(px(Space::SM))
                        .child(self.spinners.element("sidebar-search-loading-spin", gpui_kit::component::Size::XSmall, Some(p.text_muted), cx))
                        .child(div().text_size(px(TypeScale::SM)).text_color(p.text_muted).child(summary)),
                );
            }
            for element in self.search_result_body(slot_kind, true, p, cx) {
                body = body.child(element);
            }
        }
        let hint = |keys: &'static str, label: SharedString| {
            div().flex().items_center().gap(px(Space::XS)).child(kit::kbd(keys, p)).child(label)
        };
        panel
            .child(body)
            .child(
                div()
                    .id("sidebar-search-footer")
                    .test_support()
                    .flex_none()
                    .px(px(Space::SM))
                    .py(px(Space::XS))
                    .border_t_1()
                    .border_color(p.line_soft)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(Space::SM))
                    .text_size(px(TypeScale::XS))
                    .text_color(p.text_faint)
                    .child(hint("↑↓", self.t("ui.objectSearch.hintMove")))
                    .child(hint("Enter", self.t("ui.objectSearch.hintOpen")))
                    .child(hint("Shift+Enter", self.t("ui.objectSearch.hintSecondary")))
                    .child(hint("Esc", self.t("ui.objectSearch.hintClear"))),
            )
            .into_any_element()
    }

    /// 命令面板对象范围的覆盖/失败/未覆盖/截断说明；与侧栏读取同一份报告。
    pub(super) fn palette_object_search_notices(&self, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let slot_kind = SearchSlotKind::Palette;
        let slot = self.model.object_search.slot(slot_kind);
        if slot.query.trim().is_empty() {
            return None;
        }
        let summary = self.search_summary_text(slot_kind);
        let coverage = self.search_coverage_text(slot_kind);
        let short = self.model.viewport_height < 540;
        let mut container = div()
            .id("palette-search-summary")
            .test_support()
            .role(Role::Region)
            .aria_label(summary.clone())
            .flex_none()
            .px(px(if short { Space::ZERO } else { Space::LG }))
            .py(px(if short { Space::XXS } else { Space::SM }))
            .border_b_1()
            .border_color(p.line_soft)
            .flex()
            .when(short, |this| this.flex_wrap().items_center().gap_x(px(Space::LG)))
            .when(!short, |this| this.flex_col().gap(px(Space::XXS)))
            .child(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_size(px(TypeScale::XS))
                    .font_weight(FontWeight::MEDIUM)
                    .child(summary),
            );
        if let Some(coverage) = coverage {
            container = container.child(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_size(px(TypeScale::XS))
                    .text_color(p.text_faint)
                    .child(coverage),
            );
        }
        let extras = self.search_result_body(slot_kind, false, p, cx);
        if !extras.is_empty() {
            // 大量连接失败时限制提示区高度，键盘选择的结果和底部快捷键仍有显示空间。
            let max_height = (self.model.viewport_height as f32 * 0.2).clamp(80., 150.);
            container = container.child(
                div().id("palette-search-notices").test_support().w_full().max_h(px(max_height))
                    .scroll_area_y().child(div().flex_none().children(extras)),
            );
        }
        Some(container.into_any_element())
    }
}

fn i18n_fill(template: &str, args: &[(&str, &str)]) -> String {
    crate::i18n::fill(template, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsearched_groups_keep_targets_and_coverage_separate() {
        use search::UnsearchedScope;
        use UnsearchedReason::{NotConnected, SystemScope, UnsupportedEngine};
        let report = search::assemble_search_report("orders", vec![
            ConnectionSearchPart::not_searched("a", "cache", Engine::Redis, UnsupportedEngine),
            ConnectionSearchPart::not_searched("b", "demo", Engine::Sqlite, NotConnected),
            ConnectionSearchPart::not_searched("c", "docs", Engine::Mongodb, UnsupportedEngine),
            ConnectionSearchPart::searched("d", "shop", Engine::Postgres, EngineSearchResult {
                unsearched: vec![UnsearchedScope::system_scope("main", "system")],
                ..Default::default()
            }),
        ]);
        let groups = unsearched_groups(&report);
        assert_eq!(groups, vec![
            (UnsupportedEngine, vec!["cache".to_string(), "docs".to_string()]),
            (NotConnected, vec!["demo".to_string()]),
            (SystemScope, vec!["shop / main / system".to_string()]),
        ]);
        assert_eq!(report.coverage.unsearched_connections.len(), 3);
        assert!(!report.no_match());
    }
}
