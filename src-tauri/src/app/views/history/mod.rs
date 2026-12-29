//! 历史和保存的查询只恢复草稿。这里没有任何执行 SQL 的入口。

use gpui_kit::assets::IconName;

use crate::application::AppServices;
use crate::query::{HistoryEntry, RenameRequest, SaveRequest, SavedQuery};
use crate::ui::read_table::{row_list_clipboard_text, row_list_copy_text, CopyKind, ReadColumn, ReadRows, RowMarks, RowPick};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistorySection {
    Runs,
    Saved,
}

/// 列表在界面上的五种可区分状态：读取中、空、筛选无命中、失败、正常。
/// 两个分区（运行记录 / 保存的查询）共用这一套判断，页面不再各自解释“空”。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListPhase {
    Loading,
    Empty,
    NoMatch,
    Failed,
    Rows,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadPlan {
    pub sql: String,
    pub connection_id: Option<String>,
    pub connection_name: String,
    pub database: Option<String>,
    pub engine: String,
    pub needs_target: bool,
    pub execute: bool,
    pub notice_key: Option<&'static str>,
}

/// 预览只借用记录。直到用户载入编辑器才需要拥有完整的 SQL。
pub(crate) struct HistorySource<'a> {
    pub id: &'a str,
    pub sql: &'a str,
    pub connection_id: &'a str,
    pub connection_name: &'a str,
    pub database: &'a str,
    pub engine: &'a str,
}

impl<'a> From<&'a HistoryEntry> for HistorySource<'a> {
    fn from(entry: &'a HistoryEntry) -> Self {
        Self {
            id: &entry.id,
            sql: &entry.sql,
            connection_id: &entry.connection_id,
            connection_name: &entry.connection_name,
            database: &entry.database_name,
            engine: &entry.engine,
        }
    }
}

impl<'a> From<&'a SavedQuery> for HistorySource<'a> {
    fn from(item: &'a SavedQuery) -> Self {
        Self {
            id: &item.id,
            sql: &item.sql,
            connection_id: &item.connection_id,
            connection_name: &item.connection_name,
            database: &item.database_name,
            engine: &item.engine,
        }
    }
}

impl HistorySource<'_> {
    fn plan(&self, known_ids: &std::collections::BTreeSet<String>) -> LoadPlan {
        let exists = known_ids.contains(self.connection_id);
        LoadPlan {
            sql: self.sql.to_owned(),
            connection_id: exists.then(|| self.connection_id.to_owned()),
            connection_name: self.connection_name.to_owned(),
            database: exists.then(|| self.database.to_owned()),
            engine: self.engine.to_owned(),
            needs_target: !exists,
            execute: false,
            notice_key: (!exists).then_some("history.plan.deletedNotice"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct HistoryPage {
    pub section: HistorySection,
    pub runs: Vec<HistoryEntry>,
    pub saved: Vec<SavedQuery>,
    pub filter_text: String,
    pub filter_connection: String,
    pub filter_status: String,
    pub selected_run: Option<String>,
    pub selected_saved: Option<String>,
    /// R13：两个分区各自的 Shift / ⌘ 多选（`selected_run` / `selected_saved` 仍是当前行）。
    pub run_marks: RowMarks,
    pub saved_marks: RowMarks,
    pub save_name: String,
    pub preview_open: bool,
    pub rename_open: bool,
    /// 重命名开始时钉住的条目；之后点选别的行不能改变目标。
    pub rename_target: Option<String>,
    pub rename_text: String,
    pub message_key: Option<&'static str>,
    pub failure_key: Option<&'static str>,
    pub failure_detail: String,
    pub confirm_clear: bool,
    pub confirm_delete: bool,
    /// 打开删除确认时钉住的条目：确认的是用户当时看到的那一条，
    /// 之后列表选中变了也不会改删别的查询。
    pub delete_target: Option<String>,
    /// 正在读取本机历史库；读到结果或失败前列表不算“无数据”。
    pub loading: bool,
    pub loads: u32,
    pub executions: u32,
}

impl Default for HistoryPage {
    fn default() -> Self {
        Self {
            section: HistorySection::Runs,
            runs: Vec::new(),
            saved: Vec::new(),
            filter_text: String::new(),
            filter_connection: String::new(),
            filter_status: String::new(),
            selected_run: None,
            selected_saved: None,
            run_marks: RowMarks::default(),
            saved_marks: RowMarks::default(),
            save_name: String::new(),
            preview_open: true,
            rename_open: false,
            rename_target: None,
            rename_text: String::new(),
            message_key: None,
            failure_key: None,
            failure_detail: String::new(),
            confirm_clear: false,
            confirm_delete: false,
            delete_target: None,
            loading: false,
            loads: 0,
            executions: 0,
        }
    }
}

/// 状态列、预览和筛选共用历史库的同一套映射。结果未知时不能假定写入失败。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunStatus {
    Succeeded,
    Failed,
    Running,
    Cancelled,
    Unknown,
}

impl RunStatus {
    pub(crate) const ALL: [Self; 5] = [Self::Succeeded, Self::Failed, Self::Running, Self::Cancelled, Self::Unknown];

    pub(crate) fn from_wire(status: &str) -> Self {
        match status {
            "ok" | "success" | "done" => Self::Succeeded,
            "error" | "failed" => Self::Failed,
            "running" => Self::Running,
            "cancelled" | "canceled" => Self::Cancelled,
            _ => Self::Unknown,
        }
    }

    pub(crate) fn filter(self) -> &'static str {
        match self {
            Self::Succeeded => "ok",
            Self::Failed => "failed",
            Self::Running => "running",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }

    pub(crate) fn style(self, p: &crate::ui::kit::Palette) -> (IconName, gpui_kit::Hsla, gpui_kit::Hsla) {
        match self {
            RunStatus::Succeeded => (IconName::CircleCheck, p.ok, p.ok_soft),
            RunStatus::Failed => (IconName::CircleX, p.danger, p.danger_soft),
            RunStatus::Running => (IconName::Clock, p.accent_text, p.accent_soft),
            RunStatus::Cancelled => (IconName::Ban, p.text_muted, p.badge),
            RunStatus::Unknown => (IconName::CircleAlert, p.warn, p.warn_soft),
        }
    }

    pub(crate) fn label_key(self) -> &'static str {
        match self {
            Self::Succeeded => "history.status.ok",
            Self::Failed => "history.status.failed",
            Self::Running => "query.status.running",
            Self::Cancelled => "query.status.cancelled",
            Self::Unknown => "history.status.unknown",
        }
    }
}

pub(crate) fn local_timestamp(raw: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(raw)
        .map(|value| value.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|_| raw.replace('T', " ").chars().take(16).collect())
}

pub fn status_matches(status: &str, filter: &str) -> bool {
    matches!(filter, "" | "all") || RunStatus::from_wire(status).filter() == filter
}

// SQL 可能跨行，连接、数据库和查询名可按任意顺序组合检索。
pub(crate) fn history_matches(terms: &[String], fields: &[&str]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let fields = fields.iter().map(|field| field.to_lowercase()).collect::<Vec<_>>();
    terms.iter().all(|term| fields.iter().any(|field| field.contains(term)))
}

impl HistoryPage {
    pub fn filtered_runs(&self) -> Vec<&HistoryEntry> {
        self.iter_filtered_runs().collect()
    }

    /// Renderers can stop at their row limit without collecting the entire history.
    pub fn iter_filtered_runs(&self) -> impl Iterator<Item = &HistoryEntry> {
        self.indexed_runs().map(|(_, entry)| entry)
    }

    fn indexed_runs(&self) -> impl Iterator<Item = (usize, &HistoryEntry)> {
        let needle = self.filter_text.split_whitespace().map(str::to_lowercase).collect::<Vec<_>>();
        self.runs
            .iter()
            .enumerate()
            .filter(move |(_, entry)| {
                if !self.filter_connection.is_empty() && entry.connection_id != self.filter_connection {
                    return false;
                }
                if !status_matches(&entry.status, &self.filter_status) {
                    return false;
                }
                history_matches(&needle, &[&entry.sql, &entry.connection_name, &entry.database_name])
            })
    }

    pub fn filtered_saved(&self) -> Vec<&SavedQuery> {
        self.iter_filtered_saved().collect()
    }

    pub fn iter_filtered_saved(&self) -> impl Iterator<Item = &SavedQuery> {
        self.indexed_saved().map(|(_, item)| item)
    }

    fn indexed_saved(&self) -> impl Iterator<Item = (usize, &SavedQuery)> {
        let needle = self.filter_text.split_whitespace().map(str::to_lowercase).collect::<Vec<_>>();
        self.saved
            .iter()
            .enumerate()
            .filter(move |(_, item)| {
                if !self.filter_connection.is_empty() && item.connection_id != self.filter_connection {
                    return false;
                }
                history_matches(&needle, &[&item.name, &item.sql, &item.connection_name, &item.database_name])
            })
    }

    /// 没有筛选时，视口索引就是原始索引，无需分配整张列表。
    pub(crate) fn visible_indices(&self) -> (usize, Option<Vec<usize>>) {
        if !self.has_filters() {
            let len = match self.section {
                HistorySection::Runs => self.runs.len(),
                HistorySection::Saved => self.saved.len(),
            };
            return (len, None);
        }
        let indices: Vec<_> = match self.section {
            HistorySection::Runs => self.indexed_runs().map(|(index, _)| index).collect(),
            HistorySection::Saved => self.indexed_saved().map(|(index, _)| index).collect(),
        };
        (indices.len(), Some(indices))
    }

    pub(crate) fn visible_marked(&self, id: &str) -> bool {
        self.current_marks().contains_visible(self.current_focus(), id)
    }

    pub(crate) fn row_visible(&self, section: HistorySection, id: &str) -> bool {
        self.section == section && match section {
            HistorySection::Runs => self.iter_filtered_runs().any(|row| row.id == id),
            HistorySection::Saved => self.iter_filtered_saved().any(|row| row.id == id),
        }
    }

    pub fn has_filters(&self) -> bool {
        !self.filter_text.trim().is_empty() || !self.filter_connection.is_empty() || !self.filter_status.is_empty()
    }

    /// 切换到没有这条连接的分区时，仍显示原分区中的连接名。
    pub(crate) fn filtered_connection_name(&self) -> Option<&str> {
        let id = self.filter_connection.as_str();
        if id.is_empty() {
            return None;
        }
        let from_runs = || self.runs.iter().find(|row| row.connection_id == id && !row.connection_name.is_empty()).map(|row| row.connection_name.as_str());
        let from_saved = || self.saved.iter().find(|row| row.connection_id == id && !row.connection_name.is_empty()).map(|row| row.connection_name.as_str());
        let name = match self.section {
            HistorySection::Runs => from_runs().or_else(from_saved),
            HistorySection::Saved => from_saved().or_else(from_runs),
        };
        Some(name.unwrap_or(id))
    }

    /// 按记录中的连接 ID 去重，使用最近的名称。已删除连接仍然可以筛选。
    pub(crate) fn connection_choices(&self) -> Vec<(&str, &str)> {
        fn distinct<'a>(rows: impl Iterator<Item = HistorySource<'a>>) -> Vec<(&'a str, &'a str)> {
            let mut seen = std::collections::HashSet::new();
            rows.filter(|source| !source.connection_id.is_empty() && seen.insert(source.connection_id))
                .map(|source| (source.connection_id, source.connection_name))
                .collect()
        }
        match self.section {
            HistorySection::Runs => distinct(self.runs.iter().map(HistorySource::from)),
            HistorySection::Saved => distinct(self.saved.iter().map(HistorySource::from)),
        }
    }

    pub fn runs_phase(&self) -> ListPhase {
        self.phase_for(HistorySection::Runs)
    }

    pub fn saved_phase(&self) -> ListPhase {
        self.phase_for(HistorySection::Saved)
    }

    /// 两个分区共用同一条判断顺序：读取中 → 失败 → 无数据 → 筛选无命中 → 有行。
    /// 读取中优先于空态，失败优先于无命中，避免把“还没读到”和“读失败”画成空列表。
    pub fn phase_for(&self, section: HistorySection) -> ListPhase {
        let (total, matched) = match section {
            HistorySection::Runs => (self.runs.len(), self.iter_filtered_runs().next().is_some()),
            HistorySection::Saved => (self.saved.len(), self.iter_filtered_saved().next().is_some()),
        };
        if self.failure_key.is_some() {
            ListPhase::Failed
        } else if total == 0 && self.loading {
            ListPhase::Loading
        } else if total == 0 {
            ListPhase::Empty
        } else if !matched {
            ListPhase::NoMatch
        } else {
            ListPhase::Rows
        }
    }

    /// 标记一次读取开始；失败与成功都会结束这次读取。
    pub fn begin_load(&mut self) {
        self.loading = true;
    }

    /// 当前分区筛选后可见的行 id，键盘导航和渲染共用同一份顺序。
    pub fn visible_ids(&self) -> Vec<String> {
        if self.section == HistorySection::Saved {
            self.iter_filtered_saved().map(|item| item.id.clone()).collect()
        } else {
            self.iter_filtered_runs().map(|entry| entry.id.clone()).collect()
        }
    }

    pub fn selected_index(&self) -> Option<usize> {
        let selected = if self.section == HistorySection::Saved { self.selected_saved.as_deref() } else { self.selected_run.as_deref() }?;
        match self.section {
            HistorySection::Runs => self.iter_filtered_runs().position(|entry| entry.id == selected),
            HistorySection::Saved => self.iter_filtered_saved().position(|item| item.id == selected),
        }
    }

    fn select(&mut self, id: Option<String>) {
        match self.section {
            HistorySection::Runs => self.selected_run = id,
            HistorySection::Saved => self.selected_saved = id,
        }
        // 键盘换行与鼠标点选一致：选中就把预览打开到这一条。
        self.preview_open = true;
    }

    fn focus_and_marks(&mut self) -> (Option<String>, &mut RowMarks) {
        match self.section {
            HistorySection::Runs => (self.selected_run.clone(), &mut self.run_marks),
            HistorySection::Saved => (self.selected_saved.clone(), &mut self.saved_marks),
        }
    }

    fn current_focus(&self) -> Option<&str> {
        if self.section == HistorySection::Saved { self.selected_saved.as_deref() } else { self.selected_run.as_deref() }
    }

    fn current_marks(&self) -> &RowMarks {
        if self.section == HistorySection::Saved { &self.saved_marks } else { &self.run_marks }
    }

    /// 点选当前分区的一行：普通单击、Shift 扩展或 ⌘ 切换。预览跟着当前行。
    pub fn pick(&mut self, id: &str, how: RowPick) {
        let visible = self.visible_ids();
        if !visible.iter().any(|row| row == id) {
            return;
        }
        let (focus, marks) = self.focus_and_marks();
        let next = marks.pick(&visible, focus.as_deref(), id, how);
        self.select(next);
    }

    /// 行内命令只操作当前这一项，不要让刚关闭的预览重新挤占列表。
    pub(crate) fn focus_for_action(&mut self, section: HistorySection, id: &str) -> bool {
        if !self.row_visible(section, id) {
            return false;
        }
        self.focus_and_marks().1.clear();
        match section {
            HistorySection::Runs => self.selected_run = Some(id.to_owned()),
            HistorySection::Saved => self.selected_saved = Some(id.to_owned()),
        }
        true
    }

    /// Shift+上下：从当前行扩展一行。
    pub fn extend_selection(&mut self, step: isize) {
        let visible = self.visible_ids();
        let (focus, marks) = self.focus_and_marks();
        let next = marks.extend_step(&visible, focus.as_deref(), step);
        self.select(next);
    }

    /// 当前分区选中的行 id（可见顺序）；没有多选时就是当前行。
    pub fn marked_ids(&self) -> Vec<String> {
        let visible = self.visible_ids();
        self.current_marks().selected(&visible, self.current_focus()).into_iter().map(|index| visible[index].clone()).collect()
    }

    /// 多选中的行数（至少两行才算多选）。
    pub fn multi_selected(&self) -> bool {
        self.marked_ids().len() > 1
    }

    /// 复制的列：SQL 放第一列，“复制值 / 列”取的就是 SQL。返回列标题的词条与选中行的单元格。
    pub fn copy_grid(&self) -> (Vec<&'static str>, Vec<Vec<String>>) {
        let ids = self.marked_ids();
        if self.section == HistorySection::Saved {
            let rows = ids
                .iter()
                .filter_map(|id| self.saved.iter().find(|item| &item.id == id))
                .map(|item| vec![item.sql.clone(), item.name.clone(), item.connection_name.clone(), item.database_name.clone(), item.updated_at.clone()])
                .collect();
            (vec!["history.copy.sql", "history.copy.name", "history.copy.connection", "history.copy.database", "history.copy.time"], rows)
        } else {
            let rows = ids
                .iter()
                .filter_map(|id| self.runs.iter().find(|entry| &entry.id == id))
                .map(|entry| {
                    vec![
                        entry.sql.clone(),
                        entry.connection_name.clone(),
                        entry.database_name.clone(),
                        entry.status.clone(),
                        entry.started_at.clone(),
                        entry.elapsed_ms.map(|ms| ms.to_string()).unwrap_or_default(),
                    ]
                })
                .collect();
            (vec!["history.copy.sql", "history.copy.connection", "history.copy.database", "history.copy.status", "history.copy.time", "history.copy.elapsed"], rows)
        }
    }

    /// 复制选中行：`kind` 为 None 时是 ⌘C（一行复制 SQL，多行复制含表头的 TSV）。
    /// `title` 把列标题词条转成显示文字。
    pub fn copy_text(&self, title: impl Fn(&str) -> String, kind: Option<CopyKind>) -> Option<String> {
        let (keys, cells) = self.copy_grid();
        let columns: Vec<ReadColumn> = keys.iter().map(|key| ReadColumn::new(title(key))).collect();
        let focus = self.current_focus().and_then(|focus| self.marked_ids().iter().position(|id| id == focus)).unwrap_or(0);
        let single = cells.len() == 1;
        let rows = ReadRows::Static(cells.into_iter().map(|row| row.into_iter().map(Into::into).collect()).collect());
        match kind {
            Some(kind) => row_list_copy_text(&columns, &rows, focus, 0, kind),
            None if single => row_list_copy_text(&columns, &rows, 0, 0, CopyKind::Value),
            None => row_list_clipboard_text(&columns, &rows),
        }
    }

    /// 方向键在筛选后的可见行里移动一格；没有选中时从首行开始。返回是否换了行。
    /// 普通移动结束多选。
    pub fn move_selection(&mut self, step: isize) -> bool {
        self.focus_and_marks().1.clear();
        let ids = self.visible_ids();
        if ids.is_empty() {
            self.select(None);
            return false;
        }
        let next = match self.selected_index() {
            Some(index) => (index as isize + step).clamp(0, ids.len() as isize - 1) as usize,
            None if step < 0 => ids.len() - 1,
            None => 0,
        };
        let changed = self.selected_index() != Some(next);
        self.select(Some(ids[next].clone()));
        changed
    }

    /// Home / End 跳到筛选后的第一行或最后一行。
    pub fn select_edge(&mut self, first: bool) -> bool {
        self.focus_and_marks().1.clear();
        let ids = self.visible_ids();
        let Some(id) = (if first { ids.first() } else { ids.last() }).cloned() else {
            self.select(None);
            return false;
        };
        let changed = self.selected_index() != Some(if first { 0 } else { ids.len() - 1 });
        self.select(Some(id));
        changed
    }

    /// 回车载入当前行：只恢复草稿，不执行 SQL。没有选中行时返回 None。
    pub fn enter_command(&self) -> Option<&'static str> {
        let selected = if self.section == HistorySection::Saved {
            self.selected_saved.is_some()
        } else {
            self.selected_run.is_some()
        };
        selected.then_some("history-load")
    }

    /// 确认层（清空历史 / 删除保存查询）是否开着。
    /// 这一层不接管键盘焦点，开着时历史页的列表键位必须让路。
    pub fn confirm_open(&self) -> bool {
        self.confirm_clear || self.confirm_delete
    }

    /// 保存查询的删除目标：确认层打开时钉住当时那一条，否则就是当前选中。
    /// 异步作业只认这个 id，确认动作不会因为中途换了选中而删到别的查询。
    pub fn delete_target(&self) -> Option<String> {
        self.delete_target.clone().or_else(|| self.selected_saved.clone())
    }

    /// Delete 删除当前行：运行记录直接进入确认，保存的查询走它自己的确认层。
    pub fn delete_command(&self) -> Option<&'static str> {
        match self.section {
            HistorySection::Runs => self.selected_run.as_ref().map(|_| "history-delete"),
            HistorySection::Saved => self.selected_saved.as_ref().map(|_| "saved-delete"),
        }
    }

    /// 失败、未知或取消的记录把原因放在 summary 里。
    pub fn preview_error(&self) -> Option<&str> {
        if self.section != HistorySection::Runs {
            return None;
        }
        let entry = self.selected_run_entry()?;
        if matches!(RunStatus::from_wire(&entry.status), RunStatus::Failed | RunStatus::Unknown | RunStatus::Cancelled) {
            Some(entry.summary.as_str())
        } else {
            None
        }
    }

    pub fn selected_run_entry(&self) -> Option<&HistoryEntry> {
        let id = self.selected_run.as_deref()?;
        self.runs.iter().find(|entry| entry.id == id)
    }

    pub fn selected_saved_item(&self) -> Option<&SavedQuery> {
        let id = self.selected_saved.as_deref()?;
        self.saved.iter().find(|item| item.id == id)
    }

    pub fn plan_run(&self, known_ids: &std::collections::BTreeSet<String>) -> Option<LoadPlan> {
        self.selected_run_entry().map(|entry| plan_from_run(entry, known_ids))
    }

    pub fn plan_saved(&self, known_ids: &std::collections::BTreeSet<String>) -> Option<LoadPlan> {
        self.selected_saved_item().map(|item| plan_from_saved(item, known_ids))
    }

    pub(crate) fn selected_source(&self) -> Option<HistorySource<'_>> {
        match self.section {
            HistorySection::Runs => self.selected_run_entry().map(HistorySource::from),
            HistorySection::Saved => self.selected_saved_item().map(HistorySource::from),
        }
    }

    pub fn preview_plan(&self, known_ids: &std::collections::BTreeSet<String>) -> Option<LoadPlan> {
        self.selected_source().map(|source| source.plan(known_ids))
    }

    pub fn filter_selected_connection(&mut self) {
        let selected = if self.section == HistorySection::Saved {
            self.selected_saved_item().map(|item| item.connection_id.clone())
        } else {
            self.selected_run_entry().map(|entry| entry.connection_id.clone())
        };
        if let Some(id) = selected {
            self.set_connection_filter(id);
        }
    }

    pub(crate) fn set_connection_filter(&mut self, value: String) {
        self.filter_connection = value;
        self.filters_changed();
    }

    pub(crate) fn set_filter_text(&mut self, value: String) {
        self.filter_text = value;
        self.filters_changed();
    }

    pub fn set_status_filter(&mut self, value: &str) {
        self.filter_status = if RunStatus::ALL.iter().any(|status| status.filter() == value) { value.to_owned() } else { String::new() };
        self.filters_changed();
    }

    pub fn reset_filters(&mut self) {
        self.filter_text.clear();
        self.filter_connection.clear();
        self.filter_status.clear();
        self.filters_changed();
    }

    /// 换条件后不复活上一次的多选；已打开的删除确认和重命名仍各自持有原目标。
    fn filters_changed(&mut self) {
        self.run_marks.clear();
        self.saved_marks.clear();
        self.reconcile_selection();
    }

    pub(crate) fn reconcile_selection(&mut self) {
        fn visible_focus<'a>(mut ids: impl Iterator<Item = &'a str>, focus: Option<&str>) -> Option<String> {
            let first = ids.next()?;
            Some(focus.filter(|id| *id == first || ids.any(|row| row == *id)).unwrap_or(first).to_owned())
        }
        self.selected_run = visible_focus(self.iter_filtered_runs().map(|row| row.id.as_str()), self.selected_run.as_deref());
        self.selected_saved = visible_focus(self.iter_filtered_saved().map(|row| row.id.as_str()), self.selected_saved.as_deref());
    }

    pub fn begin_rename(&mut self) -> bool {
        let Some((id, name)) = self
            .selected_saved_item()
            .map(|item| (item.id.clone(), item.name.clone()))
        else {
            return false;
        };
        self.rename_text = name;
        self.rename_target = Some(id);
        self.rename_open = true;
        true
    }

    pub fn cancel_rename(&mut self) {
        self.rename_open = false;
        self.rename_target = None;
        self.rename_text.clear();
    }

    /// 空名直接返回 None，调用方给出提示并保留原名称。
    pub fn rename_request(&self) -> Option<RenameRequest> {
        if !self.rename_open {
            return None;
        }
        let id = self.rename_target.clone()?;
        let name = self.rename_text.trim();
        if name.is_empty() {
            return None;
        }
        Some(RenameRequest { id, name: name.to_owned() })
    }

    pub fn mark_failure(&mut self, detail: String) {
        self.loading = false;
        self.failure_key = Some("history.page.failed");
        self.failure_detail = detail;
    }

    pub fn clear_failure(&mut self) {
        self.failure_key = None;
        self.failure_detail.clear();
    }

    pub fn apply_list(&mut self, runs: Vec<HistoryEntry>, saved: Vec<SavedQuery>) {
        self.loading = false;
        self.runs = runs;
        self.saved = saved;
        self.reconcile_selection();
        if self.rename_target.as_ref().is_some_and(|id| !self.saved.iter().any(|item| &item.id == id)) {
            self.cancel_rename();
        }
        self.clear_failure();
    }
}

pub fn plan_from_run(entry: &HistoryEntry, known_ids: &std::collections::BTreeSet<String>) -> LoadPlan {
    HistorySource::from(entry).plan(known_ids)
}

pub fn plan_from_saved(item: &SavedQuery, known_ids: &std::collections::BTreeSet<String>) -> LoadPlan {
    HistorySource::from(item).plan(known_ids)
}

pub async fn load_runs(services: &AppServices) -> Result<Vec<HistoryEntry>, String> {
    services.query.history().await?.list().await
}

pub async fn load_saved(services: &AppServices) -> Result<Vec<SavedQuery>, String> {
    services.query.history().await?.list_saved().await
}

pub async fn save_named(services: &AppServices, request: &SaveRequest) -> Result<bool, String> {
    let written = services.query.history().await?.save_named(request).await?;
    Ok(written.created)
}

pub async fn rename_saved(services: &AppServices, request: &RenameRequest) -> Result<(), String> {
    services.query.history().await?.rename_saved(request).await.map(|_| ())
}

pub async fn delete_saved(services: &AppServices, id: &str) -> Result<(), String> {
    services.query.history().await?.delete_saved(id).await
}

pub async fn delete_run(services: &AppServices, id: &str) -> Result<(), String> {
    services.query.history().await?.delete(id).await
}

pub async fn clear_runs(services: &AppServices) -> Result<(), String> {
    services.query.history().await?.clear().await
}
