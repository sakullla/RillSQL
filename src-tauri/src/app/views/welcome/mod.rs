//! 欢迎页只提供入口。最近执行和保存的查询沿用历史载入计划，不执行 SQL。

use crate::app::views::history::{plan_from_run, plan_from_saved, LoadPlan};
use crate::query::{HistoryEntry, SavedQuery};

pub const RECENT_LIMIT: usize = 6;
pub const SAVED_LIMIT: usize = 4;

/// 欢迎页“继续工作”面板的活动分页：最近查询 / 已保存查询，避免混排。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WelcomeWorkTab {
    #[default]
    Recent,
    Saved,
}

#[derive(Clone, Debug, Default)]
pub struct WelcomePage {
    pub has_connections: bool,
    pub work_tab: WelcomeWorkTab,
}

impl WelcomePage {
    /// 实际显示的“继续工作”分页：若当前分页为空而另一分页有数据，自动回落到有内容的一侧。
    pub fn effective_work_tab(&self, has_recent: bool, has_saved: bool) -> WelcomeWorkTab {
        match self.work_tab {
            WelcomeWorkTab::Recent if !has_recent && has_saved => WelcomeWorkTab::Saved,
            WelcomeWorkTab::Saved if !has_saved && has_recent => WelcomeWorkTab::Recent,
            other => other,
        }
    }

    pub fn recent<'a>(&self, runs: &'a [HistoryEntry]) -> &'a [HistoryEntry] {
        let end = runs.len().min(RECENT_LIMIT);
        &runs[..end]
    }

    pub fn saved<'a>(&self, saved: &'a [SavedQuery]) -> &'a [SavedQuery] {
        let end = saved.len().min(SAVED_LIMIT);
        &saved[..end]
    }

    pub fn open_recent(&self, entry: &HistoryEntry, known: &std::collections::BTreeSet<String>) -> LoadPlan {
        plan_from_run(entry, known)
    }

    pub fn open_saved(&self, item: &SavedQuery, known: &std::collections::BTreeSet<String>) -> LoadPlan {
        plan_from_saved(item, known)
    }
}
