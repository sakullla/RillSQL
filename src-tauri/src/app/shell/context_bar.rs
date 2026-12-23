//! 工作项上下文栏：标题栏之下唯一的一行工具条。
//!
//! 执行按钮紧邻目标和安全标记，编辑辅助和整段执行固定在右端。
//! 目标与动作都从同一份 `WorkspaceContext` 派生。始终单行：窄内容列把次要动作收成图标，
//! 目标只省略连接名，库、模式与对象保持可读。

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, ClickEvent, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, div, px, relative,
};

use crate::i18n;
use crate::ui::kit::{self, IconSize, Palette, Radius, Space, Tip as _, TypeScale};

use super::chrome::{act, env_tone, item_icon, status_parts};
use super::layout::context_compact;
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
        let compact = context_compact(layout.content_width);
        let tight = layout.content_width < 560;
        let bar_height = layout.context_height as f32;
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
        let environment = if pending.is_some() {
            None
        } else if tight && super::chrome::env_shown(&context.env) {
            Some(kit::env_tag(&env_badge_tone, crate::ui::tabs::middle_ellipsis(&env_badge_label, 6), &p))
        } else {
            self.env_pill(&context.env, &p)
        };
        let readonly = if pending.is_some() {
            None
        } else if tight {
            self.read_only_row_marker("context-readonly", context.read_only, &p)
        } else {
            self.read_only_pill("context-readonly", context.read_only, &p)
        };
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
            .gap(px(if compact { Space::XS } else { Space::SM }))
            .min_w(px(Space::ZERO))
            .h(px(m.control_h))
            .px(px(if compact { Space::XS } else { Space::MD }))
            .rounded(px(Radius::CONTROL))
            // 目标紧邻执行入口，提示用户点击切换。生产和缺失状态优先显示警示。
            .bg(if context.missing { p.warn_soft } else { p.chrome })
            .border_1()
            .border_color(if context.missing {
                p.warn.opacity(0.55)
            } else if context.prod {
                p.danger.opacity(0.45)
            } else {
                p.line.opacity(0.)
            })
            .when(context.prod, |this| this.bg(p.danger_soft))
            .when(context.missing, |this| this.text_color(p.warn))
            .when(!context.missing && context.prod, |this| this.text_color(p.danger))
            .hover(|style| {
                if context.prod { style.border_color(p.danger.opacity(0.65)) } else { style.bg(p.hover) }
            })
            .flex_shrink(1.)
            .when(!tight && !context.engine.trim().is_empty(), |this| {
                this.child(kit::engine_badge(&context.engine, kit::IconSize::CONTROL + Space::XS))
            })
            .when(!tight && context.engine.trim().is_empty(), |this| {
                this.child(kit::icon(target_icon, IconSize::CONTROL, p.text_muted))
            })
            .child(
                div()
                    .id("context-bar-target-text")
                    .test_support()
                    .aria_label(SharedString::from(target_text.clone()))
                    .min_w(px(Space::ZERO))
                    .flex_initial()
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
                            .flex_shrink(1.)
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
                                .text_color(if context.prod { p.danger } else { p.text })
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(SharedString::from(tail)),
                        )
                    }),
            )
            .when_some(environment, |this, pill| {
                this.child(
                    div()
                        .id("context-env")
                        .test_support()
                        .aria_label(SharedString::from(format!("{env_badge_tone}:{env_badge_label}")))
                        .tooltip_text(env_badge_label)
                        .flex_none()
                        .child(pill),
                )
            })
            .children(readonly)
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
            .child(kit::icon(gpui_kit::assets::IconName::ChevronDown, IconSize::INLINE, p.text_faint))
            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                this.perform("status-target", cx);
                this.restore_focus(window, cx);
                this.open_query_target_picker(event.position(), cx);
            }));

        // 执行入口固定在编辑器左上角。键盘和鼠标都使用同一份当前选择，
        // 「运行全部」放在工具区，避免主按钮切换宽度时误点成整段执行。
        let mut execution = None;
        let mut actions = div()
            .id("context-bar-actions")
            .test_support()
            .role(Role::Toolbar)
            .aria_label(self.t("shell.context.actions"))
            .flex()
            .flex_nowrap()
            .items_center()
            .h(px(m.control_h))
            .gap(px(if compact { Space::XXS } else { Space::SM }))
            .flex_none();
        if context.has_item() && context.kind == WorkItemKind::Query {
            // 编辑辅助与运行同在一行，正文上方不再多一条查询工具条。
            actions = actions.child(self.query.read(cx).render_assist(compact, &self.query)).child(kit::vline(&p));
        }
        // 事务与次要工具保持在右侧，活动事务仍有自己的风险提示条。
        if let Some(transaction) = self.transaction_quick(compact, cx) {
            actions = actions.child(transaction);
        }
        if context.has_item() {
            match context.kind {
                WorkItemKind::Query => {
                    let running = context.running || self.query.read(cx).busy();
                    let run_all_chord = crate::app::keymap::command_chord("run-script").unwrap_or("Mod+Alt+Enter");
                    let run_all_tip = SharedString::from(format!("{} · {}", i18n::text(locale, "query.run.allTip"), kit::shortcut(run_all_chord)));
                    let run_all: AnyElement = if compact || self.query.read(cx).has_run_selection(cx) {
                        kit::icon_button("context-act-run-script", gpui_kit::assets::IconName::ListOrdered, self.t("query.run.all"), act("run-script", cx))
                            .disabled(running)
                            .tooltip(run_all_tip)
                            .into_any_element()
                    } else {
                        kit::tool_button("context-act-run-script", Some(gpui_kit::assets::IconName::ListOrdered), self.t("query.run.all"), act("run-script", cx))
                            .disabled(running)
                            .tooltip(run_all_tip)
                            .into_any_element()
                    };
                    actions = actions.child(run_all);
                    if running {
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
                                .when(!compact, |this| this.child(self.t("query.status.running"))),
                        );
                        execution = Some(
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
                            )))
                            .into_any_element(),
                        );
                    } else if self.query.read(cx).awaiting_risk_confirmation() {
                        execution = Some(
                            kit::secondary_button(
                                "context-act-awaiting-confirm",
                                Some(gpui_kit::assets::IconName::TriangleAlert),
                                SharedString::from(crate::app::views::query::QueryPane::risk_waiting_label(locale)),
                                |_, _, _| {},
                            )
                            .tooltip(self.t("shell.tabs.awaitingConfirm"))
                            .into_any_element(),
                        );
                    } else {
                        let selected = self.query.read(cx).has_run_selection(cx);
                        let (label_key, tip_key) = if selected {
                            ("query.run.selection", "query.run.selectionTip")
                        } else {
                            (if compact { "ui.query.run" } else { "query.run.current" }, "query.editor.menu.runCurrent")
                        };
                        execution = Some(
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
                            )))
                            .into_any_element(),
                        );
                    }
                }
                WorkItemKind::Table => {
                    if let Some(pane) = self.active_table_pane(cx) {
                        let (committing, uncommitted, fetching, writable) = {
                            let pane = pane.read(cx);
                            (pane.committing(), pane.uncommitted(), pane.fetching(), pane.writable())
                        };
                        let refresh_label = self.t("grid.menu.refresh");
                        let refresh: AnyElement = if compact || uncommitted {
                            kit::icon_button("context-act-refresh", gpui_kit::assets::IconName::RefreshCw, refresh_label, act("grid-refresh", cx))
                                .disabled(fetching)
                                .into_any_element()
                        } else {
                            kit::tool_button("context-act-refresh", Some(gpui_kit::assets::IconName::RefreshCw), refresh_label, act("grid-refresh", cx))
                                .disabled(fetching)
                                .into_any_element()
                        };
                        actions = actions.child(refresh);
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
                            actions = actions.child(
                                kit::tool_button("context-act-discard", None, self.t("grid.changes.discard"), act("grid-discard", cx))
                                    .disabled(committing || !writable),
                            );
                            let preview = kit::primary_button(
                                "context-act-preview",
                                Some(gpui_kit::assets::IconName::Check),
                                label,
                                act("grid-preview", cx),
                            )
                            .disabled(committing);
                            actions = actions.child(if in_transaction { preview.tooltip(self.t("grid.changes.applyHint")) } else { preview });
                        }
                    }
                }
                _ => {}
            }
        }

        let bar = div()
            .id("context-bar")
            .test_support()
            .role(Role::Toolbar)
            .aria_label(self.t("shell.context.title"))
            .flex_none()
            .w_full()
            .h(px(bar_height))
            .min_w(px(Space::ZERO))
            .px(px(if compact { Space::SM } else { Space::MD }))
            .flex()
            .flex_nowrap()
            .items_center()
            .gap(px(if compact { Space::XS } else { Space::MD }))
            .bg(p.surface)
            .border_b_1()
            .border_color(p.line_soft)
            .children(execution)
            .child(target)
            .child(div().flex_1().min_w(px(Space::ZERO)))
            .child(actions);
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
