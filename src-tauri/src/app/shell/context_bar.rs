//! 工作项上下文栏：标题栏之下唯一的一行工具条。
//!
//! 目标和安全标记在左；格式化、执行计划、更多、事务依次靠右，运行按钮固定在最右端。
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
            // 平时只有文字，悬停才浮出底色。生产和缺失状态优先显示警示。
            .when(context.missing, |this| this.bg(p.warn_soft))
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
            actions = actions.child(self.query.read(cx).render_assist(compact, &self.query));
        }
        // 事务与次要工具保持在右侧，活动事务仍有自己的风险提示条。
        if let Some(transaction) = self.transaction_quick(cx) {
            actions = actions.child(transaction);
        }
        if context.has_item() {
            match context.kind {
                WorkItemKind::Query => {
                    let running = context.running || self.query.read(cx).busy();
                    actions = actions.child(self.run_control(running, compact, &p, cx));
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
            // 查询页的工具条与编辑器连成一片；其他页下面是表头或列表，需要一条分界。
            .when(context.kind != WorkItemKind::Query, |this| this.border_b_1().border_color(p.line_soft))
            .child(target)
            .child(div().flex_1().min_w(px(Space::ZERO)))
            .child(actions);
        Some(bar.into_any_element())
    }

    /// 查询的运行控件：一个主按钮加下拉，执行中原位换成停止，等待风险确认时原位说明。
    /// 主按钮的文案就是它要执行的范围：有选区是选中部分，否则是光标所在的语句。
    #[inline(never)]
    fn run_control(&self, running: bool, compact: bool, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        use gpui_kit::assets::IconName;
        let locale = self.model.locale();
        let with_chord = |key: &str, command: &str| {
            let text = i18n::text(locale, key);
            SharedString::from(match crate::app::keymap::command_chord(command) {
                Some(chord) => format!("{text} · {}", kit::shortcut(chord)),
                None => text,
            })
        };
        if running {
            let state = div()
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
                .when(!compact, |this| this.child(self.t("query.status.running")));
            let stop = kit::danger_button("context-act-stop", Some(IconName::Square), self.t("ui.query.stop"), act("request-cancel", cx))
                .tooltip(with_chord("ui.query.stop", "request-cancel"));
            return div().flex().items_center().gap(px(Space::SM)).child(state).child(stop).into_any_element();
        }
        let query = self.query.read(cx);
        if query.awaiting_risk_confirmation() {
            return kit::secondary_button(
                "context-act-awaiting-confirm",
                Some(IconName::TriangleAlert),
                SharedString::from(crate::app::views::query::QueryPane::risk_waiting_label(locale)),
                |_, _, _| {},
            )
            .tooltip(self.t("shell.tabs.awaitingConfirm"))
            .into_any_element();
        }
        let selected = query.has_run_selection(cx);
        let (label_key, tip_key) = if selected {
            ("query.run.selection", "query.run.selectionTip")
        } else {
            (if compact { "ui.query.run" } else { "query.run.current" }, "query.editor.menu.runCurrent")
        };
        let mut run = kit::primary_button("context-act-run", Some(IconName::Play), self.t(label_key), act("execute-query", cx))
            .tooltip(with_chord(tip_key, "execute-query"));
        if let Some(chord) = crate::app::keymap::command_chord("execute-query").filter(|_| !compact) {
            run = run.hint(kit::shortcut(chord));
        }
        // 两段共用一块底色，中间一条细线：看起来是一个控件，点击范围各自独立。
        div()
            .id("context-run-control")
            .test_support()
            .flex_none()
            .flex()
            .items_center()
            .rounded(px(Radius::CONTROL))
            .bg(p.accent)
            .child(run)
            .child(div().flex_none().w(px(1.)).h(px(IconSize::CONTROL)).bg(p.on_accent.opacity(0.35)))
            .child(self.run_menu(selected, cx))
            .into_any_element()
    }

    /// 其他执行方式：只执行当前语句（忽略选区）、执行全部。
    #[inline(never)]
    fn run_menu(&self, selected: bool, cx: &mut Context<Self>) -> AnyElement {
        use gpui_kit::assets::IconName;
        use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
        let locale = self.model.locale();
        let owner = cx.entity().downgrade();
        kit::primary_menu_button("context-act-run-menu")
            .h(px(self.metrics().control_h))
            .icon(IconName::ChevronDown)
            .tooltip(self.t("query.run.more"))
            .accessibility_label(self.t("query.run.more"))
            .dropdown_menu_with_anchor(gpui_kit::Anchor::TopRight, move |menu, _, _| {
                let item = |id: &'static str, command: &'static str, icon: IconName, key: &'static str| {
                    let owner = owner.clone();
                    let label = SharedString::from(i18n::text(locale, key));
                    let chord = crate::app::keymap::command_chord(command).map(|chord| SharedString::from(kit::shortcut(chord)));
                    PopupMenuItem::element(move |_, cx| {
                        let p = Palette::of(cx);
                        kit::popup_menu_row(Some(icon), label.clone(), chord.clone(), false, &p).id(id).test_support()
                    })
                    .on_click(move |_, _, cx| {
                        if let Some(owner) = owner.upgrade() {
                            owner.update(cx, |this, cx| {
                                this.perform(command, cx);
                                // 开始执行后下拉按钮立刻换成停止，弹层没有地方归还焦点：由这里交回编辑器。
                                // 要填变量或确认风险时，查询页会把它转给输入框或确认框。
                                if !this.has_transient_overlay(cx) {
                                    this.focus_query_editor(cx);
                                }
                            });
                        }
                    })
                };
                let menu = if selected {
                    menu.item(item("context-act-run-selection", "execute-query", IconName::Play, "query.run.selection"))
                } else {
                    menu
                };
                menu.item(item("context-act-run-current", "run-current", IconName::CornerDownLeft, "query.run.current"))
                    .item(item("context-act-run-script", "run-script", IconName::ListOrdered, "query.run.all"))
            })
            .into_any_element()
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
