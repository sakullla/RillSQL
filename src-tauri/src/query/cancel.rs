//! 取消分已请求、已确认和失败。经 SSH 时必须另开一条通道。

use crate::connections::CancelTransport;

/// 取消请求的类型化阶段。wire 仍沿用 `CancelView.phase` 的字符串，界面和 Desk
/// 在边界处归一化一次；无法识别的阶段不按确认或成功处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelPhase {
    None,
    Requested,
    Confirmed,
    Failed,
    Unrecognized,
}

impl CancelPhase {
    pub fn from_wire(value: &str) -> Self {
        match value {
            "" | "none" => Self::None,
            "requested" => Self::Requested,
            "confirmed" => Self::Confirmed,
            "failed" => Self::Failed,
            _ => Self::Unrecognized,
        }
    }

    pub fn is_confirmed(self) -> bool {
        self == Self::Confirmed
    }

    pub fn is_failed(self) -> bool {
        self == Self::Failed
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Requested | Self::Confirmed | Self::Failed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelView {
    pub phase: &'static str,
    pub message: String,
    pub fresh_channel: bool,
}

impl CancelView {
    pub fn phase_state(&self) -> CancelPhase {
        CancelPhase::from_wire(self.phase)
    }
}

pub fn on_request(via_ssh: bool) -> CancelView {
    CancelView {
        phase: "requested",
        fresh_channel: false,
        message: if via_ssh {
            "已请求取消，将另开一条经 SSH 的连接通知数据库，等待确认。".to_owned()
        } else {
            "已请求取消，等待数据库确认。".to_owned()
        },
    }
}

pub fn on_delivery(view: &mut CancelView, result: Result<bool, String>, via_ssh: bool) {
    match result {
        Ok(fresh) => {
            view.fresh_channel = fresh;
            if via_ssh && fresh {
                view.message = "已通过另一条经 SSH 的连接发出取消，等待数据库确认。请求发出不等于查询已停止。".to_owned();
            } else if via_ssh && !fresh {
                view.phase = "failed";
                view.message = "经 SSH 的取消没能另开连接，已视为失败。查询仍在执行。".to_owned();
                view.fresh_channel = false;
            }
        }
        Err(message) => {
            view.phase = "failed";
            view.fresh_channel = false;
            view.message = message;
        }
    }
}

pub fn on_statement_end(view: &mut CancelView, outcome: &str) {
    if view.phase != "requested" {
        return;
    }
    if outcome == "cancelled" {
        view.phase = "confirmed";
        view.message = "数据库已确认取消。".to_owned();
    }
}

/// 向数据库发出取消。取消通道由各引擎适配器提供：远程引擎都新开传输，不把取消写进正在执行的那条连接。
/// 返回 true 表示这次取消使用了新的传输通道。
pub async fn deliver_cancel(transport: &CancelTransport) -> Result<bool, String> {
    transport.deliver().await
}

pub fn is_cancel_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("interrupt")
        || lower.contains("canceling statement")
        || lower.contains("cancelling statement")
        || lower.contains("query execution was interrupted")
        || lower.contains("57014")
        // KILL spid 后正在执行的会话收到这两类报错。
        || lower.contains("killed")
        || lower.contains("severe error occurred")
        || message.contains("已取消")
}
