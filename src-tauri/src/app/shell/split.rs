//! 左右分屏（R4，ADR 5）。
//!
//! 每个标签记着自己属于哪一侧；每侧有一套视图宿主（查询、结构、管理、Redis、MongoDB）和自己的活动标签。
//! `WorkbenchModel` 里的 `active_tab`、`tool`、各规格与焦点始终是**当前侧**的，另一侧的那份存在
//! `SplitView::parked` 里。命令、上下文栏、导出来源都从当前侧解析；要替另一侧做事时用 `Workbench::at_side`
//! 临时换过去，做完换回来，不会落到用户正在看的那一侧。
//!
//! 窗口放不下两侧时合并成单栏：归属、比例和各侧的活动标签都留着，变宽后原样恢复。

use super::model::{WorkItem, WorkTool, WorkbenchModel};
use super::transaction::TransactionBarState;
use crate::app::{AppPage, FocusTarget};

/// 一侧内容卡片的最小宽度；放不下两张就合并成单栏。
pub const SIDE_MIN: i32 = 400;
/// 两侧之间的窄间隙，同时是拖动调整比例的手柄。
pub const SPLIT_GAP: i32 = 8;
pub const DEFAULT_RATIO: f32 = 0.5;

/// 分屏的哪一侧。没有分屏时所有标签都在左侧。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PaneSide {
    #[default]
    Left,
    Right,
}

impl PaneSide {
    pub const BOTH: [PaneSide; 2] = [PaneSide::Left, PaneSide::Right];

    pub fn index(self) -> usize {
        match self {
            PaneSide::Left => 0,
            PaneSide::Right => 1,
        }
    }

    pub fn other(self) -> Self {
        match self {
            PaneSide::Left => PaneSide::Right,
            PaneSide::Right => PaneSide::Left,
        }
    }
}

/// 不在当前侧时，那一侧自己的状态。
#[derive(Clone)]
struct SideView {
    active_tab: Option<String>,
    tool: WorkTool,
    table_spec: Option<String>,
    redis_spec: Option<String>,
    mongo_spec: Option<String>,
    overview_spec: Option<String>,
    focus: FocusTarget,
    transactions: TransactionBarState,
}

impl Default for SideView {
    fn default() -> Self {
        Self {
            active_tab: None,
            tool: WorkTool::Query,
            table_spec: None,
            redis_spec: None,
            mongo_spec: None,
            overview_spec: None,
            focus: FocusTarget::Editor,
            transactions: TransactionBarState::default(),
        }
    }
}

#[derive(Clone)]
pub struct SplitView {
    /// 两侧都有标签。窗口太窄时仍为真，只是合并显示。
    on: bool,
    side: PaneSide,
    parked: SideView,
    /// 左右两侧各用哪一套宿主。只剩右侧时它变成单栏，换的是这里，不搬动标签的状态。
    hosts: [usize; 2],
    ratio: f32,
    /// 当前侧有确认还没处理：任何入口都不能换到另一侧。由外壳按各页面此刻的状态写入。
    held: bool,
}

impl Default for SplitView {
    fn default() -> Self {
        Self { on: false, side: PaneSide::Left, parked: SideView::default(), hosts: [0, 1], ratio: DEFAULT_RATIO, held: false }
    }
}

impl WorkbenchModel {
    pub fn split_on(&self) -> bool {
        self.split.on
    }

    /// 当前侧：命令、上下文栏、导出来源与键盘都归它。
    pub fn side(&self) -> PaneSide {
        self.split.side
    }

    /// 标签换了对象（新建完成、改名）：正显示它的那一侧跟着换规格，两侧都看。
    pub(super) fn rewrite_shown_specs(&mut self, rewrite: impl Fn(&str) -> Option<String>) {
        for shown in [&mut self.table_spec, &mut self.split.parked.table_spec] {
            if let Some(updated) = shown.as_deref().and_then(&rewrite) {
                *shown = Some(updated);
            }
        }
    }

    pub(super) fn hold_side(&mut self, held: bool) {
        self.split.held = held;
    }

    /// 打开或激活在 `side` 的标签会不会被拦下；拦下时说明原因，调用方什么都不要改。
    /// 打开对象的每条路最后都到 `activate_item`，那里先问这一句；要先改标签内容的路自己提前问。
    pub(super) fn side_refused(&mut self, side: PaneSide) -> bool {
        if !self.split.on || side == self.split.side || !self.split.held {
            return false;
        }
        self.close_menu();
        self.notice_key = Some("shell.split.layerOpen");
        self.notice_detail.clear();
        true
    }

    /// 一侧用的是哪一套宿主。
    pub fn host_of(&self, side: PaneSide) -> usize {
        self.split.hosts[side.index()]
    }

    /// 一套宿主现在画在哪一侧。
    pub fn side_of_host(&self, host: usize) -> PaneSide {
        if self.split.hosts[PaneSide::Right.index()] == host && self.split.on { PaneSide::Right } else { PaneSide::Left }
    }

    /// 标签所在的侧；标签不存在时为 None。
    pub fn side_of(&self, id: &str) -> Option<PaneSide> {
        self.tabs.iter().find(|tab| tab.id == id).map(|tab| tab.side)
    }

    /// 某一侧正在显示的标签。
    pub fn active_on(&self, side: PaneSide) -> Option<&WorkItem> {
        let id = if side == self.split.side { self.active_tab.as_deref() } else { self.split.parked.active_tab.as_deref() }?;
        self.tabs.iter().find(|tab| tab.id == id)
    }

    pub fn split_ratio(&self) -> f32 {
        self.split.ratio
    }

    fn split_space(&self) -> i32 {
        self.full_layout().content_width - SPLIT_GAP
    }

    /// 两侧都放得下。放不下时合并成单栏显示。
    pub fn split_fits(&self) -> bool {
        self.split_space() >= SIDE_MIN * 2
    }

    /// 标签条、批量关闭与切换按侧分开；合并显示时一条标签条里是全部标签。
    pub fn strips_split(&self) -> bool {
        self.split.on && self.split_fits()
    }

    /// 此刻真的并排画着两侧。设置、历史、对比等整页内容不分屏。
    pub fn split_shown(&self) -> bool {
        self.strips_split() && matches!(self.shell.page, AppPage::Workspace | AppPage::Structure)
    }

    /// 一侧内容卡片的宽度。
    pub fn side_width(&self, side: PaneSide) -> i32 {
        let space = self.split_space();
        let left = ((space as f32 * self.split.ratio).round() as i32).clamp(SIDE_MIN, (space - SIDE_MIN).max(SIDE_MIN));
        match side {
            PaneSide::Left => left,
            PaneSide::Right => space - left,
        }
    }

    /// 拖动分隔条：左侧想要的宽度。两侧都不窄于最小宽度，记住的比例与画出来的一致。
    pub fn drag_split(&mut self, left: f32) -> bool {
        let space = self.split_space() as f32;
        if space < (SIDE_MIN * 2) as f32 {
            return false;
        }
        let ratio = left.clamp(SIDE_MIN as f32, space - SIDE_MIN as f32) / space;
        let changed = (ratio - self.split.ratio).abs() > f32::EPSILON;
        self.split.ratio = ratio;
        changed
    }

    pub fn reset_split_ratio(&mut self) {
        self.split.ratio = DEFAULT_RATIO;
    }

    /// 标签画在当前侧的标签条里。
    pub fn in_strip(&self, tab: &WorkItem) -> bool {
        !self.strips_split() || tab.side == self.split.side
    }

    /// 两侧活动标签用的是同一条连接：它们共享一个事务和执行顺序，界面要说明。
    pub fn shares_connection(&self) -> bool {
        if !self.split.on {
            return false;
        }
        let connection = |side| self.active_on(side).and_then(|tab| tab.connection_id.as_deref()).filter(|id| !id.is_empty());
        connection(PaneSide::Left).is_some() && connection(PaneSide::Left) == connection(PaneSide::Right)
    }

    /// 把当前侧换成另一侧。成对调用时状态完全还原。
    pub(super) fn swap_sides(&mut self) {
        let parked = &mut self.split.parked;
        std::mem::swap(&mut self.active_tab, &mut parked.active_tab);
        std::mem::swap(&mut self.tool, &mut parked.tool);
        std::mem::swap(&mut self.table_spec, &mut parked.table_spec);
        std::mem::swap(&mut self.redis_spec, &mut parked.redis_spec);
        std::mem::swap(&mut self.mongo_spec, &mut parked.mongo_spec);
        std::mem::swap(&mut self.overview_spec, &mut parked.overview_spec);
        std::mem::swap(&mut self.transactions, &mut parked.transactions);
        // 键盘在侧栏里时它不属于任何一侧。
        if self.shell.focus != FocusTarget::Sidebar {
            std::mem::swap(&mut self.shell.focus, &mut parked.focus);
        }
        self.split.side = self.split.side.other();
        // 工作区与结构页由活动标签的种类决定；设置、对比等整页内容不跟着侧变。
        if matches!(self.shell.page, AppPage::Workspace | AppPage::Structure) {
            self.shell.page = self.active_tab().map_or(AppPage::Workspace, |tab| tab.kind.page());
        }
    }

    /// 用户点了或聚焦了一侧：它成为当前侧。返回是否真的换了。
    pub fn focus_side(&mut self, side: PaneSide) -> bool {
        if !self.split.on || side == self.split.side {
            return false;
        }
        // 打开着的菜单属于刚才那一侧，不能让它的动作落到新的一侧。
        self.close_menu();
        if self.tab_rename.is_some() {
            let _ = self.confirm_tab_rename();
        }
        self.swap_sides();
        true
    }

    /// 这个标签现在不能换侧的原因。
    pub fn move_block(&self, id: &str) -> Option<&'static str> {
        let tab = self.tabs.iter().find(|tab| tab.id == id)?;
        if tab.submitting_cells {
            return Some("shell.split.submitting");
        }
        if tab.running {
            return Some("shell.split.running");
        }
        (!self.split.on && self.tabs.len() < 2).then_some("shell.split.needTwo")
    }

    /// 把标签放到另一侧并激活它；原来那一侧改显示邻居，没有标签了就回到单栏。
    /// 视图状态的转移由 `Workbench::move_tab` 先做完，这里只改归属。
    pub(super) fn place_tab(&mut self, id: &str) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else { return };
        let from = self.tabs[index].side;
        if !self.split.on {
            self.split.on = true;
            self.split.parked = SideView::default();
        }
        let _ = self.focus_side(from);
        self.tabs[index].side = from.other();
        if self.active_tab.as_deref() == Some(id) {
            self.show_neighbour(index);
        }
        let _ = self.activate_item(id);
        self.settle_split();
    }

    /// 一侧没有标签了：剩下的那一侧变成单栏，沿用它自己的宿主，草稿与结果都不搬动。
    pub(super) fn settle_split(&mut self) {
        if !self.split.on {
            return;
        }
        let has = |side: PaneSide| self.tabs.iter().any(|tab| tab.side == side);
        if has(PaneSide::Left) && has(PaneSide::Right) {
            return;
        }
        if !has(self.split.side) && has(self.split.side.other()) {
            self.swap_sides();
        }
        self.split.on = false;
        if self.split.side == PaneSide::Right {
            self.split.hosts.swap(0, 1);
            self.split.side = PaneSide::Left;
        }
        for tab in &mut self.tabs {
            tab.side = PaneSide::Left;
        }
        self.split.parked = SideView::default();
    }

    /// 会话里的分屏：没有分屏时为 None，旧版本读到的会话与以前一样。
    pub(super) fn split_snapshot(&self) -> Option<crate::state::SplitSession> {
        self.split.on.then(|| crate::state::SplitSession {
            right: self.tabs.iter().filter(|tab| tab.side == PaneSide::Right).map(|tab| tab.id.clone()).collect(),
            other_active: self.split.parked.active_tab.clone(),
            ratio: Some(self.split.ratio),
        })
    }

    /// 恢复会话：标签已经读回、活动标签还没激活时调用。
    pub(super) fn restore_split(&mut self, stored: Option<&crate::state::SplitSession>, active: Option<&str>) {
        self.split = SplitView { hosts: self.split.hosts, ..SplitView::default() };
        for tab in &mut self.tabs {
            tab.side = PaneSide::Left;
        }
        let Some(stored) = stored else { return };
        if let Some(ratio) = stored.ratio.filter(|ratio| ratio.is_finite()) {
            self.split.ratio = ratio.clamp(0.1, 0.9);
        }
        for tab in &mut self.tabs {
            if stored.right.contains(&tab.id) {
                tab.side = PaneSide::Right;
            }
        }
        let has = |side: PaneSide| self.tabs.iter().any(|tab| tab.side == side);
        if !(has(PaneSide::Left) && has(PaneSide::Right)) {
            for tab in &mut self.tabs {
                tab.side = PaneSide::Left;
            }
            return;
        }
        self.split.on = true;
        // 先摆好另一侧显示的标签，再由调用方激活当前标签，换到它那一侧。
        let side = active.and_then(|id| self.side_of(id)).unwrap_or_default();
        let other = stored
            .other_active
            .clone()
            .filter(|id| self.side_of(id) == Some(side.other()))
            .or_else(|| self.tabs.iter().find(|tab| tab.side == side.other()).map(|tab| tab.id.clone()));
        if let Some(other) = other {
            let _ = self.activate_item(&other);
        }
    }
}
