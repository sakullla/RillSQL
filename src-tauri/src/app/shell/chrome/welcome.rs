//! 欢迎页上的快速操作、连接和最近工作。

use super::*;

/// 欢迎页内容列的宽度。
const WELCOME_W: f32 = 840.;

struct StartAction {
    id: &'static str,
    icon: IconName,
    label: SharedString,
    detail: SharedString,
    command: &'static str,
}

/// 常用入口在窄窗里变成纵向列表，快捷键随用户绑定变化。
fn start_action(action: StartAction, primary: bool, p: &Palette, cx: &mut Context<Workbench>) -> AnyElement {
    let StartAction { id, icon, label, detail, command } = action;
    let tone = if primary { p.on_accent } else { p.text };
    let key = crate::app::keymap::hint(command);
    let hint = crate::app::keymap::with_hint(detail.as_ref(), command);
    kit::interactive_states(div().id(id), p, false)
        .test_support()
        .role(gpui_kit::Role::Button)
        .aria_label(label.clone())
        .tooltip_text(SharedString::from(hint))
        .flex_1().min_w_0()
        .flex().flex_col().gap(px(Space::LG))
        .p(px(Space::XL))
        .border_1().rounded(px(Radius::PANEL))
        .when(primary, |el| {
            el.bg(p.accent).border_color(p.accent).shadow_sm()
                .hover(|s| s.bg(p.accent_hover)).active(|s| s.bg(p.accent_active))
        })
        .when(!primary, |el| {
            el.bg(p.zebra).border_color(p.line)
                .hover(|s| s.bg(p.accent_soft).border_color(p.accent_text.opacity(0.45)))
                .active(|s| s.bg(p.active))
        })
        .child(
            div().flex().items_center().justify_between().gap(px(Space::SM))
                .child(kit::icon(icon, kit::IconSize::RAIL, if primary { tone } else { p.accent_text }))
                .child(match key {
                    Some(key) => div().max_w_full().truncate().text_size(px(TypeScale::XS))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if primary { tone } else { p.text_muted }).child(key).into_any_element(),
                    None => kit::icon(IconName::ArrowRight, kit::IconSize::CONTROL, tone).into_any_element(),
                }),
        )
        .child(
            div().flex().flex_col().gap(px(Space::XS))
                .child(div().text_size(px(TypeScale::MD)).font_weight(FontWeight::SEMIBOLD).text_color(tone).child(label))
                .child(div().text_size(px(TypeScale::SM))
                    .text_color(if primary { tone } else { p.text_muted }).child(detail)),
        )
        .on_click(act(command, cx))
        .into_any_element()
}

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
        .child(div().rounded(px(Radius::PANEL)).border_1().border_color(p.line).p(px(Space::SM)).child(rows))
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
        let connect = start_action(StartAction {
            id: "welcome-card-new-conn",
            icon: IconName::Plug,
            label: self.t("common.newConnection"),
            detail: self.t("ui.welcome.connect"),
            command: "conn-new-sidebar",
        }, first_run, &p, cx);
        let query = start_action(StartAction {
            id: "welcome-card-query",
            icon: IconName::SquareTerminal,
            label: self.t("shell.command.newQuery"),
            detail: self.t("ui.welcome.query"),
            command: "new-query",
        }, !first_run, &p, cx);
        let file = start_action(StartAction {
            id: "welcome-card-open-file",
            icon: IconName::FolderOpen,
            label: self.t("shell.welcome.openLocalOrSql"),
            detail: self.t("ui.welcome.file"),
            command: "open-file",
        }, false, &p, cx);
        let (lead, second) = if first_run { (connect, query) } else { (query, connect) };
        let actions = div().id("welcome-quick-cards").test_support().flex().flex_none()
            .when(content_w < 610., |el| el.flex_col())
            .gap(px(Space::LG)).child(lead).child(second).child(file);

        // 首次使用直接进入所选引擎的空白表单。打开表单不建立连接。
        let engine_choices = first_run.then(|| {
            let mut choices = div().flex().flex_wrap().gap(px(Space::MD));
            for engine in engines() {
                let id = engine.as_str();
                let label = kit::engine_label(id);
                choices = choices.child(
                    kit::interactive_states(div().id(SharedString::from(format!("welcome-engine-{id}"))), &p, false)
                        .test_support().role(gpui_kit::Role::Button).aria_label(label)
                        .flex_none().flex().items_center().gap(px(Space::SM))
                        .py(px(Space::SM)).px(px(Space::MD))
                        .rounded(px(Radius::CONTROL)).bg(p.zebra)
                        .text_size(px(TypeScale::SM)).text_color(p.text)
                        .hover(|s| s.bg(p.accent_soft).text_color(p.accent_text))
                        .child(kit::engine_badge(id, kit::HitArea::INLINE)).child(label)
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.model.open_connection_modal(Some(engine), this.model.shell.focus, None, "welcome-engine");
                            this.settle(cx);
                            cx.notify();
                        })),
                );
            }
            div().flex().flex_col().gap(px(Space::LG))
                .child(kit::title(self.t("ui.welcome.chooseEngine"), TypeScale::MD, &p)).child(choices)
        });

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
                        .child(kit::engine_badge(row.saved.engine.as_str(), m.control_h))
                        .child(
                            div().flex_1().min_w_0().flex().flex_col().gap(px(Space::XXS))
                                .child(div().truncate().text_size(px(TypeScale::MD)).font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text).child(SharedString::from(label)))
                                .child(kit::muted(kit::engine_label(row.saved.engine.as_str()), &p)),
                        )
                        .when(row.saved.read_only, |this| this.child(kit::icon(IconName::Lock, kit::IconSize::INLINE, p.warn)))
                        .children(self.env_pill(&row.saved.env, &p))
                        .child(kit::status_dot(dot))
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
                        let status = crate::app::views::history::RunStatus::from_wire(&entry.status);
                        let (icon, tint, _) = status.style(&p);
                        let summary = format!("{} · {} · {}", self.model.text(status.label_key()), entry.connection_name,
                            crate::app::views::history::local_timestamp(&entry.started_at));
                        history_rows = history_rows.child(
                            list_row(SharedString::from(format!("welcome-run-{id}")), &p, m.row_pad_y)
                                .test_support()
                                .aria_label(SharedString::from(one_line(&entry.sql)))
                                .aria_description(SharedString::from(summary.clone()))
                                .tooltip_text(SharedString::from(format!("{summary}\n{}", self.model.text("history.page.loadOnlySql"))))
                                .child(kit::icon(icon, kit::IconSize::CONTROL, tint))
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
                                .on_click(act(format!("sidebar-run:{id}"), cx)),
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
                                .aria_label(SharedString::from(title.clone()))
                                .tooltip_text(self.t("history.page.loadOnlySql"))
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
                                .on_click(act(format!("sidebar-saved:{id}"), cx)),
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
            (self.model.viewport_height as f32 * 0.16).clamp(Space::XXL, 140.)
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
                    .max_w(px(WELCOME_W))
                    .flex()
                    .flex_col()
                    .gap(px(Space::XXL))
                    .child(
                        div().flex().items_center().gap(px(Space::LG))
                            .when(first_run, |el| el.child(brand_mark(Space::XXL * 2.)))
                            .child(
                                div().flex_1().min_w_0().flex().flex_col().gap(px(Space::XS))
                                    .child(kit::title(self.t(if first_run { "shell.welcome.title" } else { "ui.welcome.workspace" }), TypeScale::XL, &p))
                                    .when(first_run, |el| el.child(kit::muted(self.t("ui.welcome.newConnDesc"), &p))),
                            )
                            .child(kit::tool_button("welcome-palette", Some(IconName::Search),
                                self.t("shell.palette.title"), act("command-palette", cx))
                                .tooltip(crate::app::keymap::with_hint(&self.model.text("shell.palette.title"), "command-palette"))),
                    )
                    .children(retry_banner)
                    .child(actions)
                    .children(engine_choices)
                    .when(has_panels, |this| {
                        this.child(
                            div()
                                .flex()
                                .when(stack_panels, |row| row.flex_col())
                                .when(!stack_panels, |row| row.flex_row().items_start())
                                .gap(px(Space::XL))
                                .children(connections_section)
                                .children(history_section),
                        )
                    }),
            )
            .into_any_element()
    }
}
