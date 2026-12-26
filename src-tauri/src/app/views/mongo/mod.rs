//! MongoDB 集合文档。过滤、新增、替换和删除都先校验；未确认不写库，失败时编辑内容还在。

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, ClipboardItem, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, Window, div, px,
};

use crate::application::write_error::WriteError;
use crate::ui::kit::{self, FieldSpec, Fields, Palette, Radius, Space, TypeScale};
use crate::ui::kit::ScrollAreaExt as _;
use crate::ui::read_table::cell_focus_ring;
use crate::ui::{EditMode, FormatViewer, FormatViewerEvent, TruncationState, ViewerSpec};

use crate::application::mongo::{DeleteOutcome, InsertOutcome, ReplaceOutcome};
use crate::application::AppServices;
use crate::app::views::writes::{self, End, Runs};
use crate::i18n::{self, Locale};
use crate::adapters::mongodb::docs::{CollectionSummary, DatabaseSummary, DocumentsPage, MongoDoc};

mod select;

const PAGE_LIMIT: u64 = 20;
/// 文档表每列的最小宽度：窄窗口靠横向滚动，不把列压到只剩省略号。
const DOC_COL_MIN: f32 = 120.;
/// 行尾查看/复制/编辑/删除四个图标列的宽度。
const DOC_ACTIONS_W: f32 = 124.;
/// 左栏以外至少这么宽才放得下「文档表 + 右侧面板」；窄于它时面板盖住文档区。
const PANEL_SPLIT_MIN_W: f32 = 760.;
/// 右侧面板与留给文档表的最小宽度。
const PANEL_MIN_W: f32 = 340.;
/// 表格视图最多显示的列数；其余字段仍能在整篇文档与 JSON 树里看到。
const DOC_COL_MAX: usize = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Field {
    Filter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditorMode {
    Insert,
    Replace,
}

/// 文档区六态：没目标、读取中、读取失败、空集合、筛选无命中、有行。
/// 空集合（无数据）与筛选无命中（用户操作后无结果）是两种语义，错误也不再伪装成"没有文档"。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DocsState {
    NeedTarget,
    Loading,
    Error,
    EmptyCollection,
    NoMatch,
    Rows,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterFind {
    Stay,
    ApplyFilter,
}

/// 文档在哪：打开面板或请求删除的那一刻记下来，之后的查看、保存、确认与写入都只认它，
/// 不再取左栏此刻选中的集合。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct DocTarget {
    connection_id: String,
    database: String,
    collection: String,
    /// 新增时还没有，为空。
    id_json: String,
}

impl DocTarget {
    fn same_collection(&self, other: &Self) -> bool {
        (&self.connection_id, &self.database, &self.collection) == (&other.connection_id, &other.database, &other.collection)
    }

    /// 给人看的写法：`库.集合 (_id=…)`。
    fn label(&self) -> String {
        if self.id_json.is_empty() {
            format!("{}.{}", self.database, self.collection)
        } else {
            format!("{}.{} (_id={})", self.database, self.collection, self.id_json)
        }
    }
}

/// 等用户确认的写入。确认框里的目标与内容、实际发出的写入都取自这一份。
#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingWrite {
    Insert { target: DocTarget, json: String },
    Replace { target: DocTarget, json: String },
    Delete { target: DocTarget },
}

impl PendingWrite {
    fn target(&self) -> &DocTarget {
        match self {
            PendingWrite::Insert { target, .. } | PendingWrite::Replace { target, .. } | PendingWrite::Delete { target } => target,
        }
    }

    fn json(&self) -> Option<&str> {
        match self {
            PendingWrite::Insert { json, .. } | PendingWrite::Replace { json, .. } => Some(json),
            PendingWrite::Delete { .. } => None,
        }
    }
}

/// 离开正在编辑的文档要做的事：等用户选保存、放弃或留下。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Leaving {
    command: String,
    /// 命令指着某一行时，那一行文档的 _id：保存后列表会重读，行号可能变。
    row_id: Option<String>,
}

/// 左栏里一份清单（库或集合）读到哪一步：空、读取中与失败各有各的说明，不混成一片空白。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum ListRead {
    #[default]
    Pending,
    Loading,
    Failed(String),
    Ready,
}

pub struct MongoPane {
    services: Arc<AppServices>,
    /// 绑着的工作项（`标签#代次`）与它打开的目标：切走再回来还是同一个就不重开。
    item: String,
    opened: String,
    /// 已经确认的写入：进行中的那一次，以及结果未知、还没核对的那一次。
    runs: Runs,
    /// 用户为核对未知结果发起的重新读取。
    verifying: bool,
    /// 最近一次写入的目标：结果未知时回到那里核对。
    written: Option<DocTarget>,
    locale: Locale,
    connection_id: String,
    connection_name: String,
    databases: Vec<DatabaseSummary>,
    database: String,
    databases_read: ListRead,
    collections: Vec<CollectionSummary>,
    collections_read: ListRead,
    collection: String,
    filter_input: String,
    applied_filter: String,
    pending_filter: String,
    after_find: AfterFind,
    skip: u64,
    documents: Vec<MongoDoc>,
    total: i64,
    columns: Vec<String>,
    view_open: bool,
    view_json: String,
    editor_open: bool,
    editor_mode: EditorMode,
    editor_text: String,
    editor_error: String,
    /// 正在编辑（或新增）的文档在哪。
    panel: Option<DocTarget>,
    /// 正在查看的文档在哪；编辑时查看留在下面，关掉编辑还看得到。
    viewed: Option<DocTarget>,
    /// 打开编辑时的内容：与它不同就是有未保存的改动。
    baseline: String,
    /// `editor_text` 是页面刚写的，下一帧放进编辑器；否则以编辑器里的为准。
    push_draft: bool,
    confirm: Option<PendingWrite>,
    leaving: Option<Leaving>,
    /// 用户选了“保存”再离开：写入成功后接着做。
    after_save: Option<Leaving>,
    /// 保存后要接着做的事指着某一行：等列表重读完再做。
    after_load: Option<Leaving>,
    /// 写入成功后要在列表里找到并停在上面的文档。
    locate: Option<String>,
    /// 光标格要滚进视野。
    reveal: bool,
    dialog: kit::DialogFocus,
    note: String,
    error: String,
    /// 数据区错误态的标题键：跟着失败来源走，读文档以外的失败不再套"读取文档失败"。
    error_title: &'static str,
    /// 文档读取本身失败：上一页的行还在也画错误态（带重试），
    /// 不拿旧行或"集合为空"顶替一次读失败。
    read_failed: bool,
    busy: bool,
    generation: u64,
    copied: String,
    focused: Option<Field>,
    fields: Fields<Field>,
    /// None 跟随窗口宽度；Some 是用户手动折叠或展开。
    nav_choice: Option<bool>,
    doc_tree: bool,
    viewer: Option<Entity<FormatViewer>>,
    viewer_sub: Option<Subscription>,
    viewer_editable: bool,
    viewport_w: f32,
    /// 分屏时外壳下发的这一侧宽度；为空时按整个窗口排版。
    side_w: Option<f32>,
    /// 文档表格整体只占一个 Tab 停靠点：方向键在格子间移动，Enter 打开当前格。
    cell_focus: Option<FocusHandle>,
    /// 键盘光标所在单元格（行、列下标），鼠标点格子也会同步到这里。
    focused_cell: Option<(usize, usize)>,
    /// 文档表的复制选区（与 `ui::read_table` 同一模型）；换页、换目标时清掉。
    doc_selection: Option<crate::ui::read_table::ReadSelection>,
    copy_menu: Option<select::CopyMenu>,
    /// 详情 / 编辑面板放宽。
    panel_wide: bool,
    /// 文档表的滚动位置：表头、行尾操作与滚动条都跟着它。
    docs_scroll: ScrollHandle,
    /// 关闭面板或结束确认后把焦点还给文档表。
    refocus_docs: bool,
    /// 刚打开编辑面板：下一帧把焦点放进编辑器。
    focus_editor: bool,
}

impl MongoPane {
    /// 分屏时按这一侧的宽度收合导航与工具；变了返回 true。
    pub fn set_side_width(&mut self, width: Option<f32>) -> bool {
        std::mem::replace(&mut self.side_w, width) != width
    }

    pub fn new(services: Arc<AppServices>) -> Self {
        Self {
            services,
            item: String::new(),
            opened: String::new(),
            runs: Runs::default(),
            verifying: false,
            written: None,
            locale: Locale::ZhCn,
            connection_id: String::new(),
            connection_name: String::new(),
            databases: Vec::new(),
            databases_read: ListRead::Pending,
            database: String::new(),
            collections: Vec::new(),
            collections_read: ListRead::Pending,
            collection: String::new(),
            filter_input: String::new(),
            applied_filter: String::new(),
            pending_filter: String::new(),
            after_find: AfterFind::Stay,
            skip: 0,
            documents: Vec::new(),
            total: 0,
            columns: Vec::new(),
            view_open: false,
            view_json: String::new(),
            editor_open: false,
            editor_mode: EditorMode::Insert,
            editor_text: String::new(),
            editor_error: String::new(),
            panel: None,
            viewed: None,
            baseline: String::new(),
            push_draft: false,
            confirm: None,
            leaving: None,
            after_save: None,
            after_load: None,
            locate: None,
            reveal: false,
            dialog: kit::DialogFocus::default(),
            note: String::new(),
            error: String::new(),
            error_title: "mongo.tab.loadFailed",
            read_failed: false,
            busy: false,
            generation: 0,
            copied: String::new(),
            focused: None,
            fields: Fields::default(),
            nav_choice: None,
            doc_tree: false,
            viewer: None,
            viewer_sub: None,
            viewer_editable: false,
            viewport_w: 1200.,
            side_w: None,
            cell_focus: None,
            focused_cell: None,
            doc_selection: None,
            copy_menu: None,
            panel_wide: false,
            docs_scroll: ScrollHandle::new(),
            refocus_docs: false,
            focus_editor: false,
        }
    }

    pub fn set_locale(&mut self, locale: Locale) {
        self.locale = locale;
    }

    /// 连接改名：只更新页头/状态行展示用的连接名，不重开面板、不丢已读文档与未保存编辑。
    /// 返回是否真的变了（调用方据此重绘）。
    pub fn set_connection_display(&mut self, name: &str) -> bool {
        let name = name.trim();
        if self.connection_name.trim() == name {
            return false;
        }
        self.connection_name = name.to_owned();
        true
    }

    /// 面板当前绑定的连接 id（外壳据此把改名后的展示名对齐到当前连接清单）。
    pub fn connection_id(&self) -> &str {
        &self.connection_id
    }

    pub fn running(&self) -> bool {
        self.busy
    }

    pub fn set_filter(&mut self, value: &str) {
        self.filter_input = value.to_owned();
    }

    pub fn set_editor(&mut self, value: &str) {
        self.editor_text = value.to_owned();
        self.push_draft = true;
        self.editor_open = true;
        if self.panel.is_none() {
            self.panel = Some(self.here());
        }
    }

    pub fn filter_input(&self) -> &str {
        &self.filter_input
    }

    pub fn applied_filter(&self) -> &str {
        &self.applied_filter
    }

    pub fn editor_text(&self) -> &str {
        &self.editor_text
    }

    pub fn editor_open(&self) -> bool {
        self.editor_open
    }

    pub fn documents(&self) -> &[MongoDoc] {
        &self.documents
    }

    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    pub fn total(&self) -> i64 {
        self.total
    }

    pub fn skip(&self) -> u64 {
        self.skip
    }

    pub fn database(&self) -> &str {
        &self.database
    }

    pub fn collection(&self) -> &str {
        &self.collection
    }

    pub fn databases(&self) -> &[DatabaseSummary] {
        &self.databases
    }

    pub fn collections(&self) -> &[CollectionSummary] {
        &self.collections
    }

    pub fn error(&self) -> &str {
        &self.error
    }

    pub fn note(&self) -> &str {
        &self.note
    }

    /// 错误态的标题键，测试用它确认标题跟着失败来源走。
    #[cfg(test)]
    pub fn error_title(&self) -> &'static str {
        self.error_title
    }

    /// 这次错误是否来自文档读取本身。
    #[cfg(test)]
    pub fn read_failed(&self) -> bool {
        self.read_failed
    }

    pub fn copied(&self) -> &str {
        &self.copied
    }

    pub fn view_json(&self) -> &str {
        &self.view_json
    }

    pub fn view_open(&self) -> bool {
        self.view_open
    }

    #[cfg(test)]
    pub fn focused_cell(&self) -> Option<(usize, usize)> {
        self.focused_cell
    }

    #[cfg(test)]
    pub fn docs_state_name(&self) -> &'static str {
        match self.docs_state() {
            DocsState::NeedTarget => "need-target",
            DocsState::Loading => "loading",
            DocsState::Error => "error",
            DocsState::EmptyCollection => "empty",
            DocsState::NoMatch => "no-match",
            DocsState::Rows => "rows",
        }
    }

    pub fn confirm_open(&self) -> bool {
        self.confirm.is_some()
    }

    /// 有问题等用户回答：写入确认，或者离开未保存的文档。
    pub fn awaiting_choice(&self) -> bool {
        self.confirm.is_some() || self.leaving.is_some()
    }

    #[cfg(test)]
    pub fn leaving(&self) -> bool {
        self.leaving.is_some()
    }

    /// 待确认的写入说成一句话：动作、目标与内容。
    pub fn confirm_prompt(&self) -> String {
        let Some(write) = &self.confirm else { return String::new() };
        let target = write.target().label();
        match write.json() {
            Some(json) => format!("{} · {target} · {}", self.confirm_action_text(), json.replace('\n', " ")),
            None => i18n::fill(&self.text("mongo.docs.deletePrompt"), &[("target", &target)]),
        }
    }

    fn confirm_action_text(&self) -> String {
        self.text(match self.confirm {
            Some(PendingWrite::Delete { .. }) => "mongo.tab.confirmDelete",
            Some(PendingWrite::Insert { .. }) => "mongo.tab.saveInsert",
            Some(PendingWrite::Replace { .. }) => "mongo.tab.saveReplace",
            None => "common.save",
        })
    }

    /// 左栏此刻选中的集合。
    fn here(&self) -> DocTarget {
        DocTarget { connection_id: self.connection_id.clone(), database: self.database.clone(), collection: self.collection.clone(), id_json: String::new() }
    }

    /// 列表里某篇文档的位置。
    fn target_of(&self, doc: &MongoDoc) -> DocTarget {
        DocTarget { id_json: doc.id_json.clone(), ..self.here() }
    }

    /// 编辑器里打的字收进草稿；页面刚写进草稿、还没送到编辑器的不动。
    fn sync_draft(&mut self, cx: &gpui_kit::App) {
        if self.editor_open && self.viewer_editable && !self.push_draft {
            if let Some(viewer) = &self.viewer {
                self.editor_text = viewer.read(cx).draft().to_owned();
            }
        }
    }

    /// 编辑面板里有没有保存的改动。
    pub fn unsaved(&self) -> bool {
        self.editor_open && self.editor_text != self.baseline
    }

    fn open_editor(&mut self, mode: EditorMode, target: DocTarget, text: String) {
        self.editor_mode = mode;
        self.panel = Some(target);
        self.baseline = text.clone();
        self.editor_text = text;
        self.push_draft = true;
        self.editor_error.clear();
        self.editor_open = true;
        self.focus_editor = true;
        // 每次编辑用新的编辑器：上一篇的草稿与撤销记录不带过来。
        self.viewer = None;
        self.viewer_sub = None;
        self.error.clear();
    }

    /// 收起文档面板，内容与目标一起放掉。
    fn close_panel(&mut self) {
        self.view_open = false;
        self.view_json.clear();
        self.viewed = None;
        self.close_editor();
    }

    fn close_editor(&mut self) {
        self.editor_open = false;
        self.panel = None;
        self.editor_text.clear();
        self.baseline.clear();
        self.push_draft = false;
        self.editor_error.clear();
        self.viewer = None;
        self.viewer_sub = None;
    }

    /// 命令会离开正在编辑的文档，或者拿别的内容顶掉它。
    fn leaves_document(&self, id: &str) -> bool {
        const ROWS: [&str; 5] = ["mongo-database:", "mongo-collection:", "mongo-view:", "mongo-cell:", "mongo-edit:"];
        match id {
            "mongo-insert" | "mongo-filter" | "mongo-clear-filter" | "mongo-editor-close" => true,
            "mongo-prev" => self.skip > 0,
            "mongo-next" => self.can_next(),
            "mongo-view-table" => self.doc_tree,
            "mongo-view-tree" => !self.doc_tree,
            "mongo-outcome-refresh" => match (&self.written, &self.panel) {
                (Some(written), Some(panel)) => !written.same_collection(panel),
                _ => false,
            },
            _ => ROWS.iter().any(|prefix| id.starts_with(prefix)),
        }
    }

    fn leaving_for(&self, id: &str) -> Leaving {
        let row = ["mongo-view:", "mongo-cell:", "mongo-edit:"].iter().find_map(|prefix| id.strip_prefix(prefix)).and_then(|rest| rest.split(':').next());
        Leaving { command: id.to_owned(), row_id: row.and_then(|index| self.doc_at(index)).map(|doc| doc.id_json) }
    }

    /// 离开前选了“保存”：照常校验、确认，写入成功后再走。校验没过就留在原处。
    fn save_then_leave(&mut self) {
        let Some(leaving) = self.leaving.take() else { return };
        self.ask_save();
        if self.confirm.is_some() {
            self.after_save = Some(leaving);
        }
    }

    fn discard_and_leave(&mut self, cx: &mut Context<Self>) {
        let Some(leaving) = self.leaving.take() else { return };
        self.close_editor();
        self.run_command(&leaving.command, cx);
    }

    #[cfg(test)]
    pub fn plant_documents(&mut self, database: &str, collection: &str, docs: Vec<MongoDoc>) {
        self.connection_id = "missing".into();
        self.connection_name = "文档".into();
        self.database = database.into();
        self.collection = collection.into();
        self.documents = docs;
        self.total = self.documents.len() as i64;
        self.columns = columns_of(&self.documents);
    }

    fn clear_confirm(&mut self) {
        self.confirm = None;
        self.leaving = None;
        self.after_save = None;
        self.after_load = None;
    }

    fn reset_target_state(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.busy = false;
        self.connection_id.clear();
        self.connection_name.clear();
        self.databases.clear();
        self.databases_read = ListRead::Pending;
        self.collections_read = ListRead::Pending;
        self.database.clear();
        self.collections.clear();
        self.collection.clear();
        self.filter_input.clear();
        self.applied_filter.clear();
        self.pending_filter.clear();
        self.after_find = AfterFind::Stay;
        self.skip = 0;
        self.documents.clear();
        self.total = 0;
        self.columns.clear();
        self.close_panel();
        self.editor_mode = EditorMode::Insert;
        self.clear_confirm();
        self.locate = None;
        self.note.clear();
        self.error.clear();
        self.error_title = "mongo.tab.loadFailed";
        self.read_failed = false;
        self.copied.clear();
        self.fields = Fields::default();
        self.nav_choice = None;
        self.doc_tree = false;
        self.viewer_editable = false;
        self.focused_cell = None;
        self.doc_selection = None;
        self.copy_menu = None;
    }

    fn nav_collapsed(&self, width: f32) -> bool {
        self.nav_choice.unwrap_or(width < kit::NARROW_PAGE_WIDTH)
    }

    /// 文档区六态：先分清"没目标 / 读取中 / 读取失败 / 空集合 / 筛选无命中 / 有行"，
    /// 再决定画哪一种；错误不再和"这个集合没有文档"共用同一块。
    fn docs_state(&self) -> DocsState {
        if self.connection_id.is_empty() || self.database.is_empty() || self.collection.is_empty() {
            return DocsState::NeedTarget;
        }
        if self.busy && self.documents.is_empty() {
            return DocsState::Loading;
        }
        // 读文档失败不再分"有没有旧行"：一次失败的读取既不能让上一页的行冒充当前结果，
        // 也不能退化成"集合为空"。
        if !self.error.is_empty() && (self.read_failed || self.documents.is_empty()) {
            return DocsState::Error;
        }
        if self.documents.is_empty() {
            return if self.applied_filter.trim().is_empty() { DocsState::EmptyCollection } else { DocsState::NoMatch };
        }
        DocsState::Rows
    }

    /// 表格视图显示的列：最多 DOC_COL_MAX 列。
    fn shown_columns(&self) -> Vec<String> {
        self.columns.iter().take(DOC_COL_MAX).cloned().collect()
    }

    /// 重试跟随当前目标层级：还没选到集合时重读集合清单，否则重读当前页。
    fn docs_retry_command(&self) -> &'static str {
        if self.database.is_empty() || self.collection.is_empty() { "mongo-refresh-db" } else { "mongo-refresh" }
    }

    /// 文档表格的键盘等价操作：方向键移动光标格，Home/End 到首末列，Enter/空格打开当前格，
    /// Esc 只收起只读查看（编辑中的草稿不能因为一次 Esc 丢掉）。返回是否吃掉了这次按键。
    fn cell_key(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        if self.documents.is_empty() {
            return false;
        }
        let rows = self.documents.len();
        let columns = self.shown_columns().len().max(1);
        let (row, column) = self.focused_cell.unwrap_or((0, 0));
        let row = row.min(rows - 1);
        let column = column.min(columns - 1);
        match key {
            "up" => self.focused_cell = Some((row.saturating_sub(1), column)),
            "down" => self.focused_cell = Some(((row + 1).min(rows - 1), column)),
            "left" => self.focused_cell = Some((row, column.saturating_sub(1))),
            "right" => self.focused_cell = Some((row, (column + 1).min(columns - 1))),
            "home" => self.focused_cell = Some((row, 0)),
            "end" => self.focused_cell = Some((row, columns - 1)),
            "enter" | "space" => {
                let Some(column) = self.shown_columns().get(column).cloned() else { return false };
                self.focused_cell = Some((row, self.focused_cell.map_or(0, |(_, column)| column)));
                self.command(&format!("mongo-cell:{row}:{column}"), cx);
            }
            "escape" => {
                if !self.view_open && !self.editor_open {
                    self.focused_cell = None;
                } else if self.view_open && !self.editor_open {
                    self.close_panel();
                    self.refocus_docs = true;
                } else {
                    return false;
                }
            }
            _ => return false,
        }
        true
    }

    /// 键盘移到的格子滚进可视范围：只挪看不见的那一段，鼠标点格子不走这里。
    fn reveal_cell(&self, m: &kit::Metrics) {
        let Some((row, column)) = self.focused_cell else { return };
        let view = self.docs_scroll.bounds().size;
        let (view_w, view_h) = (f32::from(view.width), f32::from(view.height));
        if view_w <= 0. || view_h <= 0. {
            return;
        }
        let columns = self.shown_columns().len().max(1) as f32;
        let row_w = self.docs_row_min_w(m).max(view_w);
        let pad = self.docs_pad(m);
        let cell_w = (row_w - DOC_ACTIONS_W - pad * 2.) / columns;
        let shift = |offset: f32, start: f32, end: f32, room: f32| {
            if start < -offset {
                -start
            } else if end > room - offset {
                room - end
            } else {
                offset
            }
        };
        let offset = self.docs_scroll.offset();
        let left = if column == 0 { 0. } else { pad + column as f32 * cell_w };
        let x = shift(f32::from(offset.x), left, pad + (column + 1) as f32 * cell_w, view_w);
        let row_h = m.grid_row_h();
        let y = shift(f32::from(offset.y), row as f32 * row_h, (row + 1) as f32 * row_h, view_h);
        self.docs_scroll.set_offset(gpui_kit::point(px(x.min(0.)), px(y.min(0.))));
    }

    /// 文档表的左右内边距：与上面的标题、筛选框左缘对齐。
    fn docs_pad(&self, m: &kit::Metrics) -> f32 {
        m.for_viewport(self.viewport_w).page_pad
    }

    /// 一行至少多宽：每列不窄于 [`DOC_COL_MIN`]，行尾给操作图标留位。
    fn docs_row_min_w(&self, m: &kit::Metrics) -> f32 {
        self.shown_columns().len() as f32 * DOC_COL_MIN + DOC_ACTIONS_W + self.docs_pad(m) * 2.
    }

    /// 标签显示到这个页面上。同一个标签、同一个目标原样留着：待确认的写入、编辑内容与执行状态都在。
    pub fn open_item(&mut self, spec: &str, item: &str, identity: &str, cx: &mut Context<Self>) {
        if self.item == item && self.opened == identity {
            return;
        }
        self.item = item.to_owned();
        self.opened = identity.to_owned();
        self.open_spec(spec, cx);
    }

    pub fn writing(&self) -> bool {
        self.runs.running()
    }

    pub fn runs(&mut self) -> &mut Runs {
        &mut self.runs
    }

    pub fn outcome_unverified(&self) -> bool {
        self.runs.unverified().is_some()
    }

    fn verified(&mut self) {
        if self.runs.verify() {
            self.note = self.text("writes.checked");
            self.error.clear();
        }
    }

    /// 回到结果未知的那次写入所在的集合再读；读到之后才解除限制。
    pub(crate) fn reload_to_verify(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.runs.unverified().map(|run| run.target.clone()) else { return };
        let Some(DocTarget { database, collection, .. }) = self.written.clone().filter(|written| written.connection_id == self.connection_id) else {
            self.show_error(i18n::fill(&self.text("writes.elsewhere"), &[("target", &target)]));
            return;
        };
        // 带着筛选或停在后面的页，看不到那次写入的结果。
        self.clear_confirm();
        self.filter_input.clear();
        self.applied_filter.clear();
        self.skip = 0;
        if (&self.database, &self.collection) != (&database, &collection) {
            self.leave_collection();
        }
        self.collection = collection;
        if self.database == database {
            self.load_page(AfterFind::Stay, cx);
        } else {
            self.database = database;
            self.collections.clear();
            self.documents.clear();
            self.load_collections(cx);
        }
        self.verifying = self.busy;
    }

    pub fn open_spec(&mut self, spec: &str, cx: &mut Context<Self>) {
        self.reset_target_state();
        self.verifying = false;
        let Some((id, name, database, collection)) = parse_spec(spec) else {
            self.show_error(self.text("mongo.tab.needConnection"));
            cx.notify();
            return;
        };
        self.connection_id = id;
        self.connection_name = name;
        self.database = database;
        self.collection = collection;
        self.refresh_databases(cx);
    }

    pub fn command(&mut self, id: &str, cx: &mut Context<Self>) {
        let local = matches!(
            id,
            "mongo-cancel" | "mongo-leave-stay" | "mongo-nav-toggle" | "mongo-view-table" | "mongo-view-tree" | "mongo-view-close" | "mongo-editor-close" | "mongo-panel-size"
        );
        if self.busy && !local {
            self.show_error(self.text("mongo.tab.loading"));
            cx.notify();
            return;
        }
        self.sync_draft(cx);
        if self.leaves_document(id) && self.unsaved() {
            self.leaving = Some(self.leaving_for(id));
            cx.notify();
            return;
        }
        self.run_command(id, cx);
    }

    fn run_command(&mut self, id: &str, cx: &mut Context<Self>) {
        if id == "mongo-refresh-db" {
            self.refresh_databases(cx);
        } else if let Some(index) = id.strip_prefix("mongo-database:") {
            self.pick_database(index, cx);
        } else if let Some(index) = id.strip_prefix("mongo-collection:") {
            self.pick_collection(index, cx);
        } else if id == "mongo-filter" {
            self.skip = 0;
            self.load_page(AfterFind::ApplyFilter, cx);
        } else if id == "mongo-clear-filter" {
            self.filter_input.clear();
            self.applied_filter.clear();
            self.pending_filter.clear();
            self.skip = 0;
            self.load_page(AfterFind::Stay, cx);
        } else if id == "mongo-refresh" {
            self.load_page(AfterFind::Stay, cx);
        } else if id == "mongo-prev" {
            if self.skip > 0 {
                self.skip = next_skip(self.skip, PAGE_LIMIT, -1);
                self.load_page(AfterFind::Stay, cx);
            }
        } else if id == "mongo-next" {
            if self.can_next() {
                self.skip = next_skip(self.skip, PAGE_LIMIT, 1);
                self.load_page(AfterFind::Stay, cx);
            }
        } else if let Some(index) = id.strip_prefix("mongo-view:") {
            self.open_view(index);
        } else if id == "mongo-view-close" {
            self.close_panel();
            self.refocus_docs = true;
        } else if id == "mongo-editor-close" {
            self.close_editor();
            self.refocus_docs = true;
        } else if let Some(index) = id.strip_prefix("mongo-copy:") {
            self.copy_doc(index, cx);
        } else if let Some(index) = id.strip_prefix("mongo-edit:") {
            self.open_edit(index);
        } else if id == "mongo-insert" {
            self.open_editor(EditorMode::Insert, self.here(), "{\n  \"status\": \"active\"\n}".to_owned());
            self.note.clear();
        } else if id == "mongo-save" {
            self.ask_save();
        } else if id == "mongo-leave-save" {
            self.save_then_leave();
        } else if id == "mongo-leave-discard" {
            self.discard_and_leave(cx);
        } else if id == "mongo-leave-stay" {
            self.leaving = None;
        } else if let Some(index) = id.strip_prefix("mongo-delete:") {
            self.ask_delete(index);
        } else if id == "mongo-outcome-refresh" {
            self.reload_to_verify(cx);
        } else if id == "mongo-outcome-verified" {
            self.verified();
        } else if id == "mongo-confirm" {
            self.run_confirm(cx);
        } else if id == "mongo-cancel" {
            self.clear_confirm();
            self.refocus_docs = !self.editor_open;
            self.focus_editor = self.editor_open && self.editor_mode == EditorMode::Insert;
        } else if id == "mongo-nav-toggle" {
            self.nav_choice = Some(!self.nav_collapsed(self.viewport_w));
        } else if id == "mongo-view-table" {
            self.doc_tree = false;
        } else if id == "mongo-view-tree" {
            self.doc_tree = true;
        } else if id == "mongo-panel-size" {
            self.panel_wide = !self.panel_wide;
        } else if let Some(rest) = id.strip_prefix("mongo-cell:") {
            let mut parts = rest.splitn(2, ':');
            let row = parts.next().unwrap_or("");
            let column = parts.next().unwrap_or("");
            self.open_cell(row, column);
        }
        cx.notify();
    }

    fn pick_database(&mut self, index: &str, cx: &mut Context<Self>) {
        let Ok(index) = index.parse::<usize>() else { return };
        let Some(database) = self.databases.get(index) else { return };
        self.database = database.name.clone();
        self.collection.clear();
        // 旧库的集合不留在新库名下面。
        self.collections.clear();
        self.leave_collection();
        self.load_collections(cx);
    }

    /// 换库或换集合：面板、确认与旧集合的行都不带过去。
    fn leave_collection(&mut self) {
        self.close_panel();
        self.clear_confirm();
        self.locate = None;
        self.documents.clear();
        self.columns.clear();
        self.total = 0;
        self.focused_cell = None;
        self.doc_selection = None;
        self.docs_scroll.set_offset(gpui_kit::point(px(0.), px(0.)));
    }

    fn pick_collection(&mut self, index: &str, cx: &mut Context<Self>) {
        let Ok(index) = index.parse::<usize>() else { return };
        let Some(collection) = self.collections.get(index) else { return };
        self.collection = collection.name.clone();
        // 窄窗口的左栏是盖在内容上的抽屉：选好就收起，直接看到文档。
        if self.viewport_w < kit::NARROW_PAGE_WIDTH {
            self.nav_choice = None;
        }
        self.leave_collection();
        self.skip = 0;
        self.applied_filter.clear();
        self.filter_input.clear();
        self.load_page(AfterFind::Stay, cx);
    }

    fn refresh_databases(&mut self, cx: &mut Context<Self>) {
        if self.connection_id.is_empty() {
            self.show_error(self.text("mongo.tab.needConnection"));
            return;
        }
        self.databases_read = ListRead::Loading;
        let connections = Arc::clone(&self.services.connections);
        let connection_id = self.connection_id.clone();
        self.spawn(cx, true, async move { crate::application::mongo::list_databases(connections.as_ref(), &connection_id).await }, Self::finish_databases);
    }

    fn finish_databases(&mut self, result: Result<Vec<DatabaseSummary>, String>, cx: &mut Context<Self>) {
        match result {
            Ok(rows) => {
                self.databases = rows;
                self.databases_read = ListRead::Ready;
                self.error.clear();
                if !self.database.is_empty() {
                    self.load_collections(cx);
                }
            }
            Err(message) => {
                self.databases_read = ListRead::Failed(message.clone());
                self.show_error_as("mongo.tab.listDatabasesFailed", message);
            }
        }
    }

    fn load_collections(&mut self, cx: &mut Context<Self>) {
        if self.database.is_empty() {
            self.show_error(self.text("mongo.tab.needCollection"));
            return;
        }
        let connections = Arc::clone(&self.services.connections);
        let connection_id = self.connection_id.clone();
        let database = self.database.clone();
        self.collections_read = ListRead::Loading;
        self.spawn(
            cx,
            false,
            async move { crate::application::mongo::list_collections(connections.as_ref(), &connection_id, &database).await },
            Self::finish_collections,
        );
    }

    fn finish_collections(&mut self, result: Result<Vec<CollectionSummary>, String>, cx: &mut Context<Self>) {
        match result {
            Ok(rows) => {
                self.collections = rows;
                self.collections_read = ListRead::Ready;
                self.error.clear();
                if !self.collection.is_empty() {
                    self.load_page(AfterFind::Stay, cx);
                }
            }
            Err(message) => {
                self.verifying = false;
                self.collections_read = ListRead::Failed(message.clone());
                self.show_error_as("mongo.tab.listCollectionsFailed", message);
            }
        }
    }

    fn load_page(&mut self, after: AfterFind, cx: &mut Context<Self>) {
        if self.connection_id.is_empty() {
            self.show_error(self.text("mongo.tab.needConnection"));
            return;
        }
        if self.database.is_empty() || self.collection.is_empty() {
            self.show_error(self.text("mongo.tab.needCollection"));
            return;
        }
        self.after_find = after;
        let filter = match after {
            AfterFind::ApplyFilter => self.filter_input.trim().to_owned(),
            AfterFind::Stay => self.applied_filter.clone(),
        };
        self.pending_filter = filter.clone();
        let filter_arg = if filter.is_empty() { None } else { Some(filter) };
        let connections = Arc::clone(&self.services.connections);
        let connection_id = self.connection_id.clone();
        let database = self.database.clone();
        let collection = self.collection.clone();
        let skip = self.skip;
        self.spawn(
            cx,
            false,
            async move {
                crate::application::mongo::find_documents(connections.as_ref(), &connection_id, &database, &collection, Some(skip), Some(PAGE_LIMIT), filter_arg).await
            },
            Self::finish_find,
        );
    }

    fn finish_find(&mut self, result: Result<DocumentsPage, String>, cx: &mut Context<Self>) {
        // 读的正是那次写入所在的集合，才算核对过。
        let verifying = std::mem::take(&mut self.verifying)
            && self.written.as_ref().is_some_and(|written| written.same_collection(&self.here()));
        let (locate, after_load) = (self.locate.take(), self.after_load.take());
        match result {
            Ok(page) => {
                if verifying {
                    self.verified();
                }
                if self.after_find == AfterFind::ApplyFilter {
                    self.applied_filter = self.pending_filter.clone();
                }
                self.documents = page.documents;
                self.total = page.total;
                self.columns = columns_of(&self.documents);
                self.doc_selection = None;
                self.focused_cell = self.focused_cell.filter(|(row, _)| *row < self.documents.len());
                self.error.clear();
                if let Some(id) = locate {
                    self.stop_at(&id);
                }
                if let Some(leaving) = after_load {
                    self.resume(leaving, cx);
                }
            }
            Err(message) => {
                // 只留一处呈现：数据区的错误态（带重试）。同一句错误不再同时写进筛选条旁边的红条，
                // 否则一次失败会出现两条说明和两个重试入口。
                self.show_error_as("mongo.tab.loadFailed", message);
            }
        }
    }

    fn open_cell(&mut self, index: &str, column: &str) {
        let Some(doc) = self.doc_at(index) else { return };
        let Some(text) = cell_fragment(&doc.json, column) else { return };
        self.show_document(&doc, text);
    }

    fn show_document(&mut self, doc: &MongoDoc, text: String) {
        self.close_editor();
        self.viewed = Some(self.target_of(doc));
        self.view_json = text;
        self.view_open = true;
        self.error.clear();
    }

    fn open_view(&mut self, index: &str) {
        let Some(doc) = self.doc_at(index) else { return };
        self.show_document(&doc, pretty_json(&doc.json));
    }

    fn copy_doc(&mut self, index: &str, cx: &mut Context<Self>) {
        let Some(doc) = self.doc_at(index) else { return };
        let text = pretty_json(&doc.json);
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        self.copied = text;
        self.note = self.text("mongo.docs.copiedJson");
        self.error.clear();
    }

    fn open_edit(&mut self, index: &str) {
        let Some(doc) = self.doc_at(index) else { return };
        let text = pretty_json(&doc.json);
        self.show_document(&doc, text.clone());
        self.open_editor(EditorMode::Replace, self.target_of(&doc), text);
    }

    /// 保存按钮只生成待确认写入，不直接落库。目标是打开面板时记下的那一个。
    fn ask_save(&mut self) {
        if let Some(message) = quick_validate(&self.editor_text, self.locale) {
            self.editor_error = message.clone();
            self.show_error_as("mongo.docs.saveFailed", message);
            return;
        }
        self.editor_error.clear();
        let Some(target) = self.panel.clone().filter(|target| !target.connection_id.is_empty() && !target.database.is_empty() && !target.collection.is_empty()) else {
            self.show_error(self.text("mongo.tab.needCollection"));
            return;
        };
        let json = self.editor_text.clone();
        self.confirm = Some(match self.editor_mode {
            EditorMode::Insert => PendingWrite::Insert { target, json },
            EditorMode::Replace if target.id_json.is_empty() => {
                self.show_error_as("mongo.docs.saveFailed", self.text("mongo.docs.notMatched"));
                return;
            }
            EditorMode::Replace => PendingWrite::Replace { target, json },
        });
        self.note.clear();
        self.error.clear();
    }

    fn run_confirm(&mut self, cx: &mut Context<Self>) {
        if self.confirm.is_none() {
            return;
        }
        // 上一次写入还没有回执，或者结果未知：待确认的内容留着，不发送。
        if let Some(key) = self.runs.block() {
            self.show_error_as("mongo.docs.saveFailed", self.text(key));
            return;
        }
        // 确认框随后收起：焦点还给文档表，不留在已经不在的按钮上。
        self.refocus_docs = !self.editor_open;
        if let Some(write) = self.confirm.take() {
            self.run_write(write, cx);
        }
    }

    fn run_write(&mut self, write: PendingWrite, cx: &mut Context<Self>) {
        let connections = Arc::clone(&self.services.connections);
        let target = write.target().clone();
        let DocTarget { connection_id, database, collection, id_json } = target.clone();
        match write {
            PendingWrite::Insert { json, .. } => self.spawn_write(
                target,
                format!("insertOne {json}"),
                cx,
                async move { crate::application::mongo::insert_document(connections.as_ref(), &connection_id, &database, &collection, &json).await },
                Self::finish_insert,
            ),
            PendingWrite::Replace { json, .. } => self.spawn_write(
                target,
                format!("replaceOne {{_id: {id_json}}} {json}"),
                cx,
                async move { crate::application::mongo::replace_document(connections.as_ref(), &connection_id, &database, &collection, &id_json, &json).await },
                Self::finish_replace,
            ),
            PendingWrite::Delete { .. } => self.spawn_write(
                target,
                format!("deleteOne {{_id: {id_json}}}"),
                cx,
                async move { crate::application::mongo::delete_document(connections.as_ref(), &connection_id, &database, &collection, &id_json, true).await },
                Self::finish_delete,
            ),
        }
    }

    /// 写入成功：收起面板，接着做离开前要做的事；没有的话回到文档表，停在那篇文档上。
    fn settle_saved(&mut self, id_json: String, cx: &mut Context<Self>) {
        self.close_panel();
        self.refocus_docs = true;
        match self.after_save.take().filter(|leaving| leaving.command != "mongo-editor-close") {
            Some(leaving) if self.navigates(&leaving.command) => self.run_command(&leaving.command, cx),
            Some(leaving) => {
                self.after_load = Some(leaving);
                self.load_page(AfterFind::Stay, cx);
            }
            None => self.locate_document(id_json, cx),
        }
    }

    /// 自己会重新读列表的命令。
    fn navigates(&self, id: &str) -> bool {
        matches!(id, "mongo-filter" | "mongo-clear-filter" | "mongo-prev" | "mongo-next" | "mongo-outcome-refresh") || id.starts_with("mongo-database:") || id.starts_with("mongo-collection:")
    }

    /// 列表已经重读：按 _id 找回那一行再执行。
    fn resume(&mut self, leaving: Leaving, cx: &mut Context<Self>) {
        let Some(id) = &leaving.row_id else {
            self.run_command(&leaving.command, cx);
            return;
        };
        let Some(row) = self.documents.iter().position(|doc| doc.id_json == *id) else {
            self.note = format!("{} {}", self.note, self.text("mongo.docs.notListed")).trim().to_owned();
            return;
        };
        let mut parts = leaving.command.splitn(3, ':');
        let (name, _, rest) = (parts.next().unwrap_or(""), parts.next(), parts.next());
        let command = match rest {
            Some(rest) => format!("{name}:{row}:{rest}"),
            None => format!("{name}:{row}"),
        };
        self.run_command(&command, cx);
    }

    /// 找到这篇文档在当前过滤条件下排第几，翻到那一页。
    fn locate_document(&mut self, id_json: String, cx: &mut Context<Self>) {
        // 写入时面板之外的位置可能已经不同：列表不跟着跳，说明写到了哪里。
        if let Some(written) = self.written.clone().filter(|written| !written.same_collection(&self.here())) {
            let place = i18n::fill(&self.text("mongo.docs.elsewhere"), &[("target", &written.label())]);
            self.note = format!("{} {place}", self.note);
            return;
        }
        let connections = Arc::clone(&self.services.connections);
        let DocTarget { connection_id, database, collection, .. } = self.here();
        let filter = Some(self.applied_filter.clone()).filter(|text| !text.trim().is_empty());
        self.locate = Some(id_json.clone());
        self.spawn(
            cx,
            false,
            async move { crate::application::mongo::document_rank(connections.as_ref(), &connection_id, &database, &collection, filter, &id_json).await },
            Self::finish_locate,
        );
    }

    fn finish_locate(&mut self, result: Result<Option<u64>, String>, cx: &mut Context<Self>) {
        // 算不出位置只是少翻一次页，写入已经成功；列表照常重读。
        if let Ok(Some(rank)) = result {
            self.skip = rank / PAGE_LIMIT * PAGE_LIMIT;
        }
        self.load_page(AfterFind::Stay, cx);
    }

    /// 光标停在这篇文档上；这一页没有时照实说明。
    fn stop_at(&mut self, id_json: &str) {
        match self.documents.iter().position(|doc| doc.id_json == id_json) {
            Some(row) => {
                self.focused_cell = Some((row, 0));
                self.select_doc_cell(row, 0, false);
                self.reveal = true;
            }
            None => {
                self.focused_cell = None;
                self.note = format!("{} {}", self.note, self.text("mongo.docs.notListed")).trim().to_owned();
            }
        }
    }

    fn finish_insert(&mut self, result: Result<InsertOutcome, String>, cx: &mut Context<Self>) {
        match result {
            Ok(outcome) => {
                self.note = i18n::fill(&self.text("mongo.docs.insertedNote"), &[("id", &outcome.inserted_id_json)]);
                self.error.clear();
                self.settle_saved(outcome.inserted_id_json, cx);
            }
            Err(message) => {
                self.editor_error = message.clone();
                self.show_error_as("mongo.docs.saveFailed", message);
            }
        }
    }

    fn finish_replace(&mut self, result: Result<ReplaceOutcome, String>, cx: &mut Context<Self>) {
        match result {
            Ok(outcome) if outcome.matched == 0 => {
                let message = self.text("mongo.docs.notMatched");
                self.editor_error = message.clone();
                self.show_error_as("mongo.docs.saveFailed", message);
            }
            Ok(_) => {
                self.note = self.text("mongo.docs.replacedNote");
                self.error.clear();
                let id = self.written.as_ref().map(|written| written.id_json.clone()).unwrap_or_default();
                self.settle_saved(id, cx);
            }
            Err(message) => {
                self.editor_error = message.clone();
                self.show_error_as("mongo.docs.saveFailed", message);
            }
        }
    }

    fn ask_delete(&mut self, index: &str) {
        let Some(doc) = self.doc_at(index) else { return };
        self.confirm = Some(PendingWrite::Delete { target: self.target_of(&doc) });
        self.note.clear();
        self.error.clear();
    }

    fn finish_delete(&mut self, result: Result<DeleteOutcome, String>, cx: &mut Context<Self>) {
        match result {
            Ok(outcome) => {
                self.note = i18n::fill(&self.text("mongo.docs.deletedNote"), &[("n", &outcome.deleted.to_string())]);
                self.error.clear();
                // 删掉的正是面板里那一篇：没有改动就收起，有草稿则留给用户处理。
                if self.viewed == self.written {
                    self.view_open = false;
                    self.viewed = None;
                }
                if self.panel == self.written && !self.unsaved() {
                    self.close_editor();
                }
                if self.skip > 0 && self.documents.len() <= 1 {
                    self.skip = next_skip(self.skip, PAGE_LIMIT, -1);
                }
                self.load_page(AfterFind::Stay, cx);
            }
            Err(message) => self.show_error_as("mongo.docs.deleteFailed", message),
        }
    }

    fn doc_at(&self, index: &str) -> Option<MongoDoc> {
        let index = index.parse::<usize>().ok()?;
        self.documents.get(index).cloned()
    }

    fn can_next(&self) -> bool {
        self.total > 0 && self.skip.saturating_add(self.documents.len() as u64) < self.total as u64
    }

    fn show_error(&mut self, message: String) {
        self.show_error_as("mongo.tab.loadFailed", message);
    }

    /// 错误同时进状态条和数据区错误态；标题按失败来源给，
    /// 否则一次写入或清单失败也会被标成"读取文档失败"。
    fn show_error_as(&mut self, title: &'static str, message: String) {
        self.error = message;
        self.error_title = title;
        // 只有"读文档失败"才把数据区整块换成错误态；写入、删除、清单失败不动已有行。
        self.read_failed = title == "mongo.tab.loadFailed";
        self.note.clear();
    }

    fn text(&self, key: &str) -> String {
        i18n::text(self.locale, key)
    }

    fn spawn<T: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        clear_note: bool,
        work: impl std::future::Future<Output = Result<T, String>> + Send + 'static,
        finish: fn(&mut Self, Result<T, String>, &mut Context<Self>),
    ) {
        let generation = self.begin(clear_note);
        let view = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let result = writes::deliver(None, work).await;
            cx.update(|cx| {
                let Some(view) = view.upgrade() else { return };
                view.update(cx, |pane, cx| {
                    if pane.generation != generation {
                        return;
                    }
                    pane.busy = false;
                    let result = result.unwrap_or_else(|| Err(pane.text("writes.readInterrupted")));
                    finish(pane, result, cx);
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// 已经确认的写入。回执按编号落到发起它的那一次；没有回执时结果未知，核对之前不能再确认。
    fn spawn_write<T: Send + 'static>(
        &mut self,
        written: DocTarget,
        statement: String,
        cx: &mut Context<Self>,
        work: impl std::future::Future<Output = Result<T, WriteError>> + Send + 'static,
        finish: fn(&mut Self, Result<T, String>, &mut Context<Self>),
    ) {
        let generation = self.begin(false);
        let name = if self.connection_name.trim().is_empty() { &self.connection_id } else { &self.connection_name };
        let target = format!("{name} / {}.{}", written.database, written.collection);
        self.written = Some(written);
        self.verifying = false;
        let (id, gate) = self.runs.begin(&self.item, target, vec![statement]);
        let view = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let result = writes::deliver(gate, work).await;
            cx.update(|cx| {
                let Some(view) = view.upgrade() else { return };
                view.update(cx, |pane, cx| {
                    let here = pane.generation == generation;
                    if here {
                        pane.busy = false;
                    }
                    let result = match result {
                        None | Some(Err(WriteError::Unknown(_))) => {
                            pane.runs.interrupt(id);
                            // 不知道写没写进去：留在原处，不接着离开。
                            pane.after_save = None;
                            cx.notify();
                            return;
                        }
                        Some(result) => result.map_err(String::from),
                    };
                    let Some(run) = pane.runs.settle(id) else { return };
                    if here {
                        finish(pane, result, cx);
                        // 没写成时留在原处；写成了的已经取走。
                        pane.after_save = None;
                        // `matched == 0` 之类由各自的收尾判定：没写成时错误留在页面上。
                        let end = if pane.error.is_empty() { End::Done } else { End::Failed(pane.error.clone()) };
                        pane.runs.conclude(run, end);
                    } else {
                        let end = match &result {
                            Ok(_) => End::Done,
                            Err(message) => End::Failed(message.clone()),
                        };
                        let outcome = match &end {
                            End::Failed(reason) => reason.clone(),
                            _ => pane.text("writes.result.done"),
                        };
                        pane.note = i18n::fill(&pane.text("writes.moved"), &[("target", &run.target), ("result", &outcome)]);
                        pane.runs.conclude(run, end);
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn begin(&mut self, clear_note: bool) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.busy = true;
        self.error.clear();
        self.read_failed = false;
        if clear_note {
            self.note.clear();
        }
        self.generation
    }

    pub fn status_line(&self) -> String {
        let columns = self.columns.join(",");
        let names = self.documents.iter().take(8).map(|doc| doc.json.replace('\n', " ")).collect::<Vec<_>>().join(" || ");
        format!(
            "{name} db={db} coll={coll} filter={filter} applied={applied} skip={skip} total={total} columns={columns} note={note} error={error} error_title={error_title} editor={editor} confirm={confirm} copied={copied} view={view} docs={names}",
            name = self.connection_name,
            db = self.database,
            coll = self.collection,
            filter = self.filter_input,
            applied = self.applied_filter,
            skip = self.skip,
            total = self.total,
            note = self.note,
            error = self.error,
            error_title = self.error_title,
            editor = self.editor_text.replace('\n', " "),
            confirm = self.confirm_prompt(),
            copied = self.copied.replace('\n', " "),
            view = self.view_json.replace('\n', " "),
        )
    }
}

pub fn columns_of(documents: &[MongoDoc]) -> Vec<String> {
    let mut columns = vec!["_id".to_owned()];
    for doc in documents {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&doc.json) else { continue };
        let Some(object) = value.as_object() else { continue };
        for key in object.keys() {
            if !columns.iter().any(|column| column == key) {
                columns.push(key.clone());
            }
        }
    }
    columns
}

/// 嵌套对象和数组用 `{N}` / `[N]` 徽标，标量没有徽标。
pub fn cell_badge(json: &str, column: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(json).ok()?;
    cell_badge_value(value.get(column))
}

fn cell_badge_value(value: Option<&serde_json::Value>) -> Option<String> {
    match value? {
        serde_json::Value::Object(map) => Some(format!("{{{}}}", map.len())),
        serde_json::Value::Array(items) => Some(format!("[{}]", items.len())),
        _ => None,
    }
}

pub fn cell_fragment(json: &str, column: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(json).ok()?;
    let value = value.get(column)?.clone();
    Some(pretty_json(&serde_json::to_string(&value).unwrap_or_default()))
}

pub fn cell_text(json: &str, column: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else { return String::new() };
    cell_text_value(value.get(column))
}

fn cell_text_value(value: Option<&serde_json::Value>) -> String {
    let Some(value) = value else { return String::new() };
    if value.is_null() {
        return "null".to_owned();
    }
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    serde_json::to_string(value).unwrap_or_default()
}

pub fn pretty_json(json: &str) -> String {
    serde_json::from_str::<serde_json::Value>(json).ok().and_then(|value| serde_json::to_string_pretty(&value).ok()).unwrap_or_else(|| json.to_owned())
}

pub fn quick_validate(text: &str, locale: Locale) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Some(i18n::text(locale, "mongo.docs.required"));
    }
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(value) if value.is_object() => None,
        Ok(_) => Some(i18n::text(locale, "mongo.docs.mustBeObject")),
        Err(err) => Some(i18n::fill(&i18n::text(locale, "mongo.docs.syntaxError"), &[("message", &err.to_string())])),
    }
}

fn page_range(skip: u64, rows: usize, total: i64) -> String {
    let range = if rows == 0 {
        "0".to_owned()
    } else {
        format!("{}–{}", skip.saturating_add(1), skip.saturating_add(rows as u64))
    };
    if total < 0 { range } else { format!("{range} / {total}") }
}

pub fn next_skip(current: u64, page: u64, direction: i32) -> u64 {
    if direction < 0 { current.saturating_sub(page) } else { current.saturating_add(page) }
}

fn parse_spec(spec: &str) -> Option<(String, String, String, String)> {
    let mut parts = spec.splitn(4, '|');
    let id = parts.next()?.trim().to_owned();
    if id.is_empty() {
        return None;
    }
    let name = parts.next().unwrap_or("").trim().to_owned();
    let database = parts.next().unwrap_or("").trim().to_owned();
    let collection = parts.next().unwrap_or("").trim().to_owned();
    Some((id, name, database, collection))
}

use crate::ui::kit::stack_frame;

impl Render for MongoPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.viewport_w = self.side_w.unwrap_or_else(|| f32::from(window.viewport_size().width));
        let collapsed = self.nav_collapsed(self.viewport_w);
        let p = Palette::of(cx);
        let m = kit::Metrics::of(cx);
        let entity = cx.entity();
        let mono = cx.theme().mono_font_family.clone();
        let filter = self.fields.bind_enter(
            Field::Filter,
            &self.filter_input.clone(),
            FieldSpec { placeholder: r#"{"status": "active"}"#, masked: false },
            window,
            cx,
            |this: &mut Self, _, value, _| {
                this.focused = Some(Field::Filter);
                this.filter_input = value;
            },
            Some(|this: &mut Self, _, cx| this.command("mongo-filter", cx)),
        );

        let nav_w = m.header_h() * 4. + m.pane_pad();
        // 窄窗口里左栏是覆盖内容区的抽屉：展开时不挤压文档表，页面本身也不会被撑出横向滚动。
        let overlay_nav = !collapsed && self.viewport_w < kit::NARROW_PAGE_WIDTH;
        let panel_w = if overlay_nav { nav_w.min((self.viewport_w - 32.).max(160.)) } else { nav_w };
        // ---- 左栏：库与集合
        let nav_column = stack_frame(|| {
        let muted = |text: String| kit::muted(SharedString::from(text), &p);
        // 清单的读取中、失败与空：各说各的，失败给原因和重试。
        let list_state = |read: &ListRead, empty_rows: bool, loading_id: &'static str, failed: &str, empty: &str| -> Option<AnyElement> {
            let row = || div().px(px(Space::MD)).py(px(Space::XS));
            match read {
                ListRead::Loading if empty_rows => Some(row().id(loading_id).test_support().child(kit::inline_loading(self.text("mongo.tab.loading"), &m, &p)).into_any_element()),
                ListRead::Failed(reason) => Some(
                    row()
                        .id("mongo-nav-failed")
                        .test_support()
                        .flex()
                        .flex_col()
                        .items_start()
                        .gap(px(Space::XS))
                        .child(div().text_size(px(TypeScale::SM)).text_color(p.danger).child(SharedString::from(self.text(failed))))
                        .child(div().text_size(px(TypeScale::XS)).text_color(p.text_muted).child(SharedString::from(reason.clone())))
                        .child(mongo_button_for("mongo-nav-retry", "mongo-refresh-db", Some(IconName::RefreshCw), &self.text("common.retry"), Kind::Secondary, &entity).small())
                        .into_any_element(),
                ),
                ListRead::Ready if empty_rows => Some(row().id("mongo-nav-empty").test_support().child(muted(self.text(empty))).into_any_element()),
                _ => None,
            }
        };
        let mut nav = div().id("mongo-nav-list").flex().flex_col().gap(px(1.)).flex_1().min_h_0().scroll_area_y().px(px(Space::SM)).pb(px(Space::MD));
        nav = nav.children(list_state(&self.databases_read, self.databases.is_empty(), "mongo-databases-loading", "mongo.tab.listDatabasesFailed", "mongo.nav.noDatabases"));
        for (index, database) in self.databases.iter().take(60).enumerate() {
            nav = nav.child(nav_row(
                format!("mongo-database:{index}"),
                format!("{} {}", self.text("mongo.tab.databases"), database.name),
                IconName::Database,
                database.name.clone(),
                database.collections.to_string(),
                database.name == self.database,
                &p,
                m,
                &entity,
            ));
        }
        if !self.database.is_empty() && self.collections_read != ListRead::Pending || !self.collections.is_empty() {
            nav = nav.child(div().px(px(Space::MD)).pt(px(Space::LG)).pb(px(Space::XS)).child(muted(self.text("mongo.tab.collections"))));
            nav = nav.children(list_state(&self.collections_read, self.collections.is_empty(), "mongo-collections-loading", "mongo.tab.listCollectionsFailed", "mongo.nav.noCollections"));
        }
        for (index, collection) in self.collections.iter().take(120).enumerate() {
            let count = collection.estimated_documents.map(|count| count.to_string()).unwrap_or_else(|| "—".into());
            nav = nav.child(nav_row(
                format!("mongo-collection:{index}"),
                format!("{} {} {count}", self.text("mongo.tab.collections"), collection.name),
                IconName::FolderOpen,
                collection.name.clone(),
                count,
                collection.name == self.collection,
                &p,
                m,
                &entity,
            ));
        }
        div()
            .id("mongo-nav")
            .test_support()
            .flex_none()
            .w(px(if collapsed { 0. } else { panel_w }))
            .overflow_hidden()
            .h_full()
            .flex()
            .flex_col()
            .bg(p.surface)
            .when(!collapsed, |this| this.border_r_1().border_color(p.line_soft))
            .when(overlay_nav, |this| this.absolute().top_0().left_0().bottom_0().shadow_lg())
            .child(
                // 连接名在上方的上下文栏；这里只写这一栏是什么。
                div()
                    .flex_none()
                    .h(px(m.header_h()))
                    .pl(px(Space::MD + Space::SM))
                    .pr(px(Space::SM))
                    .flex()
                    .items_center()
                    .gap(px(Space::SM))
                    .child(div().flex_1().min_w_0().truncate().child(muted(self.text("mongo.tab.databases"))))
                    .child(mongo_icon("mongo-refresh-db", IconName::RefreshCw, &self.text("mongo.tab.refreshDatabases"), &entity).small()),
            )
            .child(nav)
        });

        // ---- 工具条：主操作行（导航 / 视图切换 / 面包屑 / 分页 / 新增）+ 独立筛选行
        let page_text = page_range(self.skip, self.documents.len(), self.total);
        let nav_shown = if collapsed || overlay_nav { 0. } else { nav_w };
        let primary_toolbar = stack_frame(|| {
            let (table, tree) = (entity.clone(), entity.clone());
            let views = kit::segmented_sized(
                vec![
                    (
                        SharedString::from("mongo-view-table"),
                        SharedString::from(self.text("mongo.view.table")),
                        !self.doc_tree,
                        kit::click(move |_, _, cx| table.update(cx, |pane, cx| pane.command("mongo-view-table", cx))),
                    ),
                    (
                        SharedString::from("mongo-view-tree"),
                        SharedString::from(self.text("mongo.view.tree")),
                        self.doc_tree,
                        kit::click(move |_, _, cx| tree.update(cx, |pane, cx| pane.command("mongo-view-tree", cx))),
                    ),
                ],
                &p,
                m.control_h,
            );
            let pager = div()
                .flex()
                .items_center()
                .gap(px(Space::XS))
                .child(mongo_icon("mongo-refresh", IconName::RefreshCw, &self.text("mongo.tab.refresh"), &entity))
                .child(mongo_icon("mongo-prev", IconName::ChevronLeft, &self.text("mongo.tab.prevPage"), &entity).disabled(self.busy || self.skip == 0))
                .child(
                    div()
                        .id("mongo-page-range")
                        .test_support()
                        .text_size(px(TypeScale::SM))
                        .font_features(kit::tabular_figures())
                        .text_color(p.text_muted)
                        .child(SharedString::from(page_text)),
                )
                .child(mongo_icon("mongo-next", IconName::ChevronRight, &self.text("mongo.tab.nextPage"), &entity).disabled(self.busy || !self.can_next()));
            // 库与集合只在左栏里选；标题写当前集合，库名在上方的上下文栏。
            let title = if self.collection.is_empty() { self.text("mongo.nav.breadcrumb") } else { self.collection.clone() };
            let nav_label = self.text(if collapsed { "mongo.nav.expand" } else { "mongo.nav.collapse" });
            kit::PageHeader::new("mongo-toolbar-primary", title)
                .width(self.viewport_w)
                .leading(mongo_icon("mongo-nav-toggle", IconName::PanelLeft, &nav_label, &entity).selected(!collapsed))
                .action(views)
                .action(pager)
                .action(mongo_button("mongo-insert", Some(IconName::Plus), &self.text("mongo.tab.insert"), if self.editor_open { Kind::Secondary } else { Kind::Primary }, &entity))
        });
        let filter_toolbar = stack_frame(|| {
            div()
                .id("mongo-toolbar-filter")
                .test_support()
                .flex_none()
                .px(px(self.docs_pad(&m)))
                .py(px(Space::SM))
                .flex()
                .items_center()
                .gap(px(Space::SM))
                .child(
                    div().flex_1().min_w_0().child(
                        kit::text_input("mongo-filter-field", &filter, self.text("mongo.tab.filterLabel"))
                            .small()
                            .prefix(kit::input_prefix(IconName::Funnel, kit::IconSize::INLINE, if self.filter_input.trim().is_empty() { p.text_faint } else { p.accent_text })),
                    ),
                )
                .child(mongo_button("mongo-filter", None, &self.text("mongo.tab.apply"), Kind::Secondary, &entity).disabled(self.busy))
                .child(mongo_button("mongo-clear-filter", None, &self.text("mongo.tab.clearFilter"), Kind::Tool, &entity).disabled(self.busy || (self.filter_input.is_empty() && self.applied_filter.is_empty())))
        });

        // ---- 文档数据区：状态分派在这里，页面本身不参与横向滚动。
        let state = self.docs_state();
        let cell_focus = self.cell_focus.get_or_insert_with(|| cx.focus_handle().tab_stop(true)).clone();
        let dialog_focus = self.dialog.track(self.awaiting_choice(), Some(&cell_focus), window, cx);
        if std::mem::take(&mut self.refocus_docs) {
            window.focus(&cell_focus, cx);
        }
        if std::mem::take(&mut self.reveal) {
            self.reveal_cell(&m);
        }
        let docs_focused = cell_focus.is_focused(window);
        let documents = self.docs_body(state, docs_focused, &mono, &p, &m, &entity, cx);

        // ---- 详情 / 编辑：宽窗口是文档表右侧的一栏，放不下时盖住文档区，不把表格挤到只剩几行。
        let room = self.viewport_w - nav_shown;
        let panel = (self.view_open || self.editor_open).then(|| stack_frame(|| self.document_panel(room, &p, &m, &entity, window, cx)));
        let main = div().relative().flex_1().min_h_0().min_w_0().flex().child(documents).children(panel);
        let mut content = div().relative().flex_1().min_h_0().min_w_0().flex().flex_col().child(filter_toolbar).child(main);
        if let Some(run) = self.runs.unverified() {
            let (reload, checked) = (entity.clone(), entity.clone());
            content = content.child(div().flex_none().mx(px(Space::MD)).mb(px(Space::MD)).child(writes::unverified_banner(
                "mongo-write",
                run,
                Box::new(move |_, _, cx| reload.update(cx, |pane, cx| pane.command("mongo-outcome-refresh", cx))),
                Box::new(move |_, _, cx| checked.update(cx, |pane, cx| pane.command("mongo-outcome-verified", cx))),
                self.locale,
                &p,
            )));
        }
        // 状态条：错误优先，其次是操作回执，读取中显示进度文案；读取进度在数据区还有局部/骨架两档。
        content = stack_frame(|| {
        let mut content = content;
        let status = if !self.error.is_empty() {
            self.error.clone()
        } else if !self.note.is_empty() {
            self.note.clone()
        } else if self.busy {
            self.text("mongo.tab.loading")
        } else {
            String::new()
        };
        content = content.child(
            div()
                .id("mongo-status")
                .test_support()
                .role(gpui_kit::Role::Status)
                .aria_label(SharedString::from(self.status_line()))
                .flex_none()
                // 没有要说的就不占高度，表格一直铺到底。
                .h(px(if status.is_empty() { 0. } else { m.tree_row_h }))
                .overflow_hidden()
                .px(px(self.docs_pad(&m)))
                .flex()
                .items_center()
                .gap(px(Space::MD))
                .text_size(px(TypeScale::SM))
                .text_color(if self.error.is_empty() { p.text_muted } else { p.danger })
                .when(self.busy, |this| this.child(Spinner::new().xsmall().color(p.accent)))
                .child(SharedString::from(status)),
        );
        content
        });
        let right = div().flex_1().min_w_0().h_full().flex().flex_col().relative().bg(p.surface).child(primary_toolbar).child(content);

        // 页面根只负责分栏：不滚横向、不撑宽，滚动全部交给左栏或文档数据区自己。
        let mut root = div().id("mongo-pane").test_support().relative().size_full().flex().min_w_0().overflow_hidden();
        if overlay_nav {
            // 窄窗口的抽屉：先画内容，再压一层遮罩与左栏，点遮罩收回导航。
            let dismiss = entity.clone();
            root = root.child(right).child(
                div()
                    .id("mongo-nav-backdrop")
                    .test_support()
                    .absolute()
                    .inset_0()
                    .occlude()
                    .bg(p.scrim)
                    .on_click(move |_, _, cx| {
                        dismiss.update(cx, |pane, cx| {
                            pane.nav_choice = Some(true);
                            cx.notify();
                        });
                    }),
            ).child(nav_column);
        } else {
            root = root.child(nav_column).child(right);
        }
        root.children(stack_frame(|| self.choice_dialog(&dialog_focus, &p, &m, &entity, cx)))
    }
}

impl MongoPane {
    /// 等用户回答的弹窗：离开未保存的文档，或者确认一次写入。
    fn choice_dialog(&self, focus: &FocusHandle, p: &Palette, m: &kit::Metrics, entity: &Entity<Self>, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dismiss = |command: &'static str| {
            let entity = entity.clone();
            move |_: &mut Window, cx: &mut gpui_kit::App| entity.update(cx, |pane, cx| pane.command(command, cx))
        };
        if self.leaving.is_some() {
            let target = self.panel.as_ref().map(DocTarget::label).unwrap_or_default();
            let body = i18n::fill(&self.text("mongo.leave.detail"), &[("target", &target)]);
            let card = kit::modal_card("mongo-leave", IconName::TriangleAlert, p.warn, self.text("mongo.leave.title").into(), body.into(), p).child(
                kit::modal_actions()
                    .child(mongo_button("mongo-leave-stay", None, &self.text("mongo.leave.stay"), Kind::Secondary, entity))
                    .child(mongo_button("mongo-leave-discard", None, &self.text("mongo.leave.discard"), Kind::Secondary, entity))
                    .child(mongo_button("mongo-leave-save", Some(IconName::Check), &self.text("mongo.leave.save"), Kind::Primary, entity)),
            );
            return Some(kit::page_dialog("mongo-leave", card, focus, dismiss("mongo-leave-stay"), p));
        }
        let write = self.confirm.as_ref()?;
        let delete = matches!(write, PendingWrite::Delete { .. });
        let target = write.target().label();
        let body = match write {
            PendingWrite::Delete { .. } => i18n::fill(&self.text("mongo.docs.deletePrompt"), &[("target", &target)]),
            _ => i18n::fill(&self.text("mongo.confirm.target"), &[("target", &target)]),
        };
        // 上一次写入还没核对：说明原因，不给确认。
        let block = self.runs.block();
        let card = kit::modal_card("mongo-confirm-dialog", IconName::TriangleAlert, if delete { p.danger } else { p.warn }, self.confirm_action_text().into(), body.into(), p)
            .when_some(write.json(), |this, json| {
                this.child(
                    div()
                        .id("mongo-confirm-json")
                        .test_support()
                        .max_h(px(m.grid_row_h() * 8.))
                        .scroll_area_y()
                        .child(kit::code_block(p).font_family(cx.theme().mono_font_family.clone()).child(SharedString::from(json.to_owned()))),
                )
            })
            .when_some(block, |this, key| this.child(kit::banner(kit::BannerTone::Warn, IconName::TriangleAlert, self.text(key), None, p)))
            .child(
                kit::modal_actions().child(mongo_button("mongo-cancel", None, &self.text("mongo.action.cancelConfirm"), Kind::Secondary, entity)).child(
                    mongo_button(
                        "mongo-confirm",
                        Some(if delete { IconName::Trash } else { IconName::Check }),
                        &self.confirm_action_text(),
                        if delete { Kind::Danger } else { Kind::Primary },
                        entity,
                    )
                    .disabled(block.is_some()),
                ),
            );
        Some(kit::page_dialog("mongo-confirm-dialog", card, focus, dismiss("mongo-cancel"), p))
    }
}

impl MongoPane {
    /// 文档数据区：上面是错误/刷新提示条，下面按六态分派；滚动只发生在这一块内部
    /// （纵向常驻，横向只在"有行"且列宽不足时出现），页面本身不滚横向。
    #[allow(clippy::too_many_arguments)]
    fn docs_body(
        &mut self,
        state: DocsState,
        docs_focused: bool,
        mono: &SharedString,
        p: &Palette,
        m: &kit::Metrics,
        entity: &Entity<Self>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let cell_focus = self.cell_focus.clone();
        let mut area = div()
            .id("mongo-docs")
            .test_support()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .on_key_down(cx.listener(|this, event: &gpui_kit::KeyDownEvent, _, cx| {
                let mods = event.keystroke.modifiers;
                let key = match event.keystroke.key.as_str() {
                    "arrowup" => "up",
                    "arrowdown" => "down",
                    "arrowleft" => "left",
                    "arrowright" => "right",
                    other => other,
                };
                // ⌘C（Windows/Linux 为 Ctrl+C）：复制选区；没有选区时不吃掉按键。
                if key == "c" && mods.secondary(cx) && !mods.shift && !mods.alt {
                    if this.copy_docs(None, cx).is_some() {
                        cx.notify();
                        cx.stop_propagation();
                    }
                    return;
                }
                if this.cell_key(key, cx) {
                    // 光标移动同步选区：Shift 扩展，否则只选当前格。
                    if matches!(key, "up" | "down" | "left" | "right" | "home" | "end") {
                        this.reveal_cell(&kit::Metrics::of(cx));
                        if let Some((row, column)) = this.focused_cell {
                            this.select_doc_cell(row, column, mods.shift);
                        }
                    }
                    cx.notify();
                    cx.stop_propagation();
                }
            }));
        if let Some(handle) = cell_focus {
            area = area.track_focus(&handle);
        }
        // 滚动只在文档表自己里面：滚动条单独占一列（一行），不盖住最右一列和最后一行。
        area = area.overflow_hidden();
        // 读失败只由下面的错误态呈现：这里不再另画一条同样的红条和第二个重试按钮。
        // 已有内容时的局部刷新：一行局部加载，不把整块换成首屏骨架。
        if self.busy && matches!(state, DocsState::Rows) {
            area = area.child(
                div()
                    .id("mongo-docs-busy")
                    .test_support()
                    .flex_none()
                    .px(px(12.))
                    .py(px(6.))
                    .border_b_1()
                    .border_color(p.line)
                    .child(kit::inline_loading(self.text("mongo.tab.loading"), m, p)),
            );
        }
        if matches!(state, DocsState::Rows) {
            area = area.child(if self.doc_tree { self.document_tree(p, m, entity) } else { self.docs_table(docs_focused, mono, p, m, entity, cx) });
        } else {
            area = area.child(
                div()
                    .id("mongo-docs-state")
                    .test_support()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .items_start()
                    .justify_center()
                    .px(px(m.pane_pad()))
                    .py(px(m.pad))
                    .child(self.docs_state_block(state, p, m, entity)),
            );
        }
        let menu = self.copy_menu_element();
        let area = area.into_any_element();
        match menu {
            Some(menu) => div().flex().flex_col().flex_1().min_h_0().min_w_0().child(area).child(menu).into_any_element(),
            None => area,
        }
    }

    /// 六态里除"有行"之外的呈现：说明 + 下一步；主操作进状态块的动作位，不另起一行居中追加。
    fn docs_state_block(&self, state: DocsState, p: &Palette, m: &kit::Metrics, entity: &Entity<Self>) -> AnyElement {
        match state {
            DocsState::NeedTarget if self.connection_id.is_empty() => kit::empty_state_with_action(
                IconName::Database,
                self.text("mongo.tab.needConnection"),
                self.text("mongo.tab.needConnectionHint"),
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .children(crate::app::keymap::hint("sidebar").map(|chord| kit::kbd(chord, p)))
                    .child(div().text_size(px(TypeScale::SM)).text_color(p.text_muted).child(self.text("shell.command.toggleSidebar"))),
                p,
            )
            .into_any_element(),
            DocsState::NeedTarget => kit::empty_state_with_action(
                IconName::FolderOpen,
                self.text("mongo.tab.needCollection"),
                self.text("mongo.tab.needCollectionHint"),
                mongo_button_for("mongo-docs-reload", "mongo-refresh-db", Some(IconName::RefreshCw), &self.text("mongo.tab.refreshDatabases"), Kind::Secondary, entity),
                p,
            )
            .into_any_element(),
            DocsState::Loading => kit::skeleton_state(6, m, p).into_any_element(),
            DocsState::Error => kit::error_state_with_action(
                self.text(self.error_title),
                self.error.clone(),
                mongo_button_for("mongo-docs-retry", self.docs_retry_command(), Some(IconName::RefreshCw), &self.text("common.retry"), Kind::Secondary, entity),
                p,
            )
            .into_any_element(),
            DocsState::EmptyCollection => kit::empty_state_with_action(
                IconName::Braces,
                self.text("mongo.tab.emptyCollection"),
                self.text("mongo.tab.emptyCollectionHint"),
                mongo_button_for("mongo-empty-insert", "mongo-insert", Some(IconName::Plus), &self.text("mongo.tab.insert"), Kind::Primary, entity),
                p,
            )
            .into_any_element(),
            DocsState::NoMatch => {
                let detail = i18n::fill(&self.text("mongo.tab.emptyFilteredHint"), &[("filter", &self.applied_filter)]);
                kit::no_match_state_with_action(
                    IconName::Funnel,
                    self.text("mongo.tab.emptyFiltered"),
                    detail,
                    mongo_button_for("mongo-no-match-clear", "mongo-clear-filter", None, &self.text("mongo.tab.clearFilter"), Kind::Secondary, entity),
                    p,
                )
                .into_any_element()
            }
            DocsState::Rows => div().into_any_element(),
        }
    }

    /// 表格视图：与表数据同一套表头、行高和分隔线。表头固定在上面，横向跟着正文走；
    /// 行尾四个图标贴着可视范围的右缘，当前行一直显示，其余行悬停时出现。
    fn docs_table(&self, docs_focused: bool, mono: &SharedString, p: &Palette, m: &kit::Metrics, entity: &Entity<Self>, cx: &mut Context<Self>) -> AnyElement {
        use gpui_kit::component::scroll::Scrollbar;
        let shown = self.shown_columns();
        // 窄窗口下每列至少 120：不够宽就在数据区内部横向滚动，不把列压成全是省略号。
        let row_min_w = self.docs_row_min_w(m);
        let row_h = m.grid_row_h();
        let pad = self.docs_pad(m);
        let focus_handle = self.cell_focus.clone();
        let handle = self.docs_scroll.clone();
        // 上一帧量到的可视宽度与溢出情况；画完发现变了就再画一帧。
        let measure = |handle: &ScrollHandle| (f32::from(handle.bounds().size.width).round(), f32::from(handle.max_offset().x) > 1., f32::from(handle.max_offset().y) > 1.);
        let seen = measure(&handle);
        let (view_w, over_x, over_y) = seen;
        let offset_x = f32::from(handle.offset().x);
        let probe = {
            let handle = handle.clone();
            let owner = cx.entity().downgrade();
            gpui_kit::canvas(
                move |_, _, cx| {
                    if measure(&handle) != seen {
                        let owner = owner.clone();
                        cx.defer(move |cx| {
                            owner.update(cx, |_, cx| cx.notify()).ok();
                        });
                    }
                },
                |_, _, _, _| {},
            )
            .size_0()
        };
        let mut head = kit::table_head("mongo-doc-head", m, p).relative().left(px(offset_x)).w_full().min_w(px(row_min_w)).px(px(pad));
        for name in &shown {
            head = head.child(div().flex_1().flex_basis(px(0.)).min_w_0().truncate().pr(px(Space::MD)).child(SharedString::from(name.clone())));
        }
        head = head.child(div().flex_none().w(px(DOC_ACTIONS_W)));
        let mut rows = div().id("mongo-doc-table").test_support().flex().flex_col().flex_none().w_full().min_w(px(row_min_w));
        // 还没有选过行时第一行也显示操作，说明行尾有东西可点。
        let current = self.focused_cell.map_or(0, |(row, _)| row);
        for (index, doc) in self.documents.iter().take(PAGE_LIMIT as usize).enumerate() {
            let group = SharedString::from(format!("mongo-row-{index}"));
            let mut row = div()
                .id(group.clone())
                .test_support()
                .group(group.clone())
                .relative()
                .flex()
                .flex_none()
                .w_full()
                .min_w(px(row_min_w))
                .h(px(row_h))
                .px(px(pad))
                .items_center()
                .border_b_1()
                .border_color(p.line_soft)
                .hover(|style| style.bg(p.hover));
            let parsed = serde_json::from_str::<serde_json::Value>(&doc.json).ok();
            for (column_index, name) in shown.iter().enumerate() {
                let value = parsed.as_ref().and_then(|value| value.get(name));
                let focused = docs_focused && self.focused_cell == Some((index, column_index));
                row = row.child(doc_cell(
                    index,
                    column_index,
                    name,
                    cell_text_value(value),
                    cell_badge_value(value),
                    mono,
                    focus_handle.clone(),
                    (focused, self.doc_cell_selected(index, column_index)),
                    p,
                    entity,
                ));
            }
            row = row.child(div().flex_none().w(px(DOC_ACTIONS_W)));
            let actions = kit::row_actions(group, index == current)
                .absolute()
                .top_0()
                .bottom_0()
                .w(px(DOC_ACTIONS_W))
                .justify_center()
                // 图标盖在单元格上：按下不再传给下面的格子，否则点一次图标会连格子一起打开。
                .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                // 横向滚动时图标会盖在单元格上：垫一层页面底色，文字不透出来。
                .bg(p.surface)
                .map(|this| if view_w > 0. { this.left(px(view_w - DOC_ACTIONS_W - offset_x)) } else { this.right_0() })
                .child(doc_icon(format!("mongo-view:{index}"), IconName::Eye, format!("{} {index}", self.text("mongo.tab.view")), entity))
                .child(doc_icon(format!("mongo-copy:{index}"), IconName::Copy, format!("{} {index}", self.text("mongo.tab.copy")), entity))
                .child(doc_icon(format!("mongo-edit:{index}"), IconName::Pencil, format!("{} {index}", self.text("mongo.tab.edit")), entity))
                .child(doc_icon(format!("mongo-delete:{index}"), IconName::Trash, format!("{} {index}", self.text("mongo.tab.remove")), entity));
            rows = rows.child(row.child(actions));
        }
        let gutter = Scrollbar::width();
        let body = div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .child(
                div()
                    .id("mongo-docs-scroll")
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    // 滚动条例外：两条滚动条单独占位，画在表格右边与下边（mongo-docs-vbar / mongo-docs-hbar）。
                    .overflow_scroll()
                    .track_scroll(&handle)
                    .child(rows),
            )
            .when(over_y, |this| {
                this.child(
                    div().id("mongo-docs-vbar").test_support().relative().flex_none().w(gutter).h_full().child(Scrollbar::vertical(&handle).id("mongo-docs-vscroll").viewport_from_layout()),
                )
            });
        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .child(div().flex_none().w_full().overflow_hidden().child(head))
            .child(body)
            .when(over_x, |this| {
                this.child(
                    div().id("mongo-docs-hbar").test_support().relative().flex_none().h(gutter).w_full().child(Scrollbar::horizontal(&handle).id("mongo-docs-hscroll").viewport_from_layout()),
                )
            })
            .child(probe)
            .into_any_element()
    }

    /// 查看 / 编辑面板：与表数据的记录详情一样贴在右侧，标题一行、内容、底部一个主操作。
    /// `room` 是左栏以外的宽度；放不下两栏时盖住文档区。
    fn document_panel(&mut self, room: f32, p: &Palette, m: &kit::Metrics, entity: &Entity<Self>, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let editable = self.editor_open;
        let source = if editable { self.editor_text.clone() } else { self.view_json.clone() };
        let viewer = self.ensure_document_viewer(&source, editable, window, cx);
        // 新增时直接写 JSON，不先看树；改已有文档仍可在树与代码之间切换。
        let inserting = editable && self.editor_mode == EditorMode::Insert;
        if std::mem::take(&mut self.focus_editor) {
            viewer.update(cx, |viewer, cx| viewer.set_code_view(inserting, cx));
            if inserting {
                let editor = viewer.read(cx).editor().clone();
                editor.update(cx, |editor, cx| editor.focus(window, cx));
            }
        }
        let (title, caption) = match (editable, self.editor_mode) {
            (true, EditorMode::Insert) => ("mongo.tab.insert", "mongo.tab.saveInsert"),
            (true, EditorMode::Replace) => ("mongo.panel.edit", "mongo.tab.saveReplace"),
            (false, _) => ("mongo.tab.viewLabel", "mongo.tab.saveReplace"),
        };
        let overlay = room < PANEL_SPLIT_MIN_W;
        let width = (room * if self.panel_wide { 0.65 } else { 0.42 }).clamp(PANEL_MIN_W, (room - PANEL_MIN_W).max(PANEL_MIN_W));
        let target = if editable { &self.panel } else { &self.viewed }.as_ref().map(DocTarget::label).unwrap_or_default();
        let size_label = self.text(if self.panel_wide { "mongo.panel.narrower" } else { "mongo.panel.wider" });
        let escape = entity.clone();
        let mut panel = div()
            .id("mongo-document-panel")
            .test_support()
            .role(gpui_kit::Role::Group)
            .aria_label(SharedString::from(self.text(title)))
            .flex()
            .flex_col()
            .bg(p.surface)
            .map(|this| {
                if overlay {
                    this.absolute().inset_0().occlude()
                } else {
                    this.flex_none().h_full().w(px(width)).border_l_1().border_color(p.line_soft)
                }
            })
            .on_key_down(move |event: &gpui_kit::KeyDownEvent, _, cx| {
                // Esc 只收起只读查看；编辑中的草稿不因为一次按键丢掉。
                if event.keystroke.key == "escape" && !editable {
                    cx.stop_propagation();
                    escape.update(cx, |pane, cx| pane.command("mongo-view-close", cx));
                }
            })
            .child(
                div()
                    .flex_none()
                    .h(px(m.header_h()))
                    .pl(px(Space::LG))
                    .pr(px(Space::MD))
                    .flex()
                    .items_center()
                    .gap(px(Space::XS))
                    .child(div().flex_none().child(kit::title(SharedString::from(self.text(title)), TypeScale::MD, p)))
                    // 面板里的内容来自哪篇文档：左栏换到别处也看得出来。
                    .child(
                        div()
                            .id("mongo-panel-target")
                            .test_support()
                            .aria_label(SharedString::from(target.clone()))
                            .flex_1()
                            .min_w_0()
                            .pl(px(Space::SM))
                            .truncate()
                            .text_size(px(TypeScale::SM))
                            .text_color(p.text_muted)
                            .child(SharedString::from(target)),
                    )
                    .when(!overlay, |this| {
                        this.child(mongo_icon("mongo-panel-size", if self.panel_wide { IconName::Minimize2 } else { IconName::Maximize2 }, &size_label, entity).selected(self.panel_wide))
                    })
                    .child(mongo_icon(if editable { "mongo-editor-close" } else { "mongo-view-close" }, IconName::X, &self.text("mongo.tab.close"), entity)),
            )
            .child(div().id("mongo-view-json").flex_1().min_h_0().overflow_hidden().child(viewer));
        if editable {
            panel = panel
                .when(!self.editor_error.is_empty(), |this| {
                    this.child(div().px(px(Space::LG)).py(px(Space::SM)).text_size(px(TypeScale::SM)).text_color(p.danger).child(SharedString::from(self.editor_error.clone())))
                })
                .child(kit::change_bar("mongo-editor-bar", Space::LG, m, p).child(mongo_button("mongo-save", Some(IconName::Check), &self.text(caption), Kind::Primary, entity)));
        }
        panel.into_any_element()
    }
}

/// 单元格：hover / 按下 / 焦点环 / 光标统一走底座，点击与 Enter 都按字段名打开片段。
/// 单元格不逐个进 Tab 顺序（文档表整体是一个停靠点），键盘用方向键在格子间移动。
#[allow(clippy::too_many_arguments)]
fn doc_cell(
    row: usize,
    column_index: usize,
    column: &str,
    text: String,
    badge: Option<String>,
    mono: &SharedString,
    focus_handle: Option<FocusHandle>,
    (focused, selected): (bool, bool),
    p: &Palette,
    entity: &Entity<MongoPane>,
) -> AnyElement {
    let id = format!("mongo-cell:{row}:{column}");
    let faint = text == "null" || text.is_empty();
    let mut cell = div()
        .id(SharedString::from(id.clone()))
        .test_support()
        .role(gpui_kit::Role::Button)
        .aria_label(SharedString::from(format!("{column} {text}")))
        .flex_1()
        .flex_basis(px(0.))
        .min_w_0()
        .pr(px(Space::MD))
        .h_full()
        .flex()
        .items_center()
        .gap(px(Space::XS))
        .text_size(px(TypeScale::SM))
        .when(column == "_id", |this| this.font_family(mono.clone()).text_color(p.text_muted))
        .when(faint && badge.is_none(), |this| this.text_color(p.text_faint))
        .when(selected, |this| this.bg(p.selection));
    if let Some(badge) = badge {
        cell = cell.child(kit::pill(SharedString::from(badge), p.text_muted, p.badge));
    }
    cell = cell.child(div().flex_1().min_w_0().truncate().child(SharedString::from(text)));
    let mut cell = kit::interactive(cell, p, false).tab_stop(false);
    if focused {
        cell = cell.shadow(vec![cell_focus_ring(p)]);
    }
    let owner = entity.clone();
    let menu_owner = entity.clone();
    let command = id;
    // 右键：选中（点在选区外时）并打开复制菜单；不打开格子，也不触发任何写操作。
    cell.on_mouse_down(gpui_kit::MouseButton::Right, move |event, window, cx| {
        cx.stop_propagation();
        let at = event.position;
        menu_owner.update(cx, |pane, cx| pane.open_copy_menu(row, column_index, at, window, cx));
    })
    .on_click(move |event, window, cx| {
        if let Some(handle) = focus_handle.clone() {
            window.focus(&handle, cx);
        }
        let command = command.clone();
        let extend = event.modifiers().shift;
        owner.update(cx, |pane, cx| {
            pane.focused_cell = Some((row, column_index));
            pane.select_doc_cell(row, column_index, extend);
            // Shift+单击只扩展选区，不打开格子。
            if extend {
                cx.notify();
            } else {
                pane.command(&command, cx);
            }
        });
    })
    .into_any_element()
}

#[derive(Clone, Copy)]
enum Kind {
    Primary,
    Secondary,
    Tool,
    Danger,
}

impl MongoPane {
    /// 查看用只读 FormatViewer，新增和替换用可编辑的。应用只进入确认，不直接写库。
    fn ensure_document_viewer(&mut self, text: &str, editable: bool, window: &mut Window, cx: &mut Context<Self>) -> Entity<FormatViewer> {
        let mode = if editable { EditMode::Editable } else { EditMode::ReadOnly };
        if self.viewer.is_none() || self.viewer_editable != editable {
            let spec = ViewerSpec {
                text: text.to_owned(),
                column_hint: Some("document".into()),
                type_hint: Some("json".into()),
                bytes: None,
                truncation: TruncationState::Full,
                mode,
                locale: self.locale,
            };
            let viewer = cx.new(|cx| {
                let mut viewer = FormatViewer::new(spec, window, cx);
                // 保存按钮在面板底部，查看器里不再放一个“应用”。
                viewer.set_apply_hidden(true, cx);
                viewer
            });
            let sub = cx.subscribe(&viewer, |this, _, event, cx| {
                if let FormatViewerEvent::Commit(body) = event {
                    if !this.viewer_editable {
                        return;
                    }
                    this.editor_text = body.clone();
                    this.ask_save();
                    cx.notify();
                }
            });
            self.viewer_sub = Some(sub);
            self.viewer = Some(viewer);
            self.viewer_editable = editable;
        }
        let viewer = self.viewer.clone().expect("document viewer");
        // 编辑中以编辑器里的字为准，只有页面刚写过草稿时才放进去：反过来会把刚打的字退回上一帧。
        if editable && !std::mem::take(&mut self.push_draft) {
            self.editor_text = viewer.read(cx).draft().to_owned();
        } else if text != viewer.read(cx).draft() {
            viewer.update(cx, |viewer, cx| viewer.replace_full(text.to_owned(), None, window, cx));
        }
        viewer
    }

    fn document_tree(&self, p: &Palette, m: &kit::Metrics, entity: &Entity<Self>) -> AnyElement {
        // 空/加载/错误已在文档数据区的六态里处理，树视图只负责"有行"时的排版。
        let mut tree = div().id("mongo-doc-tree").test_support().flex().flex_col().flex_1().min_h_0().min_w_0().scroll_area_y();
        for (index, doc) in self.documents.iter().take(PAGE_LIMIT as usize).enumerate() {
            let parsed = serde_json::from_str::<serde_json::Value>(&doc.json).ok();
            let nodes = parsed.as_ref().map(|value| crate::ui::visible_json_nodes(value, &std::collections::BTreeSet::new(), "")).unwrap_or_default();
            let mut block = div()
                .id(SharedString::from(format!("mongo-row-{index}")))
                .test_support()
                .flex()
                .flex_col()
                .gap(px(2.))
                .px(px(m.pane_pad()))
                .py(px(m.pad))
                .border_b_1()
                .border_color(p.line_soft);
            block = block.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(div().flex_1().truncate().text_size(px(TypeScale::SM)).child(SharedString::from(cell_text(&doc.json, "_id"))))
                    .child(doc_icon(format!("mongo-view:{index}"), IconName::Eye, format!("{} {index}", self.text("mongo.tab.view")), entity))
                    .child(doc_icon(format!("mongo-copy:{index}"), IconName::Copy, format!("{} {index}", self.text("mongo.tab.copy")), entity))
                    .child(doc_icon(format!("mongo-edit:{index}"), IconName::Pencil, format!("{} {index}", self.text("mongo.tab.edit")), entity))
                    .child(doc_icon(format!("mongo-delete:{index}"), IconName::Trash, format!("{} {index}", self.text("mongo.tab.remove")), entity)),
            );
            for node in nodes.into_iter().take(40) {
                let badge = node.badge.clone().unwrap_or_default();
                let label = if node.scalar.as_ref().is_some() {
                    format!("{} {}", node.key, node.scalar.unwrap_or_default())
                } else {
                    format!("{} {badge}", node.key)
                };
                block = block.child(
                    div()
                        .pl(px(m.pane_pad() * node.depth as f32))
                        .text_size(px(TypeScale::SM))
                        .text_color(p.text_muted)
                        .child(SharedString::from(label)),
                );
            }
            tree = tree.child(block);
        }
        tree.into_any_element()
    }
}

#[allow(clippy::too_many_arguments)]
fn nav_row(id: String, label: String, icon: IconName, text: String, count: String, selected: bool, p: &Palette, m: kit::Metrics, entity: &Entity<MongoPane>) -> AnyElement {
    let entity = entity.clone();
    let command = id.clone();
    kit::interactive_states(div().id(SharedString::from(id)), p, false)
        .test_support()
        .role(gpui_kit::Role::Button)
        .aria_label(SharedString::from(label))
        .aria_selected(selected)
        .h(px(m.tree_row_h))
        .px(px(8.))
        .flex()
        .items_center()
        .gap(px(8.))
        .rounded(px(Radius::CONTROL))
        .when(selected, |this| this.bg(p.selection))
        .when(!selected, |this| this.hover(|style| style.bg(p.hover)))
        .child(kit::icon(icon, 13., if selected { p.accent_text } else { p.text_muted }))
        .child(div().flex_1().min_w_0().truncate().text_size(px(TypeScale::SM)).child(SharedString::from(text)))
        .child(div().text_size(px(TypeScale::XS)).text_color(p.text_faint).child(SharedString::from(count)))
        .on_click(move |_, _, cx| {
            let command = command.clone();
            entity.update(cx, |pane, cx| pane.command(&command, cx));
        })
        .into_any_element()
}

fn mongo_button(id: &'static str, icon: Option<IconName>, label: &str, kind: Kind, entity: &Entity<MongoPane>) -> kit::ActionButton {
    mongo_button_for(id, id, icon, label, kind, entity)
}

/// 元素 id 与命令分开：同一个命令在工具条和状态块里各有一个入口，元素 id 不能重复。
fn mongo_button_for(
    id: &'static str,
    command: &'static str,
    icon: Option<IconName>,
    label: &str,
    kind: Kind,
    entity: &Entity<MongoPane>,
) -> kit::ActionButton {
    let entity = entity.clone();
    let click = move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut gpui_kit::App| entity.update(cx, |pane, cx| pane.command(command, cx));
    let label = SharedString::from(label.to_owned());
    match kind {
        Kind::Primary => kit::primary_button(id, icon, label, click),
        Kind::Secondary => kit::secondary_button(id, icon, label, click),
        Kind::Tool => kit::tool_button(id, icon, label, click),
        Kind::Danger => kit::danger_button(id, icon, label, click),
    }
}

fn mongo_icon(id: &'static str, icon: IconName, label: &str, entity: &Entity<MongoPane>) -> kit::IconButton {
    let entity = entity.clone();
    kit::icon_button(id, icon, SharedString::from(label.to_owned()), move |_, _, cx| entity.update(cx, |pane, cx| pane.command(id, cx)))
}

fn doc_icon(id: String, icon: IconName, label: String, entity: &Entity<MongoPane>) -> kit::IconButton {
    let entity = entity.clone();
    let command = id.clone();
    kit::icon_button(SharedString::from(id), icon, SharedString::from(label), move |_, _, cx| {
        let command = command.clone();
        entity.update(cx, |pane, cx| pane.command(&command, cx));
    })
    .xsmall()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::test::TestWindowExt as _;

    #[test]
    fn ranges_never_show_a_backwards_page_when_empty() {
        assert_eq!(page_range(50, 0, -1), "0");
        assert_eq!(page_range(50, 0, 50), "0 / 50");
        assert_eq!(page_range(50, 3, 53), "51–53 / 53");
    }

    #[test]
    fn columns_follow_fields_and_invalid_json_stays_local() {
        let docs = vec![
            MongoDoc { id_json: "\"1\"".into(), json: r#"{"_id":"1","姓名":"林夏"}"#.into() },
            MongoDoc { id_json: "\"2\"".into(), json: r#"{"_id":"2","姓名":"周宁","t8flag":true}"#.into() },
        ];
        assert_eq!(columns_of(&docs), vec!["_id", "姓名", "t8flag"]);
        assert_eq!(cell_text(&docs[1].json, "姓名"), "周宁");
        assert_eq!(cell_text(&docs[0].json, "t8flag"), "");
        assert!(quick_validate("{", Locale::ZhCn).unwrap().contains("语法"));
        assert!(quick_validate("[]", Locale::En).unwrap().to_ascii_lowercase().contains("object"));
        assert!(quick_validate("", Locale::ZhCn).is_some());
        assert!(quick_validate(r#"{"status":"active"}"#, Locale::ZhCn).is_none());
        let nested = r#"{"_id":"1","地址":{"城市":"杭州","区":"西湖"},"标签":["加急"]}"#;
        assert_eq!(cell_badge(nested, "地址").as_deref(), Some("{2}"));
        assert_eq!(cell_badge(nested, "标签").as_deref(), Some("[1]"));
        assert!(cell_badge(nested, "_id").is_none());
        assert!(cell_fragment(nested, "地址").unwrap().contains("杭州"));
        assert_eq!(next_skip(20, 20, -1), 0);
        assert_eq!(next_skip(0, 20, 1), 20);
        assert!(pretty_json(r#"{"a":1}"#).contains('\n'));
        assert_ne!(i18n::text(Locale::En, "mongo.tab.insert"), "mongo.tab.insert");
    }

    /// 窄窗口下文档表不能把每列压成省略号：列宽有下限，超出部分横向滚动。
    #[gpui_kit::test]
    fn narrow_pane_keeps_document_columns_readable(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::test::TestWindowExt;
        use gpui_kit::AppContext as _;
        let dir = std::env::temp_dir().join(format!("rillsql-mongo-narrow-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = std::sync::Arc::new(crate::application::AppServices::new(std::sync::Arc::new(
            crate::connections::Service::new_for_test(dir.join("connections.sqlite")),
        )));
        cx.update(gpui_kit::init);
        let (window, pane) = cx.update(|cx| {
            let bounds = gpui_kit::Bounds {
                origin: gpui_kit::Point::default(),
                size: gpui_kit::size(gpui_kit::px(640.), gpui_kit::px(900.)),
            };
            let (window, pane) = gpui_kit::open_window(
                gpui_kit::WindowOptions {
                    window_bounds: Some(gpui_kit::WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                |_window, cx| cx.new(|_| MongoPane::new(services)),
            )
            .expect("mongo pane");
            pane.update(cx, |pane, cx| {
                pane.connection_id = "docs".into();
                pane.connection_name = "文档".into();
                pane.database = "app".into();
                pane.collection = "orders".into();
                pane.columns = vec!["_id".into(), "customer".into(), "status".into(), "total".into(), "memo".into(), "created".into(), "note".into()];
                pane.documents = vec![MongoDoc {
                    id_json: "\"1\"".into(),
                    json: r#"{"_id":"1","customer":"c1","status":"active","total":17.5,"memo":null,"created":"2026-11-11","note":null}"#.into(),
                }];
                cx.notify();
            });
            (window, pane)
        });
        let row_w = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                f32::from(window.find("mongo-row-0").bounds().size.width)
            })
            .unwrap();
        let wanted = 7. * DOC_COL_MIN + DOC_ACTIONS_W;
        assert!(row_w > 640., "窄窗口里一行要比窗口宽，交给横向滚动：{row_w}");
        assert!(row_w >= wanted, "每列至少 {DOC_COL_MIN}、动作列 {DOC_ACTIONS_W}：{row_w} < {wanted}");
        // 横向滚动只发生在文档数据区内部：页面根与数据区都不超过窗口宽。
        let (page, area, nav_hidden) = cx
            .update_window(window, |_, window, _| {
                (
                    f32::from(window.find("mongo-pane").bounds().size.width),
                    f32::from(window.find("mongo-docs").bounds().size.width),
                    f32::from(window.find("mongo-nav").bounds().size.width) <= 1.5,
                )
            })
            .unwrap();
        assert!(page <= 640.5, "页面本身不能出现横向滚动：{page}");
        assert!(area <= 640.5, "文档数据区按窗口宽裁切：{area}");
        assert!(nav_hidden, "窄窗口默认收起左栏");
        let _ = pane;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 连接改名只更新页头/状态行展示的连接名，不重开面板、不清已读文档与未保存编辑。
    #[gpui_kit::test]
    fn renaming_the_connection_updates_mongo_header_without_reopening(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;
        let dir = std::env::temp_dir().join(format!("rillsql-mongo-rename-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = std::sync::Arc::new(crate::application::AppServices::new(std::sync::Arc::new(
            crate::connections::Service::new_for_test(dir.join("connections.sqlite")),
        )));
        let pane = cx.update(|cx| cx.new(|_| MongoPane::new(services)));
        cx.update(|cx| {
            pane.update(cx, |pane, _| {
                pane.connection_id = "docs".into();
                pane.connection_name = "文档".into();
                pane.database = "app".into();
                pane.collection = "orders".into();
                pane.set_editor(r#"{"name":"草稿"}"#);
                assert!(pane.set_connection_display("Docs"), "改名返回有变化");
                assert!(!pane.set_connection_display("Docs"), "名字没变不重复刷新");
                assert_eq!(pane.connection_id(), "docs", "改名不改连接身份");
                assert!(pane.status_line().starts_with("Docs "), "{}", pane.status_line());
                assert!(pane.editor_open(), "未保存编辑的文档面板保持打开");
                assert_eq!(pane.editor_text(), r#"{"name":"草稿"}"#, "未保存编辑保留");
            });
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn mongo_write_is_previewed_and_target_switch_drops_it(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;
        let dir = std::env::temp_dir().join(format!("rillsql-mongo-reset-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = std::sync::Arc::new(crate::application::AppServices::new(std::sync::Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
        let pane = cx.update(|cx| cx.new(|_| MongoPane::new(services)));
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                pane.connection_id = "docs".into();
                pane.connection_name = "文档".into();
                pane.database = "app".into();
                pane.collection = "users".into();
                pane.command("mongo-insert", cx);
                pane.set_editor(r#"{"name":"临时"}"#);
                pane.command("mongo-save", cx);
                assert!(pane.confirm_open(), "新增文档必须先预览确认");
                assert!(pane.confirm_prompt().contains("app.users"), "{}", pane.confirm_prompt());
                assert!(pane.confirm_prompt().contains("临时"), "{}", pane.confirm_prompt());
                pane.reset_target_state();
                pane.database = "app".into();
                pane.collection = "orders".into();
                assert!(!pane.confirm_open(), "换集合不能保留旧写入预览");
                assert!(!pane.editor_open());
                assert!(pane.editor_text().is_empty());
                assert!(pane.documents().is_empty());
            });
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn pane_services(tag: &str) -> (std::path::PathBuf, std::sync::Arc<crate::application::AppServices>) {
        let dir = std::env::temp_dir().join(format!("rillsql-mongo-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = std::sync::Arc::new(crate::application::AppServices::new(std::sync::Arc::new(
            crate::connections::Service::new_for_test(dir.join("connections.sqlite")),
        )));
        (dir, services)
    }

    fn open_pane_at(
        cx: &mut gpui_kit::TestAppContext,
        services: std::sync::Arc<crate::application::AppServices>,
        width: f32,
    ) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<MongoPane>) {
        open_pane_sized(cx, services, width, 900.)
    }

    fn open_pane_sized(
        cx: &mut gpui_kit::TestAppContext,
        services: std::sync::Arc<crate::application::AppServices>,
        width: f32,
        height: f32,
    ) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<MongoPane>) {
        use gpui_kit::AppContext as _;
        cx.update(gpui_kit::init);
        cx.update(|cx| {
            let bounds = gpui_kit::Bounds {
                origin: gpui_kit::Point::default(),
                size: gpui_kit::size(gpui_kit::px(width), gpui_kit::px(height)),
            };
            gpui_kit::open_window(
                gpui_kit::WindowOptions { window_bounds: Some(gpui_kit::WindowBounds::Windowed(bounds)), ..Default::default() },
                cx,
                |_window, cx| cx.new(|_| MongoPane::new(services)),
            )
            .expect("mongo pane")
        })
    }

    fn doc(id: &str, customer: &str, status: &str) -> MongoDoc {
        MongoDoc {
            id_json: format!("\"{id}\""),
            json: format!(r#"{{"_id":"{id}","customer":"{customer}","status":"{status}"}}"#),
        }
    }

    fn render(window: gpui_kit::AnyWindowHandle, cx: &mut gpui_kit::TestAppContext) {
        cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
    }

    /// 单元格的 hover / 按下 / 焦点环 / 禁用取值来自底座，不是页面自造；
    /// 单元格不进 Tab 顺序，整张文档表是一个停靠点（见 docs_body）。
    #[test]
    fn document_cells_take_their_states_from_the_kit() {
        for preset in kit::ThemePreset::ALL {
            for dark in [false, true] {
                let p = Palette::for_preset(preset, dark);
                let style = kit::interaction_style(&p, false);
                assert_eq!(style.hover_bg, Some(p.hover));
                assert_eq!(style.active_bg, Some(p.active));
                assert_eq!(style.ring, Some(p.accent_text), "焦点环用高对比度强调色");
                assert_eq!(style.ring_width, kit::FOCUS_RING_W, "焦点环 2px");
                let ring = cell_focus_ring(&p);
                assert_eq!(Some(ring.color), style.ring);
                assert_eq!(ring.spread_radius, px(style.ring_width));
                assert!(ring.inset);
                assert!(style.focusable);
                let disabled = kit::interaction_style(&p, true);
                assert!(disabled.hover_bg.is_none() && disabled.active_bg.is_none() && disabled.ring.is_none() && !disabled.focusable);
            }
        }
        assert_eq!(DOC_COL_MAX, 7, "表格最多七列，其余字段在整篇文档里看");
    }

    #[gpui_kit::test]
    fn docs_states_separate_empty_no_match_and_error(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;
        let (dir, services) = pane_services("states");
        let pane = cx.update(|cx| cx.new(|_| MongoPane::new(services)));
        cx.update(|cx| {
            pane.update(cx, |pane, _| {
                assert_eq!(pane.docs_state_name(), "need-target", "没连接时先给出下一步");
                pane.connection_id = "docs".into();
                pane.database = "app".into();
                pane.collection = "users".into();
                assert_eq!(pane.docs_state_name(), "empty");
                pane.applied_filter = r#"{"status":"active"}"#.into();
                assert_eq!(pane.docs_state_name(), "no-match", "筛选无命中与空集合必须分开");
                pane.busy = true;
                assert_eq!(pane.docs_state_name(), "loading", "读取中优先于空态");
                pane.busy = false;
                pane.show_error("连接已断开".into());
                assert_eq!(pane.docs_state_name(), "error", "读取失败不能退化成空集合");
                pane.error.clear();
                pane.plant_documents("app", "users", vec![doc("1", "c1", "active")]);
                assert_eq!(pane.docs_state_name(), "rows");
                assert_eq!(pane.focused_cell(), None, "换目标后键盘光标回到未定位");
            });
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn error_state_replaces_the_body_and_offers_retry(cx: &mut gpui_kit::TestAppContext) {
        let (dir, services) = pane_services("error-state");
        let (window, pane) = open_pane_at(cx, services, 900.);
        cx.update(|cx| {
            pane.update(cx, |pane, _| {
                pane.connection_id = "docs".into();
                pane.connection_name = "文档".into();
                pane.database = "app".into();
                pane.collection = "users".into();
                pane.show_error("连接已断开".into());
            });
        });
        render(window, cx);
        let (error, empty, retry) = cx
            .update_window(window, |_, window, _| {
                (
                    window.try_find("error-state").is_some(),
                    window.try_find("empty-state").is_some(),
                    window.try_find("mongo-docs-retry").is_some(),
                )
            })
            .unwrap();
        assert!(error, "读取失败要画错误态");
        assert!(!empty, "错误态不能同时画成空集合");
        assert!(retry, "错误态的动作位是重试");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 一次读失败只出现一次：数据区错误态的那个重试是唯一入口，筛选条旁不再另画一条同样的红条。
    /// 标题跟着失败来源走，写入/删除失败不会被标成"读取文档失败"。
    #[gpui_kit::test]
    fn a_find_failure_is_reported_once_with_a_source_title(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::test::TestQueryExt as _;
        let (dir, services) = pane_services("find-failed");
        let (window, pane) = open_pane_at(cx, services, 900.);
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                pane.plant_documents("app", "orders", vec![doc("1", "c1", "active")]);
                // 真实的读文档失败路径：读取回调带 Err 回来，而不是直接往面板里塞一句错误。
                pane.finish_find(Err("过滤条件语法有误".into()), cx);
            });
        });
        render(window, cx);
        let (error, retry, retries, bars, detail) = cx
            .update_window(window, |_, window, _| {
                (
                    window.try_find("error-state").is_some(),
                    window.try_find("mongo-docs-retry").is_some(),
                    window.find_all_by_label("重试").len(),
                    window.try_find("mongo-filter-error").is_some(),
                    window.try_find("error-state-detail").is_some(),
                )
            })
            .unwrap();
        assert!(error && retry, "读失败要画错误态并给出重试");
        assert_eq!(retries, 1, "一次失败只能有一个重试入口");
        assert!(!bars, "读失败不再另写一条筛选条红条");
        // 错误原文只有错误态一处：面板里没有第二个字段再存它一遍。
        assert!(detail, "错误原文放在错误态的说明位里");
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert!(pane.read_failed(), "读失败要记在读取来源上");
            assert_eq!(pane.error_title(), "mongo.tab.loadFailed", "读失败标题仍是读文档");
            assert_eq!(pane.status_line().matches("过滤条件语法有误").count(), 1, "{}", pane.status_line());
        });
        // 同一条错误通道，失败来源不是读取时标题跟着换：删除失败不能叫"读取文档失败"。
        cx.update(|cx| {
            pane.update(cx, |pane, cx| pane.finish_delete(Err("连接已断开".into()), cx));
        });
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert_eq!(pane.error_title(), "mongo.docs.deleteFailed", "{}", pane.status_line());
            assert!(!pane.read_failed(), "删除失败不是读文档失败");
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn filtered_collection_without_match_offers_clearing_the_filter(cx: &mut gpui_kit::TestAppContext) {
        let (dir, services) = pane_services("no-match");
        let (window, pane) = open_pane_at(cx, services, 900.);
        cx.update(|cx| {
            pane.update(cx, |pane, _| {
                pane.connection_id = "docs".into();
                pane.connection_name = "文档".into();
                pane.database = "app".into();
                pane.collection = "users".into();
                pane.applied_filter = r#"{"status":"blocked"}"#.into();
            });
        });
        render(window, cx);
        let (no_match, clear, empty) = cx
            .update_window(window, |_, window, _| {
                (
                    window.try_find("no-match-state").is_some(),
                    window.try_find("mongo-no-match-clear").is_some(),
                    window.try_find("empty-state").is_some(),
                )
            })
            .unwrap();
        assert!(no_match, "筛选无命中用无命中空态");
        assert!(clear, "无命中的下一步是清除过滤");
        assert!(!empty, "无命中不是无数据空态");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn clicking_a_cell_opens_that_column_value(cx: &mut gpui_kit::TestAppContext) {
        let (dir, services) = pane_services("cell-click");
        let (window, pane) = open_pane_at(cx, services, 900.);
        cx.update(|cx| {
            pane.update(cx, |pane, _| {
                pane.plant_documents("app", "orders", vec![doc("1", "c1", "active")]);
            });
        });
        render(window, cx);
        cx.update_window(window, |_, window, cx| window.click("mongo-cell:0:customer", cx)).unwrap();
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert!(pane.view_json().contains("c1"), "点单元格要看到这条字段的值：{}", pane.view_json());
            assert!(pane.view_open(), "点单元格直接打开值，不是点了没反应");
            assert_eq!(pane.focused_cell(), Some((0, 1)), "鼠标点格子同步键盘光标");
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R13：文档表可以选中：Shift+方向键扩展选区，⌘C 复制含表头的 TSV；右键打开复制菜单；换页清掉选区。
    #[gpui_kit::test]
    fn document_cells_are_selectable_and_copyable(cx: &mut gpui_kit::TestAppContext) {
        let (dir, services) = pane_services("cell-copy");
        let (window, pane) = open_pane_at(cx, services, 900.);
        cx.update(|cx| {
            pane.update(cx, |pane, _| {
                pane.plant_documents("app", "orders", vec![doc("1", "c1", "active"), doc("2", "c2", "idle")]);
            });
        });
        render(window, cx);
        let empty = cx.update(|cx| pane.update(cx, |pane, cx| pane.copy_docs(None, cx)));
        assert_eq!(empty, None, "没有选区时不动剪贴板");
        assert!(cx.update(|cx| pane.read(cx).doc_menu_entries().iter().all(|(_, disabled)| *disabled)), "没有选区时复制项禁用");
        let handle = cx.update(|cx| pane.read(cx).cell_focus.clone()).expect("文档区焦点句柄");
        cx.update_window(window, |_, window, cx| window.focus(&handle, cx)).unwrap();
        cx.update_window(window, |_, window, cx| window.press("right", cx)).unwrap();
        cx.update_window(window, |_, window, cx| window.press("shift-down", cx)).unwrap();
        cx.update_window(window, |_, window, cx| window.press("shift-right", cx)).unwrap();
        let copied = cx.update(|cx| pane.update(cx, |pane, cx| pane.copy_docs(None, cx)));
        assert_eq!(copied.as_deref(), Some("customer\tstatus\nc1\tactive\nc2\tidle"));
        assert_eq!(cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text())).as_deref(), copied.as_deref());
        let row = cx.update(|cx| pane.update(cx, |pane, cx| pane.copy_docs(Some(crate::ui::read_table::CopyKind::Row), cx)));
        assert_eq!(row.as_deref(), Some("1\tc1\tactive\n2\tc2\tidle"));
        render(window, cx);
        cx.update_window(window, |_, window, cx| window.right_click("mongo-cell:0:_id", cx)).unwrap();
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert!(pane.copy_menu_open(), "右键打开复制菜单");
            assert_eq!(pane.doc_selection().map(|selection| selection.focus), Some((0, 0)), "右键点在选区外先选中这一格");
            assert!(!pane.confirm_open(), "右键不触发写操作");
        });
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                pane.finish_find(Ok(DocumentsPage { documents: vec![doc("3", "c3", "new")], total: 1 }), cx);
                assert_eq!(pane.doc_selection(), None, "换页清掉选区");
            })
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn keyboard_moves_between_cells_and_enter_opens_the_focused_one(cx: &mut gpui_kit::TestAppContext) {
        let (dir, services) = pane_services("cell-keys");
        let (window, pane) = open_pane_at(cx, services, 900.);
        cx.update(|cx| {
            pane.update(cx, |pane, _| {
                pane.plant_documents("app", "orders", vec![doc("1", "c1", "active"), doc("2", "c2", "idle")]);
            });
        });
        render(window, cx);
        let handle = cx.update(|cx| pane.read(cx).cell_focus.clone()).expect("文档区焦点句柄");
        cx.update_window(window, |_, window, cx| window.focus(&handle, cx)).unwrap();
        cx.update_window(window, |_, window, cx| window.press("down", cx)).unwrap();
        cx.update(|cx| assert_eq!(pane.read(cx).focused_cell(), Some((1, 0))));
        cx.update_window(window, |_, window, cx| window.press("right", cx)).unwrap();
        cx.update(|cx| assert_eq!(pane.read(cx).focused_cell(), Some((1, 1))));
        cx.update_window(window, |_, window, cx| window.press("end", cx)).unwrap();
        cx.update(|cx| assert_eq!(pane.read(cx).focused_cell(), Some((1, 2)), "End 到最后一列"));
        cx.update_window(window, |_, window, cx| window.press("left", cx)).unwrap();
        cx.update_window(window, |_, window, cx| window.press("enter", cx)).unwrap();
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert!(pane.view_json().contains("c2"), "Enter 打开当前格：{}", pane.view_json());
            assert!(pane.view_open());
        });
        cx.update_window(window, |_, window, cx| window.press("escape", cx)).unwrap();
        cx.update(|cx| assert!(!pane.read(cx).view_open(), "Esc 先收起只读查看"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 窄窗口展开左栏不能挤压文档表：左栏覆盖内容区，页面本身仍然没有横向滚动。
    #[gpui_kit::test]
    fn narrow_navigation_overlays_instead_of_squeezing_the_table(cx: &mut gpui_kit::TestAppContext) {
        let (dir, services) = pane_services("nav-overlay");
        let (window, pane) = open_pane_at(cx, services, 640.);
        cx.update(|cx| {
            pane.update(cx, |pane, _| {
                pane.plant_documents("app", "orders", vec![doc("1", "c1", "active")]);
            });
        });
        render(window, cx);
        let (page, before) = cx
            .update_window(window, |_, window, _| {
                (
                    f32::from(window.find("mongo-pane").bounds().size.width),
                    f32::from(window.find("mongo-docs").bounds().size.width),
                )
            })
            .unwrap();
        assert!((page - 640.).abs() < 1., "页面根不随内容撑宽：{page}");
        cx.update_window(window, |_, window, cx| window.click("mongo-nav-toggle", cx)).unwrap();
        render(window, cx);
        let (overlay, backdrop, after) = cx
            .update_window(window, |_, window, _| {
                (
                    window.try_find("mongo-nav").is_some(),
                    window.try_find("mongo-nav-backdrop").is_some(),
                    f32::from(window.find("mongo-docs").bounds().size.width),
                )
            })
            .unwrap();
        assert!(overlay && backdrop, "窄窗口展开左栏是带遮罩的抽屉");
        let label = cx.update_window(window, |_, window, _| window.find("mongo-nav-toggle").label().map(|text| text.to_owned())).unwrap();
        assert_eq!(label.as_deref(), Some("折叠导航"), "左栏展开后按钮说明下一步是折叠");
        assert!((after - before).abs() < 2., "抽屉覆盖内容区，文档区宽度不变：{before} → {after}");
        cx.update_window(window, |_, window, cx| window.click("mongo-nav-backdrop", cx)).unwrap();
        render(window, cx);
        cx.update_window(window, |_, window, _| assert!(window.try_find("mongo-nav-backdrop").is_none(), "点遮罩收回导航")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 一个宽度 × 浅/深色 × 紧凑/标准：六态各自的下一步、单元格四态与键盘等价、页面不横向滚动。
    fn fill_docs(pane: &gpui_kit::Entity<MongoPane>, state: &str, cx: &mut gpui_kit::App) {
        pane.update(cx, |pane, _| {
            pane.documents.clear();
            pane.columns.clear();
            pane.total = 0;
            pane.busy = false;
            pane.error.clear();
            pane.error_title = "mongo.tab.loadFailed";
            pane.read_failed = false;
            pane.applied_filter.clear();
            pane.filter_input.clear();
            pane.view_open = false;
            pane.editor_open = false;
            pane.clear_confirm();
            pane.focused_cell = None;
            pane.connection_id = "docs".into();
            pane.connection_name = "文档".into();
            pane.database = "app".into();
            pane.collection = "orders".into();
            match state {
                "rows" => {
                    pane.documents = vec![doc("1", "c1", "active"), doc("2", "c2", "idle")];
                    pane.columns = vec![
                        "_id".into(),
                        "customer".into(),
                        "status".into(),
                        "total".into(),
                        "memo".into(),
                        "created".into(),
                        "note".into(),
                    ];
                    pane.total = 2;
                }
                "no-match" => pane.applied_filter = r#"{"status":"blocked"}"#.into(),
                "error" => pane.show_error("连接已断开".into()),
                "loading" => pane.busy = true,
                _ => {}
            }
        });
    }

    fn docs_hold_at(cx: &mut gpui_kit::TestAppContext, width: f32) {
        let (dir, services) = pane_services("matrix");
        let (window, pane) = open_pane_at(cx, services, width);
        let narrow = width < kit::NARROW_PAGE_WIDTH;
        for (dark, density) in [(false, "compact"), (false, "standard"), (true, "compact"), (true, "standard")] {
            cx.update(|cx| {
                kit::apply_theme(dark, cx);
                let metrics = if density == "compact" { kit::Metrics::compact() } else { kit::Metrics::standard() };
                metrics.publish(cx);
            });
            let tag = format!("{width}/{}/{density}", if dark { "dark" } else { "light" });

            // 有行：表格在数据区里，页面根与数据区都不超过窗口宽。
            cx.update(|cx| fill_docs(&pane, "rows", cx));
            render(window, cx);
            let (page, area, nav, table, cell) = cx
                .update_window(window, |_, window, _| {
                    (
                        f32::from(window.find("mongo-pane").bounds().size.width),
                        f32::from(window.find("mongo-docs").bounds().size.width),
                        f32::from(window.find("mongo-nav").bounds().size.width),
                        window.try_find("mongo-row-0").map(|found| f32::from(found.bounds().size.width)).unwrap_or(0.),
                        window.try_find("mongo-cell:0:customer").is_some(),
                    )
                })
                .unwrap();
            assert!((page - width).abs() < 2., "{tag}：页面本身不能被内容撑出横向滚动：{page}");
            assert!(area <= width + 0.5, "{tag}：数据区按窗口宽裁切：{area}");
            assert!(cell, "{tag}：有行时文档单元格要在");
            assert_eq!(nav > 8., !narrow, "{tag}：窄窗口默认收起左栏，宽窗口保持展开");
            // 列宽下限放不进数据区时，多出来的部分必须是数据区内部的横向滚动，页面本身不超宽。
            let wanted = 7. * DOC_COL_MIN + DOC_ACTIONS_W;
            if wanted > area {
                assert!(table >= wanted, "{tag}：数据区放不下时一行仍保持列宽下限：{table} < {wanted}");
            } else {
                assert!(table <= area + 0.5, "{tag}：放得下时一行不超出数据区：{table} > {area}");
            }

            // 单元格点击 = 打开这一列的值；键盘光标同步。
            cx.update_window(window, |_, window, cx| window.click("mongo-cell:0:customer", cx)).unwrap();
            cx.update(|cx| {
                let pane = pane.read(cx);
                assert!(pane.view_open() && pane.view_json().contains("c1"), "{tag}：点单元格要看到这一列的值");
                assert_eq!(pane.focused_cell(), Some((0, 1)), "{tag}：鼠标点格子同步键盘光标");
            });

            // 键盘等价：Tab 进数据区，方向键移格，Enter 打开当前格，Esc 收起只读查看。
            let handle = cx.update(|cx| pane.read(cx).cell_focus.clone()).expect("文档区焦点句柄");
            cx.update_window(window, |_, window, cx| window.focus(&handle, cx)).unwrap();
            cx.update_window(window, |_, window, cx| window.press("down", cx)).unwrap();
            cx.update(|cx| assert_eq!(pane.read(cx).focused_cell(), Some((1, 1)), "{tag}：方向键在格子间移动"));
            cx.update_window(window, |_, window, cx| window.press("enter", cx)).unwrap();
            cx.update(|cx| assert!(pane.read(cx).view_json().contains("c2"), "{tag}：Enter 打开当前格"));
            cx.update_window(window, |_, window, cx| window.press("escape", cx)).unwrap();
            cx.update(|cx| assert!(!pane.read(cx).view_open(), "{tag}：Esc 收起只读查看"));

            // 空集合：无数据空态 + 新增入口，不是错误态。
            cx.update(|cx| fill_docs(&pane, "empty", cx));
            render(window, cx);
            let (empty, insert, error, no_match) = cx
                .update_window(window, |_, window, _| {
                    (
                        window.try_find("empty-state").is_some(),
                        window.try_find("mongo-empty-insert").is_some(),
                        window.try_find("error-state").is_some(),
                        window.try_find("no-match-state").is_some(),
                    )
                })
                .unwrap();
            assert!(empty && insert, "{tag}：空集合用无数据空态并给出新增入口");
            assert!(!error && !no_match, "{tag}：空集合不能画成错误或无命中");

            // 筛选无命中：无命中空态 + 清除条件。
            cx.update(|cx| fill_docs(&pane, "no-match", cx));
            render(window, cx);
            let (no_match, clear, empty) = cx
                .update_window(window, |_, window, _| {
                    (
                        window.try_find("no-match-state").is_some(),
                        window.try_find("mongo-no-match-clear").is_some(),
                        window.try_find("empty-state").is_some(),
                    )
                })
                .unwrap();
            assert!(no_match && clear, "{tag}：无命中给清除条件");
            assert!(!empty, "{tag}：无命中不能和无数据共用一块");

            // 读取失败：错误态 + 重试。
            cx.update(|cx| fill_docs(&pane, "error", cx));
            render(window, cx);
            let (error, retry, empty) = cx
                .update_window(window, |_, window, _| {
                    (
                        window.try_find("error-state").is_some(),
                        window.try_find("mongo-docs-retry").is_some(),
                        window.try_find("empty-state").is_some(),
                    )
                })
                .unwrap();
            assert!(error && retry, "{tag}：读取失败给错误态和重试");
            assert!(!empty, "{tag}：读取失败不能退化成空集合");

            // 读取中：首屏骨架优先于空态。
            cx.update(|cx| fill_docs(&pane, "loading", cx));
            render(window, cx);
            let (skeleton, empty) = cx
                .update_window(window, |_, window, _| (window.try_find("skeleton-state").is_some(), window.try_find("empty-state").is_some()))
                .unwrap();
            assert!(skeleton, "{tag}：读取中用骨架");
            assert!(!empty, "{tag}：读取中不能同时画空态");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 滚动条单独占位，不盖住最右一列和最后一行；行尾操作始终在可视范围内；键盘移到的格子会滚出来。
    #[gpui_kit::test]
    fn scrollbars_never_cover_the_last_column_or_row(cx: &mut gpui_kit::TestAppContext) {
        let (dir, services) = pane_services("gutter");
        let (window, pane) = open_pane_sized(cx, services, 1100., 420.);
        cx.update(|cx| {
            fill_docs(&pane, "rows", cx);
            pane.update(cx, |pane, cx| {
                pane.documents = (0..20).map(|index| doc(&index.to_string(), "c", "active")).collect();
                pane.total = 20;
                // 展开面板后表格两个方向都放不下。
                pane.command("mongo-view:0", cx);
            });
        });
        for _ in 0..3 {
            render(window, cx);
        }
        let right = |rect: gpui_kit::Bounds<gpui_kit::Pixels>| f32::from(rect.right());
        cx.update_window(window, |_, window, _| {
            let view = window.find("mongo-docs-scroll").bounds();
            let (vbar, hbar) = (window.find("mongo-docs-vbar").bounds(), window.find("mongo-docs-hbar").bounds());
            assert!(f32::from(vbar.left()) >= right(view) - 0.5, "纵向条在表格右边：{view:?} {vbar:?}");
            assert!(f32::from(hbar.top()) >= f32::from(view.bottom()) - 0.5, "横向条在表格下边：{view:?} {hbar:?}");
            let action = window.find("mongo-delete:0").bounds();
            assert!(right(action) <= right(view) + 0.5, "行尾操作在可视范围内：{action:?} {view:?}");
            let panel = window.find("mongo-document-panel").bounds();
            assert!(f32::from(panel.left()) >= right(vbar) - 0.5, "详情在表格右侧，不压在下面：{panel:?}");
        })
        .unwrap();
        let handle = cx.update(|cx| pane.read(cx).cell_focus.clone()).expect("文档区焦点句柄");
        cx.update_window(window, |_, window, cx| {
            window.focus(&handle, cx);
            window.press("end", cx);
            for _ in 0..19 {
                window.press("down", cx);
            }
        })
        .unwrap();
        render(window, cx);
        cx.update_window(window, |_, window, _| {
            let view = window.find("mongo-docs-scroll").bounds();
            let cell = window.find("mongo-cell:19:note").bounds();
            assert!(right(cell) <= right(view) + 1. && f32::from(cell.bottom()) <= f32::from(view.bottom()) + 1., "光标格滚进视野：{cell:?} {view:?}");
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 左栏的库与集合清单：读取中、失败（原因 + 重试）、空各有说明。
    #[gpui_kit::test]
    fn target_lists_explain_loading_failure_and_empty(cx: &mut gpui_kit::TestAppContext) {
        let (dir, services) = pane_services("nav-states");
        let (window, pane) = open_pane_at(cx, services, 1360.);
        let seen = |cx: &mut gpui_kit::TestAppContext, id: &'static str| {
            render(window, cx);
            cx.update_window(window, |_, window, _| window.try_find(id).is_some_and(|found| found.visible())).unwrap()
        };
        cx.update(|cx| {
            pane.update(cx, |pane, _| {
                pane.connection_id = "docs".into();
                pane.databases_read = ListRead::Loading;
            })
        });
        assert!(seen(cx, "mongo-databases-loading"));
        cx.update(|cx| pane.update(cx, |pane, cx| pane.finish_databases(Err("连接已断开".into()), cx)));
        assert!(seen(cx, "mongo-nav-failed") && seen(cx, "mongo-nav-retry"));
        cx.update(|cx| pane.update(cx, |pane, cx| pane.finish_databases(Ok(Vec::new()), cx)));
        assert!(seen(cx, "mongo-nav-empty") && !seen(cx, "mongo-nav-failed"));
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                pane.databases = vec![DatabaseSummary { name: "app".into(), collections: 0 }];
                pane.database = "app".into();
                pane.finish_collections(Err("没有权限".into()), cx);
            })
        });
        assert!(seen(cx, "mongo-nav-failed"));
        cx.update(|cx| pane.update(cx, |pane, cx| pane.finish_collections(Ok(Vec::new()), cx)));
        assert!(seen(cx, "mongo-nav-empty"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 新增与查看都在右侧面板；关掉后焦点回到文档表。
    #[gpui_kit::test]
    fn closing_the_document_panel_returns_focus_to_the_table(cx: &mut gpui_kit::TestAppContext) {
        let (dir, services) = pane_services("panel-focus");
        let (window, pane) = open_pane_at(cx, services, 1360.);
        cx.update(|cx| fill_docs(&pane, "rows", cx));
        render(window, cx);
        for (open, close) in [("mongo-insert", "mongo-editor-close"), ("mongo-view:0", "mongo-view-close")] {
            cx.update_window(window, |_, window, cx| window.click(open, cx)).unwrap();
            render(window, cx);
            cx.update_window(window, |_, window, cx| {
                assert!(window.try_find("format-apply").is_none(), "{open}：面板里只有底部一个提交入口");
                if open == "mongo-view:0" {
                    assert!(pane.read(cx).view_json().contains("_id"), "点行尾“查看”打开整篇文档，不会连下面的格子一起点到");
                }
                window.click(close, cx);
            })
            .unwrap();
            render(window, cx);
            let handle = cx.update(|cx| pane.read(cx).cell_focus.clone()).expect("文档区焦点句柄");
            assert!(cx.update_window(window, |_, window, _| handle.is_focused(window)).unwrap(), "{close} 后焦点回到文档表");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn docs_states_and_cells_hold_at_1360(cx: &mut gpui_kit::TestAppContext) {
        docs_hold_at(cx, 1360.);
    }

    #[gpui_kit::test]
    fn docs_states_and_cells_hold_at_900(cx: &mut gpui_kit::TestAppContext) {
        docs_hold_at(cx, 900.);
    }

    #[gpui_kit::test]
    fn docs_states_and_cells_hold_at_640(cx: &mut gpui_kit::TestAppContext) {
        docs_hold_at(cx, 640.);
    }

    /// 工具栏拆为主操作行 + 筛选行；库与集合只在左栏选；写入确认双语文案走 i18n。
    #[gpui_kit::test]
    fn toolbar_splits_into_two_rows_and_targets_are_picked_in_one_place(cx: &mut gpui_kit::TestAppContext) {
        let (dir, services) = pane_services("crumb-float");
        let (window, pane) = open_pane_at(cx, services, 960.);
        cx.update(|cx| {
            pane.update(cx, |pane, _| {
                pane.plant_documents("app", "orders", vec![doc("1", "c1", "active")]);
                pane.databases = vec![
                    DatabaseSummary { name: "app".into(), collections: 2 },
                    DatabaseSummary { name: "analytics".into(), collections: 5 },
                ];
            });
        });
        render(window, cx);
        let (primary_b, filter_b) = cx
            .update_window(window, |_, window, _| {
                (
                    window.find("mongo-toolbar-primary").bounds(),
                    window.find("mongo-toolbar-filter").bounds(),
                )
            })
            .unwrap();
        assert!(f32::from(filter_b.origin.y) >= f32::from(primary_b.bottom()) - 0.5, "主工具行在筛选行上方：{primary_b:?} vs {filter_b:?}");

        // 库与集合只有左栏一处可选；工具行只写当前集合名。
        cx.update_window(window, |_, window, _| {
            assert!(window.try_find("mongo-database:1").is_some_and(|row| row.visible()), "库在左栏里选");
            assert!(window.try_find("mongo-crumb-db").is_none() && window.try_find("mongo-crumb-coll").is_none(), "工具行不再重复一套库与集合选择");
            assert_eq!(window.find("mongo-toolbar-primary-title").label(), Some("orders"));
        })
        .unwrap();

        // 双语写入确认文案全部来自 i18n，不硬编码语言分支。
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                pane.set_locale(Locale::ZhCn);
                pane.command("mongo-insert", cx);
                pane.set_editor(r#"{"status":"ok"}"#);
                pane.command("mongo-save", cx);
                let zh_action = pane.confirm_action_text();
                let zh_prompt = pane.confirm_prompt().to_owned();
                pane.set_locale(Locale::En);
                pane.command("mongo-save", cx);
                let en_action = pane.confirm_action_text();
                let en_prompt = pane.confirm_prompt().to_owned();
                assert_eq!(zh_action, i18n::text(Locale::ZhCn, "mongo.tab.saveInsert"));
                assert_eq!(en_action, i18n::text(Locale::En, "mongo.tab.saveInsert"));
                assert!(zh_prompt.contains(&zh_action) && en_prompt.contains(&en_action));
            });
        });
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod target_tests;
