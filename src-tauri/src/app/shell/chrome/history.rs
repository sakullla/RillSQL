//! 执行记录、保存的查询与 SQL 预览。

use super::*;
use crate::app::views::history::{local_timestamp, ListPhase, RunStatus};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};

/// 历史列表宽于它时一行排完；更窄时来源与时间换到第二行。
const HISTORY_SINGLE_MIN_W: f32 = 640.;
const HISTORY_SINGLE_WITH_PREVIEW_MIN_W: f32 = 800.;
const HISTORY_TARGET_W: f32 = 150.;
const HISTORY_ELAPSED_W: f32 = 52.;
const HISTORY_STATUS_W_ZH: f32 = 68.;
const HISTORY_STATUS_W_EN: f32 = 86.;
const HISTORY_SEARCH_W: f32 = 230.;
const HISTORY_MENU_W: f32 = 176.;
const HISTORY_MENU_MAX_W: f32 = 320.;
const HISTORY_SHORT_HEIGHT: i32 = 640;
const HISTORY_PREVIEW_MIN_H: f32 = 138.;

fn history_filter_button(
    id: &'static str,
    icon: IconName,
    label: SharedString,
    fg: gpui_kit::Hsla,
) -> gpui_kit::component::button::Button {
    kit::menu_button(id)
        .accessibility_label(label.clone())
        .tooltip(label.clone())
        .child(
            div().flex().items_center().gap(px(Space::XS)).text_color(fg)
                .child(kit::icon(icon, kit::IconSize::CONTROL, fg))
                .child(div().max_w(px(HISTORY_TARGET_W)).truncate().child(label))
                .child(kit::icon(IconName::ChevronDown, kit::IconSize::INLINE, fg)),
        )
}

/// 历史页的一行：执行记录与保存的查询共用一种画法。
struct HistoryRow {
    id: String,
    section: HistorySection,
    /// 保存的查询有名称；执行记录直接显示语句。
    name: Option<String>,
    preview: SharedString,
    engine: String,
    target: String,
    when: String,
    elapsed: String,
    status: Option<RunStatus>,
    selected: bool,
    marked: bool,
}

impl Workbench {
    pub(super) fn history_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = Palette::of(cx);
        let m = self.metrics();
        let section = self.model.history.section;
        let width = self.model.layout().content_width as f32;
        let (count, filtered) = self.model.history.visible_indices();
        let (header, toolbar) = stack_frame(|| self.history_header(width, count, &p, window, cx));
        // 窄窗口把预览放到列表上方；并排会挤压列表，长错误/元数据会互相覆盖。
        let narrow = history_stacks_preview(width);
        let preview = if self.model.history.preview_open {
            self.history_preview(window, &p, narrow, cx)
        } else {
            None
        };
        let list_w = width - if preview.is_some() && !narrow { self.model.history_preview_px() } else { Space::ZERO };
        // 预览打开后给 SQL 多留一些宽度，避免中等窗口的每行只剩 SELECT 和首个字段。
        let single = list_w >= if preview.is_some() { HISTORY_SINGLE_WITH_PREVIEW_MIN_W } else { HISTORY_SINGLE_MIN_W };
        let mut list = div()
            .id("history-list")
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .pt(px(Space::SM))
            .px(px(m.page_pad_for(width) - Space::MD))
            .pb(px(m.page_pad_y));
        // 读取失败与空态不是一回事：失败给原因和“重新读取”，旧行仍留在下面可读。
        if let Some(key) = self.model.history.failure_key {
            let detail = self.model.history.failure_detail.clone();
            let detail = if detail.trim().is_empty() { self.t("history.page.retryLoad") } else { SharedString::from(detail) };
            list = list.child(
                div().id("history-failure").test_support().child(kit::error_state_with_action(
                    self.t(key),
                    detail,
                    kit::secondary_button("history-retry", Some(IconName::RefreshCw), self.t("history.page.retryLoad"), act("history-refresh", cx)),
                    &p,
                )),
            );
        }
        if count == 0 {
            // 读取中先给骨架，读到才判断“无数据”还是“无命中”。
            let phase = self.model.history.phase_for(section);
            list = list.child(
                div().id("history-empty-scroll").flex_1().min_h_0().scroll_area_y().flex().flex_col().items_center()
                    .pt(px(if phase == ListPhase::Loading { Space::SM } else { Space::XXL * 2. }))
                    .child(div().w_full().max_w(px(420.)).child(self.history_empty(section, phase, &p, &m, cx))),
            );
        } else if self.model.history.loading {
            // 刷新时旧行继续显示，只在列表顶部说明还在读，不整块换成骨架。
            let key = if section == HistorySection::Runs { "history.page.loading" } else { "history.page.loadingSaved" };
            list = list.child(div().id("history-loading").test_support().px(px(Space::MD)).child(crate::ui::loading::inline_loading(
                self.spinners.element("history-loading", Size::Small, Some(p.accent), cx),
                self.t(key),
                &m,
                &p,
            )));
        }
        if std::mem::take(&mut self.model.history_reveal) {
            if let Some(selected) = self.model.history.selected_index() {
                self.history_scroll.scroll_to_item(selected, gpui_kit::ScrollStrategy::Nearest);
            }
        }
        if count != 0 {
            let owner = cx.entity().downgrade();
            let palette = p;
            let items = gpui_kit::uniform_list("history-visible-rows", count, move |range, _, cx| {
                owner.update(cx, |this, cx| {
                    range.filter_map(|i| {
                        let index = match &filtered {
                            Some(rows) => *rows.get(i)?,
                            None => i,
                        };
                        let row = this.history_row_at(section, index)?;
                        Some(this.history_row(row, single, list_w, &palette, &m, cx))
                    }).collect::<Vec<_>>()
                }).unwrap_or_default()
            })
            .track_scroll(&self.history_scroll)
            .size_full();
            list = list.child(
                div().relative().flex_1().min_h_0()
                    .child(items)
                    .child(kit::scrollbar_overlay("history-scrollbar", &self.history_scroll, kit::ScrollbarAxis::Vertical)),
            );
        }
        let rename_bar = stack_frame(|| self.history_rename_bar(section, width, &p, window, cx));
        let body = if narrow {
            // 矮窗把元数据和操作合并为一行，给警告及 SQL 至少各留一行。
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex_col()
                .children(preview.map(|preview| div().flex_1().max_h(px(300.)).min_h(px(HISTORY_PREVIEW_MIN_H))
                    .flex().flex_col().overflow_hidden().child(preview)))
                .child(list)
        } else {
            div().flex().flex_1().min_w_0().min_h_0().child(list).children(preview)
        };
        div()
            .id("history-page")
            .role(gpui_kit::Role::Group)
            .aria_label(self.t("history.page.titleRuns"))
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(div().flex_none().border_b_1().border_color(p.line).child(toolbar))
            .child(rename_bar)
            .child(body)
            .into_any_element()
    }

    /// 历史页的页头与工具栏：分类、搜索与筛选在左，清空与刷新（或保存当前查询）在右。
    #[inline(never)]
    fn history_header(&mut self, width: f32, count: usize, p: &Palette, window: &mut Window, cx: &mut Context<Self>) -> (AnyElement, AnyElement) {
        let control_h = self.metrics().control_h;
        let section = self.model.history.section;
        let runs = section == HistorySection::Runs;
        let search_key = if runs { "history.filter.search" } else { "history.filter.searchSaved" };
        let search = self.input_for(DraftField::HistorySearch, &self.model.text(search_key), false, window, cx);
        let save_name = self.input_for(DraftField::SaveName, &self.model.text("ui.history.saveAs"), false, window, cx);
        let tabs = kit::segmented_sized(
            vec![
                ("history-runs".into(), self.t("history.page.runs"), runs, kit::click(act("history", cx))),
                ("history-saved".into(), self.t("history.page.saved"), !runs, kit::click(act("saved-queries", cx))),
            ],
            p,
            control_h,
        );
        let total = if runs { self.model.history.runs.len() } else { self.model.history.saved.len() };
        let mut header = kit::PageHeader::new("history-header", self.t("history.page.titleRuns")).width(width);
        if total > 0 {
            let summary = if count == total { total.to_string() } else { format!("{count} / {total}") };
            header = header.badge(kit::pill(summary, p.accent_text, p.accent_soft));
        }
        if !self.model.tabs.is_empty() {
            header = header.leading(kit::icon_button("history-back", IconName::ArrowLeft, self.t("ui.page.backWorkspace"), act("back-workspace", cx)).small());
        }
        if runs {
            header = header
                .action(kit::tool_button("history-clear", Some(IconName::Trash), self.t("ui.history.clear"), act("history-clear", cx)).disabled(total == 0))
                .action(kit::icon_button("history-refresh", IconName::RefreshCw, self.t("redis.tab.refresh"), act("history-refresh", cx)).small());
        } else if self.model.active_tab().is_some_and(|tab| tab.kind.is_query()) {
            header = header
                .action(
                    div()
                        .w(px(220.))
                        .on_key_down(cx.listener(|this, event: &gpui_kit::KeyDownEvent, _, cx| {
                            if event.keystroke.key == "enter" {
                                cx.stop_propagation();
                                this.perform("history-save-named", cx);
                            }
                        }))
                        .child(save_name),
                )
                .action(kit::secondary_button("history-save-named", Some(IconName::Save), self.t("history.savedPanel.save"), act("history-save-named", cx)));
        }

        let mut toolbar = kit::PageToolbar::new("history-toolbar", self.t("history.page.tabsLabel"))
            .width(width)
            .start(tabs)
            .start(div().w(px(HISTORY_SEARCH_W)).max_w_full().child(search.prefix(kit::input_prefix(IconName::Search, 13., p.text_faint)).cleanable(true)));
        if runs {
            toolbar = toolbar.start(self.history_status_filter(p, cx));
        }
        toolbar = toolbar.start(self.history_connection_filter(p, cx));
        if self.model.history.has_filters() {
            toolbar = toolbar.start(kit::tool_button("history-filter-reset", Some(IconName::X), self.t("history.filter.reset"), act("history-filter-reset", cx)));
        }
        let selected_any = if runs { self.model.history.selected_run.is_some() } else { self.model.history.selected_saved.is_some() };
        if selected_any && !self.model.history.preview_open {
            toolbar = toolbar.end(kit::tool_button("history-preview-open", Some(IconName::Eye), self.t("history.page.sqlPreview"), act("history-detail", cx)));
        }
        (header.into_any_element(), toolbar.into_any_element())
    }

    fn history_status_filter(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let active = RunStatus::ALL.into_iter().find(|status| status.filter() == self.model.history.filter_status);
        let label = self.t(active.map(RunStatus::label_key).unwrap_or("history.filter.status"));
        let (icon, fg) = active.map(|status| {
            let (icon, fg, _) = status.style(p);
            (icon, fg)
        }).unwrap_or((IconName::Funnel, p.text_muted));
        let owner = cx.entity().downgrade();
        history_filter_button("history-filter-status", icon, label, fg)
            .dropdown_menu(move |mut menu, _, cx| {
                let Some(owner) = owner.upgrade() else { return menu };
                menu = menu.min_w(px(HISTORY_MENU_W));
                for option in std::iter::once(None).chain(RunStatus::ALL.into_iter().map(Some)) {
                    let key = option.map(RunStatus::label_key).unwrap_or("history.filter.status");
                    let command = format!("history-status-{}", option.map(RunStatus::filter).unwrap_or("all"));
                    let label = owner.read(cx).t(key);
                    let view = owner.downgrade();
                    menu = menu.item(PopupMenuItem::new(label).checked(active == option).on_click(move |_, _, cx| {
                        let _ = view.update(cx, |view, cx| view.perform(&command, cx));
                    }));
                }
                menu
            })
            .into_any_element()
    }

    /// 菜单只在打开时构造。筛选取自历史快照，已断开或删除的连接也可查。
    fn history_connection_filter(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let history = &self.model.history;
        let filter = &history.filter_connection;
        let all = self.t("history.filter.connection");
        let label = history.filtered_connection_name().map(|name| SharedString::from(name.to_owned())).unwrap_or_else(|| all.clone());
        let owner = cx.entity().downgrade();
        let tone = if filter.is_empty() { p.text_muted } else { p.accent_text };
        history_filter_button("history-filter-connection", IconName::Database, label, tone)
            .dropdown_menu(move |mut menu, _, cx| {
                let Some(owner) = owner.upgrade() else { return menu };
                let history = &owner.read(cx).model.history;
                let choices = history.connection_choices();
                menu = menu.min_w(px(HISTORY_MENU_W)).max_w(px(HISTORY_MENU_MAX_W)).scrollable(true);
                let mut labels = std::collections::HashMap::new();
                for (_, name) in &choices {
                    *labels.entry(*name).or_insert(0) += 1;
                }
                for (id, name) in std::iter::once(("", all.as_ref())).chain(choices) {
                    let label = if name.is_empty() {
                        id.to_owned()
                    } else if !id.is_empty() && labels[name] > 1 {
                        format!("{name} · {id}")
                    } else {
                        name.to_owned()
                    };
                    let command = format!("history-connection:{id}");
                    let view = owner.downgrade();
                    menu = menu.item(PopupMenuItem::new(label).checked(history.filter_connection == id).on_click(move |_, _, cx| {
                        let _ = view.update(cx, |view, cx| view.perform(&command, cx));
                    }));
                }
                menu
            })
            .into_any_element()
    }

    #[inline(never)]
    fn history_rename_bar(&mut self, section: HistorySection, width: f32, p: &Palette, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let _ = p;
        if section != HistorySection::Saved || !self.model.history.rename_open {
            self.history_rename_focused = false;
            return div().into_any_element();
        }
        let input = self.input_for(DraftField::RenameName, &self.model.text("history.page.rename"), false, window, cx);
        if !self.history_rename_focused {
            self.history_rename_focused = true;
            self.fields.focus(DraftField::RenameName, window, cx);
        }
        div()
            .id("history-rename-bar")
            .test_support()
            .px(px(self.metrics().page_pad_for(width)))
            .py(px(Space::XS))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(Space::MD))
            .on_key_down(cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| match event.keystroke.key.as_str() {
                "enter" => {
                    cx.stop_propagation();
                    this.perform("history-rename-confirm", cx);
                }
                "escape" => {
                    cx.stop_propagation();
                    this.perform("history-rename-cancel", cx);
                    this.restore_focus(window, cx);
                }
                _ => {}
            }))
            .child(div().w(px(260.)).child(input))
            .child(kit::primary_button("history-rename-confirm", Some(IconName::Check), self.t("history.page.renameSave"), act("history-rename-confirm", cx)))
            .child(kit::tool_button("history-rename-cancel", None, self.t("common.cancel"), act("history-rename-cancel", cx)))
            .into_any_element()
    }

    fn history_row_at(&self, section: HistorySection, index: usize) -> Option<HistoryRow> {
        let history = &self.model.history;
        if section != history.section {
            return None;
        }
        let place = |connection: &str, database: &str| if database.is_empty() { connection.to_owned() } else { format!("{connection} / {database}") };
        if section == HistorySection::Runs {
            let entry = history.runs.get(index)?;
            let current = history.selected_run.as_deref();
            Some(HistoryRow {
                selected: current == Some(entry.id.as_str()),
                marked: history.visible_marked(&entry.id),
                id: entry.id.clone(),
                section,
                name: None,
                preview: one_line(&entry.sql).into(),
                engine: entry.engine.clone(),
                target: place(&entry.connection_name, &entry.database_name),
                when: local_timestamp(&entry.started_at),
                elapsed: entry.elapsed_ms.map(|ms| if ms >= 1000 { format!("{:.1} s", ms as f64 / 1000.) } else { format!("{ms} ms") }).unwrap_or_default(),
                status: Some(RunStatus::from_wire(&entry.status)),
            })
        } else {
            let item = history.saved.get(index)?;
            let current = history.selected_saved.as_deref();
            Some(HistoryRow {
                selected: current == Some(item.id.as_str()),
                marked: history.visible_marked(&item.id),
                id: item.id.clone(),
                section,
                name: Some(item.name.clone()),
                preview: one_line(&item.sql).into(),
                engine: item.engine.clone(),
                target: place(&item.connection_name, &item.database_name),
                when: local_timestamp(&item.updated_at),
                elapsed: String::new(),
                status: None,
            })
        }
    }

    #[inline(never)]
    fn history_empty(&self, section: HistorySection, phase: ListPhase, p: &Palette, m: &kit::Metrics, cx: &mut Context<Self>) -> AnyElement {
        let runs = section == HistorySection::Runs;
        match phase {
            ListPhase::Loading => kit::skeleton_state(5, m, p).into_any_element(),
            ListPhase::Empty => {
                let (id, icon, heading, detail) = if runs {
                    ("history-empty-query", IconName::Clock, "ui.history.empty", "history.empty.runs")
                } else {
                    ("history-empty-saved-query", IconName::Bookmark, "ui.history.emptySaved", "history.empty.saved")
                };
                let new_query = kit::primary_button(id, Some(IconName::SquareTerminal), self.t("shell.command.newQuery"), act("new-query", cx));
                kit::empty_state_with_action(icon, self.t(heading), self.t(detail), new_query, p).into_any_element()
            }
            ListPhase::NoMatch => {
                let (id, heading) = if runs { ("history-empty-reset", "history.page.noMatch") } else { ("history-empty-saved-reset", "history.page.noMatchSaved") };
                let reset = kit::secondary_button(id, Some(IconName::X), self.t("history.filter.reset"), act("history-filter-reset", cx));
                kit::no_match_state_with_action(IconName::Search, self.t(heading), self.t("history.filter.noMatchHint"), reset, p).into_any_element()
            }
            ListPhase::Failed | ListPhase::Rows => div().into_any_element(),
        }
    }

    /// 历史或保存查询的一行。放得下时一行排完，放不下时来源与时间换到第二行。
    /// 操作只在当前行或悬停时出现；双击或回车载入编辑器，不执行。
    #[inline(never)]
    fn history_row(&self, row: HistoryRow, single: bool, list_w: f32, p: &Palette, m: &kit::Metrics, cx: &mut Context<Self>) -> AnyElement {
        let runs = row.section == HistorySection::Runs;
        let prefix = if runs { "run" } else { "saved" };
        let id = row.id.clone();
        let mono = cx.theme().mono_font_family.clone();
        let action = |verb: &str, icon: IconName, key: &str, command: &'static str, cx: &mut Context<Self>| {
            let (section, id) = (row.section, row.id.clone());
            kit::icon_button(SharedString::from(format!("{prefix}-{verb}-{}", row.id)), icon, self.t(key), cx.listener(move |this, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                if this.model.history.focus_for_action(section, &id) {
                    this.perform(command, cx);
                }
            }))
            .xsmall()
        };
        let group = SharedString::from(format!("{prefix}-row-{id}"));
        let mut actions = kit::row_actions(group.clone(), row.selected)
            .child(action("load", IconName::SquarePen, "ui.history.load", "history-load", cx))
            .child(action("copy", IconName::Copy, "common.copy", "history-copy", cx));
        if !runs {
            actions = actions.child(action("rename", IconName::Pencil, "history.page.rename", "history-rename", cx));
        }
        let actions = actions.child(action("del", IconName::Trash, "ui.history.delete", if runs { "history-delete" } else { "saved-delete" }, cx));

        let compact = list_w < 490.;
        let status_w = if self.model.locale() == i18n::Locale::ZhCn { HISTORY_STATUS_W_ZH } else { HISTORY_STATUS_W_EN };
        let sql = div()
            .id(SharedString::from(format!("{prefix}-sql-{id}")))
            .min_w_0()
            .flex_1()
            .truncate()
            .font_family(mono)
            .text_size(px(TypeScale::SM))
            .text_color(if row.name.is_some() { p.text_muted } else { p.text })
            .tooltip_text(row.preview.clone())
            .child(row.preview.clone());
        let name = row.name.clone().map(|name| {
            div()
                .id(SharedString::from(format!("saved-name-{id}")))
                .min_w_0()
                .truncate()
                .when(!compact, |this| this.max_w(gpui_kit::relative(if single { 0.28 } else { 0.45 })))
                .tooltip_text(SharedString::from(name.clone()))
                .font_weight(FontWeight::SEMIBOLD)
                .child(SharedString::from(name))
        });
        let timestamp = if compact { row.when.split_whitespace().last().unwrap_or_default().to_owned() } else { row.when.clone() };
        let meta = div()
            .min_w_0()
            .when(single, |this| this.flex_none())
            .when(!single, |this| this.w_full())
            .flex()
            .items_center()
            .gap(px(if compact { Space::SM } else { Space::LG }))
            .text_size(px(TypeScale::XS))
            .text_color(p.text_muted)
            .child(
                div()
                    .when(single, |this| this.w(px(HISTORY_TARGET_W)))
                    .when(!single, |this| this.flex_1())
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(Space::XS))
                    .child(kit::engine_badge(&row.engine, kit::IconSize::CONTROL))
                    .child(
                        div()
                            .id(SharedString::from(format!("{prefix}-target-{id}")))
                            .min_w_0()
                            .truncate()
                            .tooltip_text(SharedString::from(row.target.clone()))
                            .child(SharedString::from(row.target.clone())),
                    ),
            )
            .child(
                div().id(SharedString::from(format!("{prefix}-time-{id}"))).flex_none()
                    .tooltip_text(SharedString::from(format!("{} · {}", self.t("history.preview.loadedAt"), row.when)))
                    .font_features(kit::tabular_figures())
                    .child(SharedString::from(timestamp)),
            )
            .when(runs && list_w >= 370., |this| {
                this.child(
                    div().flex_none().w(px(HISTORY_ELAPSED_W)).flex().justify_end()
                        .font_features(kit::tabular_figures()).child(SharedString::from(row.elapsed.clone())),
                )
            });
        let status = row.status.map(|status| {
            let (icon, fg, _) = status.style(p);
            let label = self.t(status.label_key());
            div()
                .id(SharedString::from(format!("run-status-{id}")))
                .test_support()
                .flex_none()
                .aria_label(label.clone())
                .tooltip_text(label.clone())
                .flex()
                .items_center()
                .gap(px(Space::XS))
                .text_size(px(TypeScale::XS))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .child(kit::icon(icon, kit::IconSize::CONTROL, fg))
                .when(!compact, |this| this.w(px(status_w)).child(label))
        });
        let main = if single {
            div().min_w_0().flex_1().flex().items_center().gap(px(Space::LG)).children(name).child(sql).child(meta)
        } else {
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(Space::XXS))
                .child(div().min_w_0().w_full().flex().items_center().gap(px(Space::MD)).children(name).when(runs || !compact, |this| this.child(sql)))
                .child(meta)
        };
        let aria = match row.status {
            Some(status) => format!("{} · {} · {} · {}", self.t(status.label_key()), row.preview, row.target, row.when),
            None => format!("{} · {} · {}", row.name.as_deref().unwrap_or_default(), row.target, row.when),
        };
        let (menu, select, section) = (id.clone(), id.clone(), row.section);
        kit::row_states(div().id(SharedString::from(format!("{prefix}-{id}"))), p)
            .test_support()
            .group(group)
            .role(gpui_kit::Role::ListItem)
            .aria_label(SharedString::from(aria))
            .aria_selected(row.selected || row.marked)
            .flex_none()
            .w_full()
            .min_w_0()
            .h(px(if single { m.row_h + Space::XS } else { m.row_h * 2. - Space::XS }))
            .px(px(Space::MD))
            .flex()
            .items_center()
            .gap(px(Space::MD))
            .rounded(px(Radius::CONTROL))
            .when(row.selected || row.marked, |this| this.bg(p.selection))
            .when(row.selected, |this| this.border_l_2().border_color(p.accent).pl(px(Space::SM)))
            .when(!row.selected && !row.marked, |this| this.hover(|style| style.bg(p.hover)))
            .children(status)
            .child(main)
            .child(actions)
            .on_mouse_down(MouseButton::Right, cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                if !this.model.history.row_visible(section, &menu) {
                    return;
                }
                this.menu_at = event.position;
                match section {
                    HistorySection::Runs => this.model.history.selected_run = Some(menu.clone()),
                    HistorySection::Saved => this.model.history.selected_saved = Some(menu.clone()),
                }
                this.perform("menu-history", cx);
            }))
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                if this.model.history.section != section {
                    return;
                }
                // R13：Shift 扩展、⌘/Ctrl 切换多选；普通单击只选这一条。
                let mods = event.modifiers();
                let pick = match RowPick::from_modifiers(mods.shift, mods.secondary(cx)) {
                    RowPick::Replace => "history-pick",
                    RowPick::Extend => "history-pick-extend",
                    RowPick::Toggle => "history-pick-toggle",
                };
                this.perform(&format!("{pick}:{select}"), cx);
                if event.click_count() >= 2 && !mods.modified() && this.model.history.row_visible(section, &select) {
                    this.perform("history-load", cx);
                }
                cx.notify();
            }))
            .into_any_element()
    }

    #[inline(never)]
    fn history_preview(&mut self, window: &mut Window, p: &Palette, narrow: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        let source = self.model.history.selected_source()?;
        let section = self.model.history.section;
        let run = (section == HistorySection::Runs).then(|| self.model.history.selected_run_entry()).flatten();
        let status = run.map(|entry| RunStatus::from_wire(&entry.status));
        let error = self.model.history.preview_error().filter(|text| !text.trim().is_empty());
        let needs_target = !self.model.connections.rows.iter().any(|row| row.saved.id == source.connection_id);
        let target = if source.connection_name.is_empty() {
            self.model.text("ui.status.noTarget")
        } else if source.database.is_empty() {
            source.connection_name.to_owned()
        } else {
            format!("{} / {}", source.connection_name, source.database)
        };
        let mut notes = Vec::new();
        if status == Some(RunStatus::Unknown) {
            notes.push(self.model.text("history.status.verify"));
        }
        if needs_target && !source.connection_id.is_empty() {
            notes.push(self.model.text("history.preview.missing"));
        }
        if let Some(error) = error {
            notes.push(error.to_owned());
        }
        let preview_width = self.model.history_preview_px();
        let short = narrow && self.model.viewport_height < HISTORY_SHORT_HEIGHT;
        let compact = short || (!narrow && preview_width < 320.);
        let editor = match &self.history_editor {
            Some(cached) if cached.section == section && cached.id == source.id && cached.sql == source.sql => cached.editor.clone(),
            _ => {
                let editor = gpui_kit::AppContext::new(cx, |cx| {
                    gpui_kit::component::input::EditorState::new(window, cx).language("sql").line_number(true).scroll_beyond_last_line(Some(0)).default_value(source.sql.to_owned())
                });
                self.history_editor = Some(crate::app::shell::view::HistoryEditor {
                    section,
                    id: source.id.to_owned(),
                    sql: source.sql.to_owned(),
                    editor: editor.clone(),
                });
                editor
            }
        };
        let status_badge = status.map(|status| {
            let (icon, fg, bg) = status.style(p);
            let label = self.t(status.label_key());
            div().id("history-preview-status").test_support().flex_none()
                .aria_label(label.clone()).rounded(px(Radius::TAG)).bg(bg)
                .px(px(Space::SM)).py(px(Space::XXS)).flex().items_center().gap(px(Space::XS))
                .text_size(px(TypeScale::XS)).text_color(fg)
                .child(kit::icon(icon, kit::IconSize::INLINE, fg))
                .child(label)
        });
        let dragging = self.model.history_dragging;
        let reset = cx.entity().downgrade();
        let mut panel = div()
            .id("history-preview")
            .test_support()
            .aria_label(self.t("history.page.sqlPreview"))
            .role(gpui_kit::Role::Group)
            .flex_none()
            .min_w_0()
            .min_h_0()
            .when(narrow, |this| this.h_full().w_full().border_b_1())
            .when(!narrow, |this| this.w(px(preview_width)).border_l_1())
            .border_color(p.line)
            .bg(p.zebra)
            .flex()
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<kit::ResizeDrag>, _, cx| {
                if event.drag(cx).key.as_ref() != "history-preview-resize" {
                    return;
                }
                let width = f32::from(event.bounds.right() - event.event.position.x);
                this.model.set_history_preview_width(width);
                this.model.history_dragging = true;
                cx.notify();
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| {
                if this.model.history_dragging {
                    this.model.history_dragging = false;
                    cx.notify();
                }
            }));
        if !narrow {
            panel = panel.child(kit::resize_handle("history-preview-resize", self.t("history.page.sqlPreview"), dragging, p, move |_, _, cx| {
                if let Some(reset) = reset.upgrade() {
                    reset.update(cx, |this, cx| {
                        this.model.reset_history_preview_width();
                        cx.notify();
                    });
                }
            }));
        }
        let actions = div()
            .flex_none()
            .flex()
            .when(!short, |this| this.flex_wrap())
            .items_center()
            .gap(px(Space::XS))
            .child(kit::primary_button("history-preview-load", Some(IconName::SquarePen), self.t("history.page.loadToEditor"), act("history-load", cx))
                .tooltip(self.t("history.page.loadOnlySql")))
            .child(kit::icon_button("history-preview-copy", IconName::Copy, self.t("history.preview.copy"), act("history-copy-preview", cx)))
            .when(compact, |this| this.child(kit::icon_button("history-preview-save", IconName::Save, self.t("history.preview.saveQuery"), act("history-save-preview", cx))))
            .when(!compact, |this| this.child(kit::tool_button("history-preview-save", Some(IconName::Save), self.t("history.preview.saveQuery"), act("history-save-preview", cx))));
        let close = kit::icon_button("history-preview-close", IconName::X, self.t("history.page.previewClose"), act("history-preview-close", cx)).xsmall();
        let metadata = div()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(Space::SM))
            .text_size(px(TypeScale::SM))
            .child(kit::engine_badge(source.engine, kit::IconSize::CONTROL))
            .child(
                div().id("history-preview-target").min_w_0().flex_1().truncate()
                    .tooltip_text(SharedString::from(target.clone()))
                    .text_color(if needs_target { p.warn } else { p.text })
                    .child(SharedString::from(target)),
            )
            .when_some(run.and_then(|entry| entry.elapsed_ms), |this, ms| {
                this.child(div().flex_none().font_features(kit::tabular_figures()).text_color(p.text_muted).child(SharedString::from(format!("{ms} ms"))))
            });
        let heading = div().flex_none().flex().items_center().gap(px(Space::SM));
        let (heading, footer) = if short {
            let row = heading.children(status_badge).child(metadata.flex_1()).child(actions).child(close);
            (row, None)
        } else {
            let title = heading.child(kit::title(self.t("history.page.sqlPreview"), TypeScale::MD, p))
                .children(status_badge).child(div().flex_1()).child(close);
            (div().flex_none().flex().flex_col().gap(px(Space::MD)).child(title).child(metadata), Some(actions))
        };
        panel
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .px(px(Space::LG))
                    .py(px(if short { Space::XS } else { Space::MD }))
                    .flex()
                    .flex_col()
                    .gap(px(if short { Space::XS } else { Space::MD }))
                    .child(heading)
                    .when(!notes.is_empty(), |this| {
                        let (fg, bg) = match status {
                            Some(RunStatus::Failed) => (p.danger, p.danger_soft),
                            Some(RunStatus::Cancelled) if !needs_target => (p.text_muted, p.badge),
                            _ => (p.warn, p.warn_soft),
                        };
                        this.child(
                            div()
                                .id("history-preview-error")
                                .test_support()
                                .max_h(px(if short { 46. } else if narrow { 64. } else { 128. }))
                                .flex_none()
                                .scroll_area_y()
                                .px(px(Space::MD))
                                .py(px(if short { Space::XXS } else { Space::SM }))
                                .rounded(px(Radius::CONTROL))
                                .bg(bg)
                                .text_size(px(TypeScale::SM))
                                .text_color(fg)
                                .child(kit::selectable_text("history-preview-note", SharedString::from(notes.join("\n")))),
                        )
                    })
                    .child(
                        div()
                            .id("history-preview-sql")
                            .test_support()
                            .flex_1()
                            .min_h_0()
                            .rounded(px(Radius::CONTROL))
                            .border_1()
                            .border_color(p.line)
                            .bg(p.surface)
                            .overflow_hidden()
                            .child(Editor::new(&editor).readonly(true).h(gpui_kit::relative(1.)).bordered(false).aria_label(self.t("history.page.sqlPreview"))),
                    )
                    .children(footer),
            )
            .into_any_element()
            .into()
    }
}

#[cfg(test)]
mod tests {
    use crate::app::shell::{model::DraftField, tests::t9_open_window};
    use crate::app::AppPage;
    use crate::app::views::history::RunStatus;
    use crate::application::AppServices;
    use crate::query::HistoryEntry;
    use gpui_kit::{AppContext as _, TestAppContext, test::TestWindowExt};
    use std::sync::Arc;

    #[gpui_kit::test]
    fn history_filtered_preview_shows_the_visible_outcome_and_disappears_on_empty_search(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("rillsql-history-preview-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
        cx.update(gpui_kit::init);
        for (width, height) in [(640., 420.), (760., 500.), (640., 760.), (1360., 420.)] {
            let (window, view) = cx.update(|cx| t9_open_window(cx, services.clone(), width, height));
            cx.update_window(window, |_, window, cx| {
                view.update(cx, |view, _| {
                    view.model.shell.page = AppPage::History;
                    let runs = RunStatus::ALL.into_iter().map(|status| HistoryEntry {
                        id: status.filter().into(),
                        sql: "SELECT id FROM orders".into(),
                        connection_id: "demo".into(),
                        connection_name: "demo".into(),
                        database_name: "shop".into(),
                        engine: "sqlite".into(),
                        started_at: "2026-01-01T10:00:00Z".into(),
                        finished_at: None,
                        status: status.filter().into(),
                        elapsed_ms: None,
                        summary: String::new(),
                    }).collect();
                    view.model.history.apply_list(runs, Vec::new());
                });
                for status in RunStatus::ALL {
                    let expected = view.update(cx, |view, cx| {
                        view.perform(&format!("history-status-{}", status.filter()), cx);
                        view.model.text(status.label_key())
                    });
                    window.render_frame(cx);
                    for id in [format!("run-status-{}", status.filter()), "history-preview-status".into()] {
                        let item = window.find(gpui_kit::SharedString::from(id));
                        assert!(item.visible());
                        assert_eq!(item.label(), Some(expected.as_str()));
                    }
                    let sql = window.find("history-preview-sql").bounds();
                    assert!(sql.size.height >= gpui_kit::px(30.), "{width} × {height} {status:?} {sql:?}");
                    if status == RunStatus::Unknown {
                        let note = window.find("history-preview-error").bounds();
                        assert!(note.size.height >= gpui_kit::px(18.) && note.bottom() <= sql.top());
                    }
                    let preview = window.find("history-preview").bounds();
                    let load = window.find("history-preview-load").bounds();
                    assert!(load.top() >= preview.top() && load.bottom() <= preview.bottom());
                }
                view.update(cx, |view, _| view.model.set_field(DraftField::HistorySearch, "missing".into()));
                window.render_frame(cx);
                assert!(window.try_find("history-preview").is_none());
                assert!(window.find("history-empty-reset").visible());
            }).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
