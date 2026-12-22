//! 查询诊断的共享呈现模型（ADR-6）。
//!
//! 结果语句卡、消息页、编辑器摘要与查询上下文栏都从同一批 `StatementView` / `LogEntry`
//! 事实派生诊断，不各自重写错误文本。服务器/驱动原文只出现一次；本地化的是类别、来源、
//! 写入结果、位置与下一步动作。位置与错误码只认引擎/驱动确实给出的字段，不从消息里猜测。

use gpui_kit::assets::IconName;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    div, px, AnyElement, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _,
    Styled as _, TestSupportExt as _,
};

use crate::error_info::{ErrorAt, ErrorCategory, ErrorInfo, FailureSource, RecoveryAction, StatementEffect, WriteOutcome};
use crate::i18n::{self, Locale};
use crate::query::commands::{BatchState, StatementState};
use crate::query::desk::{CancelSummary, LogEntry, StatementView, Target};
use crate::ui::kit::{self, Metrics, Palette, Radius, Space, TypeScale};

use super::QueryPane;

/// 一条语句的保守效果分类：非 SQL 工作台先看适配器命令白名单，其余走共享 SQL 分类。
pub fn statement_effect(engine: &str, sql: &str) -> StatementEffect {
    crate::adapters::query::command_engine_effect(engine, sql).unwrap_or_else(|| crate::query::split::statement_effect(engine, sql))
}

/// 从一条语句结果取共享的 [`ErrorInfo`]；优先使用执行层透传的结构化诊断，
/// 只有旧路径（测试替身或早期结果）没有这份材料时才保守派生。
pub fn derive_info(view: &StatementView, statement: Option<usize>, engine: &str) -> Option<ErrorInfo> {
    if let Some(stored) = view.error.clone() {
        let mut info = stored;
        info.statement = statement;
        if info.result_set.is_none() {
            info.result_set = view.result_set;
        }
        if info.sent_sql.is_none() {
            info.sent_sql = view.sent_sql.clone();
        }
        if info.code.is_none() {
            info.code = view.error_code.clone().filter(|code| !code.trim().is_empty());
        }
        if info.position.is_none() {
            info.position = view.error_at;
        }
        return Some(info);
    }
    let state = view.state();
    if matches!(state, StatementState::Pending | StatementState::Running | StatementState::Ok | StatementState::Skipped) {
        return None;
    }
    let position = view.error_at;
    let code = view.error_code.clone().filter(|code| !code.trim().is_empty());
    let partial = view.result_set.is_some() || !view.rows.is_empty();
    derive_parts(view.status.as_str(), &view.message, &view.sql, code, position, statement, view.result_set, view.sent_sql.clone(), engine, partial)
}

/// 消息页的一条失败记录：有对应语句结果时复用它的结构化诊断与语句号，否则按记录自身派生。
pub fn derive_entry_info(entry: &LogEntry, view: Option<&StatementView>, engine: &str) -> Option<ErrorInfo> {
    if let Some(view) = view {
        let mut info = derive_info(view, entry.statement, engine)?;
        info.statement = entry.statement;
        if info.result_set.is_none() {
            info.result_set = entry.result_set;
        }
        if info.sent_sql.is_none() {
            info.sent_sql = entry.sent_sql.clone();
        }
        return Some(info);
    }
    let partial = entry.result_set.is_some();
    let info = derive_parts(entry.status.as_str(), &entry.message, &entry.sql, None, None, entry.statement, entry.result_set, entry.sent_sql.clone(), engine, partial)?;
    Some(info)
}

#[allow(clippy::too_many_arguments)]
fn derive_parts(
    status: &str,
    message: &str,
    sql: &str,
    code: Option<String>,
    position: Option<ErrorAt>,
    statement: Option<usize>,
    result_set: Option<(usize, usize)>,
    sent_sql: Option<String>,
    engine: &str,
    partial: bool,
) -> Option<ErrorInfo> {
    let state = StatementState::from_wire(status);
    if matches!(state, StatementState::Pending | StatementState::Running | StatementState::Ok | StatementState::Skipped) {
        return None;
    }
    if state == StatementState::Error && result_set.is_some_and(|(at, _)| at > 0) && message.trim().is_empty() && code.is_none() && position.is_none() {
        return None;
    }
    let effect = statement_effect(engine, sql);
    let mut failure = crate::query::exec::Failure::plain(message.to_owned()).with_position(position).with_code(code.clone());
    match state {
        StatementState::Error => {
            // 服务器明确拒绝，但结构化 ErrorInfo 的分类材料可能没有到达视图层：
            // 只有完全没有结构化码时才允许通用文本回退识别超时/断连；有码时不猜分类。
            if code.is_some() {
                failure = failure.with_signal(FailureSource::Server, ErrorCategory::Unrecognized);
            }
        }
        StatementState::Cancelled => {
            failure = failure.with_signal(FailureSource::Cancelled, ErrorCategory::Cancelled);
        }
        StatementState::Unknown | StatementState::Unrecognized => {}
        _ => return None,
    }
    let cancel_requested = state == StatementState::Cancelled;
    let (_, mut info) = crate::query::exec::classify_failure_with(engine, sql, &failure, cancel_requested);
    if state == StatementState::Error && info.source == FailureSource::Unknown && info.category == ErrorCategory::Unrecognized {
        info.source = FailureSource::Server;
        info.category = ErrorCategory::Unrecognized;
        info.write_outcome = crate::error_info::write_outcome(info.effect, info.source);
    }
    // 存储过程/多结果集已经返回部分结果后再失败：不能断言写入被拒绝，保守归入未知。
    if info.effect.may_write() && partial && info.write_outcome == WriteOutcome::Rejected {
        info.write_outcome = WriteOutcome::Unknown;
    }
    info.effect = effect;
    info.statement = statement;
    info.result_set = result_set;
    info.sent_sql = sent_sql;
    Some(info)
}

pub fn category_key(category: ErrorCategory) -> &'static str {
    match category {
        ErrorCategory::Syntax => "query.diagnostic.category.syntax",
        ErrorCategory::MissingObject => "query.diagnostic.category.missingObject",
        ErrorCategory::MissingColumn => "query.diagnostic.category.missingColumn",
        ErrorCategory::TypeOrConstraint => "query.diagnostic.category.typeOrConstraint",
        ErrorCategory::Permission => "query.diagnostic.category.permission",
        ErrorCategory::Authentication => "query.diagnostic.category.authentication",
        ErrorCategory::TransactionAborted => "query.diagnostic.category.transactionAborted",
        ErrorCategory::Timeout => "query.diagnostic.category.timeout",
        ErrorCategory::ConnectionLost => "query.diagnostic.category.connectionLost",
        ErrorCategory::Cancelled => "query.diagnostic.category.cancelled",
        ErrorCategory::ReadOnly => "query.diagnostic.category.readOnly",
        ErrorCategory::RiskBlocked => "query.diagnostic.category.riskBlocked",
        ErrorCategory::Unrecognized => "query.diagnostic.category.unrecognized",
    }
}

pub fn source_key(source: FailureSource) -> &'static str {
    match source {
        FailureSource::Server => "query.diagnostic.source.server",
        FailureSource::Transport => "query.diagnostic.source.transport",
        FailureSource::Timeout => "query.diagnostic.source.timeout",
        FailureSource::Cancelled => "query.diagnostic.source.cancelled",
        FailureSource::ReadOnly => "query.diagnostic.source.readOnly",
        FailureSource::Risk => "query.diagnostic.source.risk",
        FailureSource::LocalValidation => "query.diagnostic.source.localValidation",
        FailureSource::Unknown => "query.diagnostic.source.unknown",
    }
}

pub fn write_outcome_key(outcome: WriteOutcome) -> &'static str {
    match outcome {
        WriteOutcome::NotApplicable => "query.diagnostic.write.notApplicable",
        WriteOutcome::NotSent => "query.diagnostic.write.notSent",
        WriteOutcome::Rejected => "query.diagnostic.write.rejected",
        WriteOutcome::Unknown => "query.diagnostic.write.unknown",
    }
}

pub fn action_key(action: RecoveryAction) -> &'static str {
    match action {
        RecoveryAction::Locate => "query.diagnostic.action.locate",
        RecoveryAction::CopyRaw => "query.diagnostic.action.copy",
        RecoveryAction::ShowExecutedSql => "query.diagnostic.action.showSql",
        RecoveryAction::Retry => "query.diagnostic.action.retry",
        RecoveryAction::Reconnect => "query.diagnostic.action.reconnect",
        RecoveryAction::EditTarget => "query.diagnostic.action.editTarget",
        RecoveryAction::EditConnection => "query.diagnostic.action.editConnection",
        RecoveryAction::ShowTransaction => "query.diagnostic.action.showTransaction",
    }
}

pub fn summary(locale: Locale, info: &ErrorInfo) -> String {
    i18n::text(locale, category_key(info.category))
}

/// 位置只显示引擎确实提供的事实；没有位置时明确说明，不编造行号或字符。
pub fn position_text(locale: Locale, position: Option<ErrorAt>) -> String {
    match position {
        Some(ErrorAt::Char(at)) => i18n::fill(&i18n::text(locale, "query.diagnostic.position.char"), &[("pos", &at.to_string())]),
        Some(ErrorAt::Line(line)) => i18n::fill(&i18n::text(locale, "query.diagnostic.position.line"), &[("line", &line.to_string())]),
        None => i18n::text(locale, "query.diagnostic.position.none"),
    }
}

/// 一条诊断的结构化元信息：来源、类别、错误码、写入结果与引擎给出的位置。
pub fn meta_text(locale: Locale, info: &ErrorInfo) -> String {
    let mut parts = vec![
        i18n::fill(&i18n::text(locale, "query.diagnostic.source"), &[("source", &i18n::text(locale, source_key(info.source)))]),
        i18n::fill(&i18n::text(locale, "query.diagnostic.category"), &[("category", &i18n::text(locale, category_key(info.category)))]),
    ];
    if let Some(code) = info.code.as_deref().filter(|code| !code.trim().is_empty()) {
        parts.push(i18n::fill(&i18n::text(locale, "query.diagnostic.code"), &[("code", code)]));
    } else if let Some(code) = crate::adapters::query::error_code(&info.raw_message) {
        // 没有结构化错误码时的文本回退：明确标注为推断码，不写进 ErrorInfo.code，也不与结构化字段混用。
        parts.push(i18n::fill(&i18n::text(locale, "query.diagnostic.codeInferred"), &[("code", &code)]));
    }
    parts.push(i18n::fill(
        &i18n::text(locale, "query.diagnostic.write"),
        &[("outcome", &i18n::text(locale, write_outcome_key(info.write_outcome)))],
    ));
    parts.push(i18n::fill(&i18n::text(locale, "query.diagnostic.position"), &[("position", &position_text(locale, info.position))]));
    parts.join(" · ")
}

/// 复制语义统一：服务器/驱动原文逐字复制；本地错误没有原文时复制本地化原因，不拼错误码。
pub fn copy_text(locale: Locale, info: &ErrorInfo) -> String {
    if !info.raw_message.trim().is_empty() {
        info.raw_message.clone()
    } else {
        summary(locale, info)
    }
}

/// 取消摘要的统一短状态（上下文栏、结果头共用）。未确认的取消不写成最终结果。
pub fn cancel_summary_label(locale: Locale, summary: &CancelSummary) -> String {
    if summary.current_completed {
        if summary.not_sent > 0 {
            i18n::fill(
                &i18n::text(locale, "query.cancel.currentCompleted"),
                &[
                    ("count", &summary.not_sent.to_string()),
                    ("skipped", &i18n::text(locale, "query.log.skipped")),
                ],
            )
        } else {
            i18n::text(locale, "query.log.ok")
        }
    } else if summary.failed() || summary.terminal == Some(BatchState::Error) {
        i18n::text(locale, "query.cancel.failed")
    } else if summary.pending() {
        format!("{}…", i18n::text(locale, "query.run.cancel"))
    } else if summary.confirmed() || summary.terminal == Some(BatchState::Cancelled) {
        i18n::text(locale, "query.status.cancelled")
    } else {
        i18n::text(locale, "query.log.unknown")
    }
}

/// 查询文本目标的可读形式：连接名 › 库/模式。
pub fn target_text(target: Option<&Target>) -> String {
    let Some(target) = target else {
        return String::new();
    };
    let owner = if target.connection_name.is_empty() { &target.connection_id } else { &target.connection_name };
    let mut scope = target.database.clone();
    if !target.schema.is_empty() {
        if !scope.is_empty() {
            scope.push('.');
        }
        scope.push_str(&target.schema);
    }
    match (owner.is_empty(), scope.is_empty()) {
        (true, _) => scope,
        (_, true) => owner.clone(),
        _ => format!("{owner} › {scope}"),
    }
}

/// 当前结果的来源目标发生了变化（连接/库/模式不一致）。
pub fn target_differs(from: Option<&Target>, now: Option<&Target>) -> bool {
    let (Some(from), Some(now)) = (from, now) else {
        return false;
    };
    from.connection_id != now.connection_id || from.database != now.database || from.schema != now.schema
}

/// 多语句/多结果集的统一身份标题：语句序号从 1 起，多结果集标注 a/b。
pub fn statement_identity(locale: Locale, statement: Option<usize>, result_set: Option<(usize, usize)>) -> String {
    let Some(index) = statement else {
        return i18n::text(locale, "query.log.run");
    };
    let base = format!("{} {}", i18n::text(locale, "query.results.statement"), index + 1);
    match result_set {
        Some((at, total)) if total > 1 => i18n::fill(&i18n::text(locale, "query.diagnostic.resultSet"), &[("base", &base), ("at", &(at + 1).to_string()), ("total", &total.to_string())]),
        _ => base,
    }
}

/// 诊断动作行：定位/复制/重试/重连/目标/连接/事务。按钮都是真实可聚焦控件。
#[allow(clippy::too_many_arguments)]
pub fn render_actions(
    info: &ErrorInfo,
    statement: Option<usize>,
    pinned: Option<u64>,
    copy: String,
    locatable: bool,
    draft_matches: bool,
    locate_id: &str,
    copy_id: &str,
    id_prefix: &str,
    locale: Locale,
    entity: &Entity<QueryPane>,
) -> AnyElement {
    render_action_list(info.recovery_actions(), statement, pinned, copy, locatable, draft_matches, locate_id, copy_id, id_prefix, locale, entity)
}

#[allow(clippy::too_many_arguments)]
fn render_action_list(
    actions: Vec<RecoveryAction>,
    statement: Option<usize>,
    pinned: Option<u64>,
    copy: String,
    locatable: bool,
    draft_matches: bool,
    locate_id: &str,
    copy_id: &str,
    id_prefix: &str,
    locale: Locale,
    entity: &Entity<QueryPane>,
) -> AnyElement {
    let mut row = div().id(SharedString::from(format!("{id_prefix}-actions"))).test_support().flex().flex_wrap().items_center().gap(px(Space::MD));
    let no_position = i18n::text(locale, "query.diagnostic.reason.noPosition");
    let draft_changed = i18n::text(locale, "query.diagnostic.reason.draftChanged");
    let has_target = statement.is_some() || pinned.is_some();
    for action in actions {
        let label = i18n::text(locale, action_key(action));
        match action {
            RecoveryAction::Locate => {
                let locate = entity.clone();
                let reason = if !draft_matches {
                    Some(draft_changed.clone())
                } else if !locatable || !has_target {
                    Some(no_position.clone())
                } else {
                    None
                };
                let button = kit::danger_soft_button(SharedString::from(locate_id.to_owned()), Some(IconName::Crosshair), label, move |_, _, cx| {
                    locate.update(cx, |pane, cx| match pinned {
                        Some(pin) => pane.perform_pinned_diagnostic_action(pin, RecoveryAction::Locate, None, cx),
                        None => pane.perform_diagnostic_action(RecoveryAction::Locate, statement, None, cx),
                    });
                })
                .small();
                row = row.child(if let Some(reason) = reason {
                    button.disabled(true).tooltip(SharedString::from(reason)).into_any_element()
                } else {
                    button.into_any_element()
                });
            }
            RecoveryAction::CopyRaw => {
                let copy_text = copy.clone();
                let target = entity.clone();
                row = row.child(
                    kit::secondary_button(SharedString::from(copy_id.to_owned()), Some(IconName::Copy), label, move |_, _, cx| {
                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(copy_text.clone()));
                        target.update(cx, |pane, cx| {
                            pane.desk.set_active_note(&i18n::text(pane.locale, "query.errors.copied"));
                            cx.notify();
                        });
                    })
                    .small(),
                );
            }
            RecoveryAction::ShowExecutedSql => {
                // 失败语句卡与消息条目都已经展示实际发送的 SQL；动作仍完整列出并说明已显示。
                let reason = i18n::text(locale, "query.diagnostic.reason.sqlShown");
                row = row.child(
                    kit::tool_button(SharedString::from(format!("{id_prefix}-show-sql")), Some(IconName::SquareTerminal), label, |_, _, _| {})
                        .xsmall()
                        .disabled(true)
                        .tooltip(SharedString::from(reason)),
                );
            }
            _ => {
                let (id, icon) = match action {
                    RecoveryAction::Retry => (format!("{id_prefix}-retry"), Some(IconName::RefreshCw)),
                    RecoveryAction::Reconnect => (format!("{id_prefix}-reconnect"), Some(IconName::Plug)),
                    RecoveryAction::EditTarget => (format!("{id_prefix}-target"), Some(IconName::Database)),
                    RecoveryAction::EditConnection => (format!("{id_prefix}-connection"), Some(IconName::Settings)),
                    RecoveryAction::ShowTransaction => (format!("{id_prefix}-transaction"), Some(IconName::Layers)),
                    _ => (format!("{id_prefix}-action"), None),
                };
                let target = entity.clone();
                let disabled = action == RecoveryAction::Retry && (!draft_matches || !has_target);
                let tooltip = if disabled { SharedString::from(draft_changed.clone()) } else { SharedString::from(label.clone()) };
                row = row.child(
                    kit::secondary_button(SharedString::from(id), icon, label, move |_, _, cx| {
                        target.update(cx, |pane, cx| match pinned {
                            Some(pin) => pane.perform_pinned_diagnostic_action(pin, action, None, cx),
                            None => pane.perform_diagnostic_action(action, statement, None, cx),
                        });
                    })
                    .small()
                    .disabled(disabled)
                    .tooltip(tooltip),
                );
            }
        }
    }
    row.into_any_element()
}

/// 统一的诊断块：类别摘要 + 结构化元信息 + 原始消息（只此一次）+ 动作。
/// 调用方负责放置实际发送 SQL/改写说明与整体卡片容器。
#[allow(clippy::too_many_arguments)]
pub fn render_body(
    info: &ErrorInfo,
    statement: Option<usize>,
    pinned: Option<u64>,
    locatable: bool,
    draft_matches: bool,
    raw_id: &str,
    meta_id: &str,
    locate_id: &str,
    copy_id: &str,
    id_prefix: &str,
    locale: Locale,
    p: &Palette,
    metrics: Metrics,
    entity: &Entity<QueryPane>,
) -> AnyElement {
    let _ = metrics;
    let header = i18n::fill(&i18n::text(locale, "query.diagnostic.summary"), &[("summary", &summary(locale, info))]);
    let meta = meta_text(locale, info);
    let raw = if info.raw_message.trim().is_empty() {
        i18n::text(locale, "query.diagnostic.rawEmpty")
    } else {
        info.raw_message.clone()
    };
    let copy = copy_text(locale, info);
    let actions = render_actions(info, statement, pinned, copy, locatable, draft_matches, locate_id, copy_id, id_prefix, locale, entity);
    div()
        .flex()
        .flex_col()
        .gap(px(Space::MD))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(Space::SM))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(Space::SM))
                        .child(
                            div()
                                .flex_none()
                                .size(px(kit::HitArea::INLINE + Space::XS))
                                .rounded(px(Radius::CONTROL))
                                .bg(p.danger_soft)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(kit::icon(IconName::CircleAlert, kit::IconSize::CONTROL, p.danger)),
                        )
                        .child(
                            div()
                                .text_size(px(TypeScale::MD))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child(SharedString::from(header)),
                        )
                        .when_some(info.code.clone().filter(|code| !code.trim().is_empty()), |this, code| {
                            this.child(kit::pill(SharedString::from(format!("{} {code}", i18n::text(locale, "query.diagnostic.codeLabel"))), p.danger, p.danger_soft))
                        })
                        .when_some(info.result_set.filter(|(_, total)| *total > 1), |this, (at, total)| {
                            this.child(kit::pill(
                                SharedString::from(i18n::fill(&i18n::text(locale, "query.diagnostic.resultSetShort"), &[("at", &(at + 1).to_string()), ("total", &total.to_string())])),
                                p.text_muted,
                                p.badge,
                            ))
                        }),
                )
                .child(actions),
        )
        .child(
            div()
                .id(SharedString::from(meta_id.to_owned()))
                .test_support()
                .aria_label(SharedString::from(meta.clone()))
                .min_w_0()
                .text_size(px(TypeScale::XS))
                .text_color(p.text_faint)
                .child(SharedString::from(meta)),
        )
        .child(
            div()
                .id(SharedString::from(raw_id.to_owned()))
                .test_support()
                .aria_label(SharedString::from(raw.clone()))
                .flex()
                .items_stretch()
                .rounded(px(Radius::CONTROL))
                .bg(p.sunken)
                .border_1()
                .border_color(p.line_soft)
                .overflow_hidden()
                .child(div().flex_none().w(px(Space::XXS)).bg(p.danger))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .px(px(Space::LG))
                        .py(px(Space::MD))
                        .text_size(px(TypeScale::SM))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text)
                        .when(!info.raw_message.trim().is_empty(), |this| {
                            this.child(kit::selectable_text(SharedString::from(format!("{raw_id}-text")), SharedString::from(info.raw_message.clone())))
                        })
                        .when(info.raw_message.trim().is_empty(), |this| {
                            this.child(SharedString::from(i18n::text(locale, "query.diagnostic.rawEmpty")))
                        }),
                ),
        )
        .when_some(info.detail.clone().filter(|detail| !detail.trim().is_empty()), |this, detail| {
            let label = i18n::fill(&i18n::text(locale, "query.diagnostic.detail"), &[("detail", &detail)]);
            this.child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-detail")))
                    .test_support()
                    .aria_label(SharedString::from(label.clone()))
                    .flex()
                    .items_start()
                    .gap(px(Space::SM))
                    .px(px(Space::MD))
                    .py(px(Space::XS))
                    .text_size(px(TypeScale::SM))
                    .text_color(p.text_muted)
                    .child(kit::icon(IconName::Info, kit::IconSize::INLINE, p.text_faint))
                    .child(div().flex_none().font_weight(FontWeight::MEDIUM).text_color(p.text_faint).child(SharedString::from(i18n::text(locale, "query.diagnostic.detailLabel"))))
                    .child(kit::selectable_text(SharedString::from(format!("{id_prefix}-detail-text")), SharedString::from(detail))),
            )
        })
        .when_some(info.hint.clone().filter(|hint| !hint.trim().is_empty()), |this, hint| {
            let label = i18n::fill(&i18n::text(locale, "query.diagnostic.hint"), &[("hint", &hint)]);
            this.child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-hint")))
                    .test_support()
                    .aria_label(SharedString::from(label.clone()))
                    .flex()
                    .items_start()
                    .gap(px(Space::SM))
                    .rounded(px(Radius::CONTROL))
                    .bg(p.accent_soft.opacity(0.55))
                    .px(px(Space::MD))
                    .py(px(Space::SM))
                    .text_size(px(TypeScale::SM))
                    .text_color(p.text)
                    .child(kit::icon(IconName::Sparkles, kit::IconSize::INLINE, p.accent_text))
                    .child(div().flex_none().font_weight(FontWeight::MEDIUM).text_color(p.accent_text).child(SharedString::from(i18n::text(locale, "query.diagnostic.hintLabel"))))
                    .child(kit::selectable_text(SharedString::from(format!("{id_prefix}-hint-text")), SharedString::from(hint))),
            )
        })
        .when(info.inferred, |this| {
            this.child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-inferred")))
                    .test_support()
                    .text_size(px(TypeScale::XS))
                    .text_color(p.text_faint)
                    .child(SharedString::from(i18n::text(locale, "query.diagnostic.inferred"))),
            )
        })
        .into_any_element()
}

/// 本地拦截/风险取消的共享诊断材料：来源/类别/写入结果是结构化事实，原因是本地化文案。
#[derive(Clone, Debug)]
pub struct LocalDiagnostic {
    pub info: ErrorInfo,
    pub reason: String,
    pub sql: Option<String>,
    pub statement: Option<usize>,
    pub target: Option<Target>,
}

/// 本地拦截的统一诊断卡：类别摘要、来源/写入结果、失败语句/目标/文本、原因与下一步动作。
pub fn render_local_card(
    local: &LocalDiagnostic,
    locale: Locale,
    p: &Palette,
    metrics: Metrics,
    entity: &Entity<QueryPane>,
) -> AnyElement {
    let _ = metrics;
    let risk = matches!(local.info.source, FailureSource::Risk);
    let tone = if risk { p.warn } else { p.danger };
    let bg = if risk { p.warn_soft } else { p.danger_soft };
    let header = i18n::fill(&i18n::text(locale, "query.diagnostic.summary"), &[("summary", &summary(locale, &local.info))]);
    let meta = meta_text(locale, &local.info);
    let mut actions = local.info.recovery_actions();
    actions.retain(|action| !matches!(action, RecoveryAction::Retry | RecoveryAction::Locate));
    if local.info.source == FailureSource::LocalValidation && !actions.contains(&RecoveryAction::EditTarget) {
        actions.push(RecoveryAction::EditTarget);
    }
    let action_row = render_action_list(actions, None, None, local.reason.clone(), false, true, "query-local-locate", "query-local-copy", "query-local", locale, entity);
    let mut card = div()
        .id("query-local-diagnostic")
        .test_support()
        .role(gpui_kit::Role::Group)
        .aria_label(SharedString::from(header.clone()))
        .flex()
        .flex_col()
        .gap(px(Space::SM))
        .p(px(Space::LG))
        .rounded(px(Radius::PANEL))
        .border_1()
        .border_color(tone)
        .bg(bg)
        .min_w_0()
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(Space::SM))
                .text_size(px(TypeScale::SM))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(tone)
                .child(kit::icon(IconName::TriangleAlert, 14., tone))
                .child(SharedString::from(header)),
        )
        .child(
            div()
                .id("query-local-meta")
                .test_support()
                .aria_label(SharedString::from(meta.clone()))
                .text_size(px(TypeScale::XS))
                .text_color(p.text_muted)
                .min_w_0()
                .child(SharedString::from(meta)),
        );
    if let Some(index) = local.statement {
        card = card.child(
            div()
                .id("query-local-statement")
                .test_support()
                .aria_label(SharedString::from(i18n::fill(&i18n::text(locale, "query.local.statement"), &[("index", &(index + 1).to_string())])))
                .text_size(px(TypeScale::XS))
                .text_color(p.text_muted)
                .child(SharedString::from(i18n::fill(&i18n::text(locale, "query.local.statement"), &[("index", &(index + 1).to_string())]))),
        );
    }
    if let Some(target) = local.target.as_ref().filter(|target| !target.connection_id.is_empty()) {
        let text = diagnostic_target_text(locale, target);
        card = card.child(
            div()
                .id("query-local-target-info")
                .test_support()
                .aria_label(SharedString::from(text.clone()))
                .text_size(px(TypeScale::XS))
                .text_color(p.text_muted)
                .child(SharedString::from(text)),
        );
    }
    if let Some(sql) = local.sql.as_deref().filter(|sql| !sql.trim().is_empty()) {
        card = card.child(
            div()
                .id("query-local-sql")
                .test_support()
                .aria_label(SharedString::from(sql.to_owned()))
                .rounded(px(Radius::CONTROL))
                .bg(p.sunken)
                .px(px(Space::MD))
                .py(px(Space::SM))
                .text_size(px(TypeScale::XS))
                .text_color(p.text)
                .child(kit::selectable_text("query-local-sql-text", SharedString::from(sql.to_owned()))),
        );
    }
    card.child(
        div()
            .id("query-local-reason")
            .test_support()
            .aria_label(SharedString::from(local.reason.clone()))
            .text_size(px(TypeScale::SM))
            .text_color(tone)
            .child(kit::selectable_text("query-local-reason-text", SharedString::from(local.reason.clone()))),
    )
    .child(action_row)
    .into_any_element()
}

fn diagnostic_target_text(locale: Locale, target: &Target) -> String {
    i18n::fill(&i18n::text(locale, "query.local.target"), &[("target", &target_text(Some(target)))])
}

/// 当前结果视图在结果头里的短状态（和上下文栏共用同一批枚举）。
pub fn batch_status_key(state: BatchState, running: bool) -> &'static str {
    match state {
        BatchState::Starting | BatchState::Running if running => "query.diagnostic.state.running",
        BatchState::CancelRequested if running => "query.diagnostic.state.cancelling",
        BatchState::AwaitingDecision => "query.diagnostic.state.paused",
        BatchState::Done => "query.diagnostic.state.done",
        BatchState::Error => "query.diagnostic.state.failed",
        BatchState::Cancelled => "query.diagnostic.state.cancelled",
        BatchState::Unknown | BatchState::Unrecognized => "query.diagnostic.state.unknown",
        BatchState::Starting | BatchState::Running => "query.diagnostic.state.running",
        BatchState::CancelRequested => "query.diagnostic.state.cancelling",
    }
}

/// 结果动作不可用的原因（结果头/上下文栏/按钮提示共用，不静默隐藏）。
pub fn action_reason_key(reason: ActionBlocked) -> &'static str {
    match reason {
        ActionBlocked::Running => "query.action.reason.running",
        ActionBlocked::NoResult => "query.action.reason.noResult",
        ActionBlocked::NotCurrent => "query.action.reason.notCurrent",
        ActionBlocked::AlreadyPinned => "query.action.reason.alreadyPinned",
        ActionBlocked::MultipleStatements => "query.action.reason.multipleStatements",
        ActionBlocked::NotPageable => "query.action.reason.notPageable",
        ActionBlocked::TargetChanged => "query.action.reason.targetChanged",
        ActionBlocked::DraftChanged => "query.action.reason.draftChanged",
        ActionBlocked::NoPosition => "query.action.reason.noPosition",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionBlocked {
    Running,
    NoResult,
    NotCurrent,
    AlreadyPinned,
    MultipleStatements,
    NotPageable,
    TargetChanged,
    DraftChanged,
    NoPosition,
}

pub fn reason_text(locale: Locale, reason: ActionBlocked) -> String {
    i18n::text(locale, action_reason_key(reason))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(status: &str, message: &str, code: Option<&str>, at: Option<ErrorAt>, sql: &str) -> StatementView {
        StatementView {
            sql: sql.to_owned(),
            sent_sql: None,
            rewrite: None,
            rewrite_anchor: None,
            status: status.to_owned(),
            message: message.to_owned(),
            columns: Vec::new(),
            rows: Vec::new(),
            truncated: false,
            affected: None,
            elapsed_ms: Some(1),
            error_at: at,
            error_code: code.map(str::to_owned),
            error: None,
            range: None,
            error_mark: None,
            result_set: None,
        }
    }

    #[test]
    fn server_errors_keep_raw_message_code_position_and_conservative_write_outcome() {
        let failed = view("error", "syntax error at or near \"form\"", Some("42601"), Some(ErrorAt::Char(12)), "select * form t");
        let info = derive_info(&failed, Some(1), "").expect("failure");
        assert_eq!(info.raw_message, "syntax error at or near \"form\"");
        assert_eq!(info.code.as_deref(), Some("42601"));
        assert_eq!(info.position, Some(ErrorAt::Char(12)));
        assert_eq!(info.source, FailureSource::Server);
        assert_eq!(info.category, ErrorCategory::Unrecognized, "适配器分类材料未到视图层时不猜测分类");
        assert_eq!(info.write_outcome, WriteOutcome::Rejected);
        assert_eq!(info.statement, Some(1));
        assert_eq!(copy_text(Locale::En, &info), info.raw_message);
        let meta = meta_text(Locale::En, &info);
        assert!(meta.contains("42601") && meta.contains("Char") && meta.contains("12"), "{meta}");
    }

    #[test]
    fn stored_error_info_wins_over_text_fallback_and_keeps_detail_hint_and_result_set() {
        let mut failed = view("error", "relation \"missing\" does not exist", Some("42P01"), Some(ErrorAt::Char(9)), "select * from missing");
        failed.result_set = Some((1, 2));
        failed.error = Some(ErrorInfo {
            source: FailureSource::Server,
            category: ErrorCategory::MissingObject,
            raw_message: "relation \"missing\" does not exist".to_owned(),
            code: Some("42P01".to_owned()),
            detail: Some("missing is not in schema public".to_owned()),
            hint: Some("check the relation name".to_owned()),
            position: Some(ErrorAt::Char(9)),
            write_outcome: WriteOutcome::Rejected,
            effect: StatementEffect::ProvenReadOnly,
            statement: Some(0),
            result_set: None,
            sent_sql: Some("select * from missing limit 100".to_owned()),
            inferred: false,
        });
        let info = derive_info(&failed, Some(4), "postgres").expect("failure");
        assert_eq!(info.category, ErrorCategory::MissingObject, "结构化类别优先于文本回退");
        assert_eq!(info.detail.as_deref(), Some("missing is not in schema public"));
        assert_eq!(info.hint.as_deref(), Some("check the relation name"));
        assert_eq!(info.statement, Some(4), "调用方给逻辑语句号");
        assert_eq!(info.result_set, Some((1, 2)));
        assert_eq!(info.sent_sql.as_deref(), Some("select * from missing limit 100"));
        assert!(!info.inferred);
    }

    #[test]
    fn timeout_unknown_on_a_write_is_conservative_and_read_is_not_marked_unknown() {
        let write = view("unknown", "canceling statement due to statement timeout", None, None, "update orders set total = 0");
        let info = derive_info(&write, None, "").expect("unknown");
        assert_eq!(info.source, FailureSource::Timeout);
        assert_eq!(info.category, ErrorCategory::Timeout);
        assert_eq!(info.write_outcome, WriteOutcome::Unknown);
        assert!(info.recovery_actions().contains(&RecoveryAction::Reconnect));
        assert!(!info.recovery_actions().contains(&RecoveryAction::Retry), "写入未知不提供自动重试");

        let read = view("error", "statement timeout", None, None, "select * from orders");
        let info = derive_info(&read, None, "").expect("read timeout");
        assert_eq!(info.source, FailureSource::Timeout);
        assert_ne!(info.write_outcome, WriteOutcome::Unknown, "已证明只读的语句不误报写入未知");
        assert!(info.recovery_actions().contains(&RecoveryAction::Retry));
    }

    #[test]
    fn statement_identity_is_shared_for_single_and_multi_result_sets() {
        assert_eq!(statement_identity(Locale::En, Some(0), None), "Result 1");
        assert_eq!(statement_identity(Locale::En, Some(0), Some((0, 2))), "Result 1 · result set 1/2");
        assert_eq!(statement_identity(Locale::En, Some(2), Some((1, 3))), "Result 3 · result set 2/3");
        assert_eq!(statement_identity(Locale::En, None, None), "Whole run");
    }

    #[test]
    fn localisation_has_both_languages_and_never_leaks_program_chinese_into_english() {
        for key in [
            "query.diagnostic.summary",
            "query.diagnostic.source",
            "query.diagnostic.category",
            "query.diagnostic.code",
            "query.diagnostic.codeInferred",
            "query.diagnostic.detail",
            "query.diagnostic.detailLabel",
            "query.diagnostic.hint",
            "query.diagnostic.hintLabel",
            "query.local.statement",
            "query.local.target",
            "query.diagnostic.write",
            "query.diagnostic.position",
            "query.diagnostic.position.none",
            "query.diagnostic.position.char",
            "query.diagnostic.position.line",
            "query.diagnostic.rawEmpty",
            "query.diagnostic.inferred",
            "query.diagnostic.localWithCode",
            "query.diagnostic.action.locate",
            "query.diagnostic.action.copy",
            "query.diagnostic.action.showSql",
            "query.diagnostic.action.retry",
            "query.diagnostic.action.reconnect",
            "query.diagnostic.action.editTarget",
            "query.diagnostic.action.editConnection",
            "query.diagnostic.action.showTransaction",
            "query.cancel.currentCompleted",
            "query.cancel.failed",
            "query.context.title",
            "query.context.target",
            "query.context.source",
            "query.context.sourceChanged",
            "query.context.draftChanged",
            "query.context.statement",
            "query.context.resultSet",
            "query.context.batch",
            "query.diagnostic.reason.noPosition",
            "query.diagnostic.reason.draftChanged",
            "query.diagnostic.reason.sqlShown",
            "query.action.reason.running",
            "query.action.reason.noResult",
            "query.action.reason.notCurrent",
            "query.action.reason.alreadyPinned",
            "query.action.reason.multipleStatements",
            "query.action.reason.notPageable",
            "query.action.reason.targetChanged",
            "query.action.reason.draftChanged",
            "query.action.reason.noPosition",
            "query.diagnostic.none",
            "query.diagnostic.transactionHint",
            "query.error.showDetails",
            "shell.shortcuts.showErrorDetails",
            "shell.command.showErrorDetails",
        ] {
            let zh = i18n::text(Locale::ZhCn, key);
            let en = i18n::text(Locale::En, key);
            assert_ne!(zh, key, "{key}");
            assert_ne!(en, key, "{key}");
            assert_ne!(zh, en, "{key}");
            assert!(!en.chars().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch)), "{key}: {en}");
        }
    }
}
