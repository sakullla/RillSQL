//! 执行记录、保存的查询与 SQL 预览。

use super::*;
use crate::app::views::history::ListPhase;

/// 历史列表宽于它时一行排完；更窄时来源与时间换到第二行。
const HISTORY_SINGLE_MIN_W: f32 = 640.;
const HISTORY_TARGET_W: f32 = 150.;
const HISTORY_ELAPSED_W: f32 = 52.;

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
    ok: bool,
    selected: bool,
    marked: bool,
}

impl Workbench {
    pub(super) fn history_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = Palette::of(cx);
        let m = self.metrics();
        let section = self.model.history.section;
        let width = self.model.layout().content_width as f32;
        let (header, toolbar) = stack_frame(|| self.history_header(width, &p, window, cx));
        // 窄窗口把预览放到列表上方；并排会挤压列表，长错误/元数据会互相覆盖。
        let narrow = history_stacks_preview(width);
        let preview = if self.model.history.preview_open {
            self.history_preview(window, &p, narrow, cx)
        } else {
            None
        };
        let list_w = width - if preview.is_some() && !narrow { self.model.history_preview_px() } else { Space::ZERO };
        let single = list_w >= HISTORY_SINGLE_MIN_W;
        let mut list = div()
            .id("history-list")
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .pt(px(Space::XS))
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
        let (count, filtered) = self.model.history.visible_indices();
        if count == 0 {
            // 读取中先给骨架，读到才判断“无数据”还是“无命中”。
            let phase = self.model.history.phase_for(section);
            list = list.child(div().id("history-empty-scroll").flex_1().min_h_0().scroll_area_y().child(self.history_empty(section, phase, &p, &m, cx)));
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
                        Some(this.history_row(row, single, &palette, &m, cx))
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
            // 与列表分享剩余高度，最高 300；空预览不占位，矮窗口列表不会被压没。
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex_col()
                .children(preview.map(|preview| div().flex_1().max_h(px(300.)).min_h_0().flex().flex_col().overflow_hidden().child(preview)))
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
            .child(toolbar)
            .child(rename_bar)
            .child(body)
            .into_any_element()
    }

    /// 历史页的页头与工具栏：分类、搜索与筛选在左，清空与刷新（或保存当前查询）在右。
    #[inline(never)]
    fn history_header(&mut self, width: f32, p: &Palette, window: &mut Window, cx: &mut Context<Self>) -> (AnyElement, AnyElement) {
        let control_h = self.metrics().control_h;
        let section = self.model.history.section;
        let runs = section == HistorySection::Runs;
        let search = self.input_for(DraftField::HistorySearch, &self.model.text("ui.history.search"), false, window, cx);
        let save_name = self.input_for(DraftField::SaveName, &self.model.text("ui.history.saveAs"), false, window, cx);
        let tabs = kit::segmented_sized(
            vec![
                ("history-runs".into(), self.t("history.page.runs"), runs, kit::click(act("history", cx))),
                ("history-saved".into(), self.t("history.page.saved"), !runs, kit::click(act("saved-queries", cx))),
            ],
            p,
            control_h,
        );
        let mut header = kit::PageHeader::new("history-header", self.t("history.page.titleRuns")).width(width);
        if !self.model.tabs.is_empty() {
            header = header.leading(kit::icon_button("history-back", IconName::ArrowLeft, self.t("ui.page.backWorkspace"), act("back-workspace", cx)).small());
        }
        if runs {
            header = header
                .action(kit::tool_button("history-clear", Some(IconName::Trash), self.t("ui.history.clear"), act("history-clear", cx)))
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

        let filter_connection = self.model.history.filter_connection.clone();
        let connection_label = if filter_connection.is_empty() {
            self.t("history.page.filterConnection")
        } else {
            self.model
                .connections
                .rows
                .iter()
                .find(|row| row.saved.id == filter_connection)
                .map(|row| SharedString::from(row.saved.name.clone()))
                .unwrap_or_else(|| SharedString::from(filter_connection.clone()))
        };
        let mut toolbar = kit::PageToolbar::new("history-toolbar", self.t("history.page.tabsLabel"))
            .width(width)
            .start(tabs)
            .start(div().w(px(220.)).max_w_full().child(search.prefix(kit::input_prefix(IconName::Search, 13., p.text_faint)).cleanable(true)));
        if runs {
            let status = self.model.history.filter_status.clone();
            toolbar = toolbar.start(kit::segmented_sized(
                vec![
                    ("history-status-all".into(), self.t("history.filter.all"), status.is_empty(), kit::click(act("history-status-all", cx))),
                    ("history-status-ok".into(), self.t("history.status.ok"), status == "ok", kit::click(act("history-status-ok", cx))),
                    ("history-status-failed".into(), self.t("history.status.failed"), status == "failed", kit::click(act("history-status-failed", cx))),
                ],
                p,
                control_h,
            ));
        }
        toolbar = toolbar.start(kit::tool_button("history-filter-connection", Some(IconName::Funnel), connection_label, act("history-filter-connection", cx)));
        if self.model.history.has_filters() {
            toolbar = toolbar.start(kit::tool_button("history-filter-reset", Some(IconName::X), self.t("history.filter.reset"), act("history-filter-reset", cx)));
        }
        let selected_any = if runs { self.model.history.selected_run.is_some() } else { self.model.history.selected_saved.is_some() };
        if selected_any && !self.model.history.preview_open {
            toolbar = toolbar.end(kit::tool_button("history-preview-open", Some(IconName::Eye), self.t("history.page.sqlPreview"), act("history-detail", cx)));
        }
        (header.into_any_element(), toolbar.into_any_element())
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
                when: entry.started_at.replace('T', " ").chars().take(16).collect(),
                elapsed: entry.elapsed_ms.map(|ms| if ms >= 1000 { format!("{:.1} s", ms as f64 / 1000.) } else { format!("{ms} ms") }).unwrap_or_default(),
                ok: matches!(entry.status.as_str(), "ok" | "success" | "done"),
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
                when: String::new(),
                elapsed: String::new(),
                ok: true,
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
                    ("history-empty-query", IconName::Clock, "ui.history.empty", "history.page.loadOnlySql")
                } else {
                    ("history-empty-saved-query", IconName::Bookmark, "ui.history.emptySaved", "history.savedPanel.openNote")
                };
                let new_query = kit::primary_button(id, Some(IconName::SquareTerminal), self.t("shell.command.newQuery"), act("new-query", cx));
                kit::empty_state_with_action(icon, self.t(heading), self.t(detail), new_query, p).into_any_element()
            }
            ListPhase::NoMatch => {
                let (id, heading) = if runs { ("history-empty-reset", "history.page.noMatch") } else { ("history-empty-saved-reset", "history.page.noMatchSaved") };
                let reset = kit::secondary_button(id, Some(IconName::X), self.t("history.filter.reset"), act("history-filter-reset", cx));
                kit::no_match_state_with_action(IconName::Search, self.t(heading), "", reset, p).into_any_element()
            }
            ListPhase::Failed | ListPhase::Rows => div().into_any_element(),
        }
    }

    /// 历史或保存查询的一行。放得下时一行排完，放不下时来源与时间换到第二行。
    /// 操作只在当前行或悬停时出现；双击或回车载入编辑器，不执行。
    #[inline(never)]
    fn history_row(&self, row: HistoryRow, single: bool, p: &Palette, m: &kit::Metrics, cx: &mut Context<Self>) -> AnyElement {
        let runs = row.section == HistorySection::Runs;
        let prefix = if runs { "run" } else { "saved" };
        let id = row.id.clone();
        let mono = cx.theme().mono_font_family.clone();
        let action = |verb: &str, icon: IconName, key: &str, command: &'static str, cx: &mut Context<Self>| {
            let (section, id) = (row.section, row.id.clone());
            kit::icon_button(SharedString::from(format!("{prefix}-{verb}-{}", row.id)), icon, self.t(key), cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.model.history.section = section;
                match section {
                    HistorySection::Runs => this.model.history.selected_run = Some(id.clone()),
                    HistorySection::Saved => this.model.history.selected_saved = Some(id.clone()),
                }
                this.perform(command, cx);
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

        let sql = div()
            .min_w_0()
            .flex_1()
            .truncate()
            .font_family(mono)
            .text_size(px(TypeScale::SM))
            .text_color(if row.name.is_some() { p.text_muted } else { p.text })
            .child(row.preview.clone());
        let name = row.name.clone().map(|name| {
            div()
                .id(SharedString::from(format!("saved-name-{id}")))
                .min_w_0()
                .truncate()
                .when(single, |this| this.flex_none().w(gpui_kit::relative(0.32)))
                .tooltip_text(SharedString::from(name.clone()))
                .font_weight(FontWeight::MEDIUM)
                .child(SharedString::from(name))
        });
        let meta = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(Space::LG))
            .text_size(px(TypeScale::XS))
            .text_color(p.text_muted)
            .child(
                div()
                    .when(single, |this| this.w(px(HISTORY_TARGET_W)))
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(Space::SM))
                    .child(kit::engine_badge(&row.engine, kit::IconSize::CONTROL))
                    .child(
                        div()
                            .id(SharedString::from(format!("{prefix}-target-{id}")))
                            .min_w_0()
                            .max_w(px(HISTORY_TARGET_W))
                            .truncate()
                            .tooltip_text(SharedString::from(row.target.clone()))
                            .child(SharedString::from(row.target.clone())),
                    ),
            )
            .when(runs, |this| {
                this.child(div().flex_none().font_features(kit::tabular_figures()).child(SharedString::from(row.when.clone()))).child(
                    div().flex_none().when(single, |this| this.w(px(HISTORY_ELAPSED_W)).flex().justify_end()).font_features(kit::tabular_figures()).child(SharedString::from(row.elapsed.clone())),
                )
            });
        let status = runs.then(|| {
            let key = if row.ok { "history.status.ok" } else { "history.status.failed" };
            div().id(SharedString::from(format!("run-status-{id}"))).flex_none().aria_label(self.t(key)).tooltip_text(self.t(key)).child(kit::status_dot(if row.ok { p.ok } else { p.danger }))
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
                .child(div().min_w_0().w_full().flex().items_center().gap(px(Space::LG)).children(name).child(sql))
                .child(meta)
        };
        let (menu, select, section) = (id.clone(), id.clone(), row.section);
        kit::row_states(div().id(SharedString::from(format!("{prefix}-{id}"))), p)
            .test_support()
            .group(group)
            .role(gpui_kit::Role::ListItem)
            .aria_label(row.name.clone().map(SharedString::from).unwrap_or(row.preview))
            .aria_selected(row.selected)
            .flex_none()
            .w_full()
            .min_w_0()
            .h(px(if single { m.row_h + Space::XS } else { m.row_h * 2. - Space::XS }))
            .px(px(Space::MD))
            .flex()
            .items_center()
            .gap(px(Space::LG))
            .rounded(px(Radius::CONTROL))
            .when(row.selected || row.marked, |this| this.bg(p.selection))
            .when(!row.selected && !row.marked, |this| this.hover(|style| style.bg(p.hover)))
            .children(status)
            .child(main)
            .child(actions)
            .on_mouse_down(MouseButton::Right, cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.menu_at = event.position;
                this.model.history.section = section;
                match section {
                    HistorySection::Runs => this.model.history.selected_run = Some(menu.clone()),
                    HistorySection::Saved => this.model.history.selected_saved = Some(menu.clone()),
                }
                this.perform("menu-history", cx);
            }))
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                this.model.history.section = section;
                // R13：Shift 扩展、⌘/Ctrl 切换多选；普通单击只选这一条。
                let mods = event.modifiers();
                let pick = match RowPick::from_modifiers(mods.shift, mods.secondary(cx)) {
                    RowPick::Replace => "history-pick",
                    RowPick::Extend => "history-pick-extend",
                    RowPick::Toggle => "history-pick-toggle",
                };
                this.perform(&format!("{pick}:{select}"), cx);
                if event.click_count() >= 2 && !mods.modified() {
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
        let status = if section == HistorySection::Runs {
            self.model.history.selected_run_entry().map(|entry| entry.status.as_str())
        } else {
            None
        };
        let error = self.model.history.preview_error().map(str::to_owned);
        let needs_target = !self.model.connections.rows.iter().any(|row| row.saved.id == source.connection_id);
        let target = if needs_target {
            self.model.text("history.plan.deletedNotice")
        } else if source.database.is_empty() {
            source.connection_name.to_owned()
        } else {
            format!("{} / {}", source.connection_name, source.database)
        };
        let preview_width = self.model.history_preview_px();
        let editor = match &self.history_editor {
            Some(cached) if cached.section == section && cached.id == source.id && cached.sql == source.sql => cached.editor.clone(),
            _ => {
                let editor = gpui_kit::AppContext::new(cx, |cx| {
                    gpui_kit::component::input::EditorState::new(window, cx).language("sql").line_number(true).default_value(source.sql.to_owned())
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
        let status_label = status.map(|status| {
            let ok = status == "ok" || status == "success" || status == "done";
            (if ok { self.t("history.status.ok") } else { self.t("history.status.failed") }, ok)
        });
        let dragging = self.model.history_dragging;
        let reset = cx.entity().downgrade();
        let mut panel = div()
            .id("history-preview")
            .role(gpui_kit::Role::Group)
            .flex_none()
            .min_w_0()
            .min_h_0()
            .when(narrow, |this| this.h_full().w_full().border_t_1())
            .when(!narrow, |this| this.w(px(preview_width)).border_l_1())
            .border_color(p.line_soft)
            .bg(p.surface)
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
        panel
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .px(px(Space::XL))
                    .py(px(Space::LG))
                    .flex()
                    .flex_col()
                    .gap(px(Space::LG))
                    // 标题行只放标题与关闭；动作单独一行。预览窄时按钮折行也不会挤走关闭。
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(Space::MD))
                            .child(kit::title(self.t("history.page.sqlPreview"), TypeScale::MD, p))
                            .child(div().flex_1())
                            .child(kit::icon_button("history-preview-close", IconName::X, self.t("history.page.previewClose"), act("history-preview-close", cx)).xsmall()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(Space::SM))
                            .child(kit::primary_button("history-preview-load", Some(IconName::SquarePen), self.t("history.page.loadToEditor"), act("history-load", cx)))
                            .child(kit::tool_button("history-preview-copy", Some(IconName::Copy), self.t("history.preview.copy"), act("history-copy", cx)))
                            .child(kit::tool_button("history-preview-save", Some(IconName::Save), self.t("history.preview.saveQuery"), act("history-save-preview", cx))),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(Space::SM))
                            .text_size(px(TypeScale::SM))
                            .child(kit::engine_badge(source.engine, kit::IconSize::CONTROL))
                            .child(div().min_w_0().truncate().text_color(if needs_target { p.warn } else { p.text }).child(SharedString::from(target)))
                            .when_some(status_label, |this, (label, ok)| {
                                let tone = if ok { p.ok } else { p.danger };
                                this.child(kit::status_dot(tone)).child(div().flex_none().text_color(tone).child(label))
                            }),
                    )
                    .when_some(error.filter(|text| !text.trim().is_empty()), |this, error| {
                        this.child(
                            div()
                                .id("history-preview-error")
                                .test_support()
                                .px(px(8.))
                                .py(px(6.))
                                .rounded(px(Radius::CONTROL))
                                .bg(p.danger_soft)
                                .text_size(px(TypeScale::SM))
                                .text_color(p.danger)
                                .child(SharedString::from(error)),
                        )
                    })
                    .child(
                        div()
                            .id("history-preview-sql")
                            .flex_1()
                            .min_h_0()
                            .bg(p.surface)
                            .overflow_hidden()
                            .child(Editor::new(&editor).readonly(true).h(gpui_kit::relative(1.)).bordered(false).aria_label(self.t("history.page.sqlPreview"))),
                    ),
            )
            .into_any_element()
            .into()
    }
}
