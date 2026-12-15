//! GPUI 查询工作台。编辑器复用 SqlEditor，结果复用 DataTable。
//! 方言规则在 query::assist / query::desk；这里只提交任务和显示。

mod batch;
mod diagnostic;
mod log;
mod plan_canvas;
mod plan_view;
mod risk_panel;
mod side;
mod target;

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, Size};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    relative, Anchor, AnyElement, App, AppContext as _, Context, DragMoveEvent, Entity, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window, div, px,
};

use crate::ui::kit::{self, Metrics, Palette, Space, Tip as _, Radius, TypeScale};
use crate::ui::tabs::{self, Reveal, TabSpec};

use crate::app::views::grid::{GridPane, GridTarget, QuerySheet, SelectionStats};
use crate::app::model::ObjectTarget;
use crate::error_info::{ErrorCategory, ErrorInfo, FailureSource, StatementEffect, WriteOutcome};
use crate::app::Density;
use crate::application::AppServices;
use crate::i18n::{self, Locale};
use crate::query::assist::{self, ExplainMode, LintFinding, RunScope, TreeObject};
use crate::query::commands::{BatchAnswer, BatchDecision, BatchState, RunDto, StatementState};
use crate::query::desk::{self, BeginRun, Desk, DraftLink, DraftSync, ErrorMark, PreparedRun, ResultView, Target, Ticket};
use crate::query::exec::AutoRewrite;

pub use side::{SideMode, SideState};
use batch::BatchControl;
use crate::ui::{ObjectHandler, ObjectLink, SqlEditor};

/// 活动 SQL 编辑器的实时光标与选区摘要（行列从 1 开始，供外壳状态栏消费）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caret {
    pub line: usize,
    pub col: usize,
    pub chars: usize,
    pub lines: usize,
}

#[derive(Clone)]
pub struct TabSnap {
    pub id: String,
    pub draft: String,
    pub connection_id: Option<String>,
    pub connection_name: Option<String>,
    pub database: Option<String>,
    pub engine: Option<String>,
}

pub struct OpenRequest {
    pub draft: String,
    pub connection_id: Option<String>,
    pub connection_name: Option<String>,
    pub database: Option<String>,
    pub engine: Option<String>,
}

pub struct TargetRequest {
    pub id: String,
    pub connection_id: Option<String>,
    pub connection_name: Option<String>,
    pub database: Option<String>,
    pub engine: Option<String>,
}

/// 目标选择器里点了“连接”的一条未打开连接。带上发起它的查询工作项：
/// 外壳把待连接状态与连接结果只回送这一项，切页签或关闭后不串到别的标签。
pub struct TargetConnectRequest {
    pub tab_id: String,
    pub connection_id: String,
}

pub struct SyncEffect {
    pub drafts: Vec<(String, String)>,
    pub running: Vec<String>,
    /// 每个标签最近一次真正执行过的 SQL。
    pub executed: Vec<(String, String)>,
    /// 每个标签刚刚成功落盘保存的 SQL 基线。
    pub saved: Vec<(String, String)>,
    pub opens: Vec<OpenRequest>,
    pub targets: Vec<TargetRequest>,
    pub selected_object: Option<String>,
}

/// 编辑器与结果区的分栏方向（按标签独立记忆；视口窄于 800px 时自动回退为上下分栏）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SplitAxis {
    #[default]
    Vertical,
    Horizontal,
}

const DEFAULT_SPLIT_RATIO: f32 = 0.5;
const SPLIT_MIN_RATIO: f32 = 0.15;
const SPLIT_MAX_RATIO: f32 = 0.85;
const SPLIT_MIN_EDITOR_H: f32 = 120.;
const SPLIT_MIN_RESULTS_H: f32 = 90.;
const SPLIT_MIN_HORIZONTAL_W: f32 = 240.;
const SPLIT_LINE_REST_PX: f32 = 1.;
const SPLIT_LINE_ACTIVE_PX: f32 = 2.;
const ZERO_PX: f32 = 0.;
const NOTICE_MAX_W: f32 = 520.;
const VARIABLE_INPUT_W: f32 = 180.;
const PIN_RENAME_W: f32 = 148.;

struct SplitGhost;

impl Render for SplitGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size(px(ZERO_PX))
    }
}

/// 一个查询标签的结果区布局。只存在内存里，按标签区分，不写入会话。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResultLayout {
    /// 编辑器与结果上下分栏。
    #[default]
    Normal,
    /// 结果占满查询页，编辑器不画；Esc 退出。
    Maximized,
    /// 只画编辑器，底部留一条“显示结果”细栏。
    Collapsed,
}

/// 查询结果区（结果页签头、消息页、语句状态）右键时的现场事实，外壳据此生成结果区菜单。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResultsMenuFacts {
    /// 正在看的结果（或固定结果）存在：全屏与关闭结果可用。
    pub has_result: bool,
    pub layout: ResultLayout,
    /// 有可复制的 SQL（当前结果对应的语句）。
    pub has_sql: bool,
    /// 消息页有记录可复制。
    pub has_messages: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CountIdentity {
    tab: String,
    run: u64,
    target: Target,
}

pub struct QueryPane {
    desk: Desk,
    metadata_seen: HashSet<String>,
    metadata_reads: HashMap<String, futures::future::AbortHandle>,
    /// 补全用的整库对象清单正在读取的（连接, 库）；读完或失败后移除，失败的过一会儿再试。
    object_reads: HashMap<(String, String), ObjectRead>,
    metadata_context: Option<(String, u64, Option<Target>)>,
    completion_stamp: Option<(String, u64, Option<Target>, bool)>,
    metadata_epoch: u64,
    metadata_gate: Arc<crate::catalog::nav_read::MetadataGate>,
    services: Arc<AppServices>,
    editors: HashMap<String, Entity<SqlEditor>>,
    /// 每个编辑器“有没有选区”的翻转：工具条的“运行 / 运行选中”跟着它改字。
    editor_watch: HashMap<String, gpui_kit::Subscription>,
    /// 每个查询标签本次执行的开始时刻；执行中的结果头显示实时耗时。
    run_clock: HashMap<String, std::time::Instant>,
    batch_controls: HashMap<String, BatchControl>,
    /// 每个查询标签最近一次执行携带的共享事务快照与效果（R3、R5、R9）。
    run_transactions: HashMap<String, crate::query::commands::TransactionReport>,
    /// 每个查询标签最近一次执行里每条语句的事务效果（StatementDto.transaction）。
    run_effects: HashMap<String, Vec<Option<crate::transaction::TransactionEffect>>>,
    /// 每个查询标签绑定的连接：事务提交/回滚后按连接把对应结果标记为可能过期。
    tab_connections: HashMap<String, String>,
    /// 外壳下发的最新连接展示名（连接改名后页签上的目标按钮跟着显示新名，不改执行目标身份）。
    tab_connection_names: HashMap<String, String>,
    /// 事务结束后结果可能已过期的查询标签；重新执行该标签后清除。
    stale_results: HashSet<String>,
    /// 执行中按固定间隔重绘耗时；没有执行时自己结束。
    run_ticker: Option<gpui_kit::Task<()>>,
    links: HashMap<String, DraftLink>,
    grid: Entity<GridPane>,
    locale: Locale,
    pending_text: Option<String>,
    opens: Vec<OpenRequest>,
    targets: Vec<TargetRequest>,
    /// 工具条「运行」也是外壳的入口：按需连接与重放只有一份，面板不自己判断。
    owner: Option<gpui_kit::WeakEntity<crate::app::shell::Workbench>>,
    /// 外壳已经送来过一次连接清单；之前不判断“绑定的连接已不存在”。
    targets_known: bool,
    /// 目标按钮上一帧的位置：没有点击坐标时选择器从这里弹出。
    target_button: target::ButtonBounds,
    variable_values: HashMap<String, String>,
    /// 等着确认的那一批（风险确认或变量输入）是不是「实际执行分析」：确认后沿原路径重新发起时，
    /// 执行任务据此在发语句之前做只读前置判定。每次产生新的确认面板时覆盖。
    pending_analyze: bool,
    /// 每个查询标签自己的右侧面板状态（开关、大纲/对象）。
    side: HashMap<String, SideState>,
    side_width: f32,
    side_dragging: bool,
    side_column_filter: Option<Entity<InputState>>,
    /// 每个查询标签关联的本地 SQL 文件路径与最近保存目录。
    file_paths: HashMap<String, std::path::PathBuf>,
    last_save_dir: Option<std::path::PathBuf>,
    pending_saved: Vec<(String, String)>,
    /// 外壳密度；消息页和右侧面板的行高与控件高度跟它走。
    density: Density,
    /// 最近一次绘制时视口是否窄；窄窗口里右侧面板默认收起、打开时是浮层。
    narrow: bool,
    viewport_width: f32,
    /// 外壳下发的可用内容区宽度（已扣除停靠侧栏）；为 None 时回退到窗口视口宽度。
    content_width: Option<f32>,
    /// 测试用：消息页/右侧面板最近一次绘制时用的底色 (surface, chrome)。
    #[cfg(test)]
    drawn_colors: Option<(gpui_kit::Hsla, gpui_kit::Hsla)>,
    pending_completion: bool,
    pending_lint: Option<Vec<LintFinding>>,
    lint_seen: Option<(String, u64)>,
    timeout_ms: Option<u64>,
    polls: Arc<AtomicU32>,
    #[cfg(test)]
    last_timeout: Option<u64>,
    /// 外壳当前活动工作项是否是查询；为 false 时执行类命令只能拒绝。
    context_active: bool,
    focus_editor: bool,
    pending_pane_focus_switch: bool,
    seen_active: Option<String>,
    fold_key: Option<(String, String)>,
    fold_wait: Option<(String, String)>,
    painted: Option<(Option<String>, u64, usize)>,
    selected_object: Option<String>,
    variable_inputs: HashMap<String, (Entity<InputState>, String, gpui_kit::Subscription)>,
    grid_menu_requested: bool,
    /// 结果区（页签头、消息页、语句状态）收到右键：外壳据此打开结果区菜单而不是编辑器菜单。
    results_menu_requested: bool,
    /// 每个查询标签自己的结果区布局（普通 / 全屏 / 收起）。
    result_layout: HashMap<String, ResultLayout>,
    /// 每个查询标签自己的编辑器 / 结果分栏方向与分割比例（默认上下 50/50）。
    split_axis: HashMap<String, SplitAxis>,
    split_ratios: HashMap<String, f32>,
    split_dragging: bool,
    /// 观察结果网格的选区统计变化，驱动外壳状态栏实时更新。
    _grid_watch: gpui_kit::Subscription,
    /// 外壳同步过来的环境标签目录，用于将连接环境 ID 解析为语义色调与展示标签。
    env_tags: Vec<crate::connections::model::EnvTag>,
    /// 公开设置：编辑器字号/配色、查询读取行数、预览上限、对象上限、空值文本。
    editor_font: i64,
    editor_theme: String,
    page_size: u64,
    preview_kb: u64,
    object_page: usize,
    null_copy: String,
    /// 最近一次 capture 时活动编辑器的选区：(标签, 起, 止)，字节偏移。外壳插入模板时用。
    captured: Option<(String, usize, usize)>,
    /// 编辑器里 Ctrl/⌘+点击对象后交给外壳：树定位、结构页都在外壳里。
    definition_sink: Option<ObjectHandler>,
    /// 每个标签最近一次画错误标记时的结果代次；同一批结果只画一次，编辑清掉后不再重画。
    marks_seen: HashMap<String, u64>,
    /// 正在重命名的固定结果页签。
    pin_rename: Option<PinRename>,
    /// 执行计划视图：用户在本会话里选过的视图（画布 / 列表 / 原始），没选过时按节点数取默认；
    /// 选择跨结果保留。树上选中的节点（前序下标）由画布与列表共享。
    plan_mode: Option<plan_view::PlanMode>,
    plan_selected: usize,
    /// 计划画布的缩放与平移。
    plan_canvas: plan_canvas::CanvasState,
    /// 计划树容器的焦点：整棵树只占一个 Tab 停靠点，只有它持有焦点时才处理导航键。
    plan_focus: gpui_kit::FocusHandle,
    /// 错误诊断详情（结果语句卡/消息页）的焦点；命令或编辑器动作打开详情后把焦点送进来，
    /// Esc 关闭详情并把焦点还给编辑器。
    diagnostic_focus: gpui_kit::FocusHandle,
    focus_diagnostic: bool,
    /// 每个查询页签最近一次本地拦截/风险取消的结构化诊断（只读守卫、本地校验、风险取消）。
    local_diagnostics: HashMap<String, diagnostic::LocalDiagnostic>,
    /// 风险确认模态框的焦点；打开时聚焦一次（risk_focused），关闭后焦点回到编辑器。
    /// 切换活动标签时重置 risk_focused：回到仍在等待确认的标签，焦点重新落在模态框而不是被盖住的编辑器。
    risk_focus: gpui_kit::FocusHandle,
    risk_focused: bool,
    /// 点遮罩后模态框强调边框闪一下；代数用来让旧的定时器不覆盖新的闪烁。
    risk_flash: bool,
    risk_flash_gen: u64,
    /// 展开了完整 SQL 的那一条非查询结果（标签、批次、语句）；换结果后自动回到折叠。
    outcome_sql_open: Option<(String, u64, usize)>,
    /// 计划树的滚动句柄：跨帧保存，键盘或建议跳转后把选中节点滚进视口。
    plan_scroll: gpui_kit::ScrollHandle,
    /// 下一帧要滚进视口的节点（前序下标）。
    plan_reveal: Option<usize>,
    /// 最近一次画出的计划节点数；键盘导航按它钳制首尾，0 表示当前没有可选节点。
    plan_len: usize,
    /// 当前计划属于哪份结果（标签、执行批次、语句、结果页）；换了结果就回到树视图第一个节点。
    plan_key: Option<(Option<String>, u64, usize, ResultView)>,
    /// 目标选择器：候选连接（含未打开的）与弹层状态；选未打开的连接时请外壳先连接。
    target_choices: Vec<target::TargetChoice>,
    target_picker: target::TargetPicker,
    connect_request: Option<TargetConnectRequest>,
    /// 活动查询工作项正在等待连接的目标（由外壳按发起工作项下发，不是页面全局的待连接状态）。
    pending_target: Option<String>,
    /// 统计绑定结果代次和来源；同一 SQL 再执行或切换目标后不复用旧计数。
    row_count: Option<(CountIdentity, RowCount)>,
    /// 等待应用的行注释切换（Ctrl/⌘+/）：命令层没有窗口，交给下一帧的 apply_pending 执行。
    /// 存的是按下快捷键时活动查询标签的 id；那时不是查询工作项就不挂起，
    /// 之后切了工作项或标签，请求按 id 对不上作废，不落在别的页面或别的标签上。
    pending_comment: Option<String>,
    /// 挂起的注释请求是块注释（⌘⇧/）而不是行注释（⌘/）。
    pending_block_comment: bool,
    /// 最近一次格式化失败的位置：(查询标签, 原文字节偏移, 当时的草稿)。草稿改过后不再跳转。
    format_failure: Option<(String, usize, String)>,
    /// 结果页签条的滚动句柄：跨帧保存，不能每帧新建。
    result_scroll: gpui_kit::ScrollHandle,
    /// 上一次已经滚过的（当前页签下标，页签数量）。
    result_scroll_seen: Option<(Option<usize>, usize)>,
    /// 还没确认进入视口的滚动请求。
    result_scroll_pending: Option<tabs::Reveal>,
    /// 结果头、行数摘要与语句结果里的转圈：隔离实体，动画帧不通知查询页和工作台。
    spinners: crate::ui::loading::SpinnerPool,
    /// 这一帧取好的转圈视图（结果头、行数摘要、语句进度、首次运行、目标连接中）；只在运行时画出来。
    frame_spinners: Option<[gpui_kit::AnyView; 5]>,
    _target_tab_sub: gpui_kit::Subscription,
}

#[derive(Clone, Debug, PartialEq)]
enum RowCount {
    Running,
    Done(i64),
    Failed(String),
}

/// 统计完整行数用的语句：把结果语句当子查询包一层 COUNT(*)，去掉结尾分号。
fn count_sql(sql: &str) -> String {
    let body = sql.trim().trim_end_matches(';').trim_end();
    format!("SELECT COUNT(*) FROM (\n{body}\n) rillsql_count")
}

/// SQL 保存弹窗的默认目录：优先记住的上次保存目录，其次用户文档/主目录或当前工作目录，避免每次落在临时目录。
pub(crate) fn default_save_dir(last_save_dir: Option<&std::path::Path>) -> std::path::PathBuf {
    if let Some(dir) = last_save_dir.filter(|dir| dir.is_dir()) {
        return dir.to_path_buf();
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(std::path::PathBuf::from) {
        let documents = home.join("Documents");
        if documents.is_dir() {
            return documents;
        }
        if home.is_dir() {
            return home;
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.is_dir() {
            return cwd;
        }
    }
    std::env::temp_dir()
}

/// 诊断动作的目标：当前批的物理结果页，或固定结果快照的稳定 id。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiagnosticActionTarget {
    Page(usize),
    Pinned(u64),
}

struct PinRename {
    id: u64,
    original: Option<String>,
    input: Entity<InputState>,
    painted: bool,
    _keep: gpui_kit::Subscription,
    _blur: gpui_kit::Subscription,
}

/// 失败语句在草稿里要标的范围。偏移标到那个词（至少一个字符，不跨行）；行号标整行；
/// 驱动没给位置时标整条语句。范围对不上草稿的结果不标。
/// 偏移落在输入末尾或换行上（如 PG “at end of input”）时没有可标的字符，空范围会被编辑器丢掉：
/// 改标它前面最近的非空白字符；前面全是空白时标偏移所在的整行。
pub fn error_ranges(draft: &str, results: &[desk::StatementView]) -> Vec<Range<usize>> {
    error_marks(draft, results).into_iter().map(|(range, _)| range).collect()
}

/// 失败语句在草稿里的范围和错误原文。没有原文时用状态词，悬停和结果头都读这一份。
pub fn error_marks(draft: &str, results: &[desk::StatementView]) -> Vec<(Range<usize>, String)> {
    let mut marks = Vec::new();
    for view in results {
        let Some(mark) = view.error_mark else { continue };
        let range = match mark {
            ErrorMark::Statement => view.range.map(|(start, end)| start..end),
            ErrorMark::Offset(offset) => {
                let offset = offset.min(draft.len());
                draft.is_char_boundary(offset).then(|| {
                    let rest = &draft[offset..];
                    let word = rest.chars().take_while(|ch| ch.is_alphanumeric() || *ch == '_').map(char::len_utf8).sum::<usize>();
                    let single = rest.chars().next().filter(|ch| *ch != '\n' && *ch != '\r').map(char::len_utf8).unwrap_or(0);
                    let len = word.max(single);
                    if len > 0 {
                        return offset..offset + len;
                    }
                    let before = &draft[..offset];
                    match before.char_indices().rev().find(|(_, ch)| !ch.is_whitespace()) {
                        Some((at, ch)) => at..at + ch.len_utf8(),
                        None => line_at(draft, offset),
                    }
                })
            }
            ErrorMark::Line(line) => {
                let mut start = 0;
                let mut found = None;
                for (index, text) in draft.split('\n').enumerate() {
                    if index == line {
                        found = Some(start..start + text.trim_end_matches('\r').len());
                        break;
                    }
                    start += text.len() + 1;
                }
                found
            }
        };
        if let Some(range) = range.filter(|range| range.end <= draft.len() && range.start < range.end) {
            let message = if view.message.trim().is_empty() {
                if view.state().is_unknown() {
                    crate::i18n::text(crate::i18n::interface_locale(), "query.log.unknown")
                } else {
                    view.status.clone()
                }
            } else {
                view.message.clone()
            };
            marks.push((range, message));
        }
    }
    marks
}

/// 编辑器要呈现的执行错误：错误位置、出错语句范围（语句底色）、引擎给出的错误码、摘要与原文。
/// 错误码只取驱动结构化字段，不从原始消息里猜；摘要来自共享诊断，原文只留给结果/消息区展示与复制。
pub fn exec_errors(draft: &str, results: &[desk::StatementView], engine: &str, locale: Locale) -> Vec<crate::ui::ExecError> {
    results
        .iter()
        .enumerate()
        .filter_map(|(index, view)| {
            let (range, message) = error_marks(draft, std::slice::from_ref(view)).into_iter().next()?;
            let statement = view.range.map(|(start, end)| start..end).filter(|range| range.start < range.end && range.end <= draft.len());
            let code = view.error_code.clone().filter(|code| !code.trim().is_empty());
            let summary = diagnostic::derive_info(view, Some(index), engine)
                .map(|info| diagnostic::summary(locale, &info))
                .unwrap_or_else(|| statement_message(locale, &view.status, &view.message));
            Some(crate::ui::ExecError { range, statement, code, message, summary })
        })
        .collect()
}

/// 偏移所在的整行（不含换行和行尾 \r）。
fn line_at(draft: &str, offset: usize) -> Range<usize> {
    let start = draft[..offset].rfind('\n').map_or(0, |at| at + 1);
    let end = draft[offset..].find('\n').map_or(draft.len(), |at| offset + at);
    let end = if draft[start..end].ends_with('\r') { end - 1 } else { end };
    start..end.max(start)
}

/// 结果标题里的执行状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultTiming {
    None,
    Running,
    Cancelling,
    Cancelled,
    Elapsed(u64),
}

/// 结果标题里的耗时：一秒以内按毫秒，再长按秒。
/// 语句的说明文字。执行层给“没执行到”的语句写的是固定的中文说明，界面按当前语言换成同一个状态词。
pub fn statement_message(locale: Locale, status: &str, message: &str) -> String {
    match StatementState::from_wire(status) {
        StatementState::Skipped => i18n::text(locale, "query.log.skipped"),
        // 未知/未识别状态没有原文时显示未知，不落入成功文案。
        StatementState::Unknown | StatementState::Unrecognized if message.trim().is_empty() => i18n::text(locale, "query.log.unknown"),
        _ => {
            // 修订 6：CALL 的额外说明按界面语言显示。
            crate::query::commands::localize_call_notes(message, locale)
        }
    }
}

/// 自动改写让实际语句多出/改掉的那段文字里的读取上限数字；取不到时退回原文，不编造。
fn rewrite_value(added: &str) -> String {
    let digits: String = added.chars().filter(|ch| ch.is_ascii_digit()).collect();
    if digits.is_empty() { added.trim().to_owned() } else { digits }
}

/// 自动改写的一句话说明：追加还是替换、改成了多少。
pub fn rewrite_clause(locale: Locale, rewrite: &AutoRewrite) -> String {
    let key = match (rewrite.kind.as_str(), rewrite.replaced) {
        ("limit", 0) => "query.rewrite.limitAppend",
        ("limit", _) => "query.rewrite.limitReplace",
        ("top", 0) => "query.rewrite.topAppend",
        ("top", _) => "query.rewrite.topReplace",
        _ => "query.rewrite.fetchReplace",
    };
    // 方言的行数上限关键字就是改写种类本身（大写），文案里不写死某个方言。
    let keyword = rewrite.kind.to_ascii_uppercase();
    i18n::fill(&i18n::text(locale, key), &[("value", &rewrite_value(&rewrite.added)), ("keyword", &keyword)])
}

/// “这条语句被执行前改写过”的完整说明；手写 LIMIT 且没被改写时不产生说明。
pub fn rewrite_note(locale: Locale, rewrite: &AutoRewrite) -> String {
    i18n::fill(&i18n::text(locale, "query.rewrite.note"), &[("clause", &rewrite_clause(locale, rewrite))])
}

/// 语句文本的代码块：等宽、凹陷底、柔和细边框，与说明文字分得开，长语句自动换行。
fn sql_block(id: &'static str, sql: String, mono: &SharedString, p: &Palette) -> AnyElement {
    div()
        .id(id)
        .test_support()
        .aria_label(SharedString::from(sql.clone()))
        .px(px(Space::MD))
        .py(px(Space::MD))
        .rounded(px(Radius::CONTROL))
        .border_1()
        .border_color(p.line_soft)
        .bg(p.sunken)
        .font_family(mono.clone())
        .text_size(px(TypeScale::SM))
        .text_color(p.text_muted)
        .child(SharedString::from(sql))
        .into_any_element()
}

/// 失败语句的语句区：被自动改写过时，先一行说明改写，再给出真正执行过的语句；
/// 没有改写（手写 LIMIT、DDL）时只给出语句本身。草稿就在编辑器里，不再把原句重复一遍。
#[inline(never)]
fn statement_sql_block(result: &desk::StatementView, failed: bool, locale: Locale, mono: &SharedString, p: &Palette) -> AnyElement {
    let rewritten = if failed { result.rewrite.as_ref().zip(result.sent_sql.clone()) } else { None };
    let Some((rewrite, sent)) = rewritten else {
        return sql_block("query-statement-sql", result.sql.clone(), mono, p);
    };
    let note = rewrite_note(locale, rewrite);
    div()
        .id("query-rewrite")
        .test_support()
        .flex()
        .flex_col()
        .gap(px(Space::SM))
        .child(
            div()
                .id("query-rewrite-note")
                .test_support()
                .aria_label(SharedString::from(note.clone()))
                .flex()
                .items_start()
                .gap(px(Space::SM))
                .text_size(px(TypeScale::SM))
                .text_color(p.text_muted)
                .child(div().flex_none().pt(px(Space::XXS)).child(kit::icon(IconName::Info, 13., p.text_faint)))
                .child(div().flex_1().min_w_0().child(SharedString::from(note))),
        )
        .child(sql_block("query-rewrite-sql", sent, mono, p))
        .into_any_element()
}

/// 执行中的实时耗时：一分钟内精确到 0.1 秒，之后按分秒显示。
pub fn running_label(elapsed: std::time::Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{:.1} s", elapsed.as_secs_f64())
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

pub fn elapsed_label(ms: u64) -> String {
    if ms >= 1000 {
        format!("{:.2} s", ms as f64 / 1000.)
    } else {
        format!("{ms} ms")
    }
}

/// 只有一条成功、只读且被读取上限截断的语句才允许“加载更多”。
/// 重新执行会再跑一次语句，写语句不能因为翻页被偷偷重放。
fn is_pageable(sheet: &desk::StatementView) -> bool {
    sheet.state() == StatementState::Ok
        && !sheet.columns.is_empty()
        && matches!(
            crate::query::first_keyword(&sheet.sql).as_str(),
            "SELECT" | "WITH" | "VALUES" | "TABLE"
        )
}

fn load_more_plan(results: &[desk::StatementView], page_size: u64) -> Option<(String, u64)> {
    if results.len() != 1 {
        return None;
    }
    let sheet = &results[0];
    if !sheet.truncated || !is_pageable(sheet) {
        return None;
    }
    Some((sheet.sql.clone(), (sheet.rows.len() as u64).saturating_add(page_size.max(1))))
}

/// 最多排队一份快照。视图消失后继续完成已发起的查询，释放服务端副本；
/// 不重放语句，也不把已经提交的写操作当成取消。终态送达后等接收端处理并关闭。
async fn forward_run_snapshots(
    query: &crate::query::QueryState,
    started: RunDto,
    snapshots: tokio::sync::mpsc::Sender<Result<RunDto, String>>,
    polls: &AtomicU32,
) {
    let run_id = started.id.clone();
    let mut pending = started.batch_state().is_pending();
    let mut generation = 0;
    let _ = snapshots.send(Ok(started)).await;
    while pending {
        match crate::query::commands::poll_snapshot(query, &run_id, true, Some(generation)).await {
            Ok((next, snap)) => {
                generation = next;
                polls.fetch_add(1, Ordering::Relaxed);
                pending = snap.batch_state().is_pending();
                let _ = snapshots.send(Ok(snap)).await;
            }
            Err(error) => {
                polls.fetch_add(1, Ordering::Relaxed);
                let _ = snapshots.send(Err(error)).await;
                break;
            }
        }
    }
    // 接收端只在处理终态或视图消失后关闭，取消操作因此仍能找到正在交付的运行。
    snapshots.closed().await;
    crate::query::commands::release_run(query, &run_id);
}

/// 加载更多会按"结果来自的目标"重跑同一条 SQL；标签当前目标已经换了（换库、换连接）
/// 就不能在新目标上续读旧结果，入口隐藏。没有结果来源记录时视为同一目标。
fn load_more_targets_match(results_target: Option<&desk::Target>, current: Option<&desk::Target>) -> bool {
    match (results_target, current) {
        (Some(from), Some(now)) => from.connection_id == now.connection_id && from.database == now.database && from.schema == now.schema,
        (Some(_), None) => false,
        (None, _) => true,
    }
}

enum ObjectRead {
    Pending(futures::future::AbortHandle),
    Failed(std::time::Instant),
}

impl ObjectRead {
    fn blocks_retry(&self) -> bool {
        match self {
            Self::Pending(_) => true,
            Self::Failed(since) => since.elapsed() < std::time::Duration::from_secs(30),
        }
    }

    fn abort(&self) {
        if let Self::Pending(handle) = self { handle.abort(); }
    }
}

impl Drop for QueryPane {
    fn drop(&mut self) {
        for handle in self.metadata_reads.values() { handle.abort(); }
        for read in self.object_reads.values() { read.abort(); }
    }
}

/// 语句里引用的表要按需读取的列元数据：(键, 连接, 库, 模式, 表)。
/// 名字第一段是库的引擎（MySQL）里，`其他库.表` 读那个库的表（修订 6：跨库限定表的别名列补全靠它）。
fn statement_metadata_requests(
    draft: &str,
    target: &desk::Target,
    engine: crate::catalog::Engine,
    objects: &[TreeObject],
) -> Vec<(String, String, String, String, String)> {
    let parsed = crate::query::complete::parse_scope(draft);
    let mut requests = Vec::new();
    for table in parsed.tables.into_iter().chain(parsed.target) {
        if parsed.ctes.iter().any(|cte| cte.eq_ignore_ascii_case(&table.name)) { continue; }
        // 名字第一段是库（而不是模式）的引擎：`库.表` 指向另一个库。
        let mysql = crate::adapters::catalog_of(engine).qualifier_is_database();
        let database = if mysql && !table.schema.is_empty() { table.schema.clone() } else { target.database.clone() };
        let mut schema = if mysql { String::new() } else if table.schema.is_empty() { target.schema.clone() } else { table.schema };
        if schema.is_empty() && crate::adapters::adapter(engine).capabilities().shows_schemas {
            let candidates: Vec<_> = objects.iter().filter(|object| object.connection_id == target.connection_id && object.database == database && object.name.eq_ignore_ascii_case(&table.name)).collect();
            if candidates.len() == 1 { schema = candidates[0].schema.clone(); }
        }
        let key = format!("{}\u{1}{}\u{1}{}\u{1}{}", target.connection_id, database, schema, table.name);
        if requests.iter().any(|request: &(String, String, String, String, String)| request.0 == key) { continue; }
        requests.push((key, target.connection_id.clone(), database, schema, table.name));
    }
    requests
}

impl QueryPane {
    /// 当前结果能否在标签此刻的目标上续读。
    fn load_more_allowed(&self) -> bool {
        load_more_targets_match(self.desk.results_target().as_ref(), self.desk.target().as_ref())
    }

    pub fn new(services: Arc<AppServices>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let grid = cx.new(|cx| GridPane::new(Arc::clone(&services), window, cx));
        // 上次选的计划视图（画布 / 列表 / 原始）：跨会话记住。
        let remembered_plan_mode = services.state.ui_prefs().get().plan_view.as_deref().and_then(plan_view::PlanMode::parse);
        let weak = cx.entity().downgrade();
        let target_tab_sub = cx.intercept_keystrokes(move |event, window, cx| {
            let key = event.keystroke.key.as_str();
            let mods = &event.keystroke.modifiers;
            if mods.control || mods.alt || mods.platform {
                return;
            }
            let Some(pane) = weak.upgrade() else {
                return;
            };
            if !pane.read(cx).context_active || crate::ui::ShellOverlayOpen::is_covered(window, cx) {
                return;
            }
            if pane.read(cx).target_picker.anchor.is_some() {
                if key == "tab" {
                    let backward = mods.shift;
                    cx.stop_propagation();
                    pane.update(cx, |pane, cx| pane.cycle_target_connection(backward, cx));
                    return;
                }
                if !mods.shift && matches!(key, "left" | "right") && pane.read(cx).target_filter(cx).is_empty() {
                    let col = if key == "left" { target::TargetColumn::Connections } else { target::TargetColumn::Databases };
                    cx.stop_propagation();
                    pane.update(cx, |pane, cx| pane.switch_target_column(col, cx));
                    return;
                }
            }
            if !mods.shift && key == "escape" {
                if pane.read(cx).pin_rename.is_some() {
                    cx.stop_propagation();
                    pane.update(cx, |pane, cx| pane.cancel_pin_rename(cx));
                    return;
                }
                if pane.read(cx).diagnostic_focus.contains_focused(window, cx) {
                    cx.stop_propagation();
                    pane.update(cx, |pane, cx| {
                        pane.focus_diagnostic = false;
                        pane.focus_editor = true;
                        cx.notify();
                    });
                    return;
                }
                if pane.read(cx).narrow && pane.read(cx).side_open() && pane.read(cx).target_picker.anchor.is_none() {
                    cx.stop_propagation();
                    pane.update(cx, |pane, cx| pane.command("close-side", cx));
                }
            }
        });
        let last_stats = std::cell::Cell::new(None::<SelectionStats>);
        let grid_watch = cx.observe(&grid, move |_, grid, cx| {
            let stats = grid.read(cx).selection_stats();
            if last_stats.replace(stats) != stats {
                cx.notify();
            }
        });
        Self {
            desk: Desk::new(),
            metadata_seen: HashSet::new(),
            metadata_reads: HashMap::new(),
            object_reads: HashMap::new(),
            metadata_context: None,
            completion_stamp: None,
            metadata_epoch: 0,
            metadata_gate: Arc::clone(&services.metadata_gate),
            services,
            editors: HashMap::new(),
            editor_watch: HashMap::new(),
            run_clock: HashMap::new(),
            batch_controls: HashMap::new(),
            run_transactions: HashMap::new(),
            run_effects: HashMap::new(),
            tab_connections: HashMap::new(),
            tab_connection_names: HashMap::new(),
            stale_results: HashSet::new(),
            run_ticker: None,
            links: HashMap::new(),
            grid,
            locale: Locale::ZhCn,
            pending_text: None,
            opens: Vec::new(),
            targets: Vec::new(),
            owner: None,
            targets_known: false,
            target_button: Default::default(),
            variable_values: HashMap::new(),
            pending_analyze: false,
            side: HashMap::new(),
            side_width: side::PANEL_WIDTH,
            side_dragging: false,
            side_column_filter: None,
            file_paths: HashMap::new(),
            last_save_dir: None,
            pending_saved: Vec::new(),
            row_count: None,
            density: Density::Compact,
            narrow: false,
            viewport_width: 1200.,
            content_width: None,
            #[cfg(test)]
            drawn_colors: None,
            pending_completion: false,
            pending_lint: None,
            lint_seen: None,
            timeout_ms: None,
            polls: Arc::new(AtomicU32::new(0)),
            #[cfg(test)]
            last_timeout: None,
            context_active: false,
            focus_editor: false,
            pending_pane_focus_switch: false,
            seen_active: None,
            fold_key: None,
            fold_wait: None,
            painted: None,
            selected_object: None,
            variable_inputs: HashMap::new(),
            grid_menu_requested: false,
            results_menu_requested: false,
            result_layout: HashMap::new(),
            split_axis: HashMap::new(),
            split_ratios: HashMap::new(),
            split_dragging: false,
            _grid_watch: grid_watch,
            env_tags: Vec::new(),
            editor_font: 13,
            editor_theme: "auto".to_owned(),
            page_size: 100,
            preview_kb: 1,
            object_page: 500,
            null_copy: "NULL".to_owned(),
            captured: None,
            definition_sink: None,
            marks_seen: HashMap::new(),
            pin_rename: None,
            plan_mode: remembered_plan_mode,
            plan_selected: 0,
            plan_canvas: plan_canvas::CanvasState::default(),
            plan_focus: cx.focus_handle().tab_stop(true),
            diagnostic_focus: cx.focus_handle(),
            focus_diagnostic: false,
            local_diagnostics: HashMap::new(),
            risk_focus: cx.focus_handle(),
            risk_focused: false,
            risk_flash: false,
            risk_flash_gen: 0,
            outcome_sql_open: None,
            plan_scroll: gpui_kit::ScrollHandle::new(),
            plan_reveal: None,
            plan_len: 0,
            plan_key: None,
            target_choices: Vec::new(),
            target_picker: target::TargetPicker::default(),
            connect_request: None,
            pending_target: None,
            pending_comment: None,
            pending_block_comment: false,
            format_failure: None,
            result_scroll: gpui_kit::ScrollHandle::new(),
            result_scroll_seen: None,
            result_scroll_pending: None,
            spinners: crate::ui::loading::SpinnerPool::new(),
            frame_spinners: None,
            _target_tab_sub: target_tab_sub,
        }
    }

    /// 跳转定义的出口。未设置时 Ctrl/⌘+点击什么也不做。
    pub fn set_definition_sink(&mut self, sink: ObjectHandler) {
        self.definition_sink = Some(sink);
    }

    /// 跳转目标在查询页目录里的完整规格；对象树还没读到它时，外壳仍用它打开结构页。
    pub fn definition_spec(&self, link: &ObjectLink) -> Option<String> {
        let object = self.desk.objects().iter().find(|object| {
            object.connection_id == link.connection_id
                && object.database == link.database
                && object.schema.eq_ignore_ascii_case(&link.schema)
                && object.name.eq_ignore_ascii_case(&link.name)
        })?;
        Some(object_spec(object, &self.desk.environment_of(&object.connection_id)))
    }

    /// 最近一次 capture 记下的活动标签选区（字节偏移）。
    pub fn captured_selection(&self) -> Option<(String, usize, usize)> {
        self.captured.clone()
    }

    pub fn catalog_revision(&self) -> u64 { self.desk.catalog_revision() }

    pub fn tree_objects(&self) -> &[TreeObject] {
        self.desk.objects()
    }

    pub fn tree_error(&self) -> &str {
        self.desk.tree_error()
    }

    pub fn remember_environments(&mut self, pairs: Vec<(String, String)>) {
        self.desk.remember_environments(pairs);
    }

    pub fn remember_env_tags(&mut self, tags: Vec<crate::connections::model::EnvTag>) {
        self.env_tags = tags;
    }

    /// 按外壳一致的 `EnvTag` 规则将连接环境 ID 解析为 `(tone, label)`；无标签或 `none` 返回 `None`。
    fn resolve_env_display(&self, env: &str) -> Option<(String, String)> {
        let trimmed = env.trim();
        if trimmed.is_empty() || trimmed == crate::connections::model::ENV_NONE {
            return None;
        }
        let matched = self.env_tags.iter().find(|tag| tag.id == trimmed);
        let tone = matched
            .map(|tag| tag.tone.trim())
            .filter(|tone| !tone.is_empty())
            .unwrap_or(trimmed)
            .to_owned();
        let label = matched
            .map(|tag| tag.label.trim())
            .filter(|label| !label.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let builtin = match trimmed.to_ascii_lowercase().as_str() {
                    "prod" | "production" => Some("ui.conn.env.prod"),
                    "test" | "staging" => Some("ui.conn.env.test"),
                    "dev" | "development" => Some("ui.conn.env.dev"),
                    _ => None,
                };
                if let Some(key) = builtin {
                    i18n::text(self.locale, key)
                } else {
                    let key = format!("ui.conn.env.{trimmed}");
                    let value = i18n::text(self.locale, &key);
                    if value == key { trimmed.to_owned() } else { value }
                }
            });
        Some((tone, label))
    }

    /// 外壳密度下发到查询页；变了返回 true，调用方据此重绘。
    pub fn set_density(&mut self, density: Density) -> bool {
        let changed = self.density != density;
        self.density = density;
        changed
    }

    /// 外壳下发的可用内容区宽度（已扣除停靠侧栏）；变化达到 0.5px 时返回 true。
    pub fn set_content_width(&mut self, width: f32) -> bool {
        if !width.is_finite() || width <= 0. {
            return false;
        }
        if self.content_width.is_some_and(|current| (current - width).abs() < 0.5) {
            return false;
        }
        self.content_width = Some(width);
        self.viewport_width = width;
        self.narrow = width < side::NARROW_WIDTH;
        true
    }

    /// 活动查询标签编辑器的实时光标位置与选区字符数（供外壳状态栏读取）。
    pub fn active_caret(&self, cx: &App) -> Option<Caret> {
        let id = self.desk.active_id()?;
        let editor = self.editors.get(id)?;
        let caret = editor.read(cx).caret();
        Some(Caret { line: caret.line, col: caret.col, chars: caret.chars, lines: caret.lines })
    }

    /// 活动查询标签结果网格的实时多格选区统计（供外壳状态栏读取；收起或非表格结果时返回 None）。
    pub fn active_selection_stats(&self, cx: &App) -> Option<SelectionStats> {
        if self.result_layout() == ResultLayout::Collapsed || self.desk.result_view() == ResultView::Messages {
            return None;
        }
        if !self.desk.shown_result().is_some_and(|result| !result.columns.is_empty()) {
            return None;
        }
        self.grid.read(cx).selection_stats()
    }

    /// 活动标签保存的分栏方向偏好（默认上下分栏）。
    pub fn split_axis(&self) -> SplitAxis {
        self.desk.active_id().and_then(|id| self.split_axis.get(id)).copied().unwrap_or_default()
    }

    /// 当前实际生效的分栏方向：视口窄于 800px 时自动回退为上下分栏，避免左右两栏挤压。
    pub fn effective_split_axis(&self) -> SplitAxis {
        if self.narrow { SplitAxis::Vertical } else { self.split_axis() }
    }

    /// 活动标签当前的分割比例（0.15..=0.85，默认 0.5）。
    pub fn split_ratio(&self) -> f32 {
        self.desk.active_id().and_then(|id| self.split_ratios.get(id)).copied().unwrap_or(DEFAULT_SPLIT_RATIO)
    }

    /// 切换活动标签的上下 / 左右分栏；若当前结果区全屏或收起，自动回到普通分栏态。
    pub fn toggle_split_axis(&mut self, cx: &mut Context<Self>) {
        if self.narrow {
            return;
        }
        let Some(id) = self.desk.active_id().map(str::to_owned) else {
            return;
        };
        let next = match self.split_axis() {
            SplitAxis::Vertical => SplitAxis::Horizontal,
            SplitAxis::Horizontal => SplitAxis::Vertical,
        };
        if next == SplitAxis::Vertical {
            self.split_axis.remove(&id);
        } else {
            self.split_axis.insert(id, next);
        }
        if self.result_layout() != ResultLayout::Normal {
            self.set_result_layout(ResultLayout::Normal);
        }
        cx.notify();
    }

    /// 双击分隔条复位活动标签的分割比例为 50/50。
    pub fn reset_split_ratio(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.desk.active_id().map(str::to_owned) {
            self.split_ratios.remove(&id);
        }
        self.split_dragging = false;
        cx.notify();
    }

    /// 活动查询标签的右侧面板状态。
    pub fn side_state(&self) -> SideState {
        self.desk.active_id().and_then(|id| self.side.get(id)).copied().unwrap_or_default()
    }

    /// 活动查询标签的右侧面板此刻是否打开（未动过时按最近一次绘制的宽窄取默认值）。
    pub fn side_open(&self) -> bool {
        self.side_state().is_open(self.narrow)
    }

    fn update_side(&mut self, change: impl FnOnce(&mut SideState, bool)) {
        let Some(id) = self.desk.active_id().map(str::to_owned) else {
            return;
        };
        let narrow = self.narrow;
        change(self.side.entry(id).or_default(), narrow);
    }

    pub fn set_query_timeout_sec(&mut self, seconds: i64) {
        self.timeout_ms = if seconds > 0 { Some(seconds as u64 * 1000) } else { None };
    }

    /// 把公开设置下发给编辑器和结果网格；无需重启，下一次绘制就生效。
    pub fn apply_public_settings(&mut self, settings: &crate::state::ShellSettings, cx: &mut Context<Self>) {
        let form = crate::app::views::settings::SettingsForm::from_settings(settings);
        // 自动别名是全局的：所有 SQL 编辑器的补全下一次请求时读取。
        SqlEditor::publish_auto_alias(form.completion_alias, cx);
        self.editor_font = form.editor_font;
        self.editor_theme = form.editor_theme;
        self.page_size = u64::try_from(form.page_size.max(1)).unwrap_or(1);
        self.preview_kb = u64::try_from(form.preview_kb.max(1)).unwrap_or(1);
        self.object_page = usize::try_from(form.object_page.max(1)).unwrap_or(1);
        // 保留原始设置；GridPane::set_null_copy 负责转成显示文本，避免二次归一。
        self.null_copy = form.null_copy.clone();
        self.desk.set_page_size(self.page_size);
        let font = self.editor_font;
        let theme = self.editor_theme.clone();
        kit::set_editor_surface(&theme, cx);
        for editor in self.editors.values() {
            // 每帧都会下发一次；值没变时不要 notify，否则编辑器会持续重绘。
            let unchanged = {
                let current = editor.read(cx);
                current.font_size() == font && current.theme() == theme
            };
            if unchanged {
                continue;
            }
            editor.update(cx, |editor, cx| {
                editor.set_font_size(font);
                editor.set_theme(&theme);
                cx.notify();
            });
        }
        let preview_kb = self.preview_kb;
        let null_copy = self.null_copy.clone();
        let empty_hint = form.empty_display != "blank";
        self.grid.update(cx, |grid, cx| {
            // 预览上限变了：结果网格按新上限重读表数据，或说明查询结果需要重新执行。
            grid.set_preview_kb(preview_kb, cx);
            grid.set_null_copy(&null_copy);
            grid.set_empty_hint(empty_hint, cx);
        });
    }

    pub fn editor_font(&self) -> i64 {
        self.editor_font
    }

    pub fn editor_theme(&self) -> &str {
        &self.editor_theme
    }

    pub fn page_size(&self) -> u64 {
        self.page_size
    }

    /// 下一次查询执行真正会用的读取行数上限（Desk 的当前值）。
    pub fn run_limit(&self) -> u64 {
        self.desk.page_size()
    }

    pub fn preview_kb(&self) -> u64 {
        self.preview_kb
    }

    pub fn object_page(&self) -> usize {
        self.object_page
    }

    pub fn null_copy(&self) -> &str {
        &self.null_copy
    }

    /// 已经建好的 SqlEditor 个数（懒建：当前标签和访问过的标签才有）。
    #[cfg(test)]
    pub fn editor_count(&self) -> usize {
        self.editors.len()
    }

    /// 这一帧取好的转圈（见 `frame_spinners`）。
    fn frame_spinner(&self, slot: usize) -> Option<AnyElement> {
        self.frame_spinners.as_ref().map(|views| views[slot].clone().into_any_element())
    }

    pub fn request_focus(&mut self) {
        self.focus_editor = true;
    }

    #[cfg(test)]
    pub fn has_object(&self, name: &str) -> bool {
        self.desk.objects().iter().any(|object| object.name == name)
    }

    #[cfg(test)]
    pub fn run_count(&self) -> u32 {
        self.desk.executions()
    }

    pub fn executed(&self) -> bool {
        self.desk.executed()
    }

    pub fn note(&self) -> String {
        self.desk.active_note()
    }

    /// 当前查询是否仍在执行；交换面板据此显示“结果尚未就绪”。
    pub fn busy(&self) -> bool {
        self.desk.active_id().is_some_and(|id| self.desk.running_ids().iter().any(|running| running == id))
    }

    /// 当前查询项的当前语句结果（列、已读取行、是否有表头）。
    /// 直接读 Desk 的结果，避免交换面板取到上一帧的网格快照。
    #[allow(clippy::type_complexity)]
    pub fn exchange_result(&self) -> (Vec<String>, Vec<Vec<Option<String>>>, bool) {
        let Some(sheet) = self.desk.shown_result() else {
            return (Vec::new(), Vec::new(), false);
        };
        (sheet.columns.clone(), sheet.rows.clone(), !sheet.columns.is_empty())
    }

    pub fn exchange_columns(&self) -> Vec<String> { self.desk.shown_result().map(|sheet| sheet.columns.clone()).unwrap_or_default() }

    pub fn exchange_truncated(&self) -> bool { self.desk.shown_result().is_some_and(|sheet| sheet.truncated) }

    pub fn exchange_stamp(&self) -> (Option<String>, u64, usize, bool, String) {
        (self.desk.active_id().map(str::to_owned), self.desk.view_gen(), self.desk.statement(), self.busy(), self.exchange_context())
    }

    /// 交换面板全量导出用的查询来源：当前展示结果对应的用户原文语句与产生它的目标。
    /// 固定结果、多语句、多结果集、没有结果集或没有执行目标时返回 None：这些不能重新执行导出。
    /// 返回顺序：(connection_id, engine, database, 用户原文语句, 是否单条语句且单结果集)。
    pub fn exchange_query_source(&self) -> Option<(String, String, String, String, bool)> {
        // 固定结果不是当前这次执行的结果，重新执行得到的是另一份数据。
        if self.desk.shown_pinned_target().is_some() {
            return None;
        }
        let view = self.desk.shown_result()?;
        // 一次执行里多于一条语句、或这条语句返回多个结果集时，不重新执行导出。
        let single = self.desk.results().len() == 1 && view.result_set.is_none();
        if !single || view.state() != StatementState::Ok || view.columns.is_empty() {
            return None;
        }
        let target = self.desk.results_target()?;
        let sql = view.sql.trim();
        if sql.is_empty() {
            return None;
        }
        Some((target.connection_id, target.engine, target.database, sql.to_owned(), true))
    }

    /// 当前查询目标的连接 / 库，用于交换面板标明来源。
    pub fn exchange_context(&self) -> String {
        let target = match self.desk.shown_pinned_target() { Some(target) => target, None => self.desk.results_target().or_else(|| self.desk.target()) };
        target.map(|target| {
            let name = if target.connection_name.is_empty() { target.connection_id } else { target.connection_name };
            if target.database.is_empty() {
                name
            } else {
                format!("{name} / {}", target.database)
            }
        }).unwrap_or_default()
    }

    #[cfg(test)]
    pub fn editor_text(&self, cx: &App) -> String {
        self.desk.active_id().and_then(|id| self.editors.get(id)).map(|editor| editor.read(cx).value(cx)).unwrap_or_default()
    }

    #[cfg(test)]
    pub fn editor_focused(&self, window: &Window, cx: &App) -> bool {
        let Some(id) = self.desk.active_id() else {
            return false;
        };
        self.editors.get(id).is_some_and(|editor| editor.read(cx).is_focused(window, cx))
    }

    /// 测试用：还挂着的行注释请求属于哪个查询标签；没有请求时为 None。
    #[cfg(test)]
    pub fn pending_comment_request(&self) -> Option<&str> {
        self.pending_comment.as_deref()
    }

    #[cfg(test)]
    pub fn polls(&self) -> u32 {
        self.polls.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn last_timeout(&self) -> Option<u64> {
        self.last_timeout
    }

    pub fn running(&self) -> bool {
        self.desk.active_running()
    }

    pub fn draft(&self) -> String {
        self.desk.draft()
    }

    /// 测试用：结果表格的焦点格、查看面板是否打开，以及把键盘焦点交给表格。
    #[cfg(test)]
    pub fn grid_focus_cell(&self, cx: &App) -> Option<(usize, usize)> {
        self.grid.read(cx).focus_cell()
    }

    #[cfg(test)]
    pub fn grid_viewer_open(&self, cx: &App) -> bool {
        self.grid.read(cx).viewer_open()
    }

    #[cfg(test)]
    pub fn grid_focus_handle(&self, cx: &App) -> gpui_kit::FocusHandle {
        self.grid.read(cx).focus_handle()
    }

    #[cfg(test)]
    pub fn select_grid_cell(&mut self, row: usize, column: usize, cx: &mut Context<Self>) {
        self.grid.update(cx, |grid, cx| grid.select_for_menu(row, column, cx));
    }

    pub fn cell(&self, row: usize, col: usize, cx: &App) -> String {
        self.grid.read(cx).cell(row, col)
    }

    pub fn grid_uncommitted(&self, cx: &App) -> bool {
        self.grid.read(cx).uncommitted()
    }

    /// 当前活动查询结果（若有结果键）下的实时暂存也先记入对应上下文快照，
    /// 这样按页签汇总未提交时不会漏掉尚未切换过的实时编辑。
    fn capture_live_result_context(&mut self, cx: &mut impl gpui_kit::AppContext) {
        let key = self.grid.update(cx, |grid, _| grid.current_context_key().map(str::to_owned));
        if let Some(key) = key {
            self.grid.update(cx, |grid, _| {
                grid.store_context(&key);
            });
        }
    }

    /// 哪些查询页签名下（含非活动页签的结果上下文快照）仍有未提交的网格暂存。
    pub fn grid_uncommitted_tabs(&mut self, cx: &mut Context<Self>) -> HashSet<String> {
        self.capture_live_result_context(cx);
        let keys = self.grid.update(cx, |grid, _| grid.uncommitted_context_keys());
        let mut tabs = HashSet::new();
        for tab_id in self.desk.tab_ids() {
            let prefix = Desk::tab_context_prefix(&tab_id);
            if keys.iter().any(|key| key.starts_with(&prefix)) {
                tabs.insert(tab_id);
            }
        }
        // 没有结果键的手工/测试网格：把实时暂存记到活动查询页签。
        if self.grid.read(cx).uncommitted() {
            if let Some(active) = self.desk.active_id() {
                tabs.insert(active.to_owned());
            }
        }
        tabs
    }

    /// 一个查询页签当前批次的结果上下文前缀（新批次/草稿替换时清理旧当前快照）。
    fn forget_current_context(&mut self, tab_id: &str, cx: &mut Context<Self>) {
        let prefix = Desk::current_context_prefix(tab_id);
        self.grid.update(cx, |grid, _| {
            grid.forget_contexts_with_prefix(&prefix);
        });
    }

    /// 关闭页签时清掉该页签名下全部当前批次与固定结果上下文。
    fn forget_tab_context(&mut self, tab_id: &str, cx: &mut Context<Self>) {
        let prefix = Desk::tab_context_prefix(tab_id);
        self.grid.update(cx, |grid, _| {
            grid.forget_contexts_with_prefix(&prefix);
        });
    }

    pub fn grid_writable(&self, cx: &App) -> bool {
        self.grid.read(cx).writable()
    }

    pub fn grid_command(&mut self, id: &str, cx: &mut Context<Self>) -> Option<String> {
        self.grid.update(cx, |grid, cx| grid.command(id, cx))
    }

    pub fn grid_banner(&self, cx: &App) -> String {
        self.grid.read(cx).banner()
    }

    #[cfg(test)]
    pub fn make_active_result_writable_for_test(&mut self, key: &str, cx: &mut Context<Self>) {
        self.grid.update(cx, |grid, cx| grid.make_query_result_writable_for_test(key, cx));
        self.capture_live_result_context(cx);
    }

    #[cfg(test)]
    pub fn stage_active_result_cell_for_test(&mut self, row: usize, column: usize, value: &str, cx: &mut Context<Self>) -> bool {
        let staged = self.grid.update(cx, |grid, _| grid.stage_cell(row, column, value));
        if staged {
            self.capture_live_result_context(cx);
        }
        staged
    }

    #[cfg(test)]
    pub fn plant_customers(&mut self) {
        use crate::query::desk::OpenLink;
        self.desk.set_links(vec![OpenLink {
            id: "notes".to_owned(),
            name: "笔记".to_owned(),
            engine: "sqlite".to_owned(),
            databases: vec!["main".to_owned()],
            environment: "dev".to_owned(),
        }]);
        self.desk.set_objects(
            vec![TreeObject {
                connection_id: "notes".to_owned(),
                connection_name: "笔记".to_owned(),
                engine: "sqlite".to_owned(),
                database: "main".to_owned(),
                schema: String::new(),
                name: "customers".to_owned(),
                kind: "table".to_owned(),
            }],
            vec!["main".to_owned()],
        );
    }

    /// 两个连接里有同名表：对象动作必须按完整目标区分，不能只比对象名。
    #[cfg(test)]
    pub fn plant_same_name_objects(&mut self) {
        use crate::query::desk::OpenLink;
        self.desk.set_links(vec![
            OpenLink {
                id: "pg".to_owned(),
                name: "销售库".to_owned(),
                engine: "postgres".to_owned(),
                databases: vec!["shop".to_owned()],
                environment: "dev".to_owned(),
            },
            OpenLink {
                id: "pg2".to_owned(),
                name: "仓库库".to_owned(),
                engine: "postgres".to_owned(),
                databases: vec!["shop".to_owned()],
                environment: "prod".to_owned(),
            },
        ]);
        self.desk.set_objects(
            vec![
                TreeObject {
                    connection_id: "pg".to_owned(),
                    connection_name: "销售库".to_owned(),
                    engine: "postgres".to_owned(),
                    database: "shop".to_owned(),
                    schema: "public".to_owned(),
                    name: "orders".to_owned(),
                    kind: "table".to_owned(),
                },
                TreeObject {
                    connection_id: "pg2".to_owned(),
                    connection_name: "仓库库".to_owned(),
                    engine: "postgres".to_owned(),
                    database: "shop".to_owned(),
                    schema: "public".to_owned(),
                    name: "orders".to_owned(),
                    kind: "table".to_owned(),
                },
            ],
            vec!["shop".to_owned()],
        );
    }

    /// 工具条的「运行」与「更多」里的运行项外壳只认一份：交回 Workbench 走按需连接。
    pub(crate) fn attach_owner(&mut self, owner: gpui_kit::WeakEntity<crate::app::shell::Workbench>) {
        self.owner = Some(owner);
    }

    /// 面板自己的运行入口：先收起编辑器文本，再把命令交回外壳。
    /// 面板正在更新时不能同步回头更新外壳（会重入），defer 到这一轮结束。
    fn delegate_run(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        // 非活动查询由 command_impl 给统一说明，不在这里排队建连。
        if !self.context_active {
            return false;
        }
        let Some(owner) = self.owner.clone() else { return false };
        self.capture(cx);
        let id = id.to_owned();
        cx.defer(move |cx| {
            if let Some(owner) = owner.upgrade() {
                owner.update(cx, |view, cx| view.perform(&id, cx));
            }
        });
        true
    }

    /// 把事务提交/回滚等共享控制命令交给外壳统一执行，不在面板里复制第二套事务状态机。
    fn delegate_shell_command(&self, id: &str, cx: &mut Context<Self>) {
        if let Some(owner) = self.owner.clone() {
            let id = id.to_owned();
            cx.defer(move |cx| {
                if let Some(owner) = owner.upgrade() {
                    owner.update(cx, |view, cx| view.perform(&id, cx));
                }
            });
        }
    }

    /// 工具条、更多菜单与编辑器快捷键都从这里进；运行类命令交回外壳统一按需连接。
    pub fn command(&mut self, id: &str, cx: &mut Context<Self>) {
        if runs_query(id) && self.delegate_run(id, cx) {
            cx.notify();
            return;
        }
        self.command_impl(id, cx);
    }

    /// 外壳转发进来的命令（perform → forward_query）：按需连接已经过一次，不再回头。
    pub fn forwarded_command(&mut self, id: &str, cx: &mut Context<Self>) {
        self.command_impl(id, cx);
    }

    fn command_impl(&mut self, id: &str, cx: &mut Context<Self>) {
        // 执行计划视图：切换计划树 / 原始结果、选中计划节点。只改视图状态。
        // 建议跳转、鼠标点节点和树内方向键都只改 plan_selected 这一份选中，并把它滚进视口。
        if let Some(mode) = id.strip_prefix("plan-view:").and_then(plan_view::PlanMode::parse) {
            self.plan_mode = Some(mode);
            let store = Arc::clone(self.services.state.ui_prefs());
            if let Some((revision, bytes)) = store.update(|prefs| prefs.plan_view = Some(mode.id().to_owned())) {
                runtime().spawn_blocking(move || {
                    let _ = store.write_revision(revision, &bytes);
                });
            }
            if mode != plan_view::PlanMode::Raw {
                self.plan_reveal = Some(self.plan_selected);
            }
            cx.notify();
            return;
        }
        if let Some(action) = id.strip_prefix("plan-canvas:") {
            match action {
                "fit" => self.plan_canvas.fit(),
                "reset" => self.plan_canvas.zoom_reset(),
                "in" => self.plan_canvas.zoom_in(),
                "out" => self.plan_canvas.zoom_out(),
                _ => {}
            }
            cx.notify();
            return;
        }
        if let Some(index) = id.strip_prefix("plan-select:").and_then(|index| index.parse::<usize>().ok()) {
            let index = match self.plan_len {
                0 => index,
                len => index.min(len - 1),
            };
            self.plan_selected = index;
            self.plan_reveal = Some(index);
            cx.notify();
            return;
        }
        if let Some(key) = id.strip_prefix("plan-nav:") {
            if let Some(index) = plan_view::step(self.plan_selected, self.plan_len, key) {
                self.plan_selected = index;
                self.plan_reveal = Some(index);
                cx.notify();
            }
            return;
        }
        // 行注释：命令层没有窗口，先挂起，下一帧只对真正有焦点的 SQL 编辑器执行。
        // 只有当前活动工作项就是这次请求的查询标签时才挂起；表格/结构/设置等页面
        // 按同一条快捷键什么都不排，回到查询时也不会执行这次残留的请求。
        if id == "toggle-comment" || id == "toggle-block-comment" {
            self.pending_comment = if self.context_active { self.desk.active_id().map(str::to_owned) } else { None };
            self.pending_block_comment = id == "toggle-block-comment";
            cx.notify();
            return;
        }
        // 表/结构等非查询工作项激活时，补全、格式化、执行、计划、变量、取消和语句选择
        // 都不能落在隐藏的查询标签上。
        if requires_active_query(id) && !self.context_active {
            self.desk.set_active_note(NOT_ACTIVE_QUERY);
            cx.notify();
            return;
        }
        if let Some(connection) = id.strip_prefix("bind-connection:") {
            self.queue_connection(connection);
            cx.notify();
            return;
        }
        if id == "query-tx-commit" {
            self.delegate_shell_command(crate::app::shell::transaction::COMMIT, cx);
            return;
        }
        if id == "query-tx-rollback" {
            self.delegate_shell_command(crate::app::shell::transaction::ROLLBACK, cx);
            return;
        }
        if let Some(database) = id.strip_prefix("database:") {
            self.queue_database(database);
            cx.notify();
            return;
        }
        if let Some(rest) = id.strip_prefix("object:") {
            // 用完整目标定位对象：同名对象不会因为只比 连接:对象名 而串到一起。
            if let Some(target) = ObjectTarget::parse(rest) {
                if let Some(object) = self
                    .desk
                    .objects()
                    .iter()
                    .find(|object| {
                        target.matches_parts(
                            &object.connection_id,
                            &object.database,
                            &object.schema,
                            &object.name,
                        )
                    })
                    .cloned()
                {
                    let spec = object_spec(&object, &self.desk.environment_of(&object.connection_id));
                    self.selected_object = Some(spec);
                    self.queue_object(&object);
                } else {
                    // 目标已不在目录里：保留原选择并说明原因，不静默改用同名对象。
                    self.desk.set_active_note(&i18n::text(self.locale, "catalog.tree.staleObject"));
                }
            }
            cx.notify();
            return;
        }
        if let Some(index) = id.strip_prefix("outline-run:") {
            if let Ok(index) = index.parse::<usize>() {
                self.run_outline(index, cx);
            }
            cx.notify();
            return;
        }
        if let Some(index) = id.strip_prefix("outline:") {
            if let Ok(index) = index.parse::<usize>() {
                let _ = self.jump_to_statement(index, cx);
            }
            cx.notify();
            return;
        }
        if id == "toggle-split-axis" {
            self.toggle_split_axis(cx);
            return;
        }
        if id == "reset-split-ratio" {
            self.reset_split_ratio(cx);
            return;
        }
        if id == "copy-error" {
            // 统一复制语义：服务器原文逐字复制，本地错误复制本地化摘要，不拼接错误码。
            let engine = self.diagnostic_engine();
            let text = self
                .failure_view()
                .and_then(|view| diagnostic::derive_info(view, None, &engine).map(|info| diagnostic::copy_text(self.locale, &info)));
            match text {
                Some(text) => {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
                    self.desk.set_active_note(&i18n::text(self.locale, "query.errors.copied"));
                }
                None => self.desk.set_active_note(&i18n::text(self.locale, "query.log.noPosition")),
            }
            cx.notify();
            return;
        }
        if id == "jump-format-error" {
            if !self.jump_to_format_failure(cx) {
                self.desk.set_active_note(&i18n::text(self.locale, "query.log.noPosition"));
            }
            cx.notify();
            return;
        }
        if id == "jump-error" {
            if !self.jump_to_failure(cx) {
                self.desk.set_active_note(&i18n::text(self.locale, "query.log.noPosition"));
            }
            cx.notify();
            return;
        }
        if id == "query-view:diagnostic" {
            self.show_error_details(cx);
            return;
        }
        if let Some(index) = id.strip_prefix("statement:") {
            if let Ok(index) = index.parse::<usize>() {
                self.desk.set_statement(index);
                self.desk.set_result_view(ResultView::Current);
                self.rebind_grid(cx);
            }
            cx.notify();
            return;
        }
        if let Some(view) = id.strip_prefix("query-view:") {
            let view = match view {
                "current" => Some(ResultView::Current),
                "messages" => Some(ResultView::Messages),
                other => other.strip_prefix("pinned:").and_then(|pin| pin.parse::<u64>().ok()).map(ResultView::Pinned),
            };
            // 表格是否需要重新绑定由结果代次决定（sync_grid）：消息页与当前结果之间切换不重绑。
            if let Some(view) = view {
                let _ = self.desk.set_result_view(view);
            }
            cx.notify();
            return;
        }
        if let Some(pin) = id.strip_prefix("unpin:") {
            if let Ok(pin) = pin.parse::<u64>() {
                let tab_id = self.desk.active_id().map(str::to_owned);
                if self.desk.unpin(pin) {
                    if let Some(tab_id) = tab_id.as_deref() {
                        let key = Desk::pinned_context_key(tab_id, pin);
                        self.grid.update(cx, |grid, _| {
                            grid.forget_context(&key);
                        });
                    }
                    if self.pin_rename.as_ref().is_some_and(|item| item.id == pin) {
                        self.pin_rename = None;
                    }
                    self.rebind_grid(cx);
                }
            }
            cx.notify();
            return;
        }
        if let Some(index) = id.strip_prefix("log:") {
            if let Ok(index) = index.parse::<usize>() {
                self.open_log_entry(index, cx);
            }
            cx.notify();
            return;
        }
        if let Some(mode) = id.strip_prefix("side-mode:") {
            let mode = match mode {
                "object" => SideMode::Object,
                _ => SideMode::Outline,
            };
            self.update_side(|state, _| {
                state.mode = mode;
                state.open = Some(true);
            });
            cx.notify();
            return;
        }
        if id == "pin-result" {
            if self.desk.pin_current().is_some() {
                self.rebind_grid(cx);
            }
            cx.notify();
            return;
        }
        if id.starts_with("result-") {
            self.result_command(id, cx);
            cx.notify();
            return;
        }
        self.capture(cx);
        match id {
            "execute-query" | "run-selection" => self.start(RunScope::Auto, None, cx),
            "run-current" => self.start(RunScope::Current, None, cx),
            "run-script" => self.start(RunScope::Script, None, cx),
            "request-cancel" => self.cancel(cx),
            "query-load-more" => self.load_more(cx),
            "format" => self.format(cx),
            "toggle-outcome-sql" => {
                let key = self.outcome_key();
                self.outcome_sql_open = if self.outcome_sql_open.as_ref() == Some(&key) { None } else { Some(key) };
                cx.notify();
            }
            "clear-error-marks" => {
                if let Some(editor) = self.desk.active_id().and_then(|id| self.editors.get(id)).cloned() {
                    editor.update(cx, |editor, cx| editor.clear_errors(cx));
                }
            }
            "autocomplete" => self.complete(cx),
            "explain" => self.explain(ExplainMode::Estimate, cx),
            "explain-analyze" => self.explain(ExplainMode::Analyze, cx),
            "expand-star" => self.expand(cx),
            "toggle-side" => {
                self.update_side(|state, narrow| state.open = Some(!state.is_open(narrow)));
                cx.notify();
            }
            "close-side" => {
                self.update_side(|state, _| state.open = Some(false));
                cx.notify();
            }
            "switch-pane-focus" => {
                self.pending_pane_focus_switch = true;
                cx.notify();
            }
            // 旧入口：“语句大纲”开关。打开时固定在大纲页。
            "toggle-outline" => {
                self.update_side(|state, narrow| {
                    let open = !(state.is_open(narrow) && state.mode == SideMode::Outline);
                    state.open = Some(open);
                    if open {
                        state.mode = SideMode::Outline;
                    }
                });
                cx.notify();
            }
            "refresh-tree" => self.refresh_tree(cx),
            "confirm-variables" => self.confirm_variables(cx),
            "confirm-risks" => {
                self.risk_focused = false;
                self.focus_editor = true;
                self.confirm_risks(cx);
            }
            // 点遮罩：不取消，只把焦点送回确认框并闪一下边框，提醒还有一批语句在等确认。
            "attend-risks" => {
                if self.desk.pending_risks().is_none() {
                    return;
                }
                self.risk_focused = false;
                self.focus_editor = false;
                self.risk_flash = true;
                self.risk_flash_gen += 1;
                if !cfg!(test) {
                    let generation = self.risk_flash_gen;
                    cx.spawn(async move |view, cx| {
                        cx.background_executor().timer(std::time::Duration::from_millis(600)).await;
                        let _ = view.update(cx, |pane, cx| {
                            if pane.risk_flash_gen == generation {
                                pane.risk_flash = false;
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
                cx.notify();
            }
            "cancel-risks" => {
                let prompt = self.desk.pending_risks();
                let had = prompt.is_some();
                let first = prompt.as_ref().and_then(|prompt| prompt.statements.first().map(|statement| (statement.index, statement.sql.clone())));
                let target = self.desk.target();
                self.desk.cancel_risks();
                self.risk_flash = false;
                let note = if had { risk_panel::cancelled_note(self.locale) } else { String::new() };
                if had {
                    let (index, sql) = first.map(|(index, sql)| (Some(index), sql)).unwrap_or((None, String::new()));
                    let effect = target
                        .as_ref()
                        .map(|target| diagnostic::statement_effect(&target.engine, &sql))
                        .unwrap_or(StatementEffect::MayWrite);
                    let info = ErrorInfo {
                        source: FailureSource::Risk,
                        category: ErrorCategory::RiskBlocked,
                        raw_message: String::new(),
                        code: None,
                        detail: None,
                        hint: None,
                        position: None,
                        write_outcome: WriteOutcome::NotSent,
                        effect,
                        statement: index,
                        result_set: None,
                        sent_sql: None,
                        inferred: false,
                    };
                    self.set_local_diagnostic(info, note.clone(), (!sql.trim().is_empty()).then_some(sql), index, target);
                }
                self.desk.set_active_note(&note);
                // 取消后焦点回到编辑器，可以直接继续编辑或执行。
                self.risk_focused = false;
                self.focus_editor = true;
                cx.notify();
            }
            "cancel-variables" => {
                self.desk.cancel_variables();
                self.variable_values.clear();
                cx.notify();
            }
            "open-sql-file" => {
                if let Some(owner) = self.owner.clone() {
                    cx.defer(move |cx| {
                        if let Some(owner) = owner.upgrade() {
                            owner.update(cx, |view, cx| view.perform("open-file", cx));
                        }
                    });
                } else {
                    self.prompt_open(cx);
                }
            }
            "save-sql-file" => self.save_sql_file(cx),
            _ => {}
        }
    }

    pub fn sync(&mut self, tabs: &[TabSnap], active: Option<&str>, locale: Locale, window: &mut Window, cx: &mut Context<Self>) -> SyncEffect {
        let context = active.is_some_and(|id| tabs.iter().any(|tab| tab.id == id));
        let effect = self.prepare(tabs, active, locale, context, cx);
        self.apply_grid_locale(locale, cx);
        self.ensure_editors(window, cx);
        effect
    }

    /// 网格是独立实体，父页面换语言时必须主动下发并重绘，否则工具栏保留旧语言。
    pub fn apply_grid_locale(&mut self, locale: Locale, cx: &mut Context<Self>) {
        let changed = self.grid.update(cx, |grid, _| grid.set_locale(locale));
        if changed {
            self.grid.update(cx, |_, cx| cx.notify());
        }
    }

    /// 把外壳标签和编辑器草稿对齐。不创建编辑器，所以命令层没有 Window 也能调用。
    /// context 由外壳给出：只有查询工作项处于活动状态且在工作区时才是 true。
    pub fn prepare(&mut self, tabs: &[TabSnap], active: Option<&str>, locale: Locale, context: bool, cx: &mut Context<Self>) -> SyncEffect {
        if self.locale != locale {
            // 编辑器里的错误摘要按界面语言生成；语言切换后重画既有标记与摘要。
            self.marks_seen.clear();
        }
        self.locale = locale;
        let previous_tab_ids = self.desk.tab_ids();
        let next = active.map(str::to_owned);
        // 只有正在编辑的标签（以及刚离开的那个）可能有还没收回的输入；其余标签的编辑器文本
        // 在离开时已经收回，不再逐个读全文。
        let previous = self.seen_active.clone();
        if next != self.seen_active {
            self.seen_active = next;
            // 活动标签变了（含切到表格、结构等不画查询页的标签再回来）：确认框需要重新取焦点。
            self.risk_focused = false;
            if self.seen_active.is_some() {
                self.focus_editor = true;
            }
        }
        let live = |id: &str| active == Some(id) || previous.as_deref() == Some(id);
        let ids: Vec<String> = tabs.iter().map(|tab| tab.id.clone()).collect();
        for tab in tabs {
            self.desk.import_tab(&tab.id, &tab.draft, target_of(tab));
            // 查询页自己刚选的库还没回到外壳时不覆盖；其余情况外壳是目标的唯一来源。
            if !self.targets.iter().any(|pending| pending.id == tab.id) {
                self.desk.follow_target(&tab.id, target_of(tab));
            }
            self.tab_connections.insert(tab.id.clone(), tab.connection_id.clone().unwrap_or_default());
            match tab.connection_name.as_deref().filter(|name| !name.is_empty()) {
                Some(name) => {
                    self.tab_connection_names.insert(tab.id.clone(), name.to_owned());
                }
                None => {
                    self.tab_connection_names.remove(&tab.id);
                }
            }
            if !self.links.contains_key(&tab.id) {
                self.links.insert(
                    tab.id.clone(),
                    DraftLink { applied: tab.draft.clone(), editor: tab.draft.clone(), dirty: false },
                );
            }
            if self.pending_text.is_none() && live(&tab.id) {
                if let Some(editor) = self.editors.get(&tab.id) {
                    let text = editor.read(cx).value(cx);
                    if let Some(link) = self.links.get_mut(&tab.id) {
                        if link.editor != text {
                            link.editor = text;
                            link.dirty = true;
                        }
                    }
                }
            }
            let action = self.links.get_mut(&tab.id).map(|link| desk::sync_draft(link, &tab.draft));
            match action {
                Some(DraftSync::Pull) => {
                    self.desk.replace_draft(&tab.id, &tab.draft, &self.services.tasks);
                    self.forget_current_context(&tab.id, cx);
                    if active == Some(tab.id.as_str()) {
                        self.pending_text = Some(tab.draft.clone());
                    } else {
                        // 后台标签的草稿被外壳改写：丢掉它的旧编辑器，下次切过去时按新草稿重建。
                        self.editors.remove(&tab.id);
                        self.editor_watch.remove(&tab.id);
                    }
                }
                Some(DraftSync::Push(text)) => self.desk.set_tab_draft(&tab.id, &text),
                Some(DraftSync::Same) | None => {}
            }
        }
        self.desk.focus_tab(active);
        self.context_active = context && active.is_some_and(|id| self.desk.has_tab(id));
        self.desk.retain_tabs(&ids, &self.services.tasks);
        for removed in previous_tab_ids.iter().filter(|id| !ids.iter().any(|keep| keep == *id)) {
            self.forget_tab_context(removed, cx);
        }
        self.editors.retain(|id, _| ids.iter().any(|keep| keep == id));
        self.editor_watch.retain(|id, _| ids.iter().any(|keep| keep == id));
        self.run_clock.retain(|id, _| ids.iter().any(|keep| keep == id));
        self.batch_controls.retain(|id, control| self.desk.has_token(id, control.ticket.token));
        self.run_transactions.retain(|id, _| ids.iter().any(|keep| keep == id));
        self.run_effects.retain(|id, _| ids.iter().any(|keep| keep == id));
        self.tab_connections.retain(|id, _| ids.iter().any(|keep| keep == id));
        self.tab_connection_names.retain(|id, _| ids.iter().any(|keep| keep == id));
        self.stale_results.retain(|id| ids.iter().any(|keep| keep == id));
        self.links.retain(|id, _| ids.iter().any(|keep| keep == id));
        self.local_diagnostics.retain(|id, _| ids.iter().any(|keep| keep == id));
        self.side.retain(|id, _| ids.iter().any(|keep| keep == id));
        self.file_paths.retain(|id, _| ids.iter().any(|keep| keep == id));
        self.result_layout.retain(|id, _| ids.iter().any(|keep| keep == id));
        self.split_axis.retain(|id, _| ids.iter().any(|keep| keep == id));
        self.split_ratios.retain(|id, _| ids.iter().any(|keep| keep == id));
        self.desk.refresh_outline();
        self.note_lint();
        // 结果切换统一入口：页签、语句、固定结果与目标变化都在这里对齐网格上下文；
        // 并把当前活动结果的实时上下文存入结果键，供按页签汇总未提交。
        self.sync_grid(cx);
        self.capture_live_result_context(cx);
        let mut drafts = Vec::new();
        for tab in tabs {
            let Some(text) = self.desk.tab_draft(&tab.id) else { continue };
            if text == tab.draft {
                continue;
            }
            if let Some(link) = self.links.get_mut(&tab.id) {
                link.applied = text.clone();
                if self.pending_text.is_none() {
                    link.editor = text.clone();
                }
                link.dirty = false;
            }
            drafts.push((tab.id.clone(), text));
        }
        let executed = tabs.iter().filter_map(|tab| self.desk.executed_sql(&tab.id).map(|sql| (tab.id.clone(), sql))).collect();
        SyncEffect {
            drafts,
            running: self.desk.running_ids(),
            executed,
            saved: std::mem::take(&mut self.pending_saved),
            opens: std::mem::take(&mut self.opens),
            targets: std::mem::take(&mut self.targets),
            selected_object: self.selected_object.take(),
        }
    }

    /// 懒建编辑器：只给当前标签建 `SqlEditor`。其余标签只存草稿文本，第一次切过去时再建；
    /// 访问过的标签保留编辑器（撤销栈、光标、折叠都还在）。几百个标签时实体数不随标签数增长。
    pub fn ensure_editors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = self.desk.active_id().map(str::to_owned) else {
            return;
        };
        for id in [active] {
            if self.editors.contains_key(&id) || !self.desk.has_tab(&id) {
                continue;
            }
            let sql = self.desk.tab_draft(&id).unwrap_or_default();
            let font = self.editor_font;
            let theme = self.editor_theme.clone();
            let editor = cx.new(|cx| SqlEditor::new(window, cx));
            let pane = cx.weak_entity();
            editor.update(cx, |editor, cx| {
                // 嵌入查询工作台时隐藏 22px 独立光标条，光标行列并入全局状态栏以释放编辑高度。
                editor.set_show_status_bar(false);
                editor.set_font_size(font);
                editor.set_theme(&theme);
                editor.set_sql(&sql, window, cx);
                // 链接在编辑器更新里触发；推迟到这一轮结束再交给外壳，外壳会回头读编辑器。
                editor.set_object_sink(Rc::new(move |link: ObjectLink, cx: &mut App| {
                    let pane = pane.clone();
                    cx.defer(move |cx| {
                        let sink = pane.upgrade().and_then(|pane| pane.read(cx).definition_sink.clone());
                        if let Some(sink) = sink {
                            sink(link, cx);
                        }
                    });
                }));
            });
            // 光标位置、选区字符数或文本版本任一变化时通知查询页，驱动工具条与外壳状态栏实时更新。
            let read_caret = |editor: &SqlEditor| {
                let c = editor.caret();
                Caret { line: c.line, col: c.col, chars: c.chars, lines: c.lines }
            };
            let last_caret = std::cell::Cell::new(read_caret(editor.read(cx)));
            let version = std::cell::Cell::new(editor.read(cx).version());
            let detail_pending = std::cell::Cell::new(editor.read(cx).detail_request_pending());
            let watch = cx.observe(&editor, move |_, editor, cx| {
                let editor = editor.read(cx);
                let caret = read_caret(editor);
                let caret_changed = last_caret.replace(caret) != caret;
                let changed = version.replace(editor.version()) != editor.version();
                let detail_requested = detail_pending.replace(editor.detail_request_pending()) != editor.detail_request_pending();
                if caret_changed || changed || detail_requested {
                    cx.notify();
                }
            });
            self.editor_watch.insert(id.clone(), watch);
            self.editors.insert(id.clone(), editor);
            self.links.insert(id, DraftLink { applied: sql.clone(), editor: sql, dirty: false });
        }
    }

    /// 测试用：把一批结果当作一次完成的执行写到活动标签（含消息记录）。
    #[cfg(test)]
    pub fn plant_run(&mut self, results: Vec<desk::StatementView>, cx: &mut Context<Self>) {
        let tab = self.desk.active_id().map(str::to_owned);
        self.desk.plant_run(results);
        if let Some(tab) = tab {
            self.forget_current_context(&tab, cx);
        }
        self.rebind_grid(cx);
        self.capture_live_result_context(cx);
    }

    /// 测试用：消息页/右侧面板最近一次绘制时用的底色 (surface, chrome)。
    #[cfg(test)]
    pub fn drawn_colors(&self) -> Option<(gpui_kit::Hsla, gpui_kit::Hsla)> {
        self.drawn_colors
    }

    pub fn show_sheet(&mut self, columns: Vec<String>, rows: Vec<Vec<String>>, cx: &mut Context<Self>) {
        let rows = rows.into_iter().map(|row| row.into_iter().map(Some).collect()).collect();
        let tab = self.desk.active_id().map(str::to_owned);
        self.desk.set_active_sheet(columns, rows);
        if let Some(tab) = tab {
            self.forget_current_context(&tab, cx);
        }
        self.rebind_grid(cx);
    }

    fn capture(&mut self, cx: &App) {
        let Some(id) = self.desk.active_id().map(str::to_owned) else {
            return;
        };
        let Some(editor) = self.editors.get(&id) else {
            return;
        };
        let text = editor.read(cx).value(cx);
        let range = editor.read(cx).selected_range(cx);
        self.desk.focus_tab(Some(&id));
        self.desk.set_tab_draft(&id, &text);
        self.desk.set_selection(range.start, range.end, range.end);
        self.captured = Some((id.clone(), range.start, range.end));
        if let Some(link) = self.links.get_mut(&id) {
            link.editor = text;
            link.dirty = false;
        }
    }

    fn note_lint(&mut self) {
        if !self.context_active {
            return;
        }
        let Some(id) = self.desk.active_id().map(str::to_owned) else {
            return;
        };
        if self.desk.running_ids().iter().any(|running| running == &id) {
            return;
        }
        let version = self.desk.version();
        if self.lint_seen.as_ref().is_some_and(|(seen, seen_version)| seen == &id && *seen_version == version) {
            return;
        }
        let engine = self.desk.target().map(|target| target.engine).unwrap_or_default();
        let sql = self.desk.draft();
        let Some(ticket) = self.desk.issue(&self.services.tasks) else {
            return;
        };
        let findings = assist::lint_sql(&sql, &engine);
        if self.desk.accept_lint(&self.services.tasks, &ticket, findings.clone()) {
            self.lint_seen = Some((id, version));
            self.pending_lint = Some(findings);
        }
    }

    /// 结果标题的耗时状态：执行中、取消请求中、已取消，或当前语句自己的耗时。
    pub fn result_timing(&self) -> ResultTiming {
        let Some(id) = self.desk.active_id() else {
            return ResultTiming::None;
        };
        if self.desk.running_ids().iter().any(|running| running == id) {
            return if self.desk.batch_state() == BatchState::CancelRequested {
                ResultTiming::Cancelling
            } else {
                ResultTiming::Running
            };
        }
        if let ResultView::Pinned(_) = self.desk.result_view() {
            // 固定结果显示它自己那次的耗时，不跟当前执行的状态。
            return self.desk.shown_result().and_then(|result| result.elapsed_ms).map_or(ResultTiming::None, ResultTiming::Elapsed);
        }
        let results = self.desk.results();
        let active = results.get(self.desk.statement()).or_else(|| results.first());
        if self.desk.batch_state() == BatchState::Cancelled || active.is_some_and(|result| result.state() == StatementState::Cancelled) {
            return ResultTiming::Cancelled;
        }
        active.and_then(|result| result.elapsed_ms).map_or(ResultTiming::None, ResultTiming::Elapsed)
    }

    /// 大纲点击：在编辑器里选中第 index 条语句（从 1 开始）并滚到它。大纲按编辑器当前文本重算，
    /// 所以刚改过的草稿也不会跳到旧位置。找不到这条语句时什么也不做。
    fn jump_to_statement(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        self.capture(cx);
        self.desk.refresh_outline();
        let Some(item) = self.desk.outline().into_iter().find(|item| item.index == index) else {
            return false;
        };
        let Some(editor) = self.desk.active_id().and_then(|id| self.editors.get(id)).cloned() else {
            return false;
        };
        editor.update(cx, |editor, cx| editor.select_range(item.start..item.end, cx));
        self.focus_editor = true;
        true
    }

    /// 大纲的运行图标或双击：选中这一条，再按选区执行它，不把后面的语句一起发出去。
    fn run_outline(&mut self, index: usize, cx: &mut Context<Self>) {
        self.capture(cx);
        self.desk.refresh_outline();
        let Some(item) = self.desk.outline().into_iter().find(|item| item.index == index) else {
            return;
        };
        if let Some(editor) = self.desk.active_id().and_then(|id| self.editors.get(id)).cloned() {
            editor.update(cx, |editor, cx| editor.select_range(item.start..item.end, cx));
        }
        self.capture(cx);
        self.focus_editor = true;
        self.start(RunScope::Auto, None, cx);
    }

    /// 把对象面板点中的标识符插到当前光标或选区，并回到编辑器。
    pub(crate) fn insert_identifier(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.desk.active_id().and_then(|id| self.editors.get(id)).cloned() else {
            return;
        };
        editor.update(cx, |editor, cx| editor.insert_at_selection(text, window, cx));
        self.capture(cx);
        self.desk.refresh_outline();
        self.focus_editor = true;
        cx.notify();
    }

    fn begin_pin_rename(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pin) = self.desk.pinned().iter().find(|pin| pin.id == id) else {
            return;
        };
        let original = pin.custom_title.clone();
        let initial = SharedString::from(original.clone().filter(|title| !title.trim().is_empty()).unwrap_or_default());
        let placeholder = SharedString::from(i18n::text(self.locale, "query.results.rename"));
        let state = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(initial));
        let pane = cx.weak_entity();
        let subscription = cx.subscribe(&state, move |this, input, event: &InputEvent, cx| match event {
            InputEvent::Change => {
                let text = input.read(cx).value().to_string();
                let _ = this.desk.rename_pin(id, &text);
            }
            InputEvent::PressEnter { .. } | InputEvent::Blur => {
                // 回调里不能立刻丢掉订阅，等这一轮结束再收起输入框。
                let pane = pane.clone();
                cx.defer(move |cx| {
                    if let Some(pane) = pane.upgrade() {
                        pane.update(cx, |this, cx| this.finish_pin_rename(cx));
                    }
                });
            }
            _ => {}
        });
        let handle = gpui_kit::Focusable::focus_handle(state.read(cx), cx);
        let blur = cx.on_blur(&handle, window, |this, _, cx| {
            this.finish_pin_rename(cx);
        });
        self.focus_editor = false;
        state.update(cx, |input, cx| input.focus(window, cx));
        self.pin_rename = Some(PinRename { id, original, input: state, painted: false, _keep: subscription, _blur: blur });
        cx.notify();
    }

    fn finish_pin_rename(&mut self, cx: &mut Context<Self>) {
        if self.pin_rename.take().is_some() {
            cx.notify();
        }
    }

    pub fn cancel_pin_rename(&mut self, cx: &mut Context<Self>) {
        if let Some(rename) = self.pin_rename.take() {
            let _ = self.desk.rename_pin(rename.id, rename.original.as_deref().unwrap_or(""));
            cx.notify();
        }
    }

    /// 消息页里点一条记录：成功的切到它的结果；失败的跳到编辑器里的错误位置。
    /// 整次执行的失败/取消记录没有对应的结果，什么也不做。
    fn open_log_entry(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(entry) = self.desk.log().get(index).cloned() else {
            return;
        };
        let Some(statement) = entry.page else {
            return;
        };
        if statement >= self.desk.results().len() {
            return;
        }
        self.desk.set_statement(statement);
        if entry.failed() {
            if !self.jump_to_error(statement, cx) {
                self.desk.set_active_note(&i18n::text(self.locale, "query.log.noPosition"));
            }
        } else {
            self.desk.set_result_view(ResultView::Current);
        }
        self.rebind_grid(cx);
    }

    /// 当前草稿里这条结果语句的完整范围仍对应草稿侧语句时，返回编辑器和文本。
    /// 当前批只要求草稿未变且 range 有效（变量替换后 view.sql 是发送文本，与草稿占位符原文不同）；
    /// 固定结果额外由 `pinned_draft` 校验 range 上仍是固定时那条草稿原文，不能跨批复用页下标。
    fn validated_statement_text(
        &self,
        view: &desk::StatementView,
        pinned_draft: Option<&str>,
        cx: &App,
    ) -> Option<(Entity<SqlEditor>, String)> {
        let id = self.desk.active_id()?;
        let editor = self.editors.get(id)?.clone();
        let text = editor.read(cx).value(cx);
        if !self.desk.error_draft_matches(text.as_str()) {
            return None;
        }
        let (start, end) = view.range?;
        if start >= end || end > text.len() {
            return None;
        }
        if let Some(expected) = pinned_draft {
            if text.get(start..end)? != expected {
                return None;
            }
        }
        Some((editor, text))
    }

    /// 失败语句在编辑器里的完整范围与文本：重试只执行这一条已失败语句，
    /// 不使用可能过期的标签选区，也不把错误词范围当成执行目标。草稿改过时不返回。
    fn retry_target_for_view(
        &self,
        view: &desk::StatementView,
        pinned_draft: Option<&str>,
        cx: &App,
    ) -> Option<(Entity<SqlEditor>, Range<usize>, String)> {
        let (editor, text) = self.validated_statement_text(view, pinned_draft, cx)?;
        let (start, end) = view.range?;
        let sql = text.get(start..end)?.to_owned();
        (!sql.trim().is_empty()).then_some((editor, start..end, sql))
    }

    /// 在编辑器里选中这条结果的错误位置（与错误标记同一份范围）。
    /// 草稿在执行后改过时位置不再可信，不跳。
    fn jump_to_error_view(&mut self, view: &desk::StatementView, pinned_draft: Option<&str>, cx: &mut Context<Self>) -> bool {
        let Some((editor, text)) = self.validated_statement_text(view, pinned_draft, cx) else {
            return false;
        };
        let Some(range) = error_ranges(&text, std::slice::from_ref(view)).into_iter().next() else {
            return false;
        };
        editor.update(cx, |editor, cx| {
            editor.select_range(range.clone(), cx);
            if let Some(error_ix) = editor.exec_errors().iter().position(|e| e.range == range) {
                editor.open_error_detail(error_ix, cx);
            } else if !editor.exec_errors().is_empty() {
                editor.open_error_detail(0, cx);
            }
        });
        self.focus_editor = true;
        true
    }

    fn jump_to_error(&mut self, statement: usize, cx: &mut Context<Self>) -> bool {
        let Some(view) = self.desk.results().get(statement).cloned() else {
            return false;
        };
        self.jump_to_error_view(&view, None, cx)
    }

    /// 结果头和错误面板的定位：优先当前正在看的失败语句，否则这批里第一条失败。
    fn failure_view(&self) -> Option<&desk::StatementView> {
        match self.desk.result_view() {
            ResultView::Messages => None,
            ResultView::Pinned(_) => self.desk.shown_result().filter(|view| statement_failed(view)),
            ResultView::Current => {
                let results = self.desk.results();
                let current = results.get(self.desk.statement()).filter(|view| statement_failed(view));
                current.or_else(|| results.iter().find(|view| statement_failed(view)))
            }
        }
    }

    /// 当前显示结果的物理页下标（用于定位/重试等按当前批 results 取值的动作）；
    /// 固定结果来自别的批次，不复用它的历史页下标，消息页为 None。
    fn shown_page_index(&self) -> Option<usize> {
        match self.desk.result_view() {
            ResultView::Current => {
                let shown = self.desk.shown_result()?;
                self.desk.results().iter().position(|view| std::ptr::eq(view, shown))
            }
            ResultView::Pinned(_) | ResultView::Messages => None,
        }
    }

    /// 当前正在看固定结果时它的稳定 id；诊断动作据此使用固定快照自身。
    fn shown_pinned_id(&self) -> Option<u64> {
        match self.desk.result_view() {
            ResultView::Pinned(id) => Some(id),
            _ => None,
        }
    }

    /// 当前显示结果所属的逻辑语句序号（多结果集页共享同一逻辑语句号，用于身份展示）。
    fn shown_statement_index(&self) -> Option<usize> {
        match self.desk.result_view() {
            ResultView::Current => {
                let page = self.shown_page_index()?;
                crate::query::desk::logical_statement_index(self.desk.results(), page)
            }
            ResultView::Pinned(id) => self.desk.pinned().iter().find(|pin| pin.id == id).map(|pin| pin.statement),
            ResultView::Messages => None,
        }
    }

    /// 当前结果所属的引擎（固定结果按它的来源目标，不跟当前标签目标走）。
    fn diagnostic_engine(&self) -> String {
        let target = match self.desk.shown_pinned_target() {
            Some(pinned) => pinned,
            None => self.desk.results_target().or_else(|| self.desk.target()),
        };
        target.map(|target| target.engine).unwrap_or_default()
    }

    /// 活动编辑器当前文本；编辑器还没建时退回标签草稿。
    fn active_draft_text(&self, cx: &App) -> String {
        match self.desk.active_id() {
            Some(id) => self
                .editors
                .get(id)
                .map(|editor| editor.read(cx).value(cx))
                .or_else(|| self.desk.tab_draft(id))
                .unwrap_or_default(),
            None => String::new(),
        }
    }

    /// 错误定位是否仍指向当前草稿（执行后改过草稿就不再定位）。
    fn diagnostic_draft_matches(&self, cx: &App) -> bool {
        self.desk.error_draft_matches(self.active_draft_text(cx).as_str())
    }

    /// 固定结果的动作还必须验证它自己的语句范围仍对应同一段草稿文本，不能把旧批偏移套到新草稿。
    fn diagnostic_target_matches(&self, cx: &App) -> bool {
        let text = self.active_draft_text(cx);
        if !self.desk.error_draft_matches(text.as_str()) {
            return false;
        }
        let Some(id) = self.shown_pinned_id() else {
            return true;
        };
        self.desk.pinned().iter().find(|pin| pin.id == id).is_some_and(|pin| pin.range_matches_draft(&text))
    }

    /// 结果来自执行快照，但当前草稿已经与执行时不同：明确提示，不把旧结果当新草稿的结果。
    fn results_draft_changed(&self, cx: &App) -> bool {
        let Some(id) = self.desk.active_id() else {
            return false;
        };
        let Some(executed) = self.desk.executed_sql(id) else {
            return false;
        };
        !self.desk.results().is_empty() && self.active_draft_text(cx) != executed
    }

    /// 当前显示结果的目标：固定结果用自己的快照，其余用批次来源。
    fn shown_result_target(&self) -> Option<Target> {
        match self.desk.shown_pinned_target() {
            Some(pinned) => pinned,
            None => self.desk.results_target(),
        }
    }

    /// 结果动作不可用的原因：固定（结果按钮与上下文栏共用）。
    fn pin_blocked(&self) -> Option<diagnostic::ActionBlocked> {
        use diagnostic::ActionBlocked;
        let has_results = !self.desk.results().is_empty();
        if !has_results {
            return Some(if self.running() { ActionBlocked::Running } else { ActionBlocked::NoResult });
        }
        if self.running() {
            return Some(ActionBlocked::Running);
        }
        if self.desk.result_view() != ResultView::Current {
            return Some(ActionBlocked::NotCurrent);
        }
        if !self.desk.can_pin() {
            return Some(ActionBlocked::AlreadyPinned);
        }
        None
    }

    /// 加载更多不可用的原因：当前页是截断结果却不能再读取时说明具体原因。
    fn load_more_blocked(&self) -> Option<diagnostic::ActionBlocked> {
        use diagnostic::ActionBlocked;
        if self.desk.result_view() != ResultView::Current {
            return None;
        }
        let results = self.desk.results();
        if results.is_empty() {
            return None;
        }
        let truncated_any = results.iter().any(|result| result.truncated);
        if !truncated_any {
            return None;
        }
        if self.running() {
            return Some(ActionBlocked::Running);
        }
        if results.len() != 1 {
            return Some(ActionBlocked::MultipleStatements);
        }
        let result = &results[0];
        if result.truncated && !is_pageable(result) {
            return Some(ActionBlocked::NotPageable);
        }
        if result.truncated && is_pageable(result) && !self.load_more_allowed() {
            return Some(ActionBlocked::TargetChanged);
        }
        None
    }

    /// 全屏按钮不可用的原因。
    fn maximize_blocked(&self) -> Option<diagnostic::ActionBlocked> {
        (!self.has_result_content()).then_some(diagnostic::ActionBlocked::NoResult)
    }

    /// 失败诊断里定位动作不可用的原因：草稿变了、固定结果旧批范围对不上，或引擎没有给出位置。
    fn locate_blocked(&self, view: &desk::StatementView, cx: &App) -> Option<diagnostic::ActionBlocked> {
        use diagnostic::ActionBlocked;
        let text = self.active_draft_text(cx);
        if !self.desk.error_draft_matches(text.as_str()) {
            return Some(ActionBlocked::DraftChanged);
        }
        if let ResultView::Pinned(id) = self.desk.result_view() {
            if !self.desk.pinned().iter().find(|pin| pin.id == id).is_some_and(|pin| pin.range_matches_draft(&text)) {
                return Some(ActionBlocked::DraftChanged);
            }
        }
        if error_marks(&text, std::slice::from_ref(view)).is_empty() {
            return Some(ActionBlocked::NoPosition);
        }
        None
    }

    fn set_local_diagnostic(&mut self, info: ErrorInfo, reason: String, sql: Option<String>, statement: Option<usize>, target: Option<Target>) {
        let Some(id) = self.desk.active_id().map(str::to_owned) else {
            return;
        };
        self.local_diagnostics.insert(
            id,
            diagnostic::LocalDiagnostic { info, reason, sql, statement, target },
        );
    }

    fn clear_local_diagnostic(&mut self) {
        if let Some(id) = self.desk.active_id() {
            self.local_diagnostics.remove(id);
        }
    }

    fn analyze_refusal_diagnostic(&mut self, state: crate::application::guard::State, reason: &str) {
        let target = self.desk.target();
        let sql = self.desk.draft();
        let effect = target
            .as_ref()
            .map(|target| diagnostic::statement_effect(&target.engine, &sql))
            .unwrap_or(StatementEffect::MayWrite);
        let category = match state {
            crate::application::guard::State::ReadOnly | crate::application::guard::State::Undetermined => ErrorCategory::ReadOnly,
            crate::application::guard::State::Writable => ErrorCategory::Unrecognized,
        };
        let info = ErrorInfo {
            source: FailureSource::ReadOnly,
            category,
            raw_message: String::new(),
            code: None,
            detail: None,
            hint: None,
            position: None,
            write_outcome: WriteOutcome::NotSent,
            effect,
            statement: None,
            result_set: None,
            sent_sql: None,
            inferred: false,
        };
        self.set_local_diagnostic(info, reason.to_owned(), (!sql.trim().is_empty()).then_some(sql), None, target);
    }

    /// 错误详情命令/动作：把输出区切到失败语句（或消息页）并把焦点送进诊断。
    pub(crate) fn show_error_details(&mut self, cx: &mut Context<Self>) {
        let failure = self.desk.results().iter().position(|view| diagnostic::derive_info(view, None, &self.diagnostic_engine()).is_some());
        if let Some(index) = failure {
            if self.desk.result_view() != ResultView::Current || self.desk.statement() != index {
                self.desk.set_statement(index);
                self.desk.set_result_view(ResultView::Current);
                self.rebind_grid(cx);
            }
            self.focus_diagnostic = true;
            self.focus_editor = false;
            cx.notify();
            return;
        }
        if self.desk.log().iter().any(|entry| entry.failed() || entry.is_unknown()) {
            self.desk.set_result_view(ResultView::Messages);
            self.focus_diagnostic = true;
            self.focus_editor = false;
            cx.notify();
            return;
        }
        self.desk.set_active_note(&i18n::text(self.locale, "query.diagnostic.none"));
        cx.notify();
    }

    /// 诊断卡/消息条目的动作（当前批物理页或消息条目的 page）。所有动作都由用户显式触发，不自动重放。
    pub(crate) fn perform_diagnostic_action(
        &mut self,
        action: crate::error_info::RecoveryAction,
        statement: Option<usize>,
        copy: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.perform_diagnostic_action_on(action, statement.map(DiagnosticActionTarget::Page), copy, cx);
    }

    /// 固定结果诊断卡的动作：始终按固定 id 取快照自身，不把历史页下标套到当前批 results。
    pub(crate) fn perform_pinned_diagnostic_action(
        &mut self,
        pin_id: u64,
        action: crate::error_info::RecoveryAction,
        copy: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.perform_diagnostic_action_on(action, Some(DiagnosticActionTarget::Pinned(pin_id)), copy, cx);
    }

    /// 解析动作目标；固定结果额外带回固定时草稿侧原文作为范围校验依据。
    fn diagnostic_action_view(&self, target: DiagnosticActionTarget) -> Option<(desk::StatementView, Option<String>)> {
        match target {
            DiagnosticActionTarget::Page(page) => self.desk.results().get(page).cloned().map(|view| (view, None)),
            DiagnosticActionTarget::Pinned(id) => self
                .desk
                .pinned()
                .iter()
                .find(|pin| pin.id == id)
                .map(|pin| (pin.view.clone(), Some(pin.draft_sql.clone().unwrap_or_default()))),
        }
    }

    fn perform_diagnostic_action_on(
        &mut self,
        action: crate::error_info::RecoveryAction,
        target: Option<DiagnosticActionTarget>,
        copy: Option<String>,
        cx: &mut Context<Self>,
    ) {
        use crate::error_info::RecoveryAction;
        match action {
            RecoveryAction::Locate => {
                let Some((view, pinned_draft)) = target.and_then(|target| self.diagnostic_action_view(target)) else {
                    self.desk.set_active_note(&i18n::text(self.locale, "query.log.noPosition"));
                    cx.notify();
                    return;
                };
                if !self.jump_to_error_view(&view, pinned_draft.as_deref(), cx) {
                    self.desk.set_active_note(&i18n::text(self.locale, "query.log.noPosition"));
                }
            }
            RecoveryAction::CopyRaw => {
                if let Some(text) = copy {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
                    self.desk.set_active_note(&i18n::text(self.locale, "query.errors.copied"));
                }
            }
            RecoveryAction::ShowExecutedSql => {
                // 固定结果卡已经直接展示自己的实际 SQL，不再跳到当前批可能不存在的页下标。
                if let Some(DiagnosticActionTarget::Page(index)) = target {
                    self.desk.set_statement(index);
                    self.desk.set_result_view(ResultView::Current);
                    self.outcome_sql_open = Some(self.outcome_key());
                    self.rebind_grid(cx);
                }
            }
            RecoveryAction::Retry => {
                // 仅当 ErrorInfo 证明无副作用或明确未发送时才会出现；这里仍要求草稿匹配。
                let Some((view, pinned_draft)) = target.and_then(|target| self.diagnostic_action_view(target)) else {
                    return;
                };
                let Some((editor, range, _sql)) = self.retry_target_for_view(&view, pinned_draft.as_deref(), cx) else {
                    self.desk.set_active_note(&i18n::text(self.locale, "query.log.noPosition"));
                    cx.notify();
                    return;
                };
                // 先把选区落到这条失败语句的完整范围并同步草稿，再以无 override 的当前语句执行发起：
                // 旧选区不能把重试变成别的语句，含 :name/? 的语句也会先进入原有变量确认，绝不发送未替换占位符。
                editor.update(cx, |editor, cx| editor.select_range(range, cx));
                self.capture(cx);
                self.focus_editor = true;
                self.start(RunScope::Current, None, cx);
            }
            RecoveryAction::Reconnect => {
                if let Some(target) = self.shown_result_target().or_else(|| self.desk.target()) {
                    // 只触发重新连接，不重放失败语句。
                    self.delegate_shell_command(&format!("nav-connect-retry:{}", target.connection_id), cx);
                }
            }
            RecoveryAction::EditTarget => self.open_target_picker(cx),
            RecoveryAction::EditConnection => {
                if let Some(target) = self.desk.target() {
                    self.delegate_shell_command(&format!("nav-connect-edit:{}", target.connection_id), cx);
                }
            }
            RecoveryAction::ShowTransaction => {
                self.desk.set_active_note(&i18n::text(self.locale, "query.diagnostic.transactionHint"));
            }
        }
        cx.notify();
    }

    fn jump_to_failure(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(view) = self.failure_view() else {
            return false;
        };
        let pinned = self.desk.result_view() != ResultView::Current;
        let statement = (!pinned)
            .then(|| self.desk.results().iter().position(|item| std::ptr::eq(item, view)))
            .flatten();
        // 先从借用的结果计算定位，只保留编辑器和范围；切换语句不需要复制结果行。
        let jump = (|| {
            let id = self.desk.active_id()?;
            let editor = self.editors.get(id)?.clone();
            let text = editor.read(cx).value(cx);
            if !self.desk.error_draft_matches(text.as_str()) {
                return None;
            }
            if pinned {
                let pin = self.shown_pinned_id().and_then(|id| self.desk.pinned().iter().find(|pin| pin.id == id))?;
                if !pin.range_matches_draft(&text) {
                    return None;
                }
            }
            let range = error_ranges(&text, std::slice::from_ref(view)).into_iter().next()?;
            Some((editor, range))
        })();
        if let Some(index) = statement {
            self.desk.set_statement(index);
        }
        let Some((editor, range)) = jump else {
            return false;
        };
        editor.update(cx, |editor, cx| {
            editor.select_range(range.clone(), cx);
            if let Some(error_ix) = editor.exec_errors().iter().position(|e| e.range == range) {
                editor.open_error_detail(error_ix, cx);
            } else if !editor.exec_errors().is_empty() {
                editor.open_error_detail(0, cx);
            }
        });
        self.focus_editor = true;
        true
    }

    /// 把活动标签最近一次执行的失败位置画到编辑器上：驱动给了位置就标那一处/那一行，
    /// 没给就整条语句标错。草稿在执行后改过（与执行时的文本不同）时不画。
    fn sync_error_marks(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.desk.active_id().map(str::to_owned) else {
            return;
        };
        if self.running() && self.desk.batch_state() != BatchState::AwaitingDecision {
            return;
        }
        let generation = self.desk.view_gen();
        if self.marks_seen.get(&id) == Some(&generation) {
            return;
        }
        let Some(editor) = self.editors.get(&id).cloned() else {
            return;
        };
        self.marks_seen.insert(id.clone(), generation);
        let text = editor.read(cx).value(cx);
        if !self.desk.error_draft_matches(text.as_str()) {
            return;
        }
        let engine = self.diagnostic_engine();
        let errors = exec_errors(&text, self.desk.results(), &engine, self.locale);
        if !errors.is_empty() {
            editor.update(cx, |editor, cx| editor.mark_exec_errors(errors, cx));
        }
    }

    fn start(&mut self, scope: RunScope, override_sql: Option<String>, cx: &mut Context<Self>) {
        self.begin(scope, override_sql, false, cx);
    }

    /// 发起一次执行。`analyze` 表示这次是「实际执行分析」（R6）：只读或无法判定的连接上在视图里本地拒绝，
    /// 不弹风险确认、不发起执行，一条语句都不发。
    fn begin(&mut self, scope: RunScope, override_sql: Option<String>, analyze: bool, cx: &mut Context<Self>) {
        self.clear_local_diagnostic();
        if analyze {
            // 预判一（非阻塞，不读配置库）：连接只读快照显示只读时直接在这里拒绝，不弹风险确认——
            // 那会让用户确认一个根本不会执行的操作。
            if let Some(reason) = self.analyze_snapshot_refusal() {
                self.analyze_refusal_diagnostic(crate::application::guard::State::ReadOnly, &reason);
                self.desk.set_active_note(&reason);
                cx.notify();
                return;
            }
            // 预判二（权威）：快照没有显示只读时按配置库同步判定一次（界面线程最多等 2 秒），
            // 只读或无法判定就本地拒绝。判定留在视图里、不进执行任务：把守卫判定挪进执行任务
            // 会让查询视图这批用例偶发崩溃（Owner 的定位）。
            if let Some(connection_id) = self.desk.target().map(|target| target.connection_id) {
                let state = crate::application::guard::state_sync(&self.services.connections, &connection_id);
                if let Some(reason) = crate::application::guard::analyze_refusal(state, self.locale) {
                    self.analyze_refusal_diagnostic(state, &reason);
                    self.desk.set_active_note(&reason);
                    cx.notify();
                    return;
                }
            }
        }
        // 收起时再运行：结果区自动展开，新结果、变量输入和拒绝说明都看得到。
        if let Some(id) = self.desk.active_id().map(str::to_owned) {
            self.expand_collapsed(&id);
        }
        if self.refuse_missing_target(cx) {
            return;
        }
        self.format_failure = None;
        // 本地守卫在界面线程上同步取好状态（只读/无法判定时拒绝），并在新批次清空结果前判定：
        // 被本地拒绝的派发不开始新批次，也不清掉上一批结果与消息。
        let guard_state = self.desk.target().map(|target| crate::application::guard::state_sync(&self.services.connections, &target.connection_id));
        let guarded = guard_state;
        let refusal_slot: Rc<std::cell::RefCell<Option<(crate::application::guard::ReadOnly, String, Target)>>> =
            Rc::new(std::cell::RefCell::new(None));
        let refusal_capture = Rc::clone(&refusal_slot);
        let locale = self.locale;
        let guard = move |sql: &str, target: &Target| {
            let state = guarded.unwrap_or(crate::application::guard::State::Undetermined);
            match crate::application::guard::run_refusal(state, &target.engine, sql) {
                Some(refusal) => {
                    *refusal_capture.borrow_mut() = Some((refusal.clone(), sql.to_owned(), target.clone()));
                    Some(refusal.message_in(locale))
                }
                None => None,
            }
        };
        match self.desk.begin_run_checked(&self.services.tasks, scope, override_sql, guard) {
            BeginRun::Ready(mut prepared) => {
                self.clear_local_diagnostic();
                prepared.guarded = guard_state;
                // 新批次开始：旧“当前批次”结果上下文作废，固定结果快照保留。
                self.forget_current_context(&prepared.tab_id, cx);
                // 只有真正开始新批次后才清掉上一批的编辑器错误标记；本地拒绝保留旧结果与标记。
                if let Some(editor) = self.editors.get(&prepared.tab_id).cloned() {
                    editor.update(cx, |editor, cx| editor.clear_errors(cx));
                }
                self.spawn_run(prepared, cx);
            }
            // 面板内容由 Desk 持有；这里只提示为什么还没执行。
            BeginRun::Risks(prompt) => {
                // 确认之后沿原路径重新发起：这次执行仍然是（或不是）实际执行分析。
                self.pending_analyze = analyze;
                self.desk.set_active_note(&risk_panel::note(self.locale, &prompt));
                cx.notify();
            }
            BeginRun::Variables(fields) => {
                self.pending_analyze = analyze;
                self.variable_values.clear();
                for field in fields {
                    self.variable_values.insert(field.key, String::new());
                }
                self.desk.set_active_note(&i18n::text(self.locale, "query.variables.title"));
                cx.notify();
            }
            BeginRun::Rejected(reason) => {
                // 没有产生新的确认面板：pending_analyze 仍与面板上等着确认的那一批对应，不动它。
                if let Some((refusal, sql, target)) = refusal_slot.borrow_mut().take() {
                    let (statement, blocked_sql) = match &refusal.reason {
                        crate::application::guard::Reason::Statement(index) => {
                            let blocked = crate::query::split::split_sql(&target.engine, &sql)
                                .pieces
                                .get(index.saturating_sub(1))
                                .map(|piece| piece.text.clone())
                                .filter(|text| !text.trim().is_empty())
                                .unwrap_or_else(|| sql.clone());
                            (Some(index.saturating_sub(1)), blocked)
                        }
                        _ => (None, sql),
                    };
                    let effect = diagnostic::statement_effect(&target.engine, &blocked_sql);
                    let info = ErrorInfo {
                        source: FailureSource::ReadOnly,
                        category: ErrorCategory::ReadOnly,
                        raw_message: String::new(),
                        code: None,
                        detail: None,
                        hint: None,
                        position: None,
                        write_outcome: WriteOutcome::NotSent,
                        effect,
                        statement,
                        result_set: None,
                        sent_sql: None,
                        inferred: false,
                    };
                    self.set_local_diagnostic(info, reason.clone(), (!blocked_sql.trim().is_empty()).then_some(blocked_sql), statement, Some(target));
                } else {
                    let target = self.desk.target();
                    let sql = self.desk.draft();
                    let effect = target
                        .as_ref()
                        .map(|target| diagnostic::statement_effect(&target.engine, &sql))
                        .unwrap_or(StatementEffect::MayWrite);
                    let info = ErrorInfo {
                        source: FailureSource::LocalValidation,
                        category: ErrorCategory::Unrecognized,
                        raw_message: String::new(),
                        code: None,
                        detail: None,
                        hint: None,
                        position: None,
                        write_outcome: WriteOutcome::NotSent,
                        effect,
                        statement: None,
                        result_set: None,
                        sent_sql: None,
                        inferred: false,
                    };
                    self.set_local_diagnostic(info, reason.clone(), (!sql.trim().is_empty()).then_some(sql), None, target);
                }
                self.desk.set_active_note(&reason);
                cx.notify();
            }
        }
    }

    /// 「实际执行分析」的非阻塞预判：连接只读快照显示只读时，直接在视图里本地拒绝，
    /// 给出与执行层相同的原因。
    ///
    /// 只看应用服务维护的连接只读快照（读连接列表、保存、删除、导入时更新），不读配置库，
    /// 界面线程不会等。快照里没有这条连接、或显示可写时不预判（快照可能过期）：由调用方
    /// 接着按配置库同步判定一次。
    fn analyze_snapshot_refusal(&self) -> Option<String> {
        let connection_id = self.desk.target().map(|target| target.connection_id)?;
        if self.services.query.cached_read_only(&connection_id) != Some(true) {
            return None;
        }
        crate::application::guard::analyze_refusal(crate::application::guard::State::ReadOnly, self.locale)
    }

    fn spawn_run(&mut self, prepared: PreparedRun, cx: &mut Context<Self>) {
        self.expand_collapsed(&prepared.tab_id);
        let ticket = Ticket { tab_id: prepared.tab_id.clone(), token: prepared.token, version: prepared.version };
        self.run_clock.insert(prepared.tab_id.clone(), std::time::Instant::now());
        let services = Arc::clone(&self.services);
        let timeout_ms = self.timeout_ms;
        #[cfg(test)]
        {
            self.last_timeout = timeout_ms;
        }
        self.polls.store(0, Ordering::Relaxed);
        let polls = Arc::clone(&self.polls);
        // 一条执行只开一条有序快照通道：中间批次和终态按产生顺序送达界面。
        // 只等终态时，分批读取停在“加载更多”的等待上，界面永远停在“正在执行”且没有行。
        let (snapshots, mut received) = tokio::sync::mpsc::channel::<Result<RunDto, String>>(1);
        let (answers, decisions) = tokio::sync::mpsc::unbounded_channel();
        self.batch_controls.insert(ticket.tab_id.clone(), BatchControl { ticket: ticket.clone(), answers, answered: None });
        let request = crate::query::commands::StartRequest {
            connection_id: prepared.connection_id.clone(),
            connection_name: prepared.connection_name.clone(),
            database: prepared.database.clone(),
            engine: prepared.engine.clone(),
            sql: prepared.sql.clone(),
            limit: prepared.limit,
            timeout_ms,
        };
        // R1：发起执行前先过只读守卫。守卫在界面线程上同步回读一次配置库（在发起执行任务之前完成，
        // 执行链路里不再等数据库）；配置库打不开、连接 id 不存在或读取超时都按无法判定处理，
        // 含写入的整批不会发出去。拒绝原因经既有的运行结果/错误通道回到界面。
        // 判定刻意留在界面线程：把它挪进执行任务会让查询视图这批用例偶发崩溃（Owner 的定位）。
        let guarded = crate::query::commands::Guarded::State(
            prepared.guarded.unwrap_or_else(|| crate::application::guard::state_sync(&services.connections, &request.connection_id)),
        );
        runtime().spawn(async move {
            let started = match crate::query::commands::start_workbench_run(
                &services.connections,
                &services.query,
                request,
                Some(decisions),
                guarded,
            )
            .await
            {
                Ok(started) => started,
                Err(error) => {
                    let _ = snapshots.send(Err(error)).await;
                    return;
                }
            };
            forward_run_snapshots(&services.query, started, snapshots, &polls).await;
        });
        let view = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            loop {
                let item = received.recv().await.unwrap_or_else(|| Err("查询任务意外结束，未收到执行结果。".to_owned()));
                let mut keep = false;
                cx.update(|cx| {
                    if let Some(view) = view.upgrade() {
                        view.update(cx, |pane, cx| {
                            keep = pane.apply_run_snapshot(&ticket, item, cx);
                        });
                    }
                });
                if !keep {
                    break;
                }
            }
        })
        .detach();
        self.ensure_run_ticker(cx);
        // 运行态由结果标题的 spinner 表达；note 留给错误或提示，避免“正在执行”重复两遍。
        self.desk.set_active_note("");
        cx.notify();
    }

    /// R1：连接配置变了之后同步查询结果网格的只读状态（外壳每帧调用一次）。
    pub fn sync_grid_read_only(&mut self, cx: &mut Context<Self>) {
        self.grid.update(cx, |grid, cx| grid.sync_connection_read_only(cx));
    }

    /// 执行中每 200ms 重绘一次结果头，让耗时实时走动；所有执行结束后自己停下。
    /// 测试里不开计时循环：执行器不会自己推进时钟。
    fn ensure_run_ticker(&mut self, cx: &mut Context<Self>) {
        if cfg!(test) {
            return;
        }
        // 每次执行换一个新的循环：旧循环随句柄丢弃而取消，不会出现两个同时重绘。
        self.run_ticker = Some(cx.spawn(async move |view, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(200)).await;
                let keep = view
                    .update(cx, |pane, cx| {
                        let running = !pane.desk.running_ids().is_empty();
                        if running && pane.running() && pane.desk.batch_state() != BatchState::AwaitingDecision {
                            cx.notify();
                        }
                        running
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
    }

    /// 活动标签这次执行已经走了多久；没有在执行时为 None。
    fn running_for(&self) -> Option<std::time::Duration> {
        let id = self.desk.active_id()?;
        if !self.desk.running_ids().iter().any(|running| running == id) {
            return None;
        }
        self.run_clock.get(id).map(std::time::Instant::elapsed)
    }

    /// “正在执行 3.4 s”；还没有开始时刻（测试直接种入的运行态）时只写“正在执行”。
    fn running_text(&self) -> String {
        match self.desk.batch_state() {
            BatchState::AwaitingDecision => return i18n::text(self.locale, "query.batch.paused"),
            BatchState::CancelRequested => {
                return format!("{}…", i18n::text(self.locale, "query.run.cancel"));
            }
            _ => {}
        }
        let results = self.desk.results();
        let logical: Vec<&desk::StatementView> = results
            .iter()
            .filter(|view| view.result_set.is_none_or(|(at, _)| at == 0))
            .collect();
        if logical.len() > 1 {
            if let Some(index) = logical.iter().position(|view| view.state() == StatementState::Running) {
                return i18n::fill(&i18n::text(self.locale, "query.batch.running"), &[
                    ("index", &(index + 1).to_string()), ("total", &logical.len().to_string()),
                    ("elapsed", &self.running_for().map(running_label).unwrap_or_default()),
                ]);
            }
        }
        match self.running_for() {
            Some(elapsed) => i18n::fill(&i18n::text(self.locale, "query.status.runningFor"), &[("elapsed", &running_label(elapsed))]),
            None => i18n::text(self.locale, "query.status.running"),
        }
    }

    /// 活动编辑器里有没有选中文本：有选区时“运行”只执行选中部分。
    fn has_selection(&self, cx: &App) -> bool {
        self.desk.active_id().and_then(|id| self.editors.get(id)).is_some_and(|editor| editor.read(cx).caret().chars > 0)
    }

    /// 一条执行快照到达界面：中间批次也要立刻落到结果和网格上，
    /// 否则分批读取的行要等到终态才显示。返回 false 表示这次执行已经结束。
    fn apply_run_snapshot(&mut self, ticket: &Ticket, result: Result<RunDto, String>, cx: &mut Context<Self>) -> bool {
        // 批次携带的同连接共享快照与本次效果：消息/状态标识据此显示事务效果（R3、R5、R9）。
        let transaction = match &result {
            Ok(run) => run.transaction.clone(),
            Err(_) => None,
        };
        // 每条语句自己的效果：手写 COMMIT/ROLLBACK/SAVEPOINT 与隐式提交按语句显示。
        let effects = match &result {
            Ok(run) => Some(run.statements.iter().map(|statement| statement.transaction).collect::<Vec<_>>()),
            Err(_) => None,
        };
        let pending = match &result {
            Ok(run) => {
                // 过期运行的快照不能给新批次记运行 id 或触发取消。
                if self.desk.ticket_current(&ticket.tab_id, ticket.token) && !self.desk.run_noted(&ticket.tab_id, &run.id) {
                    // 运行 id 第一次出现：取消要能定位到它，之后才算“已记录”。
                    self.note_started(&ticket.tab_id, &run.id, cx);
                }
                run.batch_state().is_pending()
            }
            Err(_) => false,
        };
        let cancel_text = i18n::text(self.locale, "query.run.cancel");
        let accepted = self.desk.finish_polled(&self.services.tasks, ticket, result, &cancel_text);
        if accepted && !pending && self.batch_controls.get(&ticket.tab_id).is_some_and(|control| control.ticket == *ticket) {
            self.batch_controls.remove(&ticket.tab_id);
        }
        // 过期/重复快照不得改写新批次的事务效果缓存。
        if accepted {
            match transaction {
                Some(report) => {
                    self.run_transactions.insert(ticket.tab_id.clone(), report);
                }
                None => {
                    self.run_transactions.remove(&ticket.tab_id);
                }
            }
            // 每条语句自己的效果与结果一起落地：中间快照只覆盖已经返回的那几条。
            match effects {
                Some(effects) => {
                    self.run_effects.insert(ticket.tab_id.clone(), effects);
                    // 这个标签刚重新执行过：旧事务留下的“可能过期”不再成立。
                    self.stale_results.remove(&ticket.tab_id);
                }
                None => {
                    self.run_effects.remove(&ticket.tab_id);
                }
            }
        }
        self.rebind_grid(cx);
        cx.notify();
        accepted && pending
    }

    /// 事务提交/回滚之后：这条连接上的查询结果可能已过期。只做标记，不自动重放用户 SQL；
    /// 使用者重新执行该标签即清除（R4、R5）。
    pub fn transaction_settled(&mut self, connection_id: &str, cx: &mut Context<Self>) {
        let mut changed = false;
        for (tab, connection) in &self.tab_connections {
            if connection == connection_id && self.run_effects.contains_key(tab) && self.stale_results.insert(tab.clone()) {
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
    }

    pub fn results_stale(&self, tab: &str) -> bool {
        self.stale_results.contains(tab)
    }

    /// 结果被读取上限截断时，再执行一次同一条只读语句并放大窗口。
    /// 写语句不会因为翻页被自动重放。
    /// 统计当前结果的完整行数：在结果来自的目标上执行一次 COUNT(*)，不改动已显示的结果。
    fn count_identity(&self) -> Option<CountIdentity> {
        if self.desk.results().len() != 1 { return None; }
        Some(CountIdentity {
            tab: self.desk.active_id()?.to_owned(), run: self.desk.view_gen(),
            target: self.desk.results_target().or_else(|| self.desk.target())?,
        })
    }

    fn count_total(&mut self, cx: &mut Context<Self>) {
        let source = match self.desk.results() {
            [sheet] if is_pageable(sheet) => sheet.sql.clone(),
            _ => return,
        };
        if !self.load_more_allowed() {
            return;
        }
        let Some(identity) = self.count_identity() else { return };
        if matches!(&self.row_count, Some((key, RowCount::Running)) if *key == identity) {
            return;
        }
        let Some(target) = self.desk.results_target().or_else(|| self.desk.target()) else {
            return;
        };
        self.row_count = Some((identity.clone(), RowCount::Running));
        cx.notify();
        let services = Arc::clone(&self.services);
        let timeout_ms = self.timeout_ms;
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<i64, String>>();
        let request = crate::query::commands::StartRequest {
            connection_id: target.connection_id.clone(),
            connection_name: target.connection_name.clone(),
            database: target.database.clone(),
            engine: target.engine.clone(),
            sql: count_sql(&source),
            limit: 1,
            timeout_ms,
        };
        runtime().spawn(async move {
            let outcome = async {
                let mut snap = crate::query::commands::start_run(&services.connections, &services.query, request).await?;
                let run_id = snap.id.clone();
                while snap.batch_state().is_pending() {
                    snap = crate::query::commands::poll_run(&services.query, &run_id, true).await?;
                }
                let _ = crate::query::commands::release_run(&services.query, &run_id);
                let statement = snap.statements.into_iter().next().ok_or_else(|| "no result".to_owned())?;
                if statement.state() != StatementState::Ok {
                    return Err(if statement.message.is_empty() { statement.status } else { statement.message });
                }
                statement
                    .rows
                    .first()
                    .and_then(|row| row.first())
                    .and_then(|cell| cell.as_deref())
                    .and_then(|text| text.trim().parse::<i64>().ok())
                    .ok_or_else(|| "COUNT(*) returned no number".to_owned())
            }
            .await;
            let _ = tx.send(outcome);
        });
        let view = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(outcome) = rx.await else { return };
            cx.update(|cx| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |this, cx| {
                        if this.count_identity().as_ref() == Some(&identity) && this.row_count.as_ref().is_some_and(|(key, _)| *key == identity) {
                            this.row_count = Some((identity, match outcome {
                                Ok(total) => RowCount::Done(total),
                                Err(message) => RowCount::Failed(message),
                            }));
                            cx.notify();
                        }
                    });
                }
            });
        })
        .detach();
    }

    fn load_more(&mut self, cx: &mut Context<Self>) {
        if !self.context_active {
            self.desk.set_active_note(NOT_ACTIVE_QUERY);
            cx.notify();
            return;
        }
        if !self.load_more_allowed() {
            return;
        }
        let Some((sql, limit)) = load_more_plan(self.desk.results(), self.page_size) else {
            return;
        };
        let guard_state = self.desk.target().map(|target| crate::application::guard::state_sync(&self.services.connections, &target.connection_id));
        let guarded = guard_state;
        let guard = move |sql: &str, target: &Target| {
            let state = guarded.unwrap_or(crate::application::guard::State::Undetermined);
            crate::application::guard::run_refusal(state, &target.engine, sql).map(|refusal| refusal.message())
        };
        match self.desk.begin_run_limited_checked(&self.services.tasks, RunScope::Current, Some(sql), limit, guard) {
            BeginRun::Ready(mut prepared) => {
                prepared.guarded = guard_state;
                self.forget_current_context(&prepared.tab_id, cx);
                self.spawn_run(prepared, cx);
            }
            BeginRun::Variables(_) | BeginRun::Risks(_) => {}
            BeginRun::Rejected(reason) => {
                self.desk.set_active_note(&reason);
                cx.notify();
            }
        }
    }

    fn note_started(&mut self, tab_id: &str, run_id: &str, cx: &mut Context<Self>) {
        self.desk.note_run(tab_id, run_id);
        if self.desk.cancelled(tab_id) {
            self.spawn_cancel(run_id.to_owned(), cx);
        }
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some((ticket, index)) = self.batch_pause() {
            self.answer_batch(&ticket, index, BatchDecision::Stop, cx);
            return;
        }
        let run_id = self.desk.cancel(&self.services.tasks);
        if let Some(run_id) = run_id {
            self.spawn_cancel(run_id, cx);
        }
        cx.notify();
    }

    fn spawn_cancel(&self, run_id: String, cx: &mut Context<Self>) {
        let services = Arc::clone(&self.services);
        runtime().spawn(async move {
            let _ = crate::query::commands::request_cancel(&services.connections, &services.query, &run_id).await;
        });
        cx.notify();
    }

    fn format(&mut self, cx: &mut Context<Self>) {
        let draft = self.desk.draft();
        let formatted = self.desk.format_active();
        self.format_failure = None;
        if formatted.ok {
            self.pending_text = Some(formatted.sql);
            self.desk.set_active_note("");
        } else if let Some(key) = formatted.reason_key {
            // 编辑器内容不变；说明里带上行列，旁边给一个“定位”按钮。
            let mut note = i18n::text(self.locale, key);
            if let (Some(at), Some(id)) = (formatted.position, self.desk.active_id().map(str::to_owned)) {
                let (line, col) = crate::query::assist::line_col(&draft, at);
                note.push_str(&i18n::fill(&i18n::text(self.locale, "query.format.at"), &[("line", &line.to_string()), ("col", &col.to_string())]));
                self.format_failure = Some((id, at, draft));
            }
            self.desk.set_active_note(&note);
        }
        cx.notify();
    }

    /// 把光标放到格式化失败的位置。草稿在失败之后改过时不跳，免得落到别的字符上。
    fn jump_to_format_failure(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((id, at, draft)) = self.format_failure.clone() else {
            return false;
        };
        if self.desk.active_id() != Some(id.as_str()) {
            return false;
        }
        let Some(editor) = self.editors.get(&id).cloned() else {
            return false;
        };
        if editor.read(cx).value(cx) != draft {
            return false;
        }
        let end = draft[at..].chars().next().map_or(at, |ch| at + ch.len_utf8());
        editor.update(cx, |editor, cx| editor.select_range(at..end, cx));
        self.focus_editor = true;
        true
    }

    /// 格式化失败之后编辑器里的文本改过：记下的位置不再对应原字符，收起“定位”按钮。
    fn drop_stale_format_failure(&mut self, cx: &App) {
        let stale = self.format_failure.as_ref().is_some_and(|(id, _, draft)| self.editors.get(id).is_some_and(|editor| editor.read(cx).value(cx) != *draft));
        if stale {
            self.format_failure = None;
        }
    }

    /// 最近一次格式化失败的位置（测试读取）。
    pub fn format_failure_at(&self) -> Option<usize> {
        self.format_failure.as_ref().map(|(_, at, _)| *at)
    }

    fn expand(&mut self, cx: &mut Context<Self>) {
        let expanded = self.desk.expand_active();
        if expanded.ok {
            self.pending_text = Some(expanded.sql);
        } else if let Some(key) = expanded.reason_key {
            self.desk.set_active_note(&i18n::text(self.locale, key));
        }
        cx.notify();
    }

    /// 当前生效的计划视图：会话里选过就用选择，否则多节点画布、单节点列表。
    fn plan_mode_now(&self) -> plan_view::PlanMode {
        plan_view::PlanMode::resolve(self.plan_mode, self.plan_len)
    }

    /// 计划入口：预估只看不执行；实际执行分析由适配器给出实际分析语句。
    /// 实际执行分析会真实执行语句：只读连接（以及判定不出是否只读的连接）上一律在本地拒绝，
    /// 不发送任何语句；这次判定在视图里完成（`begin`：先看连接只读快照，快照没显示只读时
    /// 再按配置库同步判定一次），不弹风险确认。可写连接上有后果的语句在发送前仍走现有风险确认。
    fn explain(&mut self, mode: ExplainMode, cx: &mut Context<Self>) {
        if let Some(connection_id) = self.desk.target().map(|target| target.connection_id) {
            let version = self.services.connections.server_version(&connection_id);
            self.desk.set_server_version(&connection_id, version);
        }
        match self.desk.explain_active(mode) {
            Ok(sql) => {
                // 新的计划从第一个节点开始看；视图选择（画布 / 列表 / 原始）在会话里保留。
                self.plan_selected = 0;
                self.begin(RunScope::Script, Some(sql), mode == ExplainMode::Analyze, cx)
            }
            Err(reason) => {
                self.desk.set_active_note(&reason);
                cx.notify();
            }
        }
    }

    fn complete(&mut self, cx: &mut Context<Self>) {
        self.metadata_context = None;
        self.request_statement_metadata(cx);
        let Some(id) = self.desk.active_id().map(str::to_owned) else {
            return;
        };
        // 整段语句和光标一起交给补全：子句、别名和 ON 两侧都从当前语句得出。
        let (text, cursor) = match self.editors.get(&id) {
            Some(editor) => {
                let editor = editor.read(cx);
                let text = editor.value(cx);
                let cursor = editor.selected_range(cx).end.min(text.len());
                (text, cursor)
            }
            None => (String::new(), 0),
        };
        let locale = self.locale;
        let items = self.desk.completion_for(&text, cursor, locale);
        let pairs: Vec<(String, String)> = items.iter().map(|item| (item.label.clone(), item.insert.clone())).collect();
        if let Some(ticket) = self.desk.issue(&self.services.tasks) {
            let _ = self.desk.accept_completion(&self.services.tasks, &ticket, items);
        }
        if let Some(editor) = self.editors.get(&id) {
            editor.update(cx, |editor, _| {
                editor.set_locale(locale);
                editor.set_extra_suggestions(pairs);
            });
        }
        self.pending_completion = true;
        cx.notify();
    }

    /// 风险确认后沿原执行路径发送：确认的文本原样送出，不再走第二条执行链。
    fn confirm_risks(&mut self, cx: &mut Context<Self>) {
        let Some(sql) = self.desk.confirm_risks() else {
            return;
        };
        let analyze = std::mem::take(&mut self.pending_analyze);
        self.begin(RunScope::Script, Some(sql), analyze, cx);
    }

    fn confirm_variables(&mut self, cx: &mut Context<Self>) {
        let Some(sql) = self.desk.confirm_variables(&self.variable_values) else {
            return;
        };
        let analyze = std::mem::take(&mut self.pending_analyze);
        self.variable_values.clear();
        self.begin(RunScope::Script, Some(sql), analyze, cx);
    }

    pub fn adopt_navigation(&mut self, connections: &[crate::catalog::NavConnection], objects: Vec<TreeObject>, cx: &mut Context<Self>) {
        let mut databases = Vec::new();
        let links = connections.iter().filter(|connection| connection.status == crate::catalog::model::ConnStatus::Connected).map(|connection| {
            let mut names: Vec<String> = connection.databases.iter().map(|database| database.name.clone()).collect();
            // 库号型引擎（Redis 0–15）：没读到的库号也列出来，可以直接切换。
            if crate::adapters::adapter(connection.engine).meta().database_is_index() {
                for db in 0..16u8 {
                    let item = db.to_string();
                    if !names.contains(&item) {
                        names.push(item);
                    }
                }
            }
            // 连接配置里的默认库排在最前：换到这条连接时先落在它上面，而不是列表里随便一个库。
            if let Some(name) = connection.default_database.as_ref().filter(|name| !name.is_empty()) {
                names.retain(|item| item != name);
                names.insert(0, name.clone());
            }
            for name in &names { if !databases.contains(name) { databases.push(name.clone()); } }
            desk::OpenLink { id: connection.id.clone(), name: connection.name.clone(), engine: connection.engine.as_str().to_owned(), databases: names, environment: String::new() }
        }).collect();
        for connection in connections.iter().filter(|connection| connection.status != crate::catalog::model::ConnStatus::Connected) {
            self.desk.forget_objects(Some(&connection.id));
            self.object_reads.retain(|(id, _), read| {
                if id == &connection.id { read.abort(); false } else { true }
            });
        }
        self.desk.set_objects(objects, databases);
        self.desk.set_links(links);
        self.desk.set_tree_error("");
        self.metadata_context = None;
        // 选择器的候选：全部已保存的连接，已打开的带上它的库。
        self.targets_known = true;
        self.target_choices = connections
            .iter()
            .map(|connection| {
                let connected = connection.status == crate::catalog::model::ConnStatus::Connected;
                let databases = if connected { self.desk.links().iter().find(|link| link.id == connection.id).map(|link| link.databases.clone()).unwrap_or_default() } else { Vec::new() };
                target::TargetChoice { id: connection.id.clone(), name: connection.name.clone(), engine: connection.engine.as_str().to_owned(), connected, databases }
            })
            .collect();
        cx.notify();
    }

    /// 外壳每帧送来当前保存的连接：删掉的连接立即从选择器里拿掉，绑着它的标签随即显示“已不存在”。
    /// 目录导航只在读树时刷新，等它回来之前选择器会一直把已删除的连接当成可用的。
    pub fn retain_saved_targets(&mut self, saved: &[&str], cx: &mut Context<Self>) {
        let before = self.target_choices.len();
        self.target_choices.retain(|choice| saved.contains(&choice.id.as_str()));
        if self.target_choices.len() != before {
            self.targets_known = true;
            cx.notify();
        }
    }

    pub fn toggle_target_picker(&mut self, at: gpui_kit::Point<gpui_kit::Pixels>, cx: &mut Context<Self>) {
        if self.target_picker.anchor.is_some() {
            self.close_target_picker(cx);
            return;
        }
        self.target_picker.anchor = Some(at);
        let current = self.desk.target();
        let conn_id = current.as_ref().map(|target| target.connection_id.clone()).filter(|id| !id.is_empty());
        let db_name = current.as_ref().map(|target| target.database.as_str()).unwrap_or("");
        self.target_picker.focus = conn_id.clone();
        self.target_picker.column = target::TargetColumn::Databases;
        self.target_picker.db_index = conn_id
            .as_deref()
            .and_then(|id| self.target_choices.iter().find(|choice| choice.id == id))
            .and_then(|choice| choice.databases.iter().position(|db| db == db_name))
            .unwrap_or(0);
        cx.notify();
    }

    /// 没有点击坐标时打开选择器（状态栏的目标、执行时发现目标已不存在）。已经开着就不动。
    pub fn open_target_picker(&mut self, cx: &mut Context<Self>) {
        if self.target_picker.anchor.is_some() {
            return;
        }
        let at = target::anchor_for(self.target_button.get());
        self.toggle_target_picker(at, cx);
    }

    /// 当前标签绑着的连接已被删除：执行前拦下，说明原因并直接打开选择器，而不是报“连接没有打开”。
    fn refuse_missing_target(&mut self, cx: &mut Context<Self>) -> bool {
        let connection = self.desk.target().map(|target| target.connection_id).unwrap_or_default();
        if !target::target_missing(self.targets_known, &self.target_choices, &connection) {
            return false;
        }
        let reason = i18n::text(self.locale, "ui.query.targetMissing");
        let target = self.desk.target();
        let sql = self.desk.draft();
        let effect = target
            .as_ref()
            .map(|target| diagnostic::statement_effect(&target.engine, &sql))
            .unwrap_or(StatementEffect::MayWrite);
        let info = ErrorInfo {
            source: FailureSource::LocalValidation,
            category: ErrorCategory::Unrecognized,
            raw_message: String::new(),
            code: None,
            detail: None,
            hint: None,
            position: None,
            write_outcome: WriteOutcome::NotSent,
            effect,
            statement: None,
            result_set: None,
            sent_sql: None,
            inferred: false,
        };
        self.set_local_diagnostic(info, reason.clone(), (!sql.trim().is_empty()).then_some(sql), None, target);
        self.desk.set_active_note(&reason);
        self.open_target_picker(cx);
        cx.notify();
        true
    }

    pub fn close_target_picker(&mut self, cx: &mut Context<Self>) {
        self.target_picker.anchor = None;
        self.target_picker.search = None;
        self.target_picker.db_index = 0;
        self.target_picker.column = target::TargetColumn::Databases;
        self.focus_editor = true;
        cx.notify();
    }

    pub fn focus_target_connection(&mut self, id: &str, cx: &mut Context<Self>) {
        self.target_picker.focus = Some(id.to_owned());
        self.target_picker.db_index = 0;
        cx.notify();
    }

    /// 左右方向键在连接栏与数据库栏之间切换键盘导航焦点。
    pub fn switch_target_column(&mut self, column: target::TargetColumn, cx: &mut Context<Self>) {
        match column {
            target::TargetColumn::Connections => {
                self.target_picker.column = target::TargetColumn::Connections;
            }
            target::TargetColumn::Databases => {
                let filter = self.target_filter(cx);
                let current_conn = self.desk.target().map(|target| target.connection_id).unwrap_or_default();
                let focus = target::resolved_focus(&self.target_picker, &self.target_choices, &current_conn, &filter);
                let has_dbs = focus
                    .as_deref()
                    .and_then(|id| self.target_choices.iter().find(|c| c.id == id))
                    .is_some_and(|c| c.connected && !target::filtered_databases(c, &filter).is_empty());
                if has_dbs {
                    self.target_picker.column = target::TargetColumn::Databases;
                }
            }
        }
        cx.notify();
    }

    /// 选择器里连接一条未打开的连接：请外壳按需连接，并把发起它的查询工作项一并交给外壳；
    /// 连接完成/失败/重试只回这个工作项，连上后由外壳把默认库绑回它。
    pub fn connect_target(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(tab_id) = self.desk.active_id().map(str::to_owned) else { return };
        self.connect_request = Some(TargetConnectRequest { tab_id, connection_id: id.to_owned() });
        // 立即显示“正在连接”；下一帧以外壳按发起工作项下发的待连接为准。
        self.pending_target = Some(id.to_owned());
        cx.notify();
    }

    /// 选择器里一条连接都没有时的出口：关掉弹层，请外壳打开“新建连接”。
    pub fn new_connection_from_target(&mut self, cx: &mut Context<Self>) {
        self.close_target_picker(cx);
        self.focus_editor = false;
        let Some(owner) = self.owner.clone() else { return };
        cx.defer(move |cx| {
            if let Some(owner) = owner.upgrade() {
                owner.update(cx, |view, cx| view.perform("new-connection", cx));
            }
        });
    }

    pub fn take_connect_request(&mut self) -> Option<TargetConnectRequest> {
        self.connect_request.take()
    }

    /// 外壳下发的待连接目标（只属于当前活动查询工作项）；用于目标弹层里的“正在连接/等待密码”。
    pub fn set_pending_target(&mut self, connection: Option<&str>, cx: &mut Context<Self>) {
        let next = connection.map(str::to_owned);
        if self.pending_target != next {
            self.pending_target = next;
            cx.notify();
        }
    }

    /// 选定“连接 + 库”：换连接时先绑连接，再落到所选的库；完成后关闭弹层。
    pub fn pick_target(&mut self, connection: &str, database: &str, cx: &mut Context<Self>) {
        let current = self.desk.target().map(|target| target.connection_id).unwrap_or_default();
        if current != connection {
            self.queue_connection(connection);
        }
        self.queue_database(database);
        self.close_target_picker(cx);
    }

    /// 上下方向键：当左栏聚焦时在连接列表移动；当右栏聚焦且当前连接已打开且有库时在库列表里循环移动。
    pub fn step_target_picker(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.target_picker.column == target::TargetColumn::Connections {
            self.cycle_target_connection(delta < 0, cx);
            return;
        }
        let filter = self.target_filter(cx);
        let current_conn = self.desk.target().map(|target| target.connection_id).unwrap_or_default();
        let focus = target::resolved_focus(&self.target_picker, &self.target_choices, &current_conn, &filter);
        if let Some(choice) = focus.as_deref().and_then(|id| self.target_choices.iter().find(|c| c.id == id)) {
            if choice.connected {
                let dbs = target::filtered_databases(choice, &filter);
                if !dbs.is_empty() {
                    let len = dbs.len();
                    let cur = self.target_picker.db_index.min(len - 1);
                    let next = if delta >= 0 { (cur + 1) % len } else if cur == 0 { len - 1 } else { cur - 1 };
                    self.target_picker.focus = Some(choice.id.clone());
                    self.target_picker.db_index = next;
                    // 第 0 个子元素是库列表标题，库行从下标 1 开始。
                    self.target_picker.db_scroll.scroll_to_item(if next == 0 { 0 } else { next + 1 });
                    cx.notify();
                    return;
                }
            }
        }
        self.cycle_target_connection(delta < 0, cx);
    }

    /// Tab / Shift+Tab：在左栏筛选命中的连接之间切换焦点，并把右栏库高亮重置到首项。
    pub fn cycle_target_connection(&mut self, backward: bool, cx: &mut Context<Self>) {
        let filter = self.target_filter(cx);
        let shown = target::filtered_choices(&self.target_choices, &filter);
        if shown.is_empty() {
            return;
        }
        let current_conn = self.desk.target().map(|target| target.connection_id).unwrap_or_default();
        let focus = target::resolved_focus(&self.target_picker, &self.target_choices, &current_conn, &filter);
        let pos = focus
            .as_deref()
            .and_then(|id| shown.iter().position(|c| c.id == id))
            .unwrap_or(0);
        let len = shown.len();
        let next = if backward {
            if pos == 0 { len - 1 } else { pos - 1 }
        } else {
            (pos + 1) % len
        };
        let next_id = shown[next].id.clone();
        self.target_picker.focus = Some(next_id);
        self.target_picker.db_index = 0;
        self.target_picker.conn_scroll.scroll_to_item(if next == 0 { 0 } else { next + 1 });
        cx.notify();
    }

    /// 回车：选中右栏当前高亮的库；若所选连接尚未打开则触发按需连接。
    pub fn pick_highlighted_target(&mut self, cx: &mut Context<Self>) {
        let filter = self.target_filter(cx);
        let current_conn = self.desk.target().map(|target| target.connection_id).unwrap_or_default();
        let focus = target::resolved_focus(&self.target_picker, &self.target_choices, &current_conn, &filter);
        let Some(choice) = focus.as_deref().and_then(|id| self.target_choices.iter().find(|c| c.id == id)).cloned() else {
            return;
        };
        if !choice.connected {
            self.connect_target(&choice.id, cx);
            return;
        }
        let dbs: Vec<String> = target::filtered_databases(&choice, &filter).into_iter().cloned().collect();
        if let Some(db) = dbs.get(self.target_picker.db_index.min(dbs.len().saturating_sub(1))) {
            self.pick_target(&choice.id, db, cx);
        }
    }

    /// 兼容入口：转调当前高亮目标选择。
    pub fn pick_first_target(&mut self, cx: &mut Context<Self>) {
        self.pick_highlighted_target(cx);
    }

    fn target_filter(&self, cx: &App) -> String {
        self.target_picker.search.as_ref().map(|state| state.read(cx).value().to_string().trim().to_lowercase()).unwrap_or_default()
    }

    /// 弹层打开时创建搜索框并把焦点交给它。
    fn ensure_target_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.target_picker.anchor.is_none() || self.target_picker.search.is_some() {
            return;
        }
        let locale = self.locale;
        let state = cx.new(|cx| InputState::new(window, cx).placeholder(i18n::text(locale, "ui.query.targetSearch")));
        cx.subscribe(&state, |pane, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                pane.target_picker.db_index = 0;
            }
            cx.notify();
        })
        .detach();
        let handle = gpui_kit::Focusable::focus_handle(state.read(cx), cx);
        window.focus(&handle, cx);
        self.target_picker.search = Some(state);
    }

    pub fn invalidate_metadata(&mut self) {
        for (_, read) in self.object_reads.drain() { read.abort(); }
        self.desk.forget_objects(None);
        for (_, handle) in self.metadata_reads.drain() { handle.abort(); }
        self.metadata_epoch = self.metadata_epoch.wrapping_add(1);
        self.metadata_seen.clear();
        self.metadata_context = None;
    }

    /// 当前目标库的完整对象清单：补全要认得库里所有的表，而不只是资源管理器已经翻到的那一页。
    /// 只读名字（与目录同一条元数据通道、同一套限流），读完记进 desk。
    fn ensure_known_objects(&mut self, cx: &mut Context<Self>) {
        const FULL_LIST: usize = 5_000;
        let Some(target) = self.desk.target() else { return };
        if target.database.is_empty() || self.desk.knows_objects(&target.connection_id, &target.database) {
            return;
        }
        let key = (target.connection_id.clone(), target.database.clone());
        if self.object_reads.get(&key).is_some_and(ObjectRead::blocks_retry) {
            return;
        }
        if !matches!(self.services.connections.session_condition(&target.connection_id), Some(crate::connections::SessionCondition::Connected)) {
            return;
        }
        let Ok(engine) = crate::catalog::Engine::parse(&target.engine) else { return };
        if !engine.is_relational() {
            return;
        }
        let schema = match crate::adapters::catalog_of(engine).default_schema() {
            Some(default) if target.schema.is_empty() => default.to_owned(),
            _ => target.schema.clone(),
        };
        let (handle, abort) = futures::future::AbortHandle::new_pair();
        self.object_reads.insert(key.clone(), ObjectRead::Pending(handle.clone()));
        let services = Arc::clone(&self.services);
        let gate = Arc::clone(&self.metadata_gate);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let read_target = target.clone();
        runtime().spawn(futures::future::Abortable::new(async move {
            let result = crate::catalog::nav_read::limited_metadata(gate, &read_target.connection_id, async {
                let session = services.connections.catalog_session(&read_target.connection_id).ok_or_else(|| "连接没有打开".to_owned())?;
                if let Some(objects) = crate::adapters::catalog_of(engine).read_completion_objects(&session, &read_target.database).await {
                    return objects.map(|objects| (schema, objects));
                }
                let page = crate::catalog::read_object_page(&session, engine, &read_target.database, &schema, 0, FULL_LIST).await;
                match page.error {
                    Some(error) if page.objects.is_empty() => Err(error),
                    _ => Ok((schema, page.objects)),
                }
            })
            .await
            .and_then(|value| value);
            let _ = tx.send(result);
        }, abort));
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.await else { return };
            let _ = cx.update(|cx| {
                this.update(cx, |pane, cx| {
                    if handle.is_aborted() { return; }
                    // 失败保留时间戳：30 秒内不反复重试，之后切回这个库会再读一次。
                    if let Ok((schema, rows)) = result {
                        pane.object_reads.remove(&key);
                        let objects = rows
                            .into_iter()
                            .map(|row| TreeObject {
                                connection_id: target.connection_id.clone(),
                                connection_name: target.connection_name.clone(),
                                engine: target.engine.clone(),
                                database: target.database.clone(),
                                schema: schema.clone(),
                                name: row.name,
                                kind: crate::catalog::model::kind_name(row.kind).to_owned(),
                            })
                            .collect();
                        pane.desk.remember_objects(&target.connection_id, &target.database, objects);
                    } else {
                        pane.object_reads.insert(key, ObjectRead::Failed(std::time::Instant::now()));
                    }
                    cx.notify();
                })
            });
        })
        .detach();
    }

    fn request_statement_metadata(&mut self, cx: &mut Context<Self>) {
        let context = (self.desk.active_id().unwrap_or_default().to_owned(), self.desk.version(), self.desk.target());
        if self.metadata_context.as_ref() == Some(&context) { return; }
        self.metadata_context = Some(context.clone());
        let Some(target) = context.2 else {
            for (key, handle) in self.metadata_reads.drain() { handle.abort(); self.metadata_seen.remove(&key); }
            return;
        };
        if !matches!(self.services.connections.session_condition(&target.connection_id), Some(crate::connections::SessionCondition::Connected)) {
            for (key, handle) in self.metadata_reads.drain() { handle.abort(); self.metadata_seen.remove(&key); }
            return;
        }
        let Ok(engine) = crate::catalog::Engine::parse(&target.engine) else { return };
        if !engine.is_relational() { return; }
        let requests = statement_metadata_requests(&self.desk.draft(), &target, engine, self.desk.objects());
        let wanted: HashSet<&str> = requests.iter().map(|request| request.0.as_str()).collect();
        let seen = &mut self.metadata_seen;
        self.metadata_reads.retain(|key, handle| {
            if wanted.contains(key.as_str()) { true } else { handle.abort(); seen.remove(key); false }
        });
        for (key, connection, database, schema, name) in requests {
            if !self.metadata_seen.insert(key.clone()) { continue; }
            let services = Arc::clone(&self.services);
            let gate = Arc::clone(&self.metadata_gate);
            let epoch = self.metadata_epoch;
            let (tx, rx) = tokio::sync::oneshot::channel();
            let task_connection = connection.clone();
            let task_database = database.clone();
            let task_schema = schema.clone();
            let task_name = name.clone();
            let (handle, abort) = futures::future::AbortHandle::new_pair();
            let cancelled = handle.clone();
            self.metadata_reads.insert(key.clone(), handle);
            runtime().spawn(futures::future::Abortable::new(async move {
                // 输入表名时合并连续前缀；过期目标在上面取消，不占用数据库连接。
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                let result = crate::catalog::nav_read::limited_metadata(gate, &task_connection, async {
                    let session = services.connections.catalog_session(&task_connection).ok_or_else(|| "连接没有打开".to_owned())?;
                    let columns = crate::catalog::detail::read_column_meta(&session, engine, &task_database, &task_schema, &task_name).await?;
                    let keys = crate::query::meta::read_table_keys(&session, engine, &task_database, &task_schema, &task_name).await.unwrap_or_default();
                    let comment = crate::catalog::detail::read_table_comment(&session, engine, &task_database, &task_schema, &task_name).await.ok().flatten();
                    Ok::<_, String>((columns, keys, comment))
                }).await.and_then(|value| value);
                let _ = tx.send(result);
            }, abort));
            let owner = cx.entity().downgrade();
            cx.spawn(async move |_, cx| {
                let result = rx.await;
                cx.update(|cx| {
                    let Some(owner) = owner.upgrade() else { return };
                    owner.update(cx, |pane, cx| {
                        if pane.metadata_epoch != epoch || cancelled.is_aborted() { return; }
                        pane.metadata_reads.remove(&key);
                        match result {
                            Ok(Ok((columns, keys, comment))) => {
                                pane.desk.remember_table_columns(&connection, &database, &schema, &name, columns);
                                pane.desk.remember_table_keys(&connection, &database, &schema, &name, keys);
                                pane.desk.remember_table_comment(&connection, &database, &schema, &name, comment);
                            }
                            _ => { pane.metadata_seen.remove(&key); }
                        }
                        cx.notify();
                    });
                });
            }).detach();
        }
    }

    fn refresh_tree(&mut self, cx: &mut Context<Self>) {
        let services = Arc::clone(&self.services);
        let page = self.object_page;
        let (tx, rx) = tokio::sync::oneshot::channel();
        runtime().spawn(async move {
            let _ = tx.send(desk::load_tree(&services.connections, page).await);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(loaded) = rx.await {
                let _ = cx.update(|cx| {
                    this.update(cx, |pane, cx| {
                        match loaded {
                            Ok(loaded) => {
                                pane.desk.set_objects(loaded.objects, loaded.databases);
                                pane.desk.set_links(loaded.links);
                                let failure = loaded.failures.join("\n");
                                pane.desk.set_tree_error(&failure);
                                for (key, cols) in loaded.columns {
                                    let mut parts = key.split('\u{1}');
                                    let connection = parts.next().unwrap_or("");
                                    let database = parts.next().unwrap_or("");
                                    let schema = parts.next().unwrap_or("");
                                    let table = parts.next().unwrap_or("");
                                    pane.desk.remember_table_columns(connection, database, schema, table, cols);
                                }
                                pane.desk.set_object_comments(loaded.comments);
                                pane.desk.set_foreign_keys(loaded.foreign_keys);
                                if failure.is_empty() {
                                    pane.desk.set_active_note("");
                                } else {
                                    pane.desk.set_active_note(&failure);
                                }
                            }
                            Err(error) => {
                                // 整次读取失败也要进入对象区错误态，而不是显示成“尚未读取对象”。
                                pane.desk.set_tree_error(&error);
                                pane.desk.set_active_note(&error);
                            }
                        }
                        cx.notify();
                    })
                });
            }
        })
        .detach();
    }

    fn prompt_open(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(SharedString::from(i18n::text(self.locale, "query.fileIo.open"))),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await {
                if let Some(path) = paths.into_iter().next() {
                    let opened_path = path.clone();
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    runtime().spawn(async move {
                        let loaded = crate::application::run_blocking(move || assist::read_sql_file(&path)).await;
                        let _ = tx.send(loaded);
                    });
                    if let Ok(loaded) = rx.await {
                        cx.update(|cx| {
                            let _ = this.update(cx, |pane, cx| pane.finish_open(Some(opened_path), loaded, cx));
                        });
                    }
                }
            }
        })
        .detach();
    }

    fn finish_open(&mut self, path: Option<std::path::PathBuf>, loaded: Result<assist::FileLoad, String>, cx: &mut Context<Self>) {
        match loaded {
            Ok(file) => {
                if file.execute {
                    self.desk.set_active_note(&i18n::text(self.locale, "history.page.loadOnlySql"));
                    return;
                }
                let Some(id) = self.desk.active_id().map(str::to_owned) else {
                    self.opens.push(OpenRequest {
                        draft: file.sql,
                        connection_id: None,
                        connection_name: None,
                        database: None,
                        engine: None,
                    });
                    cx.notify();
                    return;
                };
                if let Some(path) = path {
                    self.set_tab_file_path(&id, path);
                }
                self.desk.replace_draft(&id, &file.sql, &self.services.tasks);
                self.forget_current_context(&id, cx);
                self.rebind_grid(cx);
                self.pending_text = Some(file.sql.clone());
                if let Some(link) = self.links.get_mut(&id) {
                    link.editor = file.sql;
                    link.applied = link.editor.clone();
                    link.dirty = true;
                }
                self.desk.set_active_note(&i18n::text(self.locale, "history.page.loadOnlySql"));
            }
            Err(error) => self.desk.set_active_note(&error),
        }
        cx.notify();
    }

    /// 记录指定查询标签关联的本地 SQL 文件路径及目录，供后续 Mod+S 原位保存与默认目录记忆。
    pub fn set_tab_file_path(&mut self, tab_id: &str, path: std::path::PathBuf) {
        if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            self.last_save_dir = Some(parent.to_path_buf());
        }
        self.file_paths.insert(tab_id.to_owned(), path);
    }

    pub fn active_file_path(&self) -> Option<&std::path::Path> {
        self.desk.active_id().and_then(|id| self.file_paths.get(id)).map(std::path::PathBuf::as_path)
    }

    pub fn last_save_dir(&self) -> Option<&std::path::Path> {
        self.last_save_dir.as_deref()
    }

    /// 保存当前 SQL 草稿：已有关联文件时原位写盘，否则弹出保存对话框并默认定位到最近目录或用户文档/工作目录。
    pub fn save_sql_file(&mut self, cx: &mut Context<Self>) {
        self.capture(cx);
        let tab_id = self.desk.active_id().map(str::to_owned);
        if let Some(path) = tab_id.as_deref().and_then(|id| self.file_paths.get(id)).cloned() {
            let sql = self.desk.draft();
            self.write_sql_to_path(tab_id, path, sql, cx);
            return;
        }
        self.prompt_save(cx);
    }

    fn write_sql_to_path(&mut self, tab_id: Option<String>, path: std::path::PathBuf, sql: String, cx: &mut Context<Self>) {
        let saved_path = path.clone();
        let written_sql = sql.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        runtime().spawn(async move {
            let wrote = crate::application::run_blocking(move || assist::write_sql_file(&path, &sql)).await;
            let _ = tx.send(wrote);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(wrote) = rx.await {
                let _ = cx.update(|cx| {
                    this.update(cx, |pane, cx| {
                        match wrote {
                            Ok(()) => {
                                if let Some(parent) = saved_path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
                                    pane.last_save_dir = Some(parent.to_path_buf());
                                }
                                if let Some(id) = tab_id {
                                    pane.file_paths.insert(id.clone(), saved_path);
                                    pane.pending_saved.push((id.clone(), written_sql.clone()));
                                    if let Some(owner) = pane.owner.clone() {
                                        let sql_for_owner = written_sql.clone();
                                        cx.defer(move |cx| {
                                            if let Some(owner) = owner.upgrade() {
                                                owner.update(cx, |view, cx| view.mark_query_saved(&id, sql_for_owner, cx));
                                            }
                                        });
                                    }
                                }
                                pane.desk.set_active_note(&i18n::text(pane.locale, "query.fileIo.saved"));
                            }
                            Err(error) => {
                                pane.desk.set_active_note(&error);
                            }
                        }
                        cx.notify();
                    })
                });
            }
        })
        .detach();
    }

    fn prompt_save(&mut self, cx: &mut Context<Self>) {
        self.capture(cx);
        let tab_id = self.desk.active_id().map(str::to_owned);
        let sql = self.desk.draft();
        let directory = default_save_dir(self.last_save_dir.as_deref());
        let name = assist::sql_save_name();
        let receiver = cx.prompt_for_new_path(&directory, Some(&name));
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(path))) = receiver.await {
                let _ = cx.update(|cx| {
                    this.update(cx, |pane, cx| {
                        pane.write_sql_to_path(tab_id, path, sql, cx);
                    })
                });
            }
        })
        .detach();
    }

    fn rebind_grid(&mut self, cx: &mut App) {
        self.refresh_grid(cx);
        self.capture_live_result_context(cx);
        self.painted = Some((self.desk.active_id().map(str::to_owned), self.desk.view_gen(), self.desk.statement()));
    }

    fn sync_grid(&mut self, cx: &mut App) {
        // 全屏时 Esc 归结果区退出全屏：网格不拿它清选区。
        let to_host = self.result_layout() == ResultLayout::Maximized;
        self.grid.update(cx, |grid, _| grid.set_escape_to_host(to_host));
        let key = (self.desk.active_id().map(str::to_owned), self.desk.view_gen(), self.desk.statement());
        if self.painted.as_ref() == Some(&key) {
            return;
        }
        self.rebind_grid(cx);
    }

    fn refresh_grid(&mut self, cx: &mut App) {
        // 看固定结果时表格显示它自己的快照；消息页不动表格，仍绑定当前结果。
        let Some(shown) = self.desk.shown_result() else {
            self.grid.update(cx, |grid, cx| grid.clear_sheet(cx));
            return;
        };
        let sheet = shown;
        let columns = if sheet.columns.is_empty() { vec!["status".to_owned()] } else { sheet.columns.clone() };
        let column_types = if sheet.columns.is_empty() { Vec::new() } else { self.desk.shown_column_types().to_vec() };
        let rows = if sheet.columns.is_empty() {
            vec![vec![Some(statement_message(self.locale, &sheet.status, &sheet.message))]]
        } else {
            sheet.rows.clone()
        };
        // 固定结果按产生它的那次执行的目标绑定：标签之后切了库，也不能拿旧库的行对新库暂存写入。
        let target = match self.desk.shown_pinned_target() {
            Some(pinned) => self.pinned_grid_target(pinned),
            None => self.grid_target(),
        };
        let sql = sheet.sql.clone();
        let engine = target.engine.clone();
        // 截断与完整行数原样交给网格：被截断的结果不能被说成"已到末尾"。
        let truncated = sheet.truncated;
        let full_count = if truncated { None } else { Some(rows.len() as i64) };
        let sheet = QuerySheet { sql, columns, rows, truncated, full_count };
        let result_key = self.desk.active_result_key();
        self.grid.update(cx, |grid, cx| {
            let mut target = target;
            target.engine = engine;
            if let Some(key) = result_key {
                grid.activate_result_context(&key, target, sheet, column_types, cx);
            } else {
                grid.show_query_typed(target, sheet, column_types, cx);
            }
        });
    }

    /// 固定结果的表格目标。来源无法证明时不给连接：表格不会去定位，结果保持未定位只读。
    /// 来源连接已经关闭时由表格自己的会话检查拒绝定位，同样是只读。
    fn pinned_grid_target(&self, pinned: Option<Target>) -> GridTarget {
        let Some(target) = pinned else {
            let engine = self.desk.target().map(|target| target.engine).unwrap_or_default();
            return GridTarget { engine, ..GridTarget::default() };
        };
        let environment = if target.environment.is_empty() { self.desk.environment_of(&target.connection_id) } else { target.environment };
        GridTarget {
            connection_id: target.connection_id,
            connection_name: target.connection_name,
            database: target.database,
            schema: target.schema,
            table: String::new(),
            engine: target.engine,
            environment,
        }
    }

    /// 测试用：结果表格当前绑定的目标与它是否可写。
    #[cfg(test)]
    pub fn grid_binding(&self, cx: &mut App) -> (GridTarget, bool) {
        self.grid.update(cx, |grid, _| grid.with_session(|session| (session.target.clone(), session.writable())))
    }

    /// 当前结果的表格目标：优先用产生这批结果的那次执行的目标（执行后切库不会把旧结果绑到新库），
    /// 没有执行来源时按标签当前目标。
    fn grid_target(&self) -> GridTarget {
        let Some(target) = self.desk.results_target().or_else(|| self.desk.target()) else {
            return GridTarget::default();
        };
        let environment = if target.environment.is_empty() { self.desk.environment_of(&target.connection_id) } else { target.environment };
        GridTarget {
            connection_id: target.connection_id,
            connection_name: target.connection_name,
            database: target.database,
            schema: target.schema,
            table: String::new(),
            engine: target.engine,
            environment,
        }
    }

    fn apply_pending(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.request_statement_metadata(cx);
        self.ensure_known_objects(cx);
        let id = self.desk.active_id().map(str::to_owned);
        if let Some(editor) = id.as_deref().and_then(|id| self.editors.get(id)).cloned() {
            if editor.update(cx, |editor, _| editor.take_detail_request()).is_some() {
                self.show_error_details(cx);
            }
        }
        if self.focus_diagnostic {
            self.focus_diagnostic = false;
            self.focus_editor = false;
            window.focus(&self.diagnostic_focus, cx);
        }
        if let Some(editor) = id.as_deref().and_then(|id| self.editors.get(id)) {
            let (revision, target, provider) = self.desk.completion_stamp();
            let stamp = (id.clone().unwrap_or_default(), revision, target, provider);
            let changed = self.completion_stamp.as_ref() != Some(&stamp);
            let scope = changed.then(|| self.desk.completion_scope());
            self.completion_stamp = Some(stamp);
            let locale = self.locale;
            let link_target = self.desk.target().map(|target| (target.connection_id, target.database));
            // 连接 Redis 时按 Redis 命令高亮，其余按 SQL。
            let redis = self
                .desk
                .target()
                .is_some_and(|target| crate::adapters::query::workbench_named(&target.engine) == Some(crate::adapters::Workbench::Redis));
            editor.update(cx, |editor, cx| {
                editor.set_locale(locale);
                if let Some(scope) = scope { editor.set_completion_scope(scope); }
                editor.set_link_target(link_target);
                editor.set_redis(redis, cx);
            });
        }
        if let Some(sql) = self.pending_text.take() {
            if let Some(id) = id.as_deref() {
                if let Some(editor) = self.editors.get(id).cloned() {
                    editor.update(cx, |editor, cx| editor.set_sql(&sql, window, cx));
                }
                if let Some(link) = self.links.get_mut(id) {
                    link.editor = sql.clone();
                    link.applied = sql.clone();
                    link.dirty = false;
                }
                self.desk.refresh_outline();
            }
        }
        if let Some(request) = self.pending_comment.take() {
            self.apply_comment(&request, window, cx);
        }
        if self.pending_completion {
            self.pending_completion = false;
            if let Some(id) = id.as_deref() {
                if let Some(editor) = self.editors.get(id).cloned() {
                    let locale = self.locale;
                    let note = editor.update(cx, |editor, cx| {
                        editor.set_locale(locale);
                        editor.show_completions(window, cx);
                        editor.completion_note()
                    });
                    // 元数据失败、部分失败或没有列时说明原因，而不是只留一个空列表。
                    if let Some(note) = note.filter(|note| !note.trim().is_empty()) {
                        self.desk.set_active_note(&note);
                    }
                }
            }
        }
        if let Some(findings) = self.pending_lint.take() {
            if let Some(id) = self.desk.active_id() {
                if let Some(editor) = self.editors.get(id).cloned() {
                    let version = editor.read(cx).version();
                    let locale = self.locale;
                    editor.update(cx, |editor, cx| {
                        if findings.is_empty() {
                            let _ = editor.clear_lint(version, cx);
                        } else {
                            let marked: Vec<(Range<usize>, String)> = findings
                                .iter()
                                .map(|finding| (finding.start..finding.end, i18n::text(locale, finding.message_key)))
                                .collect();
                            let _ = editor.apply_lint_all(version, &marked, cx);
                        }
                    });
                }
            }
        }
    }

    /// 行注释：只有活动 SQL 编辑器真的持有焦点时才改文本，网格和其它输入框不受影响。
    /// 整段只替换一次（一次撤销即可还原），随后同步草稿与折叠，但不执行查询。
    /// request 是按下快捷键时那个查询标签的 id：期间切了工作项或标签就作废这次请求。
    fn apply_comment(&mut self, request: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.context_active {
            return;
        }
        let Some(id) = self.desk.active_id().map(str::to_owned) else {
            return;
        };
        if id != request {
            return;
        }
        let Some(editor) = self.editors.get(&id).cloned() else {
            return;
        };
        if !editor.read(cx).is_focused(window, cx) {
            return;
        }
        let block = std::mem::take(&mut self.pending_block_comment);
        let changed = editor.update(cx, |editor, cx| if block { editor.toggle_block_comment(window, cx) } else { editor.toggle_comment(window, cx) });
        if !changed {
            return;
        }
        self.capture(cx);
        self.desk.refresh_outline();
        cx.notify();
    }

    /// 高亮会在消化文本改动的那一帧覆盖折叠候选，所以等到下一帧再安装。
    fn refresh_folds(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.desk.active_id().map(str::to_owned) else {
            return;
        };
        let Some(editor) = self.editors.get(&id).cloned() else {
            return;
        };
        let sql = editor.read(cx).value(cx);
        let key = (id, sql.clone());
        if self.fold_key.as_ref() == Some(&key) {
            return;
        }
        if self.fold_wait.as_ref() != Some(&key) {
            self.fold_wait = Some(key);
            return;
        }
        self.fold_key = Some(key);
        self.fold_wait = None;
        let engine = self
            .desk
            .target()
            .map(|target| target.engine)
            .filter(|engine| !engine.is_empty())
            .unwrap_or_else(|| crate::adapters::registry::UNBOUND_GRID.as_str().to_owned());
        let ranges = assist::fold_line_ranges(&sql, &engine);
        editor.update(cx, |editor, cx| {
            let _ = editor.apply_folds(&ranges, cx);
        });
    }

    fn take_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_pane_focus_switch {
            self.pending_pane_focus_switch = false;
            if self.result_layout() == ResultLayout::Normal && self.has_result_content() {
                let editor = self.desk.active_id().and_then(|id| self.editors.get(id)).cloned();
                let in_editor = editor.as_ref().is_some_and(|editor| editor.read(cx).is_focused(window, cx));
                if in_editor {
                    if self.plan_mode_now() != plan_view::PlanMode::Raw && self.plan_len > 0 {
                        window.focus(&self.plan_focus, cx);
                    } else {
                        self.grid.update(cx, |grid, cx| {
                            grid.request_focus();
                            cx.notify();
                        });
                    }
                } else if let Some(editor) = editor {
                    editor.update(cx, |editor, cx| editor.focus(window, cx));
                }
            }
            return;
        }
        if !self.focus_editor {
            return;
        }
        // 当前标签还在等待风险确认：编辑器被模态框盖住，焦点给确认框，不给编辑器。
        if self.desk.pending_risks().is_some() {
            self.focus_editor = false;
            self.risk_focused = true;
            window.focus(&self.risk_focus, cx);
            return;
        }
        let Some(editor) = self.desk.active_id().and_then(|id| self.editors.get(id)).cloned() else {
            return;
        };
        self.focus_editor = false;
        editor.update(cx, |editor, cx| editor.focus(window, cx));
    }

    fn ensure_side_column_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let side_state = self.side_state();
        if !side_state.is_open(self.narrow) || side_state.mode != SideMode::Object || self.side_column_filter.is_some() {
            return;
        }
        let placeholder = SharedString::from(i18n::text(self.locale, "query.side.filterColumns"));
        let state = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        cx.subscribe(&state, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        })
        .detach();
        self.side_column_filter = Some(state);
    }

    fn side_column_query(&self, cx: &App) -> String {
        self.side_column_filter
            .as_ref()
            .map(|state| state.read(cx).value().to_string().trim().to_lowercase())
            .unwrap_or_default()
    }

    fn queue_object(&mut self, object: &TreeObject) {
        self.opens.push(OpenRequest {
            draft: assist::browse_sql(&object.engine, &object.schema, &object.name),
            connection_id: Some(object.connection_id.clone()),
            connection_name: Some(object.connection_name.clone()),
            database: Some(object.database.clone()),
            engine: Some(object.engine.clone()),
        });
    }

    fn queue_database(&mut self, database: &str) {
        let Some(id) = self.desk.active_id().map(str::to_owned) else {
            return;
        };
        if self.desk.select_database(database) {
            if let Some(target) = self.desk.target() {
                self.targets.push(TargetRequest {
                    id,
                    connection_id: Some(target.connection_id),
                    connection_name: Some(target.connection_name),
                    database: Some(target.database),
                    engine: Some(target.engine),
                });
            }
        }
    }

    fn queue_connection(&mut self, id: &str) {
        let Some(tab_id) = self.desk.active_id().map(str::to_owned) else {
            return;
        };
        if self.desk.select_connection(id) {
            // 换了目标，“绑定的连接已不存在”这句提示随之作废。
            if self.desk.active_note() == i18n::text(self.locale, "ui.query.targetMissing") {
                self.desk.set_active_note("");
            }
            if let Some(target) = self.desk.target() {
                self.targets.push(TargetRequest {
                    id: tab_id,
                    connection_id: Some(target.connection_id),
                    connection_name: Some(target.connection_name),
                    database: Some(target.database),
                    engine: Some(target.engine),
                });
            }
        }
    }
}

impl Render for QueryPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 当前标签第一次画出来时才建它的编辑器。
        self.ensure_editors(window, cx);
        let accent = Palette::of(cx).accent;
        self.frame_spinners = Some([
            self.spinners.view("query-head", Size::XSmall, Some(accent), cx),
            self.spinners.view("query-summary", Size::XSmall, Some(accent), cx),
            self.spinners.view("query-outcome", Size::Small, Some(accent), cx),
            self.spinners.view("query-running", Size::Small, Some(accent), cx),
            self.spinners.view("query-target-connecting", Size::Small, Some(accent), cx),
        ]);
        self.apply_pending(window, cx);
        self.sync_error_marks(cx);
        self.refresh_folds(cx);
        self.drop_stale_format_failure(cx);
        self.sync_grid(cx);
        self.take_focus(window, cx);
        if let Some(rename) = self.pin_rename.as_mut() {
            let focused = gpui_kit::Focusable::focus_handle(rename.input.read(cx), cx).is_focused(window);
            if rename.painted && !focused {
                self.pin_rename = None;
            } else {
                rename.painted = true;
            }
        }
        self.ensure_target_search(window, cx);
        let width = self.content_width.filter(|w| *w > 0.0).unwrap_or_else(|| f32::from(window.viewport_size().width));
        self.viewport_width = width;
        self.narrow = width < side::NARROW_WIDTH;
        self.ensure_side_column_filter(window, cx);
        let p = Palette::of(cx);
        let metrics = self.density.metrics();
        let mono = cx.theme().mono_font_family.clone();
        let running = self.running();
        let entity = cx.entity();

        // 各区域在各自不内联的函数里搭建：未优化构建不复用栈槽，整页写在一个函数里时单帧近 800 KB，
        // 叠上外壳与布局递归会撑爆 Windows 主线程默认 1 MB 栈（调试版启动即崩）。
        let toolbar = self.render_toolbar(running, &p, metrics, &entity, cx);
        let context_bar = self.render_context_bar(running, &p, metrics, &entity, cx);
        let layout = self.result_layout();
        // 三种结果布局按标签各自保存：全屏时不画编辑器，收起时只画编辑器和底部细栏。
        // 结果表格始终是同一个实体，切换布局时滚动位置与选区不丢。
        let body = match layout {
            ResultLayout::Maximized => self.render_results(running, &p, metrics, &mono, &entity, window, cx),
            ResultLayout::Collapsed => {
                let editor_row = self.render_editor_row(&p, metrics, &mono, &entity, cx);
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(div().flex_1().min_h_0().child(editor_row))
                    .child(self.render_collapsed_bar(&p, metrics, &entity))
                    .into_any_element()
            }
            ResultLayout::Normal => {
                let editor_row = self.render_editor_row(&p, metrics, &mono, &entity, cx);
                let results_panel = self.render_results(running, &p, metrics, &mono, &entity, window, cx);
                self.render_split_normal(editor_row, results_panel, &p, &entity, cx)
            }
        };

        let local_card = self
            .desk
            .active_id()
            .and_then(|id| self.local_diagnostics.get(id))
            .map(|local| diagnostic::render_local_card(local, self.locale, &p, metrics, &entity));
        let body = match local_card {
            Some(card) if layout != ResultLayout::Collapsed => div()
                .size_full()
                .flex()
                .flex_col()
                .child(div().id("query-local-diagnostic-wrap").test_support().flex_none().px(px(Space::LG)).py(px(Space::SM)).child(card))
                .child(div().flex_1().min_h_0().child(body))
                .into_any_element(),
            _ => body,
        };
        let risks = self.render_risks(&p, metrics, &mono, &entity, window, cx);
        div()
            .id("query-pane")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .on_action(cx.listener(|pane, _: &crate::app::keymap::ShowErrorDetails, window, cx| {
                if pane.context_active && !crate::ui::ShellOverlayOpen::is_covered(window, cx) && pane.desk.pending_risks().is_none() {
                    pane.show_error_details(cx);
                }
            }))
            .child(toolbar)
            .child(context_bar)
            .child(div().id("query-body").flex_1().min_h_0().child(body))
            .children(risks)
    }
}

impl QueryPane {
    /// 主运行按钮固定最小槽位宽度：空闲（运行）与执行中（停止）切换时不引发工具栏横向跳动。
    const RUN_SLOT_MIN_W: f32 = 76.;
    /// 视口窄于它时次要工具收成纯图标（保留完整快捷键提示），避免 900px 中窄屏顶栏溢出。
    const COMPACT_TOOLS_WIDTH: f32 = 980.;
    /// 活动事务直出时提前收敛次要工具为纯图标，保证 900px 视口下所有右侧控件完整可见。
    const COMPACT_TX_TOOLS_WIDTH: f32 = 1120.;
    const TARGET_MAX_W_WIDE: f32 = 360.;
    const TARGET_MAX_W_MEDIUM: f32 = 220.;
    const TARGET_MAX_W_NARROW: f32 = 240.;
    const TARGET_MAX_W_NARROW_TX: f32 = 160.;
    const ERROR_SUMMARY_MAX_W: f32 = 360.;
    const CONTEXT_REASON_MAX_W: f32 = 280.;

    /// 查询上下文栏：目标、结果来源、语句/结果集身份、运行/取消状态、草稿变化与结果动作不可用的原因。
    /// 外层 `query-context-bar` 同批事实与结果头/语句卡/消息页共用，窄宽度自动换行不重叠。
    #[inline(never)]
    fn render_context_bar(&self, running: bool, p: &Palette, metrics: Metrics, entity: &Entity<QueryPane>, cx: &App) -> AnyElement {
        let _ = entity;
        let _ = metrics;
        let locale = self.locale;
        let target = self.desk.target();
        let results_exist = !self.desk.results().is_empty() || !self.desk.pinned().is_empty();
        let source = self.shown_result_target();
        let target_line = match target.as_ref() {
            Some(target) => i18n::fill(&i18n::text(locale, "query.context.target"), &[("target", &diagnostic::target_text(Some(target)))]),
            None => i18n::text(locale, "query.context.noTarget"),
        };
        let mut source_text = String::new();
        let mut source_changed = false;
        if results_exist {
            if let Some(source) = source.as_ref() {
                if diagnostic::target_differs(Some(source), target.as_ref()) {
                    source_changed = true;
                    source_text = i18n::fill(
                        &i18n::text(locale, "query.context.sourceChanged"),
                        &[
                            ("current", &diagnostic::target_text(target.as_ref())),
                            ("source", &diagnostic::target_text(Some(source))),
                        ],
                    );
                } else {
                    source_text = i18n::fill(&i18n::text(locale, "query.context.source"), &[("target", &diagnostic::target_text(Some(source)))]);
                }
            }
        }
        let state = self.desk.batch_state();
        let batch = self.desk.log_batch();
        let status_empty = self.desk.status().trim().is_empty();
        let mut state_text = if status_empty {
            i18n::text(locale, "query.diagnostic.state.ready")
        } else {
            i18n::text(locale, diagnostic::batch_status_key(state, running))
        };
        if batch > 0 {
            state_text = format!("{} · {}", i18n::fill(&i18n::text(locale, "query.context.batch"), &[("batch", &batch.to_string())]), state_text);
        }
        let state_color = if status_empty {
            p.text_faint
        } else if state.is_unknown() || state == BatchState::Error {
            p.danger
        } else if running {
            p.accent_text
        } else {
            p.text_muted
        };
        let cancel = self.desk.cancel_summary().map(|summary| (diagnostic::cancel_summary_label(locale, &summary), summary.failed()));
        let mut identity_text = String::new();
        if results_exist && self.desk.result_view() != ResultView::Messages {
            let logical_total = self
                .desk
                .results()
                .iter()
                .filter(|view| view.result_set.is_none_or(|(at, _)| at == 0))
                .count();
            let shown_result_set = self.desk.shown_result().and_then(|view| view.result_set);
            if let Some(statement) = self.shown_statement_index() {
                if logical_total > 1 || shown_result_set.is_some_and(|(_, total)| total > 1) {
                    let identity = diagnostic::statement_identity(locale, Some(statement), shown_result_set);
                    identity_text = if logical_total > 1 {
                        format!("{} · {identity}", i18n::fill(&i18n::text(locale, "query.context.statement"), &[("index", &(statement + 1).to_string()), ("total", &logical_total.to_string())]))
                    } else {
                        identity
                    };
                }
            }
        }
        let draft_changed = self.results_draft_changed(cx);
        let mut reasons: Vec<String> = Vec::new();
        if let Some(blocked) = self.pin_blocked() {
            reasons.push(format!("{}: {}", i18n::text(locale, "query.results.pinShort"), diagnostic::reason_text(locale, blocked)));
        }
        if let Some(blocked) = self.load_more_blocked() {
            reasons.push(format!("{}: {}", i18n::text(locale, "query.results.loadMore"), diagnostic::reason_text(locale, blocked)));
        }
        if let Some(view) = self.failure_view() {
            if let Some(blocked) = self.locate_blocked(view, cx) {
                reasons.push(format!(
                    "{}: {}",
                    i18n::text(locale, "query.diagnostic.action.locate"),
                    diagnostic::reason_text(locale, blocked)
                ));
            }
        }
        let reasons_text = reasons.join(" · ");
        let item = |id: &'static str, text: String, color: gpui_kit::Hsla| {
            div()
                .id(id)
                .test_support()
                .aria_label(SharedString::from(text.clone()))
                .min_w_0()
                .truncate()
                .text_size(px(TypeScale::XS))
                .text_color(color)
                .tooltip_text(SharedString::from(text.clone()))
                .child(SharedString::from(text))
                .into_any_element()
        };
        let mut bar = div()
            .id("query-context-bar")
            .test_support()
            .role(gpui_kit::Role::Complementary)
            .aria_label(SharedString::from(i18n::text(locale, "query.context.title")))
            .flex_none()
            .min_w_0()
            .px(px(Space::LG))
            .py(px(Space::XXS))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(Space::SM))
            .bg(p.surface)
            .border_b_1()
            .border_color(p.line_soft)
            .child(item("query-context-target", target_line, p.text_muted));
        if !source_text.is_empty() {
            bar = bar.child(item("query-context-source", source_text, if source_changed { p.warn } else { p.text_muted }));
        }
        bar = bar.child(item("query-context-state", state_text, state_color));
        if let Some((label, failed)) = cancel {
            bar = bar.child(item("query-context-cancel", label, if failed { p.danger } else { p.warn }));
        }
        if !identity_text.is_empty() {
            bar = bar.child(item("query-context-identity", identity_text, p.text_muted));
        }
        if draft_changed {
            bar = bar.child(item(
                "query-context-draft-changed",
                i18n::text(locale, "query.context.draftChanged"),
                p.warn,
            ));
        }
        if !reasons_text.is_empty() {
            bar = bar.child(item("query-action-reasons", reasons_text, p.text_faint));
        }
        bar.into_any_element()
    }

    /// 单行高信噪比控制条：
    /// 左侧主动作（溪流青蓝运行/停止 + 运行全部）+ 紧凑目标选择胶囊（含生产标）+ 活动事务显式控件；
    /// 右侧次要工具（格式化、执行计划、打开文件、更多折叠菜单）+ 右侧面板开关。
    #[inline(never)]
    fn render_toolbar(&self, running: bool, p: &Palette, metrics: Metrics, entity: &Entity<QueryPane>, cx: &App) -> AnyElement {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        // 没有选区时“运行”执行光标所在语句，有选区时只执行选中部分：按钮文字直接说清楚这次会跑什么。
        let selected = self.has_selection(cx);
        let run: AnyElement = if !running && self.desk.pending_risks().is_some() {
            // 等待风险确认：运行按钮换成状态，点它把焦点送回确认框。
            // 按钮被模态遮罩盖住，点击落在遮罩上（attend-risks：聚焦确认框并闪烁），自身只是状态。
            kit::secondary_button("query-act-awaiting-confirm", Some(IconName::TriangleAlert), SharedString::from(risk_panel::waiting_label(locale)), |_, _, _| {})
            .into_any_element()
        } else if running {
            kit::danger_button("query-act-request-cancel", Some(IconName::Square), t("ui.query.stop"), pane_act("request-cancel", entity))
                .tooltip(SharedString::from(format!(
                    "{} · {}",
                    i18n::text(locale, "ui.query.stop"),
                    kit::shortcut(crate::app::keymap::command_chord("request-cancel").unwrap_or("Mod+."))
                )))
                .into_any_element()
        } else {
            let (label, tip) = if selected {
                (t("query.run.selection"), i18n::text(locale, "query.run.selectionTip"))
            } else {
                (t("ui.query.run"), i18n::text(locale, "query.editor.menu.runCurrent"))
            };
            kit::primary_button("query-act-execute-query", Some(IconName::Play), label, pane_act("execute-query", entity))
                .tooltip(SharedString::from(format!(
                    "{tip} · {}",
                    kit::shortcut(crate::app::keymap::command_chord("execute-query").unwrap_or("Mod+Enter"))
                )))
                .into_any_element()
        };
        let run_slot = div()
            .id("query-run-slot")
            .test_support()
            .flex_none()
            .min_w(px(Self::RUN_SLOT_MIN_W))
            .flex()
            .items_center()
            .child(run);
        let more = self.render_more_menu(entity);
        let tx_controls = self.render_active_transaction(running, p, metrics, entity);
        let has_active_tx = tx_controls.is_some();
        let compact_tools = self.narrow
            || (self.viewport_width > 0.
                && (self.viewport_width < Self::COMPACT_TOOLS_WIDTH
                    || (has_active_tx && self.viewport_width < Self::COMPACT_TX_TOOLS_WIDTH)));
        let target_max_w = if self.narrow {
            if has_active_tx { Self::TARGET_MAX_W_NARROW_TX } else { Self::TARGET_MAX_W_NARROW }
        } else if has_active_tx && self.viewport_width > 0. && self.viewport_width < Self::COMPACT_TX_TOOLS_WIDTH {
            Self::TARGET_MAX_W_MEDIUM
        } else {
            Self::TARGET_MAX_W_WIDE
        };
        let pickers = self.render_target_pickers(target_max_w, p, entity, cx);
        let format_tip = SharedString::from(format!(
            "{} · {}",
            i18n::text(locale, "query.editor.menu.format"),
            kit::shortcut(crate::app::keymap::command_chord("format").unwrap_or("Mod+Shift+F"))
        ));
        let explain_tip = SharedString::from(format!(
            "{} · {}",
            i18n::text(locale, "query.editor.menu.plan"),
            kit::shortcut(crate::app::keymap::command_chord("explain").unwrap_or("Mod+Shift+E"))
        ));
        let format_btn: AnyElement = if compact_tools {
            kit::icon_button("query-act-format", IconName::WandSparkles, t("query.editor.menu.format"), pane_act("format", entity))
                .tooltip(format_tip)
                .into_any_element()
        } else {
            kit::tool_button("query-act-format", Some(IconName::WandSparkles), t("query.editor.menu.format"), pane_act("format", entity))
                .tooltip(format_tip)
                .into_any_element()
        };
        // 计划入口是一个带菜单的按钮：预估（Mod+Shift+E 仍是预估）与实际执行分析。
        let explain_btn: AnyElement = self.render_explain_menu(compact_tools, explain_tip, entity);
        div()
            .id("query-toolbar")
            .test_support()
            .flex_none()
            .h(px(metrics.tabs_h))
            .px(px(Space::LG))
            .flex()
            .items_center()
            .gap(px(Space::SM))
            .bg(p.surface)
            .border_b_1()
            .border_color(p.line_soft)
            // 分组：执行 | 目标（含事务） | 编辑辅助 | 视图，组间用竖线分隔、组内间距一致。
            .child(run_slot)
            // 第二个按钮是“运行全部”：执行期间保持占位并禁用，避免工具栏按钮横向跳动。
            .when(!self.narrow, |this| {
                let chord = crate::app::keymap::command_chord("run-script").unwrap_or("Mod+Alt+Enter");
                this.child(
                    kit::secondary_button("query-act-run-script", Some(IconName::ListOrdered), t("query.run.all"), pane_act("run-script", entity))
                        .disabled(running)
                        .tooltip(SharedString::from(format!("{} · {}", i18n::text(locale, "query.run.allTip"), kit::shortcut(chord)))),
                )
            })
            .child(kit::vline(p))
            .children(pickers)
            .children(tx_controls)
            .child(div().flex_1().min_w(px(Space::XS)))
            .child(
                div()
                    .id("query-toolbar-assist")
                    .test_support()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(Space::XS))
                    .child(format_btn)
                    .child(explain_btn)
                    .when(!compact_tools, |this| {
                this.child(
                    div().flex_none().child(
                        kit::icon_button("query-act-open-sql", IconName::FolderOpen, t("shell.command.openFile"), pane_act("open-sql-file", entity))
                            .tooltip(SharedString::from(format!(
                                "{} · {}",
                                i18n::text(locale, "shell.command.openFile"),
                                kit::shortcut(crate::app::keymap::command_chord("open-file").unwrap_or_default())
                            ))),
                    ),
                )
                    })
                    .child(more),
            )
            .child(kit::vline(p))
            // 右侧面板开关：命中范围、图标与四态走共享的纯图标动作；面板打开时是选中态。
            .child(
                div().flex_none().child(
                    kit::icon_button("query-side-toggle", IconName::PanelRight, t("query.side.toggle"), pane_act("toggle-side", entity))
                        .tooltip(t("query.side.toggle"))
                        .selected(self.side_open()),
                ),
            )
            .into_any_element()
    }

    /// 活动事务直出控件：仅在当前连接处于非自动提交事务态（Active / Aborted / Unknown）时显示，
    /// 让提交与回滚在查询顶栏触手可及，空闲态完全隐身以保持高信噪比。
    #[inline(never)]
    fn render_active_transaction(&self, running: bool, p: &Palette, metrics: Metrics, entity: &Entity<QueryPane>) -> Option<AnyElement> {
        let target = self.desk.target()?;
        let snapshot = self.services.connections.transaction_snapshot(&target.connection_id)?;
        let state = snapshot.state;
        if state == crate::transaction::TransactionState::Idle {
            return None;
        }
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let (fg, bg) = match state {
            crate::transaction::TransactionState::Active => (p.accent_text, p.accent_soft),
            crate::transaction::TransactionState::Aborted => (p.warn, p.warn_soft),
            crate::transaction::TransactionState::Unknown => (p.danger, p.danger_soft),
            crate::transaction::TransactionState::Idle => (p.text_muted, p.chrome),
        };
        let can_commit = state == crate::transaction::TransactionState::Active;
        let can_rollback = matches!(state, crate::transaction::TransactionState::Active | crate::transaction::TransactionState::Aborted);
        let mut group = div()
            .id("query-tx-controls")
            .test_support()
            .flex_none()
            .h(px(metrics.control_h))
            .px(px(Space::XS))
            .flex()
            .items_center()
            .gap(px(Space::XS))
            .rounded(px(Radius::CONTROL))
            .bg(bg)
            .child(
                div()
                    .id("query-tx-status")
                    .test_support()
                    .px(px(Space::XS))
                    .flex()
                    .items_center()
                    .gap(px(Space::XS))
                    .text_size(px(TypeScale::XS))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(fg)
                    .child(kit::status_dot(fg))
                    .child(t(crate::app::shell::transaction::state_key(state))),
            );
        if can_rollback {
            let rollback_btn: AnyElement = if self.narrow {
                kit::icon_button("query-tx-rollback", IconName::RotateCcw, t("transaction.action.rollback"), pane_act("query-tx-rollback", entity))
                    .xsmall()
                    .disabled(running)
                    .tooltip(t("transaction.action.rollback"))
                    .into_any_element()
            } else {
                kit::secondary_button("query-tx-rollback", Some(IconName::RotateCcw), t("transaction.action.rollback"), pane_act("query-tx-rollback", entity))
                    .small()
                    .disabled(running)
                    .tooltip(t("transaction.action.rollback"))
                    .into_any_element()
            };
            group = group.child(rollback_btn);
        }
        if can_commit {
            let commit_btn: AnyElement = if self.narrow {
                kit::icon_button("query-tx-commit", IconName::Check, t("transaction.action.commit"), pane_act("query-tx-commit", entity))
                    .xsmall()
                    .selected(true)
                    .disabled(running)
                    .tooltip(t("transaction.action.commit"))
                    .into_any_element()
            } else {
                kit::primary_button("query-tx-commit", Some(IconName::Check), t("transaction.action.commit"), pane_act("query-tx-commit", entity))
                    .small()
                    .disabled(running)
                    .tooltip(t("transaction.action.commit"))
                    .into_any_element()
            };
            group = group.child(commit_btn);
        }
        Some(group.into_any_element())
    }

    /// 计划入口按钮：点开是「预估执行计划 / 实际执行分析」两项菜单。
    /// 快捷键 Mod+Shift+E 仍触发预估；实际执行分析会真的执行语句（写语句先过风险确认，只读连接被守卫拦截）。
    #[inline(never)]
    fn render_explain_menu(&self, compact: bool, tip: SharedString, entity: &Entity<QueryPane>) -> AnyElement {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let menu_entity = entity.clone();
        let chord = crate::app::keymap::command_chord("explain").map(|chord| SharedString::from(kit::shortcut(chord)));
        let button = kit::menu_button("query-act-explain").icon(IconName::ChartNetwork);
        let button = if compact { button } else { button.label(i18n::text(locale, "query.editor.menu.plan")) };
        button
            .tooltip(tip)
            .accessibility_label(t("query.editor.menu.plan"))
            // 菜单右对齐到按钮右缘（向下、向左展开）：窄窗口里按钮贴着窗口右缘，
            // 默认的左对齐会把弹层推到窗口外，「实际执行分析」因此不可达。
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                let item = |id: &'static str, icon_name: IconName, key: &'static str, hint: Option<SharedString>| {
                    let entity = menu_entity.clone();
                    let label = SharedString::from(i18n::text(locale, key));
                    PopupMenuItem::element(move |_, cx| {
                        let p = Palette::of(cx);
                        // 带上元素 id 与 test_support：窄窗口下菜单是否留在窗口内由界面测试按 bounds 断言。
                        kit::popup_menu_row(Some(icon_name), label.clone(), hint.clone(), false, &p)
                            .id(SharedString::from(format!("query-act-explain-item-{id}")))
                            .test_support()
                    })
                    .on_click(move |_, _, cx| {
                        entity.update(cx, |pane, cx| pane.command(id, cx));
                    })
                };
                menu.item(item("explain", IconName::ChartNetwork, "query.editor.menu.planEstimate", chord.clone()))
                    .item(item("explain-analyze", IconName::Gauge, "query.editor.menu.planAnalyze", None))
            })
            .into_any_element()
    }

    #[inline(never)]
    fn render_more_menu(&self, entity: &Entity<QueryPane>) -> AnyElement {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let more_entity = entity.clone();
        kit::menu_button("query-more")
            .icon(IconName::Ellipsis)
            .tooltip(t("ui.query.more"))
            .accessibility_label(t("ui.query.more"))
            .dropdown_menu(move |menu, _, _| {
                let item = |id: &'static str, icon_name: IconName, key: &'static str, chord: Option<&'static str>| {
                    let entity = more_entity.clone();
                    let label = SharedString::from(i18n::text(locale, key));
                    let hint = chord.map(|c| SharedString::from(kit::shortcut(c)));
                    PopupMenuItem::element(move |_, cx| {
                        let p = Palette::of(cx);
                        kit::popup_menu_row(Some(icon_name), label.clone(), hint.clone(), false, &p)
                    })
                    .on_click(move |_, _, cx| {
                        entity.update(cx, |pane, cx| pane.command(id, cx));
                    })
                };
                menu.item(item("run-current", IconName::CornerDownLeft, "query.editor.menu.runCurrent", crate::app::keymap::command_chord("run-current")))
                    .item(item("run-script", IconName::ListOrdered, "query.run.runScript", crate::app::keymap::command_chord("run-script")))
                    .separator()
                    .item(item(
                        "autocomplete",
                        IconName::Sparkles,
                        "shell.shortcuts.autocomplete",
                        crate::app::keymap::command_chord("autocomplete").or(Some(kit::AUTOCOMPLETE_CHORD)),
                    ))
                    .item(item("expand-star", IconName::Columns3, "query.complete.expandStar", None))
                    .item(item("toggle-outline", IconName::ListOrdered, "query.outline.heading", None))
                    .separator()
                    .item(item("open-sql-file", IconName::FolderOpen, "shell.command.openFile", crate::app::keymap::command_chord("open-file")))
                    .item(item("save-sql-file", IconName::Download, "query.fileIo.save", Some("Mod+S")))
            })
            .into_any_element()
    }

    /// 紧凑目标选择胶囊：引擎徽标、连接名 › 库名与生产环境提醒；点开双栏弹层。
    #[inline(never)]
    fn render_target_pickers(&self, max_width: f32, p: &Palette, entity: &Entity<QueryPane>, cx: &App) -> Vec<AnyElement> {
        // 一个“实例 › 库”按钮，点开是双栏弹层（连接 | 库）；弹层是 deferred 浮层，挂在哪儿都画在最上面。
        let metrics = self.density.metrics();
        let target = self.desk.target();
        let (connection_id, database, engine) = target
            .as_ref()
            .map(|target| (target.connection_id.clone(), target.database.clone(), target.engine.clone()))
            .unwrap_or_default();
        // 连接改名后外壳下发新展示名：目标按钮用最新名字，执行目标身份（连接 + 库）不变。
        let connection_name = self
            .desk
            .active_id()
            .and_then(|id| self.tab_connection_names.get(id).cloned())
            .or_else(|| target.as_ref().map(|target| target.connection_name.clone()))
            .unwrap_or_default();
        let env = self.desk.environment_of(&connection_id);
        let (env_tone, env_label) = self.resolve_env_display(&env).unwrap_or_default();
        let mut items = vec![target::button(self.target_picker.anchor.is_some(), &self.target_choices, self.targets_known, &connection_id, &connection_name, &database, &engine, &env_tone, &env_label, max_width, &self.target_button, self.locale, metrics, p, entity)];
        let filter = self.target_filter(cx);
        if let Some(popover) = target::popover(
            &self.target_picker,
            &self.target_choices,
            (&connection_id, &database),
            &filter,
            self.viewport_width,
            self.locale,
            metrics,
            p,
            entity,
            self.frame_spinner(4),
            self.pending_target.as_deref(),
        ) {
            items.push(popover);
        }
        items
    }

    /// 普通分栏容器：支持上下（Vertical）与宽屏左右（Horizontal）切换、拖拽调比与双击复位。
    #[inline(never)]
    fn render_split_normal(
        &self,
        editor_row: AnyElement,
        results_panel: AnyElement,
        p: &Palette,
        entity: &Entity<QueryPane>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let horizontal = self.effective_split_axis() == SplitAxis::Horizontal;
        let ratio = self.split_ratio().clamp(SPLIT_MIN_RATIO, SPLIT_MAX_RATIO);
        let dragging = self.split_dragging;
        let accent = p.accent;
        let line = if dragging { p.accent } else { p.line_soft };
        let reset = entity.clone();
        let reset_tip = SharedString::from(i18n::text(self.locale, "query.split.resetHint"));
        let divider_group = SharedString::from("query-split-divider");
        let divider = div()
            .group(divider_group.clone())
            .id("query-split-divider")
            .test_support()
            .role(gpui_kit::Role::Button)
            .aria_label(reset_tip.clone())
            .tooltip_text(reset_tip)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .when(horizontal, |this| {
                this.w(px(kit::RESIZE_HANDLE_W))
                    .h_full()
                    .cursor_col_resize()
                    .child(
                        div()
                            .w(px(if dragging { SPLIT_LINE_ACTIVE_PX } else { SPLIT_LINE_REST_PX }))
                            .h_full()
                            .bg(line)
                            .group_hover(divider_group.clone(), move |style| style.w(px(SPLIT_LINE_ACTIVE_PX)).bg(accent)),
                    )
            })
            .when(!horizontal, |this| {
                this.h(px(kit::RESIZE_HANDLE_W))
                    .w_full()
                    .cursor_row_resize()
                    .child(
                        div()
                            .h(px(if dragging { SPLIT_LINE_ACTIVE_PX } else { SPLIT_LINE_REST_PX }))
                            .w_full()
                            .bg(line)
                            .group_hover(divider_group, move |style| style.h(px(SPLIT_LINE_ACTIVE_PX)).bg(accent)),
                    )
            })
            .on_drag(kit::ResizeDrag { key: SharedString::from("query-split-resize") }, |_, _, _, cx| cx.new(|_| SplitGhost))
            .on_click(move |event, _, cx| {
                if event.click_count() >= 2 {
                    reset.update(cx, |pane, cx| pane.reset_split_ratio(cx));
                }
            });
        let editor_pane = if horizontal {
            div().w(relative(ratio)).min_w(px(SPLIT_MIN_HORIZONTAL_W)).h_full().overflow_hidden().child(editor_row)
        } else {
            div().h(relative(ratio)).min_h(px(SPLIT_MIN_EDITOR_H)).w_full().overflow_hidden().child(editor_row)
        };
        let results_pane = if horizontal {
            div().flex_1().min_w(px(SPLIT_MIN_HORIZONTAL_W)).h_full().overflow_hidden().child(results_panel)
        } else {
            div().flex_1().min_h(px(SPLIT_MIN_RESULTS_H)).w_full().overflow_hidden().child(results_panel)
        };
        div()
            .id("query-split")
            .test_support()
            .size_full()
            .flex()
            .when(horizontal, |this| this.flex_row())
            .when(!horizontal, |this| this.flex_col())
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<kit::ResizeDrag>, _, cx| {
                if event.drag(cx).key.as_ref() != "query-split-resize" {
                    return;
                }
                let Some(id) = this.desk.active_id().map(str::to_owned) else {
                    return;
                };
                let horizontal = this.effective_split_axis() == SplitAxis::Horizontal;
                let (span, pos, min_a, min_b) = if horizontal {
                    (
                        f32::from(event.bounds.size.width),
                        f32::from(event.event.position.x - event.bounds.origin.x),
                        SPLIT_MIN_HORIZONTAL_W,
                        SPLIT_MIN_HORIZONTAL_W,
                    )
                } else {
                    (
                        f32::from(event.bounds.size.height),
                        f32::from(event.event.position.y - event.bounds.origin.y),
                        SPLIT_MIN_EDITOR_H,
                        SPLIT_MIN_RESULTS_H,
                    )
                };
                if span > 1. {
                    let lo = (min_a / span).clamp(SPLIT_MIN_RATIO, 0.45);
                    let hi = (1. - min_b / span).clamp(0.55, SPLIT_MAX_RATIO);
                    let next = (pos / span).clamp(lo, hi);
                    this.split_ratios.insert(id, next);
                    this.split_dragging = true;
                    cx.notify();
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| {
                if this.split_dragging {
                    this.split_dragging = false;
                    cx.notify();
                }
            }))
            .child(editor_pane)
            .child(divider)
            .child(results_pane)
            .into_any_element()
    }

    /// 编辑器与右侧面板（大纲 / 对象）。
    #[inline(never)]
    fn render_editor_row(&mut self, p: &Palette, metrics: Metrics, mono: &SharedString, entity: &Entity<QueryPane>, cx: &mut Context<Self>) -> AnyElement {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let editor = self.desk.active_id().and_then(|id| self.editors.get(id)).cloned();
        let side_state = self.side_state();
        let side_open = side_state.is_open(self.narrow);
        let mut editor_row = div()
            .id("query-editor-row")
            .relative()
            .flex()
            .size_full()
            .min_h_0()
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<kit::ResizeDrag>, _, cx| {
                if event.drag(cx).key.as_ref() != "query-side-resize" {
                    return;
                }
                let width = f32::from(event.bounds.right() - event.event.position.x);
                let max_w = (f32::from(event.bounds.size.width) - 220.).clamp(side::PANEL_MIN, side::PANEL_MAX);
                this.side_width = width.clamp(side::PANEL_MIN, max_w);
                this.side_dragging = true;
                cx.notify();
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| {
                if this.side_dragging {
                    this.side_dragging = false;
                    cx.notify();
                }
            }));
        let mut cursor_text: Option<(String, usize)> = None;
        if let Some(editor) = editor {
            if side_open {
                let state = editor.read(cx);
                let text = state.value(cx);
                let cursor = state.selected_range(cx).end.min(text.len());
                cursor_text = Some((text, cursor));
            }
            editor_row = editor_row.child(div().id("query-editor").test_support().flex_1().min_w_0().h_full().child(editor));
        } else {
            editor_row = editor_row.child(
                div()
                    .id("query-editor-empty")
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(kit::empty_state(IconName::SquareTerminal, t("shell.command.newQuery"), t("shell.statusbar.noTarget"), p)),
            );
        }
        if side_open && self.desk.active_id().is_some() {
            if !self.narrow {
                let reset = entity.clone();
                editor_row = editor_row.child(kit::resize_handle("query-side-resize", t("query.side.toggle"), self.side_dragging, p, move |_, _, cx| {
                    reset.update(cx, |pane, cx| {
                        pane.side_width = side::PANEL_WIDTH;
                        cx.notify();
                    });
                }));
            }
            editor_row = editor_row.child(self.render_side(cursor_text, p, metrics, mono, entity, cx));
            #[cfg(test)]
            {
                self.drawn_colors = Some((p.surface, p.chrome));
            }
        }
        editor_row.into_any_element()
    }

    #[inline(never)]
    fn render_side(&self, cursor_text: Option<(String, usize)>, p: &Palette, metrics: Metrics, mono: &SharedString, entity: &Entity<QueryPane>, cx: &App) -> AnyElement {
        let side_state = self.side_state();
        let outline = self.desk.outline();
        let active_statement = cursor_text.as_ref().and_then(|(_, cursor)| {
            outline
                .iter()
                .find(|item| *cursor >= item.start && *cursor <= item.end)
                .or_else(|| outline.iter().rev().find(|item| *cursor >= item.start))
                .map(|item| item.index)
        });
        let info = cursor_text.and_then(|(text, cursor)| self.desk.object_info_at(&text, cursor));
        let body = match side_state.mode {
            SideMode::Outline => side::SideBody::Outline(&outline),
            SideMode::Object => side::SideBody::Object(info.as_ref()),
        };
        let engine = self.desk.target().map(|target| target.engine).unwrap_or_default();
        let column_query = self.side_column_query(cx);
        let panel = side::SidePanel {
            mode: side_state.mode,
            body,
            locale: self.locale,
            metrics,
            overlay: self.narrow,
            width: self.side_width,
            active_statement,
            mono: mono.clone(),
            engine: &engine,
            column_filter: self.side_column_filter.as_ref(),
            column_query: &column_query,
        };
        panel.render(p, entity)
    }

    /// 结果区：页签头、变量输入、当前视图（消息 / 空 / 语句状态 / 表格）。
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn render_results(&mut self, running: bool, p: &Palette, metrics: Metrics, mono: &SharedString, entity: &Entity<QueryPane>, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let header = self.render_results_head(running, p, metrics, entity);
        let menu_entity = entity.clone();
        let mut results_panel = div()
            .id("query-results")
            .test_support()
            .flex()
            .flex_col()
            .size_full()
            .bg(p.surface)
            // 页签头、消息页与语句状态上的右键弹结果区菜单；表格自己的右键先一步记下网格菜单。
            .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                menu_entity.update(cx, |pane, _| pane.results_menu_requested = true);
            })
            .child(header);
        if let Some(banner) = self.render_batch_banner(p, entity) {
            results_panel = results_panel.child(banner);
        }
        if let Some(row) = self.render_variables(p, metrics, entity, window, cx) {
            results_panel = results_panel.child(row);
        }
        results_panel.child(self.render_results_body(running, p, metrics, mono, entity, cx)).into_any_element()
    }

    /// 页签头：页签条里是固定结果与当前结果的各条语句，之后是消息页签、固定按钮与状态。
    /// 页签本身来自 ui::tabs：几何、状态、横向滚动和“当前项入视口”只在那里实现一次。
    #[inline(never)]
    fn render_results_head(&mut self, running: bool, p: &Palette, metrics: Metrics, entity: &Entity<QueryPane>) -> AnyElement {
        let tabs = self.render_result_tabs(p, metrics, entity);
        let [log_tab, split_axis, pin, maximize, collapse] = self.render_head_actions(p, metrics, entity);
        let view_actions = [split_axis, pin, maximize, collapse];
        let horizontal = self.result_layout() == ResultLayout::Normal && self.effective_split_axis() == SplitAxis::Horizontal;
        div()
            .id("query-results-head")
            .test_support()
            .flex_none()
            .h(px(metrics.tabs_h))
            .flex()
            .items_center()
            .gap(px(Space::XXS))
            // 右端的耗时、行数和运行态不贴着窗口边缘。
            .pr(px(Space::SM))
            .bg(p.chrome)
            .when(!horizontal, |this| this.border_t_1())
            .border_b_1()
            .border_color(p.line_soft)
            // 页签条按内容取宽、空间不够时再收缩并横向滚动：消息页签紧跟在结果页签之后，
            // 不会被一段弹性留白推到页签头中间。
            .child(div().flex_initial().min_w_0().h_full().child(tabs))
            .child(log_tab)
            .children(self.render_head_status(running, p, metrics, entity))
            .child(kit::vline(p))
            .children(view_actions)
            .into_any_element()
    }

    /// 结果页签条：固定结果在前，当前结果的各条语句在后，两者共用同一份页签外观。
    /// 当前页签或数量变化时把它滚进视口；确认到达后不再动滚动位置。
    #[inline(never)]
    fn render_result_tabs(&mut self, p: &Palette, metrics: Metrics, entity: &Entity<QueryPane>) -> AnyElement {
        let locale = self.locale;
        let running = self.running();
        let result_view = self.desk.result_view();
        let titles = self.desk.result_titles();
        let single = self.desk.results().len() <= 1;
        let mut items: Vec<AnyElement> = Vec::new();
        let mut active: Option<usize> = None;
        for pin in self.desk.pinned() {
            let selected = result_view == ResultView::Pinned(pin.id);
            if selected {
                active = Some(items.len());
            }
            let label = pin_title(self.desk.pin_auto_title(pin), pin, locale);
            let renaming = self.pin_rename.as_ref().filter(|item| item.id == pin.id).map(|item| item.input.clone());
            items.push(pinned_tab(pin, label, selected, renaming.as_ref(), locale, p, entity));
        }
        if single {
            let selected = result_view == ResultView::Current;
            if selected {
                active = Some(items.len());
            }
            let label = titles.first().and_then(|title| title.clone()).unwrap_or_else(|| i18n::text(locale, "ui.query.results"));
            let entity = entity.clone();
            items.push(
                tabs::tab(TabSpec::new("query-results-tab", IconName::Table, label).active(selected), p)
                    .on_click(move |_, _, cx| entity.update(cx, |pane, cx| pane.command("query-view:current", cx)))
                    .into_any_element(),
            );
        } else {
            let current = self.desk.statement();
            for (index, result) in self.desk.results().iter().enumerate() {
                let selected = result_view == ResultView::Current && index == current;
                if selected {
                    active = Some(items.len());
                }
                let state = result.state();
                let skipped = state == StatementState::Skipped;
                let semantic = titles
                    .get(index)
                    .and_then(|title| title.clone())
                    .unwrap_or_else(|| format!("{} {}", i18n::text(locale, "query.results.statement"), index + 1));
                // 跳过的语句没有结果可看：状态写进标题，不只靠颜色表达。
                let label = if skipped { format!("{semantic} {}", i18n::text(locale, "query.log.skipped")) } else { semantic };
                let dot = match statement_progress(result, running) {
                    Progress::Running => Some(p.accent),
                    Progress::Queued => Some(p.text_faint),
                    Progress::Done if statement_failed(result) => Some(p.danger),
                    Progress::Done if skipped => Some(p.text_faint),
                    Progress::Done if state == StatementState::Cancelled => Some(p.warn),
                    Progress::Done if state.is_unknown() => Some(p.warn),
                    Progress::Done => None,
                };
                let entity = entity.clone();
                let click = format!("statement:{index}");
                items.push(
                    tabs::tab(TabSpec::new(format!("query-act-statement-{index}"), IconName::Table, label).active(selected), p)
                        .children(dot.map(kit::status_dot))
                        .on_click(move |_, _, cx| {
                            let id = click.clone();
                            entity.update(cx, |pane, cx| pane.command(&id, cx));
                        })
                        .into_any_element(),
                );
            }
        }
        // 当前页签或页签数量一变就重新请求一次滚动；确认到达后请求自己结束。
        let key = (active, items.len());
        if self.result_scroll_seen != Some(key) {
            self.result_scroll_seen = Some(key);
            self.result_scroll_pending = active.map(Reveal::new);
        }
        let visible = self
            .result_scroll_pending
            .is_some_and(|reveal| tabs::tab_visible(&self.result_scroll, reveal.index));
        let reveal = tabs::reveal_step(&mut self.result_scroll_pending, visible);
        tabs::tab_strip(
            "query-result-tabs",
            i18n::text(locale, "query.results.tabs"),
            "query-result-tab-list",
            items,
            Vec::new(),
            &self.result_scroll,
            reveal,
            &metrics,
            p,
        )
    }
    /// 消息页签（在页签条之外、紧随其后：页签再多也不会被挤出视口）与固定按钮。
    /// 收起时编辑器下方的细栏：说明有多少行结果，点一下展开；右键同样是结果区菜单。
    #[inline(never)]
    fn render_collapsed_bar(&self, p: &Palette, metrics: Metrics, entity: &Entity<QueryPane>) -> AnyElement {
        let locale = self.locale;
        let label = if self.desk.batch_state() == BatchState::AwaitingDecision {
            i18n::text(locale, "query.batch.paused")
        } else if let Some(result) = self.desk.shown_result().filter(|result| !result.columns.is_empty()) {
            i18n::fill(
                &i18n::text(locale, "query.results.collapsedBar"),
                &[("count", &crate::app::views::grid::group_digits(result.rows.len() as i64))],
            )
        } else {
            i18n::text(locale, "query.results.collapsedEmpty")
        };
        let open = entity.clone();
        let menu = entity.clone();
        kit::interactive(div().id("query-results-collapsed"), p, false)
            .test_support()
            .role(gpui_kit::Role::Button)
            .aria_label(SharedString::from(label.clone()))
            .flex_none()
            .h(px(metrics.tabs_h))
            .px(px(kit::Space::LG))
            .flex()
            .items_center()
            .gap(px(kit::Space::SM))
            .bg(p.chrome)
            .border_t_1()
            .border_color(p.line_soft)
            .text_size(px(TypeScale::SM))
            .text_color(p.text_muted)
            .child(kit::icon(IconName::ChevronUp, 12., p.text_muted))
            .child(SharedString::from(label))
            .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                menu.update(cx, |pane, _| pane.results_menu_requested = true);
            })
            .on_click(move |_, _, cx| {
                open.update(cx, |pane, cx| pane.command("result-collapse", cx));
            })
            .into_any_element()
    }

    #[inline(never)]
    fn render_head_actions(&self, p: &Palette, _metrics: Metrics, entity: &Entity<QueryPane>) -> [AnyElement; 5] {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let log = self.desk.log();
        let log_failed = log.iter().any(|entry| entry.failed());
        let log_label = if log.is_empty() {
            i18n::text(locale, "query.log.tab")
        } else {
            format!("{} {}", i18n::text(locale, "query.log.tab"), log.len())
        };
        let log_entity = entity.clone();
        let log_tab = tabs::tab(
            TabSpec::new("query-log-tab", IconName::ClipboardList, log_label.clone())
                .active(self.desk.result_view() == ResultView::Messages),
            p,
        );
        // 有失败记录时用状态点表达，不只靠标题文本。
        let log_tab = if log_failed { log_tab.child(kit::status_dot(p.danger)) } else { log_tab };
        let log_tab = log_tab
            .on_click(move |_, _, cx| log_entity.update(cx, |pane, cx| pane.command("query-view:messages", cx)))
            .into_any_element();
        let horizontal = self.effective_split_axis() == SplitAxis::Horizontal;
        let split_entity = entity.clone();
        let (split_icon, split_label) = if horizontal {
            (IconName::Rows3, t("query.split.vertical"))
        } else {
            (IconName::Columns3, t("query.split.horizontal"))
        };
        let split_axis = kit::icon_button("query-act-split-axis", split_icon, split_label, move |_, _, cx| {
            split_entity.update(cx, |pane, cx| pane.command("toggle-split-axis", cx));
        })
        .xsmall()
        .tooltip(t("query.split.toggleHint"))
        .selected(horizontal)
        .disabled(self.narrow)
        .into_any_element();
        let pin_entity = entity.clone();
        // 固定当前结果：行内命中档，没有可固定的结果时禁用（不挂点击、不进 Tab 序列）；禁用原因进悬停与上下文栏。
        let pin_blocked = self.pin_blocked();
        let pin_tip = pin_blocked
            .map(|blocked| diagnostic::reason_text(locale, blocked))
            .unwrap_or_else(|| i18n::text(locale, "query.results.pin"));
        let pin = kit::icon_button("query-act-pin", IconName::Bookmark, t("query.results.pin"), move |_, _, cx| {
            pin_entity.update(cx, |pane, cx| pane.command("pin-result", cx));
        })
        .xsmall()
        .tooltip(SharedString::from(pin_tip))
        .disabled(!self.desk.can_pin())
        .into_any_element();
        // 全屏 / 退出全屏：没有结果时禁用；收起：结果区收成底部细栏，编辑器占满。
        let maximized = self.result_layout() == ResultLayout::Maximized;
        let max_entity = entity.clone();
        let (max_icon, max_key) = if maximized { (IconName::Minimize2, "query.results.menu.restore") } else { (IconName::Maximize2, "query.results.menu.maximize") };
        let maximize_tip = if !maximized {
            self.maximize_blocked()
                .map(|blocked| diagnostic::reason_text(locale, blocked))
                .unwrap_or_else(|| i18n::text(locale, max_key))
        } else {
            i18n::text(locale, max_key)
        };
        let maximize = kit::icon_button("query-act-result-maximize", max_icon, t(max_key), move |_, _, cx| {
            max_entity.update(cx, |pane, cx| pane.command("result-maximize", cx));
        })
        .xsmall()
        .tooltip(SharedString::from(maximize_tip))
        .selected(maximized)
        .disabled(!maximized && !self.has_result_content())
        .into_any_element();
        let collapse_entity = entity.clone();
        let collapse = kit::icon_button("query-act-result-collapse", IconName::ChevronDown, t("query.results.menu.collapse"), move |_, _, cx| {
            collapse_entity.update(cx, |pane, cx| pane.command("result-collapse", cx));
        })
        .xsmall()
        .into_any_element();
        [log_tab, split_axis, pin, maximize, collapse]
    }

    /// 页签头右侧：弹性留白、耗时/运行态、说明、行数摘要、加载更多。
    #[inline(never)]
    fn render_head_status(&self, running: bool, p: &Palette, metrics: Metrics, entity: &Entity<QueryPane>) -> Vec<AnyElement> {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let mut items: Vec<AnyElement> = vec![div().flex_1().into_any_element()];
        let active_result = self.desk.shown_result();
        // 还没执行完的语句没有行数可报：“0 行”会被读成“查询结果为空”。
        let summary = active_result
            .filter(|result| !((statement_failed(result) || result.state().is_unknown()) && result.columns.is_empty()) && !statement_pending(result))
            .map(|result| {
            if let Some(affected) = result.affected.filter(|_| result.columns.is_empty()) {
                i18n::fill(&i18n::text(locale, "query.log.affected"), &[("count", &crate::app::views::grid::group_digits(affected as i64))])
            } else {
                format!("{} {}", crate::app::views::grid::group_digits(result.rows.len() as i64), i18n::text(locale, "ui.grid.rows"))
            }
        });
        let failed_note = self.failure_view().is_some();
        // 耗时：执行中显示运行态，取消后显示已取消，完成后显示当前语句自己的耗时。
        let timing = self.result_timing();
        if running && self.desk.batch_state() != BatchState::AwaitingDecision {
            items.push(
                div()
                    .id("query-elapsed-running")
                    .flex()
                    .items_center()
                    .gap(px(Space::SM))
                    .text_size(px(TypeScale::SM))
                    .text_color(p.text_muted)
                    .children(self.frame_spinner(0))
                    .child(SharedString::from(self.running_text()))
                    .into_any_element(),
            );
        }
        if timing == ResultTiming::Cancelled {
            items.push(div().id("query-elapsed-cancelled").px(px(Space::SM)).text_size(px(TypeScale::SM)).text_color(p.warn).child(t("query.status.cancelled")).into_any_element());
        }
        if let Some(summary) = self.desk.cancel_summary() {
            let label = diagnostic::cancel_summary_label(locale, &summary);
            let tooltip = if summary.message.trim().is_empty() { label.clone() } else { summary.message.clone() };
            items.push(
                div()
                    .id("query-cancel-summary")
                    .test_support()
                    .debug_selector(|| "query-cancel-summary".to_owned())
                    .aria_label(SharedString::from(label.clone()))
                    .px(px(Space::SM))
                    .text_size(px(TypeScale::SM))
                    .text_color(if summary.failed() { p.danger } else { p.warn })
                    .tooltip_text(SharedString::from(tooltip))
                    .child(SharedString::from(label))
                    .into_any_element(),
            );
        }
        if let ResultTiming::Elapsed(ms) = timing {
            items.push(
                div()
                    .id("query-elapsed")
                    .px(px(Space::SM))
                    .flex()
                    .items_center()
                    .gap(px(Space::XS))
                    .text_size(px(TypeScale::SM))
                    .font_features(kit::tabular_figures())
                    .text_color(p.text_faint)
                    .child(kit::icon(IconName::Clock, 12., p.text_faint))
                    .child(SharedString::from(elapsed_label(ms)))
                    .into_any_element(),
            );
        }
        // 本次执行对共享事务的效果：开始/提交/回滚/隐式提交/中止/未知单独标明，
        // 与“事务仍然活动”的常态区分开；状态本身仍以顶部共享事务条为准。
        if let Some(report) = self.desk.active_id().and_then(|id| self.run_transactions.get(id)) {
            let effect = report.effect.filter(|effect| {
                !matches!(effect, crate::transaction::TransactionEffect::Unchanged | crate::transaction::TransactionEffect::StillActive)
            });
            if let Some(key) = effect.and_then(crate::app::shell::transaction::effect_key) {
                let color = match effect {
                    Some(crate::transaction::TransactionEffect::Committed) => p.ok,
                    Some(crate::transaction::TransactionEffect::ImplicitCommit) => p.warn,
                    Some(crate::transaction::TransactionEffect::Aborted | crate::transaction::TransactionEffect::Unknown) => p.danger,
                    _ => p.accent_text,
                };
                let state = i18n::text(locale, crate::app::shell::transaction::state_key(report.snapshot.state));
                items.push(
                    div()
                        .id("query-transaction")
                        .test_support()
                        .debug_selector(|| "query-transaction".to_owned())
                        .px(px(Space::SM))
                        .text_size(px(TypeScale::SM))
                        .text_color(color)
                        .tooltip_text(SharedString::from(state))
                        .child(SharedString::from(i18n::text(locale, key)))
                        .into_any_element(),
                );
            }
        }
        // 事务已在同连接的其他标签提交/回滚：这份结果是旧快照，明确标记而不是静默留在原处。
        if self.desk.active_id().is_some_and(|id| self.results_stale(id)) {
            items.push(
                div()
                    .id("query-stale-results")
                    .test_support()
                    .debug_selector(|| "query-stale-results".to_owned())
                    .px(px(Space::SM))
                    .text_size(px(TypeScale::SM))
                    .text_color(p.warn)
                    .tooltip_text(t("query.transaction.staleHint"))
                    .child(t("query.transaction.stale"))
                    .into_any_element(),
            );
        }
        if let Some(failure) = self.failure_view() {
            // 正在看的就是这条失败语句时，下面的语句面板里已经有“定位到出错位置”：头部只留短状态，不重复按钮。
            let panel_has_jump = self.desk.result_view() != ResultView::Messages
                && self.desk.shown_result().is_some_and(|shown| statement_failed(shown) && shown.columns.is_empty());
            items.extend(failure_status(failure, !panel_has_jump, locale, p, metrics, entity));
        } else if let Some(unknown) = self.desk.shown_result().filter(|result| result.state().is_unknown()) {
            let label = i18n::text(locale, "query.log.unknown");
            let detail = unknown.message.trim();
            let detail = if detail.is_empty() { label.clone() } else { detail.to_owned() };
            items.push(
                div()
                    .id("query-unknown-status")
                    .test_support()
                    .debug_selector(|| "query-unknown-status".to_owned())
                    .aria_label(SharedString::from(label.clone()))
                    .px(px(Space::SM))
                    .text_size(px(TypeScale::SM))
                    .text_color(p.warn)
                    .tooltip_text(SharedString::from(detail))
                    .child(SharedString::from(label))
                    .into_any_element(),
            );
        }
        // 当前语句自己的事务效果（手写 COMMIT/ROLLBACK/SAVEPOINT、隐式提交、中止与未知）：
        // 它和整批效果分开显示，避免把一条语句的结局说成整批的结局。
        if self.desk.result_view() == ResultView::Current {
            let statement_effect = self
                .desk
                .active_id()
                .and_then(|id| self.run_effects.get(id))
                .and_then(|effects| effects.get(self.desk.statement()).copied().flatten())
                .filter(|effect| {
                    !matches!(
                        effect,
                        crate::transaction::TransactionEffect::Unchanged | crate::transaction::TransactionEffect::StillActive
                    )
                });
            if let Some(key) = statement_effect.and_then(crate::app::shell::transaction::effect_key) {
                let color = match statement_effect {
                    Some(crate::transaction::TransactionEffect::Committed) => p.ok,
                    Some(crate::transaction::TransactionEffect::ImplicitCommit) => p.warn,
                    Some(crate::transaction::TransactionEffect::Aborted | crate::transaction::TransactionEffect::Unknown) => p.danger,
                    _ => p.accent_text,
                };
                let label = format!("{} · {}", i18n::text(locale, "query.transaction.statement"), i18n::text(locale, key));
                items.push(
                    div()
                        .id("query-statement-transaction")
                        .test_support()
                        .debug_selector(|| "query-statement-transaction".to_owned())
                        .px(px(Space::SM))
                        .text_size(px(TypeScale::SM))
                        .text_color(color)
                        .child(SharedString::from(label))
                        .into_any_element(),
                );
            }
        }
        let note = self.desk.active_note();
        if !note.is_empty() {
            items.push(
                div()
                    .id("query-note")
                    .test_support()
                    .aria_label(SharedString::from(note.clone()))
                    .min_w_0()
                    .max_w(px(NOTICE_MAX_W))
                    .truncate()
                    .px(px(Space::SM))
                    .text_size(px(TypeScale::SM))
                    .text_color(if failed_note { p.danger } else { p.text_muted })
                    .tooltip_text(SharedString::from(note.clone()))
                    .child(SharedString::from(note))
                    .into_any_element(),
            );
            let draft_unchanged = self
                .format_failure
                .as_ref()
                .is_some_and(|(id, _, draft)| self.desk.active_id() == Some(id.as_str()) && self.desk.draft() == *draft);
            if draft_unchanged {
                let entity = entity.clone();
                items.push(
                    kit::secondary_button("query-format-jump", Some(IconName::Crosshair), i18n::text(locale, "query.errors.locate"), move |_, _, cx| {
                        entity.update(cx, |pane, cx| pane.command("jump-format-error", cx));
                    })
                    .into_any_element(),
                );
            }
        }
        if let Some(summary) = summary {
            items.push(self.render_row_summary(summary, running, p, metrics, entity));
        }
        if let Some(more) = self.render_load_more(running, p, metrics, entity) {
            items.push(more);
        } else if let Some(blocked) = self.load_more_blocked() {
            let reason = diagnostic::reason_text(locale, blocked);
            items.push(
                div()
                    .id("query-load-more-reason")
                    .test_support()
                    .aria_label(SharedString::from(reason.clone()))
                    .flex_none()
                    .max_w(px(Self::CONTEXT_REASON_MAX_W))
                    .truncate()
                    .px(px(Space::SM))
                    .text_size(px(TypeScale::XS))
                    .text_color(p.text_faint)
                    .tooltip_text(SharedString::from(format!("{}: {reason}", i18n::text(locale, "query.results.loadMore"))))
                    .child(SharedString::from(reason))
                    .into_any_element(),
            );
        }
        items
    }

    /// 行数摘要。结果被截断时可以点击，统计完整行数；统计完成后写成“已读 / 总数”。
    #[inline(never)]
    fn render_row_summary(&self, summary: String, running: bool, p: &Palette, metrics: Metrics, entity: &Entity<QueryPane>) -> AnyElement {
        let locale = self.locale;
        // 执行中每帧都会重绘：这时不取结果快照、不做可统计判断，只画纯文本。
        if running || self.desk.result_view() != ResultView::Current {
            return div().id("query-row-summary").px(px(Space::SM)).text_size(px(TypeScale::SM)).text_color(p.text_faint).child(SharedString::from(summary)).into_any_element();
        }
        let results = self.desk.results();
        let countable = results.len() == 1
            && results[0].truncated
            && is_pageable(&results[0])
            && self.load_more_allowed();
        if !countable {
            return div().id("query-row-summary").px(px(Space::SM)).text_size(px(TypeScale::SM)).text_color(p.text_faint).child(SharedString::from(summary)).into_any_element();
        }
        let loaded = results[0].rows.len() as i64;
        let loaded_text = crate::app::views::grid::group_digits(loaded);
        let unit = i18n::text(locale, "ui.grid.rows");
        let identity = self.count_identity();
        let state = self.row_count.as_ref().filter(|(key, _)| Some(key) == identity.as_ref()).map(|(_, state)| state.clone());
        let (label, tip, tone) = match &state {
            Some(RowCount::Done(total)) => (
                format!("{loaded_text} / {} {unit}", crate::app::views::grid::group_digits(*total)),
                i18n::text(locale, "query.count.recount"),
                p.text_muted,
            ),
            Some(RowCount::Running) => (format!("{loaded_text}+ {unit}"), i18n::text(locale, "query.count.running"), p.text_faint),
            Some(RowCount::Failed(message)) => (format!("{loaded_text}+ {unit}"), format!("{}: {message}", i18n::text(locale, "query.count.failed")), p.danger),
            None => (format!("{loaded_text}+ {unit}"), i18n::text(locale, "query.count.hint"), p.text_muted),
        };
        let running = matches!(state, Some(RowCount::Running));
        let click = entity.clone();
        kit::interactive(div().id("query-row-summary"), p, false)
            .test_support()
            .flex_none()
            .role(gpui_kit::Role::Button)
            .aria_label(SharedString::from(tip.clone()))
            .tooltip_text(SharedString::from(tip))
            .h(px(metrics.control_h))
            .px(px(Space::MD))
            .flex()
            .items_center()
            .gap(px(Space::SM))
            .rounded(px(Radius::CONTROL))
            .text_size(px(TypeScale::SM))
            .text_color(tone)
            .child(if running {
                self.frame_spinner(1).unwrap_or_else(|| kit::icon(IconName::Sigma, 12., p.accent).into_any_element())
            } else {
                kit::icon(IconName::Sigma, 12., tone).into_any_element()
            })
            .child(SharedString::from(label))
            .on_click(move |_, _, cx| {
                click.update(cx, |pane, cx| pane.count_total(cx));
            })
            .into_any_element()
    }

    #[inline(never)]
    fn render_load_more(&self, running: bool, p: &Palette, metrics: Metrics, entity: &Entity<QueryPane>) -> Option<AnyElement> {
        let locale = self.locale;
        let results = self.desk.results();
        if running || self.desk.result_view() != ResultView::Current || results.len() != 1 || !is_pageable(&results[0]) || !self.load_more_allowed() {
            return None;
        }
        Some(match load_more_plan(results, self.page_size) {
            Some((_, limit)) => {
                let loaded = results[0].rows.len() as u64;
                let more = entity.clone();
                kit::interactive(div().id("query-load-more"), p, false)
                    .test_support()
                    .flex_none()
                    .role(gpui_kit::Role::Button)
                    .aria_label(SharedString::from(i18n::text(locale, "query.results.loadMore")))
                    .h(px(metrics.control_h - 2.))
                    .px(px(Space::MD))
                    .flex()
                    .items_center()
                    .gap(px(Space::XS))
                    .rounded(px(Radius::CONTROL))
                    .text_size(px(TypeScale::SM))
                    .text_color(p.accent_text)
                    .bg(p.accent_soft)
                    .child(kit::icon(IconName::ChevronsDown, 13., p.accent_text))
                    .child(SharedString::from(i18n::fill(&i18n::text(locale, "query.results.loadNext"), &[("count", &limit.saturating_sub(loaded).to_string())])))
                    .on_click(move |_, _, cx| {
                        more.update(cx, |pane, cx| pane.load_more(cx));
                    })
                    .into_any_element()
            }
            // 结果没有被截断：明确告诉用户已经读完，而不是看起来没有分页入口。
            None => div()
                .id("query-load-more-done")
                .h(px(metrics.control_h))
                .px(px(Space::MD))
                .flex()
                .items_center()
                .text_size(px(TypeScale::SM))
                .text_color(p.text_muted)
                .child(SharedString::from(i18n::text(locale, "query.results.allLoaded")))
                .into_any_element(),
        })
    }

    /// 执行前的风险确认模态框（盖在查询页上）；没有等待确认的语句时不画。确认或取消之前，这批语句一条都不发送。
    #[inline(never)]
    fn render_risks(&mut self, p: &Palette, metrics: Metrics, mono: &SharedString, entity: &Entity<QueryPane>, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Some(prompt) = self.desk.pending_risks() else {
            self.risk_focused = false;
            self.risk_flash = false;
            return None;
        };
        if !self.risk_focused {
            self.risk_focused = true;
            window.focus(&self.risk_focus, cx);
        }
        Some(risk_panel::render(&prompt, self.locale, p, metrics, mono, entity, &self.risk_focus, self.risk_flash))
    }

    /// 当前结果页的身份：标签、执行批次、语句序号。
    fn outcome_key(&self) -> (String, u64, usize) {
        (self.desk.active_id().unwrap_or_default().to_owned(), self.desk.log_batch(), self.desk.statement())
    }

    /// 指定的查询标签是否在等待风险确认：外壳在标签栏和标签列表里标出，切走后也不会被忽略。
    pub fn tab_awaits_risk(&self, tab_id: &str) -> bool {
        self.desk.tab_awaits_risk(tab_id)
    }

    pub fn tab_awaits_batch_decision(&self, tab_id: &str) -> bool {
        self.desk.tab_awaits_batch_decision(tab_id)
    }

    /// 当前查询标签是否在等待风险确认（工具栏显示“等待确认…”）。
    pub fn awaiting_risk_confirmation(&self) -> bool {
        self.desk.pending_risks().is_some()
    }

    /// 执行前要填的变量；没有变量时不占位置。
    #[inline(never)]
    fn render_variables(&mut self, p: &Palette, metrics: Metrics, entity: &Entity<QueryPane>, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let variables = self.desk.variables();
        if variables.is_empty() {
            return None;
        }
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let cancel_entity = entity.clone();
        let mut row = div()
            .id("query-variables")
            .flex_none()
            .p(px(Space::MD))
            .flex()
            .flex_wrap()
            .items_end()
            .gap(px(Space::MD))
            .bg(p.accent_soft)
            .border_b_1()
            .border_color(p.line_soft)
            .on_key_down(move |event: &gpui_kit::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    cancel_entity.update(cx, |pane, cx| pane.command("cancel-variables", cx));
                }
            })
            .child(div().flex().items_center().gap(px(Space::SM)).h(px(metrics.bar_h() - 4.)).child(kit::icon(IconName::Braces, 14., p.accent_text)).child(div().font_weight(gpui_kit::FontWeight::MEDIUM).child(t("query.variables.title"))));
        for field in &variables {
            let value = self.variable_values.get(&field.key).cloned().unwrap_or_default();
            let input = self.variable_input(&field.key, &value, window, cx);
            row = row.child(div().w(px(VARIABLE_INPUT_W)).child(kit::form_row(SharedString::from(field.label.clone()), kit::text_input(SharedString::from(format!("query-var-{}", field.key)), &input, SharedString::from(field.label.clone())).small(), p)));
        }
        row = row
            .child(kit::primary_button("query-act-confirm-variables", Some(IconName::Play), t("query.variables.proceed"), pane_act("confirm-variables", entity)))
            .child(kit::secondary_button("query-act-cancel-variables", None, t("query.variables.cancel"), pane_act("cancel-variables", entity)));
        Some(row.into_any_element())
    }

    /// 结果区主体：消息页、空结果、无列语句的状态，或结果表格。
    #[inline(never)]
    fn render_results_body(&mut self, running: bool, p: &Palette, metrics: Metrics, mono: &SharedString, entity: &Entity<QueryPane>, cx: &mut Context<Self>) -> AnyElement {
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let engine = self.diagnostic_engine();
        let draft_matches = self.diagnostic_draft_matches(cx);
        let focus = self.diagnostic_focus.clone();
        if self.desk.result_view() == ResultView::Messages {
            let results = self.desk.results().to_vec();
            let log = self.desk.log();
            let panel = log::LogPanel {
                entries: log,
                results: &results,
                engine: &engine,
                draft_matches,
                focus: &focus,
                summary: self.batch_summary(),
                batch: self.desk.log_batch(),
                locale,
                metrics,
                mono: mono.clone(),
            };
            #[cfg(test)]
            {
                self.drawn_colors = Some((p.surface, p.chrome));
            }
            return panel.render(p, entity);
        }
        let Some(result) = self.desk.shown_result() else {
            // 第一次执行、还没有任何结果：正文是加载态，不再显示“运行查询后结果会显示在这里”。
            if running {
                return div()
                    .id("query-results-running")
                    .test_support()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .children(self.frame_spinner(3).map(|spinner| crate::ui::loading::loading_state(spinner, SharedString::from(self.running_text()), p)))
                    .into_any_element();
            }
            // 空结果页顺带教会三种执行方式：快捷键和工具条按钮是一一对应的。
            let hint = |key: &str, chord: &str| {
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(Space::XL))
                    .text_size(px(TypeScale::SM))
                    .text_color(p.text_muted)
                    .child(SharedString::from(i18n::text(locale, key)))
                    .child(kit::kbd(kit::shortcut(chord), p))
            };
            return div()
                .id("query-results-empty")
                .test_support()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    kit::empty_state(IconName::Table, t("ui.query.results"), t("ui.query.noResults"), p).child(
                        div()
                            .mt(px(Space::XS))
                            .flex()
                            .flex_col()
                            .gap(px(Space::SM))
                            .child(hint("query.empty.run", crate::app::keymap::command_chord("execute-query").unwrap_or("Mod+Enter")))
                            .child(hint("query.empty.runCurrent", crate::app::keymap::command_chord("run-current").unwrap_or("Mod+Shift+Enter")))
                            .child(hint("query.empty.runAll", crate::app::keymap::command_chord("run-script").unwrap_or("Mod+Alt+Enter"))),
                    ),
                )
                .into_any_element();
        };
        let statement = self.shown_statement_index();
        let page_index = self.shown_page_index();
        let pinned = self.shown_pinned_id();
        let draft_matches = if pinned.is_some() { self.diagnostic_target_matches(cx) } else { draft_matches };
        let logical_total = self
            .desk
            .results()
            .iter()
            .filter(|view| view.result_set.is_none_or(|(at, _)| at == 0))
            .count();
        if result.columns.is_empty() {
            let progress = if self.desk.result_view() == ResultView::Current {
                statement_progress(result, running)
            } else {
                Progress::Done
            };
            let sql_expanded = self.outcome_sql_open.as_ref() == Some(&self.outcome_key());
            // “已取消：未执行任何语句”只说这次没执行，不属于上一条语句的结果：单独显示在状态里，不当作卡片说明。
            let note = self.desk.active_note();
            let note = if note == risk_panel::cancelled_note(locale) { String::new() } else { note };
            let info = diagnostic::derive_info(result, statement, &engine);
            return statement_outcome(
                result,
                progress,
                &note,
                locale,
                mono,
                p,
                metrics,
                entity,
                self.frame_spinner(2),
                sql_expanded,
                info.as_ref(),
                statement,
                page_index,
                pinned,
                logical_total,
                draft_matches,
                &focus,
            );
        }
        let info = diagnostic::derive_info(result, statement, &engine);
        let diagnostic_card = info.as_ref().map(|info| {
            statement_diagnostic_card(info, result, statement, page_index, pinned, logical_total, draft_matches, locale, mono, p, metrics, entity, &focus)
        });
        // 结果是执行计划：画成计划视图（摘要、问题与建议、计划树、节点详情）；“原始结果”仍是网格。
        let sent = result.sent_sql.clone().unwrap_or_else(|| result.sql.clone());
        if let Some(plan) = crate::query::plan::parse(&engine, &sent, &result.columns, &result.rows) {
            // 新的结果（换标签、再次执行、换语句或固定页）从第一个节点开始看，画布重新适配；
            // 视图选择在会话里保留，同一份结果里切换视图保留选中。选中始终钳制在有效节点上。
            let key = (self.desk.active_id().map(str::to_owned), self.desk.log_batch(), self.desk.statement(), self.desk.result_view());
            if self.plan_key.as_ref() != Some(&key) {
                self.plan_key = Some(key);
                self.plan_selected = 0;
                self.plan_reveal = Some(0);
                self.plan_canvas.reset();
            }
            self.plan_len = plan.lines().len();
            self.plan_selected = self.plan_selected.min(self.plan_len.saturating_sub(1));
            let mode = self.plan_mode_now();
            let layout = (mode == plan_view::PlanMode::Canvas).then(|| plan_canvas::layout_for(&plan, locale));
            if let Some(layout) = &layout {
                self.plan_canvas.sync(layout.width, layout.height);
            }
            if mode != plan_view::PlanMode::Raw {
                if let Some(index) = self.plan_reveal.take() {
                    let index = index.min(self.plan_len.saturating_sub(1));
                    match &layout {
                        Some(layout) => {
                            if let Some(node) = layout.nodes.get(index) {
                                self.plan_canvas.reveal(node);
                            }
                        }
                        // 子元素 0 是列标题行，节点 i 是第 i + 1 个子元素。
                        None => self.plan_scroll.scroll_to_item(index + 1),
                    }
                }
            }
            let view = plan_view::PlanView {
                plan: &plan,
                selected: self.plan_selected,
                mode,
                locale,
                metrics,
                mono: mono.clone(),
                narrow: self.narrow,
                focus: self.plan_focus.clone(),
                scroll: self.plan_scroll.clone(),
            };
            let header = view.header(p, entity);
            let body = match mode {
                plan_view::PlanMode::Raw => div().id("query-grid").test_support().flex_1().min_h_0().child(self.grid.clone()).into_any_element(),
                plan_view::PlanMode::List => view.body(p, entity, None),
                plan_view::PlanMode::Canvas => {
                    let canvas = plan_canvas::CanvasView {
                        plan: &plan,
                        layout: layout.as_ref().expect("canvas layout"),
                        state: &self.plan_canvas,
                        selected: self.plan_selected,
                        locale,
                        mono: mono.clone(),
                        focus: self.plan_focus.clone(),
                    }
                    .render(p, entity);
                    view.body(p, entity, Some(canvas))
                }
            };
            return div().flex_1().min_h_0().flex().flex_col().child(header).child(body).into_any_element();
        }
        let grid_entity = entity.clone();
        let grid = div()
            .id("query-grid")
            .test_support()
            .flex_1()
            .min_h_0()
            .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                grid_entity.update(cx, |pane, _| pane.grid_menu_requested = true);
            })
            .child(self.grid.clone())
            .into_any_element();
        match diagnostic_card {
            Some(card) => div().flex_1().min_h_0().flex().flex_col().child(div().flex_none().p(px(Space::MD)).child(card)).child(grid).into_any_element(),
            None => grid,
        }
    }
}

/// 固定页签的标题：手动命名优先；清空后回到这份快照的自动标题，
/// 自动标题也识别不出来时退到既有的“固定 n · 结果 m”。
fn pin_title(auto: Option<String>, pin: &desk::PinnedResult, locale: Locale) -> String {
    pin.custom_title.clone().filter(|title| !title.trim().is_empty()).unwrap_or_else(|| {
        auto.unwrap_or_else(|| {
            i18n::fill(&i18n::text(locale, "query.results.pinned"), &[("n", &pin.id.to_string()), ("statement", &(pin.statement + 1).to_string())])
        })
    })
}

/// 一个固定结果的页签：书签图标、标题、关闭，以及双击或右键重命名。
/// 外观与几何来自共享页签；右键菜单挂在外面一层不参与点击的容器上，
/// 页签本身的点击、双击与关闭行为保持不变。
#[inline(never)]
fn pinned_tab(
    pin: &desk::PinnedResult,
    label: String,
    selected: bool,
    renaming: Option<&Entity<InputState>>,
    locale: Locale,
    p: &Palette,
    entity: &Entity<QueryPane>,
) -> AnyElement {
    let failed = statement_failed(&pin.view);
    let state = pin.view.state();
    let skipped = state == StatementState::Skipped;
    let cancelled = state == StatementState::Cancelled || state.is_unknown();
    let open = entity.clone();
    let close = entity.clone();
    let rename = entity.clone();
    let pin_id = pin.id;
    let open_id = format!("query-view:pinned:{pin_id}");
    let close_id = format!("unpin:{pin_id}");
    // 跳过的固定结果没有内容可看：状态写进标题，不只靠颜色。
    let label = if skipped { format!("{label} {}", i18n::text(locale, "query.log.skipped")) } else { label };
    // 重命名时标题让位给输入框；输入框自带无障碍名称。
    let title = if renaming.is_some() { SharedString::from("") } else { SharedString::from(label) };
    let dot = if failed {
        p.danger
    } else if skipped {
        p.text_faint
    } else if cancelled {
        p.warn
    } else {
        p.ok
    };
    let mut tab = tabs::tab(TabSpec::new(format!("query-pinned-{pin_id}"), IconName::Bookmark, title).active(selected), p);
    if let Some(input) = renaming {
        let cancel = entity.clone();
        tab = tab.child(
            div()
                .w(px(PIN_RENAME_W))
                .on_key_down(move |event: &gpui_kit::KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape"
                        && !event.keystroke.modifiers.control
                        && !event.keystroke.modifiers.alt
                        && !event.keystroke.modifiers.platform
                    {
                        cx.stop_propagation();
                        cancel.update(cx, |pane, cx| pane.cancel_pin_rename(cx));
                    }
                })
                .child(kit::text_input(SharedString::from(format!("query-pinned-rename-{pin_id}")), input, SharedString::from(i18n::text(locale, "query.results.rename"))).small()),
        );
    }
    let close_tab = close.clone();
    let tab = tab
        .child(kit::status_dot(dot))
        .child(tabs::close_action(
            SharedString::from(format!("query-pinned-close-{pin_id}")),
            i18n::text(locale, "query.results.unpin"),
            selected,
            p,
            move |_, _, cx| {
                cx.stop_propagation();
                let id = close_id.clone();
                close_tab.update(cx, |pane, cx| pane.command(&id, cx));
            },
        ))
        .on_click(move |event, window, cx| {
            if event.click_count() >= 2 {
                open.update(cx, |pane, cx| pane.begin_pin_rename(pin_id, window, cx));
            } else {
                let id = open_id.clone();
                open.update(cx, |pane, cx| pane.command(&id, cx));
            }
        });
    div()
        .id(SharedString::from(format!("query-pinned-slot-{pin_id}")))
        .flex_none()
        .h_full()
        .flex()
        .context_menu({
            let rename = rename.clone();
            let close = close.clone();
            move |menu, _, _| {
                let rename = rename.clone();
                let close = close.clone();
                menu.item(PopupMenuItem::new(i18n::text(locale, "query.results.rename")).on_click(move |_, window, cx| {
                    rename.update(cx, |pane, cx| pane.begin_pin_rename(pin_id, window, cx));
                }))
                .item(PopupMenuItem::new(i18n::text(locale, "query.results.unpin")).on_click(move |_, _, cx| {
                    close.update(cx, |pane, cx| pane.command(&format!("unpin:{pin_id}"), cx));
                }))
            }
        })
        .child(tab)
        .into_any_element()
}

/// 结果头里的失败状态。这里只留一句短状态：完整错误在下面的语句面板或消息页里显示一次，
/// 头部再堆一遍同一段长错误就是重复。完整原文留在悬停提示里，需要时悬停即可读到。
#[inline(never)]
fn failure_status(result: &desk::StatementView, with_jump: bool, locale: Locale, p: &Palette, metrics: Metrics, entity: &Entity<QueryPane>) -> Vec<AnyElement> {
    let label = i18n::text(locale, "query.log.error");
    let detail = diagnostic::derive_info(result, None, "")
        .map(|info| diagnostic::summary(locale, &info))
        .unwrap_or_else(|| label.clone());
    let jump = entity.clone();
    let mut items = vec![
        div()
            .id("query-error-summary")
            .test_support()
            // 读屏也只读这句短状态；完整原文只出现在下方诊断卡或消息页里一次。
            .aria_label(SharedString::from(label.clone()))
            .min_w_0()
            .max_w(px(QueryPane::ERROR_SUMMARY_MAX_W))
            .truncate()
            .px(px(Space::SM))
            .text_size(px(TypeScale::SM))
            .text_color(p.danger)
            .tooltip_text(SharedString::from(format!("{label} · {detail}")))
            .child(SharedString::from(label))
            .into_any_element(),
    ];
    if with_jump {
        items.push(error_jump_button("query-error-jump", locale, p, metrics, &jump));
        let copy = entity.clone();
        items.push(
            kit::icon_button("query-error-head-copy", IconName::Copy, SharedString::from(i18n::text(locale, "query.error.copy")), move |_, _, cx| {
                copy.update(cx, |pane, cx| pane.command("copy-error", cx));
            })
            .xsmall()
            .into_any_element(),
        );
    }
    items
}

/// 执行层还没给出任何结果的语句。
fn statement_pending(view: &desk::StatementView) -> bool {
    view.state() == StatementState::Pending
}

/// 一条语句在本次执行里的进度：只看该语句自己的类型化状态，不再用“第一条未完成”推断。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Progress {
    Done,
    Running,
    Queued,
}

fn statement_progress(view: &desk::StatementView, running: bool) -> Progress {
    if running && view.state() == StatementState::Running {
        Progress::Running
    } else if running && statement_pending(view) {
        Progress::Queued
    } else {
        Progress::Done
    }
}

fn statement_failed(view: &desk::StatementView) -> bool {
    view.state() == StatementState::Error
}

fn error_jump_button(id: &'static str, locale: Locale, _p: &Palette, _metrics: Metrics, entity: &Entity<QueryPane>) -> AnyElement {
    let entity = entity.clone();
    kit::danger_soft_button(id, Some(IconName::Crosshair), i18n::text(locale, "query.errors.locate"), move |_, _, cx| {
        entity.update(cx, |pane, cx| pane.command("jump-error", cx));
    })
    .into_any_element()
}

/// 非查询语句的摘要：语句类型（如 `CREATE TABLE`）和对象名。认不出对象时只给类型。
pub fn statement_summary(sql: &str) -> (String, Option<String>) {
    let (tokens, _) = crate::query::complete::tokens(sql);
    let words: Vec<&crate::query::complete::Tok> = tokens.iter().collect();
    let upper = |at: usize| words.get(at).filter(|token| token.word && !token.quoted).map(|token| token.text.to_ascii_uppercase()).unwrap_or_default();
    // 对象名：从 at 开始，跳过 IF [NOT] EXISTS，读 `a` 或 `a.b`。
    let object_at = |mut at: usize| -> Option<String> {
        if upper(at) == "IF" {
            at += if upper(at + 1) == "NOT" { 3 } else { 2 };
        }
        let first = words.get(at).filter(|token| token.word)?;
        let mut name = first.text.clone();
        if words.get(at + 1).is_some_and(|token| token.text == ".") {
            if let Some(second) = words.get(at + 2).filter(|token| token.word) {
                name = format!("{name}.{}", second.text);
            }
        }
        Some(name)
    };
    let lead = upper(0);
    if lead.is_empty() {
        return (String::new(), None);
    }
    const KINDS: &[&str] = &[
        "TABLE", "VIEW", "INDEX", "DATABASE", "SCHEMA", "FUNCTION", "PROCEDURE", "TRIGGER", "SEQUENCE", "EVENT", "USER", "ROLE", "TYPE",
        "EXTENSION",
    ];
    match lead.as_str() {
        "CREATE" | "ALTER" | "DROP" => {
            // 跳过 OR REPLACE / TEMPORARY / UNIQUE 等修饰词，找到对象类型。
            let mut at = 1;
            while at < words.len().min(8) {
                let word = upper(at);
                if KINDS.contains(&word.as_str()) {
                    return (format!("{lead} {word}"), object_at(at + 1));
                }
                at += 1;
            }
            (lead, None)
        }
        "INSERT" | "REPLACE" => (lead, object_at(if upper(1) == "INTO" { 2 } else { 1 })),
        "UPDATE" => (lead, object_at(1)),
        "DELETE" => (lead, object_at(if upper(1) == "FROM" { 2 } else { 1 })),
        "TRUNCATE" => (lead, object_at(if upper(1) == "TABLE" { 2 } else { 1 })),
        "CALL" | "EXEC" | "EXECUTE" => (lead, object_at(1)),
        "RENAME" => (format!("{lead} {}", upper(1)), object_at(2)),
        _ => (lead, None),
    }
}

/// 摘要卡片的一行：语句类型 · 对象 · 影响行数 · 耗时。
pub fn outcome_summary_line(locale: Locale, result: &desk::StatementView) -> String {
    let (kind, object) = statement_summary(&result.sql);
    let mut parts: Vec<String> = Vec::new();
    if !kind.is_empty() {
        parts.push(kind);
    }
    if let Some(object) = object {
        parts.push(object);
    }
    if let Some(affected) = result.affected {
        let count = crate::app::views::grid::group_digits(affected as i64);
        parts.push(i18n::fill(&i18n::text(locale, "query.log.affected"), &[("count", &count)]));
    }
    if let Some(ms) = result.elapsed_ms {
        parts.push(elapsed_label(ms));
    }
    parts.join(" · ")
}

/// 完整 SQL 默认折叠成一行（首行，过长截断）；点击展开 / 收起。
fn collapsible_sql(result: &desk::StatementView, expanded: bool, locale: Locale, mono: &SharedString, p: &Palette, entity: &Entity<QueryPane>) -> AnyElement {
    let first = result.sql.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
    let multi = result.sql.trim().lines().count() > 1 || first.chars().count() > 120;
    let toggle_label = if expanded { i18n::text(locale, "query.outcome.hideSql") } else { i18n::text(locale, "query.outcome.showSql") };
    let head = div()
        .id("query-statement-sql-toggle")
        .test_support()
        .role(gpui_kit::Role::Button)
        .aria_label(SharedString::from(toggle_label.clone()))
        .aria_expanded(expanded)
        .flex()
        .items_center()
        .gap(px(Space::SM))
        .min_w_0()
        .cursor_pointer()
        .text_size(px(TypeScale::SM))
        .text_color(p.text_muted)
        .hover(|style| style.text_color(p.text))
        .child(kit::icon(if expanded { IconName::ChevronDown } else { IconName::ChevronRight }, 13., p.text_faint))
        .child(SharedString::from(toggle_label))
        .when(!expanded, |this| {
            this.child(
                div()
                    .id("query-statement-sql-line")
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(mono.clone())
                    .text_color(p.text_faint)
                    .child(SharedString::from(if multi { format!("{first} …") } else { first.to_owned() })),
            )
        })
        .on_click(pane_act("toggle-outcome-sql", entity));
    div()
        .flex()
        .flex_col()
        .gap(px(Space::SM))
        .min_w_0()
        .child(head)
        .when(expanded, |this| this.child(sql_block("query-statement-sql", result.sql.clone(), mono, p)))
        .into_any_element()
}

/// 结果语句卡里的完整诊断块：共用 [diagnostic] 的元信息、原文与动作，附语句/结果集身份与实际 SQL。
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn statement_diagnostic_card(
    info: &crate::error_info::ErrorInfo,
    result: &desk::StatementView,
    statement: Option<usize>,
    page: Option<usize>,
    pinned: Option<u64>,
    logical_total: usize,
    draft_matches: bool,
    locale: Locale,
    mono: &SharedString,
    p: &Palette,
    metrics: Metrics,
    entity: &Entity<QueryPane>,
    focus: &gpui_kit::FocusHandle,
) -> AnyElement {
    let failed = result.state() == StatementState::Error;
    let locatable = draft_matches && error_mark_locatable(result);
    let accent = p.accent;
    let card = div()
        .id("query-diagnostic-card")
        .test_support()
        .role(gpui_kit::Role::Group)
        .aria_label(SharedString::from(diagnostic::summary(locale, info)))
        .track_focus(focus)
        .tab_index(0)
        .focus_visible(move |style| style.border_color(accent))
        .flex()
        .flex_col()
        .gap(px(Space::MD))
        .p(px(Space::LG))
        .rounded(px(Radius::PANEL))
        .border_1()
        .border_color(if failed { p.danger } else { p.line_soft })
        .bg(p.surface)
        .min_w_0();
    let identity = (logical_total > 1 || result.result_set.is_some_and(|(_, total)| total > 1))
        .then(|| diagnostic::statement_identity(locale, statement, result.result_set));
    card.when_some(identity, |this, identity| this.child(kit::eyebrow(SharedString::from(identity), p)))
        .child(diagnostic::render_body(
            info,
            page,
            pinned,
            locatable,
            draft_matches,
            "query-error-message",
            "query-diagnostic-meta",
            "query-error-jump-panel",
            "query-error-copy",
            "query-error",
            locale,
            p,
            metrics,
            entity,
        ))
        .child(statement_sql_block(result, failed, locale, mono, p))
        .into_any_element()
}

/// 这条失败语句在当前草稿里是否有可定位范围（引擎位置或整条语句范围；不伪造精确位置）。
pub(super) fn error_mark_locatable(result: &desk::StatementView) -> bool {
    match result.error_mark {
        Some(ErrorMark::Offset(_) | ErrorMark::Line(_)) => result.range.is_some(),
        Some(ErrorMark::Statement) => result.range.is_some(),
        None => result.error_at.is_some() && result.range.is_some(),
    }
}

/// 没有结果列的语句（DDL/DML/失败/跳过）：状态图标、说明、语句文本，失败时可以定位。
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn statement_outcome(
    result: &desk::StatementView,
    progress: Progress,
    note: &str,
    locale: Locale,
    mono: &SharedString,
    p: &Palette,
    metrics: Metrics,
    entity: &Entity<QueryPane>,
    spinner: Option<AnyElement>,
    sql_expanded: bool,
    diagnostic: Option<&crate::error_info::ErrorInfo>,
    statement: Option<usize>,
    page: Option<usize>,
    pinned: Option<u64>,
    logical_total: usize,
    draft_matches: bool,
    focus: &gpui_kit::FocusHandle,
) -> AnyElement {
    if progress != Progress::Done {
        // 执行中：正在跑的这一条转圈，排在后面的写“等待执行”，都不能画成成功的对勾。
        let (text, indicator) = match progress {
            Progress::Running => (
                i18n::text(locale, "query.status.running"),
                spinner.unwrap_or_else(|| kit::icon(IconName::Clock, 16., p.accent).into_any_element()),
            ),
            _ => (i18n::text(locale, "query.status.queued"), kit::icon(IconName::Clock, 16., p.text_faint).into_any_element()),
        };
        return div()
            .id("query-statement-outcome")
            .test_support()
            .flex_1()
            .p(px(Space::XL))
            .flex()
            .flex_col()
            .gap(px(Space::LG))
            .child(
                div()
                    .id("query-statement-progress")
                    .test_support()
                    .aria_label(SharedString::from(text.clone()))
                    .flex()
                    .items_center()
                    .gap(px(Space::MD))
                    .text_size(px(TypeScale::MD))
                    .text_color(p.text_muted)
                    .child(indicator)
                    .child(SharedString::from(text)),
            )
            .child(statement_sql_block(result, false, locale, mono, p))
            .into_any_element();
    }
    let state = result.state();
    let failed = state == StatementState::Error;
    let skipped = state == StatementState::Skipped;
    let cancelled = state == StatementState::Cancelled;
    let unknown = state.is_unknown();
    let succeeded = state == StatementState::Ok;
    let color = if failed { p.danger } else if skipped || cancelled || unknown || !succeeded { p.warn } else { p.ok };
    // 面板说明只在失败、取消的语句没有原文时补位；成功卡片只写驱动回的原文，不拼接面板上的临时说明。
    let message = if result.message.is_empty() && (failed || cancelled) { note.to_owned() } else { statement_message(locale, &result.status, &result.message) };
    let message = if message.is_empty() {
        if unknown { i18n::text(locale, "query.log.unknown") } else { result.status.clone() }
    } else {
        message
    };
    // 成功语句的标题统一为“执行成功”，影响行数跟在后面；驱动只回了 ok 之类的原文时不再照搬。
    let message = if !succeeded {
        message
    } else {
        let mut parts = vec![i18n::text(locale, "query.log.ok")];
        if let Some(affected) = result.affected {
            let count = crate::app::views::grid::group_digits(affected as i64);
            parts.push(i18n::fill(&i18n::text(locale, "query.log.affected"), &[("count", &count)]));
        }
        let raw = message.trim();
        if !raw.is_empty() && !raw.eq_ignore_ascii_case("ok") && raw != result.status {
            parts.push(raw.to_owned());
        }
        parts.join(" · ")
    };
    if succeeded {
        // 成功：摘要卡片（语句类型 · 对象 · 影响行数 · 耗时），完整 SQL 默认折叠。
        let summary = outcome_summary_line(locale, result);
        let identity = (logical_total > 1 || result.result_set.is_some_and(|(_, total)| total > 1))
            .then(|| diagnostic::statement_identity(locale, statement, result.result_set));
        return div()
            .id("query-statement-outcome")
            .test_support()
            .flex_1()
            .p(px(Space::XL))
            .flex()
            .flex_col()
            .gap(px(Space::LG))
            .child(
                div()
                    .id("query-outcome-card")
                    .test_support()
                    .flex()
                    .flex_col()
                    .gap(px(Space::MD))
                    .p(px(Space::LG))
                    .rounded(px(Radius::PANEL))
                    .border_1()
                    .border_color(p.line_soft)
                    .bg(p.surface)
                    .min_w_0()
                    .when_some(identity, |this, identity| this.child(kit::eyebrow(SharedString::from(identity), p)))
                    .child(
                        div()
                            .id("query-error-message")
                            .test_support()
                            .aria_label(SharedString::from(message.clone()))
                            .flex()
                            .items_center()
                            .gap(px(Space::MD))
                            .text_size(px(TypeScale::MD))
                            .text_color(color)
                            .child(kit::icon(IconName::CircleCheck, 16., p.ok))
                            .child(SharedString::from(message)),
                    )
                    .when(!summary.is_empty(), |this| {
                        this.child(
                            div()
                                .id("query-outcome-summary")
                                .test_support()
                                .aria_label(SharedString::from(summary.clone()))
                                .min_w_0()
                                .truncate()
                                .text_size(px(TypeScale::SM))
                                .text_color(p.text)
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .child(SharedString::from(summary)),
                        )
                    })
                    .child(collapsible_sql(result, sql_expanded, locale, mono, p, entity)),
            )
            .into_any_element();
    }
    if let Some(info) = diagnostic {
        let note_child = (!note.is_empty() && info.raw_message.trim().is_empty()).then(|| {
            div()
                .id("query-error-note")
                .test_support()
                .text_size(px(TypeScale::SM))
                .text_color(p.warn)
                .child(SharedString::from(note.to_owned()))
        });
        return div()
            .id("query-statement-outcome")
            .test_support()
            .flex_1()
            .p(px(Space::XL))
            .flex()
            .flex_col()
            .gap(px(Space::LG))
            .child(
                div().flex().flex_col().gap(px(Space::SM)).min_w_0().child(statement_diagnostic_card(
                    info,
                    result,
                    statement,
                    page,
                    pinned,
                    logical_total,
                    draft_matches,
                    locale,
                    mono,
                    p,
                    metrics,
                    entity,
                    focus,
                )),
            )
            .children(note_child)
            .into_any_element();
    }
    let icon = if failed {
        kit::icon(IconName::CircleAlert, 16., p.danger).into_any_element()
    } else if skipped || cancelled {
        kit::icon(IconName::Ban, 16., p.warn).into_any_element()
    } else {
        kit::icon(IconName::CircleAlert, 16., p.warn).into_any_element()
    };
    div()
        .id("query-statement-outcome")
        .test_support()
        .flex_1()
        .p(px(Space::XL))
        .flex()
        .flex_col()
        .gap(px(Space::LG))
        .child(
            div()
                .id("query-error-message")
                .test_support()
                .aria_label(SharedString::from(message.clone()))
                .flex()
                .items_center()
                .gap(px(Space::MD))
                .text_size(px(TypeScale::MD))
                .text_color(color)
                .child(icon)
                .child(SharedString::from(message)),
        )
        .child(statement_sql_block(result, failed, locale, mono, p))
        .into_any_element()
}

fn pane_act(id: &'static str, entity: &Entity<QueryPane>) -> impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static {
    let entity = entity.clone();
    move |_, _, cx| {
        entity.update(cx, |pane, cx| pane.command(id, cx));
    }
}

impl QueryPane {
    fn variable_input(&mut self, key: &str, value: &str, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some((state, last, _)) = self.variable_inputs.get_mut(key) {
            let state = state.clone();
            kit::sync_text(&state, last, value, window, cx);
            return state;
        }
        let initial = SharedString::from(value.to_owned());
        let state = cx.new(|cx| InputState::new(window, cx).default_value(initial));
        let owned = key.to_owned();
        let subscription = cx.subscribe(&state, move |this, state, event: &InputEvent, cx| {
            match event {
                InputEvent::Change => {
                    let text = state.read(cx).value().to_string();
                    this.variable_values.insert(owned.clone(), text);
                }
                InputEvent::PressEnter { .. } => this.command("confirm-variables", cx),
                _ => {}
            }
        });
        self.variable_inputs.insert(key.to_owned(), (state.clone(), value.to_owned(), subscription));
        state
    }

    /// 结果表格上的右键：外壳据此打开表格菜单而不是编辑器菜单。
    /// 结果网格的右键现场事实。
    pub fn grid_menu_facts(&self, cx: &App) -> crate::app::views::grid::GridMenuFacts {
        self.grid.read(cx).menu_facts()
    }

    /// 结果网格的单元格右键出口（与表数据页同一个外壳菜单）。
    pub fn set_grid_menu_sink(&mut self, sink: crate::app::views::grid::MenuSink, cx: &mut Context<Self>) {
        self.grid.update(cx, |grid, _| grid.set_menu_sink(sink));
    }

    pub fn take_grid_menu_request(&mut self) -> bool {
        std::mem::take(&mut self.grid_menu_requested)
    }

    /// 结果区（页签头、消息页、语句状态）收到过右键：外壳打开结果区菜单。
    pub fn take_results_menu_request(&mut self) -> bool {
        std::mem::take(&mut self.results_menu_requested)
    }

    /// 活动标签的结果区布局；没有活动标签时是普通布局。
    pub fn result_layout(&self) -> ResultLayout {
        self.desk.active_id().and_then(|id| self.result_layout.get(id)).copied().unwrap_or_default()
    }

    fn set_result_layout(&mut self, layout: ResultLayout) {
        let Some(id) = self.desk.active_id().map(str::to_owned) else { return };
        if layout == ResultLayout::Normal {
            self.result_layout.remove(&id);
        } else {
            self.result_layout.insert(id, layout);
        }
    }

    /// 收起的标签开始执行时回到普通布局；全屏与普通布局不变。
    fn expand_collapsed(&mut self, tab: &str) {
        if self.result_layout.get(tab) == Some(&ResultLayout::Collapsed) {
            self.result_layout.remove(tab);
        }
    }

    /// 活动标签有可看的结果（当前结果或固定结果）：全屏按钮据此启用。
    pub fn has_result_content(&self) -> bool {
        !self.desk.results().is_empty() || !self.desk.pinned().is_empty()
    }

    /// 结果区菜单要用的现场事实。
    pub fn results_menu_facts(&self) -> ResultsMenuFacts {
        ResultsMenuFacts {
            has_result: self.has_result_content(),
            layout: self.result_layout(),
            has_sql: self.result_sql().is_some(),
            has_messages: !self.desk.log().is_empty(),
        }
    }

    /// 结果区“复制 SQL”复制的语句：正在看的结果对应的那条；没有结果时为 None。
    fn result_sql(&self) -> Option<String> {
        self.desk.shown_result().map(|result| result.sql.trim().to_owned()).filter(|sql| !sql.is_empty())
    }

    /// 消息页全文：每条记录一行说明，下一行是完整语句。
    fn messages_text(&self) -> String {
        self.desk
            .log()
            .iter()
            .map(|entry| {
                let sql = entry.sql.trim();
                if sql.is_empty() { log::entry_text(self.locale, entry) } else { format!("{}\n{sql}", log::entry_text(self.locale, entry)) }
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// 结果区的全屏、收起、关闭（隐藏结果区，结果保留）与复制。布局只改活动标签自己的那一份。
    fn result_command(&mut self, id: &str, cx: &mut Context<Self>) {
        let layout = self.result_layout();
        match id {
            "result-maximize" => {
                if layout == ResultLayout::Maximized {
                    self.set_result_layout(ResultLayout::Normal);
                } else if self.has_result_content() {
                    self.set_result_layout(ResultLayout::Maximized);
                }
            }
            "result-collapse" => {
                let next = if layout == ResultLayout::Collapsed { ResultLayout::Normal } else { ResultLayout::Collapsed };
                self.set_result_layout(next);
            }
            "result-restore" => self.set_result_layout(ResultLayout::Normal),
            // 关闭结果只把结果区让给编辑器：结果原样保留，收起细栏的“展开”或下一次运行把它们带回来。
            "result-close" => {
                if self.has_result_content() {
                    self.set_result_layout(ResultLayout::Collapsed);
                }
            }
            "result-copy-sql" | "result-copy-messages" => {
                let text = if id == "result-copy-sql" { self.result_sql().unwrap_or_default() } else { self.messages_text() };
                if !text.is_empty() {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
                    self.desk.set_active_note(&i18n::text(self.locale, "query.results.menu.copied"));
                }
            }
            _ => {}
        }
    }

    /// Esc：结果区全屏时退出全屏。返回 true 表示这次 Esc 已被处理。
    pub fn handle_escape(&mut self, cx: &mut Context<Self>) -> bool {
        if self.result_layout() != ResultLayout::Maximized || self.grid.read(cx).editing() {
            return false;
        }
        self.set_result_layout(ResultLayout::Normal);
        cx.notify();
        true
    }
}

/// 非查询工作项激活时的统一说明。
pub const NOT_ACTIVE_QUERY: &str = "当前工作项不是查询标签；切回查询标签后再执行、格式化或取消。";

/// 会真正发出执行请求的命令：工具条「运行」、更多菜单的当前语句/整条脚本、大纲里的单条执行。
/// 这些命令在面板和外壳之间只有一份按需连接判断。
pub fn runs_query(id: &str) -> bool {
    matches!(id, "execute-query" | "run-selection" | "run-current" | "run-script") || id.starts_with("outline-run:")
}

/// 补全、格式化、执行范围、计划、变量、取消和多语句结果都只作用于当前查询工作项。
/// 外壳和查询页共用这份清单，避免只挡住其中一层。
pub fn requires_active_query(id: &str) -> bool {
    matches!(
        id,
        "execute-query"
            | "run-selection"
            | "run-current"
            | "run-script"
            | "request-cancel"
            | "format"
            | "autocomplete"
            | "explain"
            | "explain-analyze"
            | "expand-star"
            | "confirm-variables"
            | "cancel-variables"
            | "save-sql-file"
            | "save-query"
            | "pin-result"
            | "toggle-side"
            | "jump-error"
            | "clear-error-marks"
            | "jump-format-error"
            | "copy-error"
    ) || id.starts_with("statement:")
        || id.starts_with("outline:")
        || id.starts_with("query-view:")
        || id.starts_with("unpin:")
        || id.starts_with("log:")
        || id.starts_with("side-mode:")
        || id.starts_with("database:")
        || id.starts_with("bind-connection:")
}

/// 目录里一个对象的完整目标；对象动作、工作项和覆盖层都从这里取连接/库/模式/对象。
pub fn object_target(object: &TreeObject, environment: &str) -> ObjectTarget {
    ObjectTarget::new(
        object.connection_id.clone(),
        object.connection_name.clone(),
        object.database.clone(),
        object.schema.clone(),
        object.name.clone(),
        object.engine.clone(),
        environment,
    )
}

pub fn object_spec(object: &TreeObject, environment: &str) -> String {
    object_target(object, environment).spec()
}

fn target_of(tab: &TabSnap) -> Option<Target> {
    let connection_id = tab.connection_id.clone()?;
    Some(Target {
        connection_id,
        connection_name: tab.connection_name.clone().unwrap_or_default(),
        database: tab.database.clone().unwrap_or_default(),
        engine: tab.engine.clone().unwrap_or_default(),
        schema: String::new(),
        environment: String::new(),
        server_version: None,
    })
}

fn runtime() -> &'static tokio::runtime::Runtime {
    // 与连接建立、SSH 转发和目录读取共用单一 Tokio I/O 反应器，避免跨运行时死锁或悬挂。
    crate::app::shell::jobs::runtime()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::test::TestWindowExt;

    #[test]
    fn pending_object_read_never_expires_while_waiting_for_capacity() {
        let (handle, _) = futures::future::AbortHandle::new_pair();
        let pending = ObjectRead::Pending(handle.clone());
        assert!(pending.blocks_retry());
        pending.abort();
        assert!(handle.is_aborted());
        assert!(!ObjectRead::Failed(std::time::Instant::now() - std::time::Duration::from_secs(31)).blocks_retry());
        assert!(ObjectRead::Failed(std::time::Instant::now()).blocks_retry());
    }

    /// 没执行到的语句：执行层写的是中文说明，界面按当前语言只显示状态词；其它说明（数据库错误）原样保留。
    #[test]
    fn skipped_statements_read_in_the_ui_language() {
        assert_eq!(statement_message(Locale::En, "skipped", "未执行"), "Skipped");
        assert_eq!(statement_message(Locale::ZhCn, "skipped", "未执行"), "未执行");
        assert_eq!(statement_message(Locale::En, "error", "no such table: x"), "no such table: x");
        assert_eq!(statement_message(Locale::En, "unknown", ""), "Unknown");
        assert_eq!(statement_message(Locale::En, "weird-status", ""), "Unknown", "unrecognized status never renders as success");
        let entry = crate::query::desk::LogEntry {
            statement: Some(2),
            result_set: None,
            page: Some(2),
            sql: "select 3".to_owned(),
            sent_sql: None,
            rewrite: None,
            status: "skipped".to_owned(),
            rows: None,
            affected: None,
            elapsed_ms: None,
            message: "未执行".to_owned(),
        };
        let en = log::entry_text(Locale::En, &entry);
        assert!(!en.chars().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch)), "{en}");
        assert!(en.starts_with("Skipped"), "{en}");
    }

    #[test]
    fn column_text_includes_primary_foreign_key_nullability_and_comment() {
        let mut column = crate::query::assist::ColumnMeta::named("customer_id");
        column.type_name = "INTEGER".to_owned();
        column.nullable = Some(true);
        column.comment = "客户".to_owned();
        column.foreign_key = true;
        let text = side::column_text(Locale::ZhCn, &column);
        assert!(text.contains("customer_id") && text.contains("INTEGER"), "{text}");
        assert!(text.contains(&i18n::text(Locale::ZhCn, "query.side.foreign")), "{text}");
        assert!(text.contains(&i18n::text(Locale::ZhCn, "query.side.nullable")), "{text}");
        assert!(text.contains("客户"), "{text}");
        column.primary = true;
        column.foreign_key = false;
        column.nullable = Some(false);
        let text = side::column_text(Locale::En, &column);
        assert!(text.contains("Primary key") && text.contains("not null"), "{text}");
    }

    fn sheet(sql: &str, truncated: bool, status: &str) -> desk::StatementView {
        desk::StatementView {
            sql: sql.to_owned(),
            sent_sql: None,
            rewrite: None,
            rewrite_anchor: None,
            status: status.to_owned(),
            message: String::new(),
            columns: vec!["id".to_owned()],
            rows: vec![vec![Some("1".to_owned())]],
            truncated,
            affected: None,
            elapsed_ms: None,
            error_at: None,
            error_code: None,
            error: None,
            range: None,
            error_mark: None,
            result_set: None,
        }
    }

    /// 执行中：已经发布过行的语句有结果可看；第一条还没结果的语句在跑，后面的排队；执行结束后都不算进行中。
    #[test]
    fn statement_progress_uses_explicit_statement_state() {
        let results = [
            sheet("select 1", false, "ok"),
            sheet("select pg_sleep(4)", false, "running"),
            sheet("select 3", false, "pending"),
        ];
        let progress = results.iter().map(|view| statement_progress(view, true)).collect::<Vec<_>>();
        assert_eq!(progress, vec![Progress::Done, Progress::Running, Progress::Queued]);
        assert_eq!(statement_progress(&results[2], true), Progress::Queued);
        assert_eq!(statement_progress(&results[2], false), Progress::Done);
        // 第一条仍标记为 pending 时也不能被推断成正在执行。
        let queued_only = [sheet("select pg_sleep(4)", false, "pending"), sheet("select 3", false, "pending")];
        assert_eq!(
            queued_only.iter().map(|view| statement_progress(view, true)).collect::<Vec<_>>(),
            vec![Progress::Queued, Progress::Queued]
        );
    }

    #[test]
    fn running_time_reads_in_tenths_then_minutes() {
        assert_eq!(running_label(std::time::Duration::from_millis(3_420)), "3.4 s");
        assert_eq!(running_label(std::time::Duration::from_millis(59_940)), "59.9 s");
        assert_eq!(running_label(std::time::Duration::from_secs(125)), "2m 05s");
    }

    #[test]
    fn row_count_wraps_the_result_statement_without_its_trailing_semicolon() {
        assert_eq!(count_sql("SELECT * FROM item;  "), "SELECT COUNT(*) FROM (\nSELECT * FROM item\n) rillsql_count");
        // 结尾的行注释不能吞掉右括号：语句另起一行包进子查询。
        assert!(count_sql("select 1 -- note").ends_with("-- note\n) rillsql_count"));
    }

    #[test]
    fn load_more_only_offered_for_a_truncated_single_readonly_statement() {
        assert_eq!(
            load_more_plan(&[sheet("SELECT * FROM item", true, "ok")], 100),
            Some(("SELECT * FROM item".to_owned(), 101)),
            "被截断的 SELECT 可以继续读"
        );
        assert_eq!(load_more_plan(&[sheet("SELECT * FROM item", false, "ok")], 100), None, "没有截断就没有下一页");
        assert_eq!(load_more_plan(&[sheet("DELETE FROM item", true, "ok")], 100), None, "写语句不能因为加载更多被重放");
        assert_eq!(
            load_more_plan(&[sheet("SELECT 1", true, "ok"), sheet("SELECT 2", true, "ok")], 100),
            None,
            "多语句结果不提供整批重放"
        );
        assert_eq!(load_more_plan(&[sheet("SELECT * FROM item", true, "error")], 100), None, "失败结果不提供加载更多");
    }

    #[test]
    fn load_more_is_only_offered_on_the_target_the_results_came_from() {
        let target = |connection: &str, database: &str| desk::Target {
            connection_id: connection.to_owned(),
            connection_name: connection.to_owned(),
            database: database.to_owned(),
            engine: "sqlite".to_owned(),
            schema: String::new(),
            environment: String::new(),
            server_version: None,
        };
        assert!(load_more_targets_match(Some(&target("a", "main")), Some(&target("a", "main"))));
        assert!(!load_more_targets_match(Some(&target("a", "main")), Some(&target("a", "other"))), "换库后不在新库续读旧结果");
        assert!(!load_more_targets_match(Some(&target("a", "main")), Some(&target("b", "main"))), "换连接后不续读");
        assert!(!load_more_targets_match(Some(&target("a", "main")), None), "标签已解绑不续读");
        assert!(load_more_targets_match(None, Some(&target("a", "main"))));
    }
    use gpui_kit::{Point, TestAppContext, WindowBounds, WindowOptions, px, size};

    #[tokio::test]
    async fn snapshot_stream_is_bounded_and_releases_finished_and_abandoned_runs() {
        use crate::query::commands::{start_run, StartRequest};
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!("rillsql-stream-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("items.sqlite");
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true)).await.unwrap();
        sqlx::query("CREATE TABLE runs (id INTEGER PRIMARY KEY)").execute(&pool).await.unwrap();
        let service = Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")));
        service.open_sqlite_for_test("notes", "Notes", &database).await.unwrap();
        // 打开会话时记下服务器版本，执行计划按它选格式。
        assert!(service.server_version("notes").is_some_and(|version| version.starts_with('3')), "{:?}", service.server_version("notes"));
        assert_eq!(service.server_version("missing"), None);
        let query = crate::query::QueryState::from_config_path(&dir.join("connections.sqlite"));
        for index in 0..6 {
            let started = start_run(&service, &query, StartRequest {
                connection_id: "notes".into(), connection_name: "Notes".into(), database: "main".into(), engine: "sqlite".into(),
                sql: format!("INSERT INTO runs VALUES ({index}); WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<1000) SELECT n FROM seq"),
                limit: 1000, timeout_ms: None,
            }).await.unwrap();
            let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
            let state = query.clone();
            let polls = Arc::new(AtomicU32::new(0));
            let count = Arc::clone(&polls);
            let task = tokio::spawn(async move { forward_run_snapshots(&state, started, sender, &count).await });
            // 不消费时通道不会积累完整结果集，也不会继续发起下一次读取。
            tokio::time::timeout(Duration::from_secs(5), async {
                while receiver.is_empty() { tokio::task::yield_now().await; }
            }).await.unwrap();
            assert_eq!(receiver.len(), 1);
            assert_eq!(receiver.max_capacity(), 1);
            assert!(polls.load(Ordering::Relaxed) <= 1);
            if index % 2 == 0 {
                let mut last_rows = 0;
                loop {
                    let run = tokio::time::timeout(Duration::from_secs(5), receiver.recv()).await.unwrap().unwrap().unwrap();
                    let rows = run.statements.last().map(|item| item.rows.len()).unwrap_or(0);
                    assert!(rows >= last_rows, "快照按产生顺序到达");
                    last_rows = rows;
                    if !desk::run_pending(&run.status) {
                        assert_eq!(run.status, "done");
                        assert_eq!(last_rows, 1000);
                        assert_eq!(query.retained_run_count(), 1, "接收端处理终态前仍保留取消定位");
                        break;
                    }
                }
            }
            // 奇数轮模拟视图在读取途中消失；已发起的写操作不能重放。
            drop(receiver);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            assert_eq!(query.retained_run_count(), 0, "完成或视图消失后不得保留结果行");
        }
        let writes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs").fetch_one(&pool).await.unwrap();
        assert_eq!(writes, 6, "每次请求的写语句恰好执行一次");
        pool.close().await;
        service.disconnect("notes");
        drop(query);
        drop(service);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn open(cx: &mut TestAppContext) -> (gpui_kit::AnyWindowHandle, Entity<QueryPane>) {
        open_sized(cx, 1100., 720.)
    }

    /// 指定窗口尺寸的查询工作台，供 1360/900/640 三档宽度验证使用。
    fn open_sized(cx: &mut TestAppContext, width: f32, height: f32) -> (gpui_kit::AnyWindowHandle, Entity<QueryPane>) {
        let dir = std::env::temp_dir().join(format!("rillsql-pane-{}", uuid::Uuid::new_v4()));
        open_in(cx, &dir, width, height)
    }

    /// 在指定数据目录打开查询工作台：同一目录的两个面板共用磁盘上的界面偏好。
    fn open_in(cx: &mut TestAppContext, dir: &std::path::Path, width: f32, height: f32) -> (gpui_kit::AnyWindowHandle, Entity<QueryPane>) {
        std::fs::create_dir_all(dir).unwrap();
        let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
        cx.update(gpui_kit::init);
        cx.update(|cx| {
            let bounds = gpui_kit::Bounds {
                origin: Point::default(),
                size: size(px(width), px(height)),
            };
            let (window, pane) = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                |window, cx| cx.new(|cx| QueryPane::new(services, window, cx)),
            )
            .expect("query pane");
            (window, pane)
        })
    }

    #[gpui_kit::test]
    fn editor_and_grid_keep_drafts_and_show_results(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            let snap = TabSnap {
                id: "query-1".to_owned(),
                draft: String::new(),
                connection_id: Some("notes".to_owned()),
                connection_name: Some("笔记".to_owned()),
                database: Some("main".to_owned()),
                engine: Some("sqlite".to_owned()),
            };
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&snap), Some("query-1"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            let loaded = TabSnap { draft: "SELECT loaded".to_owned(), ..snap.clone() };
            pane.update(cx, |pane, cx| {
                let effect = pane.sync(std::slice::from_ref(&loaded), Some("query-1"), Locale::En, window, cx);
                assert!(effect.running.is_empty());
                assert!(!pane.executed());
            });
            window.render_frame(cx);
            let text = pane.update(cx, |pane, cx| pane.editors.get("query-1").unwrap().read(cx).value(cx));
            assert!(text.contains("SELECT loaded"), "{text}");
            assert!(!pane.read(cx).executed());
            pane.update(cx, |pane, _| pane.pending_text = Some("select   1".to_owned()));
            window.render_frame(cx);
            pane.update(cx, |pane, cx| pane.command("format", cx));
            window.render_frame(cx);
            let formatted = pane.update(cx, |pane, cx| pane.editors.get("query-1").unwrap().read(cx).value(cx));
            assert!(formatted.starts_with("SELECT"), "{formatted}");
            pane.update(cx, |pane, _| pane.pending_text = Some("select 'abc".to_owned()));
            window.render_frame(cx);
            pane.update(cx, |pane, cx| pane.command("format", cx));
            window.render_frame(cx);
            let kept = pane.update(cx, |pane, cx| pane.editors.get("query-1").unwrap().read(cx).value(cx));
            assert_eq!(kept, "select 'abc");
            pane.update(cx, |pane, cx| {
                pane.show_sheet(vec!["label".to_owned()], vec![vec!["真实".to_owned()]], cx);
            });
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(pane.read(cx).cell(0, 0, cx), "真实");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn query_result_keeps_the_connection_environment(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            let snap = TabSnap {
                id: "q".to_owned(),
                draft: "select 1".to_owned(),
                connection_id: Some("notes".to_owned()),
                connection_name: Some("笔记".to_owned()),
                database: Some("main".to_owned()),
                engine: Some("sqlite".to_owned()),
            };
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&snap), Some("q"), Locale::ZhCn, window, cx);
                pane.remember_environments(vec![("notes".to_owned(), "dev".to_owned())]);
                pane.show_sheet(vec!["label".to_owned()], vec![vec!["真实".to_owned()]], cx);
            });
            window.render_frame(cx);
            let banner = pane.read(cx).grid_banner(cx);
            assert!(banner.contains("dev"), "{banner}");
            assert!(banner.contains("笔记"), "{banner}");
            assert_eq!(pane.read(cx).cell(0, 0, cx), "真实");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn workbench_opens_a_table_and_runs_a_real_select(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let dir = std::env::temp_dir().join(format!("rillsql-query-ui-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("items.sqlite");
        let config_dir = dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        runtime().spawn(async move {
            let setup = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
                .await
                .unwrap();
            sqlx::query("CREATE TABLE item (id INTEGER PRIMARY KEY, label TEXT)").execute(&setup).await.unwrap();
            sqlx::query("INSERT INTO item (id, label) VALUES (1, '真实')").execute(&setup).await.unwrap();
            setup.close().await;
            let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(config_dir.join("connections.sqlite")))));
            services.connections.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
            let _ = tx.send(services);
        });
        let services = rx.recv_timeout(std::time::Duration::from_secs(120)).expect("sqlite setup");
        cx.update(gpui_kit::init);
        let (window, view) = cx.update(|cx| {
            let bounds = gpui_kit::Bounds { origin: Point::default(), size: size(px(1100.), px(720.)) };
            let (window, view) = gpui_kit::open_window(
                WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
                cx,
                |window, cx| cx.new(|cx| crate::app::shell::Workbench::with_services(window, cx, services, false)),
            )
            .expect("workbench");
            (window, view)
        });
        cx.update_window(window, |_, _, cx| {
            view.update(cx, |view, cx| view.perform("refresh-tree", cx));
        })
        .unwrap();
        let saw_item = wait_for_tokio(cx, window, std::time::Duration::from_secs(30), |cx| {
            cx.update(|cx| view.read(cx).query_has_object("item", cx))
        });
        assert!(saw_item, "对象树没有列出 item：{}", cx.update(|cx| view.read(cx).query_note(cx)));
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| view.perform("object:notes|笔记|main||item|sqlite|", cx));
            window.render_frame(cx);
            view.update(cx, |view, cx| {
                let tab = view.model.active_tab().expect("bound query").clone();
                assert_eq!(tab.connection_id.as_deref(), Some("notes"));
                assert_eq!(tab.database.as_deref(), Some("main"));
                assert!(tab.draft.contains("item"), "{}", tab.draft);
                assert!(!tab.running);
                assert!(!view.query_executed(cx));
                view.perform("execute-query", cx);
                assert!(view.model.active_tab().unwrap().running, "执行没有标成运行中");
            });
        })
        .unwrap();
        let landed = wait_for_tokio(cx, window, std::time::Duration::from_secs(30), |cx| {
            cx.update(|cx| {
                let view = view.read(cx);
                // 第一批结果可能先于终态到达；已执行记录只在运行结束后写入。
                view.query_cell(0, 1, cx) == "真实" && view.model.active_tab().is_some_and(|tab| !tab.running)
            })
        });
        let note = cx.update(|cx| view.read(cx).query_note(cx));
        assert!(landed, "真实 SELECT 没有回到结果表：{note}");
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            view.update(cx, |view, _| {
                let tab = view.model.active_tab().expect("bound query").clone();
                assert_eq!(tab.last_executed_sql.as_deref(), Some(tab.draft.as_str()), "执行过的 SQL 没有记到标签上");
                assert!(view.model.allow_system_close(), "执行过的查询仍被当成未执行草稿，关闭按钮会被拦下");
            });
        })
        .unwrap();
        let runs = cx.update(|cx| view.read(cx).query_runs(cx));
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.model.tabs[0].draft = "SELECT 'only-draft'".into();
                view.settle(cx);
            });
            window.render_frame(cx);
            view.update(cx, |view, cx| {
                assert!(!view.query_executed(cx));
                assert_eq!(view.query_runs(cx), runs);
                assert_eq!(view.query_draft(cx), "SELECT 'only-draft'");
            });
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 目录和查询结果在 tokio 上完成，再从工作线程排回这个测试调度器。
    /// 固定次数的 `run_until_parked` 会在队列仍空时返回。
    fn wait_for_tokio(
        cx: &mut TestAppContext,
        window: gpui_kit::AnyWindowHandle,
        timeout: std::time::Duration,
        mut ready: impl FnMut(&mut TestAppContext) -> bool,
    ) -> bool {
        let started = std::time::Instant::now();
        loop {
            cx.run_until_parked();
            cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
            if ready(cx) {
                return true;
            }
            if started.elapsed() >= timeout {
                return false;
            }
            std::thread::park_timeout(std::time::Duration::from_millis(25));
        }
    }

    fn bound(id: &str, draft: &str) -> TabSnap {
        TabSnap {
            id: id.to_owned(),
            draft: draft.to_owned(),
            connection_id: Some("notes".to_owned()),
            connection_name: Some("笔记".to_owned()),
            database: Some("main".to_owned()),
            engine: Some("sqlite".to_owned()),
        }
    }

    #[gpui_kit::test]
    fn batch_error_choices_continue_the_original_sql_or_mark_the_tail_skipped(cx: &mut TestAppContext) {
        use std::time::Duration;
        cx.executor().allow_parking();
        let dir = std::env::temp_dir().join(format!("rillsql-batch-{}", uuid::Uuid::new_v4()));
        let (window, pane) = open_in(cx, &dir, 640., 720.);
        let database = dir.join("batch.sqlite");
        let fixture = runtime().block_on(async {
            let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true)).await.unwrap();
            sqlx::query("CREATE TABLE visits (n INTEGER)").execute(&pool).await.unwrap();
            pool
        });
        let services = cx.update(|cx| Arc::clone(&pane.read(cx).services));
        runtime().block_on(services.connections.open_sqlite_for_test("notes", "Notes", &database)).unwrap();
        let sql = "INSERT INTO visits VALUES (1); SELECT missing_a; SELECT missing_b; SELECT missing_c; SELECT COUNT(*) FROM visits";
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.sync(&[bound("q", sql)], Some("q"), Locale::En, window, cx);
            });
        }).unwrap();
        for stop in [false, true] {
            cx.update_window(window, |_, _, cx| pane.update(cx, |pane, cx| pane.command("run-script", cx))).unwrap();
            let wait_at = |cx: &mut TestAppContext, index: usize| {
                assert!(wait_for_tokio(cx, window, Duration::from_secs(15), |cx| {
                    cx.update(|cx| pane.read(cx).batch_pause().is_some_and(|(_, at)| at == index))
                }), "did not pause at {index}");
            };
            wait_at(cx, 1);
            cx.update_window(window, |_, window, cx| {
                let results = pane.read(cx).desk.results();
                assert_eq!(results[0].affected, Some(1));
                assert_eq!(results[1].status, "error");
                assert!(results[2..].iter().all(|r| r.status == "pending"));
                assert_eq!(pane.read(cx).desk.statement(), 1);
                for id in ["query-batch-continue", "query-batch-all", "query-batch-stop"] {
                    let button = window.find(id);
                    assert!(button.visible());
                    let bounds = button.bounds();
                    assert!(bounds.origin.x >= px(0.) && bounds.right() <= window.viewport_size().width);
                }
                window.click(if stop { "query-batch-stop" } else { "query-batch-continue" }, cx);
            }).unwrap();
            if !stop {
                wait_at(cx, 2);
                cx.update_window(window, |_, window, cx| window.click("query-batch-all", cx)).unwrap();
            }
            assert!(wait_for_tokio(cx, window, Duration::from_secs(15), |cx| cx.update(|cx| !pane.read(cx).running())));
            cx.update(|cx| {
                let pane = pane.read(cx);
                assert_eq!(pane.desk.status(), "error");
                let results = pane.desk.results();
                if stop {
                    assert!(results[2..].iter().all(|r| r.status == "skipped"));
                    assert_eq!(pane.batch_summary().as_deref(), Some("1 succeeded · 1 failed · 3 skipped"));
                } else {
                    assert_eq!(results[4].rows[0][0].as_deref(), Some("1"));
                    assert_eq!(pane.batch_summary().as_deref(), Some("2 succeeded · 3 failed · 0 skipped"));
                }
            });
        }
        cx.update_window(window, |_, _, cx| pane.update(cx, |pane, cx| pane.command("run-script", cx))).unwrap();
        assert!(wait_for_tokio(cx, window, Duration::from_secs(15), |cx| cx.update(|cx| pane.read(cx).batch_pause().is_some())));
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| { pane.sync(&[], None, Locale::En, window, cx); });
        }).unwrap();
        assert!(wait_for_tokio(cx, window, Duration::from_secs(15), |_| services.query.retained_run_count() == 0));
        let writes: i64 = runtime().block_on(sqlx::query_scalar("SELECT COUNT(*) FROM visits").fetch_one(&fixture)).unwrap();
        assert_eq!(writes, 3, "each batch sends its initial write exactly once");
        runtime().block_on(fixture.close());
        services.connections.disconnect("notes");
    }

    /// R12：危险语句进入模态确认；期间工具栏显示“等待确认…”；20 条语句时按钮固定在可见区；
    /// 取消后模态消失、编辑器重新拿到焦点并可以继续执行。
    #[gpui_kit::test]
    fn risky_batches_wait_in_a_modal_with_pinned_buttons(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let draft: String = (0..20).map(|ix| format!("DELETE FROM orders_{ix};\n")).collect();
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", &draft)), Some("q"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            pane.update(cx, |pane, cx| pane.command("run-script", cx));
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(pane.read(cx).awaiting_risk_confirmation(), "{}", pane.read(cx).note());
            assert!(!pane.read(cx).running(), "确认前一条都不发送");
            let modal = window.find("query-risks");
            assert!(modal.visible(), "风险确认是模态框");
            assert!(window.find("query-act-awaiting-confirm").visible(), "工具栏显示等待确认");
            assert!(window.try_find("query-act-execute-query").is_none());
            // 20 条语句：正文独立滚动，底部按钮完整落在模态框和窗口里。
            let card = modal.bounds();
            let viewport = window.viewport_size();
            for id in ["query-act-confirm-risks", "query-act-cancel-risks"] {
                let button = window.find(id);
                assert!(button.visible(), "{id}");
                let bounds = button.bounds();
                assert!(bounds.origin.y >= card.origin.y && bounds.origin.y + bounds.size.height <= card.origin.y + card.size.height, "{id} 在模态框内：{bounds:?} / {card:?}");
                assert!(bounds.origin.y + bounds.size.height <= viewport.height, "{id} 没有被挤出窗口");
            }
            let body = window.find("query-risks-body").bounds();
            let footer = window.find("query-risks-footer").bounds();
            assert!(body.origin.y + body.size.height <= footer.origin.y + px(0.5), "正文在按钮区之上，不压住按钮");
            window.click("query-act-cancel-risks", cx);
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(!pane.read(cx).awaiting_risk_confirmation());
            assert!(window.try_find("query-risks").is_none(), "取消后模态框消失");
            assert!(window.find("query-act-execute-query").visible(), "取消后运行按钮恢复");
            let editor = pane.read(cx).editors.get("q").cloned().expect("编辑器");
            assert!(editor.read(cx).is_focused(window, cx), "取消后焦点回到编辑器");
            // 可以再次执行：再次进入确认。
            pane.update(cx, |pane, cx| pane.command("run-script", cx));
            window.render_frame(cx);
            assert!(pane.read(cx).awaiting_risk_confirmation());
            // Esc 同样取消。
            window.press("escape", cx);
            window.render_frame(cx);
            assert!(!pane.read(cx).awaiting_risk_confirmation(), "Esc 取消确认");
            assert_eq!(pane.read(cx).note(), "已取消：未执行任何语句", "取消后明确提示没有执行");
        })
        .unwrap();
    }

    /// R12：点模态框外的遮罩（含被盖住的工具栏）不取消这批语句：焦点回到确认框并闪烁提醒；
    /// 只有“取消”按钮会取消，并留下“未执行任何语句”的提示。
    #[gpui_kit::test]
    fn clicking_the_risk_scrim_keeps_the_batch_and_focuses_the_modal(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "DELETE FROM orders;")), Some("q"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            pane.update(cx, |pane, cx| pane.command("run-script", cx));
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(pane.read(cx).awaiting_risk_confirmation(), "{}", pane.read(cx).note());
            // 焦点先挨到编辑器，再点遮罩左上角（工具栏位置，在确认框外）。
            let editor = pane.read(cx).editors.get("q").cloned().expect("编辑器");
            editor.update(cx, |editor, cx| editor.focus(window, cx));
            window.click_at("query-risks-scrim", gpui_kit::point(px(6.), px(6.)), cx);
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(pane.read(cx).awaiting_risk_confirmation(), "点遮罩不取消");
            assert!(window.find("query-risks").visible(), "确认框仍在");
            assert!(pane.read(cx).risk_flash, "确认框闪烁提醒");
            assert!(pane.read(cx).risk_focus.is_focused(window), "焦点回到确认框");
            assert!(!editor.read(cx).is_focused(window, cx));
            assert!(!pane.read(cx).running(), "一条都没有发送");
            window.click("query-act-cancel-risks", cx);
            window.render_frame(cx);
            assert!(!pane.read(cx).awaiting_risk_confirmation());
            assert_eq!(pane.read(cx).note(), "已取消：未执行任何语句");
            assert!(!pane.read(cx).risk_flash);
        })
        .unwrap();
    }

    /// R12（修订 5）：取消危险确认后，“已取消：未执行任何语句”单独显示在状态里，
    /// 不拼到上一条语句的结果摘要（“执行成功 · 影响 0 行”）后面。
    #[gpui_kit::test]
    fn cancelled_risk_note_stays_out_of_the_previous_result_card(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "DELETE FROM orders;")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![result("UPDATE orders SET note = note WHERE id = 0", "ok", &[], &[], Some(0), "")]);
            });
            window.render_frame(cx);
            let before = window.find("query-error-message").label().unwrap_or_default().to_owned();
            assert!(before.starts_with("成功"), "{before}");
            pane.update(cx, |pane, cx| pane.command("run-script", cx));
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(pane.read(cx).awaiting_risk_confirmation(), "{}", pane.read(cx).note());
            window.click("query-act-cancel-risks", cx);
            window.render_frame(cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).note(), "已取消：未执行任何语句");
            let headline = window.find("query-error-message").label().unwrap_or_default().to_owned();
            assert_eq!(headline, before, "上一条结果的摘要不变");
            assert!(!headline.contains("已取消"), "取消提示不拼进结果摘要：{headline}");
            let note = window.find("query-note");
            assert!(note.visible(), "取消提示单独显示");
            assert_eq!(note.label(), Some("已取消：未执行任何语句"));
        })
        .unwrap();
    }

    /// R12：等待确认时切到不画查询页的标签（表格、结构）再切回来，焦点落在确认框，
    /// 不落在被盖住的编辑器；Esc 仍然取消。
    #[gpui_kit::test]
    fn returning_to_a_tab_awaiting_confirmation_focuses_the_modal(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let snaps = vec![bound("q", "DELETE FROM orders;")];
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&snaps, Some("q"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            pane.update(cx, |pane, cx| pane.command("run-script", cx));
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(pane.read(cx).awaiting_risk_confirmation());
            assert!(pane.read(cx).risk_focus.is_focused(window));
            // 切到表格标签：外壳不画查询页，只对齐活动标签。焦点被别处拿走。
            pane.update(cx, |pane, cx| {
                let _ = pane.prepare(&snaps, Some("table-orders"), Locale::ZhCn, false, cx);
            });
            window.blur(cx);
            // 切回来。
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&snaps, Some("q"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(pane.read(cx).awaiting_risk_confirmation(), "确认仍在等待");
            let editor = pane.read(cx).editors.get("q").cloned().expect("编辑器");
            assert!(!editor.read(cx).is_focused(window, cx), "焦点不落在被盖住的编辑器");
            assert!(pane.read(cx).risk_focus.is_focused(window), "焦点回到确认框");
            window.press("escape", cx);
            window.render_frame(cx);
            assert!(!pane.read(cx).awaiting_risk_confirmation(), "Esc 取消");
        })
        .unwrap();
    }

    /// R5：几百个查询标签时只有当前标签和访问过的标签持有 SqlEditor；
    /// 对齐时只读当前标签（和刚离开的那个）的编辑器全文，切换后各自的草稿完好。
    #[gpui_kit::test]
    fn three_hundred_tabs_create_editors_lazily_and_keep_drafts(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let mut snaps: Vec<TabSnap> = (0..300).map(|ix| bound(&format!("t{ix}"), &format!("select {ix}"))).collect();
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&snaps, Some("t0"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).editors.len(), 1, "300 个标签只给当前标签建编辑器");
            assert!(pane.read(cx).editors.contains_key("t0"));
            assert_eq!(pane.read(cx).editor_text(cx), "select 0");
            // 在当前标签里改一笔，然后切走：离开的标签的输入在切换这一次对齐里收回。
            let editor = pane.read(cx).editors["t0"].clone();
            editor.update(cx, |editor, cx| editor.set_sql("select 'edited'", window, cx));
            let effect = pane.update(cx, |pane, cx| pane.sync(&snaps, Some("t150"), Locale::ZhCn, window, cx));
            assert!(effect.drafts.iter().any(|(id, text)| id == "t0" && text == "select 'edited'"), "{:?}", effect.drafts);
            for (id, text) in effect.drafts {
                if let Some(snap) = snaps.iter_mut().find(|snap| snap.id == id) {
                    snap.draft = text;
                }
            }
            window.render_frame(cx);
            assert_eq!(pane.read(cx).editors.len(), 2, "访问过的标签保留编辑器，其余仍没有");
            assert_eq!(pane.read(cx).editor_text(cx), "select 150");
            assert!(!pane.read(cx).editors.contains_key("t299"));
            // 切回来：草稿和编辑器文本都是改过的那一笔，没有被旧草稿覆盖。
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&snaps, Some("t0"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).editors.len(), 2);
            assert_eq!(pane.read(cx).editor_text(cx), "select 'edited'");
            assert_eq!(pane.read(cx).desk.tab_draft("t150").as_deref(), Some("select 150"));
            assert_eq!(pane.read(cx).desk.tab_draft("t299").as_deref(), Some("select 299"));
            // 后台标签的草稿被外壳改写（例如会话替换）：丢掉旧编辑器，下次切过去按新草稿重建。
            snaps[150].draft = "select 'replaced'".to_owned();
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&snaps, Some("t0"), Locale::ZhCn, window, cx);
            });
            assert!(!pane.read(cx).editors.contains_key("t150"));
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&snaps, Some("t150"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).editor_text(cx), "select 'replaced'");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn switching_tabs_keeps_each_result(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let a = bound("a", "select a");
        let b = bound("b", "select b");
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&a), Some("a"), Locale::ZhCn, window, cx);
                pane.show_sheet(vec!["label".to_owned()], vec![vec!["真实".to_owned()]], cx);
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).cell(0, 0, cx), "真实");
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&[a.clone(), b.clone()], Some("b"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            assert_ne!(pane.read(cx).cell(0, 0, cx), "真实");
            pane.update(cx, |pane, _| pane.desk.set_note("a", "迟到失败"));
            window.render_frame(cx);
            assert_ne!(pane.read(cx).note(), "迟到失败");
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&[a.clone(), b.clone()], Some("a"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).cell(0, 0, cx), "真实");
            assert_eq!(pane.read(cx).note(), "迟到失败");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn execution_and_format_refuse_when_another_work_item_is_active(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let snap = bound("q", "select   1");
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&snap), Some("table-1"), Locale::ZhCn, window, cx);
                assert!(!pane.context_active, "表工作项激活时查询上下文必须关闭");
                pane.command("execute-query", cx);
                assert_eq!(pane.run_count(), 0, "不得在隐藏查询上执行");
                assert!(!pane.running());
                assert!(pane.note().contains("不是查询"), "{}", pane.note());
                pane.command("format", cx);
                assert_eq!(pane.desk.draft(), "select   1", "不得格式化隐藏查询");
                pane.command("run-current", cx);
                assert_eq!(pane.run_count(), 0);
                pane.command("request-cancel", cx);
                assert_eq!(pane.desk.status(), "");
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).editor_text(cx), "select   1");
        })
        .unwrap();

        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&snap), Some("q"), Locale::ZhCn, window, cx);
                assert!(pane.context_active);
                pane.command("format", cx);
                assert!(pane.desk.draft().starts_with("SELECT"), "{}", pane.desk.draft());
            });
            window.render_frame(cx);
        })
        .unwrap();
    }

    /// R18：格式化失败时编辑器内容不变，说明带行列；“定位”按钮与 jump-format-error 命令把光标放到失败处；
    /// 草稿改过之后不再跳，按钮也收起。
    #[gpui_kit::test]
    fn a_format_failure_reports_line_and_column_and_jumps_there(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let draft = "SELECT 1;\nSELECT '未闭合";
        let snap = bound("q", draft);
        let at = draft.find('\'').unwrap();
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&snap), Some("q"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            pane.update(cx, |pane, cx| pane.command("format", cx));
            assert_eq!(pane.read(cx).format_failure_at(), Some(at));
            let note = pane.read(cx).note();
            assert!(note.contains('2') && note.contains('8'), "说明里带第 2 行第 8 列：{note}");
            assert_eq!(pane.read(cx).desk.draft(), draft, "草稿不变");
            window.render_frame(cx);
            assert_eq!(pane.read(cx).editor_text(cx), draft, "编辑器内容不变");
            assert!(window.find("query-format-jump").visible(), "失败说明旁边有定位按钮");
            window.click("query-format-jump", cx);
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().unwrap();
            assert_eq!(editor.read(cx).selected_range(cx), at..at + 1, "定位到未闭合的引号");
            // 草稿改过之后：命令不跳到别的字符上，按钮收起。
            editor.update(cx, |editor, cx| editor.select_range(0..0, cx));
            editor.update(cx, |editor, cx| editor.insert_at_selection("-- x\n", window, cx));
            window.render_frame(cx);
            pane.update(cx, |pane, cx| pane.command("jump-format-error", cx));
            window.render_frame(cx);
            assert_eq!(editor.read(cx).selected_range(cx), 5..5, "草稿变了不跳");
            assert!(window.try_find("query-format-jump").is_none(), "草稿变了不再给定位按钮");
            assert_eq!(pane.read(cx).format_failure_at(), None);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn draft_installs_fold_candidates(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let snap = bound("fold", "select 1\nfrom item;\n");
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&snap), Some("fold"), Locale::ZhCn, window, cx);
                assert!(pane.pending_text.is_none());
            });
            window.render_frame(cx);
            window.render_frame(cx);
            let folded = pane.update(cx, |pane, cx| pane.editors.get("fold").unwrap().read(cx).fold_candidate(0, cx));
            assert!(folded, "草稿应用到编辑器后没有折叠候选");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn completion_inserts_snippet_text_and_lists_object_names(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let snap = bound("q", "ord");
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&snap), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.set_objects(
                    vec![TreeObject {
                        connection_id: "notes".to_owned(),
                        connection_name: "笔记".to_owned(),
                        engine: "sqlite".to_owned(),
                        database: "main".to_owned(),
                        schema: String::new(),
                        name: "orders".to_owned(),
                        kind: "table".to_owned(),
                    }],
                    vec!["main".to_owned()],
                );
                let editor = pane.editors.get("q").unwrap().clone();
                editor.update(cx, |editor, cx| editor.select_range(3..3, cx));
                pane.command("autocomplete", cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            let (labels, insert) = pane.update(cx, |pane, cx| {
                let editor = pane.editors.get("q").unwrap().clone();
                (editor.read(cx).completion_labels(cx), editor.read(cx).completion_insert("orders", cx))
            });
            assert!(labels.iter().any(|label| label == "orders"), "{labels:?}");
            assert_eq!(insert.as_deref(), Some("orders"));
            pane.update(cx, |pane, cx| {
                let editor = pane.editors.get("q").unwrap().clone();
                editor.update(cx, |editor, cx| {
                    editor.set_sql("select", window, cx);
                    editor.select_range(6..6, cx);
                });
                pane.command("autocomplete", cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let editor = pane.editors.get("q").unwrap().clone();
                assert_eq!(editor.read(cx).completion_insert("select-from", cx).as_deref(), Some("SELECT  FROM "));
                let version = editor.read(cx).version();
                editor.update(cx, |editor, cx| {
                    assert!(editor.apply_completion_insert(version, "select-from", "SELECT  FROM ", window, cx));
                });
                let text = editor.read(cx).value(cx);
                assert!(text.contains("SELECT  FROM "), "{text}");
                assert!(!text.contains("select-from"), "{text}");
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn completion_follows_the_current_statement_and_shows_the_metadata_state(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let snap = bound("q", "SELECT * FROM orders o WHERE o.");
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&snap), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.set_objects(
                    vec![TreeObject {
                        connection_id: "notes".to_owned(),
                        connection_name: "笔记".to_owned(),
                        engine: "sqlite".to_owned(),
                        database: "main".to_owned(),
                        schema: String::new(),
                        name: "orders".to_owned(),
                        kind: "table".to_owned(),
                    }],
                    vec!["main".to_owned()],
                );
                pane.desk.remember_columns("notes", "main", "orders", vec!["id".to_owned(), "status".to_owned()]);
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let editor = pane.editors.get("q").unwrap().clone();
                let end = editor.read(cx).value(cx).len();
                editor.update(cx, |editor, cx| editor.select_range(end..end, cx));
                pane.command("autocomplete", cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            let (labels, note) = pane.update(cx, |pane, cx| {
                let editor = pane.editors.get("q").unwrap().clone();
                (editor.read(cx).completion_labels(cx), pane.note())
            });
            assert_eq!(labels, vec!["id".to_owned(), "status".to_owned()], "别名后只给该表的列：{labels:?}");
            assert!(note.is_empty(), "正常元数据下不该有状态说明：{note}");

            pane.update(cx, |pane, cx| {
                pane.desk.set_tree_error("读取库表失败：连接中断");
                let editor = pane.editors.get("q").unwrap().clone();
                editor.update(cx, |editor, cx| {
                    editor.set_sql("SELECT * FROM ", window, cx);
                    editor.select_range(14..14, cx);
                });
                pane.command("autocomplete", cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, _, cx| {
            let note = pane.read(cx).note();
            assert!(note.contains("连接中断"), "元数据失败要说明原因而不是空列表：{note}");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn opening_or_activating_a_query_focuses_its_editor(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("rillsql-focus-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
        cx.update(gpui_kit::init);
        let (window, view) = cx.update(|cx| {
            let bounds = gpui_kit::Bounds { origin: Point::default(), size: size(px(1100.), px(720.)) };
            let (window, view) = gpui_kit::open_window(
                WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
                cx,
                |window, cx| cx.new(|cx| crate::app::shell::Workbench::with_services(window, cx, services, false)),
            )
            .expect("workbench");
            (window, view)
        });
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| view.perform("new-query", cx));
            window.render_frame(cx);
            view.update(cx, |view, cx| assert!(view.query_editor_focused(window, cx), "新建查询没有把焦点交给编辑器"));
            let first = view.read(cx).model.active_tab.clone().unwrap();
            view.update(cx, |view, cx| view.perform("new-query", cx));
            window.render_frame(cx);
            view.update(cx, |view, cx| {
                assert_ne!(view.model.active_tab.as_deref(), Some(first.as_str()));
                assert!(view.query_editor_focused(window, cx), "新标签的编辑器没有获得焦点");
                view.model.active_tab = Some(first);
            });
            window.render_frame(cx);
            view.update(cx, |view, cx| assert!(view.query_editor_focused(window, cx), "切回的查询编辑器没有获得焦点"));
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn long_select_keeps_polling_past_ten_seconds(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let dir = std::env::temp_dir().join(format!("rillsql-slow-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("slow.sqlite");
        let config_dir = dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        runtime().spawn(async move {
            let setup = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
                .await
                .unwrap();
            sqlx::query("CREATE TABLE item (id INTEGER PRIMARY KEY)").execute(&setup).await.unwrap();
            setup.close().await;
            let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(config_dir.join("connections.sqlite")))));
            services.connections.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
            let _ = tx.send(services);
        });
        let services = rx.recv_timeout(std::time::Duration::from_secs(120)).expect("sqlite setup");
        cx.update(gpui_kit::init);
        let (window, pane) = cx.update(|cx| {
            let bounds = gpui_kit::Bounds { origin: Point::default(), size: size(px(1100.), px(720.)) };
            let (window, pane) = gpui_kit::open_window(
                WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
                cx,
                |window, cx| cx.new(|cx| QueryPane::new(services, window, cx)),
            )
            .expect("query pane");
            (window, pane)
        });
        let sql = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < 36000) SELECT count(*) FROM c a, c b";
        let snap = bound("slow", sql);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.set_query_timeout_sec(15);
                let _ = pane.sync(std::slice::from_ref(&snap), Some("slow"), Locale::ZhCn, window, cx);
                pane.command("execute-query", cx);
                assert_eq!(pane.last_timeout(), Some(15_000));
                assert!(pane.running());
            });
        })
        .unwrap();
        let started = std::time::Instant::now();
        let mut landed = false;
        let mut note = String::new();
        let mut polls = 0u32;
        // 这条语句是纯 CPU 计算，忙碌的机器上要接近一分钟；等待上限只防止测试挂死，
        // 不当作性能断言（它要证明的是超过 10 秒的执行仍会回到结果）。
        while started.elapsed() < std::time::Duration::from_secs(240) {
            cx.run_until_parked();
            let _ = cx.update_window(window, |_, window, cx| window.render_frame(cx));
            landed = cx.update(|cx| pane.read(cx).cell(0, 0, cx) == "1296000000");
            note = cx.update(|cx| pane.read(cx).note());
            polls = cx.update(|cx| pane.read(cx).polls());
            let running = cx.update(|cx| pane.read(cx).running());
            // 结果格可能比运行标记早一帧出现。等到两者都落地，避免 CI 上误判仍在执行。
            if landed && !running {
                break;
            }
            if note == "执行没有结束" {
                break;
            }
        }
        assert_ne!(note, "执行没有结束");
        assert!(landed, "超过 10 秒的 SELECT 没有回到结果：{note} polls={polls}");
        // 快照通道按“下一批已就绪”推进，不再靠 25ms 忙轮询，所以这里只确认执行过程
        // 经过了轮询并且终态落地，不再用轮询次数当时间刻度的替代。
        assert!(polls >= 1, "这次执行没有经过轮询：{polls}");
        assert!(!cx.update(|cx| pane.read(cx).running()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn public_settings_reach_the_editor_results_and_object_tree(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let snap = TabSnap {
            id: "query-1".to_owned(),
            draft: "select 1".to_owned(),
            connection_id: Some("notes".to_owned()),
            connection_name: Some("笔记".to_owned()),
            database: Some("main".to_owned()),
            engine: Some("sqlite".to_owned()),
        };
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&snap), Some("query-1"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
        })
        .unwrap();

        let settings = crate::state::ShellSettings {
            editor_font: 18,
            editor_theme: "warm".to_owned(),
            page_size: 250,
            preview_kb: 4,
            object_page: 50,
            null_copy: "N".to_owned(),
            ..Default::default()
        };
        cx.update(|cx| {
            pane.update(cx, |pane, cx| pane.apply_public_settings(&settings, cx));
        });
        cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert_eq!(pane.editor_font(), 18);
            assert_eq!(pane.editor_theme(), "linen");
            assert_eq!(pane.page_size(), 250);
            assert_eq!(pane.desk.page_size(), 250, "查询读取行数必须来自 page_size");
            assert_eq!(pane.preview_kb(), 4);
            assert_eq!(pane.object_page(), 50);
            assert_eq!(pane.null_copy(), "N");
            let editor = pane.editors.get("query-1").expect("已建编辑器").read(cx);
            assert_eq!(editor.font_size(), 18, "已有编辑器立即改字号");
            assert_eq!(editor.theme(), "linen", "已有编辑器立即改配色（旧版 warm 平滑迁移至 linen）");
        });
    }

    fn streamed_run(id: &str, status: &str, rows: &[&str]) -> RunDto {
        RunDto {
            id: id.to_owned(),
            connection_id: "notes".to_owned(),
            connection_name: "笔记".to_owned(),
            database: "main".to_owned(),
            engine: "sqlite".to_owned(),
            status: status.to_owned(),
            cancel: "none".to_owned(),
            cancel_message: String::new(),
            via_ssh: false,
            fresh_channel: false,
            statements: vec![crate::query::commands::StatementDto {
                sql: "SELECT * FROM thread_items".to_owned(),
                sent_sql: None,
                rewrite: None,
                status: if desk::run_pending(status) { "running" } else { "ok" }.to_owned(),
                message: String::new(),
                columns: vec!["id".to_owned()],
                column_types: vec!["integer".to_owned()],
                rows: rows.iter().map(|value| vec![Some((*value).to_owned())]).collect(),
                truncated: false,
                affected: None,
                elapsed_ms: None,
                error_at: None,
                error_code: None,
                error: None,
                transaction: None,
                result_set: None,
            }],
            transaction: None,
            started_at: String::new(),
            elapsed_ms: 0,
        }
    }

    #[gpui_kit::test]
    fn intermediate_snapshots_reach_the_grid_before_the_run_ends(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.desk.open_database("notes", "笔记", "sqlite", "main");
                pane.desk.set_draft("SELECT * FROM thread_items");
                let prepared = match pane.desk.begin_run(&pane.services.tasks, RunScope::Script, None) {
                    BeginRun::Ready(prepared) => prepared,
                    BeginRun::Rejected(reason) => panic!("{reason}"),
                    BeginRun::Variables(_) | BeginRun::Risks(_) => panic!("variables"),
                };
                let ticket = Ticket { tab_id: prepared.tab_id.clone(), token: prepared.token, version: prepared.version };
                // 中间快照：行立刻显示，执行还没结束，也不能再起第二次。
                assert!(
                    pane.apply_run_snapshot(&ticket, Ok(streamed_run("run-1", "running", &["1", "2"])), cx),
                    "中间快照之后还要继续等下一批"
                );
                assert!(pane.running(), "中间快照清掉了运行态");
                assert_eq!(pane.cell(1, 0, cx), "2", "分批到达的行没有显示");
                assert!(!pane.executed());
                // 终态：补上剩余行并结束这次执行。
                assert!(
                    !pane.apply_run_snapshot(&ticket, Ok(streamed_run("run-1", "ok", &["1", "2", "3"])), cx),
                    "终态之后不该再等快照"
                );
                assert!(!pane.running());
                assert!(pane.executed());
                assert_eq!(pane.cell(2, 0, cx), "3");
            });
            window.render_frame(cx);
        })
        .unwrap();
    }

    /// 用户报的缺陷回归：行数超过一批时，第一次发布之后执行会停下等下一批。
    /// 只等终态的实现会一直停在“正在执行”，这里必须自己走到 200 行。
    #[gpui_kit::test]
    fn a_chunked_result_finishes_instead_of_staying_running(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let dir = std::env::temp_dir().join(format!("rillsql-chunked-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("thread.sqlite");
        let config_dir = dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        runtime().spawn(async move {
            let setup = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
                .await
                .unwrap();
            sqlx::query("CREATE TABLE thread_items (id INTEGER PRIMARY KEY)").execute(&setup).await.unwrap();
            for id in 1..=200i64 {
                sqlx::query("INSERT INTO thread_items (id) VALUES (?)").bind(id).execute(&setup).await.unwrap();
            }
            setup.close().await;
            let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(config_dir.join("connections.sqlite")))));
            services.connections.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
            let _ = tx.send(services);
        });
        let services = rx.recv_timeout(std::time::Duration::from_secs(120)).expect("sqlite setup");
        cx.update(gpui_kit::init);
        let (window, pane) = cx.update(|cx| {
            let bounds = gpui_kit::Bounds { origin: Point::default(), size: size(px(1100.), px(720.)) };
            gpui_kit::open_window(
                WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
                cx,
                |window, cx| cx.new(|cx| QueryPane::new(services, window, cx)),
            )
            .expect("query pane")
        });
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                // 读取上限 250、结果 200 行：每批 125 行，第二批必须有人放行。
                pane.desk.set_page_size(250);
                let snap = bound("q", "SELECT id FROM thread_items ORDER BY id");
                let _ = pane.sync(std::slice::from_ref(&snap), Some("q"), Locale::ZhCn, window, cx);
                pane.command("execute-query", cx);
                assert!(pane.running(), "执行没有标成运行中：{}", pane.note());
            });
            window.render_frame(cx);
        })
        .unwrap();
        let landed = wait_for_tokio(cx, window, std::time::Duration::from_secs(30), |cx| {
            cx.update(|cx| {
                let pane = pane.read(cx);
                !pane.running() && pane.cell(199, 0, cx) == "200"
            })
        });
        let note = cx.update(|cx| pane.read(cx).note());
        assert!(landed, "分批读取没有走完：{note}");
        assert!(cx.update(|cx| pane.read(cx).executed()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn error_ranges_follow_the_driver_position_or_the_whole_statement() {
        let draft = "select 1;\nselect *\nfrom missing;\nselect 3;";
        let second = draft.find("select *").unwrap();
        let end = draft.find("missing;").unwrap() + "missing;".len();
        let failed = |mark| desk::StatementView { range: Some((second, end)), error_mark: Some(mark), ..sheet("x", false, "error") };
        // 驱动给了行：标整行（从 0 数的第 2 行）。
        let line = error_ranges(draft, &[failed(ErrorMark::Line(2))]);
        assert_eq!(line.iter().map(|range| &draft[range.clone()]).collect::<Vec<_>>(), vec!["from missing;"]);
        // 驱动给了偏移：标那个词。
        let at = draft.find("missing").unwrap();
        let offset = error_ranges(draft, &[failed(ErrorMark::Offset(at))]);
        assert_eq!(offset.iter().map(|range| &draft[range.clone()]).collect::<Vec<_>>(), vec!["missing"]);
        // 没有位置（SQLite）：整条失败语句。
        let whole = error_ranges(draft, &[failed(ErrorMark::Statement)]);
        assert_eq!(whole, vec![second..end]);
        // 编辑器呈现用的执行错误：位置、出错语句（铺底色）与从原文读出的错误码。
        let coded = desk::StatementView { message: "1146 (42S02): Table 'shop.missing' doesn't exist".to_owned(), error_code: Some("1146".to_owned()), ..failed(ErrorMark::Offset(at)) };
        let errors = exec_errors(draft, &[coded], "", Locale::ZhCn);
        assert_eq!(errors.len(), 1);
        assert_eq!(&draft[errors[0].range.clone()], "missing");
        assert_eq!(errors[0].statement, Some(second..end));
        assert_eq!(errors[0].code.as_deref(), Some("1146"));
        assert!(errors[0].message.contains("doesn't exist"));
        // 文本里的码不猜成结构化错误码。
        let textual = desk::StatementView { message: "1146 (42S02): Table 'shop.missing' doesn't exist".to_owned(), ..failed(ErrorMark::Offset(at)) };
        let errors = exec_errors(draft, &[textual], "", Locale::ZhCn);
        assert_eq!(errors[0].code, None);
        // PostgreSQL 的错误文本里没有 SQLSTATE：用驱动结构化给出的错误码，文本里识别不到也有码。
        let pg = desk::StatementView {
            message: "duplicate key value violates unique constraint \"orders_pkey\"\nDETAIL: Key (id)=(1) already exists.".to_owned(),
            error_code: Some("23505".to_owned()),
            ..failed(ErrorMark::Statement)
        };
        assert_eq!(crate::adapters::query::error_code(&pg.message), None, "文本里本来没有错误码");
        let errors = exec_errors(draft, &[pg], "", Locale::ZhCn);
        assert_eq!(errors[0].code.as_deref(), Some("23505"));
        assert_eq!(errors[0].statement, Some(second..end));
        // 成功的语句没有标记。
        assert!(error_ranges(draft, &[sheet("select 1", false, "ok")]).is_empty());
        // “at end of input”：偏移在语句末尾（全文末尾或换行上）不能得到空范围，改标前一个非空白字符。
        let tail = "select 1;\nselect * from";
        let at_end = |draft: &str, offset| {
            let view = desk::StatementView { range: Some((0, draft.len())), error_mark: Some(ErrorMark::Offset(offset)), ..sheet("x", false, "error") };
            error_ranges(draft, &[view])
        };
        let end = at_end(tail, tail.len());
        assert_eq!(end.len(), 1, "末尾位置必须有非空标记：{end:?}");
        assert!(!end[0].is_empty());
        assert_eq!(&tail[end[0].clone()], "m", "标到输入最后一个非空白字符");
        let crlf = "select * from\r\n";
        let end = at_end(crlf, "select * from".len());
        assert_eq!(end.iter().map(|range| &crlf[range.clone()]).collect::<Vec<_>>(), vec!["m"], "落在行尾 \\r\\n 上也标前一个字符");
        let trailing = "select * from  \n";
        let end = at_end(trailing, trailing.len());
        assert_eq!(end.iter().map(|range| &trailing[range.clone()]).collect::<Vec<_>>(), vec!["m"], "跳过末尾空白");
        let blank = "   ";
        assert_eq!(at_end(blank, blank.len()), vec![0..3], "前面全是空白时标整行");
        assert!(at_end("", 0).is_empty(), "空草稿没有可标的位置");
        assert_eq!(elapsed_label(12), "12 ms");
        assert_eq!(elapsed_label(1500), "1.50 s");
    }

    #[gpui_kit::test]
    fn outline_click_selects_and_reveals_the_statement(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let draft = "select 1;\n\nselect 2;\n\nselect 3 from item;";
        let snap = bound("q", draft);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&snap), Some("q"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            pane.update(cx, |pane, cx| pane.command("outline:3", cx));
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().unwrap();
            assert_eq!(editor.read(cx).selected_text(cx).trim_end_matches(';'), "select 3 from item");
            pane.update(cx, |pane, cx| pane.command("outline:9", cx));
            assert_eq!(editor.read(cx).selected_text(cx).trim_end_matches(';'), "select 3 from item", "不存在的大纲项什么也不做");
            // 大纲行本身可以点击（右侧大纲面板默认收起，先展开）。
            window.click("query-side-toggle", cx);
            window.render_frame(cx);
            window.click("query-outline-2", cx);
            window.render_frame(cx);
            assert_eq!(editor.read(cx).selected_text(cx).trim_end_matches(';'), "select 2");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn outline_run_executes_only_that_statement(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let draft = "select 1;\n\nselect 2;\n\nselect 3 from item;";
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            window.click("query-side-toggle", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-outline-run-2").is_some(), "每条大纲都有运行图标");
            pane.update(cx, |pane, cx| pane.command("outline-run:2", cx));
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().unwrap();
            assert_eq!(editor.read(cx).selected_text(cx).trim_end_matches(';'), "select 2");
            assert!(pane.read(cx).running(), "运行图标要发出这一条");
            assert_eq!(pane.read(cx).desk.draft(), draft);
            let sent = pane.read(cx).desk.executions();
            assert_eq!(sent, 1);
            pane.update(cx, |pane, cx| pane.command("request-cancel", cx));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn load_more_hides_and_refuses_after_the_database_changes(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "SELECT * FROM item")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![sheet("SELECT * FROM item", true, "ok")]);
            });
            window.render_frame(cx);
            assert!(window.try_find("query-load-more").is_some(), "a truncated result on the same target offers load more");
            let before = pane.read(cx).desk.executions();
            pane.update(cx, |pane, cx| {
                pane.command("database:other", cx);
                pane.command("query-load-more", cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("query-load-more").is_none(), "load more hides after the database changes");
            assert_eq!(pane.read(cx).desk.executions(), before, "load more is refused after the database changes");
            assert_eq!(pane.read(cx).desk.target().map(|target| target.database), Some("other".to_owned()));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn a_failed_statement_can_be_jumped_to_and_later_statements_read_as_skipped(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let draft = "select 1;\nselect missing;\nselect 3;";
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                let start = draft.find("select missing").unwrap();
                let mut failed = result("select missing;", "error", &[], &[], None, "no such table: missing");
                failed.range = Some((start, start + "select missing;".len()));
                failed.error_mark = Some(ErrorMark::Statement);
                let skipped = result("select 3;", "skipped", &[], &[], None, "未执行");
                pane.desk.plant_run(vec![result("select 1;", "ok", &["n"], &["1"], None, ""), failed, skipped]);
                // 失败的是第二条：切到它才看得到语句面板里的完整错误。
                pane.desk.set_statement(1);
                pane.desk.remember_executed_draft();
            });
            window.render_frame(cx);
            let skipped = window.find("query-act-statement-2");
            assert!(skipped.label().is_some_and(|label| label.contains("未执行")), "{:?}", skipped.label());
            // 结果头只留一句短状态：同一段长错误不在头部和下面的面板里各堆一遍。
            let summary = window.find("query-error-summary");
            assert_eq!(summary.label(), Some("失败"), "{:?}", summary.label());
            assert!(!summary.label().unwrap_or_default().contains("no such table"), "{:?}", summary.label());
            let panel = window.find("query-error-message");
            assert!(panel.label().unwrap_or_default().contains("no such table: missing"), "{:?}", panel.label());
            // 定位按钮只在语句面板里出现一次，头部不再重复一个。
            assert!(window.try_find("query-error-jump").is_none(), "头部不重复定位按钮");
            window.click("query-error-jump-panel", cx);
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().unwrap();
            assert_eq!(editor.read(cx).selected_text(cx), "select missing;");
            let hover = editor.read(cx).hover_text(draft.find("missing").unwrap(), cx).expect("悬停摘要");
            assert!(hover.contains(i18n::text(Locale::ZhCn, "query.diagnostic.category.unrecognized").as_str()), "{hover}");
            assert!(!hover.contains("no such table: missing"), "悬停只显示摘要，不重复完整原文：{hover}");
            // 错误原文可以一键复制，只复制服务器给的消息。
            window.click("query-error-copy", cx);
            let copied = cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
            assert_eq!(copied, "no such table: missing");
            assert_eq!(pane.read(cx).desk.active_note(), "已复制错误信息");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn a_pinned_result_can_be_renamed(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 'a'")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![result("select 'a'", "ok", &["v"], &["a"], None, "")]);
                pane.command("pin-result", cx);
                assert!(pane.desk.rename_pin(1, "订单预览"));
            });
            window.render_frame(cx);
            let tab = window.find("query-pinned-1");
            assert!(tab.label().is_some_and(|label| label.contains("订单预览")), "{:?}", tab.label());
            pane.update(cx, |pane, cx| pane.begin_pin_rename(1, window, cx));
            window.render_frame(cx);
            assert!(window.try_find("query-pinned-rename-1").is_some(), "双击或菜单打开重命名输入");
            window.click("query-pinned-close-1", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-pinned-1").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn a_failed_statement_is_marked_and_the_header_shows_timing(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let dir = std::env::temp_dir().join(format!("rillsql-marks-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("marks.sqlite");
        let config_dir = dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        runtime().spawn(async move {
            let setup = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
                .await
                .unwrap();
            sqlx::query("CREATE TABLE item (id INTEGER PRIMARY KEY)").execute(&setup).await.unwrap();
            sqlx::query("INSERT INTO item (id) VALUES (1)").execute(&setup).await.unwrap();
            setup.close().await;
            let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(config_dir.join("connections.sqlite")))));
            services.connections.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
            let _ = tx.send(services);
        });
        let services = rx.recv_timeout(std::time::Duration::from_secs(120)).expect("sqlite setup");
        cx.update(gpui_kit::init);
        let (window, pane) = cx.update(|cx| {
            let bounds = gpui_kit::Bounds { origin: Point::default(), size: size(px(1100.), px(720.)) };
            gpui_kit::open_window(
                WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
                cx,
                |window, cx| cx.new(|cx| QueryPane::new(services, window, cx)),
            )
            .expect("query pane")
        });
        let draft = "SELECT id FROM item;\nSELECT *\nFROM missing_table;";
        let run = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.command("run-script", cx);
                    assert!(pane.running(), "执行没有标成运行中：{}", pane.note());
                    assert_eq!(pane.result_timing(), ResultTiming::Running, "执行中显示运行态");
                });
                let editor = pane.read(cx).editors.get("q").cloned().unwrap();
                assert!(editor.read(cx).error_ranges(cx).is_empty(), "重新执行时清掉上一次的错误标记");
                window.render_frame(cx);
            })
            .unwrap();
            let done = wait_for_tokio(cx, window, std::time::Duration::from_secs(30), |cx| {
                cx.update(|cx| {
                    let pane = pane.read(cx);
                    !pane.running() && pane.desk.results().len() == 2
                })
            });
            assert!(done, "执行没有结束：{}", cx.update(|cx| pane.read(cx).note()));
        };
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let snap = bound("q", draft);
                let _ = pane.sync(std::slice::from_ref(&snap), Some("q"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
        run(cx);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().unwrap();
            let marks = editor.read(cx).error_ranges(cx);
            assert_eq!(marks.len(), 1, "{:?} {:?}", marks, pane.read(cx).desk.results());
            let marked = &draft[marks[0].clone()];
            assert!(marked.contains("missing_table") && !marked.contains("FROM item"), "SQLite 没有位置时整条失败语句标错：{marked}");
            // 第一条成功：结果标题显示它自己的非零耗时。
            pane.update(cx, |pane, cx| pane.command("statement:0", cx));
            match pane.read(cx).result_timing() {
                ResultTiming::Elapsed(ms) => assert!(ms > 0),
                other => panic!("完成后应显示耗时：{other:?}"),
            }
            window.render_frame(cx);
            // 编辑另一条（成功的）语句：失败语句的标记随文本平移保留（R9）。
            editor.update(cx, |editor, cx| editor.select_range(0..0, cx));
            window.press("x", cx);
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().unwrap();
            assert!(editor.read(cx).value(cx).starts_with('x'));
            let marks = editor.read(cx).error_ranges(cx);
            assert_eq!(marks.len(), 1, "只改了别的语句，失败语句的标记保留");
            assert!(editor.read(cx).value(cx)[marks[0].clone()].contains("missing_table"), "标记随文本平移");
            window.press("backspace", cx);
        })
        .unwrap();
        // 编辑失败语句本身：它的标记清除。
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().unwrap();
            assert_eq!(editor.read(cx).value(cx), draft);
            let at = draft.find("missing_table").unwrap();
            editor.update(cx, |editor, cx| editor.select_range(at..at, cx));
            window.press("x", cx);
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().unwrap();
            assert!(editor.read(cx).error_ranges(cx).is_empty(), "编辑失败语句后它的错误标记清除");
            window.press("backspace", cx);
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().unwrap();
            assert_eq!(editor.read(cx).value(cx), draft);
            assert!(editor.read(cx).error_ranges(cx).is_empty(), "改回原文也不会把旧标记画回来");
        })
        .unwrap();
        // 再执行一次：开始时清掉，结束后重新标上。
        run(cx);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().unwrap();
            assert_eq!(editor.read(cx).error_ranges(cx).len(), 1);
            // 取消：结果标题显示已取消。
            pane.update(cx, |pane, cx| {
                pane.command("execute-query", cx);
                pane.command("request-cancel", cx);
                assert_eq!(pane.result_timing(), ResultTiming::Cancelling);
            });
            window.render_frame(cx);
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn ctrl_click_hands_the_object_to_the_shell(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        type Seen = Rc<std::cell::RefCell<Vec<(ObjectLink, Option<String>)>>>;
        let seen: Seen = Rc::new(std::cell::RefCell::new(Vec::new()));
        let draft = "select customer from customers where nosuch = 1";
        cx.update_window(window, |_, window, cx| {
            let sink_seen = seen.clone();
            let owner = pane.downgrade();
            pane.update(cx, |pane, cx| {
                pane.plant_customers();
                pane.set_definition_sink(Rc::new(move |link: ObjectLink, cx: &mut App| {
                    // 外壳会回头读查询页（结构页规格）：这里同样读一次，确认不在查询页更新中。
                    let spec = owner.upgrade().and_then(|pane| pane.read(cx).definition_spec(&link));
                    sink_seen.borrow_mut().push((link, spec));
                }));
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().unwrap();
            let at = draft.find("customers").unwrap() + 2;
            assert!(editor.update(cx, |editor, cx| editor.follow_definition_at(at, cx)), "表名可以跳转");
            let unknown = draft.find("nosuch").unwrap() + 2;
            assert!(!editor.update(cx, |editor, cx| editor.follow_definition_at(unknown, cx)), "认不出的名字什么也不做");
        })
        .unwrap();
        cx.run_until_parked();
        let seen = seen.borrow();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0.connection_id, "notes");
        assert_eq!(seen[0].0.database, "main");
        assert_eq!(seen[0].0.name, "customers");
        assert!(seen[0].1.as_deref().is_some_and(|spec| spec.contains("customers")), "{:?}", seen[0].1);
    }

    fn result(sql: &str, status: &str, columns: &[&str], rows: &[&str], affected: Option<u64>, message: &str) -> desk::StatementView {
        desk::StatementView {
            sql: sql.to_owned(),
            sent_sql: None,
            rewrite: None,
            rewrite_anchor: None,
            status: status.to_owned(),
            message: message.to_owned(),
            columns: columns.iter().map(|name| (*name).to_owned()).collect(),
            rows: rows.iter().map(|value| vec![Some((*value).to_owned())]).collect(),
            truncated: false,
            affected,
            elapsed_ms: Some(5),
            error_at: None,
            error_code: None,
            error: None,
            range: None,
            error_mark: None,
            result_set: None,
        }
    }

    /// R8：非查询语句的摘要：语句类型和对象名。
    #[test]
    fn statement_summary_names_the_kind_and_object() {
        assert_eq!(statement_summary("CREATE TABLE IF NOT EXISTS shop.orders (id int)"), ("CREATE TABLE".to_owned(), Some("shop.orders".to_owned())));
        assert_eq!(statement_summary("create or replace view v_orders as select 1"), ("CREATE VIEW".to_owned(), Some("v_orders".to_owned())));
        assert_eq!(statement_summary("CREATE UNIQUE INDEX ix_a ON orders (a)"), ("CREATE INDEX".to_owned(), Some("ix_a".to_owned())));
        assert_eq!(statement_summary("-- note\nALTER TABLE orders ADD COLUMN note text"), ("ALTER TABLE".to_owned(), Some("orders".to_owned())));
        assert_eq!(statement_summary("DROP TABLE IF EXISTS `order_items`"), ("DROP TABLE".to_owned(), Some("order_items".to_owned())));
        assert_eq!(statement_summary("insert into orders values (1)"), ("INSERT".to_owned(), Some("orders".to_owned())));
        assert_eq!(statement_summary("DELETE FROM orders WHERE id = 1"), ("DELETE".to_owned(), Some("orders".to_owned())));
        assert_eq!(statement_summary("CALL shop.touch_nothing()"), ("CALL".to_owned(), Some("shop.touch_nothing".to_owned())));
        assert_eq!(statement_summary("SET @a = 1"), ("SET".to_owned(), None));
        let mut view = result("CREATE TABLE shop.orders (id int)", "ok", &[], &[], Some(0), "");
        view.elapsed_ms = Some(12);
        let line = outcome_summary_line(Locale::En, &view);
        assert!(line.starts_with("CREATE TABLE · shop.orders · 0 affected · "), "{line}");
    }

    /// R8：DDL / 非查询成功结果是摘要卡片，完整 SQL 默认折叠成一行，点击展开；失败时 SQL 保持展开。
    #[gpui_kit::test]
    fn ddl_results_show_a_summary_card_with_collapsed_sql(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let ddl = "CREATE TABLE shop.orders (\n  id int primary key,\n  note text\n)";
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", ddl)), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![result(ddl, "ok", &[], &[], Some(0), "")]);
            });
            window.render_frame(cx);
            assert!(window.find("query-outcome-card").visible(), "成功的 DDL 显示摘要卡片");
            let summary = window.find("query-outcome-summary").label().unwrap_or_default().to_owned();
            assert!(summary.contains("CREATE TABLE") && summary.contains("shop.orders"), "{summary}");
            assert!(window.try_find("query-statement-sql").is_none(), "完整 SQL 默认折叠");
            assert!(window.find("query-statement-sql-line").visible(), "折叠时显示一行");
            window.click("query-statement-sql-toggle", cx);
            window.render_frame(cx);
            assert!(window.find("query-statement-sql").visible(), "点击后展开完整 SQL");
            window.click("query-statement-sql-toggle", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-statement-sql").is_none(), "再点收起");
            // 失败：保持展开，不出摘要卡片。
            pane.update(cx, |pane, _| pane.desk.plant_run(vec![result(ddl, "error", &[], &[], None, "table exists")]));
            window.render_frame(cx);
            assert!(window.try_find("query-outcome-card").is_none());
            assert!(window.find("query-statement-sql").visible(), "失败时 SQL 保持展开");
        })
        .unwrap();
    }

    /// R12：CALL 仍然需要确认，说明换成“将执行存储过程，可能修改数据”；生产环境强调。
    #[test]
    fn procedure_calls_explain_themselves_and_production_is_flagged() {
        use crate::query::risk::{Consequence, RiskKind};
        let call = Consequence { kind: RiskKind::ServerState, object: Some("shop.report_two_sets".to_owned()) };
        let text = risk_panel::statement_consequence_text(Locale::ZhCn, "CALL shop.report_two_sets()", &call);
        assert!(text.contains("将执行存储过程，可能修改数据") && text.contains("shop.report_two_sets"), "{text}");
        let grant = Consequence { kind: RiskKind::ServerState, object: None };
        assert_eq!(risk_panel::statement_consequence_text(Locale::ZhCn, "GRANT SELECT ON t TO u", &grant), risk_panel::consequence_text(Locale::ZhCn, &grant));
        let mut prompt = crate::query::desk::RiskPrompt {
            connection_id: "c".into(),
            connection_name: "demo-uat".into(),
            database: "shop".into(),
            schema: String::new(),
            engine: "mysql".into(),
            environment: "prod".into(),
            statements: Vec::new(),
            passthrough: 0,
            notices: Vec::new(),
        };
        assert!(risk_panel::production(&prompt));
        prompt.environment = "dev".into();
        assert!(!risk_panel::production(&prompt));
    }

    #[gpui_kit::test]
    fn messages_tab_lists_each_statement_and_follows_clicks(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let dir = std::env::temp_dir().join(format!("rillsql-log-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("log.sqlite");
        let config_dir = dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        runtime().spawn(async move {
            let setup = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
                .await
                .unwrap();
            sqlx::query("CREATE TABLE item (id INTEGER PRIMARY KEY, label TEXT)").execute(&setup).await.unwrap();
            sqlx::query("INSERT INTO item (id, label) VALUES (1, 'a'), (2, 'b')").execute(&setup).await.unwrap();
            setup.close().await;
            let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(config_dir.join("connections.sqlite")))));
            services.connections.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
            let _ = tx.send(services);
        });
        let services = rx.recv_timeout(std::time::Duration::from_secs(120)).expect("sqlite setup");
        cx.update(gpui_kit::init);
        let (window, pane) = cx.update(|cx| {
            let bounds = gpui_kit::Bounds { origin: Point::default(), size: size(px(1100.), px(720.)) };
            gpui_kit::open_window(
                WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
                cx,
                |window, cx| cx.new(|cx| QueryPane::new(services, window, cx)),
            )
            .expect("query pane")
        });
        let draft = "SELECT id FROM item;\nUPDATE item SET label = label;\nSELECT *\nFROM missing_table;";
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::En, window, cx);
            });
            window.render_frame(cx);
            pane.update(cx, |pane, cx| pane.command("run-script", cx));
            window.render_frame(cx);
            // 整表 UPDATE 有实际后果：确认面板先挡下整批，确认后才发送。
            assert!(window.find("query-risks").visible(), "有风险语句时要先确认");
            window.click("query-act-confirm-risks", cx);
            window.render_frame(cx);
        })
        .unwrap();
        let done = wait_for_tokio(cx, window, std::time::Duration::from_secs(30), |cx| {
            cx.update(|cx| {
                let pane = pane.read(cx);
                !pane.running() && pane.desk.log().len() == 3
            })
        });
        assert!(done, "执行没有结束：{} {:?}", cx.update(|cx| pane.read(cx).note()), cx.update(|cx| format!("{:?}", pane.read(cx).desk.results())));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let tab = window.find("query-log-tab");
            assert!(tab.visible());
            assert!(tab.label().is_some_and(|label| label.contains("Messages") && label.contains('3')), "{:?}", tab.label());
            window.click("query-log-tab", cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).desk.result_view(), ResultView::Messages);
            let labels: Vec<String> = (0..3).map(|index| window.find(SharedString::from(format!("query-log-{index}"))).label().unwrap_or_default().to_owned()).collect();
            assert!(labels[0].starts_with("Succeeded") && labels[0].contains("Result 1") && labels[0].contains("2 rows") && labels[0].contains(" ms"), "{labels:?}");
            assert!(labels[1].starts_with("Succeeded") && labels[1].contains("Result 2") && labels[1].contains("2 affected"), "{labels:?}");
            assert!(labels[2].starts_with("Failed") && labels[2].contains("Result 3") && labels[2].contains("missing_table"), "失败一条要带错误：{labels:?}");
            for entry in pane.read(cx).desk.log() {
                assert!(entry.elapsed_ms.is_some(), "每条都有耗时：{entry:?}");
            }

            // 点成功的一条：切到它的结果。
            window.click("query-log-0", cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).desk.result_view(), ResultView::Current);
            assert_eq!(pane.read(cx).desk.statement(), 0);
            assert_eq!(pane.read(cx).cell(0, 0, cx), "1", "切到第一条的结果表");

            // 点失败的一条：编辑器选中错误位置（SQLite 没有位置，整条失败语句）。
            window.click("query-log-tab", cx);
            window.render_frame(cx);
            window.click("query-log-2", cx);
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().unwrap();
            assert_eq!(editor.read(cx).selected_text(cx).trim_end_matches(';'), "SELECT *\nFROM missing_table", "跳到失败语句");
            assert_eq!(pane.read(cx).desk.result_view(), ResultView::Messages, "跳错误位置时留在消息页");
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn a_pinned_result_survives_the_next_run_and_closes_by_hand(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 'a'")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![result("select 'a'", "ok", &["v"], &["a"], None, "")]);
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).cell(0, 0, cx), "a");
            assert!(window.try_find("query-pinned-1").is_none());
            // 固定结果走共享的纯图标动作：行内命中档、按钮角色与无障碍名称就位（Tab 可达由
            // ui::kit::control_tests::icon_button_keeps_icon_action_hit_area_role_and_states 守住）。
            let pin = window.find("query-act-pin");
            assert_eq!(pin.role(), Some(gpui_kit::Role::Button), "固定结果是纯图标按钮");
            assert_eq!(pin.label(), Some(i18n::text(Locale::ZhCn, "query.results.pin").as_str()), "固定按钮的无障碍名称");
            assert!((f32::from(pin.bounds().size.width) - kit::HitArea::INLINE).abs() < 0.5, "固定按钮是行内命中档");
            assert!(pin.visible(), "有结果时固定按钮可见");
            window.click("query-act-pin", cx);
            window.render_frame(cx);
            assert!(window.find("query-pinned-1").visible(), "固定后多出一个固定页签");
            assert_eq!(window.find("query-pinned-1").selected(), Some(true));
            assert_eq!(pane.read(cx).cell(0, 0, cx), "a");

            // 再执行一次：固定页签还在、内容不变，新结果落在当前结果页。
            pane.update(cx, |pane, _| pane.desk.plant_run(vec![result("select 'b'", "ok", &["v"], &["b"], None, "")]));
            window.render_frame(cx);
            assert!(window.find("query-pinned-1").visible(), "固定结果被下一次执行替换掉了");
            assert_eq!(window.find("query-results-tab").selected(), Some(true), "新结果打开在当前结果页");
            assert_eq!(pane.read(cx).cell(0, 0, cx), "b");
            window.click("query-pinned-1", cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).cell(0, 0, cx), "a", "固定结果内容不变");

            // 未固定的结果照旧被替换。
            pane.update(cx, |pane, _| pane.desk.plant_run(vec![result("select 'c'", "ok", &["v"], &["c"], None, "")]));
            window.render_frame(cx);
            assert_eq!(pane.read(cx).cell(0, 0, cx), "c");
            assert_eq!(pane.read(cx).desk.pinned().len(), 1);

            // 手动关闭固定结果。
            window.click("query-pinned-1", cx);
            window.render_frame(cx);
            window.click("query-pinned-close-1", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-pinned-1").is_none(), "固定页签可以手动关闭");
            assert!(pane.read(cx).desk.pinned().is_empty());
            assert_eq!(pane.read(cx).cell(0, 0, cx), "c", "关掉正在看的固定结果后回到当前结果");
        })
        .unwrap();
    }

    fn run_in(pane: &mut QueryPane) -> Ticket {
        let prepared = match pane.desk.begin_run(&pane.services.tasks, RunScope::Script, None) {
            BeginRun::Ready(prepared) => prepared,
            BeginRun::Rejected(reason) => panic!("{reason}"),
            BeginRun::Variables(_) | BeginRun::Risks(_) => panic!("variables"),
        };
        Ticket { tab_id: prepared.tab_id.clone(), token: prepared.token, version: prepared.version }
    }

    #[gpui_kit::test]
    fn a_pinned_result_stays_bound_to_the_database_it_came_from(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "SELECT * FROM thread_items")), Some("q"), Locale::ZhCn, window, cx);
                // 在库 A（main）上执行并固定。
                let ticket = run_in(pane);
                assert!(!pane.apply_run_snapshot(&ticket, Ok(streamed_run("run-1", "ok", &["1"])), cx));
                pane.command("pin-result", cx);
                assert_eq!(pane.desk.pinned().len(), 1);
                assert_eq!(pane.desk.pinned()[0].target.as_ref().map(|target| target.database.as_str()), Some("main"));
                // 标签切到库 B。
                pane.command("database:other", cx);
                assert_eq!(pane.desk.target().map(|target| target.database), Some("other".to_owned()));
                // 先回当前结果，再点固定页签：表格重新绑定。
                pane.command("query-view:current", cx);
            });
            window.render_frame(cx);
            let (target, _) = pane.update(cx, |pane, cx| pane.grid_binding(cx));
            assert_eq!(target.database, "main", "当前结果也仍是产生它的库");
            pane.update(cx, |pane, cx| pane.command("query-view:pinned:1", cx));
            window.render_frame(cx);
            assert_eq!(pane.read(cx).desk.result_view(), ResultView::Pinned(1));
            let (target, writable) = pane.update(cx, |pane, cx| pane.grid_binding(cx));
            assert_eq!(target.connection_id, "notes");
            assert_eq!(target.database, "main", "固定结果不能绑到切换后的库 B");
            assert!(!writable);
            assert_eq!(pane.read(cx).cell(0, 0, cx), "1");

            // 来源无法证明的结果（外部写入）固定后不带连接：表格不会定位，只读。
            pane.update(cx, |pane, cx| {
                let tabs = [bound("q", "SELECT * FROM thread_items"), bound("u", "select 'x'")];
                let _ = pane.sync(&tabs, Some("u"), Locale::ZhCn, window, cx);
                pane.show_sheet(vec!["label".to_owned()], vec![vec!["x".to_owned()]], cx);
                pane.command("pin-result", cx);
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).desk.result_view(), ResultView::Pinned(1));
            assert!(pane.read(cx).desk.pinned()[0].target.is_none());
            let (target, writable) = pane.update(cx, |pane, cx| pane.grid_binding(cx));
            assert!(target.connection_id.is_empty() && target.database.is_empty(), "{target:?}");
            assert!(!writable);
            assert_eq!(pane.read(cx).cell(0, 0, cx), "x");
        })
        .unwrap();
    }

    fn two_statement_run(status: &str, second: &str) -> RunDto {
        let mut run = streamed_run("run-1", status, &["1"]);
        let mut first = run.statements[0].clone();
        first.status = "ok".to_owned();
        first.elapsed_ms = Some(3);
        let mut next = first.clone();
        next.sql = "SELECT 2".to_owned();
        next.status = second.to_owned();
        next.elapsed_ms = None;
        run.statements = vec![first, next];
        run
    }

    #[gpui_kit::test]
    fn a_cancelled_or_failed_run_still_logs_the_statements_that_finished(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "SELECT * FROM thread_items; SELECT 2")), Some("q"), Locale::ZhCn, window, cx);
                // 取消：第一条已完成，第二条还在执行。请求阶段不提前写最终取消记录。
                let ticket = run_in(pane);
                assert!(pane.apply_run_snapshot(&ticket, Ok(two_statement_run("running", "running")), cx));
                pane.command("request-cancel", cx);
                assert_eq!(pane.desk.batch_state(), BatchState::CancelRequested);
                assert!(pane.running(), "取消请求期间仍在等待终态");
                let log = pane.desk.log();
                assert_eq!(log.len(), 1, "{log:?}");
                assert_eq!(log[0].statement, Some(0));
                assert_eq!(log[0].status, "ok");
                assert_eq!(log[0].elapsed_ms, Some(3));
                // 服务器终态到达：逐语句终态保留，第二条为已取消，第一条仍成功。
                assert!(!pane.apply_run_snapshot(&ticket, Ok(two_statement_run("cancelled", "cancelled")), cx));
                let results = pane.desk.results();
                assert_eq!(results[0].state(), StatementState::Ok);
                assert_eq!(results[1].state(), StatementState::Cancelled);
                let log = pane.desk.log();
                assert_eq!(log.len(), 2, "{log:?}");
                assert_eq!((log[1].statement, log[1].status.as_str()), (Some(1), "cancelled"));
                assert!(pane.desk.cancel_summary().is_some());

                // 整次失败（连接中断）：同样先记已完成的语句。
                let ticket = run_in(pane);
                assert!(pane.desk.log().is_empty(), "新一次执行清空消息");
                assert!(pane.desk.stop_run("q", ticket.token, "连接中断"), "没有快照时也要结束");
                let log = pane.desk.log();
                assert_eq!(log.len(), 1, "本次没有快照时不把上一次的结果记进来：{log:?}");
                assert_eq!(log[0].statement, None);

                let ticket = run_in(pane);
                assert!(pane.apply_run_snapshot(&ticket, Ok(two_statement_run("running", "pending")), cx));
                assert!(pane.desk.stop_run("q", ticket.token, "连接中断"));
                let log = pane.desk.log();
                assert_eq!(log.len(), 2, "{log:?}");
                assert_eq!((log[0].statement, log[0].status.as_str()), (Some(0), "ok"));
                assert_eq!((log[1].statement, log[1].status.as_str(), log[1].message.as_str()), (None, "error", "连接中断"));
            });
        })
        .unwrap();
    }

    #[test]
    fn pane_commands_only_act_on_the_active_query() {
        for id in ["pin-result", "toggle-side", "query-view:current", "query-view:pinned:1", "unpin:1", "log:0", "side-mode:object"] {
            assert!(requires_active_query(id), "{id}");
        }
    }

    #[gpui_kit::test]
    fn pane_commands_refuse_a_hidden_query(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let snap = bound("q", "select 1");
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&snap), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![result("select 1", "ok", &["v"], &["1"], None, "")]);
                let _ = pane.sync(std::slice::from_ref(&snap), Some("table-1"), Locale::ZhCn, window, cx);
                assert!(!pane.context_active);
                pane.command("pin-result", cx);
                assert!(pane.desk.pinned().is_empty(), "不得固定隐藏查询的结果");
                assert!(pane.note().contains("不是查询"), "{}", pane.note());
                pane.command("query-view:messages", cx);
                assert_eq!(pane.desk.result_view(), ResultView::Current);
                let before = pane.side.get("q").copied();
                pane.command("toggle-side", cx);
                pane.command("side-mode:object", cx);
                assert_eq!(pane.side.get("q").copied(), before, "不得改隐藏查询的右侧面板");
            });
        })
        .unwrap();
    }

    /// 没有选区时“运行”就是执行当前语句：工具条的第二个按钮给“运行全部”，选中文本后主按钮改说“运行选中”。
    #[gpui_kit::test]
    fn the_run_button_names_what_it_will_run(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&[bound("a", "select 1;\nselect 2;")], Some("a"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            assert_eq!(window.find("query-act-execute-query").label(), Some("运行"));
            assert!(window.try_find("query-act-run-script").is_some(), "运行全部在工具条上");
            assert!(window.try_find("query-act-run-current").is_none(), "不再放一个和“运行”重复的按钮");
            assert!(window.try_find("query-results-empty").is_some(), "空结果页列出三种执行方式");
            let editor = pane.read(cx).editors.get("a").cloned().unwrap();
            editor.update(cx, |editor, cx| editor.select_range(10..18, cx));
            window.render_frame(cx);
            window.render_frame(cx);
            assert_eq!(window.find("query-act-execute-query").label(), Some("运行选中"));
            editor.update(cx, |editor, cx| editor.select_range(2..2, cx));
            window.render_frame(cx);
            window.render_frame(cx);
            assert_eq!(window.find("query-act-execute-query").label(), Some("运行"));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn the_side_panel_switches_views_and_keeps_its_state_per_tab(cx: &mut TestAppContext) {
        use crate::query::assist::ColumnMeta;
        let (window, pane) = open(cx);
        let draft = "select status from customers";
        let a = bound("a", draft);
        let b = bound("b", "select 1;\nselect 2;");
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.plant_customers();
                pane.desk.remember_table_columns(
                    "notes",
                    "main",
                    "",
                    "customers",
                    vec![
                        ColumnMeta { name: "id".to_owned(), type_name: "INTEGER".to_owned(), nullable: Some(false), comment: String::new(), primary: false, foreign_key: false },
                        ColumnMeta { name: "status".to_owned(), type_name: "TEXT".to_owned(), nullable: Some(true), comment: "订单状态".to_owned(), primary: false, foreign_key: false },
                    ],
                );
                let _ = pane.sync(&[a.clone(), b.clone()], Some("a"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            // 宽窗口下右侧面板默认收起，将水平空间留给 SQL 编辑器；点击工具条开关按需展开。
            assert!(window.try_find("query-side-panel").is_none(), "右侧面板默认收起");
            window.click("query-side-toggle", cx);
            window.render_frame(cx);
            let panel = window.find("query-side-panel").bounds();
            let editor = window.find("query-editor").bounds();
            assert!(f32::from(editor.origin.x + editor.size.width) <= f32::from(panel.origin.x) + 0.5, "右侧面板在编辑器旁边，不盖住编辑器");
            assert!(window.try_find("query-outline").is_some());
            assert_eq!(window.find("query-side-mode-outline").selected(), Some(true));

            // 切到对象：光标在 customers 上时列出列、类型、可空和注释。
            window.click("query-side-mode-object", cx);
            let editor = pane.read(cx).editors.get("a").cloned().unwrap();
            let at = draft.find("customers").unwrap() + 3;
            editor.update(cx, |editor, cx| editor.select_range(at..at, cx));
            window.render_frame(cx);
            assert!(window.try_find("query-outline").is_none());
            assert!(window.find("query-side-object-name").label().is_some_and(|label| label.contains("customers")));
            let columns: Vec<String> = (0..2).map(|index| window.find(SharedString::from(format!("query-side-column-{index}"))).label().unwrap_or_default().to_owned()).collect();
            assert!(columns[0].contains("id") && columns[0].contains("INTEGER") && columns[0].contains("非空"), "{columns:?}");
            assert!(columns[1].contains("status") && columns[1].contains("TEXT") && columns[1].contains("订单状态"), "{columns:?}");
            // 光标落在列上：信息仍是它所在的表，这一列被标出来。
            let at = draft.find("status").unwrap() + 2;
            editor.update(cx, |editor, cx| editor.select_range(at..at, cx));
            window.render_frame(cx);
            assert_eq!(window.find("query-side-column-1").selected(), Some(true));
            assert_eq!(window.find("query-side-column-0").selected(), Some(false));
            // 认不出的位置说明没有对象。
            editor.update(cx, |editor, cx| editor.select_range(0..0, cx));
            window.render_frame(cx);
            assert!(window.try_find("query-side-object-none").is_some());

            // 另一个标签有自己的状态：b 保持默认收起；在 b 展开后关闭，回到 a 仍是打开的对象页。
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&[a.clone(), b.clone()], Some("b"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("query-side-panel").is_none(), "b 保持默认收起");
            window.click("query-side-toggle", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-outline").is_some(), "b 展开后是默认的大纲页");
            // 收起按钮和工具条开关也是共享的纯图标动作：角色、无障碍名称、命中档一致。
            let close = window.find("query-side-close");
            assert_eq!(close.role(), Some(gpui_kit::Role::Button), "收起是纯图标按钮");
            assert_eq!(close.label(), Some(i18n::text(Locale::ZhCn, "query.side.close").as_str()), "收起按钮的无障碍名称");
            assert!((f32::from(close.bounds().size.width) - kit::HitArea::INLINE).abs() < 0.5, "收起是行内命中档");
            assert_eq!(window.find("query-side-toggle").selected(), Some(true), "面板打开时工具条开关是选中态");
            window.click("query-side-close", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-side-panel").is_none(), "收起后不再画右侧面板");
            assert_ne!(window.find("query-side-toggle").selected(), Some(true), "面板收起后开关不再是选中态");
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&[a.clone(), b.clone()], Some("a"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("query-side-panel").is_some(), "a 的面板状态不受 b 影响");
            assert_eq!(window.find("query-side-mode-object").selected(), Some(true));
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&[a.clone(), b.clone()], Some("b"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("query-side-panel").is_none(), "b 保持收起");
            let toggle = window.find("query-side-toggle");
            assert_eq!(toggle.role(), Some(gpui_kit::Role::Button), "右侧面板开关是纯图标按钮");
            assert_eq!(toggle.label(), Some(i18n::text(Locale::ZhCn, "query.side.toggle").as_str()), "开关的无障碍名称");
            assert!((f32::from(toggle.bounds().size.width) - kit::HitArea::CONTROL).abs() < 0.5, "开关是工具条命中档");
            window.click("query-side-toggle", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-side-panel").is_some(), "工具条按钮重新打开");
            assert_eq!(window.find("query-side-toggle").selected(), Some(true), "重开后开关回到选中态");
        })
        .unwrap();
    }

    /// 自动追加 LIMIT 导致的报错：说明改写、展示实际执行的语句，长错误只在面板里完整出现一次。
    #[gpui_kit::test]
    fn an_auto_rewritten_error_explains_the_rewrite_and_shows_the_sent_sql(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let draft = "select 1;\nselect * from logs where;";
        let statement = "select * from logs where;";
        let start = draft.find("select * from logs").unwrap();
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                let mut failed = result(statement, "error", &[], &[], None, "near \"LIMIT\": syntax error");
                failed.range = Some((start, start + statement.len()));
                failed.error_mark = Some(ErrorMark::Statement);
                failed.sent_sql = Some("select * from logs where LIMIT 101;".to_owned());
                failed.rewrite = Some(AutoRewrite { kind: "limit".to_owned(), at: "select * from logs where".len(), replaced: 0, added: " LIMIT 101".to_owned() });
                pane.desk.plant_run(vec![result("select 1;", "ok", &["n"], &["1"], None, ""), failed]);
                pane.desk.set_statement(1);
                pane.desk.remember_executed_draft();
            });
            window.render_frame(cx);
            let note = window.find("query-rewrite-note").label().unwrap_or_default().to_owned();
            assert!(note.contains("自动改写") && note.contains("LIMIT 101"), "{note}");
            assert_eq!(window.find("query-rewrite-sql").label(), Some("select * from logs where LIMIT 101;"));
            // 结果头只留短状态，完整的错误原文只出现在语句面板里。
            assert_eq!(window.find("query-error-summary").label(), Some("失败"));
            assert_eq!(window.find("query-error-message").label(), Some("near \"LIMIT\": syntax error"));
            // 定位按钮与错误标记一致：选中草稿里的整条语句（驱动没给位置，不伪造精确位置）。
            window.click("query-error-jump-panel", cx);
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().unwrap();
            assert_eq!(editor.read(cx).selected_text(cx), statement, "跳到草稿里的原语句");
            assert_eq!(window.find("query-error-summary").label(), Some("失败"), "跳转后头部仍是短状态");
        })
        .unwrap();
    }

    /// 手写 LIMIT 的报错按原文展示：没有改写说明，也没有“实际执行的语句”。
    #[gpui_kit::test]
    fn a_hand_written_limit_error_gets_no_rewrite_note(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let draft = "select * from logs limit 10;";
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                let mut failed = result(draft, "error", &[], &[], None, "syntax error at or near \"limit\"");
                failed.range = Some((0, draft.len()));
                failed.error_mark = Some(ErrorMark::Statement);
                pane.desk.plant_run(vec![failed]);
                pane.desk.remember_executed_draft();
            });
            window.render_frame(cx);
            assert!(window.try_find("query-rewrite").is_none(), "手写 LIMIT 不附加改写说明");
            assert!(window.try_find("query-rewrite-note").is_none());
            assert_eq!(window.find("query-error-message").label(), Some("syntax error at or near \"limit\""));
            // 消息页同样不带改写说明。
            window.click("query-log-tab", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-log-rewrite-0").is_none());
            assert!(window.find("query-log-0").label().unwrap_or_default().contains("syntax error"));
        })
        .unwrap();
    }

    /// 消息页：失败的改写语句各带一次说明和实际语句，同一段长错误不重复堆两条。
    #[gpui_kit::test]
    fn the_message_page_shows_the_rewrite_once_without_stacking_the_same_error(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let draft = "select * from logs where;";
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                let mut failed = result(draft, "error", &[], &[], None, "near \"LIMIT\": syntax error");
                failed.sent_sql = Some("select * from logs where LIMIT 101;".to_owned());
                failed.rewrite = Some(AutoRewrite { kind: "limit".to_owned(), at: draft.len() - 1, replaced: 0, added: " LIMIT 101".to_owned() });
                pane.desk.plant_run(vec![failed]);
            });
            window.render_frame(cx);
            window.click("query-log-tab", cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).desk.log().len(), 1, "一次失败只记一条");
            let note = window.find("query-log-rewrite-0").label().unwrap_or_default().to_owned();
            assert!(note.contains("自动改写") && note.contains("LIMIT 101"), "{note}");
            assert_eq!(window.find("query-log-sent-0").label(), Some("select * from logs where LIMIT 101;"));
            let entry = window.find("query-log-0").label().unwrap_or_default().to_owned();
            assert_eq!(entry.matches("near \"LIMIT\": syntax error").count(), 1, "同一段长错误只出现一次：{entry}");
            assert_eq!(entry.matches("自动改写").count(), 1, "{entry}");
        })
        .unwrap();
    }

    /// 1360/900/640：改写说明、实际语句、定位按钮与错误标记在每档宽度下都在，且指向同一段范围。
    #[gpui_kit::test]
    fn rewritten_error_evidence_holds_at_1360_900_and_640(cx: &mut TestAppContext) {
        for (width, height) in [(1360., 900.), (900., 900.), (640., 900.)] {
            let (window, pane) = open_sized(cx, width, height);
            let draft = "select 1;\nselect * from logs where;";
            let statement = "select * from logs where;";
            let start = draft.find("select * from logs").unwrap();
            cx.update_window(window, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                    let mut failed = result(statement, "error", &[], &[], None, "near \"LIMIT\": syntax error");
                    failed.range = Some((start, start + statement.len()));
                    failed.error_mark = Some(ErrorMark::Statement);
                    failed.sent_sql = Some("select * from logs where LIMIT 101;".to_owned());
                    failed.rewrite = Some(AutoRewrite { kind: "limit".to_owned(), at: "select * from logs where".len(), replaced: 0, added: " LIMIT 101".to_owned() });
                    pane.desk.plant_run(vec![result("select 1;", "ok", &["n"], &["1"], None, ""), failed]);
                    pane.desk.set_statement(1);
                    pane.desk.remember_executed_draft();
                });
                window.render_frame(cx);
                let note = window.find("query-rewrite-note");
                assert!(note.visible(), "{width}: 改写说明要可见");
                assert!(note.label().unwrap_or_default().contains("LIMIT 101"), "{width}: {:?}", note.label());
                assert_eq!(window.find("query-rewrite-sql").label(), Some("select * from logs where LIMIT 101;"));
                let jump = window.find("query-error-jump-panel");
                assert!(jump.visible(), "{width}: 定位按钮要可见");
                assert_eq!(window.find("query-error-summary").label(), Some("失败"));
                // 定位和错误标记是同一段范围：跳过去选中的就是整条失败语句。
                window.click("query-error-jump-panel", cx);
                window.render_frame(cx);
                let editor = pane.read(cx).editors.get("q").cloned().unwrap();
                assert_eq!(editor.read(cx).selected_text(cx), statement, "{width}: 跳转范围和错误标记一致");
            })
            .unwrap();
        }
    }

    /// 外壳 + 查询页：键位绑定和工作台动作都按生产路径安装，用来验真实键击的路由。
    fn open_shell(cx: &mut TestAppContext) -> (gpui_kit::AnyWindowHandle, Entity<crate::app::shell::Workbench>) {
        let dir = std::env::temp_dir().join(format!("rillsql-comment-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
        cx.update(gpui_kit::init);
        let (window, view) = cx.update(|cx| {
            let bounds = gpui_kit::Bounds { origin: Point::default(), size: size(px(1100.), px(720.)) };
            gpui_kit::open_window(
                WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
                cx,
                |window, cx| cx.new(|cx| crate::app::shell::Workbench::with_services(window, cx, services, false)),
            )
            .expect("workbench")
        });
        cx.update(|cx| {
            crate::app::bind_keys(cx);
            crate::app::install_workbench_actions(cx, &view);
        });
        (window, view)
    }

    /// 外壳里用真实键击走一遍：Ctrl/⌘+/ 只改有焦点的 SQL 编辑器，草稿同步、不执行查询，
    /// 焦点离开编辑器后同一条快捷键不再改写文本。
    #[gpui_kit::test]
    fn the_comment_shortcut_only_edits_the_focused_sql_editor(cx: &mut TestAppContext) {
        let (window, view) = open_shell(cx);
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| view.perform("new-query", cx));
            window.render_frame(cx);
            // 直接改模型不经过命令：按事件到来整理一次（生产里由通知触发）。
            view.update(cx, |view, cx| {
                view.model.tabs[0].draft = "SELECT 1;".to_owned();
                view.settle(cx);
            });
            window.render_frame(cx);
            assert!(view.read(cx).query_editor_focused(window, cx), "查询编辑器没有拿到焦点");
            assert_eq!(view.read(cx).query_editor_text(cx), "SELECT 1;");
            window.press("secondary-/", cx);
            window.render_frame(cx);
            assert_eq!(view.read(cx).query_editor_text(cx), "-- SELECT 1;", "快捷键没有切换行注释");
        })
        .unwrap();
        // 编辑器改动的通知在这一轮事件结束时到外壳，外壳据此把草稿收回标签（不靠每帧轮询）。
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(view.read(cx).query_draft(cx), "-- SELECT 1;", "草稿跟着编辑器同步");
            assert_eq!(view.read(cx).query_runs(cx), 0, "注释不是执行");
            assert!(!view.read(cx).query_executed(cx));
            // 一次撤销回到切换前：整段只算一次编辑。
            window.press("secondary-z", cx);
            window.render_frame(cx);
            assert_eq!(view.read(cx).query_editor_text(cx), "SELECT 1;");
            // 焦点离开编辑器后，同一条快捷键不改写查询草稿。
            let mut moved = false;
            for _ in 0..8 {
                window.focus_next(cx);
                window.render_frame(cx);
                if !view.read(cx).query_editor_focused(window, cx) {
                    moved = true;
                    break;
                }
            }
            assert!(moved, "Tab 焦点应当能离开编辑器");
            window.press("secondary-/", cx);
            window.render_frame(cx);
            assert_eq!(view.read(cx).query_editor_text(cx), "SELECT 1;", "非编辑器焦点下不该改写文本");
        })
        .unwrap();
    }

    /// R16：⌘⇧/（Ctrl+Shift+/）走生产键位与 QueryPane::command("toggle-block-comment") 的挂起路径：
    /// 无选区时把光标所在语句包进块注释，再按一次去掉；一次撤销回到切换前；不执行查询。
    #[gpui_kit::test]
    fn the_block_comment_shortcut_wraps_the_caret_statement_and_undoes_in_one_step(cx: &mut TestAppContext) {
        let (window, view) = open_shell(cx);
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| view.perform("new-query", cx));
            window.render_frame(cx);
            view.update(cx, |view, cx| {
                view.model.tabs[0].draft = "SELECT 1;\nSELECT a,\n  b FROM t;".to_owned();
                view.settle(cx);
            });
            window.render_frame(cx);
            assert!(view.read(cx).query_editor_focused(window, cx), "查询编辑器没有拿到焦点");
            assert_eq!(view.read(cx).query_editor_text(cx), "SELECT 1;\nSELECT a,\n  b FROM t;");
            window.press("secondary-shift-/", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let text = view.read(cx).query_editor_text(cx);
            assert!(text.contains("/* ") && text.contains(" */"), "快捷键没有切换块注释：{text}");
            assert_eq!(view.read(cx).query_draft(cx), text, "草稿跟着编辑器同步");
            assert_eq!(view.read(cx).query_runs(cx), 0, "块注释不是执行");
            assert_eq!(view.read(cx).query_pending_comment(cx), None, "请求已经消耗");
            // 一次撤销回到切换前：整段只算一次编辑。
            window.press("secondary-z", cx);
            window.render_frame(cx);
            assert_eq!(view.read(cx).query_editor_text(cx), "SELECT 1;\nSELECT a,\n  b FROM t;");
            // 再按一次加上、第三次去掉：恢复原样。
            window.press("secondary-shift-/", cx);
            window.render_frame(cx);
            assert_eq!(view.read(cx).query_editor_text(cx), text);
            window.press("secondary-shift-/", cx);
            window.render_frame(cx);
            assert_eq!(view.read(cx).query_editor_text(cx), "SELECT 1;\nSELECT a,\n  b FROM t;", "再按一次去掉块注释");
        })
        .unwrap();
    }

    /// 行注释请求带上发起时的查询标签：那时不是查询工作项就不排，
    /// 排了之后切了标签也要作废，不能落到别的页或别的标签上。
    #[gpui_kit::test]
    fn a_comment_request_is_scoped_to_the_query_it_was_issued_for(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let a = bound("a", "SELECT 1;");
        let b = bound("b", "SELECT 2;");
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&a), Some("table-1"), Locale::ZhCn, window, cx);
                assert!(!pane.context_active, "表格工作项激活时查询上下文必须关闭");
                pane.command("toggle-comment", cx);
                assert_eq!(pane.pending_comment_request(), None, "非查询页面不排注释请求");
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).editor_text(cx), "SELECT 1;", "隐藏的查询草稿不被改写");
        })
        .unwrap();

        // 两个标签先都建立起编辑器，后面的切标签才在同一个窗口里发生。
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&[a.clone(), b.clone()], Some("a"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
        })
        .unwrap();

        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.command("toggle-comment", cx);
                assert_eq!(pane.pending_comment_request(), Some("a"), "活动查询才排请求");
                // 下一帧之前切到另一个查询标签：这次请求不属于它，必须作废，
                // 不能顺手注释新标签的草稿（它的编辑器也真的有焦点）。
                let _ = pane.sync(&[a.clone(), b.clone()], Some("b"), Locale::ZhCn, window, cx);
            });
            let editor_b = pane.read(cx).editors.get("b").cloned().expect("b 的编辑器");
            editor_b.update(cx, |editor, cx| editor.focus(window, cx));
            window.render_frame(cx);
            assert!(editor_b.read(cx).is_focused(window, cx), "b 的编辑器确实有焦点");
            assert_eq!(editor_b.read(cx).value(cx), "SELECT 2;", "请求不写到发起之后的标签上");
            assert_eq!(pane.read(cx).pending_comment_request(), None, "请求已经消耗掉");
        })
        .unwrap();
    }

    /// R10：在表格工作项里按 Ctrl/⌘+/ 什么都不排；切回查询时草稿与编辑器文本原样。
    #[gpui_kit::test]
    fn the_comment_shortcut_leaves_nothing_behind_on_another_work_item(cx: &mut TestAppContext) {
        // 打开表格工作项会真的排队连库任务：允许执行器停车，测试才确定。
        cx.executor().allow_parking();
        let (window, view) = open_shell(cx);
        let query = cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| view.perform("new-query", cx));
            window.render_frame(cx);
            view.update(cx, |view, _| {
                let query = view.model.active_tab.clone().expect("query item");
                view.model.set_query_target(&query, Some("notes".to_owned()), Some("笔记".to_owned()), Some("main".to_owned()), Some("sqlite".to_owned()));
                view.model.tabs.iter_mut().find(|tab| tab.id == query).unwrap().draft = "SELECT 1;".to_owned();
                query
            })
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(view.read(cx).query_editor_focused(window, cx), "查询编辑器没有拿到焦点");
            assert_eq!(view.read(cx).query_editor_text(cx), "SELECT 1;");
        })
        .unwrap();
        // 切到表格工作项：查询面板隐藏，同一条快捷键不给查询留任何请求。
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| view.perform("open-table:notes|笔记|main||customers|sqlite|dev", cx));
            window.render_frame(cx);
            assert_ne!(view.read(cx).model.active_tab.as_deref(), Some(query.as_str()), "表格工作项已经激活");
            window.press("secondary-/", cx);
            window.render_frame(cx);
            assert_eq!(view.read(cx).query_pending_comment(cx), None, "非查询页面不排注释请求");
        })
        .unwrap();
        // 切回查询：没有残留的请求，草稿和编辑器文本都不变。
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, _| assert!(view.model.activate_item(&query), "切回查询工作项"));
            window.render_frame(cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.update_window(window, |_, _, cx| {
            assert_eq!(view.read(cx).model.active_tab.as_deref(), Some(query.as_str()), "回到查询工作项");
            assert_eq!(view.read(cx).query_editor_text(cx), "SELECT 1;", "非查询页面的快捷键不能在回到查询时补执行");
            assert_eq!(view.read(cx).query_pending_comment(cx), None);
        })
        .unwrap();
    }

    /// 多结果页签用语句快照生成标题：切换页签看到的结果与标题一致，
    /// 之后编辑草稿不会改写既有结果的标题。
    #[gpui_kit::test]
    fn result_tabs_carry_semantic_titles_that_survive_draft_edits(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let draft = "SELECT * FROM customers; SELECT * FROM orders;";
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![
                    result("SELECT * FROM customers", "ok", &["id"], &["1"], None, ""),
                    result("SELECT * FROM orders", "ok", &["id"], &["2"], None, ""),
                ]);
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).desk.results().len(), 2, "两条语句的结果应当都在");
            assert_eq!(window.find("query-act-statement-0").label(), Some("SELECT · customers"));
            assert_eq!(window.find("query-act-statement-1").label(), Some("SELECT · orders"));
            assert_eq!(pane.read(cx).cell(0, 0, cx), "1");
            window.click("query-act-statement-1", cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).desk.statement(), 1);
            assert_eq!(pane.read(cx).cell(0, 0, cx), "2", "标题对应的就是这条语句的结果");
            // 继续编辑草稿：既有结果的标题只认执行时的快照。
            let editor = pane.read(cx).editors.get("q").cloned().unwrap();
            editor.update(cx, |editor, cx| editor.set_sql("SELECT * FROM audit_log", window, cx));
            window.render_frame(cx);
            assert_eq!(window.find("query-act-statement-0").label(), Some("SELECT · customers"));
            assert_eq!(window.find("query-act-statement-1").label(), Some("SELECT · orders"));
        })
        .unwrap();
    }

    /// 结果区按标签有普通、全屏、收起三种布局：全屏时编辑器不画，Esc 退出，选区保留；
    /// 收起后再运行自动展开；没有结果时全屏按钮禁用；各标签的布局与分割比例互不影响。
    #[gpui_kit::test]
    fn result_area_maximizes_collapses_and_restores_per_tab(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            let tabs = vec![bound("q", "SELECT * FROM customers"), bound("r", "SELECT * FROM orders")];
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&tabs, Some("q"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            // 没有结果：全屏按钮禁用，命令也不切换布局。
            assert_eq!(window.find("query-act-result-maximize").disabled(), Some(true));
            pane.update(cx, |pane, cx| pane.command("result-maximize", cx));
            assert_eq!(pane.read(cx).result_layout(), ResultLayout::Normal);
            assert!(window.try_find("query-editor").is_some());

            pane.update(cx, |pane, cx| {
                pane.desk.plant_run(vec![result("SELECT * FROM customers", "ok", &["id"], &["1", "2", "3"], None, "")]);
                cx.notify();
            });
            window.render_frame(cx);
            assert_ne!(window.find("query-act-result-maximize").disabled(), Some(true));
            let grid = pane.read(cx).grid.entity_id();
            pane.update(cx, |pane, cx| pane.grid.update(cx, |grid, cx| grid.select_for_menu(2, 0, cx)));
            window.click("query-act-result-maximize", cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).result_layout(), ResultLayout::Maximized);
            assert!(window.try_find("query-editor").is_none(), "全屏时编辑器不可见");
            assert!(window.try_find("query-results").is_some());
            assert_eq!(pane.read(cx).grid.entity_id(), grid, "同一个表格实体：滚动位置不丢");
            assert_eq!(pane.read(cx).grid.read(cx).focus_cell(), Some((2, 0)), "选区保留");
            // Esc 退出全屏：选区仍在。
            assert!(pane.update(cx, |pane, cx| pane.handle_escape(cx)));
            window.render_frame(cx);
            assert_eq!(pane.read(cx).result_layout(), ResultLayout::Normal);
            assert!(window.try_find("query-editor").is_some());
            assert_eq!(pane.read(cx).grid.read(cx).focus_cell(), Some((2, 0)), "退出全屏后选区仍在");
            assert!(!pane.update(cx, |pane, cx| pane.handle_escape(cx)), "普通布局下 Esc 不归结果区");
            pane.update(cx, |pane, cx| pane.command("result-maximize", cx));
            // 另一个标签不受影响。
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&tabs, Some("r"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).result_layout(), ResultLayout::Normal);
            assert!(window.try_find("query-editor").is_some());
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&tabs, Some("q"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).result_layout(), ResultLayout::Maximized, "切回来仍是这个标签自己的布局");
            pane.update(cx, |pane, cx| pane.command("result-maximize", cx));
            window.render_frame(cx);
            assert_eq!(pane.read(cx).result_layout(), ResultLayout::Normal, "再按一次退出全屏");

            // 收起：只剩编辑器与底部细栏；再运行自动展开。
            window.click("query-act-result-collapse", cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).result_layout(), ResultLayout::Collapsed);
            assert!(window.try_find("query-results").is_none());
            assert_eq!(window.find("query-results-collapsed").label().map(str::to_owned), Some(i18n::fill(&i18n::text(Locale::ZhCn, "query.results.collapsedBar"), &[("count", "3")])));
            pane.update(cx, |pane, cx| pane.command("run-script", cx));
            window.render_frame(cx);
            assert_eq!(pane.read(cx).result_layout(), ResultLayout::Normal, "收起后运行查询自动恢复");
            assert!(window.try_find("query-results").is_some());

            // 细栏点一下也能展开。
            pane.update(cx, |pane, cx| pane.command("result-collapse", cx));
            window.render_frame(cx);
            window.click("query-results-collapsed", cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).result_layout(), ResultLayout::Normal);

            // 分割比例与方向按标签各自保存。
            pane.update(cx, |pane, cx| {
                pane.split_ratios.insert("q".to_owned(), 0.35);
                pane.toggle_split_axis(cx);
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).split_axis(), SplitAxis::Horizontal);
            assert!((pane.read(cx).split_ratio() - 0.35).abs() < 0.001);
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(&tabs, Some("r"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).split_axis(), SplitAxis::Vertical, "每个标签一份分栏方向");
            assert!((pane.read(cx).split_ratio() - DEFAULT_SPLIT_RATIO).abs() < 0.001, "每个标签一份分割比例");
        })
        .unwrap();
    }

    /// 消息页的 SQL 单行截断显示，悬停提示与可读名称给出保留换行的全文。
    #[gpui_kit::test]
    fn message_rows_expose_the_full_sql_behind_the_truncated_line(cx: &mut TestAppContext) {
        let (window, pane) = open_sized(cx, 640., 600.);
        let long = format!("SELECT id,\n       {}\nFROM customers", (0..40).map(|i| format!("column_{i}")).collect::<Vec<_>>().join(", "));
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", &long)), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![result(&long, "ok", &["id"], &["1"], None, "")]);
                pane.command("query-view:messages", cx);
            });
            window.render_frame(cx);
            assert_eq!(window.find("query-log-sql-0").label().map(str::to_owned), Some(long.clone()), "全文保留换行");
            window.hover("query-log-sql-0", cx);
            window.render_frame(cx);
        })
        .unwrap();
    }

    /// 结果区菜单：复制 SQL 与消息、关闭结果；关闭结果只隐藏结果区，展开后仍是原来的结果。
    #[gpui_kit::test]
    fn results_menu_commands_copy_and_close_the_current_result(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "SELECT * FROM customers")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![result("SELECT * FROM customers", "ok", &["id"], &["1"], None, "")]);
            });
            window.render_frame(cx);
            let facts = pane.read(cx).results_menu_facts();
            assert!(facts.has_result && facts.has_sql && facts.has_messages);
            pane.update(cx, |pane, cx| pane.command("result-copy-sql", cx));
            assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("SELECT * FROM customers"));
            pane.update(cx, |pane, cx| pane.command("result-copy-messages", cx));
            let messages = cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
            assert!(messages.contains("SELECT * FROM customers"), "{messages}");
            pane.update(cx, |pane, cx| pane.command("result-maximize", cx));
            pane.update(cx, |pane, cx| pane.command("result-close", cx));
            window.render_frame(cx);
            // 关闭结果只把结果区让给编辑器：结果不删，编辑器铺到底部，细栏能把原结果带回来。
            assert_eq!(pane.read(cx).desk.results().len(), 1, "关闭结果不丢结果");
            assert_eq!(pane.read(cx).result_layout(), ResultLayout::Collapsed);
            assert!(window.try_find("query-results").is_none());
            assert!(window.try_find("query-editor").is_some());
            assert!(pane.read(cx).results_menu_facts().has_result);
            window.click("query-results-collapsed", cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).result_layout(), ResultLayout::Normal);
            assert!(window.try_find("query-results-empty").is_none());
            assert_eq!(pane.read(cx).cell(0, 0, cx), "1", "展开后仍是原来的结果");
        })
        .unwrap();
    }

    /// 固定结果用固定时那份快照的标题：手动重命名优先，清空回到自动标题，
    /// 快照不随后续执行或编辑改变。
    #[gpui_kit::test]
    fn a_pinned_result_keeps_its_snapshot_title_and_takes_a_manual_one(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "SELECT * FROM customers")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![result("SELECT * FROM customers", "ok", &["id"], &["1"], None, "")]);
            });
            window.render_frame(cx);
            window.click("query-act-pin", cx);
            window.render_frame(cx);
            assert_eq!(window.find("query-pinned-1").label(), Some("SELECT · customers"), "固定页签用快照标题");
            // 再执行别的语句：固定页签保留固定时的标题。
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "SELECT * FROM orders")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![result("SELECT * FROM orders", "ok", &["id"], &["2"], None, "")]);
                assert!(pane.desk.rename_pin(1, "订单预览"));
            });
            window.render_frame(cx);
            assert_eq!(window.find("query-pinned-1").label(), Some("订单预览"), "手动命名优先");
            assert_eq!(window.find("query-results-tab").label(), Some("SELECT · orders"));
            // 清空手动名称：回到这份快照的自动标题。
            pane.update(cx, |pane, _| {
                assert!(pane.desk.rename_pin(1, "   "));
            });
            window.render_frame(cx);
            assert_eq!(window.find("query-pinned-1").label(), Some("SELECT · customers"), "清空后恢复快照标题");
        })
        .unwrap();
    }

    /// R11：同批两条同名语句各自带序号标题；固定第二条后，固定页签的标题与固定前那一页逐字一致，
    /// 手动重命名优先，清空后仍回到这份批内标题。
    #[gpui_kit::test]
    fn a_pinned_tab_keeps_the_ordinal_title_of_the_page_it_was_pinned_from(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "SELECT * FROM t; SELECT * FROM t;")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![
                    result("SELECT * FROM t", "ok", &["id"], &["1"], None, ""),
                    result("SELECT * FROM t", "ok", &["id"], &["2"], None, ""),
                ]);
                pane.desk.set_statement(1);
            });
            window.render_frame(cx);
            assert_eq!(window.find("query-act-statement-0").label(), Some("SELECT · t (1)"), "同批重名靠序号区分");
            assert_eq!(window.find("query-act-statement-1").label(), Some("SELECT · t (2)"));
            let current = window.find("query-act-statement-1").label().unwrap().to_owned();
            window.click("query-act-pin", cx);
            window.render_frame(cx);
            assert_eq!(
                window.find("query-pinned-1").label(),
                Some(current.as_str()),
                "固定页签与固定前的那一页逐字一致"
            );
            pane.update(cx, |pane, _| assert!(pane.desk.rename_pin(1, "订单预览")));
            window.render_frame(cx);
            assert_eq!(window.find("query-pinned-1").label(), Some("订单预览"), "手动命名优先");
            pane.update(cx, |pane, _| assert!(pane.desk.rename_pin(1, "  ")));
            window.render_frame(cx);
            assert_eq!(
                window.find("query-pinned-1").label(),
                Some(current.as_str()),
                "清空后回到批内自动标题，不是按单条语句重算的「SELECT · t」"
            );
        })
        .unwrap();
    }

    /// 页签多到放不下时，切到的当前页签自己滚进视口；关闭不改变其余页签的顺序。
    #[gpui_kit::test]
    fn the_active_result_tab_scrolls_into_view_and_closing_keeps_the_rest(cx: &mut TestAppContext) {
        let (window, pane) = open_sized(cx, 640., 720.);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "SELECT * FROM t")), Some("q"), Locale::ZhCn, window, cx);
                // 每次执行后固定一条：页签多到 640 放不下。
                for _ in 0..8 {
                    pane.desk.plant_run(vec![result("SELECT * FROM t", "ok", &["id"], &["1"], None, "")]);
                    pane.desk.pin_current();
                }
                assert_eq!(pane.desk.pinned().len(), 8);
            });
            window.render_frame(cx);
            // 切到最左边的固定页签，再切回最后一个：列表每次都把当前项滚进视口。
            pane.update(cx, |pane, cx| pane.command("query-view:pinned:1", cx));
            window.render_frame(cx);
            let list = window.find("query-result-tab-list").bounds();
            let first = window.find("query-pinned-1").bounds();
            assert!(
                f32::from(first.origin.x) >= f32::from(list.origin.x) - 0.5
                    && f32::from(first.origin.x + first.size.width) <= f32::from(list.origin.x + list.size.width) + 0.5,
                "第一个固定页签滚回视口内"
            );
            pane.update(cx, |pane, cx| pane.command("query-view:pinned:8", cx));
            window.render_frame(cx);
            let list = window.find("query-result-tab-list").bounds();
            let last = window.find("query-pinned-8").bounds();
            assert!(window.find("query-pinned-8").visible(), "最后一个固定页签要能看到");
            assert!(
                f32::from(last.origin.x) >= f32::from(list.origin.x) - 0.5
                    && f32::from(last.origin.x + last.size.width) <= f32::from(list.origin.x + list.size.width) + 0.5,
                "当前页签完整落在列表视口内（tab {}..{} / list {}..{}）",
                f32::from(last.origin.x),
                f32::from(last.origin.x + last.size.width),
                f32::from(list.origin.x),
                f32::from(list.origin.x + list.size.width)
            );
            pane.update(cx, |pane, cx| pane.command("unpin:8", cx));
            window.render_frame(cx);
            assert!(window.try_find("query-pinned-8").is_none(), "关闭后页签消失");
            assert!(window.find("query-pinned-7").visible(), "其余页签不受影响");
        })
        .unwrap();
    }

    /// 目标选择弹层：640 窄窗下宽度自适应不越界，↑/↓ 选库、Tab 切换连接、Enter 绑定高亮目标。
    #[gpui_kit::test]
    fn target_picker_supports_keyboard_navigation_and_clamps_to_narrow_640_viewport(cx: &mut TestAppContext) {
        let (window, pane) = open_sized(cx, 640., 720.);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "SELECT 1")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.set_links(vec![
                    desk::OpenLink {
                        id: "pg".into(),
                        name: "Atlas".into(),
                        engine: "postgres".into(),
                        databases: vec!["postgres".into(), "analytics".into(), "billing".into()],
                        environment: String::new(),
                    },
                    desk::OpenLink {
                        id: "my".into(),
                        name: "Hermes".into(),
                        engine: "mysql".into(),
                        databases: vec!["shop".into(), "warehouse".into()],
                        environment: String::new(),
                    },
                ]);
                pane.target_choices = vec![
                    super::target::TargetChoice {
                        id: "pg".into(),
                        name: "Atlas".into(),
                        engine: "postgres".into(),
                        connected: true,
                        databases: vec!["postgres".into(), "analytics".into(), "billing".into()],
                    },
                    super::target::TargetChoice {
                        id: "my".into(),
                        name: "Hermes".into(),
                        engine: "mysql".into(),
                        connected: true,
                        databases: vec!["shop".into(), "warehouse".into()],
                    },
                ];
                pane.toggle_target_picker(gpui_kit::point(px(580.), px(36.)), cx);
            });
            window.render_frame(cx);
            window.render_frame(cx);
            let pop_bounds = window.find("query-target-popover").bounds();
            assert!(
                f32::from(pop_bounds.size.width) <= 620. && f32::from(pop_bounds.origin.x + pop_bounds.size.width) <= 640.5,
                "640 窄窗下目标选择弹层不越界：{pop_bounds:?}"
            );
            assert_eq!(window.find("query-target-db-pg-postgres").selected(), Some(true));

            // 下键切到第二个库 analytics。
            window.press("down", cx);
            window.render_frame(cx);
            assert_eq!(window.find("query-target-db-pg-analytics").selected(), Some(true));

            // Tab 切到下一条连接 Hermes，右栏重置到首库 shop；再按一次下键选中 warehouse 并回车绑定。
            window.press("tab", cx);
            window.render_frame(cx);
            assert_eq!(window.find("query-target-conn-my").selected(), Some(true));
            assert_eq!(window.find("query-target-db-my-shop").selected(), Some(true));

            window.press("down", cx);
            window.render_frame(cx);
            assert_eq!(window.find("query-target-db-my-warehouse").selected(), Some(true));

            window.press("enter", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-target-popover").is_none(), "回车选定后关闭弹层");
            let chosen = pane.read(cx).desk.target().expect("已绑定新目标");
            assert_eq!(chosen.connection_id, "my");
            assert_eq!(chosen.database, "warehouse");
            let pending_targets = pane.update(cx, |pane, _| std::mem::take(&mut pane.targets));
            assert!(
                pending_targets
                    .iter()
                    .any(|req| req.connection_id.as_deref() == Some("my") && req.database.as_deref() == Some("warehouse")),
                "向外壳同步连接 my 与高亮库 warehouse"
            );
        })
        .unwrap();
    }

    /// 绑定的连接被删掉：外壳送来新的保存清单后，目标按钮立即显示“已不存在”，不再显示成已连接。
    #[gpui_kit::test]
    fn deleting_the_bound_connection_marks_the_target_missing(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, window, cx);
                pane.target_choices = vec![super::target::TargetChoice {
                    id: "notes".into(),
                    name: "笔记".into(),
                    engine: "sqlite".into(),
                    connected: true,
                    databases: vec!["main".into()],
                }];
                pane.targets_known = true;
            });
            window.render_frame(cx);
            assert_eq!(window.find("query-connection").label(), Some("选择连接与库"), "还在的连接照常显示");
            pane.update(cx, |pane, cx| pane.retain_saved_targets(&[], cx));
            window.render_frame(cx);
            assert_eq!(window.find("query-connection").label(), Some("这条连接已不存在，请重新选择执行目标"));
            // 照样点运行：不发出执行，说明原因并直接打开目标选择器。
            pane.update(cx, |pane, cx| pane.command("execute-query", cx));
            window.render_frame(cx);
            assert_eq!(pane.read(cx).desk.executions(), 0, "目标已不存在时不执行");
            assert_eq!(pane.read(cx).desk.active_note(), "这条连接已不存在，请重新选择执行目标");
            assert!(window.try_find("query-target-popover").is_some(), "直接打开选择器让人换目标");
            // 换到一条还在的连接后，“已不存在”的提示随之消失。
            pane.update(cx, |pane, cx| {
                pane.target_choices = vec![super::target::TargetChoice {
                    id: "other".into(),
                    name: "另一条".into(),
                    engine: "sqlite".into(),
                    connected: true,
                    databases: vec!["main".into()],
                }];
                pane.desk.set_links(vec![desk::OpenLink {
                    id: "other".into(),
                    name: "另一条".into(),
                    engine: "sqlite".into(),
                    databases: vec!["main".into()],
                    environment: String::new(),
                }]);
                pane.pick_target("other", "main", cx);
            });
            assert_eq!(pane.read(cx).desk.active_note(), "");
        })
        .unwrap();
    }

    /// 选择器里对未打开连接点“连接”：请求带着发起它的查询工作项一起交给外壳，
    /// 页面只按外壳下发的活动项待连接显示“正在连接”，不是页面全局的待连接状态。
    #[gpui_kit::test]
    fn connecting_an_unopened_target_asks_the_shell_for_the_originating_tab(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, window, cx);
                pane.target_choices = vec![super::target::TargetChoice {
                    id: "pg".into(),
                    name: "Atlas".into(),
                    engine: "postgres".into(),
                    connected: false,
                    databases: Vec::new(),
                }];
                pane.connect_target("pg", cx);
            });
        })
        .unwrap();
        cx.update(|cx| {
            let request = pane.update(cx, |pane, _| pane.take_connect_request()).expect("向外壳请求连接");
            assert_eq!(request.tab_id, "q", "请求带着发起连接的工作项");
            assert_eq!(request.connection_id, "pg");
            assert_eq!(pane.read(cx).pending_target.as_deref(), Some("pg"), "发起项显示正在连接");
            // 外壳下发的待连接只属于当前活动项；切走后下发 None，页面不再替别人显示“正在连接”。
            pane.update(cx, |pane, cx| pane.set_pending_target(None, cx));
            assert_eq!(pane.read(cx).pending_target, None);
        });
    }

    /// 一条连接都没有时，选择器说清楚“还没有连接”并给出新建入口，而不是“没有匹配的连接”。
    /// 绑定的连接已经被删掉时，目标按钮用警示态说明，而不是看起来一切正常。
    #[gpui_kit::test]
    fn the_target_picker_offers_a_new_connection_when_there_are_none(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, window, cx);
                pane.adopt_navigation(&[], Vec::new(), cx);
                pane.toggle_target_picker(gpui_kit::point(px(580.), px(36.)), cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("query-target-empty").is_some(), "空清单给出说明");
            assert!(window.try_find("query-target-new-connection").is_some(), "并给出新建连接的入口");
            let button = window.find("query-connection");
            assert_eq!(button.label(), Some("这条连接已不存在，请重新选择执行目标"), "绑定的 notes 已不在清单里");
            window.click("query-target-new-connection", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-target-popover").is_none(), "点新建后关闭弹层");
        })
        .unwrap();
    }

    /// SQLite 的 EXPLAIN QUERY PLAN 结果：每个 detail 一个顶层节点，按给定顺序成为前序下标。
    fn plan_sheet(details: &[&str]) -> desk::StatementView {
        let mut view = result("EXPLAIN QUERY PLAN select * from a", "ok", &["id", "parent", "notused", "detail"], &[], None, "");
        view.rows = details
            .iter()
            .enumerate()
            .map(|(index, detail)| vec![Some((index + 2).to_string()), Some("0".to_owned()), Some("0".to_owned()), Some((*detail).to_owned())])
            .collect();
        view
    }

    /// 首个节点全表扫描 a，中间是主键查找，最后一个节点全表扫描 z：两条建议分别指向首尾。
    fn long_plan() -> desk::StatementView {
        let mut details = vec!["SCAN a".to_owned()];
        details.extend((1..39).map(|index| format!("SEARCH t{index} USING INTEGER PRIMARY KEY (rowid=?)")));
        details.push("SCAN z".to_owned());
        plan_sheet(&details.iter().map(String::as_str).collect::<Vec<_>>())
    }

    fn plan_state(pane: &Entity<QueryPane>, window: &Window, cx: &App) -> (usize, bool) {
        let pane = pane.read(cx);
        (pane.plan_selected, pane.plan_focus.is_focused(window))
    }

    /// 节点行完整落在计划树的可视区内。
    fn node_in_view(window: &Window, index: usize) -> bool {
        let tree = window.find("query-plan-tree").bounds();
        let node = window.find(SharedString::from(format!("query-plan-node-{index}"))).bounds();
        node.top() >= tree.top() - px(0.5) && node.bottom() <= tree.bottom() + px(0.5)
    }

    fn assert_plan_selected(window: &Window, index: usize, label: &str) {
        let node = window.find(SharedString::from(format!("query-plan-node-{index}")));
        assert_eq!(node.selected(), Some(true), "节点 {index} 应为选中态");
        assert_eq!(window.find("query-plan-detail").label(), Some(label), "详情跟着选中节点 {index}");
        assert!(node_in_view(window, index), "选中节点 {index} 滚进了可视区");
    }

    /// 计划树只有持有焦点时才吃 Up/Down/Home/End：点节点聚焦树，首尾不越界，选中滚进视口、详情同步；
    /// 编辑器有焦点时同样的方向键属于编辑器，不移动计划选中。
    #[gpui_kit::test]
    fn plan_tree_keyboard_moves_the_shared_selection_only_while_focused(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![long_plan()]);
            });
            window.render_frame(cx);
            window.click("plan-view-list", cx);
            window.render_frame(cx);
            assert_plan_selected(window, 0, "a SCAN");
            assert!(!node_in_view(window, 39), "长计划超出可视区，末节点需要滚动才能看到");
            assert_eq!(window.find("query-plan-tree").role(), Some(gpui_kit::Role::Tree));

            // 编辑器持有焦点：方向键和 End 属于编辑器，计划选中不动。
            let editor = pane.read(cx).editors.get("q").cloned().expect("editor");
            editor.update(cx, |editor, cx| editor.focus(window, cx));
            window.render_frame(cx);
            assert!(editor.read(cx).is_focused(window, cx), "编辑器持有焦点");
            for key in ["down", "end"] {
                window.press(key, cx);
            }
            assert_eq!(plan_state(&pane, window, cx), (0, false), "编辑器的键不被计划树抢走");
            assert_eq!(editor.read(cx).value(cx), "select 1", "编辑器草稿不变");

            // 点节点：焦点交给树，选中同一节点。
            window.click("query-plan-node-1", cx);
            assert_eq!(plan_state(&pane, window, cx), (1, true), "点节点选中它并聚焦计划树");
            assert_plan_selected(window, 1, "t1 SEARCH");
            window.press("down", cx);
            assert_plan_selected(window, 2, "t2 SEARCH");
            window.press("up", cx);
            window.press("up", cx);
            assert_plan_selected(window, 0, "a SCAN");
            window.press("up", cx);
            assert_eq!(plan_state(&pane, window, cx), (0, true), "首节点再按 Up 不越界");
            window.press("end", cx);
            assert_plan_selected(window, 39, "z SCAN");
            window.press("down", cx);
            assert_eq!(plan_state(&pane, window, cx), (39, true), "末节点再按 Down 不越界");
            assert!(!node_in_view(window, 0), "到末尾后首节点滚出了视口");
            window.press("home", cx);
            assert_plan_selected(window, 0, "a SCAN");
            // 带修饰键的组合不是树导航，留给外壳和编辑器的快捷键。
            window.press("shift-down", cx);
            assert_eq!(plan_state(&pane, window, cx), (0, true), "Shift+Down 不移动计划选中");
        })
        .unwrap();
    }

    /// 建议行鼠标点击与 Enter 激活走同一条 plan-select；树是紧跟建议之后的唯一 Tab 停靠点；
    /// 计划/原始结果往返保留选中；新结果回到树视图首节点；单节点导航原位不动。
    #[gpui_kit::test]
    fn plan_findings_and_tree_share_one_selection_across_views_and_results(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![long_plan()]);
            });
            window.render_frame(cx);
            window.click("plan-view-list", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-plan-finding-1").is_some(), "两条建议：a 与 z 的全表扫描");

            // 鼠标点建议：跳到末节点并滚进视口；建议行不抢焦点。
            window.click("query-plan-finding-1", cx);
            assert_plan_selected(window, 39, "z SCAN");
            assert!(!pane.read(cx).plan_focus.is_focused(window), "点建议不把焦点挪到树上");

            // 点节点后，Tab 往回一步就是最后一条建议，Enter 激活它，再 Tab 回到树。
            window.click("query-plan-node-37", cx);
            assert_eq!(plan_state(&pane, window, cx), (37, true));
            // 建议行的焦点句柄是隐式的，用“它被激活”观察焦点落在哪一条上。
            window.focus_prev(cx);
            window.render_frame(cx);
            assert_eq!(plan_state(&pane, window, cx), (37, false), "Tab 往回离开计划树");
            window.press("enter", cx);
            assert_plan_selected(window, 39, "z SCAN");
            assert!(!pane.read(cx).plan_focus.is_focused(window), "键盘激活建议后焦点留在建议上");
            window.focus_prev(cx);
            window.render_frame(cx);
            window.press("space", cx);
            assert_plan_selected(window, 0, "a SCAN");
            window.focus_next(cx);
            window.render_frame(cx);
            window.press("enter", cx);
            assert_plan_selected(window, 39, "z SCAN");
            window.focus_next(cx);
            window.render_frame(cx);
            assert_eq!(plan_state(&pane, window, cx), (39, true), "最后一条建议之后紧跟计划树");
            window.press("home", cx);
            assert_plan_selected(window, 0, "a SCAN");
            window.focus_next(cx);
            window.render_frame(cx);
            assert!(!pane.read(cx).plan_focus.is_focused(window), "再 Tab 一次离开计划树");

            // 计划 → 原始结果 → 计划：选中保留，仍在视口里。
            window.click("query-plan-node-1", cx);
            window.press("end", cx);
            window.press("up", cx);
            assert_plan_selected(window, 38, "t38 SEARCH");
            window.click("plan-view-raw", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-plan-tree").is_none(), "原始结果页不画计划树");
            assert_eq!(pane.read(cx).plan_selected, 38);
            window.click("plan-view-list", cx);
            window.render_frame(cx);
            assert_plan_selected(window, 38, "t38 SEARCH");

            // 停在原始结果页时来了新结果：视图选择保留（仍是原始结果），选中回到第一个节点。
            window.click("plan-view-raw", cx);
            pane.update(cx, |pane, _| pane.desk.plant_run(vec![plan_sheet(&["SCAN only"])]));
            window.render_frame(cx);
            assert_eq!(pane.read(cx).plan_mode_now(), plan_view::PlanMode::Raw, "原始结果的选择在会话里保留");
            assert!(window.try_find("query-plan-tree").is_none());
            assert_eq!(pane.read(cx).plan_selected, 0, "新结果从第一个节点开始看");
            window.click("plan-view-list", cx);
            window.render_frame(cx);
            assert_plan_selected(window, 0, "only SCAN");
            assert!(window.try_find("query-plan-node-1").is_none());

            // 单节点：方向键和 Home/End 都留在原位。
            window.click("query-plan-node-0", cx);
            for key in ["down", "up", "end", "home"] {
                window.press(key, cx);
                assert_eq!(plan_state(&pane, window, cx), (0, true), "单节点按 {key} 保持原位");
            }
            assert_plan_selected(window, 0, "only SCAN");
        })
        .unwrap();
    }

    /// 带嵌套的计划：CO-ROUTINE 下挂两个子节点，再并列一个根节点（共 4 个节点、2 条连线）。
    /// 带回实际指标的 PostgreSQL 计划：详情面板比 SQLite 计划高（多个指标卡片 + 原始属性），
    /// 用来复现窄窗口下详情面板占满正文、计划树被压成 0 高度的问题。
    fn pg_analyze_plan() -> desk::StatementView {
        let json = r#"[{"Plan": {"Node Type": "Hash Join", "Join Type": "Inner", "Total Cost": 90.0, "Plan Rows": 1800,
            "Actual Total Time": 12.5, "Actual Rows": 1700, "Actual Loops": 3,
            "Hash Cond": "(o.customer_id = c.id)", "Filter": "(total > 100)",
            "Plans": [{"Node Type": "Seq Scan", "Relation Name": "orders", "Total Cost": 55.0, "Plan Rows": 5000,
                       "Actual Total Time": 4.25, "Actual Rows": 4990, "Actual Loops": 1}]}}]"#;
        let mut view = result(
            "EXPLAIN (ANALYZE, FORMAT JSON) SELECT * FROM orders o JOIN customers c ON c.id = o.customer_id",
            "ok",
            &["QUERY PLAN"],
            &[],
            None,
            "",
        );
        view.rows = vec![vec![Some(json.to_owned())]];
        view
    }

    /// 带问题（建议区非空）的 PostgreSQL 计划：窄窗口下建议区不能把正文（树 + 详情）挤没。
    fn pg_analyze_plan_with_findings() -> desk::StatementView {
        let json = r#"[{"Plan": {"Node Type": "Hash Join", "Join Type": "Inner", "Total Cost": 90.0, "Plan Rows": 1800,
            "Actual Total Time": 12.5, "Actual Rows": 1700, "Actual Loops": 3,
            "Plans": [{"Node Type": "Seq Scan", "Relation Name": "orders", "Total Cost": 55.0, "Plan Rows": 5000,
                       "Filter": "(total > '100'::numeric)",
                       "Actual Total Time": 4.25, "Actual Rows": 4990, "Actual Loops": 1}]}}]"#;
        let mut view = result(
            "EXPLAIN (ANALYZE, FORMAT JSON) SELECT * FROM orders o JOIN customers c ON c.id = o.customer_id",
            "ok",
            &["QUERY PLAN"],
            &[],
            None,
            "",
        );
        view.rows = vec![vec![Some(json.to_owned())]];
        view
    }

    fn join_plan() -> desk::StatementView {
        let mut view = result("EXPLAIN QUERY PLAN select * from v join t1", "ok", &["id", "parent", "notused", "detail"], &[], None, "");
        view.rows = [("2", "0", "CO-ROUTINE v"), ("5", "2", "SCAN t1"), ("9", "2", "SEARCH t2 USING INTEGER PRIMARY KEY (rowid=?)"), ("20", "0", "SCAN v")]
            .iter()
            .map(|(id, parent, detail)| vec![Some((*id).to_owned()), Some((*parent).to_owned()), Some("0".to_owned()), Some((*detail).to_owned())])
            .collect();
        view
    }

    /// 计划视图的选择记入界面偏好：同一数据目录新开的面板沿用上次的选择（单节点计划也不再回到默认列表）。
    #[gpui_kit::test]
    fn plan_view_choice_is_remembered_across_panes(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("rillsql-pane-{}", uuid::Uuid::new_v4()));
        let (window, pane) = open_in(cx, &dir, 1100., 720.);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![join_plan()]);
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).plan_mode_now(), plan_view::PlanMode::Canvas);
            window.click("plan-view-raw", cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).services.state.ui_prefs().get().plan_view.as_deref(), Some("raw"), "选择写进界面偏好");
        })
        .unwrap();
        // 后台写盘：等文件落地（最多 2 秒）。
        let path = dir.join(crate::state::UI_PREFS_FILE);
        for _ in 0..200 {
            if std::fs::read_to_string(&path).is_ok_and(|text| text.contains("raw")) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let (window, pane) = open_in(cx, &dir, 1100., 720.);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![plan_sheet(&["SCAN only"])]);
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).plan_mode_now(), plan_view::PlanMode::Raw, "新面板沿用上次的计划视图");
            assert_eq!(window.find("plan-view-raw").selected(), Some(true));
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 多节点计划默认显示画布：卡片可见、点卡片同步右侧详情并聚焦画布，方向键沿用同一选中；
    /// 缩放按钮钳制在 0.4–2.0、100% 复位、适配后整棵树按不低于可读下限的比例放进视口（放不下的平移）；拖拽平移后松开不选中节点；
    /// 切到列表或原始后再次出结果保持所选视图；没选过视图时单节点计划默认列表，画布中单节点居中。
    #[gpui_kit::test]
    fn plan_canvas_is_the_default_for_multi_node_plans_and_the_choice_is_remembered(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![join_plan()]);
            });
            window.render_frame(cx);
            window.simulate_next_frame(cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).plan_mode_now(), plan_view::PlanMode::Canvas, "多节点默认画布");
            assert_eq!(window.find("plan-view-canvas").selected(), Some(true));
            assert!(window.try_find("query-plan-tree").is_none(), "画布模式不画列表树");
            let canvas = window.find("query-plan-canvas").bounds();
            // 修订 6：结果区较矮时适配停在可读下限：宽度放得下的卡片都在视口内，根卡片从顶部开始可见，
            // 下面放不下的层级平移查看。
            for index in 0..4 {
                let card = window.find(SharedString::from(format!("query-plan-card-{index}"))).bounds();
                assert!(card.left() >= canvas.left() && card.right() <= canvas.right(), "适配后卡片 {index} 水平在视口内 {card:?} {canvas:?}");
            }
            let root = window.find("query-plan-card-0").bounds();
            assert!(root.top() >= canvas.top() && root.bottom() <= canvas.bottom(), "根卡片可见 {root:?} {canvas:?}");
            assert_eq!(window.find("query-plan-card-0").selected(), Some(true));
            assert_eq!(window.find("query-plan-detail").label(), Some("CO-ROUTINE v"));
            let fitted = pane.read(cx).plan_canvas.zoom;
            assert!(fitted <= 1., "自动适配不放大");
            assert!(fitted >= plan_canvas::FIT_MIN_ZOOM, "自动适配不低于可读下限：{fitted}");

            // 点卡片：选中同步到详情，画布持有焦点，方向键照常导航。下层卡片先用滚轮平移到视口里。
            let below = (window.find("query-plan-card-2").bounds().bottom() - canvas.bottom()).as_f32() + 8.;
            if below > 0. {
                window.scroll("query-plan-canvas", gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-below))), cx);
                window.render_frame(cx);
            }
            window.click("query-plan-card-2", cx);
            window.render_frame(cx);
            assert_eq!(plan_state(&pane, window, cx), (2, true));
            assert_eq!(window.find("query-plan-card-2").selected(), Some(true));
            assert_eq!(window.find("query-plan-detail").label(), Some("t2 SEARCH"));
            window.press("down", cx);
            window.render_frame(cx);
            assert_eq!(window.find("query-plan-detail").label(), Some("v SCAN"));

            // 缩放工具条。
            let zoom = |cx: &App| pane.read(cx).plan_canvas.zoom;
            window.click("plan-canvas-reset", cx);
            assert_eq!(zoom(cx), 1.);
            for _ in 0..8 {
                window.click("plan-canvas-zoom-in", cx);
            }
            assert_eq!(zoom(cx), plan_canvas::ZOOM_MAX);
            for _ in 0..12 {
                window.click("plan-canvas-zoom-out", cx);
            }
            assert_eq!(zoom(cx), plan_canvas::ZOOM_MIN);
            window.click("plan-canvas-fit", cx);
            window.render_frame(cx);
            assert!((zoom(cx) - fitted).abs() < 1e-4, "适配回到能放下整棵树的比例：{} vs {fitted}", zoom(cx));

            // 滚轮平移；拖拽平移后松开不算点击。
            let before = (pane.read(cx).plan_canvas.pan_x, pane.read(cx).plan_canvas.pan_y);
            window.scroll("query-plan-canvas", gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-30.))), cx);
            assert_eq!(pane.read(cx).plan_canvas.pan_y, before.1 - 30., "滚轮上下平移画布");
            let card = window.find("query-plan-card-0").bounds();
            let from = card.center();
            window.drag(from, from + gpui_kit::point(px(40.), px(25.)), cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).plan_canvas.pan_x, before.0 + 40., "拖拽平移");
            assert_eq!(pane.read(cx).plan_selected, 3, "拖拽松开不改选中");

            // 切到列表：再次出结果保持列表；切到原始同理。
            window.click("plan-view-list", cx);
            pane.update(cx, |pane, _| pane.desk.plant_run(vec![join_plan()]));
            window.render_frame(cx);
            assert!(window.try_find("query-plan-tree").is_some(), "列表的选择在新结果上保留");
            assert!(window.try_find("query-plan-canvas").is_none());
            window.click("plan-view-canvas", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-plan-canvas").is_some());
        })
        .unwrap();

        // 新的面板（没选过视图）：单节点计划默认列表；切到画布后单节点居中。
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![plan_sheet(&["SCAN only"])]);
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).plan_mode_now(), plan_view::PlanMode::List, "单节点默认列表");
            assert!(window.try_find("query-plan-tree").is_some());
            window.click("plan-view-canvas", cx);
            window.render_frame(cx);
            window.simulate_next_frame(cx);
            window.render_frame(cx);
            let canvas = window.find("query-plan-canvas").bounds();
            let card = window.find("query-plan-card-0").bounds();
            assert!((card.center().x - canvas.center().x).abs().as_f32() < 2. && (card.center().y - canvas.center().y).abs().as_f32() < 2., "单节点在画布中居中：{card:?} {canvas:?}");
        })
        .unwrap();
    }

    /// 修订 6：跨库限定表 `其他库.表 别名` 会请求加载那个库那张表的列，别名列补全因此能用。
    #[test]
    fn cross_database_qualified_tables_request_their_columns() {
        let mut desk = Desk::new();
        desk.new_query();
        desk.open_database("my", "shop", "mysql", "shop");
        let target = desk.target().unwrap();
        let requests = super::statement_metadata_requests(
            "select a. from shop_archive.orders a join customers c on c.id = a.customer_id",
            &target,
            crate::catalog::Engine::Mysql,
            &[],
        );
        let wanted: Vec<(&str, &str, &str)> = requests.iter().map(|(_, _, database, schema, table)| (database.as_str(), schema.as_str(), table.as_str())).collect();
        assert!(wanted.contains(&("shop_archive", "", "orders")), "跨库限定表读那个库：{wanted:?}");
        assert!(wanted.contains(&("shop", "", "customers")), "{wanted:?}");
    }

    /// 导航步进是纯钳制：空计划没有可选节点，越界的旧选中先收回到末节点。
    #[test]
    fn plan_step_clamps_and_rejects_an_empty_plan() {
        assert_eq!(plan_view::step(0, 0, "down"), None, "空计划不建立选中");
        assert_eq!(plan_view::step(0, 1, "down"), Some(0));
        assert_eq!(plan_view::step(9, 3, "up"), Some(1), "旧选中越界时按末节点起步");
        assert_eq!(plan_view::step(1, 3, "end"), Some(2));
        assert_eq!(plan_view::step(2, 3, "home"), Some(0));
    }

    /// 只读连接上对 SELECT 与 DML 选择实际执行分析都被拒绝且不发送任何语句；可写连接上有后果的语句仍要确认。
    /// 窄窗口下计划视图不能塌陷：760×820 与 640×800 下画布与列表树都保留可用高度，
    /// 详情面板最多占正文一半（可收缩、内部滚动）；1360 的左右分栏保持不变。
    #[gpui_kit::test]
    fn narrow_plan_view_keeps_the_tree_and_canvas_visible(cx: &mut TestAppContext) {
        // 760×820 / 640×800（交付核验的两档窄窗口）与更矮的 760×640（详情面板必然放不下）。
        for (width, height) in [(760., 820.), (640., 800.), (760., 640.)] {
            let (window, pane) = open_sized(cx, width, height);
            let tab = TabSnap {
                id: "q".into(),
                draft: "select 1".into(),
                connection_id: Some("pg".into()),
                connection_name: Some("pg".into()),
                database: Some("shop".into()),
                engine: Some("postgres".into()),
            };
            cx.update_window(window, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    let _ = pane.sync(std::slice::from_ref(&tab), Some("q"), Locale::ZhCn, window, cx);
                    pane.desk.plant_run(vec![pg_analyze_plan()]);
                });
                window.render_frame(cx);
                window.simulate_next_frame(cx);
                window.render_frame(cx);
                assert!(pane.read(cx).narrow, "{width}px 应进入窄窗口");
                let body = window.find("query-plan").bounds();
                let half = f32::from(body.size.height) * 0.5 + 1.;
                // 画布模式（多节点默认）与列表模式都要看得见节点。
                let canvas = window.find("query-plan-canvas").bounds();
                let detail = window.find("query-plan-detail").bounds();
                assert!(f32::from(canvas.size.height) > 0., "{width}x{height} 画布高度不应为 0：{canvas:?}");
                assert!(f32::from(detail.size.height) <= half, "{width}x{height} 详情面板不应占满正文：{detail:?} / {body:?}");
                window.click("plan-view-list", cx);
                window.render_frame(cx);
                let tree = window.find("query-plan-tree").bounds();
                let detail = window.find("query-plan-detail").bounds();
                assert!(f32::from(tree.size.height) > 0., "{width}x{height} 列表树高度不应为 0：{tree:?}");
                assert!(f32::from(detail.size.height) <= half, "{width}x{height} 详情面板不应占满正文：{detail:?} / {body:?}");
            })
            .unwrap();
        }
        // 有建议区（问题）且窗口很矮：正文（树 + 详情）仍要保留可用高度。
        let (window, pane) = open_sized(cx, 760., 640.);
        let tab = TabSnap {
            id: "q".into(),
            draft: "select 1".into(),
            connection_id: Some("pg".into()),
            connection_name: Some("pg".into()),
            database: Some("shop".into()),
            engine: Some("postgres".into()),
        };
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&tab), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![pg_analyze_plan_with_findings()]);
            });
            window.render_frame(cx);
            window.simulate_next_frame(cx);
            window.render_frame(cx);
            assert!(window.try_find("query-plan-findings").is_some(), "这条计划带建议区");
            let body = window.find("query-plan").bounds();
            let canvas = window.find("query-plan-canvas").bounds();
            assert!(f32::from(canvas.size.height) > 0., "有建议区时画布高度不应为 0：{canvas:?} / {body:?}");
            window.click("plan-view-list", cx);
            window.render_frame(cx);
            let tree = window.find("query-plan-tree").bounds();
            assert!(f32::from(tree.size.height) > 0., "有建议区时列表树高度不应为 0：{tree:?} / {body:?}");
        })
        .unwrap();
        // 1360 保持左右分栏：详情在树的右侧，两者都有宽度。
        let (window, pane) = open_sized(cx, 1360., 900.);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![join_plan()]);
            });
            window.render_frame(cx);
            window.simulate_next_frame(cx);
            window.render_frame(cx);
            assert!(!pane.read(cx).narrow, "1360px 不是窄窗口");
            window.click("plan-view-list", cx);
            window.render_frame(cx);
            let tree = window.find("query-plan-tree").bounds();
            let detail = window.find("query-plan-detail").bounds();
            assert!(f32::from(tree.size.width) > 0. && f32::from(tree.size.height) > 0., "1360px 树应可见：{tree:?}");
            assert!(f32::from(detail.left()) >= f32::from(tree.right()) - 1., "1360px 详情在树的右侧：{detail:?} / {tree:?}");
        })
        .unwrap();
    }

    /// 640 宽度下计划入口的两项菜单必须留在窗口内：它是「实际执行分析」的唯一入口，没有快捷键。
    #[gpui_kit::test]
    fn the_plan_menu_stays_inside_a_640px_window(cx: &mut TestAppContext) {
        let (window, pane) = open_sized(cx, 640., 800.);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::En, window, cx);
            });
            window.render_frame(cx);
            window.click("query-act-explain", cx);
            window.render_frame(cx);
            let size = window.viewport_size();
            let button = window.find("query-act-explain").bounds();
            for id in ["query-act-explain-item-explain", "query-act-explain-item-explain-analyze"] {
                let item = window.find(id).bounds();
                assert!(f32::from(item.left()) >= 0., "{id} 左边界越出窗口：{item:?}");
                assert!(f32::from(item.right()) <= f32::from(size.width) + 0.5, "{id} 右边界越出窗口：{item:?} / {size:?}");
                assert!(
                    f32::from(item.top()) >= 0. && f32::from(item.bottom()) <= f32::from(size.height) + 0.5,
                    "{id} 垂直越出窗口：{item:?} / {size:?}"
                );
                // 菜单右对齐到按钮右缘：按钮贴着窗口右缘时弹层也不会被推到窗口外。
                assert!(
                    f32::from(item.right()) <= f32::from(button.right()) + 1.,
                    "{id} 应右对齐到按钮右缘、不越过它：{item:?} / {button:?}"
                );
            }
        })
        .unwrap();
    }

    /// 判定在视图里完成（`begin`：先看连接只读快照，快照没显示只读时按配置库同步判定一次）：
    /// 拒绝时不弹风险确认、不发起执行。
    #[gpui_kit::test]
    fn analyze_is_refused_on_a_read_only_connection_without_sending_anything(cx: &mut TestAppContext) {
        use crate::connections::model::{ConnectionDraft, SecretInput};
        let dir = std::env::temp_dir().join(format!("rillsql-t13-analyze-{}", uuid::Uuid::new_v4()));
        let (window, pane) = open_in(cx, &dir, 1100., 720.);
        let services = cx.update(|cx| Arc::clone(&pane.read(cx).services));
        // 配置库里存一条只读连接与一条可写连接（不打开会话：拒绝发生在发出任何语句之前）。
        runtime().block_on(async {
            for (id, read_only) in [("ro", true), ("rw", false)] {
                let mut draft = ConnectionDraft::blank(crate::connections::model::Engine::Sqlite);
                draft.id = Some(id.to_owned());
                draft.name = id.to_owned();
                draft.file_path = dir.join(format!("{id}.sqlite")).to_string_lossy().into_owned();
                draft.read_only = read_only;
                services.connections.save(draft, SecretInput::default()).await.expect("保存连接");
            }
        });
        let tab = |connection: &str, draft: &str| TabSnap {
            id: "q".into(),
            draft: draft.into(),
            connection_id: Some(connection.to_owned()),
            connection_name: Some(connection.to_owned()),
            database: Some("shop".into()),
            engine: Some("postgres".into()),
        };
        let refusal = i18n::text(Locale::ZhCn, "query.plan.analyzeReadOnly");
        let update = "UPDATE orders SET total = 0 WHERE id = 1";

        // 快照显示只读（应用服务在读连接列表、保存、删除、导入时更新）：直接在视图里拒绝，
        // 不弹风险确认、不发起执行，一条语句都不发。
        services.query.note_read_only("ro", true);
        services.query.note_read_only("rw", false);
        for draft in ["SELECT * FROM orders", update] {
            cx.update_window(window, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    let _ = pane.sync(std::slice::from_ref(&tab("ro", draft)), Some("q"), Locale::ZhCn, window, cx);
                    pane.explain(ExplainMode::Analyze, cx);
                });
            })
            .unwrap();
            cx.update(|cx| {
                let pane = pane.read(cx);
                assert_eq!(pane.desk.active_note(), refusal, "{draft}");
                assert!(pane.desk.pending_risks().is_none(), "{draft} 不应弹风险确认");
                assert!(!pane.desk.active_running(), "{draft} 不应发起执行");
                assert!(pane.desk.results().is_empty(), "{draft} 不应产生结果");
            });
        }
        assert_eq!(services.query.retained_run_count(), 0, "被拒绝的执行不保留运行记录");

        // 快照里没有这条连接（可能过期）：不靠快照，按配置库同步判定，同样直接拒绝、不弹确认。
        services.query.forget_read_only("ro");
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&tab("ro", update)), Some("q"), Locale::ZhCn, window, cx);
                pane.explain(ExplainMode::Analyze, cx);
            });
        })
        .unwrap();
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert_eq!(pane.desk.active_note(), refusal, "快照没有这条连接时按配置库拒绝");
            assert!(pane.desk.pending_risks().is_none(), "不应弹风险确认");
            assert!(!pane.desk.active_running(), "不应发起执行");
            assert!(pane.desk.results().is_empty(), "不应产生结果");
        });
        assert_eq!(services.query.retained_run_count(), 0, "被拒绝的执行不保留运行记录");

        // 可写连接：有后果的语句仍出现风险确认（确认前一条都不发）。
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&tab("rw", update)), Some("q"), Locale::ZhCn, window, cx);
                pane.explain(ExplainMode::Analyze, cx);
            });
        })
        .unwrap();
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert!(pane.desk.pending_risks().is_some(), "可写连接上有后果的语句仍要确认");
            assert!(!pane.desk.active_running(), "确认之前不发起执行");
        });

        // 可写连接：只读查询的实际分析不受影响，守卫不拦，语句照常生成。
        let writable = crate::application::guard::state_sync(&services.connections, "rw");
        assert!(
            crate::application::guard::analyze_refusal(writable, Locale::ZhCn).is_none(),
            "可写连接不受只读拦截：{writable:?}"
        );
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&tab("rw", "SELECT * FROM orders")), Some("q"), Locale::ZhCn, window, cx);
                assert_eq!(
                    pane.desk.explain_active(ExplainMode::Analyze),
                    Ok("EXPLAIN (ANALYZE, FORMAT JSON) SELECT * FROM orders".to_owned()),
                    "可写连接上只读查询的实际分析照常生成"
                );
            });
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn r4_toolbar_keeps_run_script_placeholder_while_running(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1; select 2;")), Some("q"), Locale::ZhCn, window, cx);
                let _ = pane.desk.begin_run(&pane.services.tasks, RunScope::Script, None);
            });
            window.render_frame(cx);
            assert!(window.try_find("query-act-request-cancel").is_some(), "执行中主按钮切为停止");
            let run_all = window.try_find("query-act-run-script").expect("执行期间运行全部仍应保留占位不跳动");
            assert_eq!(run_all.disabled(), Some(true), "执行期间运行全部应为禁用态");
            assert!(window.try_find("query-act-format").is_some());
            assert!(window.try_find("query-act-explain").is_some());
            assert!(window.try_find("query-side-toggle").is_some());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn r4_sql_save_remembers_path_and_preserves_draft_on_error(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("rillsql-r4-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("saved.sql");
        assert_eq!(default_save_dir(Some(&dir)), dir, "记住上次保存目录");
        assert_ne!(default_save_dir(None), std::env::temp_dir(), "首次保存默认目录不应硬编码临时目录");

        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "SELECT 42;")), Some("q"), Locale::ZhCn, window, cx);
                pane.set_tab_file_path("q", file.clone());
                pane.save_sql_file(cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
        // 等待后台写盘线程完成。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !file.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(15));
            cx.run_until_parked();
        }
        cx.run_until_parked();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "SELECT 42;");
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert_eq!(pane.active_file_path(), Some(file.as_path()));
            assert_eq!(pane.last_save_dir(), Some(dir.as_path()));
            assert_eq!(pane.desk.active_note(), i18n::text(Locale::ZhCn, "query.fileIo.saved"));
        });

        // 写入目录路径失败时保留草稿并展示错误提示。
        let bad_file = dir.clone();
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.set_tab_file_path("q", bad_file.clone());
                pane.save_sql_file(cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while cx.update(|cx| pane.read(cx).desk.active_note() == i18n::text(Locale::ZhCn, "query.fileIo.saved"))
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(15));
            cx.run_until_parked();
        }
        cx.run_until_parked();
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert_eq!(pane.desk.draft(), "SELECT 42;", "保存失败应保留草稿");
            assert!(!pane.desk.active_note().is_empty());
            assert_ne!(pane.desk.active_note(), i18n::text(Locale::ZhCn, "query.fileIo.saved"));
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn r4_target_picker_aligns_switches_columns_and_restores_editor_focus(cx: &mut TestAppContext) {
        let bounds = gpui_kit::Bounds {
            origin: gpui_kit::point(px(200.), px(10.)),
            size: gpui_kit::size(px(180.), px(28.)),
        };
        assert_eq!(target::anchor_for(Some(bounds)), gpui_kit::point(px(200.), px(38.)), "锚点贴齐按钮左下边界");

        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.target_choices = vec![
                    target::TargetChoice {
                        id: "pg".into(),
                        name: "Postgres".into(),
                        engine: "postgres".into(),
                        connected: true,
                        databases: vec!["app".into(), "analytics".into()],
                    },
                    target::TargetChoice {
                        id: "my".into(),
                        name: "MySQL".into(),
                        engine: "mysql".into(),
                        connected: true,
                        databases: vec!["shop".into(), "logs".into()],
                    },
                ];
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, window, cx);
                pane.open_target_picker(cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("query-target-popover").is_some());
            assert_eq!(pane.read(cx).target_picker.column, target::TargetColumn::Databases);

            // 左键切到连接栏，下键切换连接；右键切回数据库栏，下键切换数据库。
            window.press("left", cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).target_picker.column, target::TargetColumn::Connections);
            window.press("down", cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).target_picker.focus.as_deref(), Some("my"));

            window.press("right", cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).target_picker.column, target::TargetColumn::Databases);
            window.press("down", cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).target_picker.db_index, 1);

            // Esc 关闭弹层后，焦点自动回到 SQL 编辑器。
            window.press("escape", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-target-popover").is_none());
            let editor = pane.read(cx).editors.get("q").cloned().expect("editor");
            assert!(editor.read(cx).is_focused(window, cx), "关闭目标选择器后焦点应回到编辑器");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn r4_f6_switches_focus_between_editor_and_results(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, window, cx);
                pane.request_focus();
            });
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().expect("editor");
            assert!(editor.read(cx).is_focused(window, cx));

            // 无结果时 F6 安全忽略，焦点留在编辑器。
            pane.update(cx, |pane, cx| pane.command("switch-pane-focus", cx));
            window.render_frame(cx);
            assert!(editor.read(cx).is_focused(window, cx), "无结果时切换焦点应安全忽略");

            // 有结果时 F6 在编辑器与结果网格间来回切换。
            pane.update(cx, |pane, _| {
                pane.desk.plant_run(vec![result("select 1", "ok", &["id"], &["1"], None, "")]);
            });
            window.render_frame(cx);
            pane.update(cx, |pane, cx| pane.command("switch-pane-focus", cx));
            window.render_frame(cx);
            let grid_handle = pane.read(cx).grid.read(cx).focus_handle();
            assert!(grid_handle.is_focused(window), "F6 应把焦点切到结果网格");

            pane.update(cx, |pane, cx| pane.command("switch-pane-focus", cx));
            window.render_frame(cx);
            assert!(editor.read(cx).is_focused(window, cx), "再按 F6 焦点应切回编辑器");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn r5_narrow_overlay_side_panel_closes_on_backdrop_and_esc(cx: &mut TestAppContext) {
        let (window, pane) = open_sized(cx, 680., 640.);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);
            assert!(pane.read(cx).narrow, "680px 为窄屏");
            assert!(window.try_find("query-side-overlay").is_none(), "窄屏默认收起右侧面板");

            pane.update(cx, |pane, cx| pane.command("toggle-side", cx));
            window.render_frame(cx);
            assert!(window.try_find("query-side-overlay").is_some(), "窄屏打开后以浮层遮罩呈现");
            assert!(window.try_find("query-side-backdrop").is_some());

            // 按 Esc 关闭浮层。
            window.press("escape", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-side-overlay").is_none(), "Esc 应关闭窄屏浮层侧栏");

            // 再次打开后点击外部遮罩关闭。
            pane.update(cx, |pane, cx| pane.command("toggle-side", cx));
            window.render_frame(cx);
            assert!(window.try_find("query-side-backdrop").is_some());
            window.click("query-side-backdrop", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-side-overlay").is_none(), "点击外部遮罩应关闭窄屏浮层侧栏");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn r5_object_inspector_filters_columns(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.plant_customers();
                pane.desk.remember_table_columns(
                    "notes",
                    "main",
                    "",
                    "customers",
                    vec![
                        assist::ColumnMeta { name: "id".to_owned(), type_name: "INTEGER".to_owned(), nullable: Some(false), comment: String::new(), primary: true, foreign_key: false },
                        assist::ColumnMeta { name: "name".to_owned(), type_name: "TEXT".to_owned(), nullable: Some(true), comment: "客户名称".to_owned(), primary: false, foreign_key: false },
                    ],
                );
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select * from customers")), Some("q"), Locale::ZhCn, window, cx);
                pane.command("side-mode:object", cx);
                if let Some(editor) = pane.editors.get("q").cloned() {
                    editor.update(cx, |editor, cx| editor.select_range(14..23, cx));
                }
            });
            window.render_frame(cx);
            assert!(window.try_find("query-side-column-0").is_some());
            assert!(window.try_find("query-side-column-1").is_some());

            let filter = pane.read(cx).side_column_filter.clone().expect("column filter input");
            filter.update(cx, |input, cx| input.set_value("name", window, cx));
            window.render_frame(cx);
            assert!(window.try_find("query-side-column-0").is_none(), "id 列应被过滤掉");
            assert!(window.try_find("query-side-column-1").is_some(), "name 列应匹配显示");

            filter.update(cx, |input, cx| input.set_value("no_such_col", window, cx));
            window.render_frame(cx);
            assert!(window.try_find("query-side-columns-empty").is_some(), "无匹配列时展示空态提示");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn r5_pin_rename_cancels_on_esc_and_exits_on_blur(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![result("select 1", "ok", &["id"], &["1"], None, "")]);
                let _ = pane.desk.pin_current();
                let _ = pane.desk.rename_pin(1, "原始名称");
                pane.begin_pin_rename(1, window, cx);
            });
            window.render_frame(cx);
            let input = pane.read(cx).pin_rename.as_ref().expect("renaming").input.clone();
            input.update(cx, |state, cx| {
                state.set_value("临时改动", window, cx);
                cx.emit(InputEvent::Change);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(pane.read(cx).desk.pinned()[0].custom_title.as_deref(), Some("临时改动"));

            // Esc 取消并还原原始名称。
            window.press("escape", cx);
            window.render_frame(cx);
            assert!(pane.read(cx).pin_rename.is_none(), "Esc 应退出重命名");
            assert_eq!(pane.read(cx).desk.pinned()[0].custom_title.as_deref(), Some("原始名称"), "Esc 应还原原名");

            // 再次进入重命名，修改后失焦退出并保留新名称。
            pane.update(cx, |pane, cx| pane.begin_pin_rename(1, window, cx));
            window.render_frame(cx);
            let input = pane.read(cx).pin_rename.as_ref().expect("renaming").input.clone();
            input.update(cx, |state, cx| {
                state.set_value("失焦保存名", window, cx);
                cx.emit(InputEvent::Change);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            let input_handle = gpui_kit::Focusable::focus_handle(pane.read(cx).pin_rename.as_ref().expect("renaming").input.read(cx), cx);
            assert!(input_handle.is_focused(window), "重命名输入框应持有焦点");
            let editor = pane.read(cx).editors.get("q").cloned().expect("editor");
            editor.update(cx, |editor, cx| editor.focus(window, cx));
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(pane.read(cx).pin_rename.is_none(), "失焦后应退出重命名输入框");
            assert_eq!(pane.read(cx).desk.pinned()[0].custom_title.as_deref(), Some("失焦保存名"));
        });
    }

    #[gpui_kit::test]
    fn r5_log_uses_thousands_separators_accurate_roles_and_copy_buttons(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            let mut failed_stmt = result("SELECT * FROM orders", "error", &[], &[], None, "syntax error near FROM");
            failed_stmt.rewrite = Some(AutoRewrite { kind: "limit".to_owned(), at: 20, replaced: 0, added: " LIMIT 100".to_owned() });
            failed_stmt.sent_sql = Some("SELECT * FROM orders LIMIT 100".to_owned());
            let mut big_ok = result("UPDATE orders SET a = 1", "ok", &[], &[], Some(1250), "");
            big_ok.rows = Vec::new();
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "SELECT * FROM orders")), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![failed_stmt, big_ok]);
                pane.command("query-view:messages", cx);
            });
            window.render_frame(cx);
            // 可点击语句行是 Button。
            assert_eq!(window.find("query-log-0").role(), Some(gpui_kit::Role::Button));
            let row1 = window.find("query-log-1");
            let label1 = row1.label().unwrap_or_default();
            assert!(label1.contains("1,250"), "消息日志行数应使用千分位: {label1}");

            // 点击复制错误消息与实际执行 SQL 按钮。
            assert!(window.try_find("query-log-copy-sql-0").is_some());
            assert!(window.try_find("query-log-copy-msg-0").is_some());
            assert!(window.try_find("query-log-copy-sent-0").is_some());
            window.click("query-log-copy-msg-0", cx);
            assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()), Some("syntax error near FROM".to_owned()));
            window.click("query-log-copy-sent-0", cx);
            assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()), Some("SELECT * FROM orders LIMIT 100".to_owned()));
        })
        .unwrap();

        // 不可点击日志条目（statement == None）不应标 Role::Button，且千分位对 rows 生效。
        let whole_run = desk::LogEntry {
            statement: None,
            result_set: None,
            page: None,
            sql: String::new(),
            sent_sql: None,
            rewrite: None,
            status: "cancelled".into(),
            rows: Some(2500),
            affected: None,
            elapsed_ms: Some(12),
            message: "cancelled".into(),
        };
        assert!(log::entry_text(Locale::En, &whole_run).contains("2,500 rows"));
    }

    #[test]
    fn r5_plan_cost_share_is_unified_and_safe_for_non_positive_totals() {
        assert_eq!(plan_view::cost_share(Some(25.0), Some(100.0)), Some(0.25));
        assert_eq!(plan_view::cost_share(Some(150.0), Some(100.0)), Some(1.0));
        assert_eq!(plan_view::cost_share(Some(10.0), Some(0.0)), None);
        assert_eq!(plan_view::cost_share(Some(10.0), Some(-5.0)), None);
        assert_eq!(plan_view::cost_share(None, Some(100.0)), None);
        assert_eq!(plan_view::cost_share(Some(10.0), None), None);
    }

    #[gpui_kit::test]
    fn r5_intercept_keystrokes_respects_context_active_and_shell_overlay_and_prunes_file_paths(cx: &mut TestAppContext) {
        let (window, pane) = open_sized(cx, 680., 640.);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, window, cx);
                pane.set_tab_file_path("q", std::path::PathBuf::from("/tmp/example.sql"));
                pane.command("toggle-side", cx);
            });
            window.render_frame(cx);
            assert!(window.try_find("query-side-overlay").is_some());

            // 外壳前景浮层（如命令面板）打开时，QueryPane 不能吞掉 Esc。
            crate::ui::ShellOverlayOpen::set(window, true, cx);
            window.press("escape", cx);
            window.render_frame(cx);
            assert!(window.try_find("query-side-overlay").is_some(), "外壳浮层打开时 QueryPane 不应拦截 Esc");
            crate::ui::ShellOverlayOpen::set(window, false, cx);

            // 切到其它非查询标签（context_active == false）时，QueryPane 不能吞掉 Esc。
            pane.update(cx, |pane, cx| {
                let _ = pane.prepare(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, false, cx);
            });
            window.press("escape", cx);
            window.render_frame(cx);
            assert!(pane.read(cx).side_open(), "查询页非激活时不应拦截 Esc");

            // 恢复激活且无外壳浮层时，Esc 正常关闭窄屏侧栏浮层。
            pane.update(cx, |pane, cx| {
                let _ = pane.prepare(std::slice::from_ref(&bound("q", "select 1")), Some("q"), Locale::ZhCn, true, cx);
            });
            window.press("escape", cx);
            window.render_frame(cx);
            assert!(!pane.read(cx).side_open(), "查询页激活且无外壳浮层时 Esc 应关闭窄屏侧栏");

            // 关闭标签后 prepare 应清理该标签的 file_paths 记录。
            assert_eq!(pane.read(cx).file_paths.len(), 1);
            pane.update(cx, |pane, cx| {
                let _ = pane.prepare(&[], None, Locale::ZhCn, false, cx);
            });
            assert!(pane.read(cx).file_paths.is_empty(), "关闭标签后应清理 file_paths");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn t3_toolbar_shows_explicit_active_transaction_controls_and_keeps_run_slot_stable(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("rillsql-t3-query-tx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("tx.sqlite");
        std::fs::File::create(&db_path).unwrap();
        let (window, pane) = open_sized(cx, 1280., 720.);

        // 打开真实 SQLite 会话以验证空闲态隐藏、活动事务直出提交/回滚控件。
        let services = pane.read_with(cx, |pane, _| pane.services.clone());
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            services.connections.open_sqlite_for_test("notes", "Notes", &db_path).await.unwrap();
        });

        let tab = TabSnap {
            id: "q".into(),
            draft: "SELECT 1;".into(),
            connection_id: Some("notes".into()),
            connection_name: Some("Notes".into()),
            database: Some("main".into()),
            engine: Some("sqlite".into()),
        };

        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.remember_environments(vec![("notes".into(), "prod".into())]);
                let _ = pane.sync(std::slice::from_ref(&tab), Some("q"), Locale::ZhCn, window, cx);
            });
            window.render_frame(cx);

            // 空闲态：主运行按钮就绪、无事务直出控件。
            assert!(window.try_find("query-act-execute-query").is_some());
            assert!(window.try_find("query-tx-controls").is_none(), "空闲态不显示活动事务控件");
            let idle_slot = window.find("query-run-slot").bounds();

            // 模拟进入活动事务：顶栏直接出现状态、回滚、提交控件。
            let coordinator = services.connections.transaction_coordinator("notes").expect("SQLite 会话应有事务协调器");
            coordinator
                .acknowledge(&crate::transaction::ControlStatement::Begin { mode: None }, crate::transaction::ControlOutcome::Confirmed)
                .unwrap();
            window.render_frame(cx);

            assert!(window.try_find("query-tx-controls").is_some(), "活动事务时顶栏应直出事务控件");
            assert!(window.try_find("query-tx-status").is_some());
            assert!(window.try_find("query-tx-commit").is_some());
            assert!(window.try_find("query-tx-rollback").is_some());

            // 执行中：主按钮切为停止，但运行槽位宽度与左边界保持稳定不跳动。
            pane.update(cx, |pane, _| {
                let _ = pane.desk.begin_run(&pane.services.tasks, RunScope::Script, None);
            });
            window.render_frame(cx);

            assert!(window.try_find("query-act-request-cancel").is_some());
            let running_slot = window.find("query-run-slot").bounds();
            assert_eq!(idle_slot.origin.x, running_slot.origin.x, "运行槽位左边界不应跳动");
            assert_eq!(idle_slot.size.width, running_slot.size.width, "运行与停止切换时槽位宽度应保持稳定");
        })
        .unwrap();

        services.connections.disconnect("notes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn t3_toolbar_fits_at_640_and_900_with_active_transaction_and_long_target(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("rillsql-t3-query-bounds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("bounds.sqlite");
        std::fs::File::create(&db_path).unwrap();

        for width in [640.0_f32, 900.0_f32] {
            let (window, pane) = open_sized(cx, width, 720.);
            let services = pane.read_with(cx, |pane, _| pane.services.clone());
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async {
                services.connections.open_sqlite_for_test("prod-long", "Production Analytics Primary Cluster", &db_path).await.unwrap();
            });
            let coordinator = services.connections.transaction_coordinator("prod-long").expect("SQLite 会话应有事务协调器");
            coordinator
                .acknowledge(&crate::transaction::ControlStatement::Begin { mode: None }, crate::transaction::ControlOutcome::Confirmed)
                .unwrap();

            let tab = TabSnap {
                id: "q".into(),
                draft: "SELECT 1;".into(),
                connection_id: Some("prod-long".into()),
                connection_name: Some("Production Analytics Primary Cluster".into()),
                database: Some("enterprise_warehouse_reporting".into()),
                engine: Some("sqlite".into()),
            };

            cx.update_window(window, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.remember_environments(vec![("prod-long".into(), "prod".into())]);
                    let _ = pane.sync(std::slice::from_ref(&tab), Some("q"), Locale::En, window, cx);
                });
                window.render_frame(cx);

                for id in [
                    "query-run-slot",
                    "query-connection",
                    "query-tx-controls",
                    "query-tx-rollback",
                    "query-tx-commit",
                    "query-act-format",
                    "query-act-explain",
                    "query-side-toggle",
                ] {
                    let bounds = window.find(id).bounds();
                    assert!(f32::from(bounds.size.width) > 0., "{width}px: {id} 宽度应大于 0");
                    assert!(f32::from(bounds.left()) >= 0., "{width}px: {id} 不应左溢出 ({:?})", bounds);
                    assert!(
                        f32::from(bounds.right()) <= width + 0.5,
                        "{width}px: {id} 右边界 {:.1} 超出视口 {width}",
                        f32::from(bounds.right())
                    );
                }

                let tx_bounds = window.find("query-tx-controls").bounds();
                let format_bounds = window.find("query-act-format").bounds();
                let side_bounds = window.find("query-side-toggle").bounds();
                assert!(
                    f32::from(format_bounds.left()) >= f32::from(tx_bounds.right()) - 0.5,
                    "{width}px: 格式化按钮不应与活动事务控件重叠 (tx right={:.1}, format left={:.1})",
                    f32::from(tx_bounds.right()),
                    f32::from(format_bounds.left())
                );
                assert!(
                    f32::from(side_bounds.left()) >= f32::from(format_bounds.right()),
                    "{width}px: 侧栏按钮应在格式化按钮右侧且不重叠"
                );
            })
            .unwrap();

            services.connections.disconnect("prod-long");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn t3_content_width_drives_narrow_layout_and_toolbar_fit_in_900px_window(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("rillsql-t3-content-width-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("content_width.sqlite");
        std::fs::File::create(&db_path).unwrap();

        // 900px 窗口内停靠 234px 侧栏时，外壳下发 content_width = 666px。
        let (window, pane) = open_sized(cx, 900., 720.);
        let services = pane.read_with(cx, |pane, _| pane.services.clone());
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            services.connections.open_sqlite_for_test("prod-long", "Production Analytics Primary Cluster", &db_path).await.unwrap();
        });
        let coordinator = services.connections.transaction_coordinator("prod-long").expect("SQLite 会话应有事务协调器");
        coordinator
            .acknowledge(&crate::transaction::ControlStatement::Begin { mode: None }, crate::transaction::ControlOutcome::Confirmed)
            .unwrap();

        let tab = TabSnap {
            id: "q".into(),
            draft: "SELECT 1;".into(),
            connection_id: Some("prod-long".into()),
            connection_name: Some("Production Analytics Primary Cluster".into()),
            database: Some("enterprise_warehouse_reporting".into()),
            engine: Some("sqlite".into()),
        };

        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.remember_environments(vec![("prod-long".into(), "prod".into())]);
                assert!(pane.set_content_width(666.0), "首次设置可用宽度应返回 true");
                assert!(!pane.set_content_width(666.2), "小于 0.5px 波动不应重复触发重绘");
                let _ = pane.sync(std::slice::from_ref(&tab), Some("q"), Locale::En, window, cx);
            });
            window.render_frame(cx);

            assert!(pane.read(cx).narrow, "666px 可用宽度应触发 narrow 模式");
            assert!(!pane.read(cx).side_open(), "narrow 模式下右侧面板应默认收起");
            assert!(window.try_find("query-side-panel").is_none(), "右侧面板默认收起时不渲染");
            assert!(window.try_find("query-act-run-script").is_none(), "narrow 模式下隐藏运行全部");

            let tx_bounds = window.find("query-tx-controls").bounds();
            let format_bounds = window.find("query-act-format").bounds();
            let side_bounds = window.find("query-side-toggle").bounds();
            let right_group_w = f32::from(side_bounds.right()) - f32::from(format_bounds.left());
            let required_w = f32::from(tx_bounds.right()) + right_group_w + 18.0;
            assert!(
                required_w <= 666.0,
                "666px 可用宽度下工具栏总占用 {:.1}px 不应溢出 666px（左段右边界={:.1}，右段宽={:.1}）",
                required_w,
                f32::from(tx_bounds.right()),
                right_group_w
            );
        })
        .unwrap();

        services.connections.disconnect("prod-long");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// T2：查询工作台垂直减层、嵌入式编辑器隐藏独立光标条并透传实时光标、默认收起侧栏、
    /// 上下/左右分栏切换与窄屏自动回退、双击复位比例及选区统计透传。
    #[gpui_kit::test]
    fn t2_query_ergonomics_split_axis_caret_and_selection_stats(cx: &mut TestAppContext) {
        let (window, pane) = open_sized(cx, 1100., 760.);
        let tab = bound("q", "SELECT id, amount\nFROM orders;");
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.set_density(Density::Standard);
                let _ = pane.sync(std::slice::from_ref(&tab), Some("q"), Locale::ZhCn, window, cx);
                pane.show_sheet(
                    vec!["id".into(), "amount".into()],
                    vec![vec!["1".into(), "10".into()], vec!["2".into(), "30".into()]],
                    cx,
                );
            });
            window.render_frame(cx);
            // 1. 嵌入式编辑器隐藏 22px 独立状态栏，但 active_caret 实时上报。
            assert!(window.try_find("sql-editor-caret").is_none(), "嵌入式编辑器不渲染独立光标栏");
            let editor = pane.read(cx).editors.get("q").cloned().expect("活动编辑器");
            editor.update(cx, |editor, cx| editor.select_range(18..29, cx));
            window.render_frame(cx);
            let caret = pane.read(cx).active_caret(cx).expect("实时光标");
            assert_eq!(caret.line, 2);
            assert_eq!(caret.col, 12);
            assert_eq!(caret.chars, 11);

            // 2. 标准密度工具栏压缩为 tabs_h (36px)，右侧面板默认收起。
            assert!(!pane.read(cx).side_open(), "宽屏右侧面板默认收起");
            assert!(window.try_find("query-side-panel").is_none());
            let toolbar_h = f32::from(window.find("query-toolbar").bounds().size.height);
            assert!((toolbar_h - Density::Standard.metrics().tabs_h).abs() < 1.0, "工具栏高度应压缩为 tabs_h，实得 {toolbar_h}");

            // 3. 宽屏切换左右分栏：编辑器在左、结果区在右；支持自定义比例与复位。
            assert_eq!(pane.read(cx).effective_split_axis(), SplitAxis::Vertical);
            window.click("query-act-split-axis", cx);
            window.render_frame(cx);
            assert_eq!(pane.read(cx).split_axis(), SplitAxis::Horizontal);
            assert_eq!(pane.read(cx).effective_split_axis(), SplitAxis::Horizontal);
            let ed_bounds = window.find("query-editor").bounds();
            let res_bounds = window.find("query-results").bounds();
            assert!(f32::from(ed_bounds.right()) <= f32::from(res_bounds.left()) + 2.0, "左右分栏时编辑器在左、结果在右");
            pane.update(cx, |pane, cx| {
                pane.split_ratios.insert("q".to_owned(), 0.35);
                cx.notify();
            });
            assert!((pane.read(cx).split_ratio() - 0.35).abs() < 0.001);
            pane.update(cx, |pane, cx| pane.command("reset-split-ratio", cx));
            assert!((pane.read(cx).split_ratio() - DEFAULT_SPLIT_RATIO).abs() < 0.001, "双击/复位恢复 50/50");

            // 4. 视口缩窄到 < 800px 自动回退为上下分栏；加宽后恢复左右分栏偏好。
            pane.update(cx, |pane, cx| {
                pane.set_content_width(720.);
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).effective_split_axis(), SplitAxis::Vertical, "窄于 800px 自动回退上下分栏");
            assert_eq!(pane.read(cx).split_axis(), SplitAxis::Horizontal, "保存的偏好不丢失");
            assert_eq!(window.find("query-act-split-axis").disabled(), Some(true));
            pane.update(cx, |pane, cx| {
                pane.set_content_width(1100.);
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(pane.read(cx).effective_split_axis(), SplitAxis::Horizontal);

            // 5. 网格多格选区统计实时透传给 QueryPane::active_selection_stats。
            let grid = pane.read(cx).grid.clone();
            grid.update(cx, |grid, cx| {
                grid.select_cell(0, 1, false);
                grid.select_cell(1, 1, true);
                cx.notify();
            });
            let stats = pane.read(cx).active_selection_stats(cx).expect("透传选区统计");
            assert_eq!(stats.cells, 2);
            assert_eq!(stats.non_null_count, Some(2));
            assert_eq!(stats.numeric_count, 2);
            assert!((stats.sum - 40.0).abs() < 1e-6);
            assert!((stats.avg - 20.0).abs() < 1e-6);
            assert_eq!(stats.min, Some(10.0));
            assert_eq!(stats.max, Some(30.0));
        })
        .unwrap();
    }

    fn named_result(sql: &str, columns: &[&str], rows: Vec<Vec<&str>>) -> desk::StatementView {
        let mut view = result(sql, "ok", &[], &[], None, "");
        view.columns = columns.iter().map(|name| (*name).to_owned()).collect();
        view.rows = rows
            .into_iter()
            .map(|row| row.into_iter().map(|value| Some(value.to_owned())).collect())
            .collect();
        view
    }

    /// ADR-3：查询结果上下文按结果键保存/恢复选择、筛选、排序、列状态与暂存；
    /// 语句切换、固定/取消固定、切换查询页签都走统一入口；新批次、取消固定、关闭页签清理对应快照；
    /// 非活动查询页签的暂存会进入关闭守卫汇总。
    #[gpui_kit::test]
    fn query_result_contexts_restore_per_result_and_cleanup(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let first = named_result(
            "select id, name from item",
            &["id", "name"],
            vec![vec!["1", "a"], vec!["2", "b"], vec!["3", "c"]],
        );
        let second = named_result("select id, name from other", &["id", "name"], vec![vec!["9", "z"], vec!["8", "y"]]);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let q = bound("q", "select id, name from item");
                let _ = pane.sync(std::slice::from_ref(&q), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![first, second]);
                pane.forget_current_context("q", cx);
                pane.rebind_grid(cx);
                let key_a = pane.desk.active_result_key().expect("current key");
                assert!(key_a.starts_with("q:q:current:"), "{key_a}");
                assert_eq!(pane.grid.read(cx).current_context_key(), Some(key_a.as_str()));

                // 结果 A：选择、筛选、排序、列显隐/宽度、滚动与暂存。
                pane.make_active_result_writable_for_test("id", cx);
                assert!(pane.stage_active_result_cell_for_test(0, 1, "A改", cx));
                pane.grid.update(cx, |grid, cx| {
                    grid.select_cell(1, 0, false);
                    grid.with_session(|session| {
                        session.set_filter("name", "ne", "c");
                        session.set_sort("name", false);
                        session.hide_column(1);
                        session.set_column_width(0, 210.0);
                        session.scroll_to(1);
                    });
                    cx.notify();
                });
                assert_eq!(pane.grid.read(cx).session_target().table, "item", "真实 finish_locate 补全目标表名");
                let preview_sql = pane.grid.update(cx, |grid, cx| grid.preview(cx)).expect("打开变更预览");
                assert!(pane.grid.read(cx).preview_open());
                let state_a = pane.grid.update(cx, |grid, _| {
                    grid.with_session(|session| {
                        (
                            session.selection_ids().map(|(a, b)| (a.to_owned(), b.to_owned())),
                            session.sort_text(),
                            session.hidden_columns(),
                            session.column_width(0),
                            session.visible_bounds(),
                            session.uncommitted(),
                            session.cell_label(0, 1),
                            session.loaded_len(),
                            session.preview_open(),
                            session.preview_sql().to_vec(),
                            session.target.table.clone(),
                        )
                    })
                });
                assert_eq!(state_a.6, "A改");
                assert!(state_a.5);
                assert!(state_a.8);
                assert_eq!(state_a.9, preview_sql);
                assert_eq!(state_a.10, "item");

                // 切换语句到结果 B：首次进入保持默认状态；B 自己的状态独立保存。
                pane.command("statement:1", cx);
                let key_b = pane.desk.active_result_key().expect("result B key");
                assert!(key_b.ends_with(":1:0"), "{key_b}");
                assert_eq!(pane.grid.read(cx).current_context_key(), Some(key_b.as_str()));
                let fresh_b = pane.grid.update(cx, |grid, _| grid.with_session(|session| (session.uncommitted(), session.hidden_columns())));
                assert_eq!(fresh_b, (false, Vec::new()), "结果 B 不继承 A 的暂存/列隐藏");
                pane.grid.update(cx, |grid, cx| {
                    grid.select_cell(0, 0, false);
                    grid.with_session(|session| {
                        session.set_sort("name", false);
                    });
                    cx.notify();
                });
                let state_b = pane.grid.update(cx, |grid, _| {
                    grid.with_session(|session| {
                        (
                            session.selection_ids().map(|(a, b)| (a.to_owned(), b.to_owned())),
                            session.sort_text(),
                        )
                    })
                });

                // 切回结果 A：选择/筛选/排序/列状态/滚动/暂存全部恢复。
                pane.command("statement:0", cx);
                assert_eq!(pane.grid.read(cx).current_context_key(), Some(key_a.as_str()));
                assert_eq!(pane.grid.read(cx).session_target().table, "item", "切回后目标表名恢复");
                let restored_a = pane.grid.update(cx, |grid, _| {
                    grid.with_session(|session| {
                        (
                            session.selection_ids().map(|(a, b)| (a.to_owned(), b.to_owned())),
                            session.sort_text(),
                            session.hidden_columns(),
                            session.column_width(0),
                            session.visible_bounds(),
                            session.uncommitted(),
                            session.cell_label(0, 1),
                            session.loaded_len(),
                            session.preview_open(),
                            session.preview_sql().to_vec(),
                            session.target.table.clone(),
                        )
                    })
                });
                assert_eq!(restored_a, state_a, "结果 A 的完整编辑上下文按结果键恢复");
                // 恢复后即使后台 locate 没有重跑：可写/不可退回未解锁，预览确认使用真实表名与还原的行 locator。
                let restored_flags = pane.grid.update(cx, |grid, _| grid.with_session(|session| (session.writable(), session.unlockable())));
                assert_eq!(restored_flags, (true, false), "恢复后的已解锁结果状态正确");
                let confirm = pane
                    .grid
                    .update(cx, |grid, _| grid.with_session(|session| session.confirm_request()))
                    .expect("恢复后的预览可直接确认写入");
                assert_eq!(confirm.table.table, "item", "预览提交不能构造空表名");
                assert_eq!(confirm.changes.len(), 1);
                assert_eq!(confirm.changes[0].locator[0].column, "id");
                assert_eq!(confirm.changes[0].locator[0].value.as_deref(), Some("1"), "恢复后仍带正确行定位");
                pane.command("statement:1", cx);
                let restored_b = pane.grid.update(cx, |grid, _| {
                    grid.with_session(|session| {
                        (
                            session.selection_ids().map(|(a, b)| (a.to_owned(), b.to_owned())),
                            session.sort_text(),
                        )
                    })
                });
                assert_eq!(restored_b, state_b, "结果 B 自己的选择/排序也按结果键恢复");
                pane.command("statement:0", cx);
                assert_eq!(pane.grid.read(cx).current_context_key(), Some(key_a.as_str()));

                // 切到另一个查询页签再切回：A 的上下文保留，且非活动页签的暂存被汇总。
                let q2 = bound("q2", "select 1");
                let tabs = vec![q.clone(), q2.clone()];
                let _ = pane.sync(&tabs, Some("q2"), Locale::ZhCn, window, cx);
                assert!(pane.grid_uncommitted_tabs(cx).contains("q"), "非活动查询页签的暂存要汇总");
                assert!(!pane.grid_uncommitted_tabs(cx).contains("q2"));
                let _ = pane.sync(&tabs, Some("q"), Locale::ZhCn, window, cx);
                assert_eq!(pane.grid.read(cx).current_context_key(), Some(key_a.as_str()));
                let after_tab_switch = pane.grid.update(cx, |grid, _| {
                    grid.with_session(|session| (session.uncommitted(), session.cell_label(0, 1), session.hidden_columns().len()))
                });
                assert_eq!(after_tab_switch, (true, "A改".to_owned(), 1), "切换查询页签后 A 的暂存/列状态保留");

                // 固定结果：独立键保存自己的上下文，切回当前结果再切回固定结果可恢复。
                pane.command("pin-result", cx);
                let pin_key = Desk::pinned_context_key("q", 1);
                assert_eq!(pane.grid.read(cx).current_context_key(), Some(pin_key.as_str()));
                let fresh_pin = pane.grid.update(cx, |grid, _| grid.with_session(|session| (session.uncommitted(), session.hidden_columns())));
                assert_eq!(fresh_pin, (false, Vec::new()), "固定结果首次显示从自己的默认上下文开始");
                pane.grid.update(cx, |grid, cx| {
                    grid.select_cell(1, 0, false);
                    grid.with_session(|session| {
                        session.set_sort("name", false);
                    });
                    cx.notify();
                });
                let state_pin = pane.grid.update(cx, |grid, _| {
                    grid.with_session(|session| (session.selection_ids().map(|(a, b)| (a.to_owned(), b.to_owned())), session.sort_text()))
                });
                pane.command("query-view:current", cx);
                pane.sync_grid(cx);
                assert_eq!(pane.grid.read(cx).current_context_key(), Some(key_a.as_str()));
                let current_again = pane.grid.update(cx, |grid, _| grid.with_session(|session| (session.uncommitted(), session.cell_label(0, 1))));
                assert_eq!(current_again, (true, "A改".to_owned()), "当前结果上下文保留");
                pane.command("query-view:pinned:1", cx);
                pane.sync_grid(cx);
                assert_eq!(pane.grid.read(cx).current_context_key(), Some(pin_key.as_str()));
                let pin_again = pane.grid.update(cx, |grid, _| {
                    grid.with_session(|session| (session.selection_ids().map(|(a, b)| (a.to_owned(), b.to_owned())), session.sort_text()))
                });
                assert_eq!(pin_again, state_pin, "固定结果上下文按固定键恢复");

                // 取消固定：删掉固定结果快照并回到当前结果（当前结果快照仍恢复）。
                pane.command("unpin:1", cx);
                assert!(!pane.grid.read(cx).context_keys().iter().any(|key| key == &pin_key), "取消固定要清理对应快照");
                assert_eq!(pane.grid.read(cx).current_context_key(), Some(key_a.as_str()));
                let after_unpin = pane.grid.update(cx, |grid, _| grid.with_session(|session| (session.uncommitted(), session.cell_label(0, 1))));
                assert_eq!(after_unpin, (true, "A改".to_owned()));

                // 新批次：清理该页签旧“当前批次”快照；固定结果快照保留。
                pane.command("pin-result", cx);
                let pin_key2 = Desk::pinned_context_key("q", 2);
                assert!(pane.grid.read(cx).context_keys().iter().any(|key| key == &pin_key2));
                pane.command("query-view:current", cx);
                pane.sync_grid(cx);
                let fresh_batch = named_result("select id, name from item", &["id", "name"], vec![vec!["7", "n"]]);
                pane.plant_run(vec![fresh_batch], cx);
                let keys_after_batch = pane.grid.read(cx).context_keys();
                assert!(!keys_after_batch.iter().any(|key| key.starts_with("q:q:current:1:")), "新批次清除旧当前快照：{keys_after_batch:?}");
                assert!(keys_after_batch.iter().any(|key| key == &pin_key2), "固定结果快照跨新批次保留：{keys_after_batch:?}");
                assert_ne!(pane.grid.read(cx).current_context_key(), Some(key_a.as_str()));
                pane.command("unpin:2", cx);
                assert!(!pane.grid.read(cx).context_keys().iter().any(|key| key == &pin_key2), "取消固定清理固定快照");

                // 关闭查询页签：清理该页签全部当前/固定上下文快照。
                let after_unpin_key2 = pane.grid.read(cx).current_context_key().map(str::to_owned);
                assert!(after_unpin_key2.is_some());
                let _ = pane.sync(&tabs, Some("q2"), Locale::ZhCn, window, cx);
                let _ = pane.sync(std::slice::from_ref(&q2), Some("q2"), Locale::ZhCn, window, cx);
                let keys_after_close = pane.grid.read(cx).context_keys();
                assert!(keys_after_close.iter().all(|key| !key.starts_with("q:q:")), "关闭页签清理该页签全部快照：{keys_after_close:?}");
                assert!(keys_after_close.iter().all(|key| key.starts_with("q:q2:")));
            });
            window.render_frame(cx);
        })
        .unwrap();
    }

    /// R3/R4：上下文栏、结果来源、草稿变化提示与动作不可用原因来自同一批事实。
    #[gpui_kit::test]
    fn context_bar_tracks_source_target_draft_and_action_reasons(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let draft = "SELECT * FROM item";
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                pane.desk.plant_run(vec![sheet(draft, true, "ok")]);
                pane.desk.remember_executed_draft();
            });
            window.render_frame(cx);
            assert!(window.find("query-context-bar").visible(), "上下文栏可见");
            let target = window.find("query-context-target").label().unwrap_or_default().to_owned();
            assert!(target.contains("笔记") && target.contains("main"), "显示当前目标：{target}");
            let source = window.find("query-context-source").label().unwrap_or_default().to_owned();
            assert!(source.contains("结果来源") && source.contains("笔记") && source.contains("main"), "显示结果来源：{source}");
            assert!(window.find("query-load-more").visible(), "同一目标上的截断结果可以加载更多");
            assert!(window.try_find("query-context-identity").is_none(), "单条语句不额外标注身份");
            assert_eq!(pane.read(cx).desk.executed_sql("q").as_deref(), Some(draft), "plant_run 记录执行草稿");

            // 切换目标：结果仍标明来源，并明确提示当前目标已不同；加载更多不可用且给出原因。
            pane.update(cx, |pane, cx| pane.command("database:other", cx));
            assert_eq!(pane.read(cx).desk.executed_sql("q").as_deref(), Some(draft), "切换库保留执行草稿");
            window.render_frame(cx);
            let source = window.find("query-context-source").label().unwrap_or_default().to_owned();
            assert!(source.contains("当前目标已改为") && source.contains("other") && source.contains("结果仍来自"), "{source}");
            assert!(window.try_find("query-load-more").is_none(), "换库后不能在新目标上续读旧结果");
            let reason = window.find("query-load-more-reason").label().unwrap_or_default().to_owned();
            assert!(reason.contains("当前目标") && reason.contains("旧结果"), "不可用原因要显示：{reason}");

            // 编辑草稿：结果仍来自已执行 SQL 快照，并显示草稿变化提示。
            let editor = pane.read(cx).editors.get("q").cloned().expect("editor");
            editor.update(cx, |editor, cx| editor.set_sql("SELECT changed", window, cx));
            pane.update(cx, |pane, cx| {
                pane.capture(cx);
                cx.notify();
            });
            assert_eq!(editor.read(cx).value(cx), "SELECT changed");
            assert_eq!(pane.read(cx).desk.executed_sql("q").as_deref(), Some(draft));
            assert!(pane.read(cx).results_draft_changed(cx), "草稿已经变了");
            window.render_frame(cx);
            let hint = window.find("query-context-draft-changed").label().unwrap_or_default().to_owned();
            assert!(hint.contains("草稿在执行后已更改") && hint.contains("已执行的 SQL 快照"), "{hint}");
        })
        .unwrap();
    }

    /// R3/R4：取消摘要、上下文栏与结果头使用同一类型化状态，确认取消不丢失语句终态。
    #[gpui_kit::test]
    fn cancel_summary_matches_between_context_bar_and_results_head(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let draft = "SELECT * FROM thread_items; SELECT 2";
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                let ticket = run_in(pane);
                assert!(pane.apply_run_snapshot(&ticket, Ok(two_statement_run("running", "running")), cx));
                pane.command("request-cancel", cx);
                assert!(!pane.apply_run_snapshot(&ticket, Ok(two_statement_run("cancelled", "cancelled")), cx));
            });
            window.render_frame(cx);
            let head = window.find("query-cancel-summary").label().unwrap_or_default().to_owned();
            let context = window.find("query-context-cancel").label().unwrap_or_default().to_owned();
            assert!(!head.is_empty(), "结果头显示取消摘要");
            assert_eq!(head, context, "上下文栏与结果头使用同一取消摘要文案");
            let summary = pane.read(cx).desk.cancel_summary().expect("取消摘要");
            assert_eq!(head, diagnostic::cancel_summary_label(Locale::ZhCn, &summary));
            assert_eq!(pane.read(cx).desk.results()[0].state(), StatementState::Ok, "当前语句已完成保留成功");
            assert_eq!(pane.read(cx).desk.results()[1].state(), StatementState::Cancelled);
        })
        .unwrap();
    }

    /// R5：ErrorInfo 字段完整呈现、原文只出现一次、复制用原始消息；动作/命令打开详情，Esc 回焦编辑器。
    #[gpui_kit::test]
    fn diagnostics_render_error_info_once_and_editor_actions_open_details_with_escape_focus(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let draft = "SELECT 1;\nSELECT * FROM missing;";
        let failed_sql = "SELECT * FROM missing;";
        let raw = "relation \"missing\" does not exist";
        let at = failed_sql.find("missing").unwrap();
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                let start = draft.find(failed_sql).unwrap();
                let mut failed = result(failed_sql, "error", &[], &[], None, raw);
                failed.range = Some((start, start + failed_sql.len()));
                failed.error_mark = Some(ErrorMark::Offset(start + at));
                failed.error_at = Some(crate::query::exec::ErrorAt::Char(at));
                failed.error_code = Some("42P01".to_owned());
                failed.error = Some(ErrorInfo {
                    source: FailureSource::Server,
                    category: ErrorCategory::MissingObject,
                    raw_message: raw.to_owned(),
                    code: Some("42P01".to_owned()),
                    detail: Some("relation missing detail".to_owned()),
                    hint: Some("verify the table name".to_owned()),
                    position: Some(crate::query::exec::ErrorAt::Char(at)),
                    write_outcome: WriteOutcome::Rejected,
                    effect: StatementEffect::ProvenReadOnly,
                    statement: Some(1),
                    result_set: None,
                    sent_sql: None,
                    inferred: false,
                });
                pane.desk.plant_run(vec![result("SELECT 1;", "ok", &["n"], &["1"], None, ""), failed]);
                pane.desk.set_statement(1);
                pane.desk.remember_executed_draft();
            });
            window.render_frame(cx);
            assert!(window.find("query-diagnostic-card").visible(), "失败结果卡显示完整诊断");
            assert_eq!(window.find("query-error-message").label(), Some(raw), "原始消息逐字呈现");
            let meta = window.find("query-diagnostic-meta").label().unwrap_or_default().to_owned();
            assert!(meta.contains("42P01") && meta.contains("来源：") && meta.contains("写入结果："), "{meta}");
            let pos = diagnostic::position_text(Locale::ZhCn, Some(crate::query::exec::ErrorAt::Char(at)));
            assert!(meta.contains(&pos), "只显示引擎给出的位置：{meta} / {pos}");
            assert!(
                meta.contains(&i18n::text(Locale::ZhCn, "query.diagnostic.category.missingObject")),
                "执行层的结构化分类直接呈现，不再退回未识别：{meta}"
            );
            assert!(!meta.contains(&i18n::text(Locale::ZhCn, "query.diagnostic.category.unrecognized")), "{meta}");
            let detail = window.find("query-error-detail").label().unwrap_or_default().to_owned();
            assert!(detail.contains("relation missing detail"), "服务器 DETAIL 单独呈现：{detail}");
            let hint = window.find("query-error-hint").label().unwrap_or_default().to_owned();
            assert!(hint.contains("verify the table name"), "服务器 HINT 单独呈现：{hint}");
            assert!(window.try_find("query-error-jump-panel").is_some(), "定位动作可达");
            assert!(window.try_find("query-error-copy").is_some(), "复制动作可达");
            assert!(window.try_find("query-error-retry").is_some(), "只读语句在安全时可重试");
            // 复制统一使用原始消息，不带错误码前缀。
            window.click("query-error-copy", cx);
            assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(raw));
            assert_eq!(pane.read(cx).desk.active_note(), "已复制错误信息");

            let editor = pane.read(cx).editors.get("q").cloned().expect("editor");
            assert_eq!(editor.read(cx).error_ranges(cx).len(), 1);
            window.render_frame(cx);
            let chip = window.find(("sql-error-lens-chip", 0usize));
            assert_eq!(chip.role(), Some(gpui_kit::Role::Button), "行尾标记可聚焦");
            let chip_label = chip.label().unwrap_or_default().to_owned();
            assert!(!chip_label.contains(raw), "编辑器只显示标记与摘要：{chip_label}");
            let hover = editor.read(cx).hover_text(draft.rfind("missing").unwrap(), cx).unwrap_or_default();
            assert!(!hover.contains(raw), "悬停只显示摘要，不重复完整原文：{hover}");
            // 点击标记展开摘要条：不展示完整原文，动作可聚焦；查看详情打开输出区诊断并把焦点送进去。
            window.click(("sql-error-lens-chip", 0usize), cx);
            window.render_frame(cx);
            assert!(window.find("sql-error-detail-bar").visible());
            let summary = window.find(("sql-error-detail-message", 0usize)).label().unwrap_or_default().to_owned();
            assert!(!summary.contains(raw), "编辑器摘要条不重复完整原文：{summary}");
            assert!(window.try_find(("sql-error-detail-details", 0usize)).is_some(), "查看详情动作可达");
            window.click(("sql-error-detail-details", 0usize), cx);
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(pane.read(cx).diagnostic_focus.is_focused(window), "查看详情后焦点进入结果区诊断");
            // Tab 到诊断卡内的动作按钮后，焦点仍在诊断子树里；Esc 一样关闭详情并还回编辑器。
            window.focus_next(cx);
            window.render_frame(cx);
            assert!(!pane.read(cx).diagnostic_focus.is_focused(window), "Tab 离开诊断卡容器到动作按钮");
            assert!(pane.read(cx).diagnostic_focus.contains_focused(window, cx), "动作按钮属于诊断子树");
            window.press("escape", cx);
            window.render_frame(cx);
            assert!(editor.read(cx).is_focused(window, cx), "动作按钮上按 Esc 也关闭详情并回到编辑器");
        })
        .unwrap();
    }

    /// R5/R4：快捷键与命令都能打开错误详情；Esc 关闭并把焦点还给编辑器。
    #[gpui_kit::test]
    fn show_error_details_command_and_shortcut_focus_diagnostic_then_escape_returns_to_editor(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let draft = "SELECT * FROM missing;";
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                let mut failed = result(draft, "error", &[], &[], None, "no such table: missing");
                failed.range = Some((0, draft.len()));
                failed.error_mark = Some(ErrorMark::Statement);
                pane.desk.plant_run(vec![failed]);
                pane.desk.remember_executed_draft();
                pane.request_focus();
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.update(crate::app::keymap::apply);
        let chord = crate::app::keymap::keystrokes(crate::app::keymap::shortcut("show-error-details").expect("shortcut").chord(), cfg!(target_os = "macos"))
            .into_iter()
            .next()
            .expect("chord");
        cx.update_window(window, |_, window, cx| {
            window.press(&chord, cx);
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(pane.read(cx).diagnostic_focus.is_focused(window), "快捷键把焦点送进诊断");
            window.press("escape", cx);
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().expect("editor");
            assert!(editor.read(cx).is_focused(window, cx), "Esc 关闭详情后回到编辑器");
            // 命令入口与快捷键走同一个动作。
            pane.update(cx, |pane, cx| pane.command("query-view:diagnostic", cx));
            window.render_frame(cx);
            assert!(pane.read(cx).diagnostic_focus.is_focused(window), "命令打开诊断并聚焦");
        })
        .unwrap();
    }

    /// R4/R5：草稿变化后不伪造定位，定位动作给出原因。
    #[gpui_kit::test]
    fn changed_draft_disables_locate_with_reason(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let draft = "SELECT * FROM missing;";
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                let mut failed = result(draft, "error", &[], &[], None, "no such table: missing");
                failed.range = Some((0, draft.len()));
                failed.error_mark = Some(ErrorMark::Statement);
                pane.desk.plant_run(vec![failed]);
                pane.desk.remember_executed_draft();
            });
            window.render_frame(cx);
            assert!(window.find("query-error-jump-panel").visible());
            let editor = pane.read(cx).editors.get("q").cloned().expect("editor");
            editor.update(cx, |editor, cx| editor.set_sql("SELECT 2;", window, cx));
            let before_range = editor.read(cx).selected_range(cx);
            window.render_frame(cx);
            let reasons = window.find("query-action-reasons").label().unwrap_or_default().to_owned();
            assert!(reasons.contains("草稿在执行后已更改"), "定位不可用原因显示在上下文栏：{reasons}");
            assert!(window.find("query-error-jump-panel").disabled() == Some(true), "草稿变了以后定位动作禁用");
            assert!(pane.read(cx).locate_blocked(&pane.read(cx).desk.results()[0], cx).is_some());
            // 定位命令也不跳：不把错误标记套到新草稿上。
            let before = pane.read(cx).desk.executions();
            pane.update(cx, |pane, cx| pane.command("jump-error", cx));
            window.render_frame(cx);
            assert_eq!(editor.read(cx).selected_range(cx), before_range, "不改动新草稿的选区");
            assert!(!pane.read(cx).executed(), "没有真正执行");
            assert_eq!(pane.read(cx).desk.executions(), before, "定位命令不发起执行");
        })
        .unwrap();
    }

    /// R3/R4：多结果集页共享逻辑语句号；结果卡/上下文栏/消息页按逻辑语句标识，
    /// 定位与固定等动作使用物理页下标，不把第 2 条结果页当成第 1 条语句。
    #[gpui_kit::test]
    fn multi_result_sets_keep_logical_statement_identity_and_physical_action_target(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let draft = "CALL proc_orders();\nSELECT * FROM missing;";
        let second = "SELECT * FROM missing;";
        let second_start = draft.find(second).unwrap();
        let second_end = second_start + second.len();
        let at = second.find("missing").unwrap();
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                let mut first = result("CALL proc_orders();", "ok", &["a"], &["1"], None, "");
                first.result_set = Some((0, 2));
                let mut second_set = result("CALL proc_orders();", "ok", &["b"], &["2"], None, "");
                second_set.result_set = Some((1, 2));
                let raw = "relation \"missing\" does not exist";
                let mut failed = result(second, "error", &[], &[], None, raw);
                failed.range = Some((second_start, second_end));
                failed.error_mark = Some(ErrorMark::Statement);
                failed.error_at = Some(crate::query::exec::ErrorAt::Char(at));
                failed.error_code = Some("42P01".to_owned());
                failed.error = Some(ErrorInfo {
                    source: FailureSource::Server,
                    category: ErrorCategory::MissingObject,
                    raw_message: raw.to_owned(),
                    code: Some("42P01".to_owned()),
                    detail: None,
                    hint: None,
                    position: Some(crate::query::exec::ErrorAt::Char(at)),
                    write_outcome: WriteOutcome::Rejected,
                    effect: StatementEffect::ProvenReadOnly,
                    statement: Some(1),
                    result_set: None,
                    sent_sql: None,
                    inferred: false,
                });
                pane.desk.plant_run(vec![first, second_set, failed]);
                pane.desk.set_statement(2);
                pane.desk.remember_executed_draft();
            });
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let second_identity = diagnostic::statement_identity(Locale::ZhCn, Some(1), None);
            let third_identity = diagnostic::statement_identity(Locale::ZhCn, Some(2), None);
            let identity = window.find("query-context-identity").label().unwrap_or_default().to_owned();
            assert!(identity.contains(&second_identity), "上下文栏应显示逻辑第 2 条语句：{identity}");
            assert!(!identity.contains(&third_identity), "不能把物理第 3 页显示成第 3 条语句：{identity}");
            let pin = pane.update(cx, |pane, _| pane.desk.pin_current().expect("固定失败页"));
            let stored = pane.read(cx).desk.pinned().iter().find(|pin_result| pin_result.id == pin).cloned().expect("固定结果");
            assert_eq!(stored.statement, 1, "固定结果保留逻辑语句号");
            assert_eq!(stored.page, 2, "固定结果记录物理页下标");
            pane.update(cx, |pane, cx| pane.command("query-view:current", cx));
            let editor = pane.read(cx).editors.get("q").cloned().expect("editor");
            window.render_frame(cx);
            window.click("query-error-jump-panel", cx);
            window.render_frame(cx);
            let selected = editor.read(cx).selected_range(cx);
            assert_eq!((selected.start, selected.end), (second_start, second_end), "结果卡定位使用物理页 2，选中失败语句");
            // 消息页里的同一失败记录也按物理页定位。
            editor.update(cx, |editor, cx| editor.select_range(0..0, cx));
            pane.update(cx, |pane, cx| {
                pane.capture(cx);
                pane.command("query-view:messages", cx);
            });
            window.render_frame(cx);
            window.click("query-log-locate-2", cx);
            window.render_frame(cx);
            let selected = editor.read(cx).selected_range(cx);
            assert_eq!((selected.start, selected.end), (second_start, second_end), "消息页定位使用物理页 2，不落到第 1 条结果集");
        })
        .unwrap();
    }

    /// R5：只读连接上的写语句在本地守卫拒绝，不发送 SQL；界面显示结构化本地诊断卡。
    #[gpui_kit::test]
    fn read_only_connection_write_refusal_renders_structured_local_diagnostic_without_sending(cx: &mut TestAppContext) {
        use crate::connections::model::{ConnectionDraft, SecretInput};
        let dir = std::env::temp_dir().join(format!("rillsql-local-ro-{}", uuid::Uuid::new_v4()));
        let (window, pane) = open_in(cx, &dir, 1100., 720.);
        let services = cx.update(|cx| Arc::clone(&pane.read(cx).services));
        runtime().block_on(async {
            let mut draft = ConnectionDraft::blank(crate::connections::model::Engine::Sqlite);
            draft.id = Some("ro".to_owned());
            draft.name = "只读库".to_owned();
            draft.file_path = dir.join("ro.sqlite").to_string_lossy().into_owned();
            draft.read_only = true;
            services.connections.save(draft, SecretInput::default()).await.expect("保存只读连接");
        });
        services.query.note_read_only("ro", true);
        let update = "UPDATE orders SET total = 0 WHERE id = 1";
        let tab = TabSnap {
            id: "q".into(),
            draft: update.into(),
            connection_id: Some("ro".into()),
            connection_name: Some("只读库".into()),
            database: Some("shop".into()),
            engine: Some("postgres".into()),
        };
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&tab), Some("q"), Locale::ZhCn, window, cx);
                pane.command("execute-query", cx);
            });
        })
        .unwrap();
        assert_eq!(services.query.retained_run_count(), 0, "被拒绝的写语句没有运行记录");
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            {
                let pane = pane.read(cx);
                assert!(!pane.running(), "本地拒绝不发起执行");
                assert!(pane.desk.results().is_empty(), "本地拒绝不产生新结果");
                assert!(pane.desk.pending_risks().is_none(), "只读拒绝不弹风险确认");
                assert_eq!(pane.desk.executions(), 0, "被拒绝的派发不占执行次数");
            }
            assert!(window.find("query-local-diagnostic").visible(), "本地拦截有结构化诊断卡");
            let meta = window.find("query-local-meta").label().unwrap_or_default().to_owned();
            assert!(meta.contains(&i18n::text(Locale::ZhCn, "query.diagnostic.source.readOnly")), "来源为只读连接：{meta}");
            assert!(meta.contains(&i18n::text(Locale::ZhCn, "query.diagnostic.write.notSent")), "写入结果为未发送：{meta}");
            let reason = window.find("query-local-reason").label().unwrap_or_default().to_owned();
            assert!(reason.contains("只读"), "本地化拒绝原因：{reason}");
            let sql = window.find("query-local-sql").label().unwrap_or_default().to_owned();
            assert!(sql.contains("UPDATE orders"), "展示被拦 SQL：{sql}");
            assert!(window.try_find("query-local-copy").is_some(), "可复制本地原因");
            assert!(window.try_find("query-local-connection").is_some(), "提供连接编辑动作");
            assert!(window.try_find("query-local-retry").is_none(), "被拦写入不提供重试");
            assert!(window.try_find("query-local-locate").is_none(), "本地拦截没有可定位的结果");
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R4/R5：风险确认里取消后不发送 SQL；界面显示来源/类别/写入结果的本地诊断卡。
    #[gpui_kit::test]
    fn risk_cancel_renders_structured_local_diagnostic_without_sending(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        let draft = "DELETE FROM orders;";
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                pane.command("run-script", cx);
            });
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(pane.read(cx).awaiting_risk_confirmation(), "{}", pane.read(cx).note());
        })
        .unwrap();
        assert_eq!(cx.update(|cx| Arc::clone(&pane.read(cx).services)).query.retained_run_count(), 0, "取消确认不保留运行记录");
        cx.update_window(window, |_, window, cx| {
            window.click("query-act-cancel-risks", cx);
            window.render_frame(cx);
            window.render_frame(cx);
            {
                let pane = pane.read(cx);
                assert!(!pane.awaiting_risk_confirmation());
                assert!(!pane.running(), "取消确认不发起执行");
                assert!(pane.desk.results().is_empty(), "取消确认不产生结果");
                assert_eq!(pane.desk.executions(), 0, "取消确认不占执行次数");
            }
            assert!(window.find("query-local-diagnostic").visible(), "风险取消有结构化诊断卡");
            let meta = window.find("query-local-meta").label().unwrap_or_default().to_owned();
            assert!(meta.contains(&i18n::text(Locale::ZhCn, "query.diagnostic.source.risk")), "来源为风险确认取消：{meta}");
            assert!(meta.contains(&i18n::text(Locale::ZhCn, "query.diagnostic.category.riskBlocked")), "类别为风险拦截：{meta}");
            assert!(meta.contains(&i18n::text(Locale::ZhCn, "query.diagnostic.write.notSent")), "写入结果为未发送：{meta}");
            let statement = window.find("query-local-statement").label().unwrap_or_default().to_owned();
            assert!(statement.contains(&i18n::fill(&i18n::text(Locale::ZhCn, "query.local.statement"), &[("index", "1")])), "{statement}");
            let target = window.find("query-local-target-info").label().unwrap_or_default().to_owned();
            assert!(target.contains("笔记") && target.contains("main"), "显示目标：{target}");
            let sql = window.find("query-local-sql").label().unwrap_or_default().to_owned();
            assert!(sql.contains("DELETE FROM orders"), "展示被拦语句：{sql}");
            let reason = window.find("query-local-reason").label().unwrap_or_default().to_owned();
            assert!(reason.contains("已取消"), "本地化取消原因：{reason}");
            assert!(window.try_find("query-local-copy").is_some());
            assert!(window.try_find("query-local-retry").is_none(), "风险取消不提供重试");
            assert!(window.try_find("query-local-locate").is_none());
        })
        .unwrap();
    }

    /// R3/R5：没有结果时固定动作给出明确的“没有结果”原因，而不是静默隐藏为无原因。
    #[gpui_kit::test]
    fn pin_is_blocked_with_explicit_reason_when_no_results_exist(cx: &mut TestAppContext) {
        let (window, pane) = open(cx);
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", "SELECT 1")), Some("q"), Locale::ZhCn, window, cx);
            });
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(pane.read(cx).pin_blocked(), Some(diagnostic::ActionBlocked::NoResult));
            let reasons = window.find("query-action-reasons").label().unwrap_or_default().to_owned();
            assert!(
                reasons.contains(&diagnostic::reason_text(Locale::ZhCn, diagnostic::ActionBlocked::NoResult)),
                "上下文栏显示固定不可用原因：{reasons}"
            );
        })
        .unwrap();
    }

    /// R5：重试只重放失败的完整语句，不跟随可能过期的标签/编辑器选区。
    #[gpui_kit::test]
    fn retry_runs_only_the_failed_statement_even_with_stale_selection(cx: &mut TestAppContext) {
        use std::time::Duration;
        cx.executor().allow_parking();
        let dir = std::env::temp_dir().join(format!("rillsql-retry-{}", uuid::Uuid::new_v4()));
        let (window, pane) = open_in(cx, &dir, 1100., 720.);
        let database = dir.join("retry.sqlite");
        let fixture = runtime().block_on(async {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
                .await
                .unwrap();
            sqlx::query("CREATE TABLE visits (n INTEGER)").execute(&pool).await.unwrap();
            pool
        });
        let services = cx.update(|cx| Arc::clone(&pane.read(cx).services));
        runtime().block_on(services.connections.open_sqlite_for_test("notes", "Notes", &database)).unwrap();
        let draft = "SELECT 1 AS wrong;\nSELECT 42 AS answer;\nSELECT 3 AS tail;";
        let first = "SELECT 1 AS wrong;";
        let second = "SELECT 42 AS answer;";
        let second_start = draft.find(second).unwrap();
        let second_end = second_start + second.len();
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                let editor = pane.editors.get("q").cloned().expect("editor");
                let mut ok = result(first, "ok", &["wrong"], &["1"], None, "");
                ok.range = Some((0, first.len()));
                let mut failed = result(second, "error", &[], &[], None, "no such table: demo");
                failed.range = Some((second_start, second_end));
                failed.error_mark = Some(ErrorMark::Statement);
                failed.error_code = Some("42P01".to_owned());
                failed.error = Some(ErrorInfo {
                    source: FailureSource::Server,
                    category: ErrorCategory::MissingObject,
                    raw_message: "no such table: demo".to_owned(),
                    code: Some("42P01".to_owned()),
                    detail: None,
                    hint: None,
                    position: None,
                    write_outcome: WriteOutcome::Rejected,
                    effect: StatementEffect::ProvenReadOnly,
                    statement: Some(1),
                    result_set: None,
                    sent_sql: None,
                    inferred: false,
                });
                pane.desk.plant_run(vec![ok, failed]);
                pane.desk.set_statement(1);
                pane.desk.remember_executed_draft();
                // 模拟过期选区停留在第一条语句：重试不得按它执行。
                editor.update(cx, |editor, cx| editor.select_range(0..first.len(), cx));
                pane.capture(cx);
                assert_eq!(editor.read(cx).selected_range(cx), 0..first.len(), "前提：旧选区指向另一条语句");
            });
            window.render_frame(cx);
            window.click("query-error-retry", cx);
        })
        .unwrap();
        assert!(
            wait_for_tokio(cx, window, Duration::from_secs(15), |cx| cx.update(|cx| {
                let pane = pane.read(cx);
                !pane.running() && !pane.desk.results().is_empty()
            })),
            "重试没有在时限内完成"
        );
        cx.update(|cx| {
            let pane = pane.read(cx);
            let results = pane.desk.results();
            assert_eq!(results.len(), 1, "只重试失败的那一条语句");
            assert!(results[0].sql.contains("SELECT 42"), "实际发送失败语句：{}", results[0].sql);
            assert!(!results[0].sql.contains("SELECT 1"), "不能重放旧选区语句：{}", results[0].sql);
            assert_eq!(results[0].rows[0][0].as_deref(), Some("42"));
            let editor = pane.editors.get("q").cloned().expect("editor");
            let selection = editor.read(cx).selected_range(cx);
            assert_eq!((selection.start, selection.end), (second_start, second_end), "重试前选中失败语句完整范围");
        });
        runtime().block_on(fixture.close());
        services.connections.disconnect("notes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R5：含参数占位符的失败语句点 Retry 先进入原有变量确认，确认后才发送替换后的 SQL；绝不发送原始 :name。
    #[gpui_kit::test]
    fn retry_with_variables_enters_variable_confirmation_before_sending(cx: &mut TestAppContext) {
        use std::time::Duration;
        cx.executor().allow_parking();
        let dir = std::env::temp_dir().join(format!("rillsql-retry-var-{}", uuid::Uuid::new_v4()));
        let (window, pane) = open_in(cx, &dir, 1100., 720.);
        let database = dir.join("retry-vars.sqlite");
        let fixture = runtime().block_on(async {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
                .await
                .unwrap();
            sqlx::query("CREATE TABLE visits (n INTEGER)").execute(&pool).await.unwrap();
            pool
        });
        let services = cx.update(|cx| Arc::clone(&pane.read(cx).services));
        runtime().block_on(services.connections.open_sqlite_for_test("notes", "Notes", &database)).unwrap();
        let draft = "SELECT :answer AS answer;";
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                let mut failed = result(draft, "error", &[], &[], None, "no such table: demo");
                failed.range = Some((0, draft.len()));
                failed.error_mark = Some(ErrorMark::Statement);
                failed.error_code = Some("42P01".to_owned());
                failed.error = Some(ErrorInfo {
                    source: FailureSource::Server,
                    category: ErrorCategory::MissingObject,
                    raw_message: "no such table: demo".to_owned(),
                    code: Some("42P01".to_owned()),
                    detail: None,
                    hint: None,
                    position: None,
                    write_outcome: WriteOutcome::Rejected,
                    effect: StatementEffect::ProvenReadOnly,
                    statement: Some(0),
                    result_set: None,
                    sent_sql: None,
                    inferred: false,
                });
                pane.desk.plant_run(vec![failed]);
                pane.desk.remember_executed_draft();
            });
            window.render_frame(cx);
            window.click("query-error-retry", cx);
            window.render_frame(cx);
            window.render_frame(cx);
            {
                let pane = pane.read(cx);
                let fields = pane.desk.variables();
                assert!(fields.iter().any(|field| field.key == "answer"), "Retry 应进入变量确认：{fields:?}");
                assert!(!pane.running(), "变量确认前不发起执行");
                assert_eq!(pane.desk.executions(), 0, "变量确认前不占执行次数");
                assert_eq!(pane.desk.draft(), draft, "原草稿占位符保留");
            }
            assert!(window.try_find("query-act-confirm-variables").is_some(), "变量填写条出现");
            assert_eq!(services.query.retained_run_count(), 0, "变量确认前没有运行记录");
            pane.update(cx, |pane, _| {
                pane.variable_values.insert("answer".to_owned(), "42".to_owned());
            });
            window.render_frame(cx);
            window.click("query-act-confirm-variables", cx);
        })
        .unwrap();
        assert!(
            wait_for_tokio(cx, window, Duration::from_secs(15), |cx| cx.update(|cx| {
                let pane = pane.read(cx);
                !pane.running() && pane.desk.results().first().is_some_and(|view| view.status == "ok")
            })),
            "变量确认后重试没有在时限内完成"
        );
        cx.update(|cx| {
            let pane = pane.read(cx);
            let results = pane.desk.results();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].rows[0][0].as_deref(), Some("42"));
            assert!(!results[0].sql.contains(":answer"), "实际发送的是变量替换后的 SQL：{}", results[0].sql);
            assert!(results[0].sql.contains("'42'"), "{}", results[0].sql);
        });
        runtime().block_on(fixture.close());
        services.connections.disconnect("notes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R5：固定旧批失败卡的动作只跟随固定快照自身语句；新批结果集页数变化后，
    /// 不会把历史 page 下标套到当前批而定位或重试另一条语句。
    #[gpui_kit::test]
    fn pinned_failure_actions_use_their_own_snapshot_after_new_batch_pages_shift(cx: &mut TestAppContext) {
        use std::time::Duration;
        cx.executor().allow_parking();
        let dir = std::env::temp_dir().join(format!("rillsql-pin-action-{}", uuid::Uuid::new_v4()));
        let (window, pane) = open_in(cx, &dir, 1100., 720.);
        let database = dir.join("pin-action.sqlite");
        let fixture = runtime().block_on(async {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
                .await
                .unwrap();
            sqlx::query("CREATE TABLE visits (n INTEGER)").execute(&pool).await.unwrap();
            pool
        });
        let services = cx.update(|cx| Arc::clone(&pane.read(cx).services));
        runtime().block_on(services.connections.open_sqlite_for_test("notes", "Notes", &database)).unwrap();
        let draft = "CALL proc_orders();\nSELECT 42 AS answer;\nSELECT 999 AS wrong;";
        let first = "CALL proc_orders();";
        let second = "SELECT 42 AS answer;";
        let third = "SELECT 999 AS wrong;";
        let first_range = (0, first.len());
        let second_start = draft.find(second).unwrap();
        let second_range = (second_start, second_start + second.len());
        let third_start = draft.find(third).unwrap();
        let third_range = (third_start, third_start + third.len());
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                let mut first_page = result(first, "ok", &["a"], &["1"], None, "");
                first_page.range = Some(first_range);
                first_page.result_set = Some((0, 2));
                let mut second_page = result(first, "ok", &["b"], &["2"], None, "");
                second_page.range = Some(first_range);
                second_page.result_set = Some((1, 2));
                let raw = "no such table: demo";
                let mut failed = result(second, "error", &[], &[], None, raw);
                failed.range = Some(second_range);
                failed.error_mark = Some(ErrorMark::Statement);
                failed.error_code = Some("42P01".to_owned());
                failed.error = Some(ErrorInfo {
                    source: FailureSource::Server,
                    category: ErrorCategory::MissingObject,
                    raw_message: raw.to_owned(),
                    code: Some("42P01".to_owned()),
                    detail: None,
                    hint: None,
                    position: None,
                    write_outcome: WriteOutcome::Rejected,
                    effect: StatementEffect::ProvenReadOnly,
                    statement: Some(1),
                    result_set: None,
                    sent_sql: None,
                    inferred: false,
                });
                pane.desk.plant_run(vec![first_page, second_page, failed]);
                pane.desk.set_statement(2);
                pane.desk.remember_executed_draft();
                let pin = pane.desk.pin_current().expect("固定旧批失败页");
                assert_eq!(pane.desk.pinned().iter().find(|item| item.id == pin).map(|item| item.page), Some(2));
                // 新批：同一草稿但第一条语句不再拆分结果集，当前第 3 页变成另一条成功语句。
                let mut new_first = result(first, "ok", &["a"], &["1"], None, "");
                new_first.range = Some(first_range);
                let mut new_second = result(second, "ok", &["answer"], &["42"], None, "");
                new_second.range = Some(second_range);
                let mut wrong = result(third, "ok", &["wrong"], &["999"], None, "");
                wrong.range = Some(third_range);
                pane.desk.set_result_view(ResultView::Current);
                pane.desk.plant_run(vec![new_first, new_second, wrong]);
                pane.desk.remember_executed_draft();
                pane.desk.set_result_view(ResultView::Pinned(pin));
            });
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().expect("editor");
            window.click("query-error-jump-panel", cx);
            window.render_frame(cx);
            let selected = editor.read(cx).selected_range(cx);
            assert_eq!((selected.start, selected.end), second_range, "固定失败卡定位固定快照自己的失败语句，不落到新批第 3 页");
            window.click("query-error-retry", cx);
        })
        .unwrap();
        assert!(
            wait_for_tokio(cx, window, Duration::from_secs(15), |cx| cx.update(|cx| {
                let pane = pane.read(cx);
                !pane.running() && pane.desk.results().first().is_some_and(|view| view.status == "ok")
            })),
            "固定失败卡重试没有在时限内完成"
        );
        cx.update(|cx| {
            let pane = pane.read(cx);
            let results = pane.desk.results();
            assert_eq!(results.len(), 1);
            assert!(results[0].sql.contains("SELECT 42"), "重试固定快照的失败语句：{}", results[0].sql);
            assert!(!results[0].sql.contains("SELECT 999"), "不能重试新批同页下标里的另一条语句：{}", results[0].sql);
            assert_eq!(results[0].rows[0][0].as_deref(), Some("42"));
        });
        runtime().block_on(fixture.close());
        services.connections.disconnect("notes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R5：真实变量替换执行失败（place_statements aligned 分支让 view.sql 为替换后文本、
    /// range 指向草稿占位符原文）时，Locate 选中草稿原文范围，Retry 重新进入变量确认且只发送替换后 SQL。
    #[gpui_kit::test]
    fn real_aligned_variable_failure_locate_and_retry_use_draft_range_and_variable_confirmation(cx: &mut TestAppContext) {
        use std::time::Duration;
        cx.executor().allow_parking();
        let dir = std::env::temp_dir().join(format!("rillsql-aligned-var-{}", uuid::Uuid::new_v4()));
        let (window, pane) = open_in(cx, &dir, 1100., 720.);
        let database = dir.join("aligned-vars.sqlite");
        let fixture = runtime().block_on(async {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
                .await
                .unwrap();
            sqlx::query("CREATE TABLE visits (n INTEGER)").execute(&pool).await.unwrap();
            pool
        });
        let services = cx.update(|cx| Arc::clone(&pane.read(cx).services));
        runtime().block_on(services.connections.open_sqlite_for_test("notes", "Notes", &database)).unwrap();
        let draft = "SELECT :answer AS answer FROM missing_table;";
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                pane.command("execute-query", cx);
            });
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(pane.read(cx).desk.variables().iter().any(|field| field.key == "answer"), "首次执行先询问变量");
            pane.update(cx, |pane, _| {
                pane.variable_values.insert("answer".to_owned(), "42".to_owned());
            });
            window.render_frame(cx);
            window.click("query-act-confirm-variables", cx);
        })
        .unwrap();
        assert!(
            wait_for_tokio(cx, window, Duration::from_secs(15), |cx| cx.update(|cx| {
                let pane = pane.read(cx);
                !pane.running()
                    && pane.desk.results().first().is_some_and(|view| view.status == "error" && view.sql.contains("'42'"))
            })),
            "变量替换后的失败执行没有在时限内完成"
        );
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().expect("editor");
            let (view, range) = {
                let pane = pane.read(cx);
                let view = pane.desk.results()[0].clone();
                let range = view.range.expect("对齐后的失败语句有草稿范围");
                assert!(view.sql.contains("'42'") && !view.sql.contains(":answer"), "视图保存替换后的发送 SQL：{}", view.sql);
                let draft_slice = draft.get(range.0..range.1).expect("draft range");
                assert!(draft_slice.contains(":answer") && draft_slice != view.sql, "范围仍指向草稿占位符原文：{draft_slice}");
                (view, range)
            };
            let _ = view;
            assert!(window.find("query-diagnostic-card").visible());
            assert!(window.find("query-error-jump-panel").disabled() != Some(true), "对齐变量失败的 Locate 可用");
            assert!(window.find("query-error-retry").disabled() != Some(true), "对齐变量失败的 Retry 可用");
            window.click("query-error-jump-panel", cx);
            window.render_frame(cx);
            let selected = editor.read(cx).selected_range(cx);
            assert_eq!((selected.start, selected.end), range, "Locate 选中草稿原文范围");
            let selected_text = editor.read(cx).value(cx)[selected].to_owned();
            assert!(selected_text.contains(":answer"), "定位到草稿占位符语句：{selected_text}");
            let before_retry = pane.read(cx).desk.executions();
            window.click("query-error-retry", cx);
            window.render_frame(cx);
            window.render_frame(cx);
            {
                let pane = pane.read(cx);
                let fields = pane.desk.variables();
                assert!(fields.iter().any(|field| field.key == "answer"), "Retry 重新进入变量确认：{fields:?}");
                assert!(!pane.running(), "变量确认前不发起第二次执行");
                assert_eq!(pane.desk.executions(), before_retry, "未确认变量前不占执行次数");
            }
            pane.update(cx, |pane, _| {
                pane.variable_values.insert("answer".to_owned(), "7".to_owned());
            });
            window.render_frame(cx);
            window.click("query-act-confirm-variables", cx);
        })
        .unwrap();
        assert!(
            wait_for_tokio(cx, window, Duration::from_secs(15), |cx| cx.update(|cx| {
                let pane = pane.read(cx);
                !pane.running()
                    && pane.desk.results().first().is_some_and(|view| view.status == "error" && view.sql.contains("'7'"))
            })),
            "重试变量确认后的执行没有在时限内完成"
        );
        cx.update(|cx| {
            let pane = pane.read(cx);
            let results = pane.desk.results();
            assert_eq!(results[0].sql, "SELECT '7' AS answer FROM missing_table;", "只发送变量替换后的 SQL");
            assert!(!results[0].sql.contains(":answer"));
            let range = results[0].range.expect("第二次 aligned 失败仍有草稿范围");
            assert!(draft.get(range.0..range.1).is_some_and(|text| text.contains(":answer")));
        });
        runtime().block_on(fixture.close());
        services.connections.disconnect("notes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R5：固定结果来自变量替换对齐的真实接受路径时，旧批页数变化后 Locate/Retry 仍按固定快照
    /// 的草稿原文范围工作，Retry 进入变量确认而不是执行当前批同页的另一条语句。
    #[gpui_kit::test]
    fn pinned_aligned_variable_failure_uses_draft_identity_and_blocks_page_shift(cx: &mut TestAppContext) {
        use std::collections::HashMap;
        use std::time::Duration;
        cx.executor().allow_parking();
        let dir = std::env::temp_dir().join(format!("rillsql-pinned-aligned-{}", uuid::Uuid::new_v4()));
        let (window, pane) = open_in(cx, &dir, 1100., 720.);
        let database = dir.join("pinned-aligned.sqlite");
        let fixture = runtime().block_on(async {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
                .await
                .unwrap();
            sqlx::query("CREATE TABLE visits (n INTEGER)").execute(&pool).await.unwrap();
            pool
        });
        let services = cx.update(|cx| Arc::clone(&pane.read(cx).services));
        runtime().block_on(services.connections.open_sqlite_for_test("notes", "Notes", &database)).unwrap();
        let draft = "CALL proc_orders();\nSELECT :answer AS answer FROM missing_table;\nSELECT 999 AS wrong;";
        let first = "CALL proc_orders();";
        let second = "SELECT :answer AS answer FROM missing_table;";
        let third = "SELECT 999 AS wrong;";
        let first_range = (0, first.len());
        let second_start = draft.find(second).unwrap();
        let second_range = (second_start, second_start + second.len());
        let third_start = draft.find(third).unwrap();
        let third_range = (third_start, third_start + third.len());
        let mut before_retry = 0u32;
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let _ = pane.sync(std::slice::from_ref(&bound("q", draft)), Some("q"), Locale::ZhCn, window, cx);
                let fields = match pane.desk.begin_run(&pane.services.tasks, RunScope::Script, None) {
                    BeginRun::Variables(fields) => fields,
                    _ => panic!("expected variable confirmation"),
                };
                assert!(fields.iter().any(|field| field.key == "answer"));
                let mut values = HashMap::new();
                values.insert("answer".to_owned(), "42".to_owned());
                let substituted = pane.desk.confirm_variables(&values).expect("substituted script");
                let begin = match pane.desk.begin_run(&pane.services.tasks, RunScope::Script, Some(substituted.clone())) {
                    BeginRun::Risks(_) => {
                        let confirmed = pane.desk.confirm_risks().expect("confirm risk");
                        pane.desk.begin_run(&pane.services.tasks, RunScope::Script, Some(confirmed))
                    }
                    other => other,
                };
                let prepared = match begin {
                    BeginRun::Ready(prepared) => prepared,
                    _ => panic!("expected ready after variable and risk confirmation"),
                };
                let ticket = Ticket { tab_id: prepared.tab_id.clone(), token: prepared.token, version: prepared.version };
                let sent_second = crate::query::split::split_sql("sqlite", &substituted)
                    .pieces
                    .get(1)
                    .map(|piece| piece.text.clone())
                    .expect("substituted second statement");
                let raw = "no such table: missing_table";
                let error = ErrorInfo {
                    source: FailureSource::Server,
                    category: ErrorCategory::MissingObject,
                    raw_message: raw.to_owned(),
                    code: Some("42P01".to_owned()),
                    detail: None,
                    hint: None,
                    position: None,
                    write_outcome: WriteOutcome::Rejected,
                    effect: StatementEffect::ProvenReadOnly,
                    statement: Some(1),
                    result_set: None,
                    sent_sql: None,
                    inferred: false,
                };
                let dto = |sql: &str, status: &str, columns: &[&str], rows: &[&str], result_set: Option<(usize, usize)>, error: Option<ErrorInfo>| {
                    crate::query::commands::StatementDto {
                        sql: sql.to_owned(),
                        sent_sql: None,
                        rewrite: None,
                        status: status.to_owned(),
                        message: if status == "error" { raw.to_owned() } else { String::new() },
                        columns: columns.iter().map(|name| (*name).to_owned()).collect(),
                        column_types: Vec::new(),
                        rows: rows.iter().map(|value| vec![Some((*value).to_owned())]).collect(),
                        truncated: false,
                        affected: None,
                        elapsed_ms: Some(1),
                        error_at: None,
                        error_code: error.as_ref().and_then(|info| info.code.clone()),
                        error,
                        transaction: None,
                        result_set,
                    }
                };
                let run = RunDto {
                    id: "run-pinned-aligned".to_owned(),
                    connection_id: "notes".to_owned(),
                    connection_name: "笔记".to_owned(),
                    database: "main".to_owned(),
                    engine: "sqlite".to_owned(),
                    status: "error".to_owned(),
                    cancel: "none".to_owned(),
                    cancel_message: String::new(),
                    via_ssh: false,
                    fresh_channel: false,
                    statements: vec![
                        dto(first, "ok", &["a"], &["1"], Some((0, 2)), None),
                        dto(first, "ok", &["b"], &["2"], Some((1, 2)), None),
                        dto(&sent_second, "error", &[], &[], None, Some(error)),
                    ],
                    transaction: None,
                    started_at: String::new(),
                    elapsed_ms: 1,
                };
                assert!(pane.desk.accept_run(&pane.services.tasks, &ticket, run));
                assert_eq!(pane.desk.results().len(), 3);
                pane.desk.set_statement(2);
                let aligned = pane.desk.results()[2].clone();
                let range = aligned.range.expect("aligned failure range mapped to draft");
                assert_eq!(range, (second_range.0, second_range.1));
                assert_ne!(aligned.sql, draft.get(range.0..range.1).unwrap(), "真实 aligned：发送 SQL 与草稿占位符原文不同");
                let pin = pane.desk.pin_current().expect("pin old aligned failure");
                let pin_row = pane.desk.pinned().iter().find(|item| item.id == pin).cloned().expect("pinned row");
                assert_eq!(pin_row.page, 2);
                assert_eq!(pin_row.draft_sql.as_deref(), Some(second), "固定快照保存草稿侧原文");
                // 新批页数变化：第 3 页变成另一条成功语句，固定卡仍必须只认自己的第二条语句。
                let mut new_first = result(first, "ok", &["a"], &["1"], None, "");
                new_first.range = Some(first_range);
                let mut new_second = result("SELECT '42' AS answer FROM missing_table;", "ok", &["answer"], &["42"], None, "");
                new_second.range = Some(second_range);
                let mut wrong = result(third, "ok", &["wrong"], &["999"], None, "");
                wrong.range = Some(third_range);
                pane.desk.set_result_view(ResultView::Current);
                pane.desk.plant_run(vec![new_first, new_second, wrong]);
                pane.desk.remember_executed_draft();
                pane.desk.set_result_view(ResultView::Pinned(pin));
            });
            window.render_frame(cx);
            let editor = pane.read(cx).editors.get("q").cloned().expect("editor");
            assert!(window.find("query-error-jump-panel").disabled() != Some(true), "固定 aligned 失败 Locate 可用");
            assert!(window.find("query-error-retry").disabled() != Some(true), "固定 aligned 失败 Retry 可用");
            window.click("query-error-jump-panel", cx);
            window.render_frame(cx);
            let selected = editor.read(cx).selected_range(cx);
            assert_eq!((selected.start, selected.end), second_range, "固定失败卡定位固定快照自己的草稿语句，不落到新批第 3 页");
            before_retry = pane.read(cx).desk.executions();
            window.click("query-error-retry", cx);
            window.render_frame(cx);
            window.render_frame(cx);
            {
                let pane = pane.read(cx);
                let fields = pane.desk.variables();
                assert!(fields.iter().any(|field| field.key == "answer"), "固定失败卡 Retry 进入变量确认：{fields:?}");
                assert!(!pane.running(), "变量确认前不发起执行");
                assert_eq!(pane.desk.executions(), before_retry, "未确认变量前不占执行次数");
            }
            assert!(window.try_find("query-act-confirm-variables").is_some());
            pane.update(cx, |pane, _| {
                pane.variable_values.insert("answer".to_owned(), "7".to_owned());
            });
            window.render_frame(cx);
            window.click("query-act-confirm-variables", cx);
        })
        .unwrap();
        assert!(
            wait_for_tokio(cx, window, Duration::from_secs(15), |cx| cx.update(|cx| {
                let pane = pane.read(cx);
                !pane.running()
                    && pane.desk.results().first().is_some_and(|view| view.status == "error" && view.sql.contains("'7'"))
            })),
            "固定 aligned 失败卡 Retry 没有在时限内完成"
        );
        cx.update(|cx| {
            let pane = pane.read(cx);
            let results = pane.desk.results();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].sql, "SELECT '7' AS answer FROM missing_table;");
            assert!(!results[0].sql.contains("SELECT 999"), "不能执行新批同页的另一条语句");
            let range = results[0].range.expect("第二次 aligned 失败仍有草稿范围");
            assert!(draft.get(range.0..range.1).is_some_and(|text| text.contains(":answer")));
            assert_eq!(pane.desk.executions(), before_retry + 1);
        });
        runtime().block_on(fixture.close());
        services.connections.disconnect("notes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R4/R5：结果区、上下文栏与计划视图在 640/760/900/1360 和窄侧栏覆盖下不重叠；
    /// 画布工具条位于视口外，窄宽时不再压住计划节点。
    #[gpui_kit::test]
    fn results_and_plan_views_stay_unoverlapped_at_all_widths_and_with_side_overlay(cx: &mut TestAppContext) {
        for (width, height) in [(640., 800.), (760., 820.), (900., 900.), (1360., 900.)] {
            let (window, pane) = open_sized(cx, width, height);
            let tab = TabSnap {
                id: "q".into(),
                draft: "select 1".into(),
                connection_id: Some("pg".into()),
                connection_name: Some("pg".into()),
                database: Some("shop".into()),
                engine: Some("postgres".into()),
            };
            cx.update_window(window, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    let _ = pane.sync(std::slice::from_ref(&tab), Some("q"), Locale::ZhCn, window, cx);
                    pane.desk.plant_run(vec![pg_analyze_plan()]);
                });
                window.render_frame(cx);
                window.simulate_next_frame(cx);
                window.render_frame(cx);
                let within = |window: &gpui_kit::Window, id: &str| {
                    let element = window.find(gpui_kit::SharedString::from(id.to_owned()));
                    assert!(element.visible(), "{width}x{height}: {id} 应可见");
                    let b = element.bounds();
                    assert!(f32::from(b.left()) >= -0.5 && f32::from(b.top()) >= -0.5, "{width}x{height}: {id} 越界 {b:?}");
                    assert!(f32::from(b.right()) <= width + 0.5 && f32::from(b.bottom()) <= height + 0.5, "{width}x{height}: {id} 越界 {b:?}");
                    b
                };
                let context = within(window, "query-context-bar");
                let results = within(window, "query-results");
                let plan_head = within(window, "query-plan-head");
                let plan_body = within(window, "query-plan");
                let tools = within(window, "query-plan-canvas-tools");
                let canvas = within(window, "query-plan-canvas");
                assert!(f32::from(context.bottom()) <= f32::from(results.top()) + 0.5 || f32::from(context.top()) >= f32::from(results.bottom()) - 0.5, "{width}: 上下文栏与结果区不重叠");
                assert!(f32::from(plan_head.bottom()) <= f32::from(plan_body.top()) + 0.5, "{width}: 计划头与计划主体不重叠");
                assert!(f32::from(tools.bottom()) <= f32::from(canvas.top()) + 0.5, "{width}: 画布工具条在视口外，不压住节点 {tools:?} / {canvas:?}");
                // 打开右侧面板：窄宽是覆盖层，不改变结果区/计划布局；宽屏并排不重叠。
                window.click("query-side-toggle", cx);
                window.render_frame(cx);
                let side = within(window, "query-side-panel");
                if pane.read(cx).narrow {
                    assert!(window.try_find("query-side-overlay").is_some(), "{width}: 窄宽侧栏为覆盖层");
                    assert_eq!(window.find("query-plan-canvas").bounds().origin.x, canvas.origin.x, "{width}: 覆盖侧栏不改计划布局");
                } else {
                    let editor = within(window, "query-editor");
                    assert!(f32::from(side.left()) + 0.5 >= f32::from(editor.right()), "{width}: 宽屏侧栏不盖住编辑器");
                }
                window.click("query-side-close", cx);
                window.render_frame(cx);
                assert!(window.try_find("query-side-panel").is_none());
            })
            .unwrap();
        }
    }
}
