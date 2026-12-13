//! 任务中心状态。取消后保持已取消和实际范围，不能再显示为运行中或全部成功。

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Running,
    Done,
    Failed,
    Cancelled,
    Blocked,
    Partial,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskView {
    pub id: String,
    pub kind: &'static str,
    pub phase: Phase,
    pub done_rows: u64,
    pub detail: String,
    pub path: Option<String>,
    pub success: bool,
    /// 这次任务实际发给服务器的语句（查询结果全量导出）：用户原文，不含自动追加的读取上限。
    pub sent_sql: Option<String>,
}

impl TaskView {
    pub fn running(id: impl Into<String>, kind: &'static str, detail: impl Into<String>) -> Self {
        Self { id: id.into(), kind, phase: Phase::Running, done_rows: 0, detail: detail.into(), path: None, success: false, sent_sql: None }
    }

    pub fn finish(id: impl Into<String>, kind: &'static str, phase: Phase, done_rows: u64, detail: impl Into<String>, path: Option<String>) -> Self {
        let success = phase == Phase::Done;
        Self { id: id.into(), kind, phase, done_rows, detail: detail.into(), path, success, sent_sql: None }
    }

    /// 记下实际发送的语句，任务详情据此显示「实际发送的语句」。
    pub fn with_sent_sql(mut self, sql: impl Into<String>) -> Self {
        self.sent_sql = Some(sql.into());
        self
    }

    pub fn label_key(&self) -> &'static str {
        match self.phase {
            Phase::Running => "export.task.running",
            Phase::Done => "export.task.done",
            Phase::Failed => "export.task.failed",
            Phase::Cancelled => "export.task.cancelled",
            Phase::Blocked => "export.task.blocked",
            Phase::Partial => "export.task.partial",
        }
    }

    pub fn running_now(&self) -> bool {
        self.phase == Phase::Running
    }
}

#[derive(Clone, Debug, Default)]
pub struct TaskLog {
    pub tasks: Vec<TaskView>,
}

impl TaskLog {
    pub fn push(&mut self, task: TaskView) {
        if let Some(slot) = self.tasks.iter_mut().find(|item| item.id == task.id) {
            *slot = task;
        } else {
            self.tasks.push(task);
        }
    }

    pub fn running(&self) -> bool {
        self.tasks.iter().any(TaskView::running_now)
    }

    pub fn clear_finished(&mut self) {
        self.tasks.retain(TaskView::running_now);
    }
}

/// 代次已取消时，迟到的成功结果也不能改回完成。
pub fn prefer_cancel(mut task: TaskView, cancelled: bool) -> TaskView {
    if cancelled && task.phase != Phase::Cancelled {
        task.detail = crate::i18n::fill(
            &crate::i18n::text(crate::i18n::interface_locale(), "export.task.cancelledPreferred"),
            &[("n", &task.done_rows.to_string()), ("detail", &task.detail)],
        );
        task.phase = Phase::Cancelled;
        task.success = false;
        task.path = None;
    }
    task
}
