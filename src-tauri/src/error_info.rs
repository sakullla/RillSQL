//! 共享的本地 SQL 错误诊断模型（R5、R6）：与界面无关。
//!
//! 这里只放跨层共享的类型与确定性推导：
//! - [`FailureSource`]：失败来自哪里（服务器拒绝、传输中断、超时、取消、本地拦截……）。
//! - [`ErrorCategory`]：可读分类。只有确定事实才映射，不能确定一律 [`ErrorCategory::Unrecognized`]。
//! - [`WriteOutcome`]：写入结果边界（未涉及、未发送、服务器拒绝、无法确认）。
//! - [`StatementEffect`]：保守语句效果分类；只读守卫、风险判定与写入未知判定共用同一结论。
//! - [`ErrorInfo`]：查询失败的结构化诊断材料，原始消息、结构化错误码、位置、detail/hint 分开保存，
//!   不会把本地说明拼进服务器原文。
//!
//! 引擎名、引擎专属错误码与方言消息模式只出现在 `adapters/`，这个模块不认引擎。

use serde::Serialize;

/// 失败的来源。本地只读/风险拦截与服务器拒绝在界面上必须可区分。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum FailureSource {
    /// 服务器明确返回的拒绝（语法、约束、权限……）。
    Server,
    /// 驱动/网络传输失败（连接中断、连接被关闭等）。
    Transport,
    /// 语句超时（会话级语句超时或驱动确认的超时信号）。
    Timeout,
    /// 取消（用户请求取消并得到确认，或数据库报告语句被中断）。
    Cancelled,
    /// 本地只读守卫拦截：没有发送 SQL。
    ReadOnly,
    /// 风险确认取消：没有发送 SQL，也不是错误。
    Risk,
    /// 本地校验（目标缺失、参数非法等）：没有发送 SQL。
    LocalValidation,
    /// 无法确定来源。
    Unknown,
}

/// 可读错误分类。只按确定事实映射：结构化错误码或已核对的驱动信号；
/// 无法确定时保留 [`ErrorCategory::Unrecognized`]，不猜测原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorCategory {
    Syntax,
    MissingObject,
    MissingColumn,
    TypeOrConstraint,
    Permission,
    Authentication,
    TransactionAborted,
    Timeout,
    ConnectionLost,
    Cancelled,
    ReadOnly,
    RiskBlocked,
    Unrecognized,
}

/// 写入结果边界。可能写入的语句在断连或超时后不能断言“已停止/未执行”，只能是 [`WriteOutcome::Unknown`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum WriteOutcome {
    /// 已证明无写（只读语句）：这次失败不涉及数据写入。
    NotApplicable,
    /// 本地拦截/风险取消：SQL 没有发送。
    NotSent,
    /// 服务器返回明确拒绝：语句没有生效。
    Rejected,
    /// 可能已写入但无法确认（断连、超时、未确认取消、部分结果之后失败）。
    Unknown,
}

/// 保守的语句效果分类。只读守卫、风险判定和写入未知判定共用同一个结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum StatementEffect {
    /// 已证明不修改数据（只读查询、只读元数据、不含服务端级设置的会话语句）。
    ProvenReadOnly,
    /// 可能写入或修改服务器/事务状态。无法判定时归到这里（保守）。
    MayWrite,
    /// 明确的事务控制语句（开始、提交、回滚、保存点……）。
    TransactionControl,
}

impl StatementEffect {
    /// 这条语句是否可能写入/改变事务状态（不是已证明只读）。
    pub fn may_write(self) -> bool {
        !matches!(self, Self::ProvenReadOnly)
    }
}

/// 下一步动作是界面可调用的能力，本身不自动执行任何 SQL，也不会自动重放。
#[cfg_attr(not(test), allow(dead_code))] // 结果/网格的诊断呈现（后续 UI 任务）消费
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RecoveryAction {
    /// 定位到草稿里这条语句/位置。
    Locate,
    /// 复制原始消息。
    CopyRaw,
    /// 查看实际发送的 SQL 与自动改写说明。
    ShowExecutedSql,
    /// 重新执行当前语句；只在已证明无副作用或明确未发送时开放。
    Retry,
    /// 重新连接；不重放失败语句。
    Reconnect,
    /// 编辑查询目标。
    EditTarget,
    /// 编辑连接（权限/认证/只读）。
    EditConnection,
    /// 查看事务状态并手动核对。
    ShowTransaction,
}

/// 驱动报出的错误位置，相对于出错的那一条语句。
/// Char 是语句内从 0 开始的字符偏移（PostgreSQL 的 position 换算而来）；
/// Line 是语句内从 1 开始的行号（MySQL 的 "at line N"、SQL Server 的行号）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "kind", content = "value")]
pub enum ErrorAt {
    Char(usize),
    Line(usize),
}

/// 一次查询失败的结构化诊断材料。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorInfo {
    pub source: FailureSource,
    pub category: ErrorCategory,
    /// 驱动/服务器给出的原始消息。本地说明不拼进这里；本地拦截时为空。
    pub raw_message: String,
    /// 驱动给出的结构化错误码；文本解析出的推断码不放在这里。
    pub code: Option<String>,
    /// 服务器 DETAIL（单独保存，不拼进原始消息）。
    pub detail: Option<String>,
    /// 服务器 HINT（服务器建议，不是本地生成的修复动作）。
    pub hint: Option<String>,
    /// 驱动确实给出的位置；没有就为 None，不推测。
    pub position: Option<ErrorAt>,
    pub write_outcome: WriteOutcome,
    /// 这条语句的保守效果分类。
    pub effect: StatementEffect,
    /// 批次内的语句序号（0 基）；没有绑定语句时为 None。
    pub statement: Option<usize>,
    /// 同一条语句的第几个结果集（0 基）与总数；只有一个结果集时为 None。
    pub result_set: Option<(usize, usize)>,
    /// 自动改写过、实际发送的 SQL；没有改写时为 None。
    pub sent_sql: Option<String>,
    /// 类别/来源是否来自文本回退解析（没有可用结构化信号时）。结构化字段存在时不覆盖。
    pub inferred: bool,
}

impl ErrorInfo {
    /// 按已知事实给出可调用的下一步动作。不自动执行、不自动重放。
    #[cfg_attr(not(test), allow(dead_code))] // 结果/网格的诊断呈现（后续 UI 任务）消费
    pub fn recovery_actions(&self) -> Vec<RecoveryAction> {
        let mut actions = vec![RecoveryAction::Locate, RecoveryAction::CopyRaw];
        if self.sent_sql.is_some() {
            actions.push(RecoveryAction::ShowExecutedSql);
        }
        // 重试只在“已证明无副作用”或“明确没有发送”时开放；可能写入已应用或结果未知时只让用户手动核对。
        if self.effect == StatementEffect::ProvenReadOnly
            || matches!(self.write_outcome, WriteOutcome::NotApplicable | WriteOutcome::NotSent)
        {
            actions.push(RecoveryAction::Retry);
        }
        if matches!(
            self.category,
            ErrorCategory::ConnectionLost | ErrorCategory::Timeout | ErrorCategory::Cancelled
        ) {
            actions.push(RecoveryAction::Reconnect);
        }
        if matches!(
            self.category,
            ErrorCategory::Authentication
                | ErrorCategory::Permission
                | ErrorCategory::ReadOnly
                | ErrorCategory::RiskBlocked
        ) {
            actions.push(RecoveryAction::EditConnection);
        }
        if matches!(self.category, ErrorCategory::MissingObject | ErrorCategory::MissingColumn)
            && matches!(self.source, FailureSource::LocalValidation | FailureSource::ReadOnly)
        {
            actions.push(RecoveryAction::EditTarget);
        }
        if self.write_outcome == WriteOutcome::Unknown
            || matches!(self.category, ErrorCategory::TransactionAborted)
        {
            actions.push(RecoveryAction::ShowTransaction);
        }
        actions
    }
}

/// 写入结果边界：可能写入的语句在断连/超时/取消后为 [`WriteOutcome::Unknown`]；
/// 已证明只读的语句不误报写入未知；服务器明确拒绝为 [`WriteOutcome::Rejected`]。
pub fn write_outcome(effect: StatementEffect, source: FailureSource) -> WriteOutcome {
    match source {
        FailureSource::Server => WriteOutcome::Rejected,
        FailureSource::Timeout | FailureSource::Transport | FailureSource::Cancelled => {
            if effect == StatementEffect::ProvenReadOnly {
                WriteOutcome::NotApplicable
            } else {
                WriteOutcome::Unknown
            }
        }
        FailureSource::ReadOnly | FailureSource::Risk | FailureSource::LocalValidation => {
            WriteOutcome::NotSent
        }
        FailureSource::Unknown => {
            if effect == StatementEffect::ProvenReadOnly {
                WriteOutcome::NotApplicable
            } else {
                WriteOutcome::Unknown
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(effect: StatementEffect, source: FailureSource, category: ErrorCategory) -> ErrorInfo {
        ErrorInfo {
            source,
            category,
            raw_message: String::new(),
            code: None,
            detail: None,
            hint: None,
            position: None,
            write_outcome: write_outcome(effect, source),
            effect,
            statement: None,
            result_set: None,
            sent_sql: None,
            inferred: false,
        }
    }

    #[test]
    fn write_outcome_is_conservative_for_writes_and_clear_for_reads() {
        assert_eq!(write_outcome(StatementEffect::MayWrite, FailureSource::Transport), WriteOutcome::Unknown);
        assert_eq!(write_outcome(StatementEffect::TransactionControl, FailureSource::Timeout), WriteOutcome::Unknown);
        assert_eq!(write_outcome(StatementEffect::ProvenReadOnly, FailureSource::Timeout), WriteOutcome::NotApplicable);
        assert_eq!(write_outcome(StatementEffect::MayWrite, FailureSource::Server), WriteOutcome::Rejected);
        assert_eq!(write_outcome(StatementEffect::MayWrite, FailureSource::ReadOnly), WriteOutcome::NotSent);
        assert_eq!(write_outcome(StatementEffect::MayWrite, FailureSource::Risk), WriteOutcome::NotSent);
    }

    #[test]
    fn retry_and_reconnect_actions_follow_known_facts() {
        let read_timeout = info(StatementEffect::ProvenReadOnly, FailureSource::Timeout, ErrorCategory::Timeout);
        let actions = read_timeout.recovery_actions();
        assert!(actions.contains(&RecoveryAction::Retry));
        assert!(actions.contains(&RecoveryAction::Reconnect));
        assert!(!actions.contains(&RecoveryAction::ShowTransaction));

        let write_unknown = info(StatementEffect::MayWrite, FailureSource::Transport, ErrorCategory::ConnectionLost);
        let actions = write_unknown.recovery_actions();
        assert!(!actions.contains(&RecoveryAction::Retry), "写入结果未知时不能提供自动重试");
        assert!(actions.contains(&RecoveryAction::Reconnect));
        assert!(actions.contains(&RecoveryAction::ShowTransaction));

        let rejected_write = info(StatementEffect::MayWrite, FailureSource::Server, ErrorCategory::TypeOrConstraint);
        let actions = rejected_write.recovery_actions();
        assert!(!actions.contains(&RecoveryAction::Retry), "可能写入的语句被拒绝后也不自动重试");
        assert!(!actions.contains(&RecoveryAction::ShowTransaction));

        let blocked = info(StatementEffect::MayWrite, FailureSource::ReadOnly, ErrorCategory::ReadOnly);
        let actions = blocked.recovery_actions();
        assert!(actions.contains(&RecoveryAction::Retry));
        assert!(actions.contains(&RecoveryAction::EditConnection));
    }

    #[test]
    fn serialized_names_stay_stable_for_the_wire() {
        let value = serde_json::to_value(ErrorAt::Char(3)).unwrap();
        assert_eq!(value, serde_json::json!({ "kind": "char", "value": 3 }));
        let value = serde_json::to_value(WriteOutcome::NotApplicable).unwrap();
        assert_eq!(value, serde_json::json!("notApplicable"));
    }
}
