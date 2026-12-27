//! 欢迎页上的快速操作、连接和最近工作。

use super::*;

/// 欢迎页内容列的宽度。
const WELCOME_W: f32 = 840.;

/// 欢迎页的一节：标题行右侧放一个次要动作，行直接铺在页面底色上。
/// 行自带左右内边距，向外让出同样的宽度，行内文字才与标题左对齐。
fn welcome_section(title: SharedString, action: AnyElement, rows: AnyElement, p: &Palette) -> AnyElement {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(Space::SM))
        .child(
            div()
                .min_h(px(kit::HitArea::CONTROL))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(Space::MD))
                .child(kit::title(title, TypeScale::LG, p))
                .child(action),
        )
        .child(div().mx(px(-Space::MD)).child(rows))
        .into_any_element()
}

impl Workbench {
    pub(super) fn welcome_page(&self, cx: &mut Context<Self>) -> AnyElement {
        use crate::app::views::welcome::WelcomeWorkTab;
        let p = Palette::of(cx);
        let m = self.metrics();
        let content_w = self.model.layout().content_width as f32;
        let stack_panels = content_w < 720.;
        let recent_runs = self.model.welcome.recent(&self.model.history.runs);
        let saved_queries = self.model.welcome.saved(&self.model.history.saved);
        let quick_connections: Vec<_> = {
            let recent = self.model.connections.launcher_recent(6);
            if recent.is_empty() {
                self.model.connections.rows.iter().take(6).collect()
            } else {
                recent
            }
        };

        // 第一次优先建立连接；已有连接时主操作是直接写查询。其余两项是次要按钮，一屏只有一个主操作。
        let first_run = self.model.connections.list_state() == crate::app::views::connections::ListState::Empty;
        let start = |id: &'static str, icon: IconName, label: SharedString, tip: SharedString, primary: bool, command: &'static str, cx: &mut Context<Self>| {
            let button = if primary {
                kit::primary_button(id, Some(icon), label, act(command, cx))
            } else {
                kit::tool_button(id, Some(icon), label, act(command, cx))
            };
            match crate::app::keymap::command_chord(command) {
                Some(chord) => button.tooltip(format!("{tip}  ·  {}", kit::shortcut(chord))),
                None => button.tooltip(tip),
            }
        };
        let connect = start("welcome-card-new-conn", IconName::Plug, self.t("common.newConnection"), self.t("ui.welcome.enginesHint"), first_run, "conn-new-sidebar", cx);
        let query = start("welcome-card-query", IconName::SquareTerminal, self.t("shell.command.newQuery"), self.t("ui.welcome.newQueryDesc"), !first_run, "new-query", cx);
        let file = start("welcome-card-open-file", IconName::FolderOpen, self.t("shell.welcome.openLocalOrSql"), self.t("shell.welcome.openLocalOrSqlHint"), false, "open-file", cx);
        let (lead, second) = if first_run { (connect, query) } else { (query, connect) };
        let actions = div().id("welcome-quick-cards").test_support().flex().flex_wrap().gap(px(Space::MD)).child(lead).child(second).child(file);

        let retry_banner = self.model.connect_retry.clone().map(|retry| {
            let saved = self.model.connections.rows.iter().find(|row| row.saved.id == retry.connection_id).map(|row| row.saved.name.clone());
            // 连接已经删掉时不再显示一串 id，也不给没有意义的“重试”，只留关闭。
            let exists = saved.is_some();
            let name = saved.unwrap_or_else(|| self.model.text("connections.retry.missing"));
            let reason = self.model.connections.failures.get(&retry.connection_id).cloned().unwrap_or_default();
            let head = reason.lines().next().unwrap_or_default().to_owned();
            let label = if head.is_empty() {
                format!("{} · {name}", self.model.text("connections.status.error"))
            } else {
                format!("{} · {name}: {head}", self.model.text("connections.status.error"))
            };
            kit::banner_selectable(
                kit::BannerTone::Danger,
                IconName::CircleAlert,
                "welcome-connect-retry-text",
                SharedString::from(label),
                Some(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(Space::XS))
                        .when(exists, |this| {
                            this.child(kit::secondary_button("welcome-retry-connect", Some(IconName::RefreshCw), self.t("common.retry"), act("conn-retry", cx)).xsmall())
                        })
                        .child(kit::icon_button("welcome-retry-dismiss", IconName::X, self.t("common.close"), act("conn-retry-dismiss", cx)).xsmall())
                        .into_any_element(),
                ),
                &p,
            )
            .id("welcome-connect-retry")
            .into_any_element()
        });

        let connections_section = (!quick_connections.is_empty()).then(|| {
            let mut conn_rows = div().flex().flex_col().gap(px(Space::XXS));
            for row in &quick_connections {
                let id = row.saved.id.clone();
                let open_id = id.clone();
                let menu_id = id.clone();
                let state = self.model.connection_ui_state(&id);
                let dot = connection_state_color(state, &p);
                let state_key = self.model.connection_state_label_key(&id);
                let detail = match row.saved.file_path.as_deref() {
                    Some(path) if !path.is_empty() => path.to_owned(),
                    _ => connection_detail(row),
                };
                let duplicate = quick_connections.iter().filter(|other| other.saved.name == row.saved.name).nth(1).is_some();
                let label = if duplicate {
                    format!("{} · {}", row.saved.name, connection_detail(row))
                } else {
                    row.saved.name.clone()
                };
                conn_rows = conn_rows.child(
                    list_row(SharedString::from(format!("welcome-conn-{id}")), &p, m.row_pad_y)
                        .test_support()
                        .relative()
                        .tooltip_text(SharedString::from(format!("{} · {}\n{detail}", row.saved.name, self.model.text(state_key))))
                        .child(kit::engine_badge(row.saved.engine.as_str(), kit::HitArea::INLINE))
                        .child(
                            div().flex_1().min_w_0().truncate().text_size(px(TypeScale::MD))
                                .text_color(p.text).child(SharedString::from(label)),
                        )
                        .children(self.env_pill(&row.saved.env, &p))
                        .when(state != ConnectionUiState::Disconnected, |this| this.child(kit::status_dot(dot)))
                        // 右键与连接管理页同一份菜单（连接/断开、新建查询、编辑、复制、测试、移动分组、删除）。
                        .on_mouse_down(MouseButton::Right, cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            this.menu_at = event.position;
                            this.model.connections.selected = Some(menu_id.clone());
                            this.perform("menu-connection", cx);
                        }))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            // 查询标签立即绑定这条连接与它的默认库；未连接时后台建连。
                            // 不再等连上后重放“在此处新建查询”：那会读对象树上其它连接的焦点行。
                            this.model.connections.selected = Some(open_id.clone());
                            if this.model.connections.row_status(&open_id) != LinkStatus::Connected {
                                this.model.expand_nav_connection(&open_id);
                            }
                            this.perform("conn-new-query", cx);
                        })),
                );
            }
            welcome_section(
                self.t("ui.welcome.myConnections"),
                kit::tool_button("welcome-manage-conns", Some(IconName::ArrowRight), self.t("ui.welcome.manageConnections"), act("connections", cx)).xsmall().into_any_element(),
                conn_rows.into_any_element(),
                &p,
            )
        });

        let has_recent = !recent_runs.is_empty();
        let has_saved = !saved_queries.is_empty();
        let active_work_tab = self.model.welcome.effective_work_tab(has_recent, has_saved);
        let history_section = (has_recent || has_saved).then(|| {
            let mut history_rows = div().flex().flex_col().gap(px(Space::XXS));
            match active_work_tab {
                WelcomeWorkTab::Recent => {
                    for entry in recent_runs.iter() {
                        let id = entry.id.clone();
                        let menu_id = id.clone();
                        history_rows = history_rows.child(
                            list_row(SharedString::from(format!("welcome-run-{id}")), &p, m.row_pad_y)
                                .test_support()
                                .child(kit::icon(IconName::Clock, kit::IconSize::CONTROL, p.text_faint))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .text_size(px(TypeScale::SM))
                                        .child(SharedString::from(one_line(&entry.sql))),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("welcome-run-client-{id}")))
                                        .flex_none()
                                        .max_w(px(140.))
                                        .truncate()
                                        .tooltip_text(SharedString::from(entry.connection_name.clone()))
                                        .text_size(px(TypeScale::XS))
                                        .text_color(p.text_faint)
                                        .child(SharedString::from(entry.connection_name.clone())),
                                )
                                .on_mouse_down(MouseButton::Right, cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                    this.menu_at = event.position;
                                    if this.model.open_welcome_run_menu(&menu_id) {
                                        cx.notify();
                                    }
                                }))
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.model.history.selected_run = Some(id.clone());
                                    this.model.history.section = HistorySection::Runs;
                                    this.perform("history-load", cx);
                                })),
                        );
                    }
                    if !has_recent {
                        history_rows = history_rows.child(
                            div()
                                .px(px(Space::MD))
                                .py(px(Space::LG))
                                .text_size(px(TypeScale::XS))
                                .text_color(p.text_faint)
                                .child(self.t("ui.welcome.noRecent")),
                        );
                    }
                }
                WelcomeWorkTab::Saved => {
                    for saved in saved_queries.iter() {
                        let id = saved.id.clone();
                        let title = if saved.name.trim().is_empty() { one_line(&saved.sql) } else { saved.name.clone() };
                        history_rows = history_rows.child(
                            list_row(SharedString::from(format!("welcome-saved-{id}")), &p, m.row_pad_y)
                                .test_support()
                                .child(kit::icon(IconName::Bookmark, kit::IconSize::CONTROL, p.accent_text))
                                .child(div().flex_1().min_w_0().truncate().text_size(px(TypeScale::SM)).text_color(p.text).child(SharedString::from(title)))
                                .child(
                                    div()
                                        .flex_none()
                                        .max_w(px(120.))
                                        .truncate()
                                        .text_size(px(TypeScale::XS))
                                        .text_color(p.text_faint)
                                        .child(SharedString::from(saved.connection_name.clone())),
                                )
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.model.history.selected_saved = Some(id.clone());
                                    this.model.history.section = HistorySection::Saved;
                                    this.perform("history-load", cx);
                                })),
                        );
                    }
                    if !has_saved {
                        history_rows = history_rows.child(
                            div()
                                .px(px(Space::MD))
                                .py(px(Space::LG))
                                .text_size(px(TypeScale::XS))
                                .text_color(p.text_faint)
                                .child(self.t("ui.history.emptySaved")),
                        );
                    }
                }
            }
            let switcher = kit::segmented_sized(
                vec![
                    (
                        SharedString::from("welcome-tab-recent"),
                        self.t("shell.welcome.tabRecent"),
                        active_work_tab == WelcomeWorkTab::Recent,
                        kit::click(act("welcome-tab-recent", cx)),
                    ),
                    (
                        SharedString::from("welcome-tab-saved"),
                        self.t("shell.welcome.tabSaved"),
                        active_work_tab == WelcomeWorkTab::Saved,
                        kit::click(act("welcome-tab-saved", cx)),
                    ),
                ],
                &p,
                m.control_h - Space::XS,
            );
            welcome_section(
                self.t("shell.welcome.resumeTitle"),
                div().id("welcome-work-tabs").test_support().role(gpui_kit::Role::TabList).child(switcher).into_any_element(),
                div().id("welcome-recent-runs").child(history_rows).into_any_element(),
                &p,
            )
        });

        let has_panels = connections_section.is_some() || history_section.is_some();

        // 首次打开时让主操作靠近视线中心。窄窗或已有最近工作时从上方排，给列表留足空间。
        let onboarding = first_run && !has_panels && !stack_panels;
        let inset = if onboarding {
            (self.model.viewport_height as f32 * 0.22).clamp(Space::XXL * 2., 200.)
        } else if stack_panels {
            Space::XXL
        } else {
            Space::XXL * 2.
        };
        div()
            .id("welcome-page")
            .role(gpui_kit::Role::Group)
            .aria_label(self.t("shell.welcome.title"))
            .test_support()
            .size_full()
            .scroll_area_y()
            .flex()
            .flex_col()
            .items_center()
            .px(px(m.page_pad))
            .pt(px(inset))
            .pb(px(Space::XXL))
            .child(
                div()
                    .w_full()
                    .max_w(px(if onboarding { 520. } else { WELCOME_W }))
                    .flex()
                    .flex_col()
                    .gap(px(Space::XXL))
                    .when(first_run, |body| {
                        body.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(Space::LG))
                                .child(brand_mark(36., &p))
                                .child(
                                    div().flex_1().min_w_0().flex().flex_col().gap(px(Space::XS))
                                        .child(kit::title("RillSQL", TypeScale::LG, &p))
                                        .child(kit::muted(self.t("ui.welcome.newConnDesc"), &p)),
                                ),
                        )
                    })
                    .children(retry_banner)
                    .child(actions)
                    .when(has_panels, |this| {
                        this.child(
                            div()
                                .flex()
                                .when(stack_panels, |row| row.flex_col())
                                .when(!stack_panels, |row| row.flex_row().items_start())
                                .gap(px(if stack_panels { Space::XXL } else { Space::XXL * 2. }))
                                .children(connections_section)
                                .children(history_section),
                        )
                    }),
            )
            .into_any_element()
    }
}
