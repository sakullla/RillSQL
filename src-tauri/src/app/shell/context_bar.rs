//! 工作项上下文栏：应用栏与页签栏之下的当前目标/安全状态与操作区。
//!
//! 目标、运行与事务动作都从同一份 `WorkspaceContext` 派生；窄宽度时自动换成
//! 「目标行 + 操作行」两行，不用截断关键目标来换单行高度。

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, ClickEvent, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, div, px, relative,
};

use crate::i18n;
use crate::ui::kit::{self, IconSize, Palette, Radius, Space, Tip as _, TypeScale};

use super::chrome::{act, env_tone, item_icon, status_parts};
use super::layout::context_two_line;
use super::model::WorkItemKind;
use super::view::Workbench;
use crate::app::views::connections::LinkStatus;

impl Workbench {
    /// 当前工作项的上下文栏。没有活动工作项时可由对象树焦点回退展示目标，但不提供工作项动作。
    pub(super) fn context_bar(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let context = self.model.visible_workspace_context()?;
        let p = Palette::of(cx);
        let m = self.metrics();
        let layout = self.model.layout();
        let two_line = context_two_line(layout.content_width);
        let wide = !two_line;
        // 宽屏单行，窄内容列两行；高度与布局使用同一份内容列宽与行数，长目标/事务行不再把栏撑高。
        let bar_height = layout.context_height as f32;
        // 事务控件带完整文案时（运行+运行全部+编辑辅助+事务设置/保存点/提交/回滚）约需 1470px 内容宽；
        // 不够就收敛成图标+提示，保住单行，不把操作行挤换到第三行。
        let compact_tx = two_line || layout.content_width < 1500;
        let locale = self.model.locale();
        let target_path = context.target_path();
        let target_path_empty = target_path.is_empty();
        let pending = context.pending_connect.clone();
        let target_text = if let Some(name) = pending.as_deref() {
            i18n::fill(&i18n::text(locale, "shell.context.pending"), &[("name", name)])
        } else if target_path.is_empty() {
            i18n::text(locale, "ui.status.noTarget")
        } else {
            target_path
        };
        let missing_suffix = if context.missing {
            Some(i18n::text(locale, "ui.query.targetMissing"))
        } else {
            None
        };
        let aria_target = match missing_suffix.as_deref() {
            Some(hint) => format!("{target_text} · {hint}"),
            None => target_text.clone(),
        };
        let hint = missing_suffix.clone().unwrap_or_else(|| i18n::text(locale, "ui.status.switchTargetHint"));
        // 完整目标文本进 tooltip 与可访问说明，不能只在 aria_label 里；渲染时连接名可省略，库/模式/对象保留完整。
        let target_tooltip = format!("{target_text}\n{hint}");
        let (target_prefix, target_tail) = if pending.is_some() || target_path_empty {
            (target_text.clone(), None)
        } else {
            target_segments(&context)
        };
        let target_icon = icon_for_kind(context.kind);
        let env_badge_tone = env_tone(&context.env, &self.model.env_tags).to_owned();
        let env_badge_label = self.env_text(&context.env);
        let connected = context.connected;
        let health = connected
            .filter(|status| pending.is_none() && *status != LinkStatus::Connected)
            .map(|status| {
                let (color, key) = status_parts(status, &p);
                (color, self.t(key))
            });

        let target = kit::interactive_states(div().id("context-bar-target"), &p, false)
            .test_support()
            .role(Role::Button)
            .aria_label(SharedString::from(aria_target))
            .aria_description(SharedString::from(target_tooltip.clone()))
            .tooltip_text(SharedString::from(target_tooltip))
            .flex()
            .items_center()
            .gap(px(Space::SM))
            .min_w(px(Space::ZERO))
            .h(px(m.control_h))
            .px(px(Space::SM))
            .rounded(px(Radius::CONTROL))
            .border_1()
            .border_color(if context.missing {
                p.warn.opacity(0.55)
            } else if context.prod {
                p.danger.opacity(0.45)
            } else {
                p.line_soft
            })
            .bg(if context.prod { p.danger_soft.opacity(0.65) } else { p.surface })
            .when(context.missing, |this| this.text_color(p.warn))
            .when(!context.missing && context.prod, |this| this.text_color(p.danger))
            .hover(|style| {
                style.bg(if context.prod { p.danger_soft } else { p.hover }).border_color(if context.prod {
                    p.danger.opacity(0.60)
                } else {
                    p.line
                })
            })
            .when(wide, |this| this.flex_1())
            .when(!wide, |this| this.w_full())
            .when(!context.engine.trim().is_empty(), |this| {
                this.child(kit::engine_badge(&context.engine, kit::IconSize::CONTROL))
            })
            .when(context.engine.trim().is_empty(), |this| {
                this.child(kit::icon(target_icon, IconSize::CONTROL, p.text_muted))
            })
            .child(
                div()
                    .id("context-bar-target-text")
                    .test_support()
                    .aria_label(SharedString::from(target_text.clone()))
                    .min_w(px(Space::ZERO))
                    .flex_1()
                    .flex()
                    .items_center()
                    .whitespace_nowrap()
                    .text_size(px(TypeScale::SM))
                    .font_weight(if context.prod { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                    .child(
                        div()
                            .id("context-bar-target-prefix")
                            .test_support()
                            .aria_label(SharedString::from(target_prefix.clone()))
                            .min_w(px(Space::ZERO))
                            .flex_1()
                            .whitespace_nowrap()
                            .truncate()
                            .child(SharedString::from(target_prefix)),
                    )
                    .when_some(target_tail, |this, tail| {
                        this.child(
                            div()
                                .id("context-bar-target-tail")
                                .test_support()
                                .aria_label(SharedString::from(tail.clone()))
                                .flex_none()
                                .max_w(relative(0.9))
                                .min_w(px(Space::ZERO))
                                .whitespace_nowrap()
                                .truncate()
                                .child(SharedString::from(tail)),
                        )
                    }),
            )
            .when_some(if pending.is_none() { self.env_pill(&context.env, &p) } else { None }, |this, pill| {
                this.child(
                    div()
                        .id("context-env")
                        .test_support()
                        .aria_label(SharedString::from(format!("{env_badge_tone}:{env_badge_label}")))
                        .flex_none()
                        .child(pill),
                )
            })
            .when_some(if pending.is_none() { self.read_only_pill("context-readonly", context.read_only, &p) } else { None }, |this, pill| {
                this.child(pill)
            })
            .when(context.missing, |this| this.child(kit::icon(gpui_kit::assets::IconName::TriangleAlert, IconSize::CONTROL, p.warn)))
            .when(pending.is_some(), |this| {
                this.child(kit::status_dot(p.accent))
            })
            .when_some(health, |this, (color, label)| {
                this.child(
                    div()
                        .id("context-bar-health")
                        .test_support()
                        .role(Role::Status)
                        .aria_label(label.clone())
                        .tooltip_text(label)
                        .flex_none()
                        .child(kit::status_dot(color)),
                )
            })
            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                this.perform("status-target", cx);
                this.restore_focus(window, cx);
                this.open_query_target_picker(event.position(), cx);
            }));

        let mut actions = div()
            .id("context-bar-actions")
            .test_support()
            .role(Role::Toolbar)
            .aria_label(self.t("shell.context.actions"))
            .flex()
            .flex_nowrap()
            .items_center()
            .h(px(m.control_h))
            .gap(px(Space::SM))
            .min_w(px(Space::ZERO))
            .when(wide, |this| this.flex_none())
            .when(!wide, |this| this.w_full());
        if context.has_item() {
            match context.kind {
                WorkItemKind::Query => {
                    let running = context.running || self.query.read(cx).busy();
                    if running {
                        actions = actions.child(
                            kit::danger_button(
                                "context-act-stop",
                                Some(gpui_kit::assets::IconName::Square),
                                self.t("ui.query.stop"),
                                act("request-cancel", cx),
                            )
                            .tooltip(SharedString::from(format!(
                                "{} · {}",
                                i18n::text(locale, "ui.query.stop"),
                                kit::shortcut(crate::app::keymap::command_chord("request-cancel").unwrap_or("Mod+."))
                            ))),
                        );
                        actions = actions.child(
                            div()
                                .id("context-run-state")
                                .test_support()
                                .role(Role::Status)
                                .aria_label(self.t("query.status.running"))
                                .flex()
                                .items_center()
                                .gap(px(Space::XXS))
                                .text_size(px(TypeScale::XS))
                                .text_color(p.accent_text)
                                .child(kit::status_dot(p.accent))
                                .child(self.t("query.status.running")),
                        );
                    } else if self.query.read(cx).awaiting_risk_confirmation() {
                        actions = actions.child(
                            kit::secondary_button(
                                "context-act-awaiting-confirm",
                                Some(gpui_kit::assets::IconName::TriangleAlert),
                                SharedString::from(crate::app::views::query::QueryPane::risk_waiting_label(locale)),
                                |_, _, _| {},
                            )
                            .tooltip(self.t("shell.tabs.awaitingConfirm")),
                        );
                    } else {
                        let selected = self.query.read(cx).has_run_selection(cx);
                        let (label_key, tip_key) = if selected {
                            ("query.run.selection", "query.run.selectionTip")
                        } else {
                            ("ui.query.run", "query.editor.menu.runCurrent")
                        };
                        actions = actions.child(
                            kit::primary_button(
                                "context-act-run",
                                Some(gpui_kit::assets::IconName::Play),
                                self.t(label_key),
                                act("execute-query", cx),
                            )
                            .tooltip(SharedString::from(format!(
                                "{} · {}",
                                i18n::text(locale, tip_key),
                                kit::shortcut(crate::app::keymap::command_chord("execute-query").unwrap_or("Mod+Enter"))
                            ))),
                        );
                    }
                    let run_all_chord = crate::app::keymap::command_chord("run-script").unwrap_or("Mod+Alt+Enter");
                    actions = actions.child(
                        kit::secondary_button(
                            "context-act-run-script",
                            Some(gpui_kit::assets::IconName::ListOrdered),
                            self.t("query.run.all"),
                            act("run-script", cx),
                        )
                        .disabled(running)
                        .tooltip(SharedString::from(format!(
                            "{} · {}",
                            i18n::text(locale, "query.run.allTip"),
                            kit::shortcut(run_all_chord)
                        ))),
                    );
                    if wide {
                        actions = actions.child(
                            kit::tool_button(
                                "context-act-format",
                                Some(gpui_kit::assets::IconName::WandSparkles),
                                self.t("query.editor.menu.format"),
                                act("format", cx),
                            )
                            .tooltip(SharedString::from(format!(
                                "{} · {}",
                                i18n::text(locale, "query.editor.menu.format"),
                                kit::shortcut(crate::app::keymap::command_chord("format").unwrap_or("Mod+Shift+F"))
                            ))),
                        );
                        actions = actions.child(
                            kit::tool_button(
                                "context-act-explain",
                                Some(gpui_kit::assets::IconName::ChartNetwork),
                                self.t("query.editor.menu.plan"),
                                act("explain", cx),
                            )
                            .tooltip(SharedString::from(format!(
                                "{} · {}",
                                i18n::text(locale, "query.editor.menu.plan"),
                                kit::shortcut(crate::app::keymap::command_chord("explain").unwrap_or("Mod+Shift+E"))
                            ))),
                        );
                    } else {
                        actions = actions.child(
                            kit::icon_button(
                                "context-act-format",
                                gpui_kit::assets::IconName::WandSparkles,
                                self.t("query.editor.menu.format"),
                                act("format", cx),
                            )
                            .tooltip(self.t("query.editor.menu.format")),
                        );
                        actions = actions.child(
                            kit::icon_button(
                                "context-act-explain",
                                gpui_kit::assets::IconName::ChartNetwork,
                                self.t("query.editor.menu.plan"),
                                act("explain", cx),
                            )
                            .tooltip(self.t("query.editor.menu.plan")),
                        );
                    }
                }
                WorkItemKind::Table => {
                    if let Some(pane) = self.active_table_pane(cx) {
                        let (committing, uncommitted, fetching, writable) = {
                            let pane = pane.read(cx);
                            (pane.committing(), pane.uncommitted(), pane.fetching(), pane.writable())
                        };
                        if uncommitted {
                            let in_transaction = self
                                .services
                                .connections
                                .transaction_snapshot(&context.connection_id)
                                .is_some_and(|snapshot| snapshot.state == crate::transaction::TransactionState::Active);
                            let label = if committing {
                                self.t("grid.preview.committing")
                            } else {
                                self.t(crate::app::views::grid::review_label_key(in_transaction))
                            };
                            let preview = kit::primary_button(
                                "context-act-preview",
                                Some(gpui_kit::assets::IconName::Eye),
                                label,
                                act("grid-preview", cx),
                            )
                            .disabled(committing);
                            actions = actions.child(if in_transaction { preview.tooltip(self.t("grid.changes.applyHint")) } else { preview });
                            actions = actions.child(
                                kit::tool_button(
                                    "context-act-discard",
                                    Some(gpui_kit::assets::IconName::X),
                                    self.t("grid.changes.discard"),
                                    act("grid-discard", cx),
                                )
                                .disabled(committing || !writable),
                            );
                        }
                        actions = actions.child(
                            kit::tool_button(
                                "context-act-refresh",
                                Some(gpui_kit::assets::IconName::RefreshCw),
                                self.t("grid.menu.refresh"),
                                act("grid-refresh", cx),
                            )
                            .disabled(fetching),
                        );
                    }
                }
                _ => {}
            }
        }
        if let Some(transaction) = self.transaction_bar(compact_tx, cx) {
            actions = actions.child(transaction);
        }

        let mut bar = div()
            .id("context-bar")
            .test_support()
            .role(Role::Toolbar)
            .aria_label(self.t("shell.context.title"))
            .flex_none()
            .w_full()
            .h(px(bar_height))
            .min_w(px(Space::ZERO))
            .px(px(Space::LG))
            .py(px(Space::XS))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(Space::SM))
            .bg(p.chrome)
            .border_b_1()
            .border_color(p.line_soft)
            .child(target)
            .child(actions);
        if !wide {
            bar = bar.items_start();
        }
        Some(bar.into_any_element())
    }
}

fn icon_for_kind(kind: WorkItemKind) -> gpui_kit::assets::IconName {
    item_icon(kind)
}

/// 把目标路径拆成“连接名 + 库/模式/对象尾部”：窄宽只省略连接名，关键库/模式/对象保持完整可见。
fn target_segments(context: &super::model::WorkspaceContext) -> (String, Option<String>) {
    let connection = if context.connection_name.trim().is_empty() {
        context.connection_id.trim().to_owned()
    } else {
        context.connection_name.trim().to_owned()
    };
    let mut tail: Vec<String> = Vec::new();
    if !context.database.trim().is_empty() {
        tail.push(context.database.trim().to_owned());
    }
    if !matches!(context.kind, WorkItemKind::Query | WorkItemKind::Redis | WorkItemKind::Mongo) {
        if !context.schema.trim().is_empty() {
            tail.push(context.schema.trim().to_owned());
        }
        if !context.object.trim().is_empty() && context.kind != WorkItemKind::Overview {
            tail.push(context.object.trim().to_owned());
        }
    }
    if tail.is_empty() {
        return (connection, None);
    }
    let joined = tail.join(" / ");
    let tail = if connection.is_empty() { joined } else { format!(" / {joined}") };
    (connection, Some(tail))
}
