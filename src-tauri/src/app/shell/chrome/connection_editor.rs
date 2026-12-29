//! 连接编辑器。管理表单输入、连接测试与对话框内的键盘焦点。

use super::*;

const FORM_WIDTH: f32 = 720.;
const ENGINE_NAV_WIDTH: f32 = 158.;
const POLICY_MIN_WIDTH: f32 = 218.;

impl Workbench {
    /// 新建/编辑连接的全局模态：头部、仅主体滚动、固定页脚。
    ///
    /// 打开它的入口有启动台、命令搜索、对象树空态与连接行操作，屏幕上也只有一个编辑面。
    /// 面板本身是一个 GPUI focus trap：Root 的 Tab 动作在容器内成环，Tab/Shift+Tab
    /// 走的是真实焦点，不会逃到下面的页面。
    pub(super) fn connection_modal_layer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if !self.model.conn_modal.open {
            return div().into_any_element();
        }
        let p = Palette::of(cx);
        let m = self.metrics();
        let Some(draft) = self.model.connections.editor.clone() else {
            return div().into_any_element();
        };
        // 每一帧重建控件登记：这一帧画了什么，Tab 与回车就认什么。
        self.model.conn_modal.rendered.clear();
        self.modal_actions.clear();
        let existing = draft.id.is_some();
        let engine = draft.engine;
        let file_based = crate::adapters::adapter(engine).meta().file_based();
        let narrow = self.model.viewport_width <= 720;
        let view_w = self.model.viewport_width.max(240) as f32;
        let view_h = self.model.viewport_height.max(240) as f32;
        // 宽屏单独列出引擎，完整保留表单宽度。短窗口把引擎和分页一同纳入滚动区。
        let rail = view_w >= 1000. && view_h >= 640.;
        let short = view_h < 560.;
        let panel_w = if rail { FORM_WIDTH + ENGINE_NAV_WIDTH } else { FORM_WIDTH.min(view_w - Space::XL * 2.) };
        let inset = if short { Space::SM } else { Space::XL };
        let preferred_h = 610. + (m.control_h - kit::Metrics::compact().control_h) * 8.
            + if rail { 0. } else { m.topbar_h }
            + if self.model.groups.is_empty() { 0. } else { m.topbar_h + Space::LG };
        let panel_h = (view_h - inset * 2.).min(preferred_h);
        let pad = if narrow { 14. } else { m.page_pad };
        let focus_first = std::mem::take(&mut self.model.conn_modal.focus_first_pending);
        let active_tab = self.model.conn_modal.effective_tab(engine);
        let url_visible = self.model.conn_modal.url_visible(&self.model.connections);

        // 1. 页头：引擎徽标 + 实时标题与连接地址预览 + 关闭图标（首个 Tab 停靠点）。
        let header = stack_frame(|| {
            let title = if existing {
                let trimmed = draft.name.trim();
                if trimmed.is_empty() {
                    default_connection_name(&draft)
                        .map(SharedString::from)
                        .unwrap_or_else(|| self.t("connections.editor.newTitle"))
                } else {
                    SharedString::from(draft.name.clone())
                }
            } else {
                self.t("connections.editor.newTitle")
            };
            let target = if file_based {
                draft.file_path.trim().to_owned()
            } else if draft.host.trim().is_empty() {
                String::new()
            } else {
                let user = draft.username.trim();
                let port = draft.port.trim();
                let mut text = if user.is_empty() { draft.host.trim().to_owned() } else { format!("{user}@{}", draft.host.trim()) };
                if !port.is_empty() {
                    text.push(':');
                    text.push_str(port);
                }
                if !draft.database.trim().is_empty() {
                    text.push('/');
                    text.push_str(draft.database.trim());
                }
                if draft.ssh_on && !draft.ssh_host.trim().is_empty() {
                    text.push_str(&format!(" · SSH {}", draft.ssh_host.trim()));
                }
                if draft.tls_mode != TlsMode::Off {
                    text.push_str(" · TLS");
                }
                text
            };
            let subtitle = if target.is_empty() {
                SharedString::from(kit::engine_label(engine.as_str()))
            } else {
                SharedString::from(format!("{} · {target}", kit::engine_label(engine.as_str())))
            };
            let url_toggle = self.modal_url_toggle(url_visible, &p, cx);
            let close = self.modal_icon_button(
                conn_modal::CLOSE,
                IconName::X,
                self.t("common.close"),
                conn_modal::ModalAction::Command("conn-cancel"),
                &p,
                cx,
            );

            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(Space::MD))
                .px(px(pad))
                .py(px(if short { Space::SM } else { Space::LG }))
                .border_b_1()
                .border_color(p.line_soft)
                .child(kit::engine_badge(engine.as_str(), if narrow { kit::HitArea::CONTROL } else { kit::HitArea::RAIL }))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(Space::MD))
                                .min_w_0()
                                .child(
                                    div()
                                        .id("conn-form-title")
                                        .truncate()
                                        .tooltip_text(title.clone())
                                        .text_size(px(TypeScale::LG))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(title),
                                )
                                .children(self.env_pill(&draft.env, &p))
                                .children(self.read_only_pill("conn-form-readonly", draft.read_only, &p)),
                        )
                        .child(
                            div()
                                .id("conn-form-target")
                                .tooltip_text(subtitle.clone())
                                .truncate()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_size(px(TypeScale::XS))
                                .text_color(p.text_muted)
                                .child(subtitle),
                        ),
                )
                .child(url_toggle)
                .child(close)
                .into_any_element()
        });

        // 2. 引擎选择条 + 分栏切换（常规 / SSH 隧道 / SSL·TLS；含配置启用与错误圆点）。
        let engines = stack_frame(|| {
            let mut items = div()
                .id("conn-engines")
                .test_support()
                .flex()
                .gap(px(Space::XS))
                .when(rail, |this| {
                    this.w(px(ENGINE_NAV_WIDTH))
                        .flex_none()
                        .flex_col()
                        .overflow_y_scroll()
                        .py(px(Space::XL))
                        .px(px(Space::MD))
                        .bg(p.zebra)
                        .border_r_1()
                        .border_color(p.line_soft)
                        .child(div().px(px(Space::SM)).pb(px(Space::SM)).child(kit::eyebrow(self.t("conn.page.engine"), &p)))
                })
                .when(!rail, |this| this.px(px(pad)).pt(px(Space::MD)).flex_wrap().items_center());
            for candidate in engines() {
                items = items.child(self.modal_engine_item(candidate, candidate == engine, rail, &p, cx));
            }
            items.into_any_element()
        });
        let top_controls = stack_frame(|| {
            let subbar = if !file_based {
                let mut tabs = kit::segment_track(&p);
                for (tab, key, enabled_dot) in [
                    (conn_modal::ModalTab::General, "ui.conn.tab.general", false),
                    (conn_modal::ModalTab::Ssh, "ui.conn.tab.ssh", draft.ssh_on),
                    (conn_modal::ModalTab::Tls, "ui.conn.tab.tls", draft.tls_mode != TlsMode::Off),
                ] {
                    let has_issue = conn_modal::ConnectionModal::tab_has_issue(tab, &self.model.connections.issues);
                    let dot = if has_issue {
                        Some(p.danger)
                    } else if enabled_dot {
                        Some(p.ok)
                    } else {
                        None
                    };
                    tabs = tabs.child(self.modal_tab_item(tab, self.t(key), active_tab == tab, dot, &p, cx));
                }
                div().flex().items_center().child(tabs)
            } else {
                div()
                    .text_size(px(TypeScale::XS))
                    .text_color(p.text_muted)
                    .child(self.t("ui.conn.block.fileHint"))
            };

            div()
                .flex_none()
                .px(px(pad))
                .pt(px(Space::LG))
                .flex()
                .flex_col()
                .child(subbar)
                .into_any_element()
        });

        // 3. 可折叠连接串解析栏：仅在需要时展开，平时不抢占首屏空间。
        let mut primary_focus: Option<Entity<InputState>> = None;
        let url_drawer = if url_visible {
            Some(stack_frame(|| {
                let (url_hint, url_masked) = self.field_hint(DraftField::Url);
                let (url_input, url_state) = self.field_input(DraftField::Url, &url_hint, url_masked, window, cx);
                if self.model.conn_modal.url_open {
                    primary_focus = Some(url_state);
                }
                let apply_url = self.modal_button(
                    conn_modal::APPLY_URL,
                    Some(IconName::WandSparkles),
                    self.t("ui.conn.parse"),
                    false,
                    conn_modal::ModalAction::Command("conn-apply-url"),
                    &p,
                    cx,
                );
                let url_issue = self.model.connections.issues.iter().find(|issue| issue.field == "url");
                let applied = self.model.conn_modal.url_applied && url_issue.is_none();
                let issue_row = url_issue.map(|issue| {
                    let msg = SharedString::from(field_issue_text(issue, &|key| self.model.text(key)));
                    div()
                        .id("conn-issue-url")
                        .test_support()
                        .aria_label(msg.clone())
                        .text_size(px(TypeScale::XS))
                        .text_color(p.danger)
                        .child(msg)
                        .into_any_element()
                });
                div()
                    .flex_none()
                    .px(px(pad))
                    .py(px(Space::MD))
                    .border_b_1()
                    .border_color(p.line_soft)
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(div().flex_1().min_w(px(160.)).child(url_input))
                            .child(apply_url),
                    )
                    .children(issue_row)
                    .when(applied, |this| {
                        this.child(
                            div()
                                .id("conn-url-applied")
                                .test_support()
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .text_size(px(TypeScale::XS))
                                .text_color(p.ok)
                                .child(kit::icon(IconName::CircleCheck, 12., p.ok))
                                .child(self.t("ui.conn.urlApplied")),
                        )
                    })
                    .into_any_element()
            }))
        } else {
            None
        };

        // 4. 主体内容：按当前引擎与激活分栏平铺渲染，一屏内即可完成填写。
        let envs = conn_modal::env_ids(&self.model.env_tags);
        let tab_body = if file_based {
            stack_frame(|| {
                let (file_hint, file_masked) = self.field_hint(DraftField::File);
                let (file, file_state) = self.field_input(DraftField::File, &file_hint, file_masked, window, cx);
                if primary_focus.is_none() {
                    primary_focus = Some(file_state);
                }
                let browse = self.modal_button(
                    conn_modal::BROWSE_FILE,
                    Some(IconName::FolderOpen),
                    self.t("ui.conn.browse"),
                    false,
                    conn_modal::ModalAction::DraftFile,
                    &p,
                    cx,
                );
                let file_issue = self.model.connections.issues.iter().find(|issue| issue.field == "file_path").map(|issue| {
                    let msg = SharedString::from(field_issue_text(issue, &|key| self.model.text(key)));
                    div()
                        .id("conn-issue-file_path")
                        .test_support()
                        .aria_label(msg.clone())
                        .text_size(px(TypeScale::XS))
                        .text_color(p.danger)
                        .child(msg)
                        .into_any_element()
                });
                let identity = self.modal_identity_section(&draft, &envs, &p, window, cx);
                div()
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .flex()
                                    .items_end()
                                    .gap(px(8.))
                                    .child(div().flex_1().min_w(px(180.)).child(kit::form_row(self.t("ui.conn.file"), file, &p)))
                                    .child(browse),
                            )
                            .children(file_issue),
                    )
                    .child(self.read_only_switch(&draft, &p, cx))
                    .child(identity)
                    .into_any_element()
            })
        } else {
            match active_tab {
                conn_modal::ModalTab::General => stack_frame(|| {
                    let (host_hint, host_masked) = self.field_hint(DraftField::Host);
                    let (host, host_state) = self.field_input(DraftField::Host, &host_hint, host_masked, window, cx);
                    if primary_focus.is_none() {
                        primary_focus = Some(host_state);
                    }
                    let (port_hint, port_masked) = self.field_hint(DraftField::Port);
                    let (port, _) = self.field_input(DraftField::Port, &port_hint, port_masked, window, cx);

                    let save_detail = if draft.save_password {
                        "ui.conn.savePasswordOn"
                    } else if self.editing_password_saved() {
                        "ui.conn.savePasswordDrop"
                    } else {
                        "ui.conn.savePasswordOff"
                    };

                    let mut section = div()
                        .flex()
                        .flex_col()
                        .gap(px(Space::LG))
                        .child(kit::eyebrow(self.t("ui.conn.section.connection"), &p));
                    // 库索引是一个短数字：和端口排在同一行，用户名退到密码之后（可选的 ACL 用户）。
                    if crate::adapters::adapter(engine).meta().database_is_index() {
                        let (db_hint, db_masked) = self.field_hint(DraftField::Database);
                        let (database, _) = self.field_input(DraftField::Database, &db_hint, db_masked, window, cx);
                        let (password_hint, password_masked) = self.field_hint(DraftField::Password);
                        let (password, _) = self.field_input(DraftField::Password, &password_hint, password_masked, window, cx);
                        let (user_hint, user_masked) = self.field_hint(DraftField::Username);
                        let (user, _) = self.field_input(DraftField::Username, &user_hint, user_masked, window, cx);

                        section = section
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(10.))
                                    .child(div().flex_1().min_w(px(180.)).child(self.field_row(self.t("ui.conn.host"), "host", host, &p)))
                                    .child(div().w(px(96.)).child(self.field_row(self.t("ui.conn.port"), "port", port, &p)))
                                    .child(div().w(px(124.)).child(self.field_row(self.t("ui.conn.redisDbLabel"), "database", database, &p))),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(10.))
                                    .child(div().flex_1().min_w(px(180.)).child(self.field_row(self.t("ui.conn.password"), "password", password.mask_toggle(), &p)))
                                    .child(div().w(px(184.)).child(self.field_row(self.t("ui.conn.redisAclUser"), "username", user, &p))),
                            );
                    } else {
                        let (user_hint, user_masked) = self.field_hint(DraftField::Username);
                        let (user, _) = self.field_input(DraftField::Username, &user_hint, user_masked, window, cx);
                        let (password_hint, password_masked) = self.field_hint(DraftField::Password);
                        let (password, _) = self.field_input(DraftField::Password, &password_hint, password_masked, window, cx);
                        let (db_hint, db_masked) = self.field_hint(DraftField::Database);
                        let (database, _) = self.field_input(DraftField::Database, &db_hint, db_masked, window, cx);

                        let mut db_row = div()
                            .flex()
                            .flex_wrap()
                            .gap(px(10.))
                            .child(div().flex_1().min_w(px(180.)).child(self.field_row(self.t("ui.conn.defaultDatabase"), "database", database, &p)));
                        if crate::adapters::adapter(engine).meta().uses_replica_set() {
                            let (replica_hint, replica_masked) = self.field_hint(DraftField::Replica);
                            let (replica, _) = self.field_input(DraftField::Replica, &replica_hint, replica_masked, window, cx);
                            db_row = db_row.child(div().w(px(164.)).child(self.field_row(self.t("connections.editor.replicaSet"), "replica", replica, &p)));
                        }

                        section = section
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(10.))
                                    .child(div().flex_1().min_w(px(180.)).child(self.field_row(self.t("ui.conn.host"), "host", host, &p)))
                                    .child(div().w(px(108.)).child(self.field_row(self.t("ui.conn.port"), "port", port, &p))),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(10.))
                                    .child(div().flex_1().min_w(px(160.)).child(self.field_row(self.t("ui.conn.user"), "username", user, &p)))
                                    .child(div().flex_1().min_w(px(160.)).child(self.field_row(self.t("ui.conn.password"), "password", password.mask_toggle(), &p))),
                            )
                            .child(db_row);
                    }

                    if let Some(issue) = self.model.connections.issues.iter().find(|issue| issue.field == "credentials").cloned() {
                        section = section.child(credentials_row(&issue, &self.model.text("connections.status.error"), &p));
                    }
                    let save_password = self.modal_switch(
                        conn_modal::SAVE_PASSWORD,
                        "conn-save-password-toggle",
                        draft.save_password,
                        self.t("ui.conn.savePassword"),
                        self.t(save_detail),
                        &p,
                        cx,
                    );
                    let read_only = self.read_only_switch(&draft, &p, cx);
                    section = section.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(Space::MD))
                            .items_stretch()
                            .child(div().flex_1().min_w(px(POLICY_MIN_WIDTH)).flex().items_stretch().child(save_password))
                            .child(div().flex_1().min_w(px(POLICY_MIN_WIDTH)).flex().items_stretch().child(read_only)),
                    );
                    section = section.child(self.modal_identity_section(&draft, &envs, &p, window, cx));
                    section.into_any_element()
                }),
                conn_modal::ModalTab::Ssh => stack_frame(|| {
                    let mut security = div().flex().flex_col().gap(px(12.));
                    let ssh_on = draft.ssh_on;
                    security = security.child(self.modal_switch(
                        conn_modal::SSH_TOGGLE,
                        "conn-ssh-toggle",
                        ssh_on,
                        self.t("connections.editor.ssh.title"),
                        self.t("ui.conn.sshHint"),
                        &p,
                        cx,
                    ));
                    if ssh_on {
                        let (ssh_host_hint, ssh_host_masked) = self.field_hint(DraftField::SshHost);
                        let (ssh_host, ssh_host_state) = self.field_input(DraftField::SshHost, &ssh_host_hint, ssh_host_masked, window, cx);
                        if primary_focus.is_none() {
                            primary_focus = Some(ssh_host_state);
                        }
                        let (ssh_port_hint, ssh_port_masked) = self.field_hint(DraftField::SshPort);
                        let (ssh_port, _) = self.field_input(DraftField::SshPort, &ssh_port_hint, ssh_port_masked, window, cx);
                        let (ssh_user_hint, ssh_user_masked) = self.field_hint(DraftField::SshUser);
                        let (ssh_user, _) = self.field_input(DraftField::SshUser, &ssh_user_hint, ssh_user_masked, window, cx);
                        let mut auth_items = kit::segment_track(&p);
                        for (kind, key) in [
                            (SshAuthKind::Key, "connections.editor.ssh.authKey"),
                            (SshAuthKind::Password, "connections.editor.ssh.authPassword"),
                        ] {
                            auth_items = auth_items.child(self.modal_segment_item(
                                conn_modal::ssh_auth_control_id(kind),
                                self.t(key),
                                draft.ssh_auth == kind,
                                conn_modal::ModalAction::SshAuth(kind),
                                &p,
                                cx,
                            ));
                        }
                        let mut ssh = div()
                            .flex()
                            .flex_col()
                            .gap(px(12.))
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(10.))
                                    .child(div().flex_1().min_w(px(180.)).child(self.field_row(self.t("ui.conn.sshHost"), "ssh_host", ssh_host, &p)))
                                    .child(div().w(px(96.)).child(self.field_row(self.t("connections.editor.ssh.port"), "ssh_port", ssh_port, &p))),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_end()
                                    .gap(px(10.))
                                    .child(div().flex_1().min_w(px(160.)).child(self.field_row(self.t("ui.conn.sshUser"), "ssh_user", ssh_user, &p)))
                                    .child(kit::form_row(self.t("connections.editor.ssh.authLabel"), auth_items, &p)),
                            );
                        if draft.ssh_auth == SshAuthKind::Key {
                            let (ssh_key_hint, ssh_key_masked) = self.field_hint(DraftField::SshKey);
                            let (ssh_key, _) = self.field_input(DraftField::SshKey, &ssh_key_hint, ssh_key_masked, window, cx);
                            let (passphrase_hint, passphrase_masked) = self.field_hint(DraftField::Passphrase);
                            let (passphrase, _) = self.field_input(DraftField::Passphrase, &passphrase_hint, passphrase_masked, window, cx);
                            ssh = ssh.child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(10.))
                                    .child(div().flex_1().min_w(px(180.)).child(self.path_row(
                                        self.t("connections.editor.ssh.keyFile"),
                                        "ssh_key",
                                        conn_modal::BROWSE_SSH,
                                        self.t("connections.editor.ssh.browseKey"),
                                        conn_modal::ModalAction::Path(DraftField::SshKey),
                                        ssh_key,
                                        &p,
                                        cx,
                                    )))
                                    .child(div().w(px(190.)).child(self.field_row(self.t("ui.conn.passphrase"), "passphrase", passphrase.mask_toggle(), &p))),
                            );
                        } else {
                            let (ssh_password_hint, ssh_password_masked) = self.field_hint(DraftField::SshPassword);
                            let (ssh_password, _) = self.field_input(DraftField::SshPassword, &ssh_password_hint, ssh_password_masked, window, cx);
                            ssh = ssh.child(self.field_row(self.t("ui.conn.sshPassword"), "ssh_password", ssh_password.mask_toggle(), &p));
                        }
                        security = security.child(ssh);
                    }
                    security.into_any_element()
                }),
                conn_modal::ModalTab::Tls => stack_frame(|| {
                    let mut security = div().flex().flex_col().gap(px(12.));
                    let mut tls_items = kit::segment_track(&p);
                    for (mode, key) in [
                        (TlsMode::Off, "connections.page.tlsOff"),
                        (TlsMode::Require, "ui.conn.tlsRequire"),
                        (TlsMode::Verify, "ui.conn.tlsVerify"),
                    ] {
                        tls_items = tls_items.child(self.modal_segment_item(
                            conn_modal::tls_control_id(mode),
                            self.t(key),
                            draft.tls_mode == mode,
                            conn_modal::ModalAction::Tls(mode),
                            &p,
                            cx,
                        ));
                    }
                    let tls_hint = match draft.tls_mode {
                        TlsMode::Off => "ui.conn.tlsHintOff",
                        TlsMode::Require => "ui.conn.tlsHintRequire",
                        TlsMode::Verify => "ui.conn.tlsHintVerify",
                    };
                    security = security.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(5.))
                            .child(kit::form_row(self.t("connections.editor.tls.title"), tls_items, &p))
                            .child(div().text_size(px(TypeScale::XS)).text_color(p.text_muted).child(self.t(tls_hint))),
                    );
                    if draft.tls_mode == TlsMode::Verify {
                        let mut ca_items = kit::segment_track(&p);
                        for (mode, key) in [
                            (CaMode::System, "connections.editor.tls.caSystem"),
                            (CaMode::File, "connections.editor.tls.caFile"),
                        ] {
                            ca_items = ca_items.child(self.modal_segment_item(
                                conn_modal::ca_control_id(mode),
                                self.t(key),
                                draft.ca_mode == mode,
                                conn_modal::ModalAction::Ca(mode),
                                &p,
                                cx,
                            ));
                        }
                        security = security.child(kit::form_row(self.t("connections.editor.tls.caLabel"), ca_items, &p));
                        if draft.ca_mode == CaMode::File {
                            let (ca_hint, ca_masked) = self.field_hint(DraftField::CaFile);
                            let (ca, ca_state) = self.field_input(DraftField::CaFile, &ca_hint, ca_masked, window, cx);
                            if primary_focus.is_none() {
                                primary_focus = Some(ca_state);
                            }
                            security = security.child(self.path_row(
                                self.t("connections.editor.tls.caFile"),
                                "ca_file",
                                conn_modal::BROWSE_CA,
                                self.t("connections.editor.tls.browseCa"),
                                conn_modal::ModalAction::Path(DraftField::CaFile),
                                ca,
                                &p,
                                cx,
                            ));
                        }
                        let (cert_hint, cert_masked) = self.field_hint(DraftField::ClientCert);
                        let (cert, _) = self.field_input(DraftField::ClientCert, &cert_hint, cert_masked, window, cx);
                        let (key_hint, key_masked) = self.field_hint(DraftField::ClientKey);
                        let (key, _) = self.field_input(DraftField::ClientKey, &key_hint, key_masked, window, cx);
                        security = security.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap(px(10.))
                                .child(div().flex_1().min_w(px(160.)).child(self.path_row(
                                    self.t("connections.editor.tls.clientCert"),
                                    "client_cert",
                                    conn_modal::BROWSE_CERT,
                                    self.t("connections.editor.tls.browseCert"),
                                    conn_modal::ModalAction::Path(DraftField::ClientCert),
                                    cert,
                                    &p,
                                    cx,
                                )))
                                .child(div().flex_1().min_w(px(160.)).child(self.path_row(
                                    self.t("connections.editor.tls.clientKey"),
                                    "client_key",
                                    conn_modal::BROWSE_KEY,
                                    self.t("connections.editor.tls.browseKey"),
                                    conn_modal::ModalAction::Path(DraftField::ClientKey),
                                    key,
                                    &p,
                                    cx,
                                ))),
                        );
                    }
                    security.into_any_element()
                }),
            }
        };

        // 5. 结论条与放弃修改确认条（固定在页脚正上方）。
        let status = stack_frame(|| self.modal_status_strip(pad, &p, cx));

        // 6. 固定页脚：顺序与 stops_for 一致（测试 → 取消 → 保存 → 保存并连接）。
        let footer = stack_frame(|| {
            let running = self.model.connections.test_running();
            let saving = self.model.conn_modal.saving;
            let connect_after = self.model.conn_modal.save_and_connect;
            let test = self.modal_button_with(
                "conn-test",
                Some(IconName::Zap),
                if running { self.t("connections.editor.test.running") } else { self.t("connections.editor.test.button") },
                ModalTone::Plain,
                if saving { ModalBusy::Blocked } else { ModalBusy::Idle },
                None,
                conn_modal::ModalAction::Command("conn-test"),
                &p,
                cx,
            );
            let cancel = self.modal_button(
                "conn-cancel",
                None,
                self.t("common.cancel"),
                false,
                conn_modal::ModalAction::Command("conn-cancel"),
                &p,
                cx,
            );
            let save = self.modal_button_with(
                "conn-save",
                None,
                if saving && !connect_after { self.t("ui.conn.saving") } else { self.t("common.save") },
                ModalTone::Plain,
                match (saving, connect_after) {
                    (false, _) => ModalBusy::Idle,
                    (true, false) => ModalBusy::Working,
                    (true, true) => ModalBusy::Blocked,
                },
                None,
                conn_modal::ModalAction::Command("conn-save"),
                &p,
                cx,
            );
            // 「保存并连接」沿用「运行选区」的组合键：读注册表，重绑后提示跟着变。
            let connect_tip = crate::app::keymap::hint("execute-query").map(|chord| SharedString::from(i18n::fill(&self.model.text("ui.conn.saveConnectTip"), &[("chord", &chord)])));
            let save_connect = self.modal_button_with(
                "conn-save-connect",
                Some(IconName::Plug),
                if saving && connect_after { self.t("ui.conn.saving") } else { self.t("connections.editor.saveConnect") },
                ModalTone::Primary,
                match (saving, connect_after) {
                    (false, _) => ModalBusy::Idle,
                    (true, true) => ModalBusy::Working,
                    (true, false) => ModalBusy::Blocked,
                },
                connect_tip,
                conn_modal::ModalAction::Command("conn-save-connect"),
                &p,
                cx,
            );
            div()
                .flex_none()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(Space::MD))
                .px(px(pad))
                .py(px(Space::MD))
                .border_t_1()
                .border_color(p.line_soft)
                .bg(p.zebra)
                .rounded_b(px(Radius::PANEL))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(Space::SM))
                        .child(test)
                        .when(running, |this| {
                            this.child(
                                div()
                                    .id("conn-test-running")
                                    .test_support()
                                    .aria_label(self.t("connections.editor.test.running"))
                                    .child(self.spinners.element("conn-test-running", Size::XSmall, Some(p.accent), cx)),
                            )
                        }),
                )
                .child(div().flex_1())
                .child(cancel)
                .child(save)
                .child(save_connect)
                .into_any_element()
        });

        let shell = stack_frame(|| {
            let (navigation, row) = if rail { (Some(engines), None) } else { (None, Some(engines)) };
            let controls = div().flex_none().flex().flex_col().children(row).child(top_controls).children(url_drawer);
            let (fixed, scrolling) = if short { (None, Some(controls)) } else { (Some(controls), None) };
            let body = div()
                .id("conn-modal-scroll")
                .test_support()
                .flex_1()
                .min_h_0()
                .scroll_area_y()
                .child(div().flex().flex_col().children(scrolling).child(div().px(px(pad)).py(px(Space::LG)).child(tab_body)));
            let middle = div()
                .flex()
                .flex_1()
                .min_h_0()
                .children(navigation)
                .child(div().min_w_0().min_h_0().flex_1().flex().flex_col().children(fixed).child(body));

            let trap = self.modal_focus.clone();
            let content = div()
                .id("conn-form")
                .test_support()
                .flex()
                .flex_col()
                .size_full()
                .overflow_hidden()
                .child(header)
                .child(middle)
                .children(status)
                .child(footer);
            let panel = kit::modal_surface("conn-modal", self.t("connections.editor.newTitle"), panel_w, &p)
                .focus_trap("conn-modal", &trap)
                .test_support()
                .h(px(panel_h))
                .max_h_full()
                .overflow_hidden()
                .child(content);

            backdrop("conn-modal-backdrop", p.scrim, cx)
                .flex()
                .items_center()
                .justify_center()
                .p(px(inset))
                .child(panel)
                .into_any_element()
        });

        if focus_first {
            match self.model.connections.issues.iter().find_map(|issue| issue_field(&issue.field)) {
                Some(field) if self.fields.contains(field) => self.fields.focus(field, window, cx),
                _ if self.model.conn_modal.url_open && self.fields.contains(DraftField::Url) => self.fields.focus(DraftField::Url, window, cx),
                _ if !draft.name.trim().is_empty() && self.fields.contains(DraftField::Name) => self.fields.focus(DraftField::Name, window, cx),
                _ => {
                    if let Some(first_field) = primary_focus {
                        let handle = first_field.read(cx).focus_handle(cx);
                        window.focus(&handle, cx);
                    }
                }
            }
        }
        if std::mem::take(&mut self.model.conn_modal.focus_discard_pending) {
            if let Some(handle) = self.modal_controls.get(conn_modal::DISCARD_KEEP).cloned() {
                window.focus(&handle, cx);
            }
        }
        shell
    }

    /// 登记一个模态控件：拿到稳定焦点句柄、把 id 记进这一帧的渲染清单、记下它的动作。
    fn modal_control(&mut self, cx: &mut Context<Self>, id: &str, action: conn_modal::ModalAction) -> FocusHandle {
        self.model.conn_modal.note_rendered(id.to_owned());
        self.modal_actions.insert(id.to_owned(), action);
        if let Some(handle) = self.modal_controls.get(id) {
            return handle.clone();
        }
        let handle = cx.focus_handle().tab_stop(true);
        self.modal_controls.insert(id.to_owned(), handle.clone());
        handle
    }

    /// 点一下或按回车：都走这一处，因此键盘与鼠标不会各做一套。
    fn activate_modal_control(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let Some(action) = self.modal_actions.get(id).cloned() else { return false };
        match action {
            conn_modal::ModalAction::Engine(engine) => {
                // 换类型不清空表单：主机、用户、TLS、SSH 等能沿用的都留着。
                self.model.connections.change_engine(engine);
                self.model.conn_touched();
            }
            conn_modal::ModalAction::Tab(tab) => {
                self.model.conn_modal.tab = tab;
                self.model.conn_modal.discard_armed = false;
            }
            conn_modal::ModalAction::ToggleUrl => {
                self.model.conn_modal.url_open = !self.model.conn_modal.url_open;
                if self.model.conn_modal.url_open {
                    self.model.conn_modal.focus_first_pending = true;
                }
            }
            conn_modal::ModalAction::Env(env) => {
                if let Some(editor) = self.model.connections.editor.as_mut() {
                    editor.env = env;
                }
                // 环境只是标签，不影响连不连得上：测试结论留着，只收起放弃确认。
                self.model.conn_modal.discard_armed = false;
            }
            conn_modal::ModalAction::Group(group) => {
                self.model.conn_modal.draft_group = group;
                self.model.conn_modal.discard_armed = false;
            }
            conn_modal::ModalAction::Tls(mode) => {
                if let Some(editor) = self.model.connections.editor.as_mut() {
                    editor.tls_mode = mode;
                }
                self.model.conn_touched();
            }
            conn_modal::ModalAction::Ca(mode) => {
                if let Some(editor) = self.model.connections.editor.as_mut() {
                    editor.ca_mode = mode;
                }
                self.model.conn_touched();
            }
            conn_modal::ModalAction::SshAuth(kind) => {
                if let Some(editor) = self.model.connections.editor.as_mut() {
                    editor.ssh_auth = kind;
                }
                self.model.conn_touched();
            }
            conn_modal::ModalAction::Command(command) => {
                // 只读开关直接落在草稿上：不经过命令分发，表单一关就没有别的入口能改它（R1）。
                if command == conn_modal::READ_ONLY_TOGGLE {
                    self.model.connections.toggle_read_only();
                    self.model.conn_touched();
                    cx.notify();
                    return true;
                }
                self.perform(command, cx);
                return true;
            }
            conn_modal::ModalAction::DraftFile => self.prompt_draft_file(cx),
            conn_modal::ModalAction::Path(field) => self.prompt_field_file(field, cx),
        }
        cx.notify();
        true
    }

    /// 回车落在哪个已登记的控件上就激活它；落在输入框上时返回 false，交还给输入框。
    pub(super) fn modal_activate_focused(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(focused) = window.focused(cx) else { return false };
        let Some(id) = self
            .modal_controls
            .iter()
            .find(|(_, handle)| **handle == focused)
            .map(|(id, _)| id.clone())
        else {
            return false;
        };
        if !self.modal_actions.contains_key(&id) {
            return false;
        }
        self.activate_modal_control(&id, cx)
    }

    /// 同一组引擎在宽屏沿左侧排列、窄屏横排换行，键盘顺序一致。
    fn modal_engine_item(&mut self, engine: Engine, selected: bool, rail: bool, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let id = conn_modal::engine_control_id(engine);
        let handle = self.modal_control(cx, &id, conn_modal::ModalAction::Engine(engine));
        let name = engine.as_str();
        let label = SharedString::from(kit::engine_label(name));
        kit::interactive_states(div().id(SharedString::from(id)), p, false)
            .test_support()
            .role(gpui_kit::Role::Button)
            .aria_label(label)
            .aria_selected(selected)
            .track_focus(&handle)
            .h(px(if rail { self.metrics().topbar_h } else { self.metrics().control_h }))
            .px(px(if rail { Space::MD } else { Space::XS }))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(if rail { Space::MD } else { Space::XS }))
            .rounded(px(Radius::CONTROL))
            .when(selected, |this| this.bg(p.accent_soft).text_color(p.accent_text).font_weight(FontWeight::MEDIUM))
            .when(!selected, |this| this.text_color(p.text_muted).hover(|style| style.bg(p.hover).text_color(p.text)))
            .child(kit::engine_badge(name, if rail { kit::HitArea::INLINE } else { kit::IconSize::CONTROL }))
            .child(div().text_size(px(TypeScale::XS)).when(rail, |this| this.text_size(px(TypeScale::SM))).child(kit::engine_label(name)))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                let id = conn_modal::engine_control_id(engine);
                this.activate_modal_control(&id, cx);
            }))
            .into_any_element()
    }

    /// 连接模态的配置分栏项（常规 / SSH 隧道 / SSL·TLS），已开启的隧道/加密或存在校验错误时带状态圆点。
    fn modal_tab_item(
        &mut self,
        tab: conn_modal::ModalTab,
        label: SharedString,
        selected: bool,
        dot: Option<gpui_kit::Hsla>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = tab.control_id();
        let handle = self.modal_control(cx, id, conn_modal::ModalAction::Tab(tab));
        let height = self.metrics().control_h;
        let icon = match tab {
            conn_modal::ModalTab::General => IconName::Settings2,
            conn_modal::ModalTab::Ssh => IconName::Key,
            conn_modal::ModalTab::Tls => IconName::Lock,
        };
        kit::interactive_states(div().id(id), p, false)
            .test_support()
            .role(gpui_kit::Role::Tab)
            .aria_label(label.clone())
            .aria_selected(selected)
            .track_focus(&handle)
            .h(px(height))
            .px(px(Space::LG))
            .flex()
            .items_center()
            .gap(px(Space::SM))
            .rounded(px(Radius::CONTROL))
            .text_size(px(TypeScale::SM))
            .when(selected, |this| {
                this.bg(p.accent_soft)
                    .text_color(p.accent_text)
                    .font_weight(FontWeight::MEDIUM)
            })
            .when(!selected, |this| this.text_color(p.text_muted).hover(|style| style.bg(p.hover).text_color(p.text)))
            .when(self.model.viewport_width >= 480, |this| {
                this.child(kit::icon(icon, kit::IconSize::CONTROL, if selected { p.accent_text } else { p.text_muted }))
            })
            .child(label)
            .when_some(dot, |this, color| this.child(kit::status_dot(color)))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.activate_modal_control(id, cx);
            }))
            .into_any_element()
    }

    /// 展开/收起连接串快速填充栏的紧凑按钮。
    fn modal_url_toggle(&mut self, active: bool, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let id = conn_modal::URL_TOGGLE;
        let handle = self.modal_control(cx, id, conn_modal::ModalAction::ToggleUrl);
        let label = self.t("ui.conn.importUrl");
        kit::interactive_states(div().id(id), p, false)
            .test_support()
            .role(gpui_kit::Role::Button)
            .aria_label(label.clone())
            .aria_expanded(active)
            .track_focus(&handle)
            .h(px(self.metrics().control_h - 4.))
            .px(px(8.))
            .flex()
            .items_center()
            .gap(px(5.))
            .rounded(px(Radius::CONTROL))
            .text_size(px(TypeScale::XS))
            .when(active, |this| {
                this.bg(p.accent_soft)
                    .text_color(p.accent_text)
                    .font_weight(FontWeight::MEDIUM)
            })
            .when(!active, |this| {
                this.text_color(p.text_muted)
                    .hover(|style| style.bg(p.hover).text_color(p.text))
            })
            .child(kit::icon(IconName::WandSparkles, 12., if active { p.accent_text } else { p.text_muted }))
            .child(label)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.activate_modal_control(conn_modal::URL_TOGGLE, cx);
            }))
            .into_any_element()
    }

    /// 名称、环境标签与所属分组：联网与文件型连接共用同一套身份组织区。
    fn modal_identity_section(
        &mut self,
        draft: &crate::connections::model::ConnectionDraft,
        envs: &[String],
        p: &Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (name_hint, name_masked) = self.field_hint(DraftField::Name);
        let (name, _) = self.field_input(DraftField::Name, &name_hint, name_masked, window, cx);
        let active_env = env_key(&draft.env);
        let mut env_items = kit::segment_track(p);
        for env in envs {
            let dot = env_shown(env).then(|| {
                let tone = env_tone(env, &self.model.env_tags);
                kit::env_colors(tone, p).0
            });
            env_items = env_items.child(self.modal_segment_item_with_dot(
                conn_modal::env_control_id(env),
                self.env_text(env),
                dot,
                active_env == env.as_str(),
                conn_modal::ModalAction::Env(env.clone()),
                p,
                cx,
            ));
        }

        let mut block = div()
            .pt(px(Space::LG))
            .border_t_1()
            .border_color(p.line_soft)
            .flex()
            .flex_col()
            .gap(px(Space::MD))
            .child(kit::eyebrow(self.t("ui.conn.section.identity"), p))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_start()
                    .gap(px(Space::MD))
                    .child(div().flex_1().min_w(px(180.)).child(self.field_row(self.t("ui.conn.name"), "name", name, p)))
                    .child(kit::form_row(self.t("conn.page.tag"), env_items, p)),
            );

        if !self.model.groups.is_empty() {
            let current_group = self.model.conn_modal.draft_group.clone();
            let groups = self.model.groups.clone();
            // 多分组时自动换行，不再挤出 640px 模态宽度。
            let mut group_items = div()
                .p(px(Space::XXS))
                .rounded(px(Radius::CONTROL))
                .bg(p.sunken)
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(Space::XXS));
            group_items = group_items.child(self.modal_segment_item(
                conn_modal::group_control_id(None),
                self.t("ui.conn.groupNone"),
                current_group.is_none(),
                conn_modal::ModalAction::Group(None),
                p,
                cx,
            ));
            for group in groups {
                let selected = current_group.as_deref() == Some(group.id.as_str());
                group_items = group_items.child(self.modal_segment_item(
                    conn_modal::group_control_id(Some(&group.id)),
                    SharedString::from(group.name),
                    selected,
                    conn_modal::ModalAction::Group(Some(group.id)),
                    p,
                    cx,
                ));
            }
            block = block.child(kit::form_row(self.t("ui.conn.group"), group_items, p));
        }
        block.into_any_element()
    }

    /// 分段控件里的一项：与 kit::segmented_sized 同一套视觉，但每项都有自己的焦点句柄。
    fn modal_segment_item(
        &mut self,
        id: impl Into<String>,
        label: SharedString,
        selected: bool,
        action: conn_modal::ModalAction,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.modal_segment_item_with_dot(id, label, None, selected, action, p, cx)
    }

    #[allow(clippy::too_many_arguments)]
    fn modal_segment_item_with_dot(
        &mut self,
        id: impl Into<String>,
        label: SharedString,
        dot: Option<gpui_kit::Hsla>,
        selected: bool,
        action: conn_modal::ModalAction,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = id.into();
        let handle = self.modal_control(cx, &id, action);
        // 分段项放在 2px 内边距的槽里：整组高度与旁边的输入框一致。
        let height = self.metrics().control_h - 4.;
        let click_id = id.clone();
        kit::interactive_states(div().id(SharedString::from(id)), p, false)
            .test_support()
            .role(gpui_kit::Role::Button)
            .aria_label(label.clone())
            .aria_selected(selected)
            .track_focus(&handle)
            .h(px(height))
            .px(px(9.))
            .flex()
            .items_center()
            .gap(px(5.))
            .rounded(px(Radius::CONTROL))
            .text_size(px(TypeScale::SM))
            .when(selected, |this| {
                this.bg(p.accent_soft)
                    .text_color(p.accent_text)
                    .font_weight(FontWeight::MEDIUM)
            })
            .when(!selected, |this| this.text_color(p.text_muted).hover(|style| style.bg(p.hover).text_color(p.text)))
            .when_some(dot, |this, color| this.child(kit::status_dot(color)))
            .max_w_full()
            .tooltip_text(label.clone())
            .child(div().min_w_0().truncate().child(label))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.activate_modal_control(&click_id, cx);
            }))
            .into_any_element()
    }

    /// 模态里的文字按钮（页脚动作、解析、浏览）。
    #[allow(clippy::too_many_arguments)]
    fn modal_button(
        &mut self,
        id: &str,
        icon: Option<IconName>,
        label: SharedString,
        primary: bool,
        action: conn_modal::ModalAction,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tone = if primary { ModalTone::Primary } else { ModalTone::Plain };
        self.modal_button_with(id, icon, label, tone, ModalBusy::Idle, None, action, p, cx)
    }

    /// 同 `modal_button`，另外能表达危险动作、“正在进行”（转圈代替图标）和“暂不可用”（变淡、点按不生效）。
    /// 不可用时仍留在 Tab 序列里：序列不随异步状态跳动，焦点也不会突然丢失。
    #[allow(clippy::too_many_arguments)]
    fn modal_button_with(
        &mut self,
        id: &str,
        icon: Option<IconName>,
        label: SharedString,
        tone: ModalTone,
        busy: ModalBusy,
        tip: Option<SharedString>,
        action: conn_modal::ModalAction,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let handle = self.modal_control(cx, id, action);
        let click_id = id.to_owned();
        let element_id = SharedString::from(id);
        let height = self.metrics().control_h;
        let inert = busy != ModalBusy::Idle;
        let mut button = kit::interactive_states(div().id(element_id), p, false)
            .test_support()
            .role(gpui_kit::Role::Button)
            .aria_label(label.clone())
            .track_focus(&handle)
            .h(px(height))
            .px(px(12.))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .rounded(px(Radius::CONTROL))
            .border_1()
            .text_size(px(TypeScale::SM))
            .when(inert, |this| this.opacity(0.6))
            .when_some(tip, |this, tip| this.tooltip_text(tip));
        button = match tone {
            ModalTone::Primary => button
                .bg(p.accent)
                .text_color(p.on_accent)
                .font_weight(FontWeight::MEDIUM)
                .border_color(p.accent)
                .when(!inert, |this| this.hover(|style| style.bg(p.accent_hover).border_color(p.accent_hover)).active(|style| style.bg(p.accent_active))),
            ModalTone::Plain => button
                .border_color(p.line.opacity(0.))
                .when(matches!(id, "conn-test" | "conn-save"), |this| this.bg(p.raised).border_color(p.line))
                .text_color(p.text)
                .when(!inert, |this| this.hover(|style| style.bg(p.hover)).active(|style| style.bg(p.active))),
            ModalTone::Danger => button
                .bg(if p.dark { p.raised } else { p.surface })
                .border_color(p.danger.opacity(0.45))
                .text_color(p.danger)
                .font_weight(FontWeight::MEDIUM)
                .when(!inert, |this| this.hover(|style| style.bg(p.danger_soft).border_color(p.danger))),
        };
        let icon_color = match tone {
            ModalTone::Primary => p.on_accent,
            ModalTone::Plain => p.text_muted,
            ModalTone::Danger => p.danger,
        };
        if busy == ModalBusy::Working {
            button = button.child(self.spinners.element(format!("modal-{id}"), Size::XSmall, Some(icon_color), cx));
        } else if let Some(icon) = icon {
            button = button.child(kit::icon(icon, 13., icon_color));
        }
        button
            .child(label)
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if !inert {
                    this.activate_modal_control(&click_id, cx);
                }
            }))
            .into_any_element()
    }

    /// 页脚上方的结论条：放弃修改的确认、测试结论、保存失败的原因、没有对应字段的问题。
    /// 它不在滚动区里，所以无论表单滚到哪，按下页脚按钮后的结果都在按钮正上方。
    fn modal_status_strip(&mut self, pad: f32, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let mut rows: Vec<AnyElement> = Vec::new();
        if self.model.conn_modal.discard_armed {
            let title = self.t("ui.conn.discard.title");
            let keep = self.modal_button_with(
                conn_modal::DISCARD_KEEP,
                None,
                self.t("ui.conn.discard.keep"),
                ModalTone::Plain,
                ModalBusy::Idle,
                None,
                conn_modal::ModalAction::Command("conn-discard-keep"),
                p,
                cx,
            );
            let discard = self.modal_button_with(
                conn_modal::DISCARD_CONFIRM,
                None,
                self.t("ui.conn.discard.confirm"),
                ModalTone::Danger,
                ModalBusy::Idle,
                None,
                conn_modal::ModalAction::Command("conn-discard"),
                p,
                cx,
            );
            // 正在问要不要放弃时只问这一件事，别的结论先让开。
            rows.push(
                div()
                    .id("conn-discard-prompt")
                    .test_support()
                    .role(gpui_kit::Role::Group)
                    .aria_label(title.clone())
                    .px(px(12.))
                    .py(px(8.))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .rounded(px(Radius::PANEL))
                    .bg(p.warn_soft)
                    .border_1()
                    .border_color(p.warn.opacity(0.30))
                    .child(kit::icon(IconName::TriangleAlert, 15., p.warn))
                    .child(div().flex_1().min_w(px(120.)).text_size(px(TypeScale::SM)).text_color(p.text).child(title))
                    .child(keep)
                    .child(discard)
                    .into_any_element(),
            );
        } else {
            for issue in self.model.connections.issues.iter().filter(|issue| !field_issue_placed(&issue.field)) {
                rows.push(banner(IconName::CircleAlert, self.t(issue.key), p.danger, p.danger_soft));
            }
            // “正在测试”由测试按钮自己表达，不再占一条。
            if let Some(key) = self.model.connections.message_key.filter(|key| *key != "connections.editor.test.running") {
                let tested = matches!(key, "connections.editor.test.ok" | "connections.editor.test.wait" | "connections.editor.test.failed");
                match self.model.connections.test_report.as_ref().filter(|_| tested) {
                    Some(report) => rows.push(test_verdict(report, &self.model.text(key), self.model.locale(), p)),
                    None => {
                        let ok = key == "connections.status.connected" || key == "connections.editor.test.ok";
                        let detail = self.model.connections.message_detail.clone();
                        let text = if detail.is_empty() { self.model.text(key) } else { format!("{} · {}", self.model.text(key), detail) };
                        rows.push(if ok {
                            banner(IconName::CircleCheck, SharedString::from(text), p.ok, p.ok_soft)
                        } else {
                            banner(IconName::CircleAlert, SharedString::from(text), p.danger, p.danger_soft)
                        });
                    }
                }
            }
        }
        if rows.is_empty() {
            return None;
        }
        Some(
            div()
                .id("conn-modal-status")
                .test_support()
                .max_h(gpui_kit::relative(0.28))
                .overflow_y_scroll()
                .flex_none()
                .px(px(pad))
                .py(px(Space::MD))
                .border_t_1()
                .border_color(p.line_soft)
                .child(div().flex().flex_col().gap(px(Space::SM)).children(rows))
                .into_any_element(),
        )
    }

    /// 模态里的开关：开关、名称和一句“现在这样意味着什么”。整行可点，也是 Tab 停靠点。
    #[allow(clippy::too_many_arguments)]
    /// 连接表单「常规」区的只读开关（R1）：全部引擎都有，开启后这条连接的写入在发出前被拦截。
    /// 与其它开关一样登记为模态 Tab 停靠点（`conn_modal::READ_ONLY_TOGGLE`），回车或空格切换。
    fn read_only_switch(
        &mut self,
        draft: &crate::connections::model::ConnectionDraft,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = self.t("connections.editor.readOnly");
        let detail = self.t("connections.editor.readOnlyHint");
        let handle = self.modal_control(cx, conn_modal::READ_ONLY_TOGGLE, conn_modal::ModalAction::Command(conn_modal::READ_ONLY_TOGGLE));
        self.switch_row(conn_modal::READ_ONLY_TOGGLE, Some(handle), draft.read_only, label, detail, p, cx, |this, cx| {
            this.activate_modal_control(conn_modal::READ_ONLY_TOGGLE, cx);
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn modal_switch(
        &mut self,
        id: &'static str,
        command: &'static str,
        on: bool,
        label: SharedString,
        detail: SharedString,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let handle = self.modal_control(cx, id, conn_modal::ModalAction::Command(command));
        self.switch_row(id, Some(handle), on, label, detail, p, cx, move |this, cx| {
            this.activate_modal_control(id, cx);
        })
    }

    /// 一行开关的共用画法。`handle` 为 Some 时登记为 Tab 停靠点；`activate` 是点击后的动作。
    #[allow(clippy::too_many_arguments)]
    fn switch_row(
        &mut self,
        id: &str,
        handle: Option<FocusHandle>,
        on: bool,
        label: SharedString,
        detail: SharedString,
        p: &Palette,
        cx: &mut Context<Self>,
        activate: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        kit::interactive_states(div().id(SharedString::from(id.to_owned())), p, false)
            .test_support()
            .role(gpui_kit::Role::Switch)
            .aria_label(label.clone())
            .aria_description(detail.clone())
            .aria_selected(on)
            .when_some(handle, |this, handle| this.track_focus(&handle))
            .w_full()
            .p(px(Space::MD))
            .bg(p.zebra)
            .border_1()
            .border_color(p.line_soft)
            .hover(|style| style.bg(p.hover))
            .flex()
            .items_start()
            .gap(px(Space::MD))
            .rounded(px(Radius::CONTROL))
            .child(switch_visual(on, p))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(Space::XXS))
                    .child(div().text_size(px(TypeScale::SM)).font_weight(FontWeight::MEDIUM).child(label))
                    .child(div().text_size(px(TypeScale::XS)).text_color(p.text_muted).child(detail)),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| activate(this, cx)))
            .into_any_element()
    }

    /// 头部关闭图标：同样是 Tab 停靠点。
    fn modal_icon_button(
        &mut self,
        id: &str,
        icon: IconName,
        label: SharedString,
        action: conn_modal::ModalAction,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let handle = self.modal_control(cx, id, action);
        let click_id = id.to_owned();
        let element_id = SharedString::from(id);
        let size = self.metrics().control_h;
        kit::interactive_states(div().id(element_id), p, false)
            .test_support()
            .role(gpui_kit::Role::Button)
            .aria_label(label)
            .track_focus(&handle)
            .size(px(size))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(Radius::CONTROL))
            .hover(|style| style.bg(p.hover))
            .child(kit::icon(icon, 14., p.text_muted))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.activate_modal_control(&click_id, cx);
            }))
            .into_any_element()
    }

    /// 字段旁的错误：同一字段的结论就显示在它旁边，不再汇总到底部。
    fn field_row(&self, label: SharedString, field: &str, control: impl IntoElement, p: &Palette) -> AnyElement {
        let issue = self.model.connections.issues.iter().find(|issue| issue.field == field);
        let mut row = div().flex().flex_col().gap(px(4.)).min_w_0().child(kit::form_row(label, control, p));
        if let Some(issue) = issue {
            row = row.child(
                div()
                    .id(SharedString::from(format!("conn-issue-{field}")))
                    .test_support()
                    .aria_label(SharedString::from(field_issue_text(issue, &|key| self.model.text(key))))
                    .text_size(px(TypeScale::XS))
                    .text_color(p.danger)
                    .child(SharedString::from(field_issue_text(issue, &|key| self.model.text(key)))),
            );
        }
        row.into_any_element()
    }

    /// 带“浏览”按钮的路径字段：错误同样落在字段旁。
    #[allow(clippy::too_many_arguments)]
    fn path_row(
        &mut self,
        label: SharedString,
        field: &str,
        browse_id: &str,
        browse_label: SharedString,
        browse_action: conn_modal::ModalAction,
        input: impl IntoElement,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let browse = self.modal_button(browse_id, Some(IconName::FolderOpen), browse_label, false, browse_action, p, cx);
        let mut row = div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(px(6.))
                    .min_w_0()
                    .child(div().flex_1().min_w_0().child(kit::form_row(label, input, p)))
                    .child(browse),
            );
        if let Some(issue) = self.model.connections.issues.iter().find(|issue| issue.field == field) {
            row = row.child(
                div()
                    .id(SharedString::from(format!("conn-issue-{field}")))
                    .test_support()
                    .text_size(px(TypeScale::XS))
                    .text_color(p.danger)
                    .child(SharedString::from(field_issue_text(issue, &|key| self.model.text(key)))),
            );
        }
        row.into_any_element()
    }

    /// 正在编辑的已保存连接，钥匙串里有没有它的密码。
    fn editing_password_saved(&self) -> bool {
        let Some(id) = self.model.connections.editor.as_ref().and_then(|draft| draft.id.as_deref()) else {
            return false;
        };
        self.model.connections.rows.iter().any(|row| row.saved.id == id && row.saved.password_saved)
    }

    /// 每个草稿字段的占位符与掩码：渲染与 Tab 聚焦读同一份，避免两处写不同文案。
    fn field_hint(&self, field: DraftField) -> (String, bool) {
        let existing = self.model.connections.editor.as_ref().is_some_and(|draft| draft.id.is_some());
        let engine = self.model.connections.editor.as_ref().map(|draft| draft.engine);
        let meta = engine.map(|engine| crate::adapters::adapter(engine).meta());
        let username_hint = meta.map_or(crate::adapters::FieldHint::None, |meta| meta.username_hint());
        let key = match field {
            DraftField::Url => "ui.conn.urlHint",
            DraftField::Name => "ui.conn.namePlaceholder",
            DraftField::File => "connections.validate.chooseFile",
            DraftField::Database => meta.map_or("ui.conn.optional", |meta| meta.database_hint_key()),
            DraftField::CaFile => "",
            DraftField::ClientCert | DraftField::ClientKey => "",
            DraftField::Passphrase => "ui.conn.optional",
            _ => "",
        };
        let placeholder = match field {
            DraftField::Host => "127.0.0.1".to_owned(),
            // 端口清空后仍看得到这种数据库的默认端口。
            DraftField::Port => engine.map(|engine| crate::app::views::connections::default_port(engine).to_owned()).unwrap_or_default(),
            DraftField::Username => match username_hint {
                crate::adapters::FieldHint::Text(text) => text.to_owned(),
                crate::adapters::FieldHint::Key(key) => self.model.text(key),
                crate::adapters::FieldHint::None => String::new(),
            },
            DraftField::Replica => "rs0".to_owned(),
            DraftField::SshHost => "bastion.example.com".to_owned(),
            DraftField::SshPort => "22".to_owned(),
            DraftField::SshKey => "~/.ssh/id_ed25519".to_owned(),
            DraftField::CaFile => "ca.pem".to_owned(),
            // “留空则沿用已保存的密码”只在真的存了密码时成立；没存时留空意味着连接时再问。
            DraftField::Password if existing && self.editing_password_saved() => self.model.text("ui.conn.passwordKeep"),
            DraftField::Password if existing => self.model.text("ui.conn.passwordAskLater"),
            // 名称留空时保存会用主机名（SQLite 用文件名）：占位里直接说出来，用户知道不填也行、会叫什么。
            DraftField::Name => match self.model.connections.editor.as_ref().and_then(default_connection_name) {
                Some(name) => i18n::fill(&self.model.text("ui.conn.nameDefault"), &[("name", &name)]),
                None => self.model.text(key),
            },
            // 示例跟着当前引擎走：选了 SQLite 不再提示一个 postgres 连接串。
            DraftField::Url => format!("{} {}", self.model.text(key), crate::adapters::adapter(engine.unwrap_or(crate::adapters::registry::DEFAULT_ENGINE)).meta().url_example()),
            _ if key.is_empty() => String::new(),
            _ => self.model.text(key),
        };
        let masked = matches!(
            field,
            DraftField::Password | DraftField::SshPassword | DraftField::Passphrase
        );
        (placeholder, masked)
    }
}
