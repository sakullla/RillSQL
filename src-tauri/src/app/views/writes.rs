//! 已经发给数据库的一次写入：编号、发起它的标签、目标与语句。
//!
//! 回执只按编号落到发起它的那一次，不拿当前页面的目标去比对。没有收到回执（任务或通道中断）
//! 按结果未知处理：可能已经执行，核对或重新加载之前不能再次确认。规则与表数据页的提交一致。

use gpui_kit::assets::IconName;
use gpui_kit::{AnyElement, App, ClickEvent, InteractiveElement as _, IntoElement as _, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window, div, px};

use crate::i18n::{self, Locale};
use crate::ui::kit::{self, Palette, Space};

/// 发出去的那一次。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub id: u64,
    /// 发起它的工作项（`标签#代次`）。
    pub item: String,
    /// 给人看的目标：连接 / 库 / 对象。
    pub target: String,
    /// 实际发出的语句或命令。
    pub statements: Vec<String>,
}

/// 一次写入的结局。标签已经关掉时，外壳据此给出通知。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End {
    Done,
    /// 失败、被拦下或只完成一部分，带原因。
    Failed(String),
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub run: Run,
    pub end: End,
}

impl Report {
    /// 通知用的一句话：（文案键，目标与原因）。
    pub fn notice(&self) -> (&'static str, String) {
        match &self.end {
            End::Done => ("writes.closed.done", self.run.target.clone()),
            End::Failed(reason) => ("writes.closed.failed", format!("{} · {reason}", self.run.target)),
            End::Unknown => ("writes.closed.unknown", self.run.target.clone()),
        }
    }
}

/// 放行信号：正式运行时总是空的，测试用它把一次写入停在执行中，或者让它没有回执就结束。
pub type Gate = Option<tokio::sync::oneshot::Receiver<()>>;

/// 一个页面发出的写入。同一时间只有一次在执行。
#[derive(Default)]
pub struct Runs {
    seq: u64,
    current: Option<Run>,
    unverified: Option<Run>,
    report: Option<Report>,
    gate: Gate,
}

impl Runs {
    pub fn running(&self) -> bool {
        self.current.is_some()
    }

    /// 结果未知、还没核对的那一次。
    pub fn unverified(&self) -> Option<&Run> {
        self.unverified.as_ref()
    }

    /// 现在能不能再确认一次；不能时给出原因的文案键。
    pub fn block(&self) -> Option<&'static str> {
        if self.running() {
            Some("writes.running")
        } else if self.unverified.is_some() {
            Some("writes.unverified")
        } else {
            None
        }
    }

    /// 登记一次写入，返回它的编号。调用方先用 `block` 确认可以发出。
    pub fn begin(&mut self, item: &str, target: String, statements: Vec<String>) -> (u64, Gate) {
        self.seq += 1;
        self.report = None;
        self.current = Some(Run { id: self.seq, item: item.to_owned(), target, statements });
        (self.seq, self.gate.take())
    }

    /// 收到回执：只认正在执行的那一次。
    pub fn settle(&mut self, id: u64) -> Option<Run> {
        self.current.take_if(|run| run.id == id)
    }

    /// 没有收到回执就结束了：记为结果未知。
    pub fn interrupt(&mut self, id: u64) -> bool {
        let Some(run) = self.settle(id) else { return false };
        self.report = Some(Report { run: run.clone(), end: End::Unknown });
        self.unverified = Some(run);
        true
    }

    /// 记下结局，供标签关掉之后通知。回执里也可能说结果未知（执行到一半断线），同样要先核对。
    pub fn conclude(&mut self, run: Run, end: End) {
        if end == End::Unknown {
            self.unverified = Some(run.clone());
        }
        self.report = Some(Report { run, end });
    }

    /// 用户核对过，或者重新读到了数据库的现状。
    pub fn verify(&mut self) -> bool {
        self.unverified.take().is_some()
    }

    pub fn take_report(&mut self) -> Option<Report> {
        self.report.take()
    }

    /// 当作正在执行的那一次没了消息：结果未知，它的回执之后才到。
    #[cfg(test)]
    pub fn lose(&mut self) {
        if let Some(id) = self.current.as_ref().map(|run| run.id) {
            self.interrupt(id);
        }
    }

    /// 下一次写入停在执行中：发送信号后继续，丢掉发送端则没有回执就结束。
    #[cfg(test)]
    pub fn hold(&mut self) -> tokio::sync::oneshot::Sender<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.gate = Some(rx);
        tx
    }
}

/// 在后台运行时上执行并等回执；任务或通道中断时返回空。
pub async fn deliver<T: Send + 'static>(gate: Gate, work: impl std::future::Future<Output = T> + Send + 'static) -> Option<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    crate::app::views::grid::runtime_for_views().spawn(async move {
        if let Some(gate) = gate {
            if gate.await.is_err() {
                return;
            }
        }
        let _ = tx.send(work.await);
    });
    rx.await.ok()
}

type Click = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// 结果未知的说明：哪个目标、发了什么，以及核对的两个办法。
pub fn unverified_banner(prefix: &str, run: &Run, reload: Click, verified: Click, locale: Locale, p: &Palette) -> AnyElement {
    let t = |key: &str| SharedString::from(i18n::text(locale, key));
    let id = |name: &str| SharedString::from(format!("{prefix}-outcome-{name}"));
    let text = i18n::fill(&i18n::text(locale, "writes.interrupted"), &[("target", &run.target)]);
    let sent = run.statements.join("\n");
    div()
        .id(id("unknown"))
        .test_support()
        .aria_label(SharedString::from(text.clone()))
        .flex()
        .flex_col()
        .gap(px(Space::SM))
        .pb(px(Space::SM))
        .child(kit::banner_selectable(kit::BannerTone::Warn, IconName::TriangleAlert, id("text"), format!("{text}\n{sent}"), None, p))
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap(px(Space::SM))
                .child(kit::secondary_button(id("refresh"), Some(IconName::RefreshCw), t("writes.reload"), reload))
                .child(kit::secondary_button(id("verified"), None, t("writes.verified"), verified)),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_receipt_belongs_to_the_run_that_started_it() {
        let mut runs = Runs::default();
        let (first, _) = runs.begin("tab-1#1", "west / main".into(), vec!["a".into()]);
        assert_eq!(runs.block(), Some("writes.running"));
        assert!(runs.settle(first + 1).is_none());
        assert_eq!(runs.settle(first).map(|run| run.statements), Some(vec!["a".to_owned()]));
        assert!(runs.settle(first).is_none(), "同一份回执只落一次");
        assert_eq!(runs.block(), None);
    }

    #[test]
    fn an_unknown_outcome_blocks_until_it_is_checked() {
        let mut runs = Runs::default();
        let (id, _) = runs.begin("tab-1#1", "west / main".into(), vec!["a".into()]);
        assert!(runs.interrupt(id));
        assert_eq!(runs.block(), Some("writes.unverified"));
        assert_eq!(runs.take_report().unwrap().notice().0, "writes.closed.unknown");
        assert!(runs.verify());
        assert_eq!(runs.block(), None);
        assert!(!runs.verify());
    }
}
