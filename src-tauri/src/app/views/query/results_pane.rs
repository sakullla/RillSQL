//! 结果区的开合、尺寸与随会话保存。
//!
//! 开合有两个来源：用户没动过时按内容自动决定（从未执行就完全不画，有内容就分栏显示）；
//! 用户收起、展开或全屏之后以用户为准。变量输入、批次暂停、失败、取消与本地拦截要人处理时，
//! `reveal_results` 撤销“收起”，尺寸不变。

use super::*;
use crate::app::views::grid::{HeadRoom, KeyboardWatch};

/// 用户没拖过分隔条时编辑器占的比例：上下分栏时多留给结果，左右分栏各半。
pub(super) const DEFAULT_SPLIT_RATIO: f32 = 0.4;
pub(super) const DEFAULT_SIDE_BY_SIDE_RATIO: f32 = 0.5;
/// 结果标题条不窄于它时，表格工具带文字。
const HEAD_FULL_ABOVE: f32 = 960.;
/// 窄于它时表格工具收进“更多”菜单。
const HEAD_MENU_BELOW: f32 = 680.;
/// 小结果区将统计移到第二行；更窄时消息页签只保留图标。
const HEAD_STACK_BELOW: f32 = 610.;
const HEAD_COMPACT_BELOW: f32 = 380.;
/// 收起细栏里状态说明的最大宽度。
const BAR_LABEL_MAX_W: f32 = 720.;

/// 一个查询标签的结果区此刻怎么画。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResultLayout {
    /// 还没有任何内容：编辑器占满，什么都不画。
    #[default]
    Hidden,
    /// 编辑器与结果分栏。
    Normal,
    /// 结果占满查询页，编辑器不画；Esc 退出。
    Maximized,
    /// 有内容但收起：只画编辑器，底部留一条细栏。
    Collapsed,
}

/// 查询页键盘的记录，见 `keep_keyboard_on_screen`。
#[derive(Default)]
pub(super) struct ResultsKeyboard {
    /// 键盘最近一次画在界面上时，是不是在结果区里（含收起后的细栏）。
    in_results: bool,
    /// 执行期间原来的表格、计划或诊断暂时不画，键盘停在结果区容器上，等结果落定再送进内容。
    parked: bool,
    watch: KeyboardWatch,
}

impl QueryPane {
    /// 活动标签的结果区布局。用户的选择优先；没选过、或没有内容可收起与全屏时按内容决定。
    pub fn result_layout(&self) -> ResultLayout {
        let present = self.results_present();
        match self.desk.active_id().and_then(|id| self.result_layout.get(id)).copied() {
            Some(ResultLayout::Normal) => ResultLayout::Normal,
            Some(layout) if present => layout,
            None if present => ResultLayout::Normal,
            _ => ResultLayout::Hidden,
        }
    }

    /// 活动标签的结果区有东西可看：执行过、有结果或消息，或有等着处理的变量与拦截说明。
    fn results_present(&self) -> bool {
        let Some(id) = self.desk.active_id() else { return false };
        self.has_result_content()
            || self.running()
            || self.desk.log_batch() > 0
            || self.desk.result_view() != ResultView::Current
            || self.local_diagnostics.contains_key(id)
            || !self.desk.variables().is_empty()
    }

    /// 记下用户对活动标签的选择；`None` 交回自动。
    pub(super) fn choose_layout(&mut self, layout: Option<ResultLayout>, cx: &mut Context<Self>) {
        let Some(id) = self.desk.active_id().map(str::to_owned) else { return };
        match layout {
            Some(layout) => self.result_layout.insert(id, layout),
            None => self.result_layout.remove(&id),
        };
        self.save_results_pane(cx);
        cx.notify();
    }

    fn results_open(&self) -> bool {
        matches!(self.result_layout(), ResultLayout::Normal | ResultLayout::Maximized)
    }

    /// 整个结果区的焦点容器：键盘在不在画出来的结果区里只看它。
    #[cfg(test)]
    pub fn results_focus_handle(&self) -> gpui_kit::FocusHandle {
        self.results_focus.clone()
    }

    /// 查询页键盘的唯一校正，外壳在每帧画完、没有弹层时调用；`drawn` 是焦点所在的控件这一帧有没有画出来。
    ///
    /// 不变量：焦点一定在画出来的控件上，执行期间也是。执行结束、切换结果或标签、关闭结果、开合结果区
    /// 都不各自搬动键盘，只在这里补救：原来在结果区里的落到现在的结果内容，没有合适的内容或结果区已收起，
    /// 以及其他情况，都回到编辑器。
    pub fn keep_keyboard_on_screen(&mut self, drawn: bool, window: &mut Window, cx: &mut Context<Self>) {
        // 批次暂停要用户做决定，不算执行中。
        let in_flight = self.running() && self.desk.batch_state() != BatchState::AwaitingDecision;
        if drawn {
            let in_results = self.results_focus.contains_focused(window, cx) || self.results_bar_focus.is_focused(window);
            let waiting = self.keyboard.parked && self.results_focus.is_focused(window);
            self.keyboard = ResultsKeyboard { in_results, parked: waiting && in_flight, ..Default::default() };
            if waiting && !in_flight {
                if !self.land_in_results(window, cx) {
                    self.focus_editor = true;
                }
                cx.notify();
            }
            return;
        }
        let Some(tries) = self.keyboard.watch.lost(window, cx) else { return };
        let was_in_results = self.keyboard.in_results || self.owns_result_focus(window, cx);
        if tries == 0 && was_in_results && self.results_open() {
            if in_flight {
                self.keyboard.parked = true;
                window.focus(&self.results_focus, cx);
                cx.notify();
                return;
            }
            if self.land_in_results(window, cx) {
                cx.notify();
                return;
            }
        }
        self.focus_editor = true;
        cx.notify();
    }

    /// 焦点记在结果区自己保管的控件上，不管它这一帧有没有画出来。
    fn owns_result_focus(&self, window: &Window, cx: &App) -> bool {
        [&self.plan_focus, &self.diagnostic_focus, &self.collapse_focus, &self.results_bar_focus].into_iter().any(|focus| focus.is_focused(window))
            || self.grid_focus_handle(cx).is_focused(window)
            || self.variable_inputs.values().any(|(input, ..)| gpui_kit::Focusable::focus_handle(input.read(cx), cx).is_focused(window))
    }

    /// 用户从细栏展开了结果区：键盘进内容。里面没有可操作的东西时，编辑器里的键盘原地不动，
    /// 否则落在收起按钮上，再按一次就收回去。
    pub(super) fn enter_opened_results(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.enter_results) || !self.results_open() || self.desk.pending_risks().is_some() {
            return;
        }
        self.focus_editor = false;
        let in_editor = self.result_layout() == ResultLayout::Normal
            && self.desk.active_id().and_then(|id| self.editors.get(id)).is_some_and(|editor| editor.read(cx).is_focused(window, cx));
        if !self.land_in_results(window, cx) && !in_editor {
            window.focus(&self.collapse_focus, cx);
        }
    }

    /// 键盘落进结果区：要填的变量、诊断或消息、执行计划、表格依次优先。
    /// 里面没有可操作的内容时不动键盘，返回 false。
    pub(super) fn land_in_results(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.focus_first_variable(window, cx) {
            return true;
        }
        if self.desk.result_view() == ResultView::Messages {
            window.focus(&self.diagnostic_focus, cx);
            return true;
        }
        let engine = self.diagnostic_engine();
        let Some(result) = self.desk.shown_result() else { return false };
        if diagnostic::derive_info(result, self.shown_statement_index(), &engine).is_some() {
            window.focus(&self.diagnostic_focus, cx);
            return true;
        }
        let sent = result.sent_sql.as_deref().unwrap_or(&result.sql);
        let plan = crate::query::plan::parse(&engine, sent, &result.columns, &result.rows).is_some();
        if plan && self.plan_mode_now() != plan_view::PlanMode::Raw {
            window.focus(&self.plan_focus, cx);
            return true;
        }
        !result.columns.is_empty() && self.grid.update(cx, |grid, cx| grid.land_focus(cx))
    }

    /// 键盘给第一个要填的变量；没有变量时返回 false。
    pub(super) fn focus_first_variable(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(field) = self.desk.variables().into_iter().next() else { return false };
        let value = self.variable_values.get(&field.key).cloned().unwrap_or_default();
        let input = self.variable_input(&field.key, &value, window, cx);
        input.update(cx, |input, cx| input.focus(window, cx));
        true
    }

    /// 展开与收起（Mod+J、收起按钮、细栏与右键菜单）。没有内容时展开的是空结果区，收起后不留细栏。
    pub(super) fn toggle_results(&mut self, cx: &mut Context<Self>) {
        let present = self.results_present();
        let next = match self.result_layout() {
            ResultLayout::Hidden => Some(ResultLayout::Normal),
            ResultLayout::Collapsed => None,
            ResultLayout::Normal | ResultLayout::Maximized => present.then_some(ResultLayout::Collapsed),
        };
        self.choose_layout(next, cx);
    }

    /// 有内容要看或要处理：撤销这个标签的“收起”，全屏与尺寸不变。
    pub(super) fn reveal_results(&mut self, tab: &str) {
        if self.result_layout.get(tab) == Some(&ResultLayout::Collapsed) {
            self.result_layout.remove(tab);
        }
    }

    /// 活动标签当前的分割比例（编辑器所占，0.15..=0.85）。
    pub fn split_ratio(&self) -> f32 {
        let default = if self.effective_split_axis() == SplitAxis::Horizontal { DEFAULT_SIDE_BY_SIDE_RATIO } else { DEFAULT_SPLIT_RATIO };
        self.desk.active_id().and_then(|id| self.split_ratios.get(id)).copied().unwrap_or(default)
    }

    // ------------------------------------------------------------ 会话

    /// 会话恢复：按标签放回上次手动定过的开合、比例与方向。
    pub fn adopt_result_panes(&mut self, panes: &HashMap<String, ResultPaneState>) {
        for (id, pane) in panes {
            match pane.open {
                Some(true) => self.result_layout.insert(id.clone(), ResultLayout::Normal),
                Some(false) => self.result_layout.insert(id.clone(), ResultLayout::Collapsed),
                None => self.result_layout.remove(id),
            };
            match pane.ratio.filter(|ratio| ratio.is_finite()) {
                Some(ratio) => self.split_ratios.insert(id.clone(), ratio.clamp(SPLIT_MIN_RATIO, SPLIT_MAX_RATIO)),
                None => self.split_ratios.remove(id),
            };
            if pane.side_by_side {
                self.split_axis.insert(id.clone(), SplitAxis::Horizontal);
            } else {
                self.split_axis.remove(id);
            }
        }
    }

    /// 各标签手动定过的结果区。全屏是临时查看，不带到下次启动。
    pub(super) fn result_panes(&self) -> HashMap<String, ResultPaneState> {
        self.desk
            .tab_ids()
            .into_iter()
            .map(|id| {
                let open = match self.result_layout.get(&id) {
                    Some(ResultLayout::Normal) => Some(true),
                    Some(ResultLayout::Collapsed) => Some(false),
                    _ => None,
                };
                let pane = ResultPaneState {
                    open,
                    ratio: self.split_ratios.get(&id).copied(),
                    side_by_side: self.split_axis.get(&id) == Some(&SplitAxis::Horizontal),
                };
                (id, pane)
            })
            .filter(|(_, pane)| *pane != ResultPaneState::default())
            .collect()
    }

    /// 开合、比例或方向改过：请外壳收回并随会话写盘。
    pub(super) fn save_results_pane(&self, cx: &mut Context<Self>) {
        let Some(owner) = self.owner.clone() else { return };
        cx.defer(move |cx| {
            if let Some(owner) = owner.upgrade() {
                owner.update(cx, |view, cx| view.save_query_layout(cx));
            }
        });
    }

    // ------------------------------------------------------------ 绘制

    /// 只画编辑器：没有内容时占满；收起时底部留细栏。两种情况下提示都贴在底部，不会因为没有结果区而看不到。
    #[inline(never)]
    pub(super) fn render_editor_only(&self, editor_row: AnyElement, collapsed: bool, p: &Palette, metrics: Metrics, entity: &Entity<QueryPane>) -> AnyElement {
        let note = self.render_note(p, entity);
        let noted = !note.is_empty();
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(div().flex_1().min_h_0().child(editor_row))
            .when(noted, |this| {
                let dismiss = entity.clone();
                this.child(
                    div()
                        .id("query-note-bar")
                        .test_support()
                        .flex_none()
                        .h(px(metrics.tabs_h))
                        .px(px(Space::MD))
                        .flex()
                        .items_center()
                        .gap(px(Space::SM))
                        .bg(p.surface)
                        .border_t_1()
                        .border_color(p.line_soft)
                        .children(note)
                        .child(div().flex_1())
                        .child(
                            kit::icon_button("query-note-dismiss", IconName::X, i18n::text(self.locale, "query.note.dismiss"), move |_, _, cx| {
                                dismiss.update(cx, |pane, cx| pane.command("dismiss-note", cx));
                            })
                            .xsmall(),
                        ),
                )
            })
            .when(collapsed, |this| this.child(self.render_collapsed_bar(p, metrics, entity)))
            .into_any_element()
    }

    /// 最近一次操作的说明；格式化失败时带“定位”。
    pub(super) fn render_note(&self, p: &Palette, entity: &Entity<QueryPane>) -> Vec<AnyElement> {
        let locale = self.locale;
        let note = self.desk.active_note();
        let mut items = Vec::new();
        if note.is_empty() {
            return items;
        }
        items.push(
            div()
                .id("query-note")
                .test_support()
                .aria_label(SharedString::from(note.clone()))
                .min_w_0()
                .max_w(px(NOTICE_MAX_W))
                .truncate()
                .px(px(Space::SM))
                .text_size(px(TypeScale::SM))
                .text_color(if self.failure_view().is_some() { p.danger } else { p.text_muted })
                .tooltip_text(SharedString::from(note.clone()))
                .child(SharedString::from(note))
                .into_any_element(),
        );
        let locatable = self
            .format_failure
            .as_ref()
            .is_some_and(|(id, _, draft)| self.desk.active_id() == Some(id.as_str()) && self.desk.draft() == *draft);
        if locatable {
            let entity = entity.clone();
            items.push(
                kit::secondary_button("query-format-jump", Some(IconName::Crosshair), i18n::text(locale, "query.errors.locate"), move |_, _, cx| {
                    entity.update(cx, |pane, cx| pane.command("jump-format-error", cx));
                })
                .into_any_element(),
            );
        }
        items
    }

    /// 细栏上写什么：先说等着处理的事，再说结果如何，最后才是行数。
    pub(super) fn collapsed_label(&self) -> (String, Option<bool>) {
        let locale = self.locale;
        let t = |key: &str| i18n::text(locale, key);
        if self.desk.batch_state() == BatchState::AwaitingDecision {
            return (t("query.batch.paused"), Some(false));
        }
        if !self.desk.variables().is_empty() {
            return (t("query.variables.title"), Some(false));
        }
        if self.running() {
            return (self.running_text(), None);
        }
        if let Some(local) = self.desk.active_id().and_then(|id| self.local_diagnostics.get(id)) {
            return (local.reason.lines().next().unwrap_or_default().to_owned(), Some(false));
        }
        if self.outcome_unknown() {
            return (t("query.results.collapsedUnknown"), Some(false));
        }
        if self.failure_view().is_some() {
            return (t("query.log.error"), Some(true));
        }
        if self.result_timing() == ResultTiming::Cancelled {
            return (t("query.status.cancelled"), Some(false));
        }
        match self.desk.shown_result().filter(|result| !result.columns.is_empty()) {
            Some(result) => {
                let count = crate::app::views::grid::group_digits(result.rows.len() as i64);
                (i18n::fill(&t("query.results.collapsedBar"), &[("count", &count)]), None)
            }
            None => (t("query.results.collapsedEmpty"), None),
        }
    }

    /// 正在看的结果或最近一次执行里有结局不明的语句：写入可能已经生效，不能当成普通结果。
    fn outcome_unknown(&self) -> bool {
        self.desk.batch_state() == BatchState::Unknown
            || self.desk.shown_result().is_some_and(|result| result.state().is_unknown())
            || self.desk.results().iter().any(|result| result.state().is_unknown())
            || self.desk.log().iter().any(|entry| entry.is_unknown())
    }

    /// 收起时编辑器下方的细栏：点一下展开；右键同样是结果区菜单。
    #[inline(never)]
    fn render_collapsed_bar(&self, p: &Palette, metrics: Metrics, entity: &Entity<QueryPane>) -> AnyElement {
        let (label, alert) = self.collapsed_label();
        let tone = match alert {
            Some(true) => p.danger,
            Some(false) => p.warn,
            None => p.text_muted,
        };
        let open = entity.clone();
        let menu = entity.clone();
        kit::interactive(div().id("query-results-collapsed"), p, false)
            .test_support()
            .track_focus(&self.results_bar_focus)
            .role(gpui_kit::Role::Button)
            .aria_label(SharedString::from(label.clone()))
            .flex_none()
            .h(px(metrics.tabs_h))
            .px(px(Space::LG))
            .flex()
            .items_center()
            .gap(px(Space::SM))
            .bg(p.surface)
            .border_t_1()
            .border_color(p.line_soft)
            .text_size(px(TypeScale::SM))
            .text_color(tone)
            .child(kit::icon(if alert.is_some() { IconName::TriangleAlert } else { IconName::ChevronUp }, kit::IconSize::INLINE, tone))
            .child(div().min_w_0().max_w(px(BAR_LABEL_MAX_W)).truncate().child(SharedString::from(label)))
            .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                menu.update(cx, |pane, _| pane.results_menu_requested = true);
            })
            .on_click(move |_, _, cx| {
                open.update(cx, |pane, cx| pane.command("result-collapse", cx));
            })
            .into_any_element()
    }

    /// 多个结果时提供不依赖水平滚动的跳转入口。打开菜单时才生成标签与选择动作。
    #[inline(never)]
    pub(super) fn render_result_switch(&self, entity: &Entity<QueryPane>) -> Option<AnyElement> {
        if self.desk.pinned().len() + self.desk.results().len().max(1) < 2 {
            return None;
        }
        let locale = self.locale;
        let title = SharedString::from(i18n::text(locale, "query.results.switch"));
        let owner = entity.clone();
        let button = kit::inline_menu_button("query-results-switch")
            .icon(IconName::ChevronDown)
            .tooltip(title.clone())
            .accessibility_label(title)
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, cx| {
                let desk = &owner.read(cx).desk;
                let view = desk.result_view();
                let generation = desk.view_gen();
                let tab = desk.active_id().map(str::to_owned);
                let item = |id: String, icon: IconName, label: String, selected: bool, command: String| {
                    let owner = owner.clone();
                    let tab = tab.clone();
                    let label = SharedString::from(label);
                    PopupMenuItem::element(move |_, cx| {
                        kit::popup_menu_row(Some(icon), label.clone(), None, false, &Palette::of(cx))
                            .id(SharedString::from(id.clone()))
                            .test_support()
                            .aria_label(label.clone())
                            .tooltip_text(label.clone())
                    })
                    .checked(selected)
                    .on_click(move |_, _, cx| {
                        owner.update(cx, |pane, cx| {
                            // 弹出期间可能换了查询标签或收到新一批结果。
                            if pane.desk.active_id() == tab.as_deref() && pane.desk.view_gen() == generation {
                                pane.command(&command, cx);
                            }
                        });
                    })
                };
                let mut menu = menu
                    .min_w(px(kit::ControlSize::PICKER_MIN_W))
                    .max_w(px(kit::ControlSize::PICKER_MAX_W))
                    .max_h(px(owner.read(cx).density.metrics().row_h * 12.))
                    .scrollable(true);
                for pin in desk.pinned() {
                    menu = menu.item(item(
                        format!("query-switch-pin-{}", pin.id),
                        IconName::Bookmark,
                        pin_title(desk.pin_auto_title(pin), pin, locale),
                        view == ResultView::Pinned(pin.id),
                        format!("query-view:pinned:{}", pin.id),
                    ));
                }
                if !desk.pinned().is_empty() {
                    menu = menu.separator();
                }
                let mut titles = desk.result_titles().into_iter();
                if desk.results().len() <= 1 {
                    return menu.item(item(
                        "query-switch-current".to_owned(),
                        desk.results().first().map(result_tab_icon).unwrap_or(IconName::Table),
                        titles.next().flatten().unwrap_or_else(|| i18n::text(locale, "ui.query.results")),
                        view == ResultView::Current,
                        "query-view:current".to_owned(),
                    ));
                }
                for (index, result) in desk.results().iter().enumerate() {
                    menu = menu.item(item(
                        format!("query-switch-statement-{index}"),
                        result_tab_icon(result),
                        statement_title(locale, result, index, titles.next().flatten()),
                        view == ResultView::Current && desk.statement() == index,
                        format!("statement:{index}"),
                    ));
                }
                menu
            });
        Some(button.into_any_element())
    }

    /// 结果头右端：宽屏直接固定，紧凑时收进“更多”；全屏与收起始终可点。
    #[inline(never)]
    pub(super) fn render_view_actions(&self, entity: &Entity<QueryPane>, cx: &App) -> Vec<AnyElement> {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        // 全屏 / 退出全屏：没有结果时禁用，悬停说明原因。
        let maximized = self.result_layout() == ResultLayout::Maximized;
        let (icon, key) = if maximized { (IconName::Minimize2, "query.results.menu.restore") } else { (IconName::Maximize2, "query.results.menu.maximize") };
        let blocked = if maximized { None } else { self.maximize_blocked() };
        let tip = blocked.map_or_else(|| i18n::text(locale, key), |blocked| diagnostic::reason_text(locale, blocked));
        let maximize = kit::icon_button("query-act-result-maximize", icon, t(key), pane_act("result-maximize", entity))
            .xsmall()
            .tooltip(SharedString::from(tip))
            .selected(maximized)
            .disabled(blocked.is_some())
            .into_any_element();
        let chord = crate::app::keymap::command_chord("toggle-results").map(kit::shortcut).unwrap_or_default();
        let collapse = kit::icon_button("query-act-result-collapse", IconName::ChevronDown, t("query.results.menu.collapse"), pane_act("result-collapse", entity))
            .xsmall()
            .track_focus(&self.collapse_focus)
            .tooltip(SharedString::from([i18n::text(locale, "query.results.menu.collapse"), chord].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" · ")))
            .into_any_element();
        let mut actions = Vec::new();
        if self.head_room() != HeadRoom::Menu {
            let blocked = self.pin_blocked();
            let tip = blocked.map_or_else(|| i18n::text(locale, "query.results.pinHint"), |reason| diagnostic::reason_text(locale, reason));
            actions.push(
                kit::icon_button("query-act-pin", IconName::Bookmark, t("query.results.pinShort"), pane_act("pin-result", entity))
                    .xsmall()
                    .tooltip(SharedString::from(tip))
                    .disabled(blocked.is_some())
                    .into_any_element(),
            );
        }
        actions.extend([maximize, collapse, self.render_results_more(entity, cx)]);
        actions
    }

    /// 结果区此刻画的是表格：不是消息、计划图，也不是没有结果集的语句。
    pub(super) fn grid_on_screen(&self) -> bool {
        if self.desk.result_view() == ResultView::Messages {
            return false;
        }
        let Some(result) = self.desk.shown_result().filter(|result| !result.columns.is_empty()) else { return false };
        let sent = result.sent_sql.as_deref().unwrap_or(&result.sql);
        crate::query::plan::parse(&self.diagnostic_engine(), sent, &result.columns, &result.rows).is_none() || self.plan_mode_now() == plan_view::PlanMode::Raw
    }

    pub(super) fn compact_result_tabs(&self) -> bool {
        self.head_width.get().unwrap_or(self.viewport_width) < HEAD_COMPACT_BELOW
    }

    pub(super) fn stack_result_status(&self) -> bool {
        self.head_width.get().unwrap_or(self.viewport_width) < HEAD_STACK_BELOW
    }

    /// 标题条给表格工具留了多少地方。
    pub(super) fn head_room(&self) -> HeadRoom {
        match self.head_width.get().unwrap_or(self.viewport_width) {
            width if width < HEAD_MENU_BELOW => HeadRoom::Menu,
            width if width < HEAD_FULL_ABOVE => HeadRoom::Icons,
            _ => HeadRoom::Full,
        }
    }

    /// 量标题条宽度；档位变了才多画一帧。
    pub(super) fn head_width_probe(&self, entity: &Entity<QueryPane>) -> AnyElement {
        let cell = self.head_width.clone();
        let entity = entity.downgrade();
        gpui_kit::canvas(
            move |area, window, _| {
                let class = |width: f32| (width < HEAD_COMPACT_BELOW, width < HEAD_STACK_BELOW, width < HEAD_MENU_BELOW, width >= HEAD_FULL_ABOVE);
                let width = f32::from(area.size.width);
                if cell.replace(Some(width)).map(class) != Some(class(width)) {
                    window.on_next_frame(move |_, cx| {
                        let _ = entity.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0()
        .into_any_element()
    }

    #[inline(never)]
    fn render_results_more(&self, entity: &Entity<QueryPane>, cx: &App) -> AnyElement {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let menu_entity = entity.clone();
        // 不常用的表格工具排在菜单最前面，标题条放不下时筛选与导出也在这里；列面板从这个按钮下面展开。
        let on_grid = self.grid_on_screen();
        let packed = self.head_room() == HeadRoom::Menu;
        let anchor = on_grid.then(|| self.grid.read(cx).columns_anchor(packed)).flatten();
        let button = kit::inline_menu_button("query-results-more")
            .icon(IconName::Ellipsis)
            .tooltip(t("query.results.more"))
            .accessibility_label(t("query.results.more"))
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, cx| {
                let pane = menu_entity.read(cx);
                let facts = pane.results_menu_facts();
                let horizontal = pane.effective_split_axis() == SplitAxis::Horizontal;
                let (split_icon, split_key) = if horizontal { (IconName::Rows3, "query.split.vertical") } else { (IconName::Columns3, "query.split.horizontal") };
                let pin_blocked = (!pane.desk.can_pin()).then(|| pane.pin_blocked().map(|blocked| diagnostic::reason_text(locale, blocked)).unwrap_or_default());
                let split_blocked = pane.narrow.then(|| i18n::text(locale, "query.split.narrow"));
                let no_sql = (!facts.has_sql).then(|| i18n::text(locale, "query.results.menu.noSql"));
                let no_messages = (!facts.has_messages).then(|| i18n::text(locale, "query.log.empty"));
                // 不可用的项写明原因，不只是变灰。
                let item = |id: &'static str, command: &'static str, icon: IconName, key: &'static str, blocked: Option<String>| {
                    let entity = menu_entity.clone();
                    let label = SharedString::from(i18n::text(locale, key));
                    let disabled = blocked.is_some();
                    let reason = blocked.filter(|reason| !reason.is_empty()).map(SharedString::from);
                    PopupMenuItem::element(move |_, cx| {
                        let p = Palette::of(cx);
                        kit::popup_menu_row(Some(icon), label.clone(), None, false, &p)
                            .id(id)
                            .test_support()
                            .aria_label(label.clone())
                            .when_some(reason.clone(), |this, reason| this.aria_description(reason.clone()).tooltip_text(reason))
                    })
                    .disabled(disabled)
                    .on_click(move |_, _, cx| entity.update(cx, |pane, cx| pane.command(command, cx)))
                };
                let menu = if on_grid {
                    pane.grid.read(cx).head_menu(packed).into_iter().fold(menu, |menu, (command, icon, key)| {
                        let grid = pane.grid.clone();
                        let label = SharedString::from(i18n::text(locale, key));
                        let chord = crate::app::keymap::shortcut(if command == "grid-find-toggle" { "grid-find" } else { command })
                            .map(|shortcut| shortcut.chord())
                            .filter(|chord| !chord.is_empty())
                            .map(|chord| SharedString::from(crate::app::keymap::display_chord(chord)));
                        menu.item(
                            PopupMenuItem::element(move |_, cx| {
                                let p = Palette::of(cx);
                                kit::popup_menu_row(Some(icon), label.clone(), chord.clone(), false, &p).id(command).test_support().aria_label(label.clone())
                            })
                            .on_click(move |_, _, cx| {
                                grid.update(cx, |grid, cx| {
                                    let _ = grid.command(command, cx);
                                });
                            }),
                        )
                    }).separator()
                } else {
                    menu
                };
                menu.when(packed, |menu| menu.item(item("query-act-pin", "pin-result", IconName::Bookmark, "query.results.pinShort", pin_blocked)))
                    .item(item("query-act-split-axis", "toggle-split-axis", split_icon, split_key, split_blocked))
                    .separator()
                    .item(item("query-act-copy-sql", "result-copy-sql", IconName::Copy, "query.results.menu.copySql", no_sql))
                    .item(item("query-act-copy-messages", "result-copy-messages", IconName::ClipboardList, "query.results.menu.copyMessages", no_messages))
            });
        div().relative().flex_none().child(button).children(anchor).into_any_element()
    }
}
