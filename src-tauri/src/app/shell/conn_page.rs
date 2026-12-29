//! 连接页：左边是可搜索、可按标签/引擎筛选、按分组排列的连接列表，右边是所选连接的详情与操作。
//! 内容区窄时详情展开在列表下方，内容与右侧栏相同。标签由用户自己维护（新建、改名、换色、删除）。

use gpui_kit::assets::IconName;
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    div, px, AnyElement, AppContext as _, ClickEvent, Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window,
};

use crate::app::views::connections::{LinkStatus, ListState};
use crate::connections::model::TlsMode;
use crate::connections::ConnectionRecord;
use crate::ui::kit::{self, Palette, Radius, Space, Tip as _, TypeScale};
use crate::ui::kit::ScrollAreaExt as _;

use super::chrome::{act, connection_detail, short_path, status_parts};
use super::model::DraftField;
use super::view::Workbench;

/// 内容区够宽才在右侧放详情栏；更窄时展开在列表下方。900 宽的窗口停靠侧栏后还剩约 644，仍放得下。
const DETAIL_MIN_WIDTH: f32 = 620.;
const DETAIL_W: f32 = 320.;
/// 内容区不到它时详情栏收窄，把宽度让给列表。
const DETAIL_FULL_FROM: f32 = 720.;
const DETAIL_NARROW_W: f32 = 280.;
/// 展开在下方时占内容区高度的比例。
const DETAIL_BELOW_RATIO: f32 = 0.6;
/// 双行列表已有名称与地址，行尾保留常用操作；窄时用带提示的图标。
const ROW_ACTION_LABEL_MIN_W: f32 = 460.;
/// 列表宽于它时一行放下名称、地址与状态；更窄时地址换到第二行。
const ROW_SINGLE_MIN_W: f32 = 590.;
/// 看板优先让名称与常用动作保持完整，一行的卡片等宽。
const CARD_MIN_W: f32 = 288.;
const FACT_LABEL_W: f32 = 72.;
const TAG_MODAL_W: f32 = 440.;
/// 内容区宽于它时，页头的次要动作带文字。
const HEADER_LABELS_MIN_W: f32 = 760.;
const SEARCH_W: f32 = 220.;
/// 列表里状态一列的宽度。
const STATUS_W: f32 = 112.;
/// 行尾操作一列的宽度：“打开”与“连接”字数不同，不能带着状态列左右挪。
const ROW_ACTIONS_W: f32 = 132.;
/// 标签可选的色调：与 `parse_tone` 一一对应。
pub(super) const TONES: [&str; 5] = ["dev", "test", "prod", "info", "local"];

/// 列表、看板和详情共享状态。失败时显示具体类别，较长的英文标签可悬停查看。
fn launcher_status(status: LinkStatus, dot: gpui_kit::Hsla, label: SharedString, p: &Palette) -> AnyElement {
    div()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(Space::XS))
        .text_size(px(TypeScale::XS))
        .whitespace_nowrap()
        .text_color(match status {
            LinkStatus::Failed => p.danger,
            LinkStatus::Connected => p.ok,
            LinkStatus::Connecting => p.warn,
            LinkStatus::Disconnected => p.text_faint,
        })
        .child(kit::status_dot(dot))
        .child(div().min_w_0().truncate().child(label))
        .into_any_element()
}

/// 与对象树使用相同的浏览器规格，避免给 Redis 或 MongoDB 打开 SQL 编辑器。
fn launcher_workspace(row: &ConnectionRecord) -> (IconName, &'static str, String) {
    if let Some(browser) = super::chrome::browser_command(row) {
        (browser.icon, browser.label, browser.command)
    } else {
        (IconName::SquareTerminal, "conn.page.newQuery", format!("connection-query:{}", row.saved.id))
    }
}

fn card_columns(available: f32) -> usize {
    (((available + Space::LG) / (CARD_MIN_W + Space::LG)).floor() as usize).max(1)
}

fn detail_width(content: f32) -> f32 {
    if content >= DETAIL_FULL_FROM { DETAIL_W } else { DETAIL_NARROW_W }
}

impl super::model::WorkbenchModel {
    fn conn_detail_beside(&self) -> bool {
        self.layout().content_width as f32 >= DETAIL_MIN_WIDTH
    }

    /// 详情正展开在列表下方。
    pub(super) fn conn_detail_below(&self) -> bool {
        self.shell.page == crate::app::AppPage::Connections && self.conn_detail_open && !self.conn_detail_beside() && self.connections.selected.is_some()
    }

    /// 筛选后，详情与回车操作都指向当前可见项。已打开的菜单和确认框必须保留原目标。
    fn sync_launcher_selection(&mut self) {
        if self.has_blocking_dialog() || self.menu.is_some() || self.group_prompt.is_some() {
            return;
        }
        let visible = self.connections.launcher_all();
        if !visible.iter().any(|row| Some(row.saved.id.as_str()) == self.connections.selected.as_deref()) {
            self.connections.selected = visible.first().map(|row| row.saved.id.clone());
        }
    }
}

impl Workbench {
    pub(super) fn connections_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if let Some(message) = self.model.bundle_unlock {
            return self.bundle_unlock_page(message, window, cx);
        }
        if !matches!(self.model.profile_import, super::conn_import::ImportState::Idle | super::conn_import::ImportState::Picking) {
            return self.import_profiles_page(window, cx);
        }
        let p = Palette::of(cx);
        let wide = self.model.conn_detail_beside();
        self.model.sync_launcher_selection();
        let below = self.model.conn_detail_below();
        let detail_target = self.model.connections.selected.as_ref().filter(|_| wide || below);
        if self.conn_detail_target.as_ref() != detail_target {
            // 切换连接后先显示新目标的身份和失败原因，避免沿用上个连接底部的操作区。
            self.conn_detail_target = detail_target.cloned();
            self.conn_detail_scroll.set_offset(Default::default());
        }
        let detail = self.conn_detail_target.is_some().then(|| self.connection_detail_panel(below, &p, window, cx));
        div()
            .id("connections-page")
            .role(gpui_kit::Role::Group)
            .aria_label(self.t("connections.page.title"))
            .test_support()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(self.launcher_header(window, cx))
            .child(div().flex_1().min_h_0().flex().when(below, |this| this.flex_col()).child(self.launcher_body(wide, window, cx)).children(detail))
            .into_any_element()
    }

    /// 页头放标题、数量与主操作；其下一行是搜索、引擎筛选、标签筛选与视图切换。
    pub(super) fn launcher_header(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = Palette::of(cx);
        let m = self.metrics();
        let filter = self.input_for(DraftField::Filter, &self.model.text("ui.conn.search"), false, window, cx);
        let visible = self.model.connections.filtered();
        let shown = visible.len();
        let connected = visible.iter().filter(|row| self.model.connections.row_status(&row.saved.id) == LinkStatus::Connected).count();
        let total = self.model.connections.rows.len();
        let engine = self
            .model
            .connections
            .filter_engine
            .map(|engine| kit::engine_label(engine.as_str()).to_owned())
            .unwrap_or_else(|| self.model.text("connections.filter.engine"));
        let engine_open = self.model.conn_filter_menu == Some(super::model::ConnFilterMenu::Engine);
        let filtering = self.model.connections.filter_engine.is_some()
            || !self.model.connections.filter_env.is_empty()
            || !self.model.connections.filter_text.trim().is_empty();
        let board_mode = self.model.conn_board_cards;
        let width = self.model.layout().content_width as f32;
        // 放得下时次要动作带文字；放不下时只留图标，名称在提示里。
        let labelled = width >= HEADER_LABELS_MIN_W;

        let focus = self.conn_launcher_focus.clone();
        let mut header = kit::PageHeader::new("conn-header", self.t("connections.page.title"))
            .width(width);
        if shown != total {
            header = header.badge(kit::pill(format!("{shown} / {total}"), p.accent_text, p.accent_soft));
        } else if connected > 0 && width >= HEADER_LABELS_MIN_W {
            let label = crate::i18n::fill(&self.model.text("conn.page.onlineCount"), &[("count", &connected.to_string())]);
            header = header.badge(launcher_status(LinkStatus::Connected, p.ok, label.into(), &p));
        }
        if !self.model.tabs.is_empty() {
            header = header.leading(kit::icon_button("conn-back", IconName::ArrowLeft, self.t("ui.page.backWorkspace"), act("back-workspace", cx)).small());
        }
        let mut secondary = vec![
            ("launcher-group-new", IconName::FolderPlus, "ui.group.new", "group-new"),
            ("launcher-open-file", IconName::FolderOpen, "shell.command.openFile", "open-file"),
        ];
        if total == 0 {
            secondary.push(("launcher-tags", IconName::Tag, "conn.page.manageTags", "tags-manage"));
        }
        for (id, icon, key, command) in secondary {
            header = if labelled {
                header.action(kit::tool_button(id, Some(icon), self.t(key), act(command, cx)))
            } else {
                header.action(kit::icon_button(id, icon, self.t(key), act(command, cx)).small())
            };
        }
        let header = header
            .action(self.transfer_dropdown("launcher-transfer-menu", labelled, true, &p, cx))
            .action(self.launcher_action("conn-new", IconName::Plus, self.t("common.newConnection"), Some(&focus), "conn-new-launcher", true, &p, cx));
        if total == 0 {
            return header.into_any_element();
        }

        let mut toolbar = kit::PageToolbar::new("conn-toolbar", self.t("connections.page.title"))
            .width(width)
            .start(div().w(px(SEARCH_W)).max_w_full().child(filter.prefix(kit::input_prefix(IconName::Search, 13., p.text_faint)).cleanable(true)))
            .start(self.filter_button("conn-filter-engine", IconName::Database, SharedString::from(engine), engine_open, "conn-filter-engine", &p, cx))
            .start(self.tag_chips(&p, cx));
        if filtering {
            toolbar = toolbar.start(kit::tool_button("conn-filter-clear", Some(IconName::X), self.t("connections.filter.clear"), act("conn-filter-clear", cx)));
        }
        if !self.model.conn_detail_beside() && shown > 0 {
            let open = self.model.conn_detail_open;
            toolbar = toolbar.end(
                kit::tool_button("launcher-show-detail", Some(IconName::Info), self.t(if open { "conn.page.hideDetail" } else { "conn.page.showDetail" }), act("conn-detail-toggle", cx)).focus_handle(&self.conn_detail_focus),
            );
        }
        let toolbar = toolbar.end(kit::segmented_sized(
            vec![
                ("conn-layout-list".into(), self.t("conn.page.layoutList"), !board_mode, kit::click(act("conn-layout-list", cx))),
                ("conn-layout-board".into(), self.t("conn.page.layoutBoard"), board_mode, kit::click(act("conn-layout-board", cx))),
            ],
            &p,
            m.control_h,
        ));
        div()
            .flex_none()
            .border_b_1()
            .border_color(p.line)
            .child(header)
            .child(div().pb(px(Space::XS)).child(toolbar))
            .into_any_element()
    }

    /// 标签条：全部 + 每个标签（带数量）+ 无标签。点一下按它筛选，再点回到全部。
    fn tag_chips(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let current = self.model.connections.filter_env.clone();
        let rows = &self.model.connections.rows;
        let count = |env: &str| rows.iter().filter(|row| super::chrome::env_key(&row.saved.env) == env).count();
        let mut chips: Vec<(String, SharedString, Option<String>, usize)> = vec![(String::new(), self.t("conn.page.allTags"), None, rows.len())];
        // 内置标签即使还没有本地自定义配置，也要能像表单中一样筛选。
        for env in super::conn_modal::env_ids(&self.model.env_tags) {
            let untagged = env == crate::connections::model::ENV_NONE;
            let label = if untagged { self.t("conn.page.noTag") } else { self.env_text(&env) };
            let tone = (!untagged).then(|| super::chrome::env_tone(&env, &self.model.env_tags).to_owned());
            let n = count(&env);
            chips.push((env, label, tone, n));
        }
        let mut bar = div().id("conn-tag-bar").flex().flex_wrap().items_center().gap(px(Space::SM));
        for (id, label, tone, n) in chips {
            let on = current == id;
            let command = if on || id.is_empty() { "conn-filter-env:".to_owned() } else { format!("conn-filter-env:{id}") };
            let dot = tone.as_deref().map(|tone| kit::env_colors(tone, p).0);
            let aria = SharedString::from(format!("{label} {n}"));
            let chip_id = SharedString::from(format!("conn-tag-{}", if id.is_empty() { "all" } else { &id }));
            // 没有连接在用的标签筛不出东西，不占位置；它仍在“管理标签”里。
            if n == 0 && !on && !id.is_empty() {
                continue;
            }
            bar = bar.child(kit::filter_chip(chip_id, label, Some(aria), dot, Some(n), on, p, act(command, cx)));
        }
        bar.child(kit::tool_button("conn-tag-manage", Some(IconName::Settings2), self.t("conn.page.manageTags"), act("tags-manage", cx)).xsmall()).into_any_element()
    }

    /// 统一的“导入 / 导出”下拉入口：收拢 RillSQL JSON、DBeaver、Navicat 与导出，避免顶栏按钮杂乱堆叠。
    fn transfer_dropdown(&self, id: &'static str, show_label: bool, include_export: bool, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let import_rill = self.model.text("conn.page.importRill");
        let import_dbeaver = self.model.text("connections.profile.entry");
        let import_navicat = self.model.text("connections.profile.navicat");
        let export_rill = self.model.text("conn.page.exportRill");
        let label = self.t("conn.page.transfer");
        let entity = cx.entity().downgrade();
        kit::menu_button(id)
            .tooltip(label.clone())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(Space::XS))
                    .child(kit::icon(IconName::Download, 13., p.text_muted))
                    .when(show_label, |this| this.child(label))
                    .child(kit::icon(IconName::ChevronDown, 12., p.text_faint)),
            )
            .dropdown_menu(move |mut menu, _, _| {
                const TRANSFER_MENU_MIN_W: f32 = 220.;
                menu = menu.min_w(px(TRANSFER_MENU_MIN_W));
                for (icon, text, cmd) in [
                    (IconName::Download, import_rill.clone(), "conn-import"),
                    (IconName::Database, import_dbeaver.clone(), "conn-import-dbeaver"),
                    (IconName::FileCode, import_navicat.clone(), "conn-import-navicat"),
                ] {
                    let ent = entity.clone();
                    menu = menu.item(
                        PopupMenuItem::element(move |_, cx| {
                            kit::popup_menu_row(Some(icon), text.clone(), None, false, &Palette::of(cx))
                        })
                        .on_click(move |_, _, cx| {
                            if let Some(ent) = ent.upgrade() {
                                ent.update(cx, |this, cx| this.perform(cmd, cx));
                            }
                        }),
                    );
                }
                if include_export {
                    let ent = entity.clone();
                    let exp = export_rill.clone();
                    menu = menu.separator().item(
                        PopupMenuItem::element(move |_, cx| {
                            kit::popup_menu_row(Some(IconName::Upload), exp.clone(), None, false, &Palette::of(cx))
                        })
                        .on_click(move |_, _, cx| {
                            if let Some(ent) = ent.upgrade() {
                                ent.update(cx, |this, cx| this.perform("conn-export", cx));
                            }
                        }),
                    );
                }
                menu
            })
            .into_any_element()
    }

    /// 列表/看板：失败重试条 → 最近 → 分组 / 未分组。只有这一块滚动。
    pub(super) fn launcher_body(&mut self, wide: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = Palette::of(cx);
        let m = self.metrics();
        let all: Vec<ConnectionRecord> = self.model.connections.launcher_all().into_iter().cloned().collect();
        let recent: Vec<ConnectionRecord> = self.model.connections.launcher_recent(5).into_iter().cloned().collect();
        let filtering = !self.model.connections.filter_text.trim().is_empty()
            || self.model.connections.filter_engine.is_some()
            || !self.model.connections.filter_env.is_empty();
        let cards = self.model.conn_board_cards;
        let content_w = self.model.layout().content_width as f32;
        let list_w = content_w - if wide { detail_width(content_w) } else { Space::ZERO };
        let page_pad = m.page_pad_for(content_w);
        let mut body = div()
            .id("launcher-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .scroll_area_y()
            .scroll_handle(&self.launcher_scroll)
            .px(px(if cards { page_pad } else { page_pad - Space::MD }))
            .pt(px(Space::SM))
            .pb(px(m.page_pad_y))
            .gap(px(if cards { Space::LG } else { Space::XXS }));
        let mut child_count = 0usize;
        let mut selected_child: Option<usize> = None;
        match self.model.connections.list_state() {
            ListState::Loading => {
                self.model.launcher_reveal = false;
                let spinner = self.spinners.element("launcher-loading", gpui_kit::component::Size::Small, Some(p.accent), cx);
                return body
                    .child(div().id("launcher-loading").test_support().p(px(Space::LG)).child(crate::ui::loading::inline_loading(spinner, self.t("connections.list.loading"), &m, &p)))
                    .into_any_element();
            }
            ListState::Failed => {
                self.model.launcher_reveal = false;
                let reason = self.model.connections.list_failure.clone().unwrap_or_default();
                let retry = kit::secondary_button("launcher-list-retry", Some(IconName::RefreshCw), self.t("common.retry"), act("conn-refresh", cx));
                return body
                    .child(div().id("launcher-list-failed").test_support().child(kit::error_state_with_action(self.t("connections.list.failed"), SharedString::from(reason), retry, &p)))
                    .into_any_element();
            }
            ListState::Empty | ListState::Rows => {}
        }
        if self.model.connections.rows.is_empty() {
            self.model.launcher_reveal = false;
            return body
                .child(
                    div()
                        .mx(px(Space::MD))
                        .mt(px(Space::MD))
                        .p(px(Space::LG))
                        .bg(p.zebra)
                        .rounded(px(Radius::PANEL))
                        .child(kit::empty_state_with_action(
                            IconName::Database,
                            self.t("ui.explorer.empty"),
                            self.t("connections.page.emptyFirstHint"),
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(Space::SM))
                                .child(kit::secondary_button("launcher-empty-new", Some(IconName::Plus), self.t("common.newConnection"), act("conn-new-launcher", cx)))
                                .child(self.transfer_dropdown("launcher-empty-import", true, false, &p, cx)),
                            &p,
                        )),
                )
                .into_any_element();
        }
        if let Some(retry) = self.model.connect_retry.clone() {
            let name = self
                .model
                .connections
                .rows
                .iter()
                .find(|row| row.saved.id == retry.connection_id)
                .map(|row| row.saved.name.clone());
            let exists = name.is_some();
            let name = name.unwrap_or_else(|| self.model.text("connections.retry.missing"));
            body = body.child(
                div()
                    .id("launcher-connect-retry")
                    .test_support()
                    .mx(px(if cards { Space::ZERO } else { Space::MD }))
                    .mb(px(6.))
                    .px(px(10.))
                    .py(px(7.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .rounded(px(Radius::PANEL))
                    .bg(p.danger_soft)
                    .child(kit::icon(IconName::CircleAlert, 13., p.danger))
                    .child({
                        let reason = self.model.connections.failures.get(&retry.connection_id).cloned().unwrap_or_default();
                        let head = reason.lines().next().unwrap_or_default().to_owned();
                        // 右侧详情已经完整写着原因时，这里只报是哪条连接失败。
                        let explained = (wide || self.model.conn_detail_below()) && self.model.connections.selected.as_deref() == Some(retry.connection_id.as_str());
                        let label = if head.is_empty() || explained {
                            format!("{} · {name}", self.model.text("connections.status.error"))
                        } else {
                            format!("{} · {name}: {head}", self.model.text("connections.status.error"))
                        };
                        div()
                            .id("launcher-connect-retry-text")
                            .test_support()
                            .aria_label(SharedString::from(label.clone()))
                            .when(!reason.is_empty(), |this| this.tooltip_text(SharedString::from(reason.clone())))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(TypeScale::SM))
                            .text_color(p.danger)
                            .child(SharedString::from(label))
                    })
                    .when(exists && !wide && !self.model.conn_detail_below(), |this| {
                        let reveal = format!("conn-detail-show:{}", retry.connection_id);
                        let hidden = !all.iter().any(|row| row.saved.id == retry.connection_id);
                        this.child(kit::tool_button("launcher-connect-retry-detail", None, self.t("conn.page.showReason"), cx.listener(move |this, _: &ClickEvent, _, cx| {
                            if hidden {
                                this.perform("conn-filter-clear", cx);
                            }
                            this.perform(&reveal, cx);
                        })))
                    })
                    .when(exists, |this| this.child(kit::tool_button("launcher-connect-retry-action", Some(IconName::RefreshCw), self.t("common.retry"), act("conn-retry", cx))))
                    .child(kit::icon_button("launcher-connect-retry-dismiss", IconName::X, self.t("common.close"), act("conn-retry-dismiss", cx)).xsmall()),
            );
            child_count += 1;
        }
        if self.model.shell.page == crate::app::AppPage::Connections {
            if let Some(prompt) = self.group_prompt_panel(window, cx) {
                body = body.child(div().mb(px(6.)).child(prompt));
                child_count += 1;
            }
        }
        if all.is_empty() {
            self.model.launcher_reveal = false;
            return body
                .child(kit::no_match_state_with_action(
                    IconName::Search,
                    self.t("connections.filter.noMatch"),
                    self.t("connections.filter.noMatchHint"),
                    kit::secondary_button("launcher-clear-filter", Some(IconName::X), self.t("connections.filter.clear"), act("conn-filter-clear", cx)),
                    &p,
                ))
                .into_any_element();
        }
        // 表头与数据行共用宽度计算，窄窗口改为两行且不额外占用表头。
        if !cards && list_w >= ROW_SINGLE_MIN_W {
            body = body.child(
                div()
                    .id("conn-list-columns")
                    .test_support()
                    .flex_none()
                    .h(px(m.control_h))
                    .px(px(Space::MD))
                    .flex()
                    .items_center()
                    .gap(px(Space::LG))
                    .text_size(px(TypeScale::XS))
                    .text_color(p.text_faint)
                    .child(div().flex_none().w(px(kit::HitArea::INLINE)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .gap(px(Space::LG))
                            .child(div().w(gpui_kit::relative(0.42)).flex_none().child(self.t("ui.conn.name")))
                            .child(div().flex_1().min_w_0().truncate().child(self.t("connections.page.destination"))),
                    )
                    .child(div().flex_none().w(px(STATUS_W)).child(self.t("connections.page.status")))
                    .child(div().flex_none().w(px(ROW_ACTIONS_W))),
            );
            child_count += 1;
        }
        let per_line = if cards { card_columns(list_w - page_pad * 2.) } else { 1 };
        let show_recent = !recent.is_empty() && !filtering && all.len() > recent.len() + 2;
        if show_recent {
            body = body.child(div().px(px(if cards { Space::ZERO } else { Space::MD })).child(super::chrome::section_label(self.t("connections.launcher.recent"), &p)));
            child_count += 1;
            for line in recent.chunks(per_line) {
                body = body.child(self.launcher_line(line, per_line, list_w, &p, cx, "recent"));
                child_count += 1;
            }
        }
        let layout = self.model.group_layout();
        let shown = |id: &str| all.iter().find(|row| row.saved.id == id).cloned();
        if show_recent && layout.groups.is_empty() {
            body = body.child(div().px(px(if cards { Space::ZERO } else { Space::MD })).child(super::chrome::section_label(self.t("connections.launcher.all"), &p)));
            child_count += 1;
        }
        for (group, members) in &layout.groups {
            let rows: Vec<ConnectionRecord> = members.iter().filter_map(|id| shown(id)).collect();
            if filtering && rows.is_empty() {
                continue;
            }
            let expanded = filtering || !group.collapsed;
            body = body.child(self.launcher_group_row(&group.id, &group.name, rows.len(), expanded, &p, cx));
            child_count += 1;
            if !expanded {
                continue;
            }
            if rows.is_empty() {
                let empty_group_id = group.id.clone();
                let drop_group_id = group.id.clone();
                let drop_soft = p.accent_soft;
                let drop_border = p.accent;
                let entity = cx.entity().downgrade();
                body = body.child(
                    div()
                        .id(SharedString::from(format!("launcher-group-empty-{}", group.id)))
                        .test_support()
                        .ml(px(Space::XL))
                        .px(px(Space::LG))
                        .py(px(Space::SM))
                        .max_w(px(520.))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(Space::MD))
                        .rounded(px(Radius::CONTROL))
                        .border_1()
                        .border_dashed()
                        .border_color(p.line)
                        .drag_over::<super::explorer::ConnectionDrag>(move |style, _, _, _| style.bg(drop_soft).border_color(drop_border))
                        .on_drop::<super::explorer::ConnectionDrag>(move |drag, _, cx| {
                            let connection = drag.connection.clone();
                            let gid = drop_group_id.clone();
                            if let Some(entity) = entity.upgrade() {
                                entity.update(cx, |this, cx| {
                                    this.model.assign_connection_group(&connection, Some(&gid));
                                    cx.notify();
                                });
                            }
                        })
                        .child(div().flex_1().min_w(px(180.)).text_size(px(TypeScale::XS)).text_color(p.text_muted).child(self.t("conn.page.emptyGroupDrop")))
                        .child(
                            kit::tool_button(
                                SharedString::from(format!("launcher-group-empty-add-{}", group.id)),
                                Some(IconName::Plus),
                                self.t("conn.page.newInGroup"),
                                act(format!("conn-new-in-group:{empty_group_id}"), cx),
                            )
                            .xsmall(),
                        ),
                );
                child_count += 1;
            } else {
                for line in rows.chunks(per_line) {
                    if line.iter().any(|row| self.model.connections.selected.as_deref() == Some(row.saved.id.as_str())) {
                        selected_child = Some(child_count);
                    }
                    body = body.child(self.launcher_line(line, per_line, list_w, &p, cx, "all"));
                    child_count += 1;
                }
            }
        }
        let ungrouped: Vec<ConnectionRecord> = if layout.groups.is_empty() {
            all
        } else {
            layout.ungrouped.iter().filter_map(|id| shown(id)).collect()
        };
        if !layout.groups.is_empty() && !ungrouped.is_empty() {
            let drop_soft = p.accent_soft;
            let entity = cx.entity().downgrade();
            body = body.child(
                div()
                    .id("launcher-ungrouped-drop")
                    .test_support()
                    .mt(px(4.))
                    .px(px(if cards { 4. } else { 6. }))
                    .py(px(2.))
                    .rounded(px(Radius::CONTROL))
                    .drag_over::<super::explorer::ConnectionDrag>(move |style, _, _, _| style.bg(drop_soft))
                    .on_drop::<super::explorer::ConnectionDrag>(move |drag, _, cx| {
                        let connection = drag.connection.clone();
                        if let Some(entity) = entity.upgrade() {
                            entity.update(cx, |this, cx| {
                                this.model.assign_connection_group(&connection, None);
                                cx.notify();
                            });
                        }
                    })
                    .child(super::chrome::section_label(self.t("connections.group.ungrouped"), &p)),
            );
            child_count += 1;
        }
        for line in ungrouped.chunks(per_line) {
            if line.iter().any(|row| self.model.connections.selected.as_deref() == Some(row.saved.id.as_str())) {
                selected_child = Some(child_count);
            }
            body = body.child(self.launcher_line(line, per_line, list_w, &p, cx, "all"));
            child_count += 1;
        }
        if std::mem::take(&mut self.model.launcher_reveal) {
            if let Some(child_ix) = selected_child {
                self.launcher_scroll.scroll_to_item(child_ix);
            }
        }
        body.into_any_element()
    }

    /// 每排卡片都是滚动区的直接子项，按 End 可以滚到最后一张卡片。
    fn launcher_line(&mut self, rows: &[ConnectionRecord], columns: usize, list_w: f32, p: &Palette, cx: &mut Context<Self>, prefix: &'static str) -> AnyElement {
        if !self.model.conn_board_cards {
            return self.launcher_row(&rows[0], list_w, p, cx, prefix);
        }
        let mut line = div().flex_none().w_full().flex().gap(px(Space::LG));
        for row in rows {
            // 分配列宽的容器不带内边距，空列和带边框的卡片才能分到相同宽度。
            line = line.child(div().flex_1().min_w_0().flex().child(self.launcher_card(row, p, cx, prefix)));
        }
        // 最后一排不足时，卡片仍与上面的列对齐。
        for _ in rows.len()..columns {
            line = line.child(div().flex_1().min_w_0());
        }
        line.into_any_element()
    }

    /// 隐藏的长名称和环境在提示与读屏名称里保留，地址只带主机、库名与账号。
    fn launcher_descriptions(&self, row: &ConnectionRecord, state_key: &str) -> (String, String) {
        let saved = &row.saved;
        let mut labels = vec![saved.name.clone(), kit::engine_label(saved.engine.as_str()).to_owned()];
        if super::chrome::env_shown(&saved.env) {
            labels.push(self.env_text(&saved.env).to_string());
        }
        if saved.read_only {
            labels.push(self.model.text("ui.readonly.tag"));
        }
        labels.push(self.model.text(state_key));
        let label = labels.join(" · ");
        let hint = format!("{label}\n{}", connection_detail(row));
        (label, hint)
    }

    /// 连接看板卡片：引擎徽标、环境、在线状态、等宽地址、SSH/TLS 标识与一键直达操作。
    fn launcher_card(&mut self, row: &ConnectionRecord, p: &Palette, cx: &mut Context<Self>, prefix: &'static str) -> AnyElement {
        let id = row.saved.id.clone();
        let status = self.model.connections.row_status(&id);
        let (dot, state_key) = status_parts(self.model.connections.connection_health(&id), p);
        let shown_detail = match row.saved.file_path.as_deref() {
            Some(path) if !path.is_empty() => short_path(path),
            _ => connection_detail(row),
        };
        let selected = self.model.connections.selected.as_deref() == Some(id.as_str());
        let (label, aware) = self.launcher_descriptions(row, state_key);
        let row_id = if prefix == "all" { format!("conn-row-{id}") } else { format!("launcher-{prefix}-{id}") };
        let group = SharedString::from(format!("conn-card-group-{prefix}-{id}"));
        let (select_id, menu_id, open_id, edit_id, more_id) =
            (id.clone(), id.clone(), id.clone(), id.clone(), id.clone());
        let connected = status == LinkStatus::Connected;
        let open_label = if connected { "conn.page.open" } else { "connections.page.connect" };
        let has_ssh = row.saved.ssh.is_some();
        let has_tls = row.saved.tls.as_ref().is_some_and(|tls| tls.mode != TlsMode::Off);

        let status_badge = launcher_status(status, dot, self.t(state_key), p);

        let (icon, key, command) = launcher_workspace(row);
        let secondary_btn = kit::tool_button(
            SharedString::from(format!("launcher-query-{prefix}-{id}")),
            Some(icon),
            self.t(key),
            act(command, cx),
        )
        .xsmall();

        let actions = div()
            .pt(px(Space::MD))
            .border_t_1()
            .border_color(p.line)
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(Space::XS))
            .child(
                kit::subtle_button(
                    SharedString::from(format!("launcher-open-{prefix}-{id}")),
                    Some(if connected { IconName::SquareArrowOutUpRight } else { IconName::Plug }),
                    self.model.text(open_label),
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.perform(&format!("connection:{open_id}"), cx);
                    }),
                )
                .xsmall(),
            )
            .child(secondary_btn)
            .child(div().flex_1())
            .child(
                kit::row_actions(group.clone(), selected)
                    .child(
                        kit::icon_button(
                            SharedString::from(format!("launcher-edit-{prefix}-{id}")),
                            IconName::Pencil,
                            self.model.text("conn.page.edit"),
                            cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.perform(&format!("connection-edit:{edit_id}"), cx);
                            }),
                        )
                        .xsmall(),
                    )
                    .child(
                        kit::icon_button(
                            SharedString::from(format!("launcher-more-{prefix}-{id}")),
                            IconName::Ellipsis,
                            self.model.text("conn.page.more"),
                            cx.listener(move |this, event: &ClickEvent, _, cx| {
                                this.menu_at = event.position();
                                this.model.connections.selected = Some(more_id.clone());
                                this.perform("menu-connection", cx);
                            }),
                        )
                        .xsmall(),
                    ),
            );

        kit::row_states(div().id(SharedString::from(row_id)), p)
            .test_support()
            .group(group)
            .role(gpui_kit::Role::ListItem)
            .aria_label(SharedString::from(label))
            .aria_selected(selected)
            .aria_description(SharedString::from(aware.clone()))
            .when(self.model.menu.is_none(), |this| this.tooltip_text(SharedString::from(aware)))
            .relative()
            .overflow_hidden()
            .flex_1()
            .min_w_0()
            .p(px(Space::LG))
            .flex()
            .flex_col()
            .gap(px(Space::MD))
            .rounded(px(Radius::PANEL))
            .border_1()
            .when(selected, |this| this.bg(p.accent_soft).border_color(p.accent.opacity(0.65)))
            .when(!selected, |this| this.bg(p.raised).border_color(p.line).hover(|style| style.bg(p.zebra).border_color(p.line_strong)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(Space::MD))
                    .child(kit::engine_badge(row.saved.engine.as_str(), kit::HitArea::RAIL))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(px(Space::XXS))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(Space::SM))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(TypeScale::MD))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(SharedString::from(row.saved.name.clone())),
                                    )
                                    .children(self.read_only_row_marker(&format!("launcher-readonly-{prefix}-{id}"), row.saved.read_only, p))
                                    .children(self.env_pill(&row.saved.env, p)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(Space::MD))
                                    .child(kit::inline_label(kit::engine_label(row.saved.engine.as_str()), p.text_muted))
                                    .child(status_badge),
                            ),
                    ),
            )
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(Space::SM))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_size(px(TypeScale::XS))
                            .text_color(p.text_muted)
                            .child(SharedString::from(shown_detail)),
                    )
                    .when(has_ssh, |this| this.child(kit::pill("SSH", p.text_muted, p.badge)))
                    .when(has_tls, |this| this.child(kit::pill("TLS", p.text_muted, p.badge))),
            )
            .child(actions)
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    this.menu_at = event.position;
                    this.model.connections.selected = Some(menu_id.clone());
                    this.perform("menu-connection", cx);
                }),
            )
            .on_drag(
                super::explorer::ConnectionDrag { connection: id.clone() },
                |_, _, _, cx| cx.new(|_| super::chrome::ConnectionDragGhost),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                this.model.connections.selected = Some(select_id.clone());
                if event.click_count() >= 2 {
                    this.perform(&format!("connection:{select_id}"), cx);
                } else {
                    cx.notify();
                }
            }))
            .into_any_element()
    }

    /// 一行：徽标 / 名称与标签 / 地址 / 状态；悬停或选中时出现“打开”和“更多”。双击打开。
    fn launcher_row(&mut self, row: &ConnectionRecord, list_w: f32, p: &Palette, cx: &mut Context<Self>, prefix: &'static str) -> AnyElement {
        let m = self.metrics();
        let id = row.saved.id.clone();
        let status = self.model.connections.row_status(&id);
        let (dot, state_key) = status_parts(self.model.connections.connection_health(&id), p);
        let shown_detail = match row.saved.file_path.as_deref() {
            Some(path) if !path.is_empty() => short_path(path),
            _ => connection_detail(row),
        };
        let selected = self.model.connections.selected.as_deref() == Some(id.as_str());
        let (label, aware) = self.launcher_descriptions(row, state_key);
        let row_id = if prefix == "all" { format!("conn-row-{id}") } else { format!("launcher-{prefix}-{id}") };
        let group = SharedString::from(format!("conn-row-group-{prefix}-{id}"));
        let (select_id, menu_id, open_id, more_id) = (id.clone(), id.clone(), id.clone(), id.clone());
        let connected = status == LinkStatus::Connected;
        let open_label = if connected { "conn.page.open" } else { "connections.page.connect" };
        // 一行放得下就不换行：同样的高度能多看一倍连接。
        let single = list_w >= ROW_SINGLE_MIN_W;
        let (workspace_icon, workspace_key, workspace_command) = launcher_workspace(row);
        let action_suffix = if prefix == "all" { id.clone() } else { format!("{prefix}-{id}") };
        let open_action_id = SharedString::from(format!("launcher-open-{action_suffix}"));
        let open_icon = if connected { IconName::SquareArrowOutUpRight } else { IconName::Plug };
        let on_open = act(format!("connection:{open_id}"), cx);
        let (open, actions_width) = if list_w >= ROW_ACTION_LABEL_MIN_W {
            let open = kit::tool_button(open_action_id, Some(open_icon), self.t(open_label), on_open).xsmall().into_any_element();
            (open, if single { ROW_ACTIONS_W } else { ROW_ACTIONS_W - kit::HitArea::CONTROL })
        } else {
            let open = kit::icon_button(open_action_id, open_icon, self.t(open_label), on_open).xsmall().into_any_element();
            (open, kit::HitArea::INLINE * 2. + Space::XXS)
        };
        let actions = kit::row_actions(group.clone(), selected)
            .child(open)
            .when(single, |this| this.child(
                kit::icon_button(SharedString::from(format!("launcher-query-{prefix}-{id}")), workspace_icon, self.t(workspace_key), act(workspace_command, cx)).xsmall(),
            ))
            .child(
                kit::icon_button(SharedString::from(format!("launcher-more-{action_suffix}")), IconName::Ellipsis, self.model.text("conn.page.more"), cx.listener(move |this, event: &ClickEvent, _, cx| {
                    this.menu_at = event.position();
                    this.model.connections.selected = Some(more_id.clone());
                    this.perform("menu-connection", cx);
                }))
                .xsmall(),
            );
        kit::row_states(div().id(SharedString::from(row_id)), p)
            .test_support()
            .group(group)
            .role(gpui_kit::Role::ListItem)
            .aria_label(SharedString::from(label))
            .aria_selected(selected)
            .aria_description(SharedString::from(aware.clone()))
            .when(self.model.menu.is_none(), |this| this.tooltip_text(SharedString::from(aware)))
            .flex_none()
            .h(px(if single { m.row_h + Space::MD } else { m.row_h * 2. }))
            .px(px(Space::MD))
            .flex()
            .items_center()
            .gap(px(if single { Space::LG } else { Space::SM }))
            .rounded(px(Radius::CONTROL))
            .when(selected, |this| this.bg(p.accent_soft))
            .when(!selected, |this| this.hover(|style| style.bg(p.hover)))
            .child(kit::engine_badge(row.saved.engine.as_str(), if single { kit::HitArea::INLINE } else { kit::HitArea::CONTROL }))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .when(single, |this| this.items_center().gap(px(Space::LG)))
                    .when(!single, |this| this.flex_col().gap(px(Space::XXS)))
                    .child(
                        div()
                            .min_w_0()
                            .when(single, |this| this.w(gpui_kit::relative(0.42)).flex_none())
                            .flex()
                            .items_center()
                            .gap(px(Space::SM))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_shrink(1.)
                                    .truncate()
                                    .text_size(px(TypeScale::MD))
                                    .font_weight(if selected { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                                    .text_color(if selected { p.accent_text } else { p.text })
                                    .child(SharedString::from(row.saved.name.clone())),
                            )
                            .children(self.read_only_row_marker(&format!("launcher-readonly-{prefix}-{id}"), row.saved.read_only, p))
                            .children(self.env_pill(&row.saved.env, p)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .when(single, |this| this.flex_1())
                            .truncate()
                            .text_size(px(TypeScale::SM))
                            .when(!single, |this| this.text_size(px(TypeScale::XS)))
                            .text_color(p.text_muted)
                            .child(SharedString::from(shown_detail)),
                    ),
            )
            // 状态占固定宽度：各行的地址与状态上下对齐，不随文字长短左右挪。
            .child(div().flex_none().w(px(STATUS_W)).child(launcher_status(status, dot, self.t(state_key), p)))
            .child(div().flex_none().w(px(actions_width)).flex().justify_end().child(actions))
            .on_mouse_down(MouseButton::Right, cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.menu_at = event.position;
                this.model.connections.selected = Some(menu_id.clone());
                this.perform("menu-connection", cx);
            }))
            .on_drag(
                super::explorer::ConnectionDrag { connection: id.clone() },
                |_, _, _, cx| cx.new(|_| super::chrome::ConnectionDragGhost),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                this.model.connections.selected = Some(select_id.clone());
                if event.click_count() >= 2 {
                    this.perform(&format!("connection:{select_id}"), cx);
                } else {
                    cx.notify();
                }
            }))
            .into_any_element()
    }

    /// 详情栏：所选连接的身份、状态（含失败原因与一键重试）、常用操作、分组切换与配置摘要。
    /// `below` 时展开在列表下方，内容相同，多一个收起按钮。
    fn connection_detail_panel(&mut self, below: bool, p: &Palette, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let panel = div().id("conn-detail").test_support().flex_none().border_color(p.line).bg(p.zebra);
        let panel = if below {
            panel.w_full().h(gpui_kit::relative(DETAIL_BELOW_RATIO)).border_t_1()
        } else {
            panel.w(px(detail_width(self.model.layout().content_width as f32))).h_full().border_l_1()
        };
        let mut panel = panel.scroll_area_y().scroll_handle(&self.conn_detail_scroll);
        let Some(row) = self.model.connections.selected.as_ref().and_then(|id| self.model.connections.rows.iter().find(|row| &row.saved.id == id)).cloned() else {
            return panel.child(div().p(px(Space::XL)).text_size(px(TypeScale::SM)).text_color(p.text_faint).child(self.t("conn.page.pickHint"))).into_any_element();
        };
        let id = row.saved.id.clone();
        let saved = &row.saved;
        let status = self.model.connections.row_status(&id);
        let (dot, state_key) = status_parts(self.model.connections.connection_health(&id), p);
        let connected = status == LinkStatus::Connected;
        let failed = status == LinkStatus::Failed;
        let failure_text = failed.then(|| self.model.connections.failures.get(&id).cloned()).flatten().filter(|s| !s.trim().is_empty());
        let open_id = id.clone();
        let primary = if connected {
            kit::subtle_button("conn-detail-open", Some(IconName::SquareArrowOutUpRight), self.t("conn.page.open"), cx.listener(move |this, _: &ClickEvent, _, cx| this.perform(&format!("connection:{open_id}"), cx)))
        } else {
            kit::subtle_button("conn-detail-open", Some(IconName::Plug), self.t("connections.page.connect"), cx.listener(move |this, _: &ClickEvent, _, cx| this.perform(&format!("connection:{open_id}"), cx)))
        };
        let (icon, key, command) = launcher_workspace(&row);
        let secondary_action = kit::secondary_button("conn-detail-query", Some(icon), self.t(key), act(command, cx)).small();
        let actions = div().flex().flex_wrap().gap(px(Space::SM)).child(primary.small()).child(secondary_action);
        let tools = div()
            .mx(px(-Space::MD))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(Space::XXS))
            .child(kit::tool_button("conn-detail-edit", Some(IconName::Pencil), self.t("conn.page.edit"), act("conn-edit", cx)).xsmall())
            .child(kit::tool_button("conn-detail-test", Some(IconName::Zap), self.t("conn.page.test"), act("conn-test", cx)).xsmall())
            .child(kit::tool_button("conn-detail-duplicate", Some(IconName::Copy), self.t("conn.page.duplicate"), act("conn-duplicate", cx)).xsmall());

        let failure_callout = failure_text.map(|reason| {
            let retry_id = id.clone();
            let copied = reason.clone();
            div()
                .id("conn-detail-failure")
                .test_support()
                .p(px(Space::MD))
                .rounded(px(Radius::CONTROL))
                .bg(p.danger_soft)
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(6.))
                        .child(div().pt(px(1.)).flex_none().child(kit::icon(IconName::CircleAlert, 13., p.danger)))
                        .child(
                            div()
                                .id("conn-detail-failure-scroll")
                                .flex_1()
                                .min_w_0()
                                .max_h(px(160.))
                                .scroll_area_y()
                                .text_size(px(TypeScale::SM))
                                .text_color(p.danger)
                                .child(
                                    div()
                                        .id("conn-detail-failure-text")
                                        .test_support()
                                        .aria_label(SharedString::from(reason.clone()))
                                        .child(SharedString::from(reason)),
                                ),
                        )
                        .child(
                            kit::icon_button("conn-detail-failure-copy", IconName::Copy, self.t("query.error.copy"), move |_, _, cx| {
                                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(copied.clone()));
                            })
                            .xsmall(),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(4.))
                        .child(
                            kit::tool_button(
                                "conn-detail-retry",
                                Some(IconName::RefreshCw),
                                self.t("common.retry"),
                                cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.perform(&format!("connection:{retry_id}"), cx);
                                }),
                            )
                            .xsmall(),
                        )
                        .child(kit::tool_button("conn-detail-failure-edit", Some(IconName::Pencil), self.t("conn.page.edit"), act("conn-edit", cx)).xsmall()),
                )
        });

        let none = self.model.text("conn.page.none");
        let mut facts: Vec<(&str, String)> = Vec::new();
        match saved.file_path.as_deref() {
            Some(path) if !path.is_empty() => facts.push(("conn.page.file", path.to_owned())),
            _ => {
                let host = saved.host.clone().unwrap_or_default();
                let address = match saved.port {
                    Some(port) if !host.is_empty() => format!("{host}:{port}"),
                    _ => host,
                };
                facts.push(("conn.page.address", if address.is_empty() { none.clone() } else { address }));
                facts.push(("conn.page.database", saved.database.clone().filter(|value| !value.is_empty()).unwrap_or_else(|| none.clone())));
                facts.push(("conn.page.user", saved.username.clone().filter(|value| !value.is_empty()).unwrap_or_else(|| none.clone())));
                // 密码存在哪里：没存进钥匙串的连接每次运行第一次连接时会弹框要密码，这里先说清楚。
                facts.push(("conn.page.password", self.model.text(if saved.password_saved { "conn.page.passwordSaved" } else { "conn.page.passwordAsk" })));
                let tls = match saved.tls.as_ref().map(|tls| tls.mode) {
                    None | Some(TlsMode::Off) => "conn.page.tlsOff",
                    Some(TlsMode::Require) => "conn.page.tlsRequire",
                    Some(TlsMode::Verify) => "conn.page.tlsVerify",
                };
                facts.push(("conn.page.tls", self.model.text(tls)));
                facts.push(("conn.page.ssh", saved.ssh.as_ref().map(|ssh| format!("{}@{}:{}", ssh.username, ssh.host, ssh.port)).unwrap_or_else(|| none.clone())));
            }
        }
        let mut table = div()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(Space::MD))
            .pt(px(Space::LG))
            .border_t_1()
            .border_color(p.line);
        for (key, value) in facts {
            let has_value = value != none;
            // 地址、文件、库名、用户名、SSH 都是会被贴到别处的值：点一下就复制，技术值使用等宽字体。
            let copyable = has_value && matches!(key, "conn.page.database" | "conn.page.user" | "conn.page.ssh");
            let address = has_value && matches!(key, "conn.page.address" | "conn.page.file");
            let mono_fact = has_value && matches!(key, "conn.page.address" | "conn.page.file" | "conn.page.database" | "conn.page.user" | "conn.page.ssh");
            let value_cell: AnyElement = if copyable {
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .when(mono_fact, |this| this.font_family(cx.theme().mono_font_family.clone()).text_size(px(TypeScale::SM)))
                    .text_color(p.text)
                    .child(kit::copyable(
                        SharedString::from(format!("conn-fact-{key}")),
                        value.clone(),
                        SharedString::from(value.clone()),
                        crate::i18n::fill(&self.model.text("ui.copy.path"), &[("name", &value)]),
                        p,
                        window,
                        cx,
                    ))
                    .into_any_element()
            } else {
                div()
                    .id(SharedString::from(format!("conn-fact-{key}")))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(mono_fact, |this| this.font_family(cx.theme().mono_font_family.clone()).text_size(px(TypeScale::XS)))
                    .text_color(if has_value { p.text } else { p.text_faint })
                    .when(has_value, |this| this.tooltip_text(SharedString::from(value.clone())))
                    .child(SharedString::from(if key == "conn.page.file" { short_path(&value) } else { value }))
                    .into_any_element()
            };
            let value = div()
                .flex_1()
                .min_w_0()
                .min_h(px(kit::HitArea::INLINE))
                .flex()
                .items_center()
                .gap(px(Space::SM))
                .text_size(px(TypeScale::SM))
                .child(value_cell)
                .when(address, |this| {
                    this.child(kit::icon_button("conn-detail-copy-addr", IconName::Copy, self.t("conn.page.copyAddress"), act("conn-copy-address", cx)).xsmall())
                });
            // 路径、地址和安全配置值得独占一行，短字段并排显示以减少来回滚动。
            table = table.child(if address || matches!(key, "conn.page.password" | "conn.page.tls" | "conn.page.ssh") {
                kit::detail_field(self.t(key), div().w_full().flex().child(value), p)
            } else {
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(Space::MD))
                    .child(div().flex_none().w(px(FACT_LABEL_W)).text_size(px(TypeScale::XS)).text_color(p.text_muted).child(self.t(key)))
                    .child(value)
            });
        }

        let current_group_id = self.model.group_of(&id).map(str::to_owned);
        let group_name = current_group_id
            .as_deref()
            .and_then(|gid| self.model.groups.iter().find(|item| item.id == gid))
            .map(|g| g.name.clone())
            .unwrap_or_else(|| none.clone());
        let has_group = current_group_id.is_some();
        let groups_for_menu = self.model.groups.clone();
        let conn_for_group = id.clone();
        let move_out_label = self.model.text("ui.group.moveOut");
        let new_group_label = self.model.text("ui.group.new");
        let workbench_entity = cx.entity().downgrade();
        let group_action: AnyElement = if groups_for_menu.is_empty() {
            kit::tool_button("conn-detail-group", Some(IconName::FolderPlus), self.t("ui.group.new"), act("group-new", cx))
                .xsmall()
                .into_any_element()
        } else {
            let current_for_menu = current_group_id.clone();
            kit::inline_menu_button("conn-detail-group")
                .label(self.t("conn.page.changeGroup"))
                .dropdown_menu(move |mut menu, _, _| {
                    menu = menu.min_w(px(180.));
                    for grp in &groups_for_menu {
                        let gid = grp.id.clone();
                        let gname = grp.name.clone();
                        let selected = current_for_menu.as_deref() == Some(gid.as_str());
                        let cid = conn_for_group.clone();
                        let ent = workbench_entity.clone();
                        menu = menu.item(
                            PopupMenuItem::element(move |_, cx| {
                                kit::popup_menu_row(
                                    Some(if selected { IconName::Check } else { IconName::Folder }),
                                    gname.clone(),
                                    None,
                                    false,
                                    &Palette::of(cx),
                                )
                            })
                            .on_click(move |_, _, cx| {
                                if let Some(ent) = ent.upgrade() {
                                    ent.update(cx, |this, cx| {
                                        this.perform(&format!("group-assign:{cid}\u{1}{gid}"), cx);
                                    });
                                }
                            }),
                        );
                    }
                    if current_for_menu.is_some() {
                        let cid = conn_for_group.clone();
                        let out_text = move_out_label.clone();
                        let ent = workbench_entity.clone();
                        menu = menu.separator().item(
                            PopupMenuItem::element(move |_, cx| {
                                kit::popup_menu_row(Some(IconName::X), out_text.clone(), None, false, &Palette::of(cx))
                            })
                            .on_click(move |_, _, cx| {
                                if let Some(ent) = ent.upgrade() {
                                    ent.update(cx, |this, cx| {
                                        this.perform(&format!("group-assign:{cid}\u{1}"), cx);
                                    });
                                }
                            }),
                        );
                    }
                    let new_text = new_group_label.clone();
                    let ent = workbench_entity.clone();
                    menu = menu.separator().item(
                        PopupMenuItem::element(move |_, cx| {
                            kit::popup_menu_row(Some(IconName::FolderPlus), new_text.clone(), None, false, &Palette::of(cx))
                        })
                        .on_click(move |_, _, cx| {
                            if let Some(ent) = ent.upgrade() {
                                ent.update(cx, |this, cx| {
                                    this.perform("group-new", cx);
                                });
                            }
                        }),
                    );
                    menu
                })
                .into_any_element()
        };
        let line = || div().w_full().min_w_0().min_h(px(kit::HitArea::INLINE)).flex().items_center().gap(px(Space::SM)).text_size(px(TypeScale::SM));
        let mut organization = div()
            .flex()
            .flex_col()
            .gap(px(Space::MD))
            .pt(px(Space::LG))
            .border_t_1()
            .border_color(p.line)
            .child(kit::detail_field(
                self.t("conn.page.group"),
                line()
                    .child(
                        div()
                            .id("conn-fact-conn.page.group")
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(if has_group { p.text } else { p.text_faint })
                            .child(SharedString::from(group_name)),
                    )
                    .child(group_action),
                p,
            ));
        let tag = match self.env_pill(&saved.env, p) {
            Some(tag) => tag,
            None => div().text_color(p.text_faint).child(none.clone()).into_any_element(),
        };
        organization = organization.child(kit::detail_field(
            self.t("conn.page.tag"),
            line().child(tag).child(div().flex_1()).child(kit::tool_button("conn-detail-tags", None, self.t("conn.page.manageTags"), act("tags-manage", cx)).xsmall()),
            p,
        ));

        panel = panel.child(
            div()
                .px(px(Space::XL))
                .pt(px(Space::LG))
                .pb(px(Space::XL))
                .flex()
                .flex_col()
                .gap(px(Space::LG))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(Space::MD))
                        .child(kit::engine_badge(saved.engine.as_str(), kit::HitArea::RAIL))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(Space::XXS))
                                .child(div().flex().min_w_0().font_weight(FontWeight::SEMIBOLD).text_size(px(TypeScale::LG)).child(kit::copyable(
                                    "conn-detail-name",
                                    saved.name.clone(),
                                    SharedString::from(saved.name.clone()),
                                    self.model.text("ui.copy.name"),
                                    p,
                                    window,
                                    cx,
                                )))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .flex_wrap()
                                        .gap(px(Space::SM))
                                        .child(kit::inline_label(kit::engine_label(saved.engine.as_str()), p.text_muted))
                                        .child(launcher_status(status, dot, self.t(state_key), p))
                                        .children(self.read_only_pill("conn-detail-readonly", saved.read_only, p)),
                                ),
                        )
                        .when(below, |this| this.child(kit::icon_button("conn-detail-close", IconName::X, self.t("common.close"), cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.perform("conn-detail-toggle", cx);
                            window.focus(&this.conn_detail_focus, cx);
                        })).small())),
                )
                .children(failure_callout)
                .child(div().flex().flex_col().gap(px(Space::MD)).child(actions).child(tools))
                .child(table)
                .child(organization)
                .child(
                    div()
                        .pt(px(Space::LG))
                        .border_t_1()
                        .border_color(p.line)
                        .child(
                            div()
                                .mx(px(-Space::MD))
                                .flex()
                                .flex_wrap()
                                .justify_between()
                                .items_center()
                                .gap(px(Space::XS))
                                .when(connected, |this| this.child(kit::tool_button("conn-detail-disconnect", Some(IconName::Unplug), self.t("conn.page.disconnect"), act("conn-disconnect", cx)).xsmall()))
                                .child(kit::tool_button("conn-detail-delete", Some(IconName::Trash), self.t("conn.page.delete"), act("conn-delete", cx)).xsmall()),
                        ),
                ),
        );
        panel.into_any_element()
    }

    /// 标签管理对话框：每个标签一行（色块预览、使用数、改、删）；新建/编辑就地展开。
    pub(super) fn tag_manager_layer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let trap = self.tags_focus.track(self.model.tag_manager.is_some(), None, window, cx);
        let Some(manager) = self.model.tag_manager.clone() else {
            self.tag_label_focused = false;
            return None;
        };
        let p = Palette::of(cx);
        let editing = manager.editing.clone();
        let editor = editing.as_ref().map(|draft| {
            let (input, state) = self.field_input(DraftField::TagLabel, &self.model.text("tags.namePlaceholder"), false, window, cx);
            if !self.tag_label_focused {
                self.tag_label_focused = true;
                let handle = gpui_kit::Focusable::focus_handle(state.read(cx), cx);
                window.focus(&handle, cx);
            }
            let mut tones = div().flex().items_center().gap(px(6.)).child(div().text_size(px(TypeScale::XS)).text_color(p.text_muted).mr(px(4.)).child(self.t("tags.tone")));
            for tone in TONES {
                let (fg, _) = kit::env_colors(tone, &p);
                let on = draft.tone == tone;
                tones = tones.child(
                    kit::interactive_states(div().id(SharedString::from(format!("tag-tone-{tone}"))), &p, false)
                        .test_support()
                        .role(gpui_kit::Role::Button)
                        .aria_label(self.t(&format!("tags.tone.{tone}")))
                        .aria_selected(on)
                        .tooltip_text(self.t(&format!("tags.tone.{tone}")))
                        .size(px(22.))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .border_2()
                        .border_color(if on { fg } else { gpui_kit::transparent_black() })
                        .hover(|style| style.bg(p.hover))
                        .child(div().size(px(14.)).rounded_full().bg(fg))
                        .on_click(act(format!("tag-tone:{tone}"), cx)),
                );
            }
            let preview_label = if draft.label.trim().is_empty() { self.model.text("tags.namePlaceholder") } else { draft.label.trim().to_owned() };
            div()
                .id("tag-editor")
                .p(px(10.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .rounded(px(Radius::PANEL))
                .border_1()
                .border_color(p.accent)
                .bg(p.surface)
                .on_key_down(cx.listener(|this, event: &gpui_kit::KeyDownEvent, _, cx| match event.keystroke.key.as_str() {
                    "enter" => {
                        cx.stop_propagation();
                        this.perform("tag-save", cx);
                    }
                    "escape" => {
                        cx.stop_propagation();
                        this.perform("tag-cancel", cx);
                    }
                    _ => {}
                }))
                .child(div().flex().items_center().gap(px(8.)).child(div().flex_1().child(input)).child(kit::env_tag(&draft.tone, preview_label, &p)))
                .child(tones)
                .when_some(manager.error.clone(), |this, error| this.child(div().text_size(px(TypeScale::XS)).text_color(p.danger).child(SharedString::from(error))))
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(6.))
                        .child(kit::secondary_button("tag-cancel", None, self.t("common.cancel"), act("tag-cancel", cx)).small())
                        .child(kit::primary_button("tag-save", None, self.t("common.save"), act("tag-save", cx)).small().loading(manager.busy)),
                )
                .into_any_element()
        });
        if editing.is_none() {
            self.tag_label_focused = false;
        }
        let editing_id = editing.as_ref().and_then(|draft| draft.id.clone());
        let mut editor = editor;
        let mut list = div().id("tag-list").flex().flex_col().gap(px(4.)).max_h(px(360.)).scroll_area_y();
        for tag in self.model.env_tags.clone() {
            if editing_id.as_deref() == Some(tag.id.as_str()) {
                if let Some(editor) = editor.take() {
                    list = list.child(editor);
                }
                continue;
            }
            let usage = self.model.tag_usage(&tag.id);
            let confirming = manager.confirm_delete.as_deref() == Some(tag.id.as_str());
            let expanded = usage > 0 && manager.expanded.as_deref() == Some(tag.id.as_str());
            let usage_text = if usage == 0 { self.model.text("tags.unused") } else { crate::i18n::fill(&self.model.text("tags.usage"), &[("count", &usage.to_string())]) };
            // 使用数可点：展开关联连接，逐条移出这个标签。未使用时只是文字。
            let usage_cell = if usage == 0 {
                div().flex_1().text_size(px(TypeScale::XS)).text_color(p.text_faint).child(SharedString::from(usage_text)).into_any_element()
            } else {
                div()
                    .flex_1()
                    .flex()
                    .child(
                        kit::interactive_states(div().id(SharedString::from(format!("tag-usage-{}", tag.id))), &p, false)
                            .test_support()
                            .role(gpui_kit::Role::Button)
                            .aria_label(SharedString::from(format!("{} {}", self.model.text("tags.showConnections"), usage_text)))
                            .aria_expanded(expanded)
                            .tooltip_text(self.t("tags.showConnections"))
                            .px(px(4.))
                            .rounded(px(Radius::CONTROL))
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .text_size(px(TypeScale::XS))
                            .text_color(p.accent_text)
                            .hover(|style| style.bg(p.hover))
                            .child(SharedString::from(usage_text))
                            .child(kit::icon(if expanded { IconName::ChevronDown } else { IconName::ChevronRight }, 12., p.text_faint))
                            .on_click(act(format!("tag-expand:{}", tag.id), cx)),
                    )
                    .into_any_element()
            };
            let mut row = kit::row_states(div().id(SharedString::from(format!("tag-row-{}", tag.id))), &p)
                .px(px(8.))
                .py(px(6.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .rounded(px(Radius::CONTROL))
                .hover(|style| style.bg(p.hover))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(kit::env_tag(&tag.tone, SharedString::from(tag.label.clone()), &p))
                        .child(usage_cell)
                        .child(kit::icon_button(SharedString::from(format!("tag-edit-{}", tag.id)), IconName::Pencil, self.model.text("tags.edit"), act(format!("tag-edit:{}", tag.id), cx)).xsmall())
                        .child(kit::icon_button(SharedString::from(format!("tag-delete-{}", tag.id)), IconName::Trash, self.model.text("tags.delete"), act(format!("tag-delete:{}", tag.id), cx)).xsmall()),
                );
            if expanded {
                let mut members = div().id(SharedString::from(format!("tag-members-{}", tag.id))).flex().flex_col().gap(px(2.)).pl(px(12.));
                for (connection, name) in self.model.tag_connections(&tag.id) {
                    members = members.child(
                        div()
                            .id(SharedString::from(format!("tag-member-{connection}")))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(div().flex_1().min_w_0().truncate().text_size(px(TypeScale::SM)).text_color(p.text).child(SharedString::from(name)))
                            .child(
                                kit::icon_button(SharedString::from(format!("tag-untag-{connection}")), IconName::X, self.model.text("tags.untag"), act(format!("tag-untag:{connection}"), cx))
                                    .xsmall(),
                            ),
                    );
                }
                row = row.child(members);
            }
            if confirming {
                let message = if usage == 0 { self.model.text("tags.deleteUnused") } else { crate::i18n::fill(&self.model.text("tags.deleteConfirm"), &[("count", &usage.to_string())]) };
                row = row.bg(p.danger_soft).child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(div().flex_1().text_size(px(TypeScale::XS)).text_color(p.danger).child(SharedString::from(message)))
                        .child(kit::secondary_button("tag-delete-cancel", None, self.t("common.cancel"), act("tag-delete-cancel", cx)).xsmall())
                        .child(kit::danger_button(SharedString::from(format!("tag-delete-confirm-{}", tag.id)), None, self.t("tags.delete"), act(format!("tag-delete-confirm:{}", tag.id), cx)).xsmall()),
                );
            }
            list = list.child(row);
        }
        if self.model.env_tags.is_empty() && editor.is_none() {
            list = list.child(div().py(px(8.)).text_size(px(TypeScale::SM)).text_color(p.text_faint).child(self.t("tags.empty")));
        }
        let card = kit::modal_surface("tag-manager", self.t("tags.title"), TAG_MODAL_W, &p)
            .test_support()
            .p(px(Space::XL))
            .gap(px(Space::LG))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(Space::XS))
                    .child(kit::title(self.t("tags.title"), TypeScale::LG, &p))
                    .child(div().text_size(px(TypeScale::SM)).text_color(p.text_muted).child(self.t("tags.body"))),
            )
            .child(list)
            .children(editor)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(Space::SM))
                    .when(editing.is_none(), |this| this.child(kit::secondary_button("tag-new", Some(IconName::Plus), self.t("tags.new"), act("tag-new", cx)).small()))
                    .child(div().flex_1())
                    .child(kit::primary_button("tags-close", None, self.t("tags.done"), act("tags-close", cx)).small()),
            );
        Some(
            super::chrome::backdrop("tags-backdrop", p.scrim, cx)
                .flex()
                .items_center()
                .justify_center()
                .p(px(Space::XL))
                .child(kit::modal_focus_trap(card, "tag-manager", &trap))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::shell::model::WorkbenchModel;
    use crate::app::shell::tests::{record_for, t9_open_window};
    use crate::connections::model::Engine;
    use crate::app::Locale;
    use crate::i18n::ThreadInterfaceLocaleGuard;
    use gpui_kit::test::TestWindowExt;
    use std::sync::Arc;

    #[test]
    fn filtering_follows_visible_connections_and_preserves_confirmation_target() {
        let mut model = WorkbenchModel::new(crate::app::Shell::default());
        model.connections.rows = vec![record_for("a", "shop", Engine::Postgres), record_for("b", "cache", Engine::Redis)];
        model.connections.selected = Some("a".into());
        model.connections.filter_engine = Some(Engine::Redis);
        model.connections.confirm_delete = true;
        model.sync_launcher_selection();
        assert_eq!(model.connections.selected.as_deref(), Some("a"));
        model.connections.confirm_delete = false;
        model.sync_launcher_selection();
        assert_eq!(model.connections.selected.as_deref(), Some("b"));
        model.connections.filter_text = "no matching connection".into();
        model.sync_launcher_selection();
        assert!(model.connections.selected.is_none());
    }

    #[test]
    fn launcher_opens_the_workspace_for_each_engine() {
        let sql = record_for("a", "shop", Engine::Postgres);
        let cache = record_for("b", "cache", Engine::Redis);
        let docs = record_for("c", "documents", Engine::Mongodb);
        assert_eq!(launcher_workspace(&sql).2, "connection-query:a");
        assert!(launcher_workspace(&cache).2.starts_with("open-redis:b|cache|"));
        assert_eq!(launcher_workspace(&docs).2, "open-mongo:c|documents");
    }

    #[test]
    fn card_columns_reserve_the_gutter_and_never_drop_to_zero() {
        assert_eq!(card_columns(0.), 1);
        assert_eq!(card_columns(CARD_MIN_W * 2.), 1);
        assert_eq!(card_columns(CARD_MIN_W * 2. + Space::LG), 2);
        assert_eq!(card_columns(CARD_MIN_W * 3. + Space::LG * 2.), 3);
    }

    fn test_services(cx: &mut gpui_kit::TestAppContext) -> (std::path::PathBuf, Arc<crate::application::AppServices>) {
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let dir = std::env::temp_dir().join(format!("rillsql-connections-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let storage = Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")));
        (dir, Arc::new(crate::application::AppServices::new(storage)))
    }

    #[gpui_kit::test]
    fn board_end_reveals_the_last_card_in_an_incomplete_row(cx: &mut gpui_kit::TestAppContext) {
        let (dir, services) = test_services(cx);
        let (window, view) = cx.update(|cx| t9_open_window(cx, services, 1280., 750.));
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.model.connections.rows = (0..31).map(|i| record_for(&format!("pg-{i}"), &format!("shop-{i}"), Engine::Postgres)).collect();
                view.model.connections.loaded = true;
                view.perform("connections", cx);
                view.perform("conn-layout-board", cx);
            });
            window.render_frame(cx);
            let first = window.find("conn-row-pg-0").bounds();
            let second = window.find("conn-row-pg-1").bounds();
            assert!(first.right() <= second.origin.x, "宽屏卡片应并排");
            let focus = view.read(cx).focus.clone();
            window.focus(&focus, cx);
            window.render_frame(cx);
            window.press("end", cx);
            window.render_frame(cx);
            window.render_frame(cx);
            assert_eq!(view.read(cx).model.connections.selected.as_deref(), Some("pg-30"));
            let last = window.find("conn-row-pg-30").bounds();
            let page = window.find("connections-page").bounds();
            assert_eq!(last.size.width, first.size.width);
            assert!(last.origin.y >= page.origin.y && last.bottom() <= page.bottom(), "{last:?} {page:?}");
        }).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui_kit::test]
    fn editor_navigation_and_footer_fit_full_and_compact_windows(cx: &mut gpui_kit::TestAppContext) {
        let _locale = ThreadInterfaceLocaleGuard::acquire();
        let (dir, services) = test_services(cx);
        for (width, height, locale) in [(1280., 800., Locale::ZhCn), (900., 720., Locale::En), (640., 460., Locale::En)] {
            let (window, view) = cx.update(|cx| t9_open_window(cx, services.clone(), width, height));
            cx.update_window(window, |_, window, cx| {
                view.update(cx, |view, cx| {
                    view.model.shell.locale = locale;
                    let mut row = record_for("a", "shop", Engine::Postgres);
                    row.saved.read_only = true;
                    view.model.connections.rows = vec![row];
                    view.model.connections.loaded = true;
                    view.perform("connections", cx);
                });
                window.render_frame(cx);
                assert!(window.find("launcher-readonly-all-a").visible());
                if width >= 900. {
                    assert!(window.find("conn-detail-readonly").visible());
                }
                view.update(cx, |view, cx| view.perform("conn-new-launcher", cx));
                window.render_frame(cx);
                let panel = window.find("conn-modal").bounds();
                let nav = window.find("conn-engines").bounds();
                if height >= 640. {
                    let password = window.find("conn-save-password").bounds();
                    let read_only = window.find("conn-read-only-toggle").bounds();
                    assert_eq!(password.size.height, read_only.size.height, "{width}: {password:?} {read_only:?}");
                }
                let body = window.find("conn-modal-scroll").bounds();
                let save = window.find("conn-save-connect").bounds();
                assert!(f32::from(panel.right()) <= width && f32::from(panel.bottom()) <= height, "{width}: {panel:?}");
                assert!(f32::from(body.size.height) > 100., "{width}: {body:?}");
                assert!(body.bottom() <= save.origin.y && save.bottom() <= panel.bottom(), "{width}: {body:?} {save:?}");
                assert!(save.right() <= panel.right(), "{width}: {panel:?} {save:?}");
                if width >= 1000. {
                    assert!(nav.right() <= body.origin.x && f32::from(body.size.width) >= 717., "{nav:?} {body:?}");
                } else {
                    assert!(nav.origin.y <= body.origin.y && nav.right() <= panel.right(), "{nav:?} {body:?}");
                }

                // 先填过名称再展开 URL，应把键盘留在新展开的输入框里。
                view.update(cx, |view, _| view.model.connections.editor.as_mut().unwrap().name = "shop".into());
                window.click("conn-url-toggle", cx);
                window.render_frame(cx);
                assert!(view.read(cx).fields.is_focused(DraftField::Url, window, cx));
                view.update(cx, |view, cx| {
                    view.model.connections.message_key = Some("connections.editor.test.failed");
                    view.model.connections.message_detail = "Unavailable. ".repeat(200);
                    cx.notify();
                });
                window.render_frame(cx);
                let status = window.find("conn-modal-status").bounds();
                let save = window.find("conn-save-connect").bounds();
                assert!(status.bottom() <= save.origin.y && save.bottom() <= panel.bottom(), "{width}: {status:?} {save:?}");
            }).unwrap();
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
