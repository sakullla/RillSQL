//! 外壳状态。命令、菜单、快捷键和页面动作都从 `dispatch` 进入。

use std::collections::{BTreeSet, VecDeque};
use std::path::Path;

use crate::app::views::connections::{blank_draft, draft_fingerprint, draft_is_untouched, ConnectionPage, Secrets};
use crate::app::views::history::{HistoryPage, HistorySection, LoadPlan};
use crate::app::views::settings::{KeybindingPanel, SaveState, SettingsForm, SettingsSection, SnippetField, SnippetPanel};
use crate::app::views::welcome::{WelcomePage, WelcomeWorkTab};
use crate::app::model::ObjectTarget;
use crate::app::{AppPage, CommandSpec, Density, Effect, FocusTarget, Locale, Shell, ThemePreference, COMMANDS};
use crate::application::tasks::TaskToken;
use crate::application::{AppServices, TaskBoard};
use crate::connections::groups::{layout_groups, validate_group_name, ConnectionGroup, GroupLayout};
use crate::connections::model::{CaMode, Engine, EnvTag, SavedConnection, SshAuthKind};
use crate::app::views::connections::LinkStatus;
use crate::app::views::query::object_spec;
use crate::catalog::hierarchy::{NavKind, NavNode, NavRow, NavTree, ObjectKey};
use crate::catalog::{NavAction, NavConnection};
use crate::adapters::Workbench;
use crate::i18n;

use super::danger::{DangerKind, DangerPrompt, DangerStep};
use super::nav::{self, NavRequest, TemplateKind};
use crate::query::assist::TreeObject;
use crate::state::{AppState, Platform, SessionState, SessionTab, ShellSettings, StateError};
use crate::transaction::{TransactionEffect, TransactionState};

use super::close::{draft_pending_with_saved, evaluate, message_key, update_block_key, CloseFacts, CloseKind, CloseScope};
use super::conn_modal::{ConnectAction, ConnectIntent, ConnectionModal, IntentOrigin, ModalControl};
use super::explorer::{focus_rows, ExplorerItem, ExplorerRow};
use super::layout::{
    clamp_history_preview, clamp_sidebar, layout_with_sidebar_metrics, painted_frame_with_sidebar, unbreakable_px, ChromeLayout, PaintedFrame,
    HISTORY_PREVIEW_DEFAULT,
    SIDEBAR_DEFAULT,
};
use super::shortcuts::SidebarShortcuts;
use super::menus::{flatten_items, tree_menu_items_with_selection, MenuPlace, MenuTarget, NavKey, ObjectFacts, OpenMenu};
use super::transaction::{
    self, GuardCause, GuardDecision, GuardFact, GuardFollowup, GuardOutcome, GuardStep, RedisHold, TransactionBarState, TransactionCommand, TransactionGuard, TransactionMenu,
    TransactionRequest, TransactionTarget,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkTool {
    Query,
    Table,
    Structure,
    Admin,
    Redis,
    Mongo,
    /// 连接/库对象概览（R3）。
    Overview,
}

/// 一个可切换、可关闭、可恢复的工作项类型。持久化字符串沿用旧标签 kind，
/// 保证已有 app-state.json 仍可读取。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WorkItemKind {
    Query,
    Table,
    Structure,
    Admin,
    Redis,
    Mongo,
    /// 连接/库对象概览：单击对象树里的连接、库或模式打开（R3）。
    Overview,
}

impl WorkItemKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Query => "query",
            Self::Table => "table",
            Self::Structure => "structure",
            Self::Admin => "database",
            Self::Redis => "keys",
            Self::Mongo => "docs",
            Self::Overview => "overview",
        }
    }

    pub fn stored(text: &str) -> Option<Self> {
        match text {
            "query" => Some(Self::Query),
            "table" => Some(Self::Table),
            "structure" | "definition" => Some(Self::Structure),
            "database" => Some(Self::Admin),
            "keys" => Some(Self::Redis),
            "docs" => Some(Self::Mongo),
            "overview" => Some(Self::Overview),
            // 旧版本按引擎名保存专项工作台标签。
            other => match crate::adapters::workbench_loose(other)? {
                crate::adapters::Workbench::Redis => Some(Self::Redis),
                crate::adapters::Workbench::Mongo => Some(Self::Mongo),
                crate::adapters::Workbench::Relational => None,
            },
        }
    }

    pub fn tool(self) -> WorkTool {
        match self {
            Self::Query => WorkTool::Query,
            Self::Table => WorkTool::Table,
            Self::Structure => WorkTool::Structure,
            Self::Admin => WorkTool::Admin,
            Self::Redis => WorkTool::Redis,
            Self::Mongo => WorkTool::Mongo,
            Self::Overview => WorkTool::Overview,
        }
    }

    pub fn page(self) -> AppPage {
        match self {
            Self::Structure | Self::Admin => AppPage::Structure,
            Self::Query | Self::Table | Self::Redis | Self::Mongo | Self::Overview => AppPage::Workspace,
        }
    }

    pub fn is_query(self) -> bool {
        matches!(self, Self::Query)
    }

    /// 每个工作项恢复自身时的焦点位置；返回工作项和关闭浮层都用这一份，
    /// 不再按页面猜焦点。
    pub fn focus(self) -> FocusTarget {
        match self {
            Self::Query => FocusTarget::Editor,
            Self::Table => FocusTarget::Grid,
            Self::Structure | Self::Admin => FocusTarget::Editor,
            Self::Redis | Self::Mongo | Self::Overview => FocusTarget::Sidebar,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkItem {
    pub id: String,
    /// 单调递增的工作项实例编号；标签 id 可回收，但它不会。
    pub epoch: u64,
    pub title: String,
    pub kind: WorkItemKind,
    /// 表 / 结构 / Redis / MongoDB 的目标规格；查询项为空。
    pub spec: Option<String>,
    /// 从外部 `.sql` 文件打开时记住路径，标签标题保持为文件名。
    pub path: Option<String>,
    pub draft: String,
    pub last_executed_sql: Option<String>,
    /// 通过 Mod+S 或另存为已落盘的 SQL 基线，用于清掉未保存脏点并避免关闭误报；不覆盖 last_executed_sql 语义。
    pub saved_sql: Option<String>,
    pub uncommitted_cells: bool,
    /// 表/查询结果网格正在提交写入：关闭/更新守卫必须等写入结果，不能静默丢失。
    pub submitting_cells: bool,
    /// 表结构工作项是否有尚未应用的 DDL 变更。
    pub structure_dirty: bool,
    pub cell_note: String,
    pub running: bool,
    pub connection_id: Option<String>,
    pub connection_name: Option<String>,
    pub database: Option<String>,
    pub engine: Option<String>,
    /// 固定标签：排在最左侧，批量关闭时跳过；随会话保存。
    pub pinned: bool,
    /// 分屏时画在哪一侧；没有分屏时都在左侧。
    pub side: super::split::PaneSide,
}

impl WorkItem {
    fn query(id: String, title: String, draft: String) -> Self {
        Self {
            id,
            epoch: next_epoch(),
            title,
            kind: WorkItemKind::Query,
            spec: None,
            path: None,
            draft,
            last_executed_sql: None,
            saved_sql: None,
            uncommitted_cells: false,
            submitting_cells: false,
            structure_dirty: false,
            cell_note: String::new(),
            running: false,
            connection_id: None,
            connection_name: None,
            database: None,
            engine: None,
            pinned: false,
            side: Default::default(),
        }
    }

    pub fn is_draft_dirty(&self) -> bool {
        draft_pending_with_saved(
            self.kind.as_str(),
            &self.draft,
            self.last_executed_sql.as_deref(),
            self.saved_sql.as_deref(),
        )
    }
}

/// 当前工作项的单一目标/安全上下文：上下文栏、状态栏安全标记与页签共享这一份事实源。
/// 没有活动工作项时可由对象树焦点回退出一个只读展示上下文（`item_id == None`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceContext {
    pub item_id: Option<String>,
    pub kind: WorkItemKind,
    pub title: String,
    pub connection_id: String,
    pub connection_name: String,
    pub database: String,
    pub schema: String,
    pub object: String,
    pub engine: String,
    pub env: String,
    pub read_only: bool,
    pub prod: bool,
    pub missing: bool,
    /// 与资源管理器共用的连接状态派生（缺密码/认证失败/网络失败/只读等由独立字段叠加）。
    pub connected: Option<crate::app::views::connections::ConnectionHealth>,
    /// 正在等待连接的连接名；非空时目标行显示“正在连接”而不是把旧目标当作已完成。
    pub pending_connect: Option<String>,
    pub running: bool,
    pub uncommitted: bool,
    pub submitting: bool,
}

impl WorkspaceContext {
    pub fn has_item(&self) -> bool {
        self.item_id.is_some()
    }

    /// 上下文栏展示的目标路径：查询保持“连接 / 库”语义，不注入模式；
    /// 对象页签显示连接 / 库 / 模式 / 对象，Redis/Mongo 显示连接 / 库。
    pub fn target_path(&self) -> String {
        self.target_parts().join(" / ")
    }

    /// 保留原始分段，长路径缩略时不必拆分可能包含斜线的对象名。
    pub(super) fn target_parts(&self) -> Vec<&str> {
        let mut parts = Vec::with_capacity(4);
        let connection = if self.connection_name.trim().is_empty() {
            self.connection_id.trim()
        } else {
            self.connection_name.trim()
        };
        parts.extend([connection, self.database.trim()]);
        if !matches!(self.kind, WorkItemKind::Query | WorkItemKind::Redis | WorkItemKind::Mongo) {
            parts.push(self.schema.trim());
            if self.kind != WorkItemKind::Overview {
                parts.push(self.object.trim());
            }
        }
        parts.retain(|part| !part.is_empty());
        parts
    }
}

/// 定位命中行的高亮时长。
pub const REVEAL_FLASH: std::time::Duration = std::time::Duration::from_millis(1200);

/// 侧栏“定位”要找的树位置：由活动标签或对象编辑器推出。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RevealTarget {
    Connection { connection_id: String },
    Database { connection_id: String, database: String },
    Schema { connection_id: String, database: String, schema: String },
    Keyspace { connection_id: String, keyspace: String },
    Object { connection_id: String, database: String, schema: String, name: String, kinds: Vec<crate::catalog::model::ObjectKind> },
}

impl RevealTarget {
    pub fn connection_id(&self) -> &str {
        match self {
            RevealTarget::Connection { connection_id }
            | RevealTarget::Database { connection_id, .. }
            | RevealTarget::Schema { connection_id, .. }
            | RevealTarget::Keyspace { connection_id, .. }
            | RevealTarget::Object { connection_id, .. } => connection_id,
        }
    }

    /// 定位不到时提示里用的名字。
    pub fn name(&self) -> &str {
        match self {
            RevealTarget::Connection { connection_id } => connection_id,
            RevealTarget::Database { database, .. } => database,
            RevealTarget::Schema { schema, .. } => schema,
            RevealTarget::Keyspace { keyspace, .. } => keyspace,
            RevealTarget::Object { name, .. } => name,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DraftField {
    Name,
    Host,
    Port,
    Database,
    Username,
    File,
    Url,
    CaFile,
    ClientCert,
    ClientKey,
    SshHost,
    SshPort,
    SshUser,
    SshKey,
    Password,
    SshPassword,
    Passphrase,
    Replica,
    Filter,
    /// 资源管理器里的本地树过滤（只收窄已加载节点）；与连接列表的 `Filter` 分开。
    ObjectFilter,
    /// 侧栏统一对象与列搜索框（与服务端搜索服务/覆盖报告共用模型）。
    ObjectSearch,
    SavedQuickFilter,
    RunQuickFilter,
    HistorySearch,
    SaveName,
    RenameName,
    /// 查询标签的标题（双击标签就地重命名）。
    TabTitle,
    PaletteQuery,
    /// 快捷键面板的搜索框。
    HelpQuery,
    /// 对象概览的关键字过滤（名称或注释）。
    OverviewFilter,
    BundlePassphrase,
    ImportProfile(usize, super::conn_import::ImportField),
    /// 危险操作确认层：生产环境要求输入的对象名。
    DangerConfirm,
    /// 危险操作确认层：重命名的新名字。
    DangerNewName,
    /// 分组名输入面板：新建分组与重命名共用。
    GroupName,
    /// 标签管理：新建或编辑中的标签名。
    TagLabel,
    /// 连接缺密码或密码被拒时的密码输入框。
    PromptPassword,
    /// 设置页“数据”分区：普通索引的命名模板。
    IndexNamingNormal,
    /// 设置页“数据”分区：唯一索引的命名模板。
    IndexNamingUnique,
    /// 设置页“数据”分区：索引名里列名之间的连接符。
    IndexNamingJoiner,
    /// 设置页“编辑器”分区：片段名称。
    SnippetName,
    /// 设置页“编辑器”分区：片段触发前缀。
    SnippetPrefix,
    /// 设置页“编辑器”分区：片段正文。
    SnippetBody,
    /// 设置页“编辑器”分区：正在录入的快捷键组合键。
    KeybindingChord,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PaletteScope {
    #[default]
    All,
    Objects,
    Commands,
    Connections,
    Saved,
}

impl PaletteScope {
    pub const ALL: [Self; 5] = [Self::All, Self::Objects, Self::Commands, Self::Connections, Self::Saved];

    pub fn label_key(self) -> &'static str {
        match self {
            Self::All => "ui.palette.scopeAll",
            Self::Objects => "shell.palette.scopeObjects",
            Self::Commands => "shell.paletteGroup.command",
            Self::Connections => "shell.paletteGroup.connection",
            Self::Saved => "shell.paletteGroup.savedQueries",
        }
    }

    pub fn command(self) -> &'static str {
        match self {
            Self::All => "palette-scope:all",
            Self::Objects => "palette-scope:objects",
            Self::Commands => "palette-scope:commands",
            Self::Connections => "palette-scope:connections",
            Self::Saved => "palette-scope:saved",
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        match id {
            "palette-scope:all" => Some(Self::All),
            "palette-scope:objects" => Some(Self::Objects),
            "palette-scope:commands" => Some(Self::Commands),
            "palette-scope:connections" => Some(Self::Connections),
            "palette-scope:saved" => Some(Self::Saved),
            _ => None,
        }
    }

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&s| s == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|&s| s == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// 标签管理对话框：列出全部标签；editing 是正在新建（id 为空）或编辑的那一个。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TagManager {
    pub editing: Option<TagDraft>,
    /// 等第二次确认的删除。
    pub confirm_delete: Option<String>,
    /// 展开查看关联连接的标签：可在这里把连接逐条移出该标签。
    pub expanded: Option<String>,
    pub error: Option<String>,
    pub busy: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TagDraft {
    pub id: Option<String>,
    pub label: String,
    pub tone: String,
}

/// 视图要做的标签读写（后台执行，完成后重读标签）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TagJob {
    Save { id: Option<String>, label: String, tone: String },
    Delete(String),
    /// 把一条连接移出它当前的标签（连接变为无标签）。
    Untag { connection: String },
}

/// 对象树“查看 / 复制 DDL”的读取状态。`copy_only` 时不显示查看器，读到就写剪贴板。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DdlView {
    pub epoch: u64,
    pub node_id: String,
    pub object: ObjectKey,
    pub signature: String,
    pub relation: String,
    pub copy_only: bool,
    pub loading: bool,
    pub text: Option<String>,
    pub rebuilt: bool,
    pub missing: Vec<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingJob {
    RefreshConnections,
    SaveConnection,
    DeleteConnection,
    TestConnection,
    /// 打开这条连接。
    OpenConnection(String),
    Disconnect,
    ExportConnections,
    ImportConnections,
    ReadProfiles(super::conn_import::ProfileFormat, std::path::PathBuf),
    SaveProfiles(Box<super::conn_import::ImportPreview>),
    RefreshHistory,
    SaveNamed,
    ClearHistory,
    DeleteRun,
    DeleteSaved,
    RenameSaved,
    /// 只重读分组与成员关系（启动恢复、导入之后）。
    RefreshGroups,
    /// R7：重新迁移之前没能迁入保险库的旧钥匙串条目。
    RetryVaultMigration,
    /// 修订 6：设置页“现在全部迁入”：待迁移和失败的旧条目各读一次。
    MigrateAllLegacy,
    /// 修订 6：设置页“不再迁移”：只清除待迁移标记。
    DismissLegacy,
    /// 打开设置安全卡片且还不知道待迁入数量：加载一次保险库（只读主密钥，不读旧条目）。
    LoadVault,
    /// 一次分组命令：新建/重命名、删除、归组、折叠。
    GroupOp,
}

/// 一次分组变更。拖拽、右键和键盘都排同一条命令，落库只走一条路径。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupOp {
    /// id 为空表示新建；名称已在这里校验过。
    Save { id: Option<String>, name: String },
    Delete { id: String },
    /// group 为空表示移回顶层。
    Assign { connection: String, group: Option<String> },
    Collapsed { id: String, collapsed: bool },
}

/// R6：手动排序的落库请求。界面先按新顺序改本地状态，视图再在后台写入配置库。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReorderOp {
    /// 一个容器（分组；None 为未分组）里的连接按这个顺序排列，列出的连接一并归入该容器。
    Connections { group: Option<String>, ids: Vec<String> },
    /// 分组按这个顺序排列。
    Groups { ids: Vec<String> },
}

impl ReorderOp {
    /// 同一键的后一次请求完整描述了该容器（或分组列表）的最新顺序，可以覆盖前一次。
    fn key(&self) -> Option<Option<&str>> {
        match self {
            ReorderOp::Connections { group, .. } => Some(group.as_deref()),
            ReorderOp::Groups { .. } => None,
        }
    }
}

/// R6：合并一批按操作顺序排队的落库请求。同一容器（或分组列表）只保留最后一次，
/// 保留下来的请求维持原先的相对顺序，保证跨容器移动按用户操作的先后提交。
pub fn coalesce_reorders(ops: Vec<ReorderOp>) -> Vec<ReorderOp> {
    let mut kept = Vec::with_capacity(ops.len());
    for (at, op) in ops.iter().enumerate() {
        if ops[at + 1..].iter().any(|later| later.key() == op.key()) {
            continue;
        }
        kept.push(op.clone());
    }
    kept
}

/// R7：保险库提示条的状态。只来自保险库排出的事件和重试结果，不为了显示它去访问钥匙串。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VaultAlert {
    /// 仍未迁入的旧条目账户 → 原因。
    pub failed: std::collections::BTreeMap<String, String>,
    /// 保险库这次没能加载：类别（决定提示与恢复指引）和底层原因。之后加载成功时清掉。
    pub load_problem: Option<crate::connections::secrets::VaultFailure>,
    /// 钥匙串里的主密钥无效、已更换，原保险库改名保留到这里。
    pub key_invalid_kept: Option<String>,
    /// 损坏的保险库已改名保留到这里。
    pub corrupt_kept: Option<String>,
    /// 重试迁移在途：按钮显示忙碌，不重复派发。
    pub retrying: bool,
    /// 修订 6：名单里还没迁入的旧密码数；只来自已加载保险库的元数据（不访问钥匙串），没加载时为 None。
    pub pending: Option<usize>,
    /// 修订 6：“现在全部迁入”在途。
    pub migrating_all: bool,
    /// 修订 6：“不再迁移”在途（与全部迁入分开，各自的按钮各自显示忙碌）。
    pub dismissing: bool,
    /// 打开设置安全卡片时为显示待迁入数量加载保险库（只读主密钥一次）：已排过就不再排。
    pub load_requested: bool,
    /// 用户收起了提示条；有新的事件时重新出现。
    pub dismissed: bool,
}

impl VaultAlert {
    /// 提示条要不要画出来。
    pub fn visible(&self) -> bool {
        !self.dismissed
            && (!self.failed.is_empty() || self.load_problem.is_some() || self.key_invalid_kept.is_some() || self.corrupt_kept.is_some())
    }

    /// “重试”按钮有没有意义：还有没迁入的旧条目，或保险库还没加载成功。
    pub fn can_retry(&self) -> bool {
        !self.failed.is_empty() || self.load_problem.is_some()
    }

    /// 重试按钮的文案：只有还有旧条目没迁入时才叫“重试迁移”；
    /// 保险库读写失败或密钥暂不可用（没有失败的迁移）时用中性的“重试”。
    pub fn retry_label_key(&self) -> &'static str {
        if self.failed.is_empty() { "ui.vault.retryPlain" } else { "ui.vault.retry" }
    }

    /// 修订 6：名单里还没迁入的旧密码数（不含迁入失败的）。
    pub fn pending_count(&self) -> usize {
        self.pending.unwrap_or(0)
    }

    /// 修订 6：设置页要不要显示“旧密码迁移”一行：还有待迁入的，或还有迁入失败的。
    /// 只剩失败条目时也要显示，“不再迁移”必须仍然可达（它同样会让失败条目不再迁移）。
    pub fn shows_legacy_row(&self) -> bool {
        self.pending_count() > 0 || !self.failed.is_empty()
    }

    /// 重试、全部迁入、不再迁移任一在途：这三个按钮都不可点。
    pub fn busy(&self) -> bool {
        self.retrying || self.migrating_all || self.dismissing
    }

    /// 打开设置安全卡片时要不要加载保险库来显示待迁入数量：还不知道数量、没排过、也没有已知的加载问题。
    pub fn needs_count_load(&self) -> bool {
        self.pending.is_none() && !self.load_requested && self.load_problem.is_none()
    }

    /// 安全卡片触发的保险库加载结果：失败时记下加载问题，状态行显示既有的加载失败文字。
    pub fn apply_load(&mut self, result: Result<(), crate::connections::secrets::VaultFailure>) {
        if let Err(failure) = result {
            self.load_problem = Some(failure);
            self.dismissed = false;
        }
    }

    /// 修订 6：“不再迁移”的结果：失败清单也一并清掉（它们同样不再迁移）。
    pub fn apply_dismiss(&mut self, result: Result<usize, crate::connections::secrets::VaultFailure>) {
        self.dismissing = false;
        match result {
            Ok(_) => {
                self.failed.clear();
                self.pending = Some(0);
            }
            Err(failure) => {
                self.load_problem = Some(failure);
                self.dismissed = false;
            }
        }
    }

    /// 合入保险库排出的事件；有新的问题时取消收起。
    pub fn absorb(&mut self, notices: Vec<crate::connections::secrets::VaultNotice>) {
        use crate::connections::secrets::{VaultFailure, VaultNotice};
        for notice in notices {
            match notice {
                VaultNotice::MigrationFailed { account, reason } => {
                    self.failed.insert(account, reason);
                    self.dismissed = false;
                }
                VaultNotice::MigrationRecovered { account } => {
                    self.failed.remove(&account);
                }
                VaultNotice::LoadFailed { problem, reason } => {
                    self.load_problem = Some(VaultFailure { problem, reason });
                    self.dismissed = false;
                }
                VaultNotice::LoadRecovered => {
                    self.load_problem = None;
                }
                VaultNotice::KeyInvalid { kept } => {
                    self.key_invalid_kept = Some(kept.display().to_string());
                    self.dismissed = false;
                }
                VaultNotice::Corrupt { kept } => {
                    self.corrupt_kept = Some(kept.display().to_string());
                    self.dismissed = false;
                }
            }
        }
    }

    /// 重试的结果：成功时以报告为准（仍失败的留着，其余清掉），加载问题随之解除；
    /// 失败时记下分好类的原因（不是整句说明），提示文字由界面按类别本地化。
    pub fn apply_retry(&mut self, result: Result<crate::connections::secrets::MigrationReport, crate::connections::secrets::VaultFailure>) {
        self.retrying = false;
        match result {
            Ok(report) => {
                for account in report.migrated.iter().chain(&report.absent) {
                    self.failed.remove(account);
                }
                for (account, reason) in report.failed {
                    self.failed.insert(account, reason);
                }
                self.load_problem = None;
            }
            Err(failure) => {
                self.load_problem = Some(failure);
                self.dismissed = false;
            }
        }
    }
}

/// 连接缺密码或密码被拒时的输入框：只为这次连接要密码，不改配置、不写凭据库；
/// 连上后服务在本次运行内记住它，切换数据库与自动重连不再重复询问。
#[derive(Clone, PartialEq, Eq)]
pub struct PasswordPrompt {
    pub id: String,
    pub text: String,
    /// 上一次的密码被服务端拒绝（而不是没有密码）。
    pub rejected: bool,
    /// 连接成功后顺带把密码加密存入本机保险库，省去再去编辑表单重填一次。
    pub save_password: bool,
    /// 每次打开递增：视图据此只在新打开时聚焦一次输入框。
    pub epoch: u64,
}

impl std::fmt::Debug for PasswordPrompt {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PasswordPrompt")
            .field("id", &self.id)
            .field("typed", &!self.text.is_empty())
            .field("rejected", &self.rejected)
            .field("save_password", &self.save_password)
            .field("epoch", &self.epoch)
            .finish()
    }
}

/// 分组名输入框：新建与重命名共用一个小面板，不另开模态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupPrompt {
    /// 被重命名的分组；新建时为空。
    pub id: Option<String>,
    pub text: String,
    /// 校验失败的提示（空名、超长名）。
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ClosePrompt {
    pub scope: CloseScope,
    pub tab_id: Option<String>,
    pub kind: CloseKind,
}

#[derive(Clone)]
pub struct WorkbenchModel {
    pub shell: Shell,
    /// 常用字段模板（R19）：随应用状态保存，重启后恢复并下发给结构页。
    pub column_templates: crate::ddl::templates::TemplateStore,
    pub settings: SettingsForm,
    /// 设置页左侧分区导航当前高亮的分区。
    pub settings_section: SettingsSection,
    /// 设置写盘结果：设置页与状态栏都从这里读，失败不静默。
    pub settings_save: SaveState,
    /// 设置页「编辑器」分区的片段管理：正在编辑的草稿与上一次保存或删除的结果。
    pub snippets: SnippetPanel,
    /// 设置页「编辑器」分区的快捷键管理（R5）：正在录入的草稿与上一次保存或恢复默认的结果。
    pub keybindings: KeybindingPanel,
    /// 快捷键覆盖层变了（保存、恢复默认）：下一帧重新注册按键绑定，让新组合键立即生效。
    pub keybindings_dirty: bool,
    /// 应用内更新：检查、下载、安装与待重启。
    pub update: super::update::UpdateState,
    /// 这份安装能否原地更新；启动时判定一次。
    pub update_route: crate::release::check::InstallRoute,
    /// 待视图执行的更新任务（检查或下载安装）；视图取走后在后台线程执行。
    pub update_job: Option<super::update::UpdateJob>,
    pub tabs: Vec<WorkItem>,
    /// 当前侧正在显示的标签；另一侧的见 `split`。
    pub active_tab: Option<String>,
    /// 左右分屏：标签归属、当前侧与另一侧的状态。
    pub split: super::split::SplitView,
    pub connections: ConnectionPage,
    pub history: HistoryPage,
    pub welcome: WelcomePage,
    pub menu: Option<OpenMenu>,
    pub menu_return: FocusTarget,
    /// 每个查询标签手动定过的结果区开合与比例；查询页每次对齐时带回，随会话写盘。
    pub result_panes: std::collections::HashMap<String, crate::state::ResultPaneState>,
    /// 刚从会话恢复，还没交给查询页。
    pub result_panes_restored: bool,
    /// 刚激活了一个工作项：键盘若还停在侧栏里，下一帧跟到打开的内容上。
    pub keyboard_follows: bool,
    pub close_prompt: Option<ClosePrompt>,
    /// 批量关闭（其他/右侧/全部）待处理的工作项；确认后继续，取消即停止。
    pub close_batch: Vec<String>,
    pub release_close: bool,
    pub running_jobs: u32,
    pub viewport_width: i32,
    pub palette_query: String,
    pub palette_index: usize,
    pub notice_key: Option<&'static str>,
    pub notice_detail: String,
    /// 跳转定义选中的树节点：下一帧对象树把它滚进可见区，滚过就清掉。
    pub reveal_node: Option<String>,
    /// 键盘移动到的资源管理器行（group:/conn:/nav: 前缀）：下一帧滚进视口一次。
    pub reveal_row: Option<String>,
    /// 打开着的对象编辑器指向的对象（视图每帧同步）；它盖在当前标签上，定位优先指向它。
    pub object_editor_target: Option<RevealTarget>,
    /// 定位时目标所在的分组/库还没读：读回后再定位一次。
    pub pending_reveal: Option<RevealTarget>,
    /// 定位命中的行（item id）与时刻：短暂高亮。
    pub reveal_flash: Option<(String, std::time::Instant)>,
    pub copied: String,
    pub executions: u32,
    pub loads: u32,
    pub commands: Vec<String>,
    pub pending: VecDeque<PendingJob>,
    pub focused_field: Option<DraftField>,
    pub url_buffer: String,
    pub export_path: Option<String>,
    pub import_path: Option<String>,
    pub bundle_passphrase: String,
    pub(super) bundle_unlock: Option<&'static str>,
    pub(super) profile_import: super::conn_import::ImportState,
    pub import_notes: Vec<String>,
    /// 导入结果里单独归类的说明（例如「本机已有连接是只读，导入后保持只读」）：不是跳过。
    pub import_notices: Vec<String>,
    /// 用户关掉了当前的导入结果面板：本次导入报告不再画面板，直到下一次导入报告到达。
    pub import_report_dismissed: bool,
    pub grid_writable: bool,
    /// 打开网格菜单那一刻从活动网格读到的现场事实。
    pub grid_menu: super::menus::GridMenuFacts,
    /// 结果区菜单的现场事实（由视图在打开前填好）。
    pub results_menu: super::menus::ResultsMenuFacts,
    /// 网格暂存不进 app-state.json，但窗口关闭仍要看见它。
    pub grid_dirty: bool,
    pub startup_warning: Option<String>,
    pub tool: WorkTool,
    pub table_spec: Option<String>,
    /// 对象树当前选中的 `id|name|database|schema|table|engine|env`。
    pub object_spec: Option<String>,
    /// 资源管理器本地树过滤词。只收窄已加载的树，不触发服务端搜索，也不动连接列表的 `Filter`。
    pub object_filter: String,
    /// 树标题“过滤”模式显式打开时才显示本地过滤输入框。
    pub tree_filter_open: bool,
    /// 统一对象/列搜索模型：侧栏与命令面板对象范围共用同一套请求、报告与动作。
    pub object_search: super::search::ObjectSearchModel,
    /// 从列命中打开表数据后，下一次该表网格加载完成时定位到这一列。
    pub pending_column_focus: Option<(String, String)>,
    /// 最近一次从查询页同步的对象索引；资源管理器、对象筛选和快速打开共用这一份。
    pub catalog: Vec<TreeObject>,
    /// 最近一次对象读取的错误；与空目录、筛选无命中分开呈现。
    pub catalog_error: String,
    /// 真实层级树：库/模式/对象类型/对象/列与索引，带局部失败与续读状态。
    pub nav: NavTree,
    /// 整个目录读取失败的原因；单节点失败留在节点自己身上。
    pub nav_error: String,
    /// 模型只排队异步读取，由视图发起并回填。
    pub nav_requests: VecDeque<NavRequest>,
    /// “打开文件”选中、但从文件头和扩展名都认不出类型的文件：逐个询问以 SQL 文本还是数据库文件打开。
    pub open_choices: VecDeque<std::path::PathBuf>,
    /// 快捷键面板：搜索词（动作名或按键）与当前分组（None 为全部）。
    pub help_query: String,
    pub help_group: Option<&'static str>,
    /// 正在读取的目录任务数；空目录与“还在读”必须能分辨。
    pub nav_loading: u32,
    /// 最近一次完整读取结果；单条连接重试时用它保住其它连接。
    pub nav_source: Vec<NavConnection>,
    /// 对象树菜单右键的那一行；菜单动作只认它，绝不回落到别的对象。
    pub nav_menu_node: Option<String>,
    /// 网格右键菜单属于哪个工作项（`WorkItem::epoch`）：菜单里的命令只作用于它。
    grid_menu_item: Option<u64>,
    /// “刷新此节点”按整条连接重读时：连接 id → 被点的节点。
    /// 读取失败时保留原子树并把原因挂在这个节点上，而不是用空结果重建。
    pub nav_node_refresh: std::collections::BTreeMap<String, String>,
    /// 最近一次从编辑器收回的光标/选区：(查询项, 起, 止)，字节偏移。SQL 模板按它插入。
    pub draft_cursor: Option<(String, usize, usize)>,
    pub exchange_open: bool,
    /// 导入、导出、dump 或 migrate 仍在跑。关闭守卫把它和网格暂存、查询草稿分开。
    pub exchange_running: bool,
    /// 结构或数据比较仍在跑。关闭守卫把它和网格暂存、查询草稿分开。
    pub compare_running: bool,
    /// `connection|database|schema|label`。关系图只读打开这一范围。
    pub diagram_spec: Option<String>,
    /// `connection|name|database`。键浏览只对已打开的 Redis 会话发 SCAN。
    pub redis_spec: Option<String>,
    /// `connection|name|database|collection`。文档浏览只对已打开的 MongoDB 会话发命令。
    pub mongo_spec: Option<String>,
    /// 活动概览标签的范围规格（`connection|name|database|schema||engine|env`）。
    pub overview_spec: Option<String>,
    /// 当前的概览预览标签：单击对象树打开，下一次单击就地替换；双击或在其中操作后转为固定标签。
    pub preview_tab: Option<String>,
    /// 正在就地重命名的查询标签：(标签 id, 输入中的标题)。
    pub tab_rename: Option<(String, String)>,
    /// 右键打开标签上下文菜单时的目标标签 id；不强制切走当前激活页。
    pub tab_menu_target: Option<String>,
    /// 用户改过名的查询标签：不再按「查询 n」自动编号；会话里用 `titleKey = custom` 记下。
    pub renamed_tabs: std::collections::BTreeSet<String>,
    /// 每个概览标签（按范围规格）的读取结果、过滤、排序与选择。
    pub overviews: std::collections::BTreeMap<String, crate::app::views::overview::OverviewState>,
    /// Redis 键浏览或命令还在跑。关闭守卫把它和网格暂存、查询草稿分开。
    pub redis_running: bool,
    /// MongoDB 文档读取或写入还在跑。关闭守卫把它和网格暂存、查询草稿分开。
    pub mongo_running: bool,
    /// 任何工具标签里已经发出、还没有结果的写入（含标签已关掉的）。
    pub tools_writing: bool,
    /// 已经发起的更新检查次数；关闭自动检查时不增加，也不启动任何网络任务。
    pub update_checks: u32,
    /// 对象定义查看器（或一次“复制 DDL”的读取）。
    pub ddl_view: Option<DdlView>,
    /// 对象级危险操作的确认层。
    /// 收起了确认层、语句还在执行的危险操作：结果回来照样落地并通知。
    pub danger_background: Vec<DangerPrompt>,
    pub danger: Option<DangerPrompt>,
    /// 等列读完再插入的 SQL 模板：(对象节点, 种类)。
    pub pending_template: Option<(String, TemplateKind)>,
    /// 要写进系统剪贴板的文本；视图取走后写入。
    pub clipboard_out: Option<String>,
    /// 对象树侧栏宽度，默认 234，范围 200–480。
    pub sidebar_width: f32,
    pub sidebar_dragging: bool,
    /// 侧栏的切换项、固定与最近对象。
    pub shortcuts: SidebarShortcuts,
    /// 历史预览宽度，默认 360，范围 260–520，并排时列表至少留 240。
    pub history_preview_width: f32,
    pub history_dragging: bool,
    pub viewport_height: i32,
    /// 自定义环境标签。列表、欢迎页、状态栏和表单按 id 取名称与色调。
    pub env_tags: Vec<EnvTag>,
    /// 每次换上新标签表加一：视图据此刷新各页面缓存的生产判断。
    pub env_tags_revision: u64,
    /// 连接名/环境等展示字段变化时加一：视图据此刷新对象索引里的连接展示名。
    pub display_revision: u64,
    /// 启动页“再次执行”已把只读语句载入新查询：视图取走后走正常的执行命令（含按需连接）。
    pub rerun_pending: bool,
    /// 用户自定义分组（名称、顺序、折叠），来自配置库而不是会话快照。
    pub groups: Vec<ConnectionGroup>,
    /// 连接 id → 分组 id；没有条目就是未分组，不写哨兵值。
    pub group_members: std::collections::BTreeMap<String, String>,
    /// 分组名输入面板：新建与重命名共用。
    pub group_prompt: Option<GroupPrompt>,
    /// 标签管理对话框；None 表示没打开。
    pub tag_manager: Option<TagManager>,
    pub tag_job: Option<TagJob>,
    /// 右键的那一个分组；菜单动作只认它。
    pub group_menu: Option<String>,
    /// 等确认删除的分组：只删分组记录，连接回顶层。
    pub group_delete: Option<String>,
    /// 键盘当前停在资源管理器哪一行（分组 / 连接 / 树节点），虚拟化后按稳定 id 走。
    pub explorer_current: Option<ExplorerRow>,
    /// 排队的一次分组命令，随任务交给后台。
    pub pending_group_op: Option<GroupOp>,
    /// R6：等待写入配置库的排序（由视图在后台执行）。
    pub pending_reorder: Option<ReorderOp>,
    /// R7：本地保险库需要用户知道的状态（迁移失败、密钥暂不可用、损坏后已保留原文件）。
    pub vault_alert: VaultAlert,
    /// 对象树“新建表”：下一帧交给结构页 `begin_create`。
    pub pending_create: Option<String>,
    /// 从历史预览保存时钉住这一条，避免误存当前查询草稿。
    pub preview_save: Option<crate::query::SaveRequest>,
    /// 连接页引擎/环境筛选下拉。点按钮展开，点选项才改筛选值。
    pub conn_filter_menu: Option<ConnFilterMenu>,
    /// 新建/编辑连接的全局模态：启动台、命令搜索、对象树空态与连接行操作共用这一个生命周期。
    pub conn_modal: ConnectionModal,
    /// 等待连接成功的续接动作。连接只在真正需要时才建立，连上后按顺序重放一次。
    pub connect_intents: Vec<ConnectIntent>,
    /// 上一次连接失败时还挂着的动作：重试按钮重放它，不会丢掉用户想打开的对象。
    pub connect_retry: Option<ConnectIntent>,
    /// 同一次失败里其余工作项挂着的动作（同一连接）：随重试一起按各自来源重放。
    pub connect_retry_extra: Vec<ConnectIntent>,
    /// “保存并连接”刚存下的那次输入机密（连接 id + 机密）：紧接着的 OpenConnection
    /// 用它连接，而不是用被 close_connection_modal 清空后的空机密。连上或重新打开表单即清。
    pub pending_open_secrets: Option<(String, Secrets)>,
    /// 连接缺密码或密码被拒时弹出的密码输入框。
    pub password_prompt: Option<PasswordPrompt>,
    pub password_prompt_epoch: u64,
    /// 命令面板的范围筛选（全部 / 表与视图 / 命令 / 连接 / 保存的查询）。
    pub palette_scope: PaletteScope,
    /// 键盘在历史页移动选中项后，下一帧把该条目滚入视口一次。
    pub history_reveal: bool,
    /// 键盘在连接页移动选中项后，下一帧把该行滚入视口一次。
    pub launcher_reveal: bool,
    /// 连接页布局：true 为卡片看板，false 为紧凑列表。
    pub conn_board_cards: bool,
    /// 窄内容区里，所选连接的详情是否展开在列表下方。
    pub conn_detail_open: bool,
    /// 共享事务控件的一次性界面状态（菜单、回执）；事务状态本身只读连接服务里的共享快照。
    pub transactions: TransactionBarState,
    /// 取走执行的一条事务命令。
    pub transaction_request: Option<TransactionRequest>,
    /// 断开/退出/更新前的逐连接事务保护。
    pub transaction_guard: Option<TransactionGuard>,
    /// Redis 控制台事务的登记表，与连接服务同一份：关标签的入口很多，都要先看它。
    pub redis_transactions: std::sync::Arc<crate::adapters::redis::transactions::Transactions>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnFilterMenu {
    Engine,
    Env,
}

impl WorkbenchModel {
    pub fn new(shell: Shell) -> Self {
        let mut settings = SettingsForm::default();
        settings.capture_shell(&shell);
        Self {
            shell,
            column_templates: crate::ddl::templates::TemplateStore::default(),
            settings,
            settings_section: SettingsSection::Appearance,
            settings_save: SaveState::Idle,
            snippets: SnippetPanel::default(),
            keybindings: KeybindingPanel::default(),
            keybindings_dirty: false,
            update: super::update::UpdateState::default(),
            update_route: super::update::startup_route(),
            update_job: None,
            tabs: Vec::new(),
            active_tab: None,
            split: Default::default(),
            connections: ConnectionPage::default(),
            history: HistoryPage::default(),
            welcome: WelcomePage::default(),
            menu: None,
            menu_return: FocusTarget::Editor,
            result_panes: std::collections::HashMap::new(),
            result_panes_restored: false,
            keyboard_follows: false,
            close_prompt: None,
            close_batch: Vec::new(),
            release_close: false,
            running_jobs: 0,
            viewport_width: 1360,
            palette_query: String::new(),
            palette_index: 0,
            notice_key: None,
            notice_detail: String::new(),
            reveal_node: None,
            reveal_row: None,
            object_editor_target: None,
            pending_reveal: None,
            reveal_flash: None,
            copied: String::new(),
            executions: 0,
            loads: 0,
            commands: Vec::new(),
            pending: VecDeque::new(),
            focused_field: None,
            url_buffer: String::new(),
            export_path: None,
            import_path: None,
            bundle_passphrase: String::new(),
            bundle_unlock: None,
            profile_import: super::conn_import::ImportState::Idle,
            import_notes: Vec::new(),
            import_notices: Vec::new(),
            import_report_dismissed: false,
            grid_writable: false,
            grid_menu: super::menus::GridMenuFacts::default(),
            results_menu: super::menus::ResultsMenuFacts::default(),
            grid_dirty: false,
            startup_warning: None,
            tool: WorkTool::Query,
            table_spec: None,
            object_spec: None,
            object_filter: String::new(),
            tree_filter_open: false,
            object_search: super::search::ObjectSearchModel::default(),
            pending_column_focus: None,
            catalog: Vec::new(),
            catalog_error: String::new(),
            nav: NavTree::new(),
            nav_error: String::new(),
            nav_requests: VecDeque::new(),
            open_choices: VecDeque::new(),
            help_query: String::new(),
            help_group: None,
            nav_loading: 0,
            nav_source: Vec::new(),
            nav_menu_node: None,
            grid_menu_item: None,
            nav_node_refresh: std::collections::BTreeMap::new(),
            draft_cursor: None,
            exchange_open: false,
            exchange_running: false,
            compare_running: false,
            diagram_spec: None,
            redis_spec: None,
            mongo_spec: None,
            overview_spec: None,
            preview_tab: None,
            tab_rename: None,
            tab_menu_target: None,
            renamed_tabs: std::collections::BTreeSet::new(),
            overviews: std::collections::BTreeMap::new(),
            redis_running: false,
            mongo_running: false,
            tools_writing: false,
            update_checks: 0,
            ddl_view: None,
            danger: None,
            danger_background: Vec::new(),
            pending_template: None,
            clipboard_out: None,
            sidebar_width: SIDEBAR_DEFAULT,
            shortcuts: SidebarShortcuts::default(),
            sidebar_dragging: false,
            history_preview_width: HISTORY_PREVIEW_DEFAULT,
            history_dragging: false,
            viewport_height: 900,
            env_tags: Vec::new(),
            env_tags_revision: 0,
            display_revision: 0,
            rerun_pending: false,
            groups: Vec::new(),
            group_members: std::collections::BTreeMap::new(),
            group_prompt: None,
            tag_manager: None,
            tag_job: None,
            group_menu: None,
            group_delete: None,
            explorer_current: None,
            pending_group_op: None,
            pending_reorder: None,
            vault_alert: VaultAlert::default(),
            pending_create: None,
            preview_save: None,
            conn_filter_menu: None,
            conn_modal: ConnectionModal::default(),
            connect_intents: Vec::new(),
            connect_retry: None,
            connect_retry_extra: Vec::new(),
            pending_open_secrets: None,
            password_prompt: None,
            password_prompt_epoch: 0,
            palette_scope: PaletteScope::All,
            history_reveal: false,
            launcher_reveal: false,
            conn_board_cards: false,
            conn_detail_open: false,
            transactions: TransactionBarState::default(),
            transaction_request: None,
            transaction_guard: None,
            redis_transactions: Default::default(),
        }
    }

    pub fn set_sidebar_width(&mut self, width: f32) {
        self.sidebar_width = clamp_sidebar(width);
    }

    pub fn reset_sidebar_width(&mut self) {
        self.sidebar_width = SIDEBAR_DEFAULT;
        self.sidebar_dragging = false;
    }

    pub fn set_history_preview_width(&mut self, width: f32) {
        let content = self.painted().content_width as f32;
        self.history_preview_width = clamp_history_preview(width, content);
    }

    pub fn reset_history_preview_width(&mut self) {
        self.history_preview_width = HISTORY_PREVIEW_DEFAULT;
        self.history_dragging = false;
    }

    pub fn history_preview_px(&self) -> f32 {
        let content = self.painted().content_width as f32;
        clamp_history_preview(self.history_preview_width, content)
    }

    pub fn apply_settings(&mut self, settings: &ShellSettings) {
        self.settings = SettingsForm::from_settings(settings);
        self.settings.apply_shell(&mut self.shell);
    }

    pub fn locale(&self) -> i18n::Locale {
        match self.shell.locale {
            Locale::En => i18n::Locale::En,
            Locale::ZhCn => i18n::Locale::ZhCn,
        }
    }

    pub fn text(&self, key: &str) -> String {
        i18n::text(self.locale(), key)
    }

    /// 当前侧内容可用的布局：并排显示时内容宽度是这一侧卡片的宽度，工具按它收合。
    pub fn layout(&self) -> ChromeLayout {
        let mut layout = self.full_layout();
        if self.split_shown() {
            layout.content_width = self.side_width(self.side());
        }
        layout
    }

    /// 不分侧的整个外壳布局。
    pub fn full_layout(&self) -> ChromeLayout {
        layout_with_sidebar_metrics(
            self.viewport_width,
            self.shell.sidebar_open,
            self.sidebar_width as i32,
            self.shell.density.metrics(),
        )
    }

    pub fn painted(&self) -> PaintedFrame {
        painted_frame_with_sidebar(self.viewport_width, self.shell.sidebar_open, self.shell.density.control_padding(), self.sidebar_width as i32)
    }

    pub fn set_width(&mut self, width: i32) {
        let before = self.viewport_width;
        self.viewport_width = width;
        // 缩窄时不要把停靠栏突然变成挡住编辑器的遮罩。正在侧栏里操作时仍保留它。
        let overlay_max = super::layout::SIDEBAR_OVERLAY_MAX;
        if before > overlay_max && width <= overlay_max && self.shell.focus != FocusTarget::Sidebar {
            self.shell.sidebar_open = false;
        }
        let widened_past = |edge: i32| before <= edge && width > edge;
        // 从覆盖宽度变回停靠宽度：恢复停靠时该有的开合，窄窗口里的临时开合不算数。
        // 没有保存过偏好时，默认开合还取决于第二个断点：拖动会先经过中间宽度，越过它再定一次。
        if widened_past(overlay_max)
            || (self.shortcuts.open_pref.is_none() && widened_past(super::shortcuts::SIDEBAR_AUTO_HIDE_MAX))
        {
            self.shell.sidebar_open = self.sidebar_opens_at(width);
        }
    }

    pub fn set_viewport(&mut self, width: i32, height: i32) {
        self.set_width(width);
        self.viewport_height = height.max(0);
    }

    pub fn dispatch(&mut self, id: &str) -> Option<Effect> {
        let sidebar_before = self.shell.sidebar_open;
        let effect = self.dispatch_command(id);
        // 停靠时由命令改动的开合就是用户的偏好；启动时的自动收起不经过这里。
        if self.shell.sidebar_open != sidebar_before && self.viewport_width > super::layout::SIDEBAR_OVERLAY_MAX {
            self.shortcuts.open_pref = Some(self.shell.sidebar_open);
        }
        if effect.is_some() {
            self.load_vault_for_security_card();
        }
        effect
    }

    /// 修订 6：设置安全卡片（“本地”分区）打开时还不知道待迁入数量，就加载一次保险库。
    /// 只读主密钥一次（用户主动打开了安全设置），不读任何旧条目；每次运行只排一次。
    fn load_vault_for_security_card(&mut self) {
        if self.shell.page == AppPage::Settings
            && self.settings_section == crate::app::views::settings::SettingsSection::Local
            && self.vault_alert.needs_count_load()
        {
            self.vault_alert.load_requested = true;
            self.enqueue(PendingJob::LoadVault);
        }
    }

    fn dispatch_command(&mut self, id: &str) -> Option<Effect> {
        self.commands.push(id.to_owned());
        if self.close_prompt.is_some() && !matches!(id, "close-stay" | "close-leave") {
            return Some(Effect::None);
        }
        // 事务保护层独占动作：只有取消、提交后继续、回滚后继续能进来。
        if self.transaction_guard.is_some() && !id.starts_with("tx-guard-") {
            return Some(Effect::None);
        }
        if id.starts_with("profile-import-") && self.profile_import_action(id) {
            return Some(Effect::None);
        }
        let page_before = self.shell.page;
        if let Some(effect) = self.shell.dispatch(id) {
            self.after_shell(id, page_before);
            return Some(effect);
        }
        if self.local(id) {
            return Some(Effect::None);
        }
        self.commands.pop();
        None
    }

    fn after_shell(&mut self, id: &str, page_before: AppPage) {
        match id {
            "new-query" => self.open_blank_query(),
            // 命令面板的“检查更新”：外壳已切到设置页；这里落到更新卡片所在分区并立即检查。
            "check-updates-show" => {
                self.settings_section = crate::app::views::settings::SettingsSection::Local;
                self.begin_manual_update_check();
            }
            "new-connection" => {
                // 命令搜索、菜单和快捷键都到这里：打开同一个全局模态，不导航到另一个编辑页。
                self.open_connection_modal(Some(crate::adapters::registry::DEFAULT_ENGINE), FocusTarget::Connections, None, "new-connection");
            }
            "connections" => self.welcome.has_connections = !self.connections.rows.is_empty(),
            "history" => {
                self.history.section = HistorySection::Runs;
                self.history.reconcile_selection();
                self.history_reveal = true;
                self.history.cancel_rename();
                self.history.confirm_delete = false;
                self.history.delete_target = None;
                self.leave_sidebar_focus();
                self.refresh_history_on_entry();
            }
            "saved-queries" => {
                self.history.section = HistorySection::Saved;
                self.history.filter_status.clear();
                self.history.reconcile_selection();
                self.history_reveal = true;
                self.history.cancel_rename();
                self.history.confirm_delete = false;
                self.history.delete_target = None;
                self.shell.page = AppPage::History;
                self.leave_sidebar_focus();
                self.refresh_history_on_entry();
            }
            "open-exchange" => {
                self.exchange_open = !self.exchange_open;
            }
            "close-tab" => {
                if let Some(target) = self.tab_menu_target.take() {
                    self.request_close_tab(&target);
                } else {
                    self.request_close_active();
                }
            }
            "next-tab" => self.cycle_item(1),
            "prev-tab" => self.cycle_item(-1),
            id if id.starts_with("select-tab-") => {
                if let Some(n) = id["select-tab-".len()..].parse::<usize>().ok().filter(|n| (1..=9).contains(n)) {
                    let _ = self.select_tab_index(n - 1);
                }
            }
            "explorer-search" => {
                self.show_object_tree();
                self.shell.focus = FocusTarget::Sidebar;
            }
            "reveal-active-tab" => {
                let _ = self.reveal_active_tab();
            }
            "toggle-pin-object" => self.toggle_pin_candidate(),
            "execute-query" | "run-current" | "run-selection" => self.executions += 1,
            "command-palette" | "quick-open" => {
                self.palette_query.clear();
                self.palette_index = 0;
                self.palette_scope = PaletteScope::All;
                self.clear_object_search(super::search::SearchSlotKind::Palette);
                self.menu = None;
                // 保存的查询要先有清单才能被搜索；这里只重读本机历史库，不连业务库、不执行 SQL。
                if !self.pending.iter().any(|job| matches!(job, PendingJob::RefreshHistory)) {
                    self.enqueue(PendingJob::RefreshHistory);
                }
            }
            "help" | "shortcut-help" => {
                self.menu = None;
                // 按打开前的焦点区域预选分组：编辑器→编辑器，表格→表格，对象树→对象树，其余→全局。
                let focus = self.shell.focus_before_overlay().unwrap_or(self.shell.focus);
                let workbench = match self.tool {
                    WorkTool::Redis => Some("keyspace"),
                    WorkTool::Structure => Some("structure"),
                    _ => None,
                };
                self.help_group = Some(crate::app::keymap::group_for_workbench(focus, workbench));
                self.help_query.clear();
            }
            "theme-light" | "theme-dark" | "theme-system" => self.settings.capture_shell(&self.shell),
            "open-admin" => self.open_admin(),
            "open-structure" => {
                let non_table = self.nav.focus_node().and_then(|node| node.object()).is_some_and(|object| !object.opens_data());
                if non_table {
                    self.notice_key = Some("catalog.tree.noStructure");
                    self.notice_detail = self.nav.focus_node().map(|node| node.name.clone()).unwrap_or_default();
                    self.shell.page = page_before;
                } else if let Some(spec) = self
                    .object_spec
                    .clone()
                    .filter(|spec| ObjectTarget::parse(spec).is_some())
                    .or_else(|| self.active_tab().and_then(|tab| tab.spec.clone()).filter(|spec| ObjectTarget::parse(spec).is_some()))
                {
                    // 树上没有选中的对象节点时回落到活动工作项的目标；只接受能解析成对象的目标，
                    // Redis/Mongo/概览的专属规格不能新开一个没有对象的结构工作项。
                    if !self.open_item(WorkItemKind::Structure, spec) {
                        self.shell.page = page_before;
                    }
                } else {
                    self.notice_key = Some("shell.tabs.needObject");
                    self.notice_detail.clear();
                    self.shell.page = page_before;
                }
            }
            _ => {}
        }
    }

    /// 设置页「编辑器」分区的片段管理（R4）：新增、编辑、删除、保存与取消。
    /// 保存与删除走进程内片段表；校验或写盘失败时原因留在面板里，界面就地显示，原有片段不受影响。
    /// 删除是破坏性操作：点删除只进确认层，取消不碰片段与文件，确认后才写盘。
    fn snippet_command(&mut self, id: &str) -> bool {
        match id {
            "snippet-new" => {
                self.snippets.open_new();
                return true;
            }
            "snippet-cancel" => {
                self.snippets.cancel();
                return true;
            }
            "snippet-save" => {
                match crate::state::snippets::global() {
                    Some(store) => {
                        let _ = self.snippets.save(store);
                    }
                    None => self.snippets.problem = Some(crate::state::SnippetProblem::Unavailable),
                }
                return true;
            }
            "snippet-cancel-delete" => {
                self.snippets.cancel_delete();
                return true;
            }
            // 确认删除的命令 id 不带片段名（待删的是哪一条记在面板里），
            // 因此不会和列表里的 `snippet-delete-{name}` 撞上。
            "snippet-confirm-delete" => {
                match crate::state::snippets::global() {
                    Some(store) => {
                        let _ = self.snippets.confirm_delete(store);
                    }
                    None => {
                        self.snippets.cancel_delete();
                        self.snippets.problem = Some(crate::state::SnippetProblem::Unavailable);
                    }
                }
                return true;
            }
            _ => {}
        }
        let editing = id.starts_with("snippet-edit-");
        let Some(name) = id.strip_prefix("snippet-edit-").or_else(|| id.strip_prefix("snippet-delete-")) else {
            return false;
        };
        let Some(store) = crate::state::snippets::global() else {
            self.snippets.problem = Some(crate::state::SnippetProblem::Unavailable);
            return true;
        };
        let Some(snippet) = store.list().into_iter().find(|item| item.name == name) else {
            self.snippets.problem = Some(crate::state::SnippetProblem::Missing(name.to_owned()));
            return true;
        };
        if editing {
            self.snippets.open_edit(&snippet);
        } else {
            // 只进确认层：片段与文件此刻都不变。
            self.snippets.ask_delete(&snippet.name);
        }
        true
    }

    /// 设置页「编辑器」分区的快捷键管理（R5）：改绑、单项恢复默认、全部恢复默认与取消。
    /// 校验与写盘都通过才算成功；成功后置位 `keybindings_dirty`，视图下一帧重新注册按键绑定。
    fn keybinding_command(&mut self, id: &str) -> bool {
        let Some(store) = crate::state::keybindings::global() else {
            self.keybindings.problem = Some(crate::state::KeybindingProblem::Unavailable);
            return true;
        };
        match id {
            "keybinding-cancel" => {
                self.keybindings.cancel();
                return true;
            }
            "keybinding-save" => {
                self.keybindings_dirty = self.keybindings.save(store).is_ok();
                return true;
            }
            "keybinding-reset-all" => {
                self.keybindings_dirty = self.keybindings.reset_all(store).is_ok();
                return true;
            }
            _ => {}
        }
        let editing = id.starts_with("keybinding-edit-");
        let Some(target) = id.strip_prefix("keybinding-edit-").or_else(|| id.strip_prefix("keybinding-reset-")) else {
            return false;
        };
        let Some(shortcut) = crate::app::keymap::shortcut(target) else {
            self.keybindings.problem = Some(crate::state::KeybindingProblem::Unknown(target.to_owned()));
            return true;
        };
        if editing {
            self.keybindings.open(target, shortcut.chord());
        } else {
            self.keybindings_dirty = self.keybindings.reset(store, target).is_ok();
        }
        true
    }

    fn local(&mut self, id: &str) -> bool {
        if self.transaction_local(id) {
            return true;
        }
        if self.object_search_command(id) {
            return true;
        }
        if id.starts_with("snippet-") {
            return self.snippet_command(id);
        }
        // 导入结果面板的关闭入口：关掉后本次导入报告不再画面板，状态栏摘要不变。
        if id == "import-report-close" {
            self.import_report_dismissed = true;
            return true;
        }
        if id.starts_with("keybinding-") {
            return self.keybinding_command(id);
        }
        if id == "help-group-all" {
            self.help_group = None;
            return true;
        }
        if let Some(group) = id.strip_prefix("help-group:") {
            let Some(group) = crate::app::keymap::GROUPS.iter().find(|known| **known == group) else { return false };
            self.help_group = Some(group);
            return true;
        }
        if id.starts_with("password-") {
            return self.password_command(id);
        }
        if id.starts_with("vault-") {
            return self.vault_command(id);
        }
        // 分组命令与连接菜单里的“移动到分组”共用同一批 id。
        if id.starts_with("tags-") || id.starts_with("tag-") {
            return self.tag_command(id);
        }
        if id.starts_with("welcome-run-") {
            return self.welcome_run_command(id);
        }
        if id.starts_with("overview-") {
            return self.overview_command(id);
        }
        if self.history_multi_command(id) {
            return true;
        }
        if (id.starts_with("group-") || id.starts_with("conn-move-group")) && self.group_command(id) {
            return true;
        }
        if (id == "nav-refresh" || id.starts_with("nav-")) && self.nav_command(id) {
            return true;
        }
        // 快速打开的两类定位目标：连接、库都只展开并聚焦对象树，不切管理页。
        if let Some(rest) = id.strip_prefix("palette-connection:") {
            if !self.palette_focus_connection(rest) {
                // 连接在面板打开后被删掉：说明原因，不假装已经定位。
                self.notice_key = Some("ui.palette.connectionMissing");
                self.notice_detail = rest.to_owned();
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("palette-database:") {
            if let Some((connection, database)) = rest.split_once('|') {
                self.palette_focus_database(connection, database);
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("palette-saved:") {
            self.palette_load_saved(rest);
            return true;
        }
        if id == "switch-to-structure" {
            if let Some(spec) = self
                .active_tab()
                .and_then(|tab| tab.spec.clone())
                .filter(|spec| ObjectTarget::parse(spec).is_some())
                .or_else(|| self.object_spec.clone().filter(|spec| ObjectTarget::parse(spec).is_some()))
            {
                self.open_item(WorkItemKind::Structure, spec);
            }
            return true;
        }
        if id == "switch-to-data" {
            if let Some(spec) = self
                .active_tab()
                .and_then(|tab| tab.spec.clone())
                .filter(|spec| ObjectTarget::parse(spec).is_some())
                .or_else(|| self.object_spec.clone().filter(|spec| ObjectTarget::parse(spec).is_some()))
            {
                self.open_item(WorkItemKind::Table, spec);
            }
            return true;
        }
        if let Some(spec) = id.strip_prefix("open-table:") {
            self.open_item(WorkItemKind::Table, spec.to_owned());
            return true;
        }
        if let Some(rest) = id.strip_prefix("palette-object:") {
            let (spec, kind) = rest.split_once('\u{1}').unwrap_or((rest, "table"));
            if let Some(target) = ObjectTarget::parse(spec) {
                self.open_definition_for_target(&target, crate::catalog::model::parse_kind(kind), "", "");
            }
            return true;
        }
        if let Some(spec) = id.strip_prefix("open-structure-for:") {
            self.open_item(WorkItemKind::Structure, spec.to_owned());
            return true;
        }
        if let Some(spec) = id.strip_prefix("open-redis:") {
            self.open_item(WorkItemKind::Redis, spec.to_owned());
            return true;
        }
        if let Some(spec) = id.strip_prefix("open-mongo:") {
            self.open_item(WorkItemKind::Mongo, spec.to_owned());
            return true;
        }
        if self.sidebar_command(id) {
            return true;
        }
        if let Some(connection_id) = id.strip_prefix("connection:") {
            self.connections.selected = Some(connection_id.to_owned());
            if self.connections.row_status(connection_id) == LinkStatus::Connected {
                // 已连接时“打开”就是回到工作台：资源管理器展开并定位到这条连接，
                // 而不是停在连接管理页原地不动。
                let node = crate::catalog::hierarchy::connection_node_id(connection_id);
                self.nav.expand_reserved(&node);
                self.nav.set_focus(&node);
                self.return_to_work();
                self.shell.page = AppPage::Workspace;
                self.show_object_tree();
                return true;
            }
            self.shell.page = AppPage::Connections;
            return true;
        }
        if let Some(engine) = id.strip_prefix("conn-filter-engine:") {
            self.connections.filter_engine = if engine.is_empty() { None } else { crate::connections::model::Engine::parse(engine).ok() };
            self.conn_filter_menu = None;
            return true;
        }
        if let Some(env) = id.strip_prefix("conn-filter-env:") {
            self.connections.filter_env = env.to_owned();
            self.conn_filter_menu = None;
            return true;
        }
        if let Some(connection) = id.strip_prefix("conn-detail-show:") {
            self.connections.selected = Some(connection.to_owned());
            self.conn_detail_open = true;
            return true;
        }
        if id == "exchange-object" {
            // 对象菜单里的导入导出以被选中的对象为准：先把这个对象打开成表数据，
            // 抽屉只在实际来源与所选对象一致时打开，避免导出别一张表。
            let Some(target) = self.object_target() else {
                self.notice_key = Some("shell.tabs.needObject");
                self.notice_detail.clear();
                return true;
            };
            if !target.is_relational() {
                // 文档集合没有表格导入导出；说明原因，不改当前工作项。
                self.notice_key = Some("catalog.tree.relationalOnly");
                self.notice_detail = target.name.clone();
                return true;
            }
            let spec = target.spec();
            // 按对象身份判断活动页签是不是这个对象：连接名/环境只是展示段。
            let already = self
                .active_tab()
                .is_some_and(|tab| tab.kind == WorkItemKind::Table && same_item_identity(WorkItemKind::Table, tab.spec.as_deref(), &spec));
            if !already {
                self.open_item(WorkItemKind::Table, spec.clone());
            }
            let active_same = self
                .active_tab()
                .is_some_and(|tab| tab.kind == WorkItemKind::Table && same_item_identity(WorkItemKind::Table, tab.spec.as_deref(), &spec));
            if active_same {
                self.exchange_open = true;
            }
            return true;
        }
        if id.starts_with("exchange-") {
            return true;
        }
        if id.starts_with("compare-") {
            self.shell.page = AppPage::Compare;
            return true;
        }
        if id == "open-diagram" {
            self.open_diagram_from_object();
            return true;
        }
        if let Some(spec) = id.strip_prefix("open-diagram:") {
            self.diagram_spec = Some(spec.to_owned());
            self.shell.page = AppPage::Diagram;
            return true;
        }
        if id.starts_with("diagram-") {
            self.shell.page = AppPage::Diagram;
            return true;
        }
        if let Some(engine) = id.strip_prefix("conn-engine:") {
            if let Ok(engine) = Engine::parse(engine) {
                self.shell.page = AppPage::Connections;
                self.open_connection_modal(Some(engine), FocusTarget::Connections, None, id);
            }
            return true;
        }
        if let Some(conn_id) = id.strip_prefix("connection-edit:") {
            self.connections.selected = Some(conn_id.to_owned());
            let origin = if self.shell.page == AppPage::Connections { FocusTarget::Connections } else { FocusTarget::Sidebar };
            self.edit_connection(conn_id, false, origin, None, id);
            return true;
        }
        if let Some(conn_id) = id.strip_prefix("connection-query:") {
            self.connections.selected = Some(conn_id.to_owned());
            self.conn_command("conn-new-query");
            return true;
        }
        if let Some(group_id) = id.strip_prefix("conn-new-in-group:") {
            let origin = if self.shell.page == AppPage::Connections { FocusTarget::Connections } else { FocusTarget::Sidebar };
            self.open_connection_modal(Some(crate::adapters::registry::DEFAULT_ENGINE), origin, None, id);
            if self.group(group_id).is_some() {
                self.conn_modal.draft_group = Some(group_id.to_owned());
                self.conn_modal.initial_group = Some(group_id.to_owned());
            }
            return true;
        }
        match id {
            "activity-workspace" => {
                if self.shell.page == AppPage::Workspace {
                    self.shell.sidebar_open = !self.shell.sidebar_open;
                    self.shell.focus = FocusTarget::Sidebar;
                } else {
                    // 回到工作台就是回到当前工作项：页面、工具与焦点都还原，
                    // 不重建草稿、暂存、选择与滚动。
                    self.return_to_work();
                }
            }
            "back-workspace" => {
                self.return_to_work();
            }
            "collapse-tree" => {
                self.nav.collapse_all();
            }
            "activity-connections" => {
                let _ = self.shell.dispatch("connections");
            }
            "activity-history" => {
                let _ = self.shell.dispatch("history");
                self.refresh_history_on_entry();
            }
            "activity-settings" => {
                let _ = self.shell.dispatch("settings");
            }
            "conn-edit" | "conn-duplicate" | "conn-new-launcher" | "conn-new-sidebar" | "conn-modal-close" | "conn-cancel"
            | "conn-escape" | "conn-discard" | "conn-discard-keep" | "conn-retry" | "conn-retry-dismiss" | "conn-new-query" => {
                self.conn_command(id);
            },
            "conn-delete" => {
                if self.connections.arm_delete() {
                    self.notice_key = Some("connections.deleteDialog.title");
                    self.notice_detail.clear();
                }
            }
            "conn-delete-confirm" => {
                self.connections.confirm_delete = false;
                if self.connections.selected.is_some() {
                    self.enqueue(PendingJob::DeleteConnection);
                }
            }
            "conn-delete-cancel" => {
                self.connections.confirm_delete = false;
                self.notice_key = Some("common.cancel");
                self.notice_detail.clear();
            }
            "conn-test" => {
                // 测试屏幕上的草稿：新建未保存的表单也能测，编辑已有连接时测的是改动后的字段。
                // 右键行"测试连接"时先把这一行载入同一个模态，绝不测配置库里的旧值。
                if self.connections.editor.is_none() || !self.conn_modal.open {
                    if let Some(selected) = self.connections.selected.clone() {
                        self.shell.page = AppPage::Connections;
                        self.edit_connection(&selected, false, FocusTarget::Connections, None, "conn-test");
                    }
                }
                if self.connections.editor.is_some() {
                    self.shell.page = AppPage::Connections;
                    self.connections.message_detail.clear();
                    self.notice_detail.clear();
                    // 字段本身不合法就不发请求：错误落在字段旁，不必等一次必然失败的探测。
                    self.connections.issues = self.connections.validate();
                    match self.connections.issues.first() {
                        Some(issue) => {
                            let issue_field_name = issue.field.clone();
                            self.connections.message_key = None;
                            self.connections.test_report = None;
                            self.notice_key = Some(issue.key);
                            // 错误写在字段旁：自动切到该字段所在分栏并把键盘落到该字段上。
                            self.conn_modal.sync_tab_for_issue(&issue_field_name);
                            self.conn_modal.focus_first_pending = true;
                        }
                        None => {
                            // 每次都拿到新代号：只有这一代的结果能收回指示，晚到的旧结果不行。
                            let generation = self.conn_modal.begin_test();
                            self.connections.expect_test(generation);
                            self.notice_key = self.connections.message_key;
                            self.enqueue(PendingJob::TestConnection);
                        }
                    }
                } else {
                    self.notice_key = Some("connections.editor.test.button");
                }
            }
            "conn-connect" | "conn-open" => {
                if let Some(id) = self.connections.selected.clone() {
                    self.enqueue(PendingJob::OpenConnection(id));
                }
            }
            "conn-disconnect" => {
                if self.connections.selected.is_some() {
                    self.enqueue(PendingJob::Disconnect);
                }
            }
            "conn-save" | "conn-save-connect" => {
                // 普通保存只保存；"保存并连接"保存成功后再走一次按需连接。
                // 上一次保存还没回来：连按两次回车或连点两下不能把同一份新建草稿存成两条连接。
                if self.conn_modal.saving {
                    return true;
                }
                self.conn_modal.save_and_connect = id == "conn-save-connect";
                self.conn_modal.discard_armed = false;
                self.connections.issues = self.connections.validate();
                if self.connections.editor.is_some() && self.connections.issues.is_empty() {
                    self.notice_key = None;
                    self.notice_detail.clear();
                    self.connections.message_key = None;
                    self.connections.message_detail.clear();
                    self.conn_modal.saving = self.conn_modal.open;
                    self.enqueue(PendingJob::SaveConnection);
                } else if let Some(issue) = self.connections.issues.first() {
                    let issue_field_name = issue.field.clone();
                    self.notice_key = Some(issue.key);
                    self.notice_detail = issue_field_name.clone();
                    self.conn_modal.sync_tab_for_issue(&issue_field_name);
                    self.conn_modal.focus_first_pending = self.conn_modal.open;
                } else {
                    self.notice_key = Some("connections.editor.newTitle");
                }
            }
            "conn-refresh" => {
                self.connections.list_failure = None;
                self.enqueue(PendingJob::RefreshConnections);
            }
            "conn-export" => {
                if self.export_path.is_some() {
                    self.enqueue(PendingJob::ExportConnections);
                } else {
                    self.notice_key = Some("connections.page.exportButton");
                }
            }
            "conn-unlock-import" => {
                if self.bundle_unlock.is_some() && self.import_path.is_some() && !self.bundle_passphrase.trim().is_empty() {
                    self.bundle_unlock = None;
                    self.enqueue(PendingJob::ImportConnections);
                }
            }
            "conn-cancel-unlock" => {
                self.bundle_unlock = None;
                self.import_path = None;
                self.bundle_passphrase.clear();
            }
            "conn-import" => {
                if self.import_path.is_some() {
                    self.enqueue(PendingJob::ImportConnections);
                } else {
                    self.notice_key = Some("connections.page.importRillSql");
                }
            }
            "conn-apply-url" => {
                // 解析失败落在连接串字段下面：错误和出错的输入框在一起，而不是跑到状态栏。
                self.connections.clear_issue("url");
                match self.connections.apply_url(&self.url_buffer) {
                    Ok(()) => self.note_url_applied(),
                    Err(key) => {
                        self.conn_modal.url_applied = false;
                        self.connections.issues.push(crate::app::views::connections::FieldIssue::new("url", key));
                    }
                }
            }
            "conn-filter-engine" => {
                self.conn_filter_menu = if self.conn_filter_menu == Some(ConnFilterMenu::Engine) { None } else { Some(ConnFilterMenu::Engine) };
            }
            "conn-filter-env" => {
                self.conn_filter_menu = if self.conn_filter_menu == Some(ConnFilterMenu::Env) { None } else { Some(ConnFilterMenu::Env) };
            }
            "conn-filter-clear" => {
                self.connections.clear_list_filters();
                self.conn_filter_menu = None;
            }
            "explorer-clear-filter" => {
                self.clear_object_filter();
            }
            "palette-clear" => {
                self.palette_query.clear();
                self.palette_scope = PaletteScope::All;
                self.shell.palette_tables_only = false;
                self.palette_index = 0;
                self.clear_object_search(super::search::SearchSlotKind::Palette);
            }
            "conn-copy-address" => {
                if let Some(row) = self
                    .connections
                    .selected
                    .as_ref()
                    .and_then(|id| self.connections.rows.iter().find(|row| &row.saved.id == id))
                {
                    let address = match row.saved.file_path.as_deref() {
                        Some(path) if !path.is_empty() => path.to_owned(),
                        _ => {
                            let host = row.saved.host.clone().unwrap_or_default();
                            match row.saved.port {
                                Some(port) if !host.is_empty() => format!("{host}:{port}"),
                                _ => host,
                            }
                        }
                    };
                    if !address.is_empty() {
                        self.copied = address.clone();
                        self.clipboard_out = Some(address);
                        self.notice_key = Some("conn.page.copiedAddress");
                        self.notice_detail.clear();
                    }
                }
            }
            _ if PaletteScope::parse(id).is_some() => {
                if let Some(scope) = PaletteScope::parse(id) {
                    self.set_palette_scope(scope);
                }
            }
            "conn-ssh-toggle" => {
                self.connections.toggle_ssh();
                self.conn_touched();
            }
            "conn-tab-general" => {
                self.conn_modal.tab = super::conn_modal::ModalTab::General;
            }
            "conn-tab-ssh" => {
                self.conn_modal.tab = super::conn_modal::ModalTab::Ssh;
            }
            "conn-tab-tls" => {
                self.conn_modal.tab = super::conn_modal::ModalTab::Tls;
            }
            "conn-url-toggle" => {
                self.conn_modal.url_open = !self.conn_modal.url_open;
            }
            "conn-layout-board" => {
                self.conn_board_cards = true;
                self.launcher_reveal = true;
            }
            "conn-detail-toggle" => {
                self.conn_detail_open = !self.conn_detail_open;
                self.launcher_reveal = true;
            }
            "conn-layout-list" => {
                self.conn_board_cards = false;
                self.launcher_reveal = true;
            }
            // 密码存不存进本机保险库：以前表单上没有这个选择，复制或导入的连接永远存不上密码。
            "conn-save-password-toggle" => {
                if let Some(draft) = self.connections.editor.as_mut() {
                    draft.save_password = !draft.save_password;
                }
                self.conn_touched();
            }
            // 安全选项的两种内部切换入口：键盘/测试按控件 id 走，界面上是同一组分段控件。
            "conn-ssh-auth" => {
                self.connections.cycle_ssh_auth();
                self.conn_touched();
            }
            "conn-ca-mode" => {
                self.connections.cycle_ca_mode();
                self.conn_touched();
            }
            "menu-object" => self.open_tree_menu(false),
            "menu-object-item" => self.open_tree_menu(true),
            "menu-grid" => self.open_grid_menu(),
            "menu-tab" => self.open_tab_menu(),
            "menu-editor" => self.open_editor_menu(),
            "menu-results" => self.open_results_menu(),
            "menu-connection" => self.open_connection_menu(),
            "menu-explorer-connection" => self.open_explorer_connection_menu(),
            "menu-history" => self.open_history_menu(),
            "update-install" => {
                let _ = self.request_update_download();
            }
            // 状态栏的新版本提示：打开设置里的更新卡片。
            "update-show" => {
                self.shell.page = AppPage::Settings;
                self.shell.focus = FocusTarget::Settings;
                self.settings_section = crate::app::views::settings::SettingsSection::Local;
            }
            "null-next" => self.settings.cycle_null(),
            "null-prev" => self.settings.cycle_null_step(-1),
            "timeout-cycle" => self.settings.cycle_timeout(),
            "timeout-prev" => self.settings.cycle_timeout_step(-1),
            "tx-default-auto" => self.settings.transaction_manual = false,
            "tx-default-manual" => self.settings.transaction_manual = true,
            "tx-adv-off" => self.settings.transaction_advanced = false,
            "tx-adv-on" => self.settings.transaction_advanced = true,
            "timeout-0" => self.settings.query_timeout_sec = 0,
            "timeout-15" => self.settings.query_timeout_sec = 15,
            "timeout-60" => self.settings.query_timeout_sec = 60,
            "null-NULL" | "null-empty" | "null-N" => self.settings.null_copy = id.trim_start_matches("null-").to_owned(),
            "empty-hint" | "empty-blank" => self.settings.empty_display = id.trim_start_matches("empty-").to_owned(),
            "hints-compact" | "hints-off" => self.settings.object_hints = id.trim_start_matches("hints-").to_owned(),
            "alias-on" => self.settings.completion_alias = true,
            "alias-off" => self.settings.completion_alias = false,
            "page-size-up" => self.settings.step_page_size(50),
            "page-size-down" => self.settings.step_page_size(-50),
            "preview-up" => self.settings.step_preview_kb(1),
            "preview-down" => self.settings.step_preview_kb(-1),
            "object-page-up" => self.settings.step_object_page(50),
            "object-page-down" => self.settings.step_object_page(-50),
            "object-page-200" => self.settings.set_object_page(200),
            "object-page-500" => self.settings.set_object_page(500),
            "object-page-1000" => self.settings.set_object_page(1000),
            "object-page-2000" => self.settings.set_object_page(2000),
            "tree-open-data"
            | "tree-copy-name"
            | "tree-select-sql"
            | "tree-insert-object"
            | "tree-insert-select"
            | "tree-insert-column"
            | "tree-copy-column"
            | "tree-new-query"
            | "tree-view-ddl"
            | "tree-copy-ddl"
            | "tree-refresh-node"
            | "tree-template-insert"
            | "tree-template-update"
            | "tree-template-delete"
            | "tree-drop-object"
            | "tree-truncate-table"
            | "tree-rename-table" => self.tree_action(id),
            "ddl-close" => self.ddl_view = None,
            "ddl-retry" => {
                if let Some(node_id) = self.ddl_view.as_ref().map(|view| view.node_id.clone()) {
                    self.open_definition(&node_id, false);
                }
            }
            "ddl-open-query" => {
                if let Some(view) = self.ddl_view.clone() {
                    if let Some(text) = view.text {
                        self.ddl_view = None;
                        self.open_bound_query(
                            text,
                            Some(view.object.connection_id),
                            Some(view.object.connection_name),
                            Some(view.object.database),
                            Some(view.object.engine.as_str().to_owned()),
                        );
                    }
                }
            }
            "ddl-copy" => {
                let text = self.ddl_view.as_ref().and_then(|view| view.text.clone());
                match text {
                    Some(text) => {
                        self.copied = text.clone();
                        self.clipboard_out = Some(text);
                        self.notice_key = Some("catalog.ddl.copied");
                        self.notice_detail.clear();
                    }
                    None => {
                        self.notice_key = Some("catalog.ddl.failed");
                        self.notice_detail.clear();
                    }
                }
            }
            "danger-cancel" => {
                // 取消或关闭只收起确认层，不发送任何语句。已经发出的收不回来：转到后台等结果。
                if let Some(prompt) = self.danger.take().filter(DangerPrompt::in_flight) {
                    self.notice_key = Some("catalog.danger.inBackground");
                    self.notice_detail = prompt.object.name.clone();
                    self.danger_background.push(prompt);
                }
                if matches!(self.focused_field, Some(DraftField::DangerConfirm | DraftField::DangerNewName)) {
                    self.focused_field = None;
                }
            }
            "danger-preview" => {
                if let Some(prompt) = self.danger.as_mut().filter(|prompt| !prompt.running) {
                    prompt.request_preview();
                }
            }
            "danger-execute" => {
                if let Some(prompt) = self.danger.as_mut() {
                    prompt.click_execute();
                }
            }
            "status-target" => self.focus_status_target(),
            "status-jobs" => {
                self.exchange_open = true;
            }
            "tree-create-table" => self.begin_create_table(),
            "history-save-preview" => self.save_history_preview(),
            "grid-copy-row" | "grid-copy-column" | "grid-filter-value" => {
                self.copied = id.to_owned();
                self.shell.focus = FocusTarget::Grid;
            }
            "tab-close-others" => {
                let target = self.tab_menu_target.take().or_else(|| self.active_tab.clone());
                self.close_others_of(target);
            }
            "tab-close-right" => {
                let target = self.tab_menu_target.take().or_else(|| self.active_tab.clone());
                self.close_right_of(target);
            }
            "tab-close-all" => {
                self.tab_menu_target = None;
                self.request_close_all();
            }
            "tab-close-unmodified" => {
                self.tab_menu_target = None;
                self.close_unmodified();
            }
            "tab-pin" => {
                let target = self.tab_menu_target.take().or_else(|| self.active_tab.clone());
                if let Some(id) = target {
                    let pinned = !self.is_pinned(&id);
                    self.set_pinned(&id, pinned);
                }
            }
            "tab-rename" => {
                let target = self.tab_menu_target.take().or_else(|| self.active_tab.clone());
                let _ = self.begin_tab_rename_for(target.as_deref());
            }
            "tab-rename-confirm" => {
                let _ = self.confirm_tab_rename();
            }
            "tab-rename-cancel" => self.tab_rename = None,
            "editor-clear" => self.clear_editor(),
            "history-load" => self.load_selected_history(),
            "history-copy" => self.copy_selected_sql(),
            "history-copy-preview" => {
                // 预览区“复制 SQL”始终取眼前这条，列表快捷键仍可按多选复制 TSV。
                if let Some(source) = self.history.selected_source().filter(|source| !source.sql.is_empty()) {
                    self.copied = source.sql.to_owned();
                    self.clipboard_out = Some(self.copied.clone());
                }
            }
            "history-detail" => self.history.preview_open = true,
            "history-preview-close" => self.history.preview_open = false,
            "history-filter-connection" => {
                self.history.filter_selected_connection();
                self.history_reveal = true;
            }
            "history-filter-reset" => {
                self.history.reset_filters();
                self.history_reveal = true;
            }
            id if id.starts_with("history-connection:") => {
                self.history.set_connection_filter(id["history-connection:".len()..].to_owned());
                self.history_reveal = true;
            }
            id if id.starts_with("history-status-") => {
                self.history.set_status_filter(&id["history-status-".len()..]);
                self.history_reveal = true;
            }
            "history-refresh" => self.enqueue(PendingJob::RefreshHistory),
            "history-save-named" => {
                if self.history.save_name.trim().is_empty() {
                    self.notice_key = Some("history.page.needName");
                    self.notice_detail.clear();
                } else if self.active_tab().is_some_and(|tab| tab.kind.is_query() && !tab.draft.trim().is_empty())
                    || self.history.selected_source().is_some_and(|source| !source.sql.trim().is_empty())
                {
                    self.enqueue(PendingJob::SaveNamed);
                } else {
                    self.notice_key = Some("history.savedPanel.needTab");
                    self.notice_detail.clear();
                }
            }
            "history-clear" => {
                if self.history.runs.is_empty() {
                    self.history.confirm_clear = false;
                    self.notice_key = Some("ui.history.empty");
                    self.notice_detail.clear();
                } else if !self.history.confirm_clear {
                    self.history.confirm_clear = true;
                    self.notice_key = Some("history.page.clearConfirm");
                    self.notice_detail.clear();
                } else {
                    self.history.confirm_clear = false;
                    self.enqueue(PendingJob::ClearHistory);
                }
            }
            "history-delete" => {
                if self.history.selected_run.is_some() {
                    self.enqueue(PendingJob::DeleteRun);
                } else {
                    self.notice_key = Some("ui.history.delete");
                    self.notice_detail.clear();
                }
            }
            "saved-delete" => {
                if self.history.confirm_delete {
                    self.history.confirm_delete = false;
                    if self.history.delete_target.is_some() {
                        self.enqueue(PendingJob::DeleteSaved);
                    }
                } else if self.history.selected_saved.is_none() {
                    self.notice_key = Some("ui.history.delete");
                    self.notice_detail.clear();
                } else {
                    // 确认层打开时把目标钉住：之后列表怎么变，删的都是用户看到的那一条。
                    self.history.delete_target = self.history.selected_saved.clone();
                    self.history.confirm_delete = true;
                    self.notice_key = Some("history.page.deleteSavedConfirm");
                    self.notice_detail.clear();
                }
            }
            "history-clear-cancel" => {
                self.history.confirm_clear = false;
                self.notice_key = None;
                self.notice_detail.clear();
            }
            "saved-delete-cancel" => {
                self.history.confirm_delete = false;
                self.history.delete_target = None;
                self.notice_key = None;
                self.notice_detail.clear();
            }
            "history-rename" => {
                if self.history.begin_rename() {
                    self.focused_field = Some(DraftField::RenameName);
                    self.notice_key = None;
                    self.notice_detail.clear();
                } else {
                    self.notice_key = Some("history.savedPanel.openNote");
                    self.notice_detail.clear();
                }
            }
            "history-rename-confirm" => {
                if self.history.rename_request().is_some() {
                    self.enqueue(PendingJob::RenameSaved);
                } else {
                    self.notice_key = Some("history.page.needName");
                    self.notice_detail.clear();
                }
            }
            "history-rename-cancel" => {
                self.history.cancel_rename();
                self.notice_key = None;
                self.notice_detail.clear();
            }
            "density-compact" | "density-standard" | "density-relaxed" => {
                self.settings.density = id.trim_start_matches("density-").to_owned();
                self.settings.apply_shell(&mut self.shell);
            }
            // 分区导航只切换右侧表单，不改任何设置值，也不触发写盘。
            _ if SettingsSection::parse(id).is_some() => {
                if let Some(section) = SettingsSection::parse(id) {
                    self.settings_section = section;
                }
            }
            "editor-theme-next" => {
                self.settings.cycle_editor_theme();
            }
            "locale-zh" => {
                self.settings.locale = "zh-CN".into();
                self.settings.apply_shell(&mut self.shell);
                self.relabel_query_tabs();
            }
            "locale-en" => {
                self.settings.locale = "en".into();
                self.settings.apply_shell(&mut self.shell);
                self.relabel_query_tabs();
            }
            "font-up" => self.settings.step_editor_font(1),
            "font-down" => self.settings.step_editor_font(-1),
            "editor-theme-prev" => self.settings.cycle_editor_theme_step(-1),
            _ if id.starts_with("editor-theme-set-") => {
                self.settings.editor_theme = crate::app::views::settings::normalize_editor_theme(id.trim_start_matches("editor-theme-set-")).to_owned();
            }
            "toggle-updates" => self.settings.toggle_updates(),
            // 手动检查不受“启动时自动检查”开关影响：用户点了就查。
            "check-updates" => {
                self.begin_manual_update_check();
            }
            "close-stay" => self.choose_stay(),
            "close-leave" => self.choose_leave(),
            "welcome-history" => {
                let _ = self.shell.dispatch("history");
                self.refresh_history_on_entry();
            }
            "welcome-tab-recent" => {
                self.welcome.work_tab = Some(WelcomeWorkTab::Recent);
            }
            "welcome-tab-saved" => {
                self.welcome.work_tab = Some(WelcomeWorkTab::Saved);
            }
            _ => return false,
        }
        true
    }

    fn tree_action(&mut self, id: &str) {
        // 对象动作只认完整目标：连接、库、模式、对象名一起来自同一行。
        // 右键菜单记住被点的那一行，键盘用焦点行；都不借上一张表。
        let menu_node = self.nav_menu_node.clone();
        let candidate = menu_node.clone().or_else(|| self.nav.focus().map(str::to_owned));
        if let Some(node_id) = candidate.as_deref().and_then(|node| self.tree_action_node(id, node)) {
            if let Some(command) = self.tree_action_command(id, &node_id) {
                let _ = self.nav_command(&command);
            }
            self.nav_menu_node = None;
            return;
        }
        if let Some(node_id) = menu_node {
            // 右键的那一行不支持这个动作：说明原因，绝不作用到别的对象。
            let name = self.nav.node(&node_id).map(|node| node.name.clone()).unwrap_or_default();
            self.nav_menu_node = None;
            self.notice_key = Some("catalog.tree.actionUnavailable");
            self.notice_detail = name;
            return;
        }
        match id {
            "tree-view-ddl" | "tree-copy-ddl" | "tree-refresh-node" | "tree-template-insert" | "tree-template-update"
            | "tree-template-delete" | "tree-drop-object" | "tree-truncate-table" | "tree-rename-table" => {
                // 这些动作只认树上的一行；没有合适的行就说明，不借当前工作项。
                self.notice_key = Some("catalog.tree.actionUnavailable");
                self.notice_detail = self.nav.focus_node().map(|node| node.name.clone()).unwrap_or_default();
            }
            "tree-copy-name" => match self.object_target() {
                Some(target) => {
                    let text = Self::qualified_name(&target);
                    self.copy_to_clipboard(text);
                }
                None => {
                    self.copied.clear();
                    self.notice_key = Some("shell.tabs.needObject");
                    self.notice_detail.clear();
                }
            },
            "tree-insert-object" | "tree-insert-select" | "tree-insert-column" | "tree-copy-column" => {
                self.notice_key = Some("shell.tabs.needObject");
                self.notice_detail.clear();
            }
            "tree-select-sql" => match self.object_target() {
                Some(target) => {
                    // 只写草稿并带上该对象的连接/库，不执行任何语句。
                    let sql = crate::query::assist::browse_sql(&target.engine, &target.schema, &target.name);
                    self.open_bound_query(
                        sql,
                        Some(target.connection_id.clone()),
                        Some(target.connection_name.clone()),
                        Some(target.database.clone()),
                        Some(target.engine.clone()),
                    );
                }
                None => {
                    self.notice_key = Some("shell.tabs.needObject");
                    self.notice_detail.clear();
                }
            },
            "tree-open-data" => {
                self.notice_key = Some("catalog.tree.openData");
                if let Some(spec) = self.object_spec.clone() {
                    self.open_item(WorkItemKind::Table, spec);
                }
            }
            _ => {}
        }
    }

    /// 这一行是否支持这个对象动作；不支持就返回 None，绝不借别的目标。
    fn tree_action_node(&self, id: &str, node_id: &str) -> Option<String> {
        let node = self.nav.node(node_id)?;
        let supported = match id {
            "tree-open-data" | "tree-insert-object" | "tree-insert-select" | "tree-select-sql" => {
                node.kind.is_object() && !node.stale
            }
            "tree-copy-column" | "tree-insert-column" => matches!(node.kind, NavKind::Column | NavKind::Index),
            "tree-copy-name" => {
                !node.stale && matches!(node.kind, NavKind::Object | NavKind::Database | NavKind::Schema)
            }
            "tree-new-query" => !node.connection_id.is_empty() && !node.stale,
            "tree-view-ddl" | "tree-copy-ddl" => node.object().is_some_and(|object| {
                node.kind == NavKind::Object
                    && !node.stale
                    && object.engine.is_relational()
                    && crate::catalog::definition::ddl_available(object.engine, object.kind)
            }),
            "tree-refresh-node" => matches!(
                node.kind,
                NavKind::Connection | NavKind::Database | NavKind::Schema | NavKind::Group | NavKind::Keyspace
            ),
            "tree-template-insert" | "tree-template-update" | "tree-template-delete" => node.object().is_some_and(|object| {
                node.kind == NavKind::Object && !node.stale && object.engine.is_relational() && object.opens_data()
            }),
            "tree-drop-object" | "tree-truncate-table" | "tree-rename-table" => node.object().is_some_and(|object| {
                node.kind == NavKind::Object
                    && !node.stale
                    && object.engine.is_relational()
                    && DangerKind::from_menu(id, object.kind).is_some()
            }),
            _ => false,
        };
        supported.then(|| node_id.to_owned())
    }

    /// 把菜单动作换成绑定这一行的导航命令。
    fn tree_action_command(&mut self, id: &str, node_id: &str) -> Option<String> {
        match id {
            "tree-open-data" => Some(format!("nav-open-data:{node_id}")),
            "tree-copy-name" => Some(format!("nav-copy-name:{node_id}")),
            "tree-copy-column" => Some(format!("nav-copy-column:{node_id}")),
            "tree-insert-object" => Some(format!("nav-insert-object:{node_id}")),
            "tree-insert-select" => Some(format!("nav-insert-select:{node_id}")),
            "tree-insert-column" => {
                let column = self.nav.node(node_id).map(|node| node.name.clone()).unwrap_or_default();
                let object = self
                    .nav
                    .node(node_id)
                    .and_then(|node| node.parent.as_deref())
                    .and_then(|group| self.nav.node(group))
                    .and_then(|group| group.parent.clone())
                    .unwrap_or_default();
                Some(format!("nav-insert-column:{object}\u{1}{column}"))
            }
            "tree-select-sql" => Some(format!("nav-select-sql:{node_id}")),
            "tree-new-query" => Some(format!("nav-new-query:{node_id}")),
            "tree-view-ddl" => Some(format!("nav-view-ddl:{node_id}")),
            "tree-copy-ddl" => Some(format!("nav-copy-ddl:{node_id}")),
            "tree-refresh-node" => Some(format!("nav-refresh-node:{node_id}")),
            "tree-template-insert" => Some(format!("nav-insert-template:insert:{node_id}")),
            "tree-template-update" => Some(format!("nav-insert-template:update:{node_id}")),
            "tree-template-delete" => Some(format!("nav-insert-template:delete:{node_id}")),
            "tree-drop-object" | "tree-truncate-table" | "tree-rename-table" => Some(format!("nav-danger:{id}:{node_id}")),
            _ => None,
        }
    }

    /// 复制用的限定名：模式与对象名，忽略展示用的连接名。
    fn qualified_name(target: &ObjectTarget) -> String {
        if target.schema.is_empty() {
            target.name.clone()
        } else {
            format!("{}.{}", target.schema, target.name)
        }
    }

    fn open_diagram_from_object(&mut self) {
        let Some(target) = self.object_target().or_else(|| self.nav_scope_target()) else {
            self.shell.page = AppPage::Diagram;
            self.diagram_spec = None;
            return;
        };
        if !target.is_relational() {
            self.notice_key = Some("diagram.unsupported");
            self.notice_detail.clear();
            return;
        }
        if let Some(spec) = crate::app::views::diagram::spec_from_object(&target.spec()) {
            self.nav_menu_node = None;
            self.diagram_spec = Some(spec);
            self.shell.page = AppPage::Diagram;
        }
    }

    /// 进入历史页时重读一次本机历史库：刚执行完的语句要能马上看到，不必再点“刷新”。
    /// 只读本机库，不连业务库；已经在排队时不重复排。
    pub(super) fn refresh_history_on_entry(&mut self) {
        if !self.pending.iter().any(|job| matches!(job, PendingJob::RefreshHistory)) {
            self.enqueue(PendingJob::RefreshHistory);
        }
    }

    pub(super) fn queue_profile_preview(&mut self, format: super::conn_import::ProfileFormat, path: std::path::PathBuf) {
        self.profile_import = super::conn_import::ImportState::Loading;
        self.enqueue(PendingJob::ReadProfiles(format, path));
    }

    fn profile_import_action(&mut self, id: &str) -> bool {
        use super::conn_import::ImportState;
        match id {
            "profile-import-close" => {
                if !matches!(self.profile_import, ImportState::Saving | ImportState::Picking) {
                    self.profile_import = ImportState::Idle;
                }
            }
            "profile-import-confirm" => {
                if matches!(self.profile_import, ImportState::Preview(_)) {
                    let ImportState::Preview(preview) = std::mem::replace(&mut self.profile_import, ImportState::Saving) else {
                        unreachable!("profile preview just checked")
                    };
                    self.enqueue(PendingJob::SaveProfiles(Box::new(preview)));
                }
            }
            action => {
                let Some((command, index)) = action.split_once(':') else { return false; };
                let Ok(index) = index.parse::<usize>() else { return false; };
                if let ImportState::Preview(preview) = &mut self.profile_import {
                    if let Some(row) = preview.rows.get_mut(index) {
                        match command {
                            "profile-import-toggle" if row.eligible() => row.checked = !row.checked,
                            "profile-import-edit" if row.draft.is_some() && row.source.blockers.is_empty() => {
                                preview.editing = (preview.editing != Some(index)).then_some(index);
                            }
                            _ => (),
                        }
                    }
                }
            }
        }
        true
    }

    pub(super) fn enqueue(&mut self, job: PendingJob) {
        // 读历史是本机库的一次异步读取：排队即进入读取态，读到结果或失败才离开。
        if matches!(&job, PendingJob::RefreshHistory) {
            self.history.begin_load();
        }
        // 安全卡片自动发起的保险库加载不算在途工作：它和更新卡片同在“本地”分区，
        // 等钥匙串授权时不能挡住安装更新或关闭窗口。
        if !matches!(&job, PendingJob::LoadVault) {
            self.running_jobs = self.running_jobs.saturating_add(1);
        }
        self.pending.push_back(job);
    }

    pub fn take_pending(&mut self) -> Option<PendingJob> {
        self.pending.pop_front()
    }

    pub fn drain_pending(&mut self) -> Vec<PendingJob> {
        self.pending.drain(..).collect()
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn finish_job(&mut self) {
        self.running_jobs = self.running_jobs.saturating_sub(1);
    }

    pub fn prepare_list_token(&mut self, tasks: &TaskBoard) -> TaskToken {
        self.connections.begin(tasks)
    }

    pub fn begin_owner(&self, tasks: &TaskBoard, owner: &str) -> TaskToken {
        tasks.supersede(owner);
        tasks.begin(owner)
    }

    // ------------------------------------------------------------ 连接模态与按需连接

    pub fn connection_modal_open(&self) -> bool {
        self.conn_modal.open
    }

    /// 连接模态打开时，全局快捷键不能在背景里改工作区：只放行关闭窗口。
    /// 模态自己的 Esc/Tab/回车由外壳的按键处理与 focus trap 负责，不经过这里。
    pub fn action_blocked_by_modal(&self, id: &str) -> bool {
        self.conn_modal.open && id != "quit-window"
    }

    /// 打开新建连接模态。启动台、命令搜索、对象树空态和快捷键都到这一处，
    /// 因此"新建连接"只有一份草稿与一个编辑面。
    pub fn open_connection_modal(&mut self, engine: Option<Engine>, origin: FocusTarget, control: Option<ModalControl>, trigger: &str) {
        // 重新开表单就是新一次输入：上一次“保存并连接”留下的机密不再复用。
        self.pending_open_secrets = None;
        self.connections.start_new(engine.unwrap_or(crate::adapters::registry::DEFAULT_ENGINE));
        self.connections.issues.clear();
        self.focused_field = Some(DraftField::Name);
        // 上一次粘贴的连接串（可能带密码）不该出现在下一张表单里。
        self.url_buffer.clear();
        self.conn_modal.open_from(origin, control, trigger);
        self.conn_modal.baseline = draft_fingerprint(&self.connections.editor, &self.connections.secrets);
    }

    /// 表单里有没有未保存的修改：和打开那一刻比。新建表单只选了类型/环境不算。
    pub fn conn_dirty(&self) -> bool {
        let Some(draft) = self.connections.editor.as_ref() else { return false };
        if !self.conn_modal.open {
            return false;
        }
        if self.conn_modal.draft_group != self.conn_modal.initial_group {
            return true;
        }
        if draft_fingerprint(&self.connections.editor, &self.connections.secrets) == self.conn_modal.baseline {
            return false;
        }
        !draft_is_untouched(draft, &self.connections.secrets)
    }

    /// 表单内容被改动：收起“放弃修改？”的确认和上一次测试/保存的结论。
    pub fn conn_touched(&mut self) {
        self.conn_modal.discard_armed = false;
        self.connections.draft_touched();
    }

    /// 连接串解析成功：在连接串下面就地说明，状态栏那条在模态背后看不清。
    fn note_url_applied(&mut self) {
        self.conn_touched();
        self.conn_modal.url_applied = true;
        self.notice_key = Some("ui.conn.urlApplied");
        self.notice_detail.clear();
    }

    /// 复制出来的连接叫什么：“名称 副本”，已经有了就编号，列表里不出现两条同名连接。
    fn duplicate_name(&self, source: &str) -> String {
        let base = i18n::fill(&self.text("ui.conn.copyName"), &[("name", source.trim())]);
        let taken = |name: &str| self.connections.rows.iter().any(|row| row.saved.name == name);
        if !taken(&base) {
            return base;
        }
        (2..).map(|n| format!("{base} {n}")).find(|name| !taken(name)).unwrap_or(base)
    }

    /// 编辑（或复制）一行配置：草稿来自这一行，屏幕上的改动不影响已保存配置直到保存成功。
    pub fn edit_connection(&mut self, id: &str, duplicate: bool, origin: FocusTarget, control: Option<ModalControl>, trigger: &str) -> bool {
        self.pending_open_secrets = None;
        self.connections.selected = Some(id.to_owned());
        if duplicate {
            let source = self.connections.rows.iter().find(|row| row.saved.id == id).map(|row| row.saved.name.clone());
            self.connections.duplicate_selected();
            if let Some(source) = source {
                let name = self.duplicate_name(&source);
                if let Some(draft) = self.connections.editor.as_mut() {
                    draft.name = name;
                }
            }
        } else {
            self.connections.edit_selected();
        }
        if self.connections.editor.is_none() {
            return false;
        }
        self.connections.issues = self.connections.validate();
        self.connections.message_key = None;
        self.connections.message_detail.clear();
        self.focused_field = Some(DraftField::Name);
        self.url_buffer.clear();
        let current_group = self.group_of(id).map(str::to_owned);
        self.conn_modal.open_from(origin, control, trigger);
        self.conn_modal.draft_group = current_group.clone();
        self.conn_modal.initial_group = current_group;
        // 没动过的副本关掉不用问：再复制一次就是同一份。
        self.conn_modal.baseline = draft_fingerprint(&self.connections.editor, &self.connections.secrets);
        true
    }

    /// 关闭模态：不保存、不改已保存配置，草稿与本次机密一起丢掉。返回还焦目标。
    pub fn close_connection_modal(&mut self) -> Option<(FocusTarget, Option<ModalControl>)> {
        let restored = self.conn_modal.close()?;
        self.connections.editor = None;
        self.connections.editor_network_stash = None;
        self.connections.editor_file_stash = None;
        self.connections.secrets = Secrets::default();
        self.connections.issues.clear();
        self.connections.message_key = None;
        self.connections.message_detail.clear();
        self.connections.test_report = None;
        self.url_buffer.clear();
        self.connections.confirm_delete = false;
        self.shell.focus = restored.0;
        Some(restored)
    }

    fn conn_command(&mut self, id: &str) {
        match id {
            "conn-edit" | "conn-duplicate" => {
                let duplicate = id == "conn-duplicate";
                let origin = if self.shell.page == AppPage::Connections { FocusTarget::Connections } else { FocusTarget::Sidebar };
                if let Some(selected) = self.connections.selected.clone() {
                    self.shell.page = AppPage::Connections;
                    self.edit_connection(&selected, duplicate, origin, None, id);
                }
            }
            "conn-new-launcher" => {
                self.shell.page = AppPage::Connections;
                self.open_connection_modal(Some(crate::adapters::registry::DEFAULT_ENGINE), FocusTarget::Connections, Some(ModalControl::LauncherNew), id);
            }
            "conn-new-sidebar" => {
                self.open_connection_modal(Some(crate::adapters::registry::DEFAULT_ENGINE), FocusTarget::Sidebar, Some(ModalControl::SidebarNew), id);
            }
            "conn-cancel" | "conn-modal-close" | "conn-escape" => {
                if self.conn_modal.discard_armed {
                    // 确认条已经在问了：再按一次 Esc 是“算了，继续编辑”；取消/关闭按钮不替用户作答。
                    if id == "conn-escape" {
                        self.conn_modal.discard_armed = false;
                        // 确认条收起，它的按钮不在了：键盘回到表单里。
                        self.conn_modal.focus_first_pending = true;
                    }
                } else if self.conn_modal.saving {
                    // 保存已经发出：结果回来会自己关闭（或留下失败原因），这一下不抢着关。
                } else if self.conn_dirty() {
                    // 填了一半的表单不因为一次 Esc 就没了：先问一句。
                    self.conn_modal.discard_armed = true;
                    self.conn_modal.focus_discard_pending = true;
                } else {
                    let _ = self.close_connection_modal();
                }
            }
            "conn-discard" => {
                let _ = self.close_connection_modal();
            }
            "conn-discard-keep" => {
                self.conn_modal.discard_armed = false;
                self.conn_modal.focus_first_pending = true;
            }
            "conn-retry" => {
                let _ = self.retry_pending_connect();
            }
            "conn-retry-dismiss" => {
                // 关掉失败提示：不再重试这次连接，失败原因仍留在连接行上可查。
                self.connect_retry = None;
            }
            "conn-new-query" => {
                let Some(id) = self.connections.selected.clone() else { return };
                if let Some(row) = self.connections.rows.iter().find(|row| row.saved.id == id) {
                    let name = row.saved.name.clone();
                    let engine = row.saved.engine.as_str().to_owned();
                    let database = self.default_query_database(&row.saved);
                    self.open_bound_query(String::new(), Some(id.clone()), Some(name), database, Some(engine));
                }
                // 查询草稿马上就能写；连接在后台建立，失败时重试仍回到这条连接。
                self.queue_connect(ConnectIntent::new(id, ConnectAction::ConnectOnly, None));
            }
            _ => {}
        }
    }

    /// 左侧对象的焦点/选中换成规格，供连接成功后重放动作。
    fn intent_spec(&self) -> Option<String> {
        self.object_spec.clone().or_else(|| self.active_scope().map(|target| target.spec()))
    }

    /// 这条命令是否要"先有连接"。返回待续接动作；None 表示照常执行。
    pub fn on_demand_intent(&self, id: &str) -> Option<ConnectIntent> {
        if let Some(intent) = self.shortcut_intent(id) {
            return Some(intent);
        }
        if let Some(rest) = id.strip_prefix("connection:") {
            let connection = rest.split('|').next().unwrap_or(rest);
            if self.connections.rows.iter().any(|row| row.saved.id == connection) {
                // 连接行双击/命令搜索选中：连上后进入工作区，而不是停在启动台。
                return Some(ConnectIntent::new(connection, ConnectAction::OpenWorkspace, None));
            }
            return None;
        }
        // 快速打开选中连接/库：先建连，再把这次定位命令重放一次。
        if let Some(rest) = id.strip_prefix("palette-connection:") {
            if self.connections.rows.iter().any(|row| row.saved.id == rest) {
                return Some(ConnectIntent::new(rest, ConnectAction::Run, None).with_replay(id));
            }
            return None;
        }
        if let Some(rest) = id.strip_prefix("palette-database:") {
            let connection = rest.split_once('|').map(|(connection, _)| connection).unwrap_or(rest);
            if self.connections.rows.iter().any(|row| row.saved.id == connection) {
                return Some(ConnectIntent::new(connection, ConnectAction::Run, None).with_replay(id));
            }
            return None;
        }
        // 快速打开选中表/视图：目录是这次会话读到的，但那条连接可能刚断开或还没打开。
        // 先按需建连，连上后按排队时记下的对象打开数据，不重新读当前焦点。
        if id == "switch-to-structure" || id == "switch-to-data" {
            let spec = self.active_tab().and_then(|tab| tab.spec.clone()).or_else(|| self.object_spec.clone())?;
            let target = ObjectTarget::parse(&spec)?;
            let action = if id == "switch-to-structure" { ConnectAction::OpenStructure } else { ConnectAction::OpenData };
            return Some(ConnectIntent::new(target.connection_id, action, Some(spec)));
        }
        if let Some(spec) = id.strip_prefix("open-table:") {
            let target = ObjectTarget::parse(spec)?;
            return Some(ConnectIntent::new(target.connection_id, ConnectAction::OpenData, Some(spec.to_owned())));
        }
        // 执行查询：活动查询项绑定的连接还没打开时，先连上再重放这次执行，
        // 而不是让查询页回答“这条连接还没有打开”（run-current/选区同一条路）。
        // 动作记在发起它的查询工作项名下：连接期间切了页签或关闭，也只回这一项。
        if crate::app::views::query::runs_query(id) {
            let tab = self.active_tab().filter(|tab| tab.kind.is_query())?;
            let connection = tab.connection_id.clone()?;
            if !self.connections.rows.iter().any(|row| row.saved.id == connection) {
                return None;
            }
            return Some(ConnectIntent::new(connection, ConnectAction::Run, None).with_replay(id).with_origin(tab.id.clone(), tab.epoch));
        }
        let action = match id {
            "tree-open-data" => ConnectAction::OpenData,
            "open-structure" => ConnectAction::OpenStructure,
            "tree-new-query" => ConnectAction::NewQuery,
            _ => return None,
        };
        let spec = self.intent_spec()?;
        let target = ObjectTarget::parse(&spec)?;
        Some(ConnectIntent::new(target.connection_id, action, Some(spec)))
    }

    /// 只有确实需要等待连接的命令才创建续接快照。
    pub(super) fn pending_on_demand(&self, id: &str) -> Option<ConnectIntent> {
        let intent = self.on_demand_intent(id)?;
        if self.connections.row_status(&intent.connection_id) == LinkStatus::Connected {
            return None;
        }
        // 没有载入这条连接时不知道它的真实状态：按原样执行，不凭空发一次连接。
        self.connections.rows.iter().any(|row| row.saved.id == intent.connection_id).then_some(intent)
    }

    #[cfg(test)]
    pub fn gate_on_demand(&mut self, id: &str) -> bool {
        let Some(intent) = self.pending_on_demand(id) else { return false };
        self.queue_connect(intent);
        true
    }

    /// 确保这条连接可用；连上后执行一次排队的动作。重复点击复用在途连接，不重复打开。
    pub fn queue_connect(&mut self, intent: ConnectIntent) {
        let id = intent.connection_id.clone();
        if !self.connect_intents.iter().any(|queued| queued == &intent) {
            self.connect_intents.push(intent);
        }
        // 新的连接流程以当前请求为准：同一连接上旧的失败动作（主重试与其余来源动作）一并作废，
        // 不能挂到之后的密码弹框或重试入口里被重放。
        self.clear_connect_retries(&id);
        self.connections.selected = Some(id.clone());
        let name = self
            .connections
            .rows
            .iter()
            .find(|row| row.saved.id == id)
            .map(|row| row.saved.name.clone())
            .unwrap_or_default();
        match self.connections.row_status(&id) {
            LinkStatus::Connected => return,
            LinkStatus::Connecting => {}
            _ => {
                self.connections.status.insert(id.clone(), LinkStatus::Connecting);
                let open = PendingJob::OpenConnection(id);
                if !self.pending.contains(&open) {
                    self.enqueue(open);
                }
            }
        }
        // 状态文字与指示点同时出现：颜色不是唯一的信息载体。
        self.notice_key = Some("ui.conn.connecting");
        self.notice_detail = name;
    }

    /// 清掉某条连接上挂着的失败动作：主重试与其它的来源动作都算。
    fn clear_connect_retries(&mut self, connection_id: &str) {
        if self.connect_retry.as_ref().is_some_and(|intent| intent.connection_id == connection_id) {
            self.connect_retry = None;
        }
        self.connect_retry_extra.retain(|intent| intent.connection_id != connection_id);
    }

    /// 丢掉某个工作项名下仍挂着的待连接/待执行/待重试动作（按 id+epoch 认领来源）。
    /// 用户改选了目标或把页签换成别的目标后，旧动作不再回写目标，也不再按旧意图重放。
    pub fn drop_pending_intents_for(&mut self, work_item: &str) {
        self.retain_pending_intents(work_item, |_| false);
    }

    /// 同一工作项再次请求连接某条连接：作废它名下与本次请求不同连接的旧动作；
    /// 同一连接上已排队的执行意图保留（重复点“连接”不能把等待中的执行请求一起丢掉）。
    pub fn drop_pending_intents_for_connect(&mut self, work_item: &str, connection_id: &str) {
        self.retain_pending_intents(work_item, |intent| {
            intent.connection_id == connection_id && intent.action == ConnectAction::Run
        });
    }

    /// 按工作项 id+epoch 认领来源并作废其名下动作；`keep` 为真的要留下的那些。
    fn retain_pending_intents(&mut self, work_item: &str, keep: impl Fn(&ConnectIntent) -> bool) {
        let Some(epoch) = self.tabs.iter().find(|tab| tab.id == work_item).map(|tab| tab.epoch) else { return };
        let owns = |intent: &ConnectIntent| {
            intent.origin.as_ref().is_some_and(|origin| origin.work_item == work_item && origin.epoch == epoch)
        };
        self.connect_intents.retain(|intent| !owns(intent) || keep(intent));
        self.connect_retry_extra.retain(|intent| !owns(intent) || keep(intent));
        if self.connect_retry.as_ref().is_some_and(|intent| owns(intent) && !keep(intent)) {
            self.connect_retry = None;
        }
    }

    /// 已连上的那些动作：调用方按顺序执行一次，并从队列里移除。
    pub fn take_ready_intents(&mut self) -> Vec<ConnectIntent> {
        let ready: Vec<ConnectIntent> = self
            .connect_intents
            .iter()
            .filter(|intent| self.connections.row_status(&intent.connection_id) == LinkStatus::Connected)
            .cloned()
            .collect();
        self.connect_intents.retain(|intent| self.connections.row_status(&intent.connection_id) != LinkStatus::Connected);
        ready
    }

    /// 连接失败：动作留到重试里，不丢用户想打开的对象。
    /// 同一连接上多个工作项挂着的动作各自保留来源，重试时按发起项逐个回送。
    pub fn fail_pending_intents(&mut self) {
        let failed: Vec<ConnectIntent> = self
            .connect_intents
            .iter()
            .filter(|intent| self.connections.row_status(&intent.connection_id) == LinkStatus::Failed)
            .cloned()
            .collect();
        self.connect_intents.retain(|intent| self.connections.row_status(&intent.connection_id) != LinkStatus::Failed);
        self.shortcuts_connect_failed(&failed);
        let Some((intent, rest)) = failed.split_first() else { return };
        self.notice_key = Some("connections.status.error");
        self.notice_detail = self
            .connections
            .rows
            .iter()
            .find(|row| row.saved.id == intent.connection_id)
            .map(|row| row.saved.name.clone())
            .unwrap_or_default();
        self.connect_retry = Some((*intent).clone());
        self.connect_retry_extra = rest.iter().filter(|other| other.connection_id == intent.connection_id).cloned().collect();
    }

    /// 资源管理器连接行重试/按需连接：有失败时挂起的原动作就原样重放（不降级成 Expand），
    /// 否则按默认的展开动作发起连接。
    pub fn retry_or_connect_row(&mut self, connection_id: &str) -> bool {
        self.connections.selected = Some(connection_id.to_owned());
        if self.connect_retry.as_ref().is_some_and(|intent| intent.connection_id == connection_id)
            || self.connect_retry_extra.iter().any(|intent| intent.connection_id == connection_id)
        {
            return self.retry_pending_connect();
        }
        self.queue_connect(super::conn_modal::ConnectIntent::new(
            connection_id.to_owned(),
            super::conn_modal::ConnectAction::Expand,
            None,
        ));
        true
    }

    /// 重试上一次失败的续接动作；同一连接上其他发起项的原动作一并保留。
    pub fn retry_pending_connect(&mut self) -> bool {
        let Some(connection) = self.connect_retry.as_ref().map(|intent| intent.connection_id.clone()) else { return false };
        let retries = self.take_connect_retries(&connection);
        for intent in retries {
            self.queue_connect(intent);
        }
        true
    }

    /// 取出某条连接上挂着的失败动作（主重试在前，其余按原顺序）；各动作各自保留来源工作项。
    fn take_connect_retries(&mut self, connection_id: &str) -> Vec<ConnectIntent> {
        let mut taken = Vec::new();
        if self.connect_retry.as_ref().is_some_and(|intent| intent.connection_id == connection_id) {
            if let Some(intent) = self.connect_retry.take() {
                taken.push(intent);
            }
        }
        let mut keep = Vec::new();
        for intent in self.connect_retry_extra.drain(..) {
            if intent.connection_id == connection_id {
                taken.push(intent);
            } else {
                keep.push(intent);
            }
        }
        self.connect_retry_extra = keep;
        taken
    }

    /// 工作项身份引用（id + epoch）：续接动作据此认回发起它的那一项。
    pub fn intent_origin(&self, work_item: &str) -> Option<IntentOrigin> {
        self.tabs
            .iter()
            .find(|tab| tab.id == work_item)
            .map(|tab| IntentOrigin { work_item: tab.id.clone(), epoch: tab.epoch })
    }

    /// 发起动作的工作项是否还在（id 可能被回收，按 epoch 核对）；没有来源的动作始终有效。
    pub fn origin_alive(&self, origin: &IntentOrigin) -> bool {
        self.tabs.iter().any(|tab| tab.id == origin.work_item && tab.epoch == origin.epoch)
    }

    pub fn intent_origin_alive(&self, intent: &ConnectIntent) -> bool {
        intent.origin.as_ref().is_none_or(|origin| self.origin_alive(origin))
    }

    /// 活动查询工作项正在等待连接的目标连接（只认发起项是当前工作项的，切页签不串台）。
    /// 只把“正在连接”算作待连接：失败后的重试由重试入口承担，取消或关闭后不再挂着。
    pub fn pending_target_connection(&self) -> Option<String> {
        let tab = self.active_tab()?;
        self.connect_intents
            .iter()
            .find(|intent| {
                intent.action == ConnectAction::ConnectOnly
                    && intent.origin.as_ref().is_some_and(|origin| origin.work_item == tab.id && origin.epoch == tab.epoch)
                    && self.connections.row_status(&intent.connection_id) == LinkStatus::Connecting
            })
            .map(|intent| intent.connection_id.clone())
    }

    /// 连接建好后把目标绑回发起它的查询工作项：只改这一项的目标（连接 + 默认库），
    /// 不给查询注入 schema，也不碰其他页签。发起项已关闭或 id 被复用时不绑定。
    pub fn bind_query_target_from_connection(&mut self, origin: &IntentOrigin, connection_id: &str) -> bool {
        let (name, engine, database) = {
            let Some(row) = self.connections.rows.iter().find(|row| row.saved.id == connection_id) else {
                return false;
            };
            (row.saved.name.clone(), row.saved.engine.as_str().to_owned(), self.default_query_database(&row.saved))
        };
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.id == origin.work_item && tab.epoch == origin.epoch && tab.kind.is_query())
        else {
            return false;
        };
        // 已经绑在同一条连接上时保留用户选的库：连接只补上“这条连接就绪”，不把库改回默认库。
        let keep_database = tab.connection_id.as_deref() == Some(connection_id)
            && tab.database.as_deref().is_some_and(|db| !db.is_empty());
        tab.connection_id = Some(connection_id.to_owned());
        tab.connection_name = Some(name);
        if !keep_database {
            tab.database = database;
        }
        tab.engine = Some(engine);
        true
    }

    /// 连接改名或环境标签变化后，刷新既有工作项的展示字段（连接名、环境、各类页签规格的展示段与标题）。
    /// 只改展示字段，不改身份段、草稿、结果或暂存，也不触发数据重读。
    pub fn refresh_connection_display(&mut self) {
        let rows: Vec<(String, String, String)> = self
            .connections
            .rows
            .iter()
            .map(|row| (row.saved.id.clone(), row.saved.name.clone(), row.saved.env.clone()))
            .collect();
        self.shortcuts_refresh_names();
        let lookup = |connection_id: &str| rows.iter().find(|(id, _, _)| id == connection_id).cloned();
        let mut display_changed = false;
        // 目录快照里的连接名同步刷新：对象树的展示名与路径在读取时按这份快照归一化，
        // 不改树节点结构，展开状态、按需读到的子节点与列/索引详情都保留。
        for (id, name, _env) in &rows {
            if let Some(source) = self.nav_source.iter_mut().find(|item| &item.id == id) {
                if source.name != *name {
                    source.name = name.clone();
                    display_changed = true;
                }
            }
        }
        let updates: Vec<(usize, String, String)> = self
            .tabs
            .iter()
            .enumerate()
            .filter_map(|(index, tab)| {
                let connection_id = tab.connection_id.clone()?;
                let (_, name, env) = lookup(&connection_id)?;
                Some((index, name, env))
            })
            .collect();
        let mut env_changed = false;
        for (index, name, env) in updates {
            let Some(kind) = self.tabs.get(index).map(|tab| tab.kind) else { continue };
            if matches!(kind, WorkItemKind::Table | WorkItemKind::Structure | WorkItemKind::Admin | WorkItemKind::Overview) {
                let old = self
                    .tabs
                    .get(index)
                    .and_then(|tab| tab.spec.as_deref())
                    .and_then(|spec| item_display(kind, spec))
                    .map(|(_, old)| old);
                if old.is_some_and(|old| old != env) {
                    env_changed = true;
                }
            }
            if self.refresh_tab_display(index, &name, &env) {
                display_changed = true;
            }
        }
        if env_changed {
            // 连接的环境标签本身变了（不是标签表变了）：视图据这个版本号重算已打开表数据页、
            // 结构页与 Redis 页的生产提示与输入确认，不等到下一次标签表变化。
            self.env_tags_revision = self.env_tags_revision.wrapping_add(1);
        }
        if let Some((_, name, env)) = self
            .object_spec
            .as_deref()
            .and_then(ObjectTarget::parse)
            .and_then(|target| lookup(&target.connection_id))
        {
            if let Some(updated) = self.object_spec.as_deref().and_then(|spec| refresh_display_fields(spec, &name, &env)) {
                self.object_spec = Some(updated);
                display_changed = true;
            }
        }
        // 活动工作项持有的规格副本跟着换展示段；身份没变，不重绑、不重读。
        if let Some(spec) = self.active_tab().and_then(|tab| tab.spec.clone()) {
            let changed = match self.tool {
                WorkTool::Table | WorkTool::Structure | WorkTool::Admin => {
                    let changed = self.table_spec.as_deref() != Some(spec.as_str());
                    self.table_spec = Some(spec);
                    changed
                }
                WorkTool::Redis => {
                    let changed = self.redis_spec.as_deref() != Some(spec.as_str());
                    self.redis_spec = Some(spec);
                    changed
                }
                WorkTool::Mongo => {
                    let changed = self.mongo_spec.as_deref() != Some(spec.as_str());
                    self.mongo_spec = Some(spec);
                    changed
                }
                WorkTool::Overview => {
                    let changed = self.overview_spec.as_deref() != Some(spec.as_str());
                    self.overview_spec = Some(spec);
                    changed
                }
                WorkTool::Query => false,
            };
            display_changed |= changed;
        }
        if display_changed {
            self.display_revision = self.display_revision.wrapping_add(1);
        }
    }

    /// 用最新连接名与环境刷新一个既有页签的展示段：只改规格里的展示字段、标题与页签的连接名，
    /// 不动身份段、草稿、结果与暂存。概览的读取状态按规格串做键，跟着改挂到新规格上。
    pub(super) fn refresh_tab_display(&mut self, index: usize, connection_name: &str, environment: &str) -> bool {
        let Some(tab) = self.tabs.get(index) else { return false };
        let (kind, old_spec) = (tab.kind, tab.spec.clone());
        let new_spec = old_spec
            .as_deref()
            .and_then(|spec| refresh_item_display(kind, spec, connection_name, environment));
        let mut changed = false;
        if let Some(new_spec) = new_spec.as_deref() {
            // 标题取自规格的页签跟着重算（连接名/环境变了，标题与规格不能各说各话）。
            let title = matches!(kind, WorkItemKind::Redis | WorkItemKind::Mongo | WorkItemKind::Overview)
                .then(|| self.item_title(kind, new_spec));
            if let Some(tab) = self.tabs.get_mut(index) {
                if let Some(title) = title {
                    tab.title = title;
                }
                tab.spec = Some(new_spec.to_owned());
            }
            if kind == WorkItemKind::Overview {
                self.rekey_overview_state(old_spec.as_deref().unwrap_or_default(), new_spec, connection_name, environment);
            }
            changed = true;
        }
        if !connection_name.is_empty() {
            if let Some(tab) = self.tabs.get_mut(index) {
                if tab.connection_name.as_deref() != Some(connection_name) {
                    tab.connection_name = Some(connection_name.to_owned());
                    changed = true;
                }
            }
        }
        changed
    }

    /// 概览的读取状态按规格串做键：展示段刷新后把同一份状态改挂到新键，
    /// 保留筛选、排序、选择与已读行；读取在途时重新排队一次，不卡在读取中。
    fn rekey_overview_state(&mut self, old_spec: &str, new_spec: &str, connection_name: &str, environment: &str) {
        let Some(mut state) = self.overviews.remove(old_spec) else { return };
        state.target.connection_name = connection_name.to_owned();
        state.target.environment = environment.to_owned();
        if state.load == crate::app::views::overview::OverviewLoad::Loading {
            state.reload();
        }
        self.overviews.insert(new_spec.to_owned(), state);
    }

    /// 模态里这一帧应该存在的全部 Tab 停靠点（真实 Tab 由 GPUI 的 focus trap 在容器内成环）。
    pub fn modal_stops(&self) -> Vec<super::conn_modal::ModalStop> {
        self.conn_modal.stops_for_with_groups(
            &self.connections,
            &super::conn_modal::env_ids(&self.env_tags),
            &super::conn_modal::group_ids(&self.groups),
        )
    }

    pub fn open_menu(&mut self, place: MenuPlace, target: MenuTarget) {
        if self.shell.palette_open || self.shell.help_open {
            self.shell.close_overlay();
        }
        // 只有对象树右键会设置 nav_menu_node；其它菜单先清掉上一轮的行。
        self.nav_menu_node = None;
        self.menu_return = self.shell.focus;
        self.menu = Some(OpenMenu::new(place, target));
        self.shell.focus = FocusTarget::Palette;
    }

    /// 对象树右键：菜单只属于被点的那一行，动作绑定这一行的身份。
    pub fn open_nav_menu(&mut self, node_id: &str) -> bool {
        let Some(node) = self.nav.node(node_id).cloned() else { return false };
        self.nav.set_focus(node_id);
        self.sync_object_spec_from_focus();
        let target = tree_menu_target(&node);
        let facts = Some(ObjectFacts {
            engine: node.engine,
            kind: node.object_kind.unwrap_or(crate::catalog::model::ObjectKind::Table),
        });
        // 在多选里的表上右键：菜单按多选数量给“对比表”；不在多选里的行按单表处理。
        let selected = if self.nav.is_selected(node_id) { self.nav.selection().len() } else { 0 };
        self.open_menu(MenuPlace::ObjectTree, target);
        let mut items = tree_menu_items_with_selection(target, facts, selected);
        if matches!(target, MenuTarget::Object | MenuTarget::DocumentObject) {
            // 固定紧跟在复制名称后面；库、分组、列与没有数据的对象不能固定。
            let pinned = nav::target_for(&node, "").is_some_and(|object| self.is_object_pinned(&object));
            let at = items.iter().position(|item| item.id == "tree-copy-name").map_or(items.len(), |index| index + 1);
            items.insert(at, super::menus::pin_item(pinned));
        }
        self.menu = Some(OpenMenu::with_items(MenuPlace::ObjectTree, items));
        self.nav_menu_node = Some(node_id.to_owned());
        true
    }

    /// 关系图里一张表的右键菜单：对象树里已有这张表就用同一册表级菜单（打开数据、结构、新建查询、
    /// DDL、模板、重命名/清空/删除等），否则给只读的那几项。末尾都加上关系图自己的动作。
    pub fn open_diagram_menu(&mut self, connection_id: &str, database: &str, schema: &str, table: &str) -> bool {
        use crate::catalog::model::ObjectKind;
        let node = [ObjectKind::Table, ObjectKind::View]
            .iter()
            .find_map(|kind| self.nav.object_by_key(connection_id, database, schema, table, *kind))
            .map(|node| node.id.clone());
        let opened = match node {
            Some(node) => self.open_nav_menu(&node),
            None => {
                self.open_menu(MenuPlace::ObjectTree, MenuTarget::Object);
                self.menu = Some(OpenMenu::with_items(MenuPlace::ObjectTree, super::menus::diagram_fallback_items(table)));
                true
            }
        };
        if let Some(menu) = self.menu.as_mut() {
            menu.items.extend(super::menus::diagram_extra_items(table));
        }
        opened
    }

    pub fn open_connection_menu(&mut self) {
        self.open_menu(MenuPlace::ConnectionRow, MenuTarget::Connection);
        let connected = self
            .connections
            .selected
            .as_deref()
            .is_some_and(|id| self.connections.row_status(id) == LinkStatus::Connected);
        if let Some(menu) = self.menu.as_mut() {
            if let Some(slot) = menu.items.iter_mut().find(|item| item.id == "conn-connect") {
                *slot = super::menus::connection_link_item(connected);
            }
        }
        self.append_move_to_group();
    }

    /// 资源管理器的连接行右键菜单：已连接的关系型库在连接行上直达刷新、建表、关系图、对比与管理页。
    pub fn open_explorer_connection_menu(&mut self) {
        let selected = self.connections.selected.clone();
        let connected = selected
            .as_deref()
            .is_some_and(|id| self.connections.row_status(id) == LinkStatus::Connected);
        let relational = selected
            .as_deref()
            .and_then(|id| self.connections.rows.iter().find(|row| row.saved.id == id))
            .is_some_and(|row| row.saved.engine.is_relational());
        self.open_menu(MenuPlace::ObjectTree, MenuTarget::Connection);
        self.menu = Some(OpenMenu::with_items(
            MenuPlace::ObjectTree,
            super::menus::explorer_connection_menu_items(connected, relational),
        ));
        if let Some(id) = selected.as_deref() {
            let root = crate::catalog::hierarchy::connection_node_id(id);
            if self.nav.node(&root).is_some() {
                self.nav.set_focus(&root);
                self.sync_object_spec_from_focus();
                self.nav_menu_node = Some(root);
            }
        }
        self.append_move_to_group();
    }

    pub fn has_connected(&self) -> bool {
        self.connections
            .rows
            .iter()
            .any(|row| self.connections.row_status(&row.saved.id) == LinkStatus::Connected)
    }

    /// 资源管理器连接行与上下文栏共用的连接界面状态派生。
    pub fn connection_ui_state(&self, id: &str) -> crate::app::views::connections::ConnectionUiState {
        self.connections.connection_ui_state(id)
    }

    /// 统一状态文案键：区分缺密码、认证失败、网络失败与只读等。
    pub fn connection_state_label_key(&self, id: &str) -> &'static str {
        self.connections.connection_state_label_key(id)
    }

    pub fn has_blocking_dialog(&self) -> bool {
        self.conn_modal.open
            || self.password_prompt.is_some()
            || self.connections.confirm_delete
            || self.group_delete.is_some()
            || self.close_prompt.is_some()
            || self.danger.is_some()
            || self.tag_manager.is_some()
            || self.snippets.pending_delete.is_some()
            || self.ddl_view.as_ref().is_some_and(|view| !view.copy_only)
    }

    /// 分组标题右键：菜单只属于被点的这一个分组。
    pub fn open_group_menu(&mut self, group_id: &str) -> bool {
        let Some(group) = self.group(group_id).cloned() else { return false };
        self.group_menu = Some(group.id.clone());
        self.open_menu(MenuPlace::ExplorerGroup, MenuTarget::Connection);
        self.menu = Some(OpenMenu::with_items(
            MenuPlace::ExplorerGroup,
            super::menus::group_menu_items(&group.id, group.collapsed),
        ));
        true
    }

    /// 连接菜单补一条“移动到分组”：目标写在命令里，条目 id 仍是稳定的 conn-move-group。
    fn append_move_to_group(&mut self) {
        let Some(connection) = self.connections.selected.clone() else { return };
        if !self.connections.rows.iter().any(|row| row.saved.id == connection) {
            return;
        }
        let current = self.group_of(&connection).map(str::to_owned);
        let entry = super::menus::move_to_group_branch(&connection, &self.groups, current.as_deref());
        let members = self.container_members(current.as_deref());
        let first = members.first() == Some(&connection);
        let last = members.last() == Some(&connection);
        let mut entries = super::menus::move_step_items(&connection, first, last);
        entries.push(entry);
        if let Some(menu) = self.menu.as_mut() {
            // 放在删除之前：删除始终是菜单最后一项。
            let at = menu.items.iter().position(|item| item.id == "conn-delete").unwrap_or(menu.items.len());
            for (offset, entry) in entries.into_iter().enumerate() {
                menu.items.insert(at + offset, entry);
            }
        }
    }

    pub fn open_history_menu(&mut self) {
        let target = if self.history.section == HistorySection::Saved { MenuTarget::Saved } else { MenuTarget::Run };
        self.open_menu(MenuPlace::HistoryEntry, target);
        // R13：历史列表的右键也带只读表的复制方式，按当前多选生成。
        if let Some(menu) = self.menu.as_mut() {
            menu.items.extend(super::menus::row_copy_items("history-copy-as"));
        }
    }

    /// 历史列表的多选与复制（R13）：普通单击、Shift 扩展、⌘ 切换，Shift+上下扩展，按方式复制。
    /// 都只改选中或写剪贴板，不载入、不执行、不删除。
    fn history_multi_command(&mut self, id: &str) -> bool {
        use crate::ui::read_table::RowPick;
        for (prefix, how) in [("history-pick:", RowPick::Replace), ("history-pick-extend:", RowPick::Extend), ("history-pick-toggle:", RowPick::Toggle)] {
            if let Some(row) = id.strip_prefix(prefix) {
                self.history.pick(row, how);
                return true;
            }
        }
        match id {
            "history-extend-next" => self.history.extend_selection(1),
            "history-extend-prev" => self.history.extend_selection(-1),
            _ => {
                let Some(kind) = id.strip_prefix("history-copy-as:") else { return false };
                let Some(kind) = super::menus::parse_row_copy_kind(kind) else { return true };
                let text = self.history.copy_text(|key| self.text(key), Some(kind)).unwrap_or_default();
                self.copied = text.clone();
                if !text.is_empty() {
                    self.clipboard_out = Some(text);
                }
            }
        }
        true
    }

    /// 启动页“最近执行”行右键：菜单绑定这一条执行记录。
    pub fn open_welcome_run_menu(&mut self, run_id: &str) -> bool {
        if !self.history.runs.iter().any(|entry| entry.id == run_id) {
            return false;
        }
        self.history.section = HistorySection::Runs;
        self.history.selected_run = Some(run_id.to_owned());
        self.open_menu(MenuPlace::HistoryEntry, MenuTarget::Run);
        self.menu = Some(OpenMenu::with_items(MenuPlace::HistoryEntry, super::menus::welcome_run_items()));
        true
    }

    /// 启动页最近执行菜单的四个动作，都作用于 history.selected_run 这一条。
    fn welcome_run_command(&mut self, id: &str) -> bool {
        self.history.section = HistorySection::Runs;
        match id {
            "welcome-run-open" => self.load_selected_history(),
            "welcome-run-copy" => {
                // 复制的是这条记录的完整 SQL，与当前活动编辑器无关。
                let sql = self.history.selected_run_entry().map(|entry| entry.sql.clone()).unwrap_or_default();
                self.copied = sql.clone();
                if !sql.is_empty() {
                    self.clipboard_out = Some(sql);
                }
            }
            "welcome-run-history" => {
                let run = self.history.selected_run.clone();
                let _ = self.dispatch("history");
                self.shell.page = AppPage::History;
                // 筛选可能把这一条藏起来：清掉筛选，选中并打开预览。
                self.history.reset_filters();
                self.history.selected_run = run;
                self.history.preview_open = true;
            }
            "welcome-run-again" => {
                let Some(plan) = self.history.plan_run(&self.known_ids()) else { return true };
                // 保守判定：只有每条语句都明显只读时才自动重放，其余一律按写入只载入。
                let write = !crate::query::split::is_clearly_read_only(&plan.engine, &plan.sql);
                let bound = !plan.needs_target;
                self.apply_load(plan);
                if write {
                    // 写入语句不直接重放：留在新查询里，用户确认后自己执行。
                    self.notice_key = Some("ui.welcome.runWriteLoaded");
                    self.notice_detail.clear();
                } else if bound {
                    self.rerun_pending = true;
                }
            }
            _ => return false,
        }
        true
    }

    pub fn open_editor_menu(&mut self) {
        self.open_menu(MenuPlace::Editor, MenuTarget::QueryTab);
    }

    /// 查询结果区（页签头、消息页、语句状态、收起细栏）右键：复制、全屏、收起、关闭结果。
    pub fn open_results_menu(&mut self) {
        self.open_menu(MenuPlace::Results, MenuTarget::QueryTab);
        let items = super::menus::results_items(&self.results_menu);
        self.menu = Some(OpenMenu::with_items(MenuPlace::Results, items));
    }

    pub fn open_tab_menu(&mut self) {
        let target = self.active_tab.clone();
        self.tab_menu_target = target.clone();
        self.open_tab_menu_for_target(target.as_deref());
    }

    fn open_tab_menu_for_target(&mut self, target: Option<&str>) {
        self.open_menu(MenuPlace::TabBar, MenuTarget::QueryTab);
        let facts = super::menus::TabMenuFacts {
            pinned: target.is_some_and(|id| self.is_pinned(id)),
            unmodified: self.unmodified_tabs().len(),
            split: self.split_on(),
            blocked: target.and_then(|id| self.move_block(id)),
        };
        if let Some(menu) = self.menu.as_mut() {
            *menu = super::menus::OpenMenu::with_items(MenuPlace::TabBar, super::menus::tab_bar_items(&facts));
        }
    }

    /// 标签右键：不切换当前激活标签，记录右键目标并打开针对该标签的上下文菜单。
    pub fn tab_menu_for(&mut self, id: &str) -> bool {
        if !self.tabs.iter().any(|tab| tab.id == id) {
            return false;
        }
        self.tab_menu_target = Some(id.to_owned());
        self.open_tab_menu_for_target(Some(id));
        true
    }

    pub fn open_grid_menu(&mut self) {
        let target = if self.grid_writable { MenuTarget::WritableGrid } else { MenuTarget::ReadonlyGrid };
        self.open_menu(MenuPlace::Grid, target);
        // 菜单属于这张网格：关闭后焦点回到它，命令只作用于此刻的工作项。
        self.menu_return = FocusTarget::Grid;
        self.grid_menu_item = self.active_tab().map(|tab| tab.epoch);
        // 条目按现场事实现算：只读、未提交修改、外键、筛选/排序各自决定出现哪些动作。
        let mut facts = self.grid_menu.clone();
        facts.writable = facts.writable && self.grid_writable;
        if let Some(menu) = self.menu.as_mut() {
            *menu = super::menus::OpenMenu::with_items(MenuPlace::Grid, super::menus::grid_items(&facts));
        }
    }

    pub fn open_tree_menu(&mut self, object: bool) {
        let target = if object { MenuTarget::Object } else { MenuTarget::Connection };
        self.open_menu(MenuPlace::ObjectTree, target);
    }

    /// 执行菜单条目前收起菜单，焦点回到打开菜单前的位置。
    /// 返回 false 表示网格菜单所属的工作项已经不是当前项：不执行，免得落到另一张网格上。
    pub(super) fn close_menu_to_run(&mut self) -> bool {
        let grid = self.menu.take().is_some_and(|menu| menu.place == MenuPlace::Grid);
        self.shell.focus = self.menu_return;
        !grid || self.grid_menu_item == self.active_tab().map(|tab| tab.epoch)
    }

    /// 只关右键菜单（滚动、切换标签、窗口失焦、右键点遮罩）：焦点回到打开菜单前的位置，其它浮层不动。
    pub fn close_menu(&mut self) -> bool {
        self.nav_menu_node = None;
        self.tab_menu_target = None;
        if self.menu.take().is_some() {
            self.shell.focus = self.menu_return;
            return true;
        }
        false
    }

    pub fn dismiss(&mut self) -> Effect {
        // 事务保护层优先：Esc 只取消它，不顺手关掉下面的菜单或标签。
        // 提交/回滚已经发出时取消不生效：后台结果仍会写回，界面必须继续显示这笔请求。
        if self.transaction_guard.is_some() {
            let in_flight = self.transaction_guard.as_ref().is_some_and(|guard| guard.busy || guard.pending.is_some());
            if !in_flight {
                self.transaction_guard = None;
            }
            return Effect::None;
        }
        // 筛选浮层也归外点/Esc 关闭，不留一个悬着的下拉。
        self.conn_filter_menu = None;
        // 菜单关掉就不再持着右键的那一行，之后的动作回到键盘焦点或当前工作项。
        self.nav_menu_node = None;
        self.tab_menu_target = None;
        if self.menu.take().is_some() {
            self.shell.focus = self.menu_return;
            return Effect::None;
        }
        if self.password_prompt.is_some() {
            let _ = self.password_command("password-cancel");
            return Effect::None;
        }
        if self.connections.confirm_delete {
            self.connections.confirm_delete = false;
            return Effect::None;
        }
        if self.group_delete.take().is_some() {
            return Effect::None;
        }
        // 连接模态：点遮罩走取消（未改动直接关，有未存改动先问是否放弃，绝不静默丢输入）。
        if self.conn_modal.open {
            self.conn_command("conn-cancel");
            return Effect::None;
        }
        // 标签管理：Esc/点外面先收起编辑或删除确认，再关对话框。
        if let Some(manager) = self.tag_manager.as_mut() {
            if manager.editing.take().is_none() && manager.confirm_delete.take().is_none() && manager.expanded.take().is_none() {
                self.tag_manager = None;
            }
            return Effect::None;
        }
        if self.close_prompt.is_some() {
            self.choose_stay();
            return Effect::None;
        }
        // 确认层与定义查看器：关掉就是取消，不发送任何语句。
        if self.danger.take().is_some() {
            return Effect::None;
        }
        // 片段删除确认层：点遮罩等于取消，片段与文件都不变。
        // 走 `cancel_delete`：确认层连同它聚焦的按钮一起消失，键盘焦点交给列表区的「新增片段」按钮，
        // 与 Esc、取消按钮落在同一个目标上。
        if self.snippets.pending_delete.is_some() {
            self.snippets.cancel_delete();
            return Effect::None;
        }
        if self.ddl_view.as_ref().is_some_and(|view| !view.copy_only) {
            self.ddl_view = None;
            return Effect::None;
        }
        self.palette_scope = PaletteScope::All;
        self.shell.close_overlay();
        Effect::None
    }

    pub fn key(&mut self, key: NavKey) -> Option<String> {
        if self.menu.is_some() {
            return self.menu_key(key);
        }
        if self.tag_manager.is_some() {
            if key == NavKey::Escape {
                self.dismiss();
            }
            return None;
        }
        if self.close_prompt.is_some() {
            return match key {
                NavKey::Escape => {
                    self.choose_stay();
                    None
                }
                NavKey::Enter => {
                    self.choose_leave();
                    Some("close-leave".into())
                }
                _ => None,
            };
        }
        if self.shell.help_open {
            if key == NavKey::Escape {
                self.dismiss();
            }
            return None;
        }
        if self.shell.palette_open {
            return self.palette_key(key);
        }
        None
    }

    fn menu_key(&mut self, key: NavKey) -> Option<String> {
        self.menu.as_ref()?;
        match key {
            NavKey::Escape | NavKey::ArrowLeft => {
                let open = self.menu.as_ref().is_some_and(|menu| menu.submenu.is_some());
                if open {
                    if let Some(menu) = self.menu.as_mut() {
                        menu.close_submenu();
                    }
                    return None;
                }
                if key == NavKey::Escape {
                    self.dismiss();
                }
                None
            }
            NavKey::ArrowRight => {
                if let Some(menu) = self.menu.as_mut() {
                    let _ = menu.open_submenu();
                }
                None
            }
            NavKey::ArrowDown => {
                if let Some(menu) = self.menu.as_mut() {
                    menu.move_by(1);
                }
                None
            }
            NavKey::ArrowUp => {
                if let Some(menu) = self.menu.as_mut() {
                    menu.move_by(-1);
                }
                None
            }
            NavKey::Home => {
                if let Some(menu) = self.menu.as_mut() {
                    menu.home();
                }
                None
            }
            NavKey::End => {
                if let Some(menu) = self.menu.as_mut() {
                    menu.end();
                }
                None
            }
            NavKey::Enter => {
                let opens = self.menu.as_ref().is_some_and(|menu| {
                    menu.submenu.is_none() && menu.active_parent().is_some_and(|item| !item.children.is_empty() && item.enabled)
                });
                if opens {
                    if let Some(menu) = self.menu.as_mut() {
                        let _ = menu.open_submenu();
                    }
                    return None;
                }
                let id = self.menu.as_ref().and_then(|menu| menu.current().map(|item| item.id.to_owned()));
                if !self.close_menu_to_run() {
                    return None;
                }
                if let Some(id) = id {
                    let _ = self.dispatch(&id);
                    return Some(id);
                }
                None
            }
        }
    }

    fn palette_key(&mut self, key: NavKey) -> Option<String> {
        let entries = self.palette_entries();
        match key {
            NavKey::Escape => {
                self.dismiss();
                None
            }
            NavKey::ArrowDown => {
                if !entries.is_empty() {
                    self.palette_index = (self.palette_index + 1) % entries.len();
                }
                None
            }
            NavKey::ArrowUp => {
                if !entries.is_empty() {
                    self.palette_index = (self.palette_index + entries.len() - 1) % entries.len();
                }
                None
            }
            NavKey::Home => {
                self.palette_index = 0;
                None
            }
            NavKey::End => {
                self.palette_index = entries.len().saturating_sub(1);
                None
            }
            NavKey::Enter => {
                // 选中的命令现在做不了：原因就写在这一行，面板不关，也不执行。
                let id = entries.get(self.palette_index).filter(|entry| !entry.blocked).map(|entry| entry.id.clone())?;
                self.shell.close_overlay();
                let _ = self.dispatch(&id);
                Some(id)
            }
            NavKey::ArrowLeft | NavKey::ArrowRight => None,
        }
    }

    /// 当前生效的命令面板范围：`quick-open`（`palette_tables_only`）映射为“表与视图”，
    /// 输入框带 `>` 前缀时映射为“命令”，其余走 `palette_scope`。
    pub fn effective_palette_scope(&self) -> PaletteScope {
        if self.shell.palette_tables_only {
            PaletteScope::Objects
        } else if self.palette_query.trim_start().starts_with('>') {
            PaletteScope::Commands
        } else {
            self.palette_scope
        }
    }

    pub fn set_palette_scope(&mut self, scope: PaletteScope) {
        self.palette_scope = scope;
        self.shell.palette_tables_only = scope == PaletteScope::Objects;
        if scope != PaletteScope::Commands {
            let trimmed = self.palette_query.trim_start();
            if let Some(rest) = trimmed.strip_prefix('>') {
                self.palette_query = rest.trim_start().to_owned();
            }
        }
        self.palette_index = 0;
        if scope == PaletteScope::Objects {
            self.set_object_search_query(super::search::SearchSlotKind::Palette, self.palette_query.clone());
        }
    }

    pub fn palette_entries(&self) -> Vec<PaletteEntry> {
        let scope = self.effective_palette_scope();
        if scope == PaletteScope::Objects {
            return self.object_search_palette_entries();
        }
        let mut entries = Vec::new();
        for command in COMMANDS.iter().filter(|_| matches!(scope, PaletteScope::All | PaletteScope::Commands)) {
            let blocked = self.command_blocked(command.id);
            entries.push(PaletteEntry {
                id: command.id.to_owned(),
                group: "command",
                label_key: palette_kind_key("command"),
                label: self.text(command.label_key),
                detail: blocked.map(|key| self.text(key)).unwrap_or_else(|| self.command_detail(command.id)),
                shortcut: super::menus::command_chord(command.id),
                blocked: blocked.is_some(),
            });
        }
        for row in self.connections.rows.iter().filter(|_| matches!(scope, PaletteScope::All | PaletteScope::Connections)) {
            entries.push(PaletteEntry {
                id: format!("palette-connection:{}", row.saved.id),
                group: "connection",
                label_key: palette_kind_key("connection"),
                label: row.saved.name.clone(),
                detail: connection_detail(row),
                shortcut: None,
                blocked: false,
            });
        }
        if matches!(scope, PaletteScope::All | PaletteScope::Connections) { entries.extend(self.database_entries()); }
        if matches!(scope, PaletteScope::All | PaletteScope::Objects) { entries.extend(self.catalog_entries()); }
        if matches!(scope, PaletteScope::All | PaletteScope::Saved) { entries.extend(self.saved_entries()); }
        filter_palette(entries, &self.palette_query, scope)
    }

    /// 快速打开里的已加载库：只有读到过的库才出现，不凭空列出未读取的目录。
    pub fn database_entries(&self) -> Vec<PaletteEntry> {
        let mut entries = Vec::new();
        for connection in &self.nav_source {
            if !relational_engine(connection.engine.as_str()) {
                continue;
            }
            if !self.palette_connection_usable(&connection.id) {
                continue;
            }
            for database in &connection.databases {
                if database.name.trim().is_empty() {
                    continue;
                }
                entries.push(PaletteEntry {
                    id: format!("palette-database:{}|{}", connection.id, database.name),
                    group: "database",
                    label_key: palette_kind_key("database"),
                    label: database.name.clone(),
                    detail: connection.name.clone(),
                    shortcut: None,
                    blocked: false,
                });
            }
        }
        entries
    }

    /// 快速打开里的保存查询：只列已经载入的清单（本机历史库），
    /// 选中后只写草稿，绝不执行。
    pub fn saved_entries(&self) -> Vec<PaletteEntry> {
        self.history
            .saved
            .iter()
            .filter(|item| !item.name.trim().is_empty())
            .map(|item| PaletteEntry {
                id: format!("palette-saved:{}", item.id),
                group: "saved",
                label_key: palette_kind_key("saved"),
                label: item.name.clone(),
                detail: saved_detail(item),
                shortcut: None,
                blocked: false,
            })
            .collect()
    }

    /// 这条连接的已知对象还能不能出现在快速打开里：断开、删除或连接失败后
    /// 旧索引不再冒充“当前可打开”；状态未知时保留。
    fn palette_connection_usable(&self, connection_id: &str) -> bool {
        let known = self.connections.rows.iter().any(|row| row.saved.id == connection_id);
        match self.connections.status.get(connection_id).copied() {
            Some(LinkStatus::Connected) => known,
            Some(_) => false,
            None => true,
        }
    }

    /// 快速打开选中连接：展开并聚焦对象树，而不是跳到连接管理页。
    /// 返回 false 表示连接已经不在清单里，调用方不再假装定位成功。
    fn palette_focus_connection(&mut self, connection_id: &str) -> bool {
        if !self.connections.rows.iter().any(|row| row.saved.id == connection_id) {
            return false;
        }
        self.show_object_tree();
        self.shell.page = AppPage::Workspace;
        self.shell.focus = FocusTarget::Sidebar;
        self.expand_nav_connection(connection_id);
        let row = ExplorerRow::Connection(connection_id.to_owned());
        self.reveal_row = Some(row.item_id());
        self.set_explorer_current(row);
        true
    }

    /// 快速打开选中库：展开连接和这个库，把键盘当前行落在库节点上。
    /// 树里还没有这个库节点时说明原因，不伪造“已经定位”。
    fn palette_focus_database(&mut self, connection_id: &str, database: &str) -> bool {
        if !self.palette_focus_connection(connection_id) {
            return false;
        }
        let node_id = crate::catalog::hierarchy::database_node_id(connection_id, database);
        if self.nav.node(&node_id).is_none() {
            self.notice_key = Some("ui.palette.databaseMissing");
            self.notice_detail = database.to_owned();
            return false;
        }
        self.nav.expand_reserved(&node_id);
        // 库还没读 schema 时按库读取；读过的库不再重复请求。
        self.request_lazy_read(&node_id);
        self.reveal_row = Some(format!("nav:{node_id}"));
        self.set_explorer_current(ExplorerRow::Node(node_id));
        true
    }

    /// 快速打开选中保存的查询：走与历史页同一条载入路径，只写草稿、不执行。
    fn palette_load_saved(&mut self, saved_id: &str) -> bool {
        let Some(item) = self.history.saved.iter().find(|item| item.id == saved_id).cloned() else {
            return false;
        };
        let plan = crate::app::views::history::plan_from_saved(&item, &self.known_ids());
        self.apply_load(plan);
        true
    }

    /// 命令面板里“对比”“导入导出”要带上当前对象或结果；没有上下文时这一行说明缺什么。
    /// 这条命令现在做不了的原因；能执行时返回 None。判断条件与命令自己执行时的一致。
    pub fn command_blocked(&self, id: &str) -> Option<&'static str> {
        let has_object = || {
            self.object_spec.as_deref().and_then(ObjectTarget::parse).is_some()
                || self.active_tab().and_then(|tab| tab.spec.as_deref()).and_then(ObjectTarget::parse).is_some()
        };
        match id {
            "execute-query" | "save-query" | "query-view:diagnostic" => {
                (!self.active_tab().is_some_and(|tab| tab.kind.is_query())).then_some("shell.palette.needQuery")
            }
            "open-structure" => (!has_object()).then_some("shell.tabs.needObject"),
            "open-admin" => (self.admin_scope_spec().is_none() && self.table_spec.is_none() && self.object_spec.is_none()).then_some("shell.tabs.needObject"),
            "split-move-tab" => match self.active_tab() {
                Some(tab) => self.move_block(&tab.id),
                None => Some("shell.palette.needTab"),
            },
            "split-focus-other" => (!self.split_on()).then_some("shell.palette.needSplit"),
            "reveal-active-tab" => (!self.can_reveal_active_tab()).then_some("ui.explorer.locateNone"),
            "toggle-pin-object" => self.pin_candidate().is_none().then_some("ui.sidebar.pinNeedsObject"),
            _ => None,
        }
    }

    fn command_detail(&self, id: &str) -> String {
        match id {
            "compare" => self.compare_detail(),
            "open-exchange" => self.exchange_detail(),
            _ => String::new(),
        }
    }

    /// 记录一次对象读取结果。内容没变就不重新分配，渲染每帧同步也不会抖动。
    /// 返回 true 表示索引确实变了。
    pub fn set_catalog(&mut self, objects: &[TreeObject], error: &str) -> bool {
        if self.catalog.as_slice() == objects && self.catalog_error == error {
            return false;
        }
        self.catalog = objects.to_vec();
        self.catalog_error = error.to_owned();
        true
    }


    /// 把一次目录读取结果并进层级树；展开、焦点和已经读到的列/索引保留。
    /// partial=true 时只替换同 id 的那条连接，其它连接的已读内容不动。
    pub fn apply_navigation(&mut self, connections: &[NavConnection], partial: bool) -> bool {
        self.nav_loading = self.nav_loading.saturating_sub(1);
        self.nav_error.clear();
        // “刷新此节点”触发的整条连接重读如果失败了：不重建这条连接，
        // 原子树（包括续读、局部刷新补上的对象）原样留着，原因挂在被点的节点上。
        let mut kept: Vec<(String, String)> = Vec::new();
        let mut updated = !partial;
        if partial {
            for connection in connections {
                if let Some(node_id) = self.nav_node_refresh.remove(&connection.id) {
                    if let Some(message) = self.node_refresh_failure(&node_id, connection) {
                        kept.push((node_id, message));
                        continue;
                    }
                }
                updated = true;
                match self.nav_source.iter_mut().find(|item| item.id == connection.id) {
                    Some(slot) => *slot = connection.clone(),
                    None => self.nav_source.push(connection.clone()),
                }
            }
        } else {
            self.nav_source = connections.to_vec();
        }
        let changed = if updated {
            let snapshot = self.nav_source.clone();
            let changed = connections.iter().map(|connection| connection.id.clone()).collect();
            self.nav.apply_changed(&snapshot, &changed)
        } else {
            false
        };
        for (node_id, message) in kept {
            self.nav.set_error(&node_id, message);
        }
        self.sync_object_spec_from_focus();
        if self.nav.focus().is_none() {
            self.nav.focus_first();
            self.sync_object_spec_from_focus();
        }
        self.fill_single_database_targets();
        changed
    }

    /// 查询标签只选了连接、没选库（恢复的旧会话、或建标签时还没读到库列表）：
    /// 这条连接只有一个库（SQLite 的 main、只配一个库的服务器）就直接补上，不让用户再选一次。
    fn fill_single_database_targets(&mut self) {
        let missing: Vec<(usize, String)> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.kind.is_query() && tab.database.as_deref().is_none_or(str::is_empty))
            .filter_map(|(index, tab)| tab.connection_id.clone().filter(|id| !id.is_empty()).map(|id| (index, id)))
            .collect();
        for (index, connection_id) in missing {
            if let Some(database) = self.only_database(&connection_id) {
                if let Some(tab) = self.tabs.get_mut(index) {
                    tab.database = Some(database);
                }
            }
        }
    }

    /// 整目录读取失败：保留上一份树，只把原因放在顶部提示条。
    pub fn nav_failed(&mut self, message: impl Into<String>) {
        self.nav_loading = self.nav_loading.saturating_sub(1);
        self.nav_error = message.into();
        // 等着整条连接重读的“刷新此节点”：树没动，原因也挂到被点的节点上。
        let pending = std::mem::take(&mut self.nav_node_refresh);
        for node_id in pending.into_values() {
            self.nav.set_error(&node_id, self.nav_error.clone());
        }
    }

    /// “刷新此节点”的整条连接重读是否算失败：连接级读取报错；或者被点节点范围内
    /// 原本有子项、没有错误的库/模式这次读取报错。一直就报错的库（例如 PostgreSQL
    /// 不在当前会话里的库）不算，否则这条连接永远刷新不了。返回要挂在节点上的原因。
    fn node_refresh_failure(&self, node_id: &str, incoming: &NavConnection) -> Option<String> {
        use crate::catalog::hierarchy::{connection_node_id, database_node_id, schema_node_id};
        if let Some(message) = &incoming.error {
            return Some(message.clone());
        }
        let node = self.nav.node(node_id)?;
        let scope = match node.kind {
            NavKind::Connection | NavKind::Keyspace => None,
            _ => Some(node.database.clone()),
        };
        // 只看有没有子项：读取报错的库/模式在树上本来就没有子项；上一次刷新失败而保留下来的
        // 子树虽然带着错误，再失败一次也必须继续保留。
        // 容器节点不存在（新出现的库/模式，或 SQLite 不显示的附加库）同样不算失败。
        let had_children = |id: &str| self.nav.node(id).is_some_and(|node| !node.children.is_empty());
        let engine = incoming.engine;
        // 没有库层的引擎（SQLite）只把第一个库的第一个模式挂在连接下面，其余库在树上不存在。
        let first_database = incoming.databases.first().map(|database| database.name.as_str());
        for database in &incoming.databases {
            if scope.as_deref().is_some_and(|name| name != database.name) {
                continue;
            }
            let shown_without_database = !engine.shows_databases() && first_database == Some(database.name.as_str());
            if let Some(message) = &database.error {
                let container = if engine.shows_databases() {
                    Some(database_node_id(&incoming.id, &database.name))
                } else if shown_without_database {
                    Some(connection_node_id(&incoming.id))
                } else {
                    None
                };
                if container.is_some_and(|id| had_children(&id)) {
                    return Some(message.clone());
                }
                continue;
            }
            // 没有模式层的引擎（MySQL/MongoDB/SQLite）只显示一个模式（空名优先，否则第一个），
            // 对象直接挂在库或连接下面。
            let shown_schema = database
                .schemas
                .iter()
                .find(|schema| schema.name.is_empty())
                .or_else(|| database.schemas.first())
                .map(|schema| schema.name.as_str());
            for schema in &database.schemas {
                let Some(message) = &schema.error else { continue };
                let container = if engine.shows_schemas() {
                    Some(schema_node_id(&incoming.id, &database.name, &schema.name))
                } else if engine.shows_databases() {
                    (shown_schema == Some(schema.name.as_str()))
                        .then(|| database_node_id(&incoming.id, &database.name))
                } else if shown_without_database
                    && database.schemas.first().map(|first| first.name.as_str()) == Some(schema.name.as_str())
                {
                    Some(connection_node_id(&incoming.id))
                } else {
                    None
                };
                if container.is_some_and(|id| had_children(&id)) {
                    return Some(message.clone());
                }
            }
        }
        None
    }

    pub fn request_nav_refresh(&mut self, connection: Option<String>) {
        self.nav_loading = self.nav_loading.saturating_add(1);
        self.nav_requests.push_back(NavRequest::Refresh { connection });
    }

    pub fn request_lazy_group(&mut self, node_id: &str) {
        if self.nav.needs_group(node_id) && self.nav.begin_group(node_id) {
            self.nav_requests.push_back(NavRequest::Group(node_id.to_owned()));
        }
    }

    /// 库节点按库读取自己的 schema 清单：别的库不随整条连接一次读出。
    pub fn request_database(&mut self, node_id: &str) {
        if self.nav.needs_database(node_id) && self.nav.begin_database(node_id) {
            self.nav_requests.push_back(NavRequest::Database(node_id.to_owned()));
        }
    }

    /// 展开一个容器节点后要发的按需读取：库读自己的 schema，分组读自己的对象。
    pub fn request_lazy_read(&mut self, node_id: &str) {
        if self.nav.node(node_id).map(|node| node.kind) == Some(NavKind::Database) {
            self.request_database(node_id);
        } else {
            self.request_lazy_group(node_id);
        }
    }

    pub fn request_nav_details(&mut self, node_id: &str) {
        if self.nav.begin_details(node_id) {
            self.nav_requests.push_back(NavRequest::Details(node_id.to_owned()));
        }
    }

    pub fn take_nav_request(&mut self) -> Option<NavRequest> {
        self.nav_requests.pop_front()
    }

    pub fn nav_node(&self, id: &str) -> Option<&NavNode> {
        self.nav.node(id)
    }

    pub fn nav_rows(&self) -> Vec<NavRow> {
        self.nav.visible().into_iter().map(|row| self.normalize_nav_row(row)).collect()
    }

    /// 一条连接下面的树行，深度从连接下一层开始，供资源管理器缩进使用。
    pub fn nav_rows_for(&self, connection_id: &str) -> Vec<NavRow> {
        self.nav
            .visible_under(&crate::catalog::hierarchy::connection_node_id(connection_id))
            .into_iter()
            .map(|row| self.normalize_nav_row(row))
            .collect()
    }

    /// 节点展示副本：连接改名/换环境后，树结构保持不动，读出时把展示名与路径对齐到当前连接清单。
    fn normalize_nav_node(&self, mut node: NavNode) -> NavNode {
        let Some(current) = self.lookup_connection_name(&node.connection_id) else { return node };
        if node.connection_name == current {
            return node;
        }
        node.path = rename_nav_path(&node.path, &node.connection_name, &current);
        if node.kind == NavKind::Connection {
            node.label = current.clone();
            node.name = current.clone();
        }
        node.connection_name = current;
        node
    }

    /// 可见行展示副本：路径里的连接名段与连接根标签按当前连接清单归一化。
    fn normalize_nav_row(&self, mut row: NavRow) -> NavRow {
        let Some(node) = self.nav.node(&row.id) else { return row };
        let Some(current) = self.lookup_connection_name(&node.connection_id) else { return row };
        if node.connection_name == current {
            return row;
        }
        row.path = rename_nav_path(&row.path, &node.connection_name, &current);
        if row.kind == NavKind::Connection {
            row.label = current.clone();
            row.name = current;
        }
        row
    }

    /// 对象目标里的展示名按当前连接清单归一化（身份段不变）。
    fn normalize_object_name(&self, mut object: ObjectKey) -> ObjectKey {
        if let Some(current) = self.lookup_connection_name(&object.connection_id) {
            object.connection_name = current;
        }
        object
    }

    /// 资源管理器连接行的展开状态就存在树上：鼠标、键盘和渲染读同一份。
    pub fn nav_connection_expanded(&self, connection_id: &str) -> bool {
        self.nav
            .is_expanded(&crate::catalog::hierarchy::connection_node_id(connection_id))
    }

    /// 记下展开意图：节点还没读进树时也保留，下一次读取后直接展开。
    pub fn expand_nav_connection(&mut self, connection_id: &str) {
        let id = crate::catalog::hierarchy::connection_node_id(connection_id);
        self.nav.expand_reserved(&id);
    }

    /// 鼠标 chevron 或双击连接行：展开与折叠都落在树上。
    pub fn toggle_nav_connection(&mut self, connection_id: &str) -> bool {
        let id = crate::catalog::hierarchy::connection_node_id(connection_id);
        if self.nav.is_expanded(&id) {
            self.nav.collapse(&id);
        } else {
            self.nav.expand_reserved(&id);
        }
        self.nav.is_expanded(&id)
    }

    /// 双击树行：容器展开/折叠，对象打开自己的数据或文档页。
    pub fn nav_toggle_command(&mut self, node_id: &str) -> Option<String> {
        let action = self.nav.activate_or_toggle(node_id);
        let command = self.nav_activation_command(action);
        self.sync_object_spec_from_focus();
        command
    }

    /// 搜索：完整路径与高亮由树提供；清除后恢复展开和选择。
    pub fn nav_search(&mut self, text: &str) -> bool {
        let changed = self.nav.search(text);
        if !text.trim().is_empty() {
            self.sync_object_spec_from_focus();
        }
        changed
    }

    pub fn nav_clear_search(&mut self) -> bool {
        self.nav.clear_search()
    }

    /// 快捷键面板当前显示的条目，按分组排好：有搜索词时在全部分组里按动作名或按键找，
    /// 否则只列当前分组（未选分组列全部）。
    pub fn help_sections(&self) -> Vec<(&'static str, Vec<&'static crate::app::keymap::Shortcut>)> {
        let query = self.help_query.trim();
        crate::app::keymap::GROUPS
            .iter()
            .filter(|group| !query.is_empty() || self.help_group.is_none_or(|selected| selected == **group))
            .map(|group| {
                let items: Vec<_> = crate::app::keymap::SHORTCUTS
                    .iter()
                    .filter(|shortcut| shortcut.group == *group)
                    .filter(|shortcut| crate::app::keymap::matches(shortcut, &self.text(shortcut.label_key), query))
                    .collect();
                (*group, items)
            })
            .filter(|(_, items)| !items.is_empty())
            .collect()
    }

    /// 本地树过滤的唯一清除入口：框内 ×、全删、Esc、无命中行的按钮都走这里。
    /// 只清空本地过滤词并恢复过滤前焦点；不触发也不保留任何服务端搜索状态。
    pub fn clear_object_filter(&mut self) -> bool {
        let active = !self.object_filter.is_empty() || !self.nav.query().is_empty();
        self.object_filter.clear();
        self.nav.clear_search();
        active
    }
    fn sync_object_spec_from_focus(&mut self) {
        // 焦点离开对象节点（落到连接/库/模式/分组或树外）时清掉旧的对象目标：
        // 之后的结构/打开命令回落到活动工作项的目标，不再借用上一次点过的对象。
        let Some(id) = self.nav.focus().map(str::to_owned) else {
            self.object_spec = None;
            return;
        };
        let Some(node) = self.nav.node(&id).cloned() else {
            self.object_spec = None;
            return;
        };
        if !matches!(node.kind, NavKind::Object | NavKind::Column | NavKind::Index) {
            self.object_spec = None;
            return;
        }
        let object_node = if node.kind == NavKind::Object {
            Some(node.clone())
        } else {
            node.parent
                .as_deref()
                .and_then(|parent| self.nav.node(parent))
                .filter(|parent| parent.kind == NavKind::Object)
                .or_else(|| {
                    node.parent
                        .as_deref()
                        .and_then(|group| self.nav.node(group))
                        .and_then(|group| group.parent.as_deref())
                        .and_then(|object| self.nav.node(object))
                })
                .cloned()
        };
        match object_node {
            Some(object_node) => {
                let object_node = self.normalize_nav_node(object_node);
                let environment = self.nav_environment(&object_node.connection_id);
                self.object_spec = nav::spec_for(&object_node, &environment);
            }
            None => self.object_spec = None,
        }
    }

    /// 单击/回车：树自己处理展开，其余转成外壳命令。
    pub fn nav_activate_command(&mut self, node_id: &str) -> Option<String> {
        let action = self.nav.activate(node_id);
        let command = self.nav_activation_command(action);
        self.sync_object_spec_from_focus();
        command
    }

    /// 资源管理器对象区的空态：读取失败、还在读、目录为空、搜索无命中必须能分辨。
    pub fn nav_empty_key(&self, connection_id: &str) -> Option<&'static str> {
        if self.nav.node(&crate::catalog::hierarchy::connection_node_id(connection_id))
            .and_then(|node| node.error.as_ref())
            .is_some()
            || (!self.nav_error.is_empty() && self.nav.roots().is_empty())
        {
            return Some("ui.explorer.error");
        }
        if self.nav_loading > 0 {
            return Some("catalog.tree.loading");
        }
        if !self.object_filter.trim().is_empty() {
            return Some("ui.explorer.noMatch");
        }
        Some("ui.explorer.noObjects")
    }

    /// 搜索命中行（完整路径）与普通树行分开渲染。
    pub fn nav_searching(&self) -> bool {
        !self.object_filter.trim().is_empty()
    }

    /// 会话连着的库（连接默认库）。读别的库要按库另读，不能借用这条会话。
    pub fn nav_connection_database(&self, connection_id: &str) -> Option<String> {
        self.connections
            .rows
            .iter()
            .find(|row| row.saved.id == connection_id)
            .and_then(|row| row.saved.database.clone())
            .filter(|database| !database.is_empty())
    }

    pub(super) fn nav_environment(&self, connection_id: &str) -> String {
        self.connections
            .rows
            .iter()
            .find(|row| row.saved.id == connection_id)
            .map(|row| row.saved.env.clone())
            .unwrap_or_default()
    }

    pub(super) fn nav_target(&self, node_id: &str) -> Option<ObjectKey> {
        let node = self.nav.node(node_id)?;
        if node.stale {
            return None;
        }
        let object = match node.kind {
            NavKind::Column | NavKind::Index => node
                .parent
                .as_deref()
                .and_then(|parent| self.nav.node(parent))
                .and_then(|group| group.parent.as_deref())
                .and_then(|object| self.nav.node(object))
                .and_then(|object| object.object()),
            _ => node.object(),
        }?;
        Some(self.normalize_object_name(object))
    }

    /// 键盘在树上移动与展开；返回需要外壳继续执行的命令。
    /// 历史页键盘：方向键与 Home/End 在筛选后的可见行里移动选中，
    /// 回车载入编辑器（不执行），Delete 走与右键相同的删除确认。
    pub fn history_key(&mut self, key: NavKey) -> Option<String> {
        if self.shell.page != AppPage::History {
            return None;
        }
        // 确认层开着时列表键位一律让路：层里没有键盘焦点，放过来的键会改选中或直接执行。
        if self.history.confirm_open() {
            return None;
        }
        match key {
            NavKey::ArrowDown => {
                self.history.move_selection(1);
                self.history_reveal = true;
                None
            }
            NavKey::ArrowUp => {
                self.history.move_selection(-1);
                self.history_reveal = true;
                None
            }
            NavKey::Home => {
                self.history.select_edge(true);
                self.history_reveal = true;
                None
            }
            NavKey::End => {
                self.history.select_edge(false);
                self.history_reveal = true;
                None
            }
            NavKey::Enter => self.history.enter_command().map(str::to_owned),
            NavKey::Escape | NavKey::ArrowLeft | NavKey::ArrowRight => None,
        }
    }

    /// 连接页键盘：在筛选后的可见连接里上下/Home/End 选行，回车直接打开或连接。
    pub fn connections_key(&mut self, key: NavKey) -> Option<String> {
        if self.shell.page != AppPage::Connections || self.connections.confirm_delete || self.conn_modal.open || self.group_prompt.is_some() {
            return None;
        }
        let ids: Vec<String> = self.connections.launcher_all().into_iter().map(|row| row.saved.id.clone()).collect();
        if ids.is_empty() {
            return None;
        }
        let current = self
            .connections
            .selected
            .as_ref()
            .and_then(|id| ids.iter().position(|item| item == id));
        match key {
            NavKey::ArrowDown => {
                let next = match current {
                    Some(index) => (index + 1).min(ids.len() - 1),
                    None => 0,
                };
                self.connections.selected = Some(ids[next].clone());
                self.launcher_reveal = true;
                None
            }
            NavKey::ArrowUp => {
                let prev = match current {
                    Some(index) => index.saturating_sub(1),
                    None => 0,
                };
                self.connections.selected = Some(ids[prev].clone());
                self.launcher_reveal = true;
                None
            }
            NavKey::Home => {
                self.connections.selected = Some(ids[0].clone());
                self.launcher_reveal = true;
                None
            }
            NavKey::End => {
                if let Some(last) = ids.last() {
                    self.connections.selected = Some(last.clone());
                    self.launcher_reveal = true;
                }
                None
            }
            NavKey::Enter => {
                let target = current.map(|index| ids[index].clone()).or_else(|| ids.first().cloned())?;
                self.connections.selected = Some(target.clone());
                Some(format!("connection:{target}"))
            }
            NavKey::Escape | NavKey::ArrowLeft | NavKey::ArrowRight => None,
        }
    }

    pub fn nav_key(&mut self, key: NavKey) -> Option<String> {
        // 分组标题、连接行与树行是同一条可见序列：上下、Home/End 与回车先走资源管理器。
        match key {
            NavKey::ArrowDown => return self.explorer_move(1),
            NavKey::ArrowUp => return self.explorer_move(-1),
            NavKey::Home => return self.explorer_edge(true),
            NavKey::End => return self.explorer_edge(false),
            NavKey::Enter => return self.explorer_enter(),
            NavKey::Escape | NavKey::ArrowLeft | NavKey::ArrowRight => {}
        }
        self.sync_object_spec_from_focus();
        None
    }
    // ------------------------------------------------------------ 连接分组

    /// 分组与成员关系落库后的唯一出口。成员表里指向已删除分组的条目按未分组读，
    /// 不隐藏连接、也不报错：删除分组只删分组记录。
    pub fn apply_groups(&mut self, groups: Vec<ConnectionGroup>, members: std::collections::BTreeMap<String, String>) {
        let known: std::collections::BTreeSet<String> = groups.iter().map(|group| group.id.clone()).collect();
        self.group_members = members.into_iter().filter(|(_, group)| known.contains(group)).collect();
        self.groups = groups;
        if self.group_menu.as_deref().is_some_and(|id| self.group(id).is_none()) {
            self.group_menu = None;
        }
        if self.group_delete.as_deref().is_some_and(|id| self.group(id).is_none()) {
            self.group_delete = None;
        }
        if self
            .group_prompt
            .as_ref()
            .and_then(|prompt| prompt.id.as_deref())
            .is_some_and(|id| self.group(id).is_none())
        {
            self.group_prompt = None;
        }
    }

    pub fn group(&self, id: &str) -> Option<&ConnectionGroup> {
        self.groups.iter().find(|group| group.id == id)
    }

    /// 资源管理器要渲染的分组结构；成员顺序沿用配置库的名称排序。
    pub fn group_layout(&self) -> GroupLayout {
        let ids: Vec<String> = self.connections.rows.iter().map(|row| row.saved.id.clone()).collect();
        layout_groups(&self.groups, &self.group_members, &ids)
    }

    pub fn group_of(&self, connection_id: &str) -> Option<&str> {
        self.group_members.get(connection_id).map(String::as_str)
    }

    /// 打开分组名输入面板：id 为空是新建，否则是重命名（预填原名）。
    pub fn open_group_prompt(&mut self, id: Option<String>) {
        let text = id.as_deref().and_then(|id| self.group(id)).map(|group| group.name.clone()).unwrap_or_default();
        self.group_menu = None;
        self.group_prompt = Some(GroupPrompt { id, text, error: None });
    }

    /// 确认分组名：先本地校验（空名、超长名当场拒绝），再排进后台落库。
    pub fn confirm_group_prompt(&mut self) -> bool {
        let Some(prompt) = self.group_prompt.clone() else { return false };
        match validate_group_name(&prompt.text) {
            Ok(name) => {
                self.pending_group_op = Some(GroupOp::Save { id: prompt.id.clone(), name });
                self.group_prompt = None;
                self.enqueue(PendingJob::GroupOp);
                true
            }
            Err(message) => {
                if let Some(prompt) = self.group_prompt.as_mut() {
                    prompt.error = Some(message);
                }
                false
            }
        }
    }

    /// 折叠 / 展开一个分组：先改本地状态让界面立刻响应，再排进后台持久化。
    pub fn toggle_group(&mut self, id: &str) -> bool {
        let Some(group) = self.group(id).cloned() else { return false };
        let collapsed = !group.collapsed;
        if let Some(entry) = self.groups.iter_mut().find(|entry| entry.id == id) {
            entry.collapsed = collapsed;
        }
        self.pending_group_op = Some(GroupOp::Collapsed { id: id.to_owned(), collapsed });
        self.enqueue(PendingJob::GroupOp);
        true
    }

    /// 归组（group 为空即移回顶层）。拖拽和右键都到这里，落库只有后台一条路径。
    pub fn assign_connection_group(&mut self, connection_id: &str, group: Option<&str>) -> bool {
        if !self.connections.rows.iter().any(|row| row.saved.id == connection_id) {
            return false;
        }
        if let Some(group) = group {
            if self.group(group).is_none() {
                return false;
            }
        }
        self.pending_group_op = Some(GroupOp::Assign { connection: connection_id.to_owned(), group: group.map(str::to_owned) });
        self.enqueue(PendingJob::GroupOp);
        true
    }

    /// R6：容器（分组或未分组）里连接的当前顺序。
    pub fn container_members(&self, group: Option<&str>) -> Vec<String> {
        let layout = self.group_layout();
        match group {
            Some(group) => layout.groups.into_iter().find(|(entry, _)| entry.id == group).map(|(_, ids)| ids).unwrap_or_default(),
            None => layout.ungrouped,
        }
    }

    /// R6：把连接放到某个容器的第 `index` 位（超出则放到末尾）。先改本地顺序与成员关系，再排进后台落库。
    /// 搜索过滤时不排序：看到的只是部分连接，插入位置没有意义。
    pub fn move_connection_to(&mut self, connection_id: &str, group: Option<&str>, index: usize) -> bool {
        if self.nav_searching() {
            self.notice_key = Some("ui.group.reorderWhileSearching");
            self.notice_detail.clear();
            return false;
        }
        let Some(from) = self.connections.rows.iter().position(|row| row.saved.id == connection_id) else { return false };
        if group.is_some_and(|group| self.group(group).is_none()) {
            return false;
        }
        let mut members = self.container_members(group);
        let old_index = members.iter().position(|id| id == connection_id);
        members.retain(|id| id != connection_id);
        // 同一容器里往后拖：插入位置按移除自己之前的序号算，要减一。
        let index = match old_index {
            Some(old) if old < index => index - 1,
            _ => index,
        }
        .min(members.len());
        if old_index == Some(index) && self.group_of(connection_id) == group {
            return false;
        }
        // 全局行序：把这一行挪到目标位置，各容器的相对顺序由此得出。
        let row = self.connections.rows.remove(from);
        let slot = match members.get(index) {
            Some(next) => self.connections.rows.iter().position(|row| &row.saved.id == next).unwrap_or(self.connections.rows.len()),
            None => members
                .last()
                .and_then(|last| self.connections.rows.iter().position(|row| &row.saved.id == last))
                .map(|at| at + 1)
                .unwrap_or(self.connections.rows.len()),
        };
        self.connections.rows.insert(slot, row);
        members.insert(index, connection_id.to_owned());
        match group {
            Some(group) => {
                self.group_members.insert(connection_id.to_owned(), group.to_owned());
            }
            None => {
                self.group_members.remove(connection_id);
            }
        }
        self.pending_reorder = Some(ReorderOp::Connections { group: group.map(str::to_owned), ids: members });
        true
    }

    /// R6：菜单“上移 / 下移”：在所在容器里移动一格。
    pub fn step_connection(&mut self, connection_id: &str, delta: isize) -> bool {
        let group = self.group_of(connection_id).map(str::to_owned);
        let members = self.container_members(group.as_deref());
        let Some(at) = members.iter().position(|id| id == connection_id) else { return false };
        let target = at as isize + delta;
        if target < 0 || target as usize >= members.len() {
            return false;
        }
        // 往下移一格 = 插到下一项之后（插入位置按移除前的序号）。
        let index = if delta > 0 { target as usize + 1 } else { target as usize };
        self.move_connection_to(connection_id, group.as_deref(), index)
    }

    /// R6：把分组放到第 `index` 位。
    /// 搜索过滤时与连接一样不排序：看到的分组可能不全，插入位置没有意义。
    pub fn move_group_to(&mut self, group_id: &str, index: usize) -> bool {
        if self.nav_searching() {
            self.notice_key = Some("ui.group.reorderWhileSearching");
            self.notice_detail.clear();
            return false;
        }
        let mut ordered = crate::connections::groups::sorted_groups(self.groups.clone());
        let Some(from) = ordered.iter().position(|group| group.id == group_id) else { return false };
        let index = if from < index { index - 1 } else { index }.min(ordered.len() - 1);
        if from == index {
            return false;
        }
        let group = ordered.remove(from);
        ordered.insert(index, group);
        for (position, group) in ordered.iter_mut().enumerate() {
            group.position = position as i64;
        }
        let ids = ordered.iter().map(|group| group.id.clone()).collect();
        self.groups = ordered;
        self.pending_reorder = Some(ReorderOp::Groups { ids });
        true
    }

    /// R6：分组菜单“上移 / 下移”。
    pub fn step_group(&mut self, group_id: &str, delta: isize) -> bool {
        let ordered = crate::connections::groups::sorted_groups(self.groups.clone());
        let Some(at) = ordered.iter().position(|group| group.id == group_id) else { return false };
        let target = at as isize + delta;
        if target < 0 || target as usize >= ordered.len() {
            return false;
        }
        let index = if delta > 0 { target as usize + 1 } else { target as usize };
        self.move_group_to(group_id, index)
    }

    pub fn take_pending_reorder(&mut self) -> Option<ReorderOp> {
        self.pending_reorder.take()
    }

    /// 删除分组：连接回到顶层，连接配置与机密一个都不动。
    pub fn take_pending_group_op(&mut self) -> Option<GroupOp> {
        self.pending_group_op.take()
    }

    /// 标签管理的命令：打开/关闭、新建/编辑/选色调/保存、删除（两步确认）。
    /// 读写在视图里后台执行（tag_job），结果回来后重读标签列表。
    fn tag_command(&mut self, id: &str) -> bool {
        match id {
            "tags-manage" => self.tag_manager = Some(TagManager::default()),
            "tags-close" => self.tag_manager = None,
            "tag-new" => {
                if let Some(manager) = self.tag_manager.as_mut() {
                    manager.editing = Some(TagDraft { id: None, label: String::new(), tone: "dev".into() });
                    manager.confirm_delete = None;
                    manager.error = None;
                }
            }
            "tag-cancel" => {
                if let Some(manager) = self.tag_manager.as_mut() {
                    manager.editing = None;
                    manager.error = None;
                }
            }
            "tag-save" => {
                let Some(draft) = self.tag_manager.as_ref().and_then(|manager| manager.editing.clone()) else { return true };
                let checked = self.check_tag_label(&draft);
                let Some(manager) = self.tag_manager.as_mut() else { return true };
                match checked {
                    Ok(label) => {
                        manager.busy = true;
                        manager.error = None;
                        self.tag_job = Some(TagJob::Save { id: draft.id, label, tone: draft.tone });
                    }
                    Err(message) => manager.error = Some(message),
                }
            }
            "tag-delete-cancel" => {
                if let Some(manager) = self.tag_manager.as_mut() {
                    manager.confirm_delete = None;
                }
            }
            _ => {
                let Some(manager) = self.tag_manager.as_mut() else { return false };
                if let Some(rest) = id.strip_prefix("tag-edit:") {
                    if let Some(tag) = self.env_tags.iter().find(|tag| tag.id == rest) {
                        manager.editing = Some(TagDraft { id: Some(tag.id.clone()), label: tag.label.clone(), tone: tag.tone.clone() });
                        manager.confirm_delete = None;
                        manager.error = None;
                    }
                } else if let Some(tone) = id.strip_prefix("tag-tone:") {
                    if let Some(draft) = manager.editing.as_mut() {
                        draft.tone = tone.to_owned();
                    }
                } else if let Some(rest) = id.strip_prefix("tag-delete:") {
                    manager.confirm_delete = Some(rest.to_owned());
                } else if let Some(rest) = id.strip_prefix("tag-expand:") {
                    // 再点一次收起；同一时刻只展开一个标签的关联连接。
                    manager.expanded = if manager.expanded.as_deref() == Some(rest) { None } else { Some(rest.to_owned()) };
                } else if let Some(rest) = id.strip_prefix("tag-untag:") {
                    if manager.busy || !self.connections.rows.iter().any(|row| row.saved.id == rest) {
                        return true;
                    }
                    manager.busy = true;
                    manager.error = None;
                    self.tag_job = Some(TagJob::Untag { connection: rest.to_owned() });
                } else if let Some(rest) = id.strip_prefix("tag-delete-confirm:") {
                    manager.confirm_delete = None;
                    manager.busy = true;
                    self.tag_job = Some(TagJob::Delete(rest.to_owned()));
                } else {
                    return false;
                }
            }
        }
        true
    }

    /// 标签读写的结果回到模型：成功关闭编辑、换上新列表；失败把原因留在对话框里。
    pub fn finish_tag_job(&mut self, job: &TagJob, result: Result<Vec<EnvTag>, String>) {
        // 删掉的标签/移出的连接在库里已改成无标签；内存里的连接同步改掉，不必整表重读。
        if result.is_ok() {
            match job {
                TagJob::Delete(id) => {
                    for row in &mut self.connections.rows {
                        if row.saved.env == *id {
                            row.saved.env = crate::connections::model::ENV_NONE.to_owned();
                        }
                    }
                    if self.connections.filter_env == *id {
                        self.connections.filter_env.clear();
                    }
                }
                TagJob::Untag { connection } => {
                    if let Some(row) = self.connections.rows.iter_mut().find(|row| row.saved.id == *connection) {
                        row.saved.env = crate::connections::model::ENV_NONE.to_owned();
                    }
                }
                TagJob::Save { .. } => {}
            }
        }
        let saved = matches!(job, TagJob::Save { .. });
        let Some(manager) = self.tag_manager.as_mut() else {
            if let Ok(tags) = result {
                self.apply_env_tags(tags);
            }
            return;
        };
        manager.busy = false;
        match result {
            Ok(tags) => {
                // 移出单条连接不打断正在进行的改名/新建；保存与删除完成后收起编辑。
                if saved || matches!(job, TagJob::Delete(_)) {
                    manager.editing = None;
                }
                if matches!(job, TagJob::Delete(_)) {
                    manager.expanded = None;
                }
                manager.error = None;
                self.apply_env_tags(tags);
            }
            Err(message) => manager.error = Some(message),
        }
    }

    /// 换上新的标签表：筛选栏、连接色块直接读它；已打开的危险确认按新色调重算是否生产，
    /// 视图看到版本号变化后再刷新表数据页与结构页的生产提示。
    pub fn apply_env_tags(&mut self, tags: Vec<EnvTag>) {
        self.env_tags = tags;
        self.env_tags_revision = self.env_tags_revision.wrapping_add(1);
        if let Some(prompt) = self.danger.as_mut() {
            // 按连接此刻的标签重算：确认框打开后连接被移出/换到别的标签时不再沿用旧标签。
            let current = self
                .connections
                .rows
                .iter()
                .find(|row| row.saved.id == prompt.object.connection_id)
                .map(|row| row.saved.env.clone());
            if let Some(env) = current.filter(|env| *env != prompt.env) {
                prompt.env_label = env.clone();
                prompt.env = env;
            }
            prompt.apply_tags(Some(&self.env_tags));
        }
        // 环境标签改名、换色或连接移出标签：既有工作项的展示字段跟上新的连接名/环境。
        self.refresh_connection_display();
    }

    /// 这条连接此刻是否按生产处理：按连接当前的标签和标签表的色调现算，不用打开时的旧值。
    pub fn connection_is_prod(&self, connection_id: &str) -> bool {
        let Some(row) = self.connections.rows.iter().find(|row| row.saved.id == connection_id) else { return false };
        super::danger::env_is_prod(&row.saved.env, Some(&self.env_tags))
    }

    /// 标签名就地校验：空名、保留名与重名都在面板里直接说明，不等后台往返。
    fn check_tag_label(&self, draft: &TagDraft) -> Result<String, String> {
        if draft.label.trim().is_empty() {
            return Err(self.text("tags.nameRequired"));
        }
        let label = crate::connections::model::validate_tag_label(&draft.label)?;
        let duplicate = self
            .env_tags
            .iter()
            .any(|tag| Some(tag.id.as_str()) != draft.id.as_deref() && tag.label.trim().to_lowercase() == label.to_lowercase());
        if duplicate {
            return Err(crate::i18n::fill(&self.text("tags.duplicate"), &[("name", &label)]));
        }
        Ok(label)
    }

    /// 使用某个标签的连接（按名称排序），供标签面板展开查看与移除。
    pub fn tag_connections(&self, id: &str) -> Vec<(String, String)> {
        let mut rows: Vec<(String, String)> = self
            .connections
            .rows
            .iter()
            .filter(|row| row.saved.env == id)
            .map(|row| (row.saved.id.clone(), row.saved.name.clone()))
            .collect();
        rows.sort_by(|a, b| a.1.cmp(&b.1));
        rows
    }

    /// 某个标签被多少条连接使用：删除前告诉用户影响。
    pub fn tag_usage(&self, id: &str) -> usize {
        self.connections.rows.iter().filter(|row| row.saved.env == id).count()
    }

    /// 连接因缺密码或密码被拒而失败：弹出密码输入框。连接表单开着时不弹，表单自己有密码栏。
    pub fn open_password_prompt(&mut self, id: &str, rejected: bool) {
        if self.conn_modal.open || !self.connections.rows.iter().any(|row| row.saved.id == id) {
            return;
        }
        self.password_prompt_epoch += 1;
        self.password_prompt = Some(PasswordPrompt {
            id: id.to_owned(),
            text: String::new(),
            rejected,
            save_password: false,
            epoch: self.password_prompt_epoch,
        });
        self.focused_field = Some(DraftField::PromptPassword);
    }

    /// 密码输入框的命令：用这次输入的密码重连（并重放失败时挂起的动作）、切换记住到钥匙串、取消、或改去编辑连接。
    fn password_command(&mut self, id: &str) -> bool {
        match id {
            "password-toggle-save" => {
                if let Some(prompt) = self.password_prompt.as_mut() {
                    prompt.save_password = !prompt.save_password;
                }
            }
            "password-submit" => {
                if self.password_prompt.as_ref().is_none_or(|prompt| prompt.text.is_empty()) {
                    return true;
                }
                let prompt = self.password_prompt.take().expect("prompt");
                self.clear_prompt_focus();
                let secrets = Secrets {
                    password: prompt.text,
                    save_password: prompt.save_password,
                    ..Secrets::default()
                };
                self.pending_open_secrets = Some((prompt.id.clone(), secrets));
                self.connections.selected = Some(prompt.id.clone());
                // 失败时挂起的动作（展开、打开表、运行查询）随这次连接一起重放；
                // 同一连接上各工作项挂着的动作各按自己的来源与动作重放，不合并成 Expand。
                let mut intents = self.take_connect_retries(&prompt.id);
                if intents.is_empty() {
                    intents.push(super::conn_modal::ConnectIntent::new(prompt.id.clone(), super::conn_modal::ConnectAction::Expand, None));
                }
                for intent in intents {
                    self.queue_connect(intent);
                }
            }
            "password-cancel" => {
                self.password_prompt = None;
                self.clear_prompt_focus();
            }
            "password-edit" => {
                if let Some(prompt) = self.password_prompt.take() {
                    self.clear_prompt_focus();
                    self.connections.selected = Some(prompt.id);
                    self.conn_command("conn-edit");
                }
            }
            _ => return false,
        }
        true
    }

    fn clear_prompt_focus(&mut self) {
        if self.focused_field == Some(DraftField::PromptPassword) {
            self.focused_field = None;
        }
    }

    /// R7：保险库提示条的命令：重试迁移、收起；修订 6 加上设置页的“现在全部迁入”“不再迁移”。
    fn vault_command(&mut self, id: &str) -> bool {
        match id {
            "vault-retry-migration" => {
                if !self.vault_alert.busy() {
                    self.vault_alert.retrying = true;
                    self.enqueue(PendingJob::RetryVaultMigration);
                }
            }
            "vault-migrate-all" => {
                if !self.vault_alert.busy() {
                    self.vault_alert.migrating_all = true;
                    self.enqueue(PendingJob::MigrateAllLegacy);
                }
            }
            "vault-dismiss-legacy" => {
                if !self.vault_alert.busy() {
                    self.vault_alert.dismissing = true;
                    self.enqueue(PendingJob::DismissLegacy);
                }
            }
            "vault-alert-dismiss" => self.vault_alert.dismissed = true,
            _ => return false,
        }
        true
    }

    /// 分组相关的命令入口。菜单、键盘与拖拽都只发这些 id。
    fn group_command(&mut self, id: &str) -> bool {
        match id {
            "group-new" => self.open_group_prompt(None),
            "group-save" => {
                let _ = self.confirm_group_prompt();
            }
            "group-prompt-cancel" => {
                self.group_prompt = None;
            }
            "group-refresh" => self.enqueue(PendingJob::RefreshGroups),
            "group-delete-confirm" => {
                if let Some(group) = self.group_delete.take() {
                    self.pending_group_op = Some(GroupOp::Delete { id: group });
                    self.enqueue(PendingJob::GroupOp);
                }
            }
            "group-delete-cancel" => self.group_delete = None,
            _ => {
                if let Some(rest) = id.strip_prefix("group-conn-up:") {
                    return self.step_connection(rest, -1);
                }
                if let Some(rest) = id.strip_prefix("group-conn-down:") {
                    return self.step_connection(rest, 1);
                }
                if let Some(rest) = id.strip_prefix("group-move-up:") {
                    return self.step_group(rest, -1);
                }
                if let Some(rest) = id.strip_prefix("group-move-down:") {
                    return self.step_group(rest, 1);
                }
                if let Some(rest) = id.strip_prefix("group-conn-drop:") {
                    // 连接 id \u{1} 分组 id（空为未分组） \u{1} 插入位置。
                    let mut parts = rest.split('\u{1}');
                    let (Some(connection), Some(group), Some(index)) = (parts.next(), parts.next(), parts.next()) else { return true };
                    let Ok(index) = index.parse::<usize>() else { return true };
                    let group = if group.is_empty() { None } else { Some(group) };
                    return self.move_connection_to(connection, group, index);
                }
                if let Some(rest) = id.strip_prefix("group-drop:") {
                    let (group, index) = rest.split_once('\u{1}').unwrap_or((rest, ""));
                    let Ok(index) = index.parse::<usize>() else { return true };
                    return self.move_group_to(group, index);
                }
                if let Some(rest) = id.strip_prefix("group-toggle:") {
                    return self.toggle_group(rest);
                }
                if let Some(rest) = id.strip_prefix("group-rename:") {
                    self.open_group_prompt(Some(rest.to_owned()));
                } else if let Some(rest) = id.strip_prefix("group-delete:") {
                    if self.group(rest).is_some() {
                        // 先说明影响，再等第二次确认：连接不会跟着消失。
                        self.group_menu = None;
                        self.group_delete = Some(rest.to_owned());
                    }
                } else if let Some(rest) = id.strip_prefix("group-assign:") {
                    let (connection, group) = rest.split_once('').unwrap_or((rest, ""));
                    let group = if group.is_empty() { None } else { Some(group) };
                    return self.assign_connection_group(connection, group);
                } else {
                    return false;
                }
            }
        }
        true
    }

    // ------------------------------------------------------------ 资源管理器的扁平行

    /// 资源管理器的一条可见行：分组标题 → 组内连接 → 未分组连接，
    /// 每条展开的连接下面接它的树行。渲染只取这个序列的一个窗口。
    pub fn explorer_rows(&self) -> Vec<ExplorerItem> {
        if self.connections.rows.is_empty() {
            // 配置列表还没到手（启动第一帧、单测直接喂目录）时，只画树上已有的行：
            // 键盘与渲染读同一份序列，不会因为缺连接记录就整片空掉。
            if self.nav.empty() {
                return Vec::new();
            }
            return self.nav_rows().into_iter().map(ExplorerItem::Nav).collect();
        }
        let layout = self.group_layout();
        let searching = self.nav_searching();
        // 每条连接的成本只算一次：树行、命中与“被筛选隐藏”一起决定分组标题去留。
        let chunks: Vec<(String, Vec<ExplorerItem>, bool, bool)> = self
            .connections
            .rows
            .iter()
            .map(|row| {
                let id = row.saved.id.clone();
                let (items, hits, hidden) = self.connection_rows(&id);
                (id, items, hits, hidden)
            })
            .collect();
        let chunk_of = |id: &str| chunks.iter().find(|(chunk_id, _, _, _)| chunk_id == id);
        // 分组标题下只放“这一帧确实有行”的连接：被筛选隐藏的整条不出。
        let mut items = Vec::new();
        let error = if self.nav_error.is_empty() { &self.catalog_error } else { &self.nav_error };
        if !error.is_empty() {
            items.push(ExplorerItem::CatalogError { message: error.clone() });
        }
        for (group, members) in &layout.groups {
            let visible: Vec<&(String, Vec<ExplorerItem>, bool, bool)> = members.iter().filter_map(|id| chunk_of(id)).collect();
            let hits = visible.iter().filter(|(_, _, hits, _)| *hits).count();
            // 筛选时组里没有命中就整组隐藏；不筛选时连空组也要留着。
            if searching && hits == 0 {
                continue;
            }
            let collapsed = group.collapsed && !searching;
            items.push(ExplorerItem::Group { id: group.id.clone(), collapsed, members: members.len() });
            if collapsed {
                continue;
            }
            for (_, rows, _, hidden) in visible {
                if *hidden {
                    continue;
                }
                items.extend(rows.iter().cloned());
            }
        }
        for id in &layout.ungrouped {
            if let Some((_, rows, _, hidden)) = chunk_of(id) {
                if !*hidden {
                    items.extend(rows.iter().cloned());
                }
            }
        }
        if searching && !chunks.iter().any(|(_, _, hits, _)| *hits) {
            items.push(ExplorerItem::NoMatch);
        }
        items
    }

    /// 一条连接在资源管理器里的行（连接行 + 可选错误行 + 树行）。
    /// 返回（行, 是否有筛选命中, 是否被筛选整条隐藏）。
    fn connection_rows(&self, id: &str) -> (Vec<ExplorerItem>, bool, bool) {
        let searching = self.nav_searching();
        let nav_rows = self.nav_rows_for(id);
        let hits = nav_rows.iter().any(|row| row.highlight.is_some());
        if searching && !hits {
            return (Vec::new(), false, true);
        }
        let mut items = vec![ExplorerItem::Connection { id: id.to_owned() }];
        if self.connections.status.get(id) == Some(&LinkStatus::Failed) {
            if let Some(reason) = self.connections.failures.get(id).filter(|reason| !reason.trim().is_empty()) {
                items.push(ExplorerItem::ConnectFailed { connection_id: id.to_owned(), reason: reason.clone() });
            }
        }
        if let Some(error) = self
            .nav
            .node(&crate::catalog::hierarchy::connection_node_id(id))
            .and_then(|node| node.error.clone())
        {
            items.push(ExplorerItem::ConnectionError { connection_id: id.to_owned(), error });
        }
        let expanded = (searching || self.nav_connection_expanded(id))
            && self.connections.status.get(id).copied().unwrap_or(LinkStatus::Disconnected) == LinkStatus::Connected;
        if !expanded {
            return (items, hits, false);
        }
        if nav_rows.is_empty() {
            if let Some(key) = self.nav_empty_key(id) {
                if key != "ui.explorer.error" {
                    items.push(ExplorerItem::Note { connection_id: id.to_owned(), key });
                }
            }
            return (items, hits, false);
        }
        items.extend(nav_rows.into_iter().map(ExplorerItem::Nav));
        (items, hits, false)
    }

    /// 每行的真实高度，和渲染阶段读同一份 Metrics。
    pub fn explorer_heights(&self, items: &[ExplorerItem]) -> Vec<f32> {
        let metrics = self.shell.density.metrics();
        items.iter().map(|item| item.height(&metrics)).collect()
    }

    /// 键盘可停留的行，按渲染顺序。
    pub fn explorer_focus_rows(&self) -> Vec<ExplorerRow> {
        focus_rows(&self.sidebar_rows())
    }

    /// 键盘当前行：显式记录优先，否则落在树焦点上（鼠标点树行的老路径）。
    pub fn explorer_current_row(&self) -> Option<ExplorerRow> {
        let rows = self.explorer_focus_rows();
        if let Some(current) = self.explorer_current.clone() {
            // 树焦点被别的入口挪走（跳转定义、鼠标点行）时，以树为准：
            // 资源管理器的当前行不能和屏幕上的选中行说两套话。
            let consistent = match &current {
                ExplorerRow::Node(id) => self.nav.focus() == Some(id.as_str()),
                _ => true,
            };
            if consistent && rows.contains(&current) {
                return Some(current);
            }
        }
        self.nav.focus().map(|id| ExplorerRow::Node(id.to_owned())).filter(|row| rows.contains(row))
    }

    /// 把键盘当前行写进三份状态：分组焦点、连接选择、树焦点各归其位。
    pub fn set_explorer_current(&mut self, row: ExplorerRow) {
        match &row {
            // 分组行与快捷对象只记焦点：菜单与折叠状态各自独立，树上的选中不跟着走。
            ExplorerRow::Group(_) | ExplorerRow::Shortcut(_) => {}
            ExplorerRow::Connection(id) => {
                self.connections.selected = Some(id.clone());
            }
            ExplorerRow::Node(id) => {
                self.nav.set_focus(id);
                self.sync_object_spec_from_focus();
            }
        }
        self.explorer_current = Some(row);
    }

    /// 上下移动：分组标题、连接行与树行在同一条序列里走，不需要先猜层级。
    pub fn explorer_move(&mut self, step: isize) -> Option<String> {
        let rows = self.explorer_focus_rows();
        if rows.is_empty() {
            return None;
        }
        let current = self.explorer_current_row();
        let index = current
            .as_ref()
            .and_then(|row| rows.iter().position(|item| item == row))
            .map(|index| index as isize)
            .unwrap_or(if step > 0 { -1 } else { rows.len() as isize });
        let next = (index + step).clamp(0, rows.len() as isize - 1) as usize;
        let row = rows[next].clone();
        self.reveal_row = Some(row.item_id());
        self.set_explorer_current(row);
        None
    }

    /// Home / End：跳到序列两端。
    pub fn explorer_edge(&mut self, first: bool) -> Option<String> {
        let rows = self.explorer_focus_rows();
        let row = (if first { rows.first() } else { rows.last() }).cloned()?;
        self.reveal_row = Some(row.item_id());
        self.set_explorer_current(row);
        None
    }

    /// 回车：分组折叠/展开，连接按需连接并展开，树节点照原规则打开。
    pub fn explorer_enter(&mut self) -> Option<String> {
        // 没有当前行（启动第一帧、树焦点指向已不可见的行）：回车不做事。
        // 不能再转给 nav_key(Enter)——它又回到这里，死递归撑爆主线程栈。
        let row = self.explorer_current_row()?;
        match row {
            ExplorerRow::Group(id) => {
                self.toggle_group(&id);
                None
            }
            ExplorerRow::Connection(id) => {
                if self.connections.row_status(&id) == LinkStatus::Connected {
                    self.toggle_nav_connection(&id);
                } else {
                    // 失败连接的重试走统一入口：保留失败时挂起的原动作，不降级成 Expand。
                    self.expand_nav_connection(&id);
                    self.retry_or_connect_row(&id);
                }
                None
            }
            ExplorerRow::Node(id) => {
                let action = self.nav.activate(&id);
                let command = self.nav_activation_command(action);
                self.sync_object_spec_from_focus();
                command.or_else(|| Some(format!("nav-focus:{id}")))
            }
            ExplorerRow::Shortcut(key) => Some(format!("shortcut-open:{key}")),
        }
    }

    /// Shift+Enter：当对象树键盘焦点停在表或视图节点时，直接打开表结构。
    /// R5：对象树里 ⌘C 复制当前行的名称，⌥⌘C（`full`）复制完整名称（库.表）。
    /// 分组和连接行复制自己的名字；没有当前行时不动作。
    pub fn explorer_copy_name(&mut self, full: bool) -> Option<String> {
        match self.explorer_current_row()? {
            ExplorerRow::Node(id) => {
                let node = self.nav.node(&id)?;
                match node.kind {
                    NavKind::Object if full => Some(format!("nav-copy-name:{id}")),
                    _ => Some(format!("nav-copy-short:{id}")),
                }
            }
            ExplorerRow::Connection(id) => {
                let name = self.connections.rows.iter().find(|row| row.saved.id == id)?.saved.name.clone();
                self.copy_to_clipboard(name);
                None
            }
            ExplorerRow::Group(id) => {
                let name = self.group(&id)?.name.clone();
                self.copy_to_clipboard(name);
                None
            }
            ExplorerRow::Shortcut(key) => {
                let target = self.shortcut_target(&key)?.clone();
                self.copy_to_clipboard(if full { Self::qualified_name(&target) } else { target.name });
                None
            }
        }
    }

    pub fn explorer_open_structure(&mut self) -> Option<String> {
        let id = match self.explorer_current_row()? {
            ExplorerRow::Node(id) => id,
            ExplorerRow::Shortcut(key) if self.shortcut_target(&key).is_some_and(ObjectTarget::is_relational) => {
                return Some(format!("shortcut-structure:{key}"));
            }
            _ => return None,
        };
        let node = self.nav.node(&id)?;
        let object = node.object()?;
        if !object.opens_data() {
            return None;
        }
        self.sync_object_spec_from_focus();
        Some(format!("nav-open-structure:{id}"))
    }

    /// 左右键：分组折叠/展开，连接展开/收起，树节点沿用展开与回到父节点。
    pub fn explorer_step(&mut self, forward: bool) -> Option<String> {
        let Some(row) = self.explorer_current_row() else {
            // 资源管理器还没有当前行（启动第一帧）：左右键直接落到树上。
            return self.nav_step_direct(forward);
        };
        match row {
            ExplorerRow::Group(id) => {
                let collapsed = self.group(&id).map(|group| group.collapsed).unwrap_or(false);
                // 右方向键展开折叠组，左方向键折叠展开组；没有可折叠的就退回上一行。
                let toggles = if forward { collapsed } else { !collapsed };
                if toggles {
                    self.toggle_group(&id);
                } else if !forward {
                    self.explorer_move(-1);
                }
                None
            }
            ExplorerRow::Connection(id) => {
                let expanded = self.nav_connection_expanded(&id);
                if forward && !expanded {
                    if self.connections.row_status(&id) == LinkStatus::Connected {
                        self.toggle_nav_connection(&id);
                    } else {
                        // 右方向键和鼠标点击/Enter 一样保留失败连接挂起的原动作。
                        self.expand_nav_connection(&id);
                        self.retry_or_connect_row(&id);
                    }
                    None
                } else if !forward && expanded {
                    self.toggle_nav_connection(&id);
                    None
                } else if !forward {
                    self.explorer_move(-1);
                    None
                } else {
                    None
                }
            }
            ExplorerRow::Shortcut(_) => None,
            ExplorerRow::Node(id) => {
                let action = if forward { self.nav.activate(&id) } else { self.nav.retreat(&id) };
                let command = self.nav_activation_command(action);
                self.sync_object_spec_from_focus();
                command
            }
        }
    }

    /// 某一行的下标：跳转定义与键盘定位把行滚进视口时用它算偏移。
    pub fn explorer_index(&self, items: &[ExplorerItem], target: &str) -> Option<usize> {
        items.iter().position(|item| item.id() == target)
    }

    /// 左右键：先看资源管理器当前行（分组、连接），再落到树节点上。
    pub fn nav_step(&mut self, forward: bool) -> Option<String> {
        self.explorer_step(forward)
    }

    fn nav_step_direct(&mut self, forward: bool) -> Option<String> {
        let id = self.nav.focus()?.to_owned();
        let action = if forward { self.nav.activate(&id) } else { self.nav.retreat(&id) };
        let command = self.nav_activation_command(action);
        self.sync_object_spec_from_focus();
        command
    }

    fn nav_activation_command(&mut self, action: NavAction) -> Option<String> {
        match action {
            NavAction::None | NavAction::FocusParent => None,
            NavAction::Load(id) => {
                // 按节点种类分派：库读自己的 schema 清单，其余容器读自己的对象分组。
                self.request_lazy_read(&id);
                // 对象节点按需读列/索引。
                if self.nav.node(&id).map(|node| node.kind) == Some(NavKind::Object) {
                    self.request_nav_details(&id);
                }
                None
            }
            NavAction::OpenData(id) => Some(format!("nav-open-data:{id}")),
            // 触发器、例程、序列等没有表结构页：双击/回车改为查看它的定义（DDL），读不到定义时给出原因。
            NavAction::OpenStructure(id) if self.nav.node(&id).and_then(|node| node.object()).is_some_and(|object| !object.opens_data()) => {
                Some(format!("nav-view-ddl:{id}"))
            }
            NavAction::OpenStructure(id) => Some(format!("nav-open-structure:{id}")),
            NavAction::OpenKeyspace { connection_id, keyspace } => {
                Some(format!("nav-open-keyspace:{connection_id}\u{1}{keyspace}"))
            }
            NavAction::OpenDocuments(id) => Some(format!("nav-open-docs:{id}")),
            NavAction::InsertColumn { object_id, column } => {
                Some(format!("nav-insert-column:{object_id}\u{1}{column}"))
            }
        }
    }

    /// 编辑器里 Ctrl/⌘+点击对象：在对象树里展开到它并选中；表和视图同时打开结构页，
    /// 其它对象（例程、序列、集合……）只定位。树里还没读到这个对象时说明原因，
    /// 表/视图仍按查询页的目录身份（fallback_spec）打开结构页。返回是否在树上定位到了。
    pub fn go_to_definition(
        &mut self,
        connection_id: &str,
        database: &str,
        schema: &str,
        name: &str,
        kind: &str,
        fallback_spec: Option<String>,
    ) -> bool {
        let parsed = crate::catalog::model::parse_kind(kind);
        let found = self
            .nav
            .object_by_key(connection_id, database, schema, name, parsed)
            .or_else(|| {
                self.nav.nodes().find(|node| {
                    node.kind == NavKind::Object
                        && !node.stale
                        && node.connection_id == connection_id
                        && node.database == database
                        && node.schema.eq_ignore_ascii_case(schema)
                        && node.name.eq_ignore_ascii_case(name)
                })
            })
            .cloned();
        let Some(node) = found else {
            self.notice_key = Some("query.definition.notInTree");
            self.notice_detail = name.to_owned();
            if matches!(parsed, crate::catalog::model::ObjectKind::Table | crate::catalog::model::ObjectKind::View) {
                if let Some(spec) = fallback_spec {
                    self.open_item(WorkItemKind::Structure, spec);
                }
            }
            return false;
        };
        if let Some(parent) = node.parent.as_deref() {
            let _ = self.nav.expand(parent);
        }
        self.nav.set_focus(&node.id);
        self.sync_object_spec_from_focus();
        // 定位要看得见：侧栏收起时打开，并让对象树把这一行滚进可见区。
        self.show_object_tree();
        self.reveal_node = Some(node.id.clone());
        let structure = node.engine.workbench() != Workbench::Mongo && node.object().is_some_and(|object| object.opens_data());
        if structure {
            let _ = self.nav_command(&format!("nav-open-structure:{}", node.id));
        }
        true
    }

    /// 活动标签（或盖在上面的对象编辑器）在对象树里对应的位置；没有可定位的对象时为 None。
    pub fn active_reveal_target(&self) -> Option<RevealTarget> {
        if let Some(target) = &self.object_editor_target {
            return Some(target.clone());
        }
        let tab = self.active_tab()?;
        let fallback = || {
            let connection_id = tab.connection_id.clone().filter(|id| !id.is_empty())?;
            Some(match tab.database.clone().filter(|db| !db.is_empty()) {
                Some(database) => RevealTarget::Database { connection_id, database },
                None => RevealTarget::Connection { connection_id },
            })
        };
        match tab.kind {
            WorkItemKind::Table | WorkItemKind::Structure => {
                match tab.spec.as_deref().and_then(ObjectTarget::parse) {
                    Some(target) => Some(RevealTarget::Object {
                        connection_id: target.connection_id,
                        database: target.database,
                        schema: target.schema,
                        name: target.name,
                        kinds: vec![crate::catalog::model::ObjectKind::Table, crate::catalog::model::ObjectKind::View],
                    }),
                    None => fallback(),
                }
            }
            WorkItemKind::Overview => {
                let target = crate::app::views::overview::OverviewTarget::parse(tab.spec.as_deref()?)?;
                let connection_id = target.connection_id;
                Some(if target.database.is_empty() {
                    RevealTarget::Connection { connection_id }
                } else if target.schema.is_empty() || !target.engine.shows_schemas() {
                    RevealTarget::Database { connection_id, database: target.database }
                } else {
                    RevealTarget::Schema { connection_id, database: target.database, schema: target.schema }
                })
            }
            WorkItemKind::Redis => {
                let spec = tab.spec.as_deref()?;
                let mut parts = spec.split('|');
                let connection_id = parts.next().filter(|id| !id.is_empty())?.to_owned();
                let keyspace = parts.nth(1).map(|db| db.trim().trim_start_matches("db")).filter(|db| !db.is_empty()).unwrap_or("0").to_owned();
                Some(RevealTarget::Keyspace { connection_id, keyspace })
            }
            WorkItemKind::Query | WorkItemKind::Admin | WorkItemKind::Mongo => fallback(),
        }
    }

    /// 侧栏定位按钮与命令是否可用。
    pub fn can_reveal_active_tab(&self) -> bool {
        self.active_reveal_target().is_some()
    }

    /// 在对象树里定位活动标签：先清除搜索过滤，展开祖先并按需懒加载，聚焦、滚动并短暂高亮。
    /// 目标所在的分组/库还没读时先定位到最近的已知祖先，读回后再定位一次。
    pub fn reveal_active_tab(&mut self) -> bool {
        let Some(target) = self.active_reveal_target() else {
            self.notice_key = Some("ui.explorer.locateNone");
            self.notice_detail.clear();
            return false;
        };
        if self.nav_searching() || !self.nav.query().is_empty() {
            self.clear_object_filter();
        }
        self.pending_reveal = None;
        self.reveal_target(&target)
    }

    /// 目录读回后：定位还在等这次读取就再走一次。
    pub fn retry_pending_reveal(&mut self) -> bool {
        let Some(target) = self.pending_reveal.take() else { return false };
        self.reveal_target(&target)
    }

    pub(super) fn reveal_target(&mut self, target: &RevealTarget) -> bool {
        use crate::catalog::hierarchy::{connection_node_id, database_node_id, group_node_id, keyspace_node_id, schema_node_id};
        let connection_id = target.connection_id().to_owned();
        if !self.connections.rows.iter().any(|row| row.saved.id == connection_id) {
            self.notice_key = Some("ui.explorer.locateNone");
            self.notice_detail.clear();
            return false;
        }
        let engine = self.nav.node(&connection_node_id(&connection_id)).map(|node| node.engine);
        // 由深到浅的候选：第一个在树上存在的就是落点。
        let mut chain: Vec<String> = Vec::new();
        let mut exact: Option<String> = None;
        match target {
            RevealTarget::Connection { .. } => {}
            RevealTarget::Keyspace { keyspace, .. } => chain.push(keyspace_node_id(&connection_id, keyspace)),
            RevealTarget::Database { database, .. } => {
                if engine.is_none_or(|engine| engine.shows_databases()) {
                    chain.push(database_node_id(&connection_id, database));
                }
            }
            RevealTarget::Schema { database, schema, .. } => {
                chain.push(schema_node_id(&connection_id, database, schema));
                chain.push(database_node_id(&connection_id, database));
            }
            RevealTarget::Object { database, schema, name, kinds, .. } => {
                exact = kinds
                    .iter()
                    .find_map(|kind| self.nav.object_by_key(&connection_id, database, schema, name, *kind))
                    .or_else(|| {
                        self.nav.nodes().find(|node| {
                            node.kind == NavKind::Object
                                && !node.stale
                                && node.connection_id == connection_id
                                && node.database == *database
                                && node.schema.eq_ignore_ascii_case(schema)
                                && node.name.eq_ignore_ascii_case(name)
                                && node.object_kind.is_some_and(|kind| kinds.contains(&kind))
                        })
                    })
                    .map(|node| node.id.clone());
                for kind in kinds {
                    chain.push(group_node_id(&connection_id, database, schema, *kind));
                }
                if !schema.is_empty() {
                    chain.push(schema_node_id(&connection_id, database, schema));
                }
                chain.push(database_node_id(&connection_id, database));
            }
        }
        let object_target = matches!(target, RevealTarget::Object { .. });
        // 库/模式/键空间本身就是目标：最深的候选在树上即命中。
        let exact_hit = match target {
            RevealTarget::Connection { .. } => true,
            RevealTarget::Object { .. } => exact.is_some(),
            _ => chain.first().is_some_and(|id| self.nav.node(id).is_some()),
        };
        let landing = exact.or_else(|| chain.iter().find(|id| self.nav.node(id).is_some()).cloned());
        // 对象还没读到：所在分组或库没读过就按需读取（或正在读），读回后再定位。
        let mut waiting = false;
        if object_target && !exact_hit {
            if let Some(id) = &landing {
                if self.nav.needs_group(id) || self.nav.needs_database(id) {
                    self.request_lazy_read(id);
                    waiting = true;
                } else if self.nav.node(id).is_some_and(|node| node.loading) {
                    waiting = true;
                }
            }
        }
        if waiting {
            self.pending_reveal = Some(target.clone());
        }
        self.show_object_tree();
        self.shell.focus = FocusTarget::Sidebar;
        let row = match landing {
            Some(id) => {
                self.expand_nav_connection(&connection_id);
                if let Some(parent) = self.nav.node(&id).and_then(|node| node.parent.clone()) {
                    let _ = self.nav.expand(&parent);
                }
                // 正在为定位读取的分组/库展开着，读回的对象直接可见。
                if waiting {
                    let _ = self.nav.expand(&id);
                }
                ExplorerRow::Node(id)
            }
            None => ExplorerRow::Connection(connection_id.clone()),
        };
        let item = row.item_id();
        self.set_explorer_current(row);
        self.reveal_row = Some(item.clone());
        self.reveal_flash = Some((item, std::time::Instant::now()));
        if !exact_hit && !waiting {
            self.notice_key = Some("query.definition.notInTree");
            self.notice_detail = target.name().to_owned();
        }
        true
    }

    /// 定位高亮是否还在显示期内。
    pub fn reveal_flash_active(&self, item_id: &str) -> bool {
        self.reveal_flash
            .as_ref()
            .is_some_and(|(id, at)| id == item_id && at.elapsed() < REVEAL_FLASH)
    }

    /// 对象/列/索引动作的规格。菜单、键盘和右键都从这里取同一份身份。
    fn nav_spec(&self, node_id: &str) -> Option<String> {
        let node = self.nav.node(node_id)?;
        let object = match node.kind {
            NavKind::Column | NavKind::Index => {
                let group = node.parent.as_deref().and_then(|parent| self.nav.node(parent))?;
                let object = group.parent.as_deref().and_then(|object| self.nav.node(object))?;
                object.clone()
            }
            _ => node.clone(),
        };
        let object = self.normalize_nav_node(object);
        let environment = self.nav_environment(&object.connection_id);
        nav::spec_for(&object, &environment)
    }

    /// 把文本并入当前查询草稿。没有查询项时新建一条草稿，照旧不执行。
    fn insert_into_draft(&mut self, text: String) -> bool {
        if text.is_empty() {
            return false;
        }
        let Some(tab_id) = self
            .active_tab()
            .filter(|tab| tab.kind.is_query())
            .map(|tab| tab.id.clone())
        else {
            // 没有活动查询项就开一条带这段文本的草稿；照旧不执行。
            self.open_query_draft(text, false);
            self.shell.page = AppPage::Workspace;
            self.shell.focus = FocusTarget::Editor;
            return true;
        };
        if let Some(tab) = self.tabs.iter_mut().find(|item| item.id == tab_id) {
            tab.draft = nav::append_text(&tab.draft, &text);
            self.shell.page = AppPage::Workspace;
            self.shell.focus = FocusTarget::Editor;
            return true;
        }
        false
    }

    fn nav_command(&mut self, id: &str) -> bool {
        if id == "nav-refresh" {
            self.request_nav_refresh(None);
            return true;
        }
        // 资源管理器里连接失败那一行的两个出口：再连一次（保留失败时挂起的原动作），或打开这条连接的编辑表单。
        if let Some(connection) = id.strip_prefix("nav-connect-retry:") {
            if self.connections.rows.iter().any(|row| row.saved.id == connection) {
                self.retry_or_connect_row(connection);
            }
            return true;
        }
        if let Some(connection) = id.strip_prefix("nav-connect-edit:") {
            if self.connections.rows.iter().any(|row| row.saved.id == connection) {
                self.connections.selected = Some(connection.to_owned());
                self.conn_command("conn-edit");
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-retry:") {
            let Some(node) = self.nav.node(rest) else { return true };
            let kind = node.kind;
            let connection_id = node.connection_id.clone();
            let has_kind = node.object_kind.is_some();
            match kind {
                NavKind::Connection => self.request_nav_refresh(Some(connection_id)),
                // 库读失败后重试：只重读这个库的 schema 清单，连接行和别的库不动。
                NavKind::Database => {
                    if self.nav.begin_database(rest) {
                        self.nav_requests.push_back(NavRequest::Database(rest.to_owned()));
                    }
                }
                NavKind::Object => self.request_nav_details(rest),
                // 种类分组只在失败的那一类上重试；加载态也只留在这个分组。
                NavKind::Group if has_kind => {
                    let more = node.paged && !node.unloaded && node.has_more;
                    if more && !node.loading {
                        self.nav.begin_scope(rest);
                        self.nav_requests.push_back(NavRequest::More(rest.to_owned()));
                    } else if self.nav.begin_group(rest) {
                        self.nav_requests.push_back(NavRequest::Group(rest.to_owned()));
                    }
                }
                // 库/模式整段重试仍按范围续读，别把下一页错挂到分组下面。
                _ => {
                    let scope = self.nav_storage_scope(rest);
                    self.nav.begin_scope(&scope);
                    self.nav_requests.push_back(NavRequest::More(scope));
                }
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-more:") {
            let scope = self.nav_storage_scope(rest);
            if self.nav.node(&scope).is_some_and(|node| node.loading) {
                return true;
            }
            self.nav.begin_scope(&scope);
            self.nav_requests.push_back(NavRequest::More(scope));
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-all:") {
            let scope = self.nav_storage_scope(rest);
            if self.nav.node(&scope).is_some_and(|node| node.loading) {
                return true;
            }
            self.nav.begin_scope(&scope);
            self.nav_requests.push_back(NavRequest::All(scope));
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-toggle:") {
            if self.nav.toggle(rest) && self.nav.is_expanded(rest) {
                if self.nav.needs_details(rest) { self.request_nav_details(rest); }
                self.request_lazy_read(rest);
            }
            self.nav.set_focus(rest);
            self.sync_object_spec_from_focus();
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-select-toggle:") {
            // Ctrl/⌘ 点击：只切换多选，焦点跟到这一行；不能多选的行（视图、Redis、Mongo…）只移焦点。
            self.nav.toggle_selection(rest);
            self.nav.set_focus(rest);
            self.explorer_current = Some(ExplorerRow::Node(rest.to_owned()));
            self.sync_object_spec_from_focus();
            return true;
        }
        if id == "nav-select-clear" {
            self.nav.clear_selection();
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-focus:") {
            self.nav.set_focus(rest);
            self.explorer_current = Some(ExplorerRow::Node(rest.to_owned()));
            self.sync_object_spec_from_focus();
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-open-data:") {
            let Some(node) = self.nav.node(rest).cloned() else {
                // 节点已经不在树上（刷新后删除）：保留选择并说明原因。
                self.notice_key = Some("catalog.tree.staleObject");
                self.notice_detail.clear();
                return true;
            };
            let Some(object) = self.nav_target(rest) else {
                self.notice_key = Some("catalog.tree.staleObject");
                self.notice_detail.clear();
                return true;
            };
            if node.engine.workbench() == Workbench::Mongo {
                // 集合是文档：走集合浏览器，绝不开关系型表格页。
                let connection_name = self.nav_connection_name(&node.connection_id);
                let spec = nav::mongo_spec(&node.connection_id, &connection_name, &node.database, &node.name);
                self.open_item(WorkItemKind::Mongo, spec);
                return true;
            }
            if !object.opens_data() {
                // 例程、触发器、序列等没有行数据，不能误开数据页。
                self.notice_key = Some("catalog.tree.noData");
                self.notice_detail = node.name.clone();
                return true;
            }
            if let Some(spec) = self.nav_spec(rest) {
                self.open_item(WorkItemKind::Table, spec);
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-open-structure:") {
            if self.nav.node(rest).is_some_and(|node| {
                node.engine.workbench() == Workbench::Mongo || node.object().is_some_and(|object| !object.opens_data())
            }) {
                // 集合、触发器、例程、序列等没有表结构页；菜单和双击/Enter 走同一门控。
                self.notice_key = Some("catalog.tree.noStructure");
                self.notice_detail = self.nav.node(rest).map(|node| node.name.clone()).unwrap_or_default();
                return true;
            }
            if let Some(spec) = self.nav_spec(rest) {
                self.open_item(WorkItemKind::Structure, spec);
            } else {
                self.notice_key = Some("catalog.tree.staleObject");
                self.notice_detail.clear();
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-open-diagram:") {
            if self.nav.node(rest).is_some_and(|node| node.object().is_some_and(|object| !object.opens_data())) {
                self.notice_key = Some("catalog.tree.noStructure");
                self.notice_detail = self.nav.node(rest).map(|node| node.name.clone()).unwrap_or_default();
                return true;
            }
            self.nav.set_focus(rest);
            self.sync_object_spec_from_focus();
            self.open_diagram_from_object();
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-copy-name:") {
            // 库/模式行复制自己的名字；对象行仍按引擎层级写限定名；连接行用当前清单里的展示名。
            let text = match self.nav.node(rest).map(|node| (node.kind, node.name.clone(), node.stale)) {
                Some((NavKind::Database | NavKind::Schema, name, false)) => Some(name),
                Some((NavKind::Connection, _, false)) => Some(self.nav_connection_name(rest)),
                Some((NavKind::Object, _, false)) => self.nav_target(rest).map(|object| nav::qualified_name(&object)),
                _ => None,
            };
            match text {
                Some(text) => self.copy_to_clipboard(text),
                None => {
                    self.copied.clear();
                    self.notice_key = Some("catalog.tree.staleObject");
                    self.notice_detail.clear();
                }
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-copy-short:") {
            // ⌘C：只复制这一行自己的名字（对象不带库/模式前缀）；连接根节点按当前连接清单取展示名。
            let node = self.nav.node(rest).map(|node| (node.kind, node.name.clone(), node.connection_id.clone(), node.stale));
            let name = match node {
                Some((NavKind::Connection, _, connection_id, false)) => self.nav_connection_name(&connection_id),
                Some((_, name, _, false)) => name,
                _ => String::new(),
            };
            if !name.is_empty() {
                self.copy_to_clipboard(name);
            } else {
                self.notice_key = Some("catalog.tree.staleObject");
                self.notice_detail.clear();
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-copy-column:") {
            match self.nav.node(rest) {
                Some(node) if !node.stale => {
                    let name = node.name.clone();
                    self.copy_to_clipboard(name);
                }
                _ => {
                    self.copied.clear();
                    self.notice_key = Some("catalog.tree.staleObject");
                    self.notice_detail.clear();
                }
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-insert-object:") {
            match self.nav_target(rest) {
                Some(object) => {
                    self.insert_into_draft(nav::insert_object_text(&object));
                }
                None => {
                    self.notice_key = Some("catalog.tree.staleObject");
                    self.notice_detail.clear();
                }
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-insert-select:") {
            match self.nav_target(rest) {
                Some(object) => {
                    self.insert_into_draft(nav::select_text(&object));
                }
                None => {
                    self.notice_key = Some("catalog.tree.staleObject");
                    self.notice_detail.clear();
                }
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-insert-column:") {
            // 对象 id 本身含分隔符，列名取最后一段。
            let (object_id, column) = rest.rsplit_once('\u{1}').unwrap_or((rest, ""));
            let column = if column.is_empty() {
                self.nav.node(object_id).map(|node| node.name.clone()).unwrap_or_default()
            } else {
                column.to_owned()
            };
            if self.nav.node(object_id).is_none() || column.is_empty() {
                self.notice_key = Some("catalog.tree.staleObject");
                self.notice_detail.clear();
                return true;
            }
            self.insert_into_draft(nav::insert_column_text(&column));
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-open-keyspace:") {
            let (connection_id, keyspace) = rest.rsplit_once('\u{1}').unwrap_or((rest, "0"));
            let name = self.nav_connection_name(connection_id);
            self.open_item(WorkItemKind::Redis, nav::redis_spec(connection_id, &name, keyspace));
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-open-docs:") {
            let Some(node) = self.nav.node(rest) else { return true };
            let connection_name = self.nav_connection_name(&node.connection_id);
            let database = node.database.clone();
            let collection = node.name.clone();
            self.open_item(
                WorkItemKind::Mongo,
                nav::mongo_spec(&node.connection_id, &connection_name, &database, &collection),
            );
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-new-query:") {
            // 空白查询绑定这一行的连接/库；库、模式、分组行也能用，不写 SQL、不执行。
            // 连接名按当前连接清单取：树节点快照里的展示名可能是改名前的旧值。
            let node = self.nav.node(rest).filter(|node| !node.stale).map(|node| {
                (node.connection_id.clone(), self.nav_connection_name(&node.connection_id), node.database.clone(), node.engine)
            });
            match node.filter(|(connection_id, ..)| !connection_id.is_empty()) {
                Some((connection_id, connection_name, database, engine)) => {
                    // 连接行没有库：用这条连接的默认库，而不是空库。
                    let database = if database.is_empty() {
                        self.connections
                            .rows
                            .iter()
                            .find(|row| row.saved.id == connection_id)
                            .and_then(|row| self.default_query_database(&row.saved))
                            .unwrap_or_default()
                    } else {
                        database
                    };
                    self.open_bound_query(
                        String::new(),
                        Some(connection_id),
                        Some(connection_name),
                        Some(database),
                        Some(engine.as_str().to_owned()),
                    );
                }
                None => {
                    self.notice_key = Some("catalog.tree.staleObject");
                    self.notice_detail.clear();
                }
            }
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-view-ddl:") {
            self.open_definition(rest, false);
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-copy-ddl:") {
            self.open_definition(rest, true);
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-refresh-node:") {
            self.refresh_nav_node(rest);
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-insert-template:") {
            let Some((kind, node_id)) = rest.split_once(':').and_then(|(kind, node)| Some((TemplateKind::parse(kind)?, node))) else {
                return true;
            };
            self.begin_template(node_id, kind);
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-danger:") {
            let Some((menu_id, node_id)) = rest.split_once(':') else { return true };
            self.open_danger(menu_id, node_id);
            return true;
        }
        if let Some(rest) = id.strip_prefix("nav-select-sql:") {
            match self.nav_target(rest) {
                Some(object) => {
                    let sql = nav::select_text(&object);
                    let target = self.nav.node(rest).and_then(|node| node.object());
                    let (database, schema) = target
                        .map(|object| (object.database, object.schema))
                        .unwrap_or_default();
                    self.open_bound_query(
                        sql,
                        Some(object.connection_id.clone()),
                        Some(object.connection_name.clone()),
                        Some(database),
                        Some(object.engine.as_str().to_owned()),
                    );
                    let _ = schema;
                }
                None => {
                    self.notice_key = Some("catalog.tree.staleObject");
                    self.notice_detail.clear();
                }
            }
            return true;
        }
        false
    }

    /// 查看 / 复制 DDL：只对读得到定义的关系型对象发起读取；读不到时说明原因，不打开空查看器。
    fn open_definition(&mut self, node_id: &str, copy_only: bool) {
        let Some(node) = self.nav.node(node_id).filter(|node| !node.stale && node.kind == NavKind::Object).cloned() else {
            self.notice_key = Some("catalog.tree.staleObject");
            self.notice_detail.clear();
            return;
        };
        let Some(object) = node.object().map(|object| self.normalize_object_name(object)) else { return };
        if !object.engine.is_relational() || !crate::catalog::definition::ddl_available(object.engine, object.kind) {
            self.notice_key = Some("catalog.tree.noDefinition");
            self.notice_detail = node.name.clone();
            return;
        }
        self.ddl_view = Some(DdlView {
            epoch: next_epoch(),
            node_id: node_id.to_owned(),
            object,
            signature: node.signature.clone(),
            relation: node.relation.clone(),
            copy_only,
            loading: true,
            text: None,
            rebuilt: false,
            missing: Vec::new(),
            error: None,
        });
        self.nav_requests.push_back(NavRequest::Definition(node_id.to_owned()));
    }

    /// 定义读完。只接受当前这一次读取；“复制 DDL”成功时把同一份文本交给剪贴板。
    pub fn definition_loaded(&mut self, epoch: u64, result: Result<crate::catalog::definition::ObjectDdl, String>) {
        let Some(view) = self.ddl_view.as_mut().filter(|view| view.epoch == epoch) else { return };
        view.loading = false;
        match result {
            Ok(ddl) => {
                view.text = Some(ddl.text.clone());
                view.rebuilt = ddl.rebuilt;
                view.missing = ddl.missing;
                view.error = None;
                if view.copy_only {
                    self.ddl_view = None;
                    self.copied = ddl.text.clone();
                    self.clipboard_out = Some(ddl.text);
                    self.notice_key = Some("catalog.ddl.copied");
                    self.notice_detail.clear();
                }
            }
            Err(message) => {
                // 失败只说明原因，不提供复制，也不动剪贴板。
                view.text = None;
                view.error = Some(message.clone());
                if view.copy_only {
                    self.ddl_view = None;
                    self.notice_key = Some("catalog.ddl.failed");
                    self.notice_detail = message;
                }
            }
        }
    }

    /// 视图把编辑器当前的光标/选区（字节偏移）交给模型；SQL 模板按它插入。
    pub fn set_draft_cursor(&mut self, tab_id: &str, from: usize, to: usize) {
        self.draft_cursor = Some((tab_id.to_owned(), from, to));
    }

    /// 复制到系统剪贴板：记下 copied、交给视图写剪贴板，并提示“已复制”。
    pub(crate) fn copy_to_clipboard(&mut self, text: String) {
        self.copied = text.clone();
        self.clipboard_out = Some(text);
        self.notice_key = Some("ui.copied");
        self.notice_detail.clear();
    }

    /// 视图取走要写进系统剪贴板的文本。
    pub fn take_clipboard(&mut self) -> Option<String> {
        self.clipboard_out.take()
    }

    /// “刷新此节点”：只重读这一行的子项，展开状态由稳定的节点 id 保留。
    /// 连接/键空间以及没有对象分组的库（带模式层的引擎、MongoDB）按连接重读；
    /// 库/模式从第一页重读；种类分组只重读这一类。
    pub fn refresh_nav_node(&mut self, node_id: &str) {
        let Some(node) = self.nav.node(node_id).cloned() else {
            self.notice_key = Some("catalog.tree.staleObject");
            self.notice_detail.clear();
            return;
        };
        let whole_connection = match node.kind {
            NavKind::Connection | NavKind::Keyspace => true,
            NavKind::Database => node.engine.shows_schemas() || !node.engine.is_relational(),
            NavKind::Schema => !node.engine.is_relational(),
            _ => false,
        };
        if whole_connection {
            // 结果回来时按这个节点判断失败：失败就保留原子树，原因挂在这里。
            self.nav_node_refresh.insert(node.connection_id.clone(), node_id.to_owned());
            self.request_nav_refresh(Some(node.connection_id.clone()));
            return;
        }
        match node.kind {
            NavKind::Database | NavKind::Schema => {
                if node.loading {
                    return;
                }
                self.nav.begin_scope(node_id);
                self.nav_requests.push_back(NavRequest::Reload(node_id.to_owned()));
            }
            NavKind::Group if node.object_kind.is_some() => {
                if self.nav.begin_group(node_id) {
                    self.nav_requests.push_back(NavRequest::Group(node_id.to_owned()));
                }
            }
            _ => {
                self.notice_key = Some("catalog.tree.actionUnavailable");
                self.notice_detail = node.name.clone();
            }
        }
    }

    /// 生成 SQL 模板。列已经读过就直接插入；否则先按需读列，读完再插入。
    fn begin_template(&mut self, node_id: &str, kind: TemplateKind) {
        let Some(object) = self.nav_target(node_id).filter(|object| object.engine.is_relational() && object.opens_data()) else {
            self.notice_key = Some("catalog.tree.staleObject");
            self.notice_detail.clear();
            return;
        };
        match self.nav.object_columns(node_id) {
            Some(columns) if !columns.is_empty() => self.insert_template(kind, &object, &columns),
            _ => {
                self.pending_template = Some((node_id.to_owned(), kind));
                let loading = self.nav.node(node_id).is_some_and(|node| node.loading);
                if !loading {
                    self.request_nav_details(node_id);
                }
            }
        }
    }

    /// 这个节点有没有等列的模板；视图据此先把编辑器里的最新文本收回草稿。
    pub fn template_waits_for(&self, node_id: &str) -> bool {
        self.pending_template.as_ref().is_some_and(|(id, _)| id == node_id)
    }

    /// 列/索引读完：写进树里；若有等着这一行列的模板，用读到的列生成并插入。
    pub fn nav_details_loaded(
        &mut self,
        node_id: &str,
        columns: Result<Vec<crate::catalog::hierarchy::ColumnInfo>, String>,
        indexes: Result<Vec<crate::catalog::hierarchy::IndexInfo>, String>,
    ) {
        let column_error = columns.as_ref().err().cloned();
        self.nav.set_details(node_id, columns, indexes);
        if !self.template_waits_for(node_id) {
            return;
        }
        let Some((_, kind)) = self.pending_template.take() else { return };
        let columns = self.nav.object_columns(node_id).unwrap_or_default();
        match self.nav_target(node_id) {
            Some(object) if !columns.is_empty() => self.insert_template(kind, &object, &columns),
            _ => {
                self.notice_key = Some("catalog.tree.templateNoColumns");
                self.notice_detail = column_error.unwrap_or_default();
            }
        }
    }

    /// 模板只写草稿，不执行。当前不是查询项时，新开一个绑定这个对象连接与库的查询。
    fn insert_template(&mut self, kind: TemplateKind, object: &ObjectKey, columns: &[(String, bool)]) {
        let text = nav::template_text(kind, object, columns);
        let active = self.active_tab().filter(|tab| tab.kind.is_query()).map(|tab| tab.id.clone());
        if let Some(tab_id) = active {
            // 插在最近一次收回的光标处；有选区时插在选区开头，不替换、不删除选中的文本。
            // 还没有这一项的光标时（例如编辑器尚未创建）按末尾追加。
            let at = self
                .draft_cursor
                .as_ref()
                .filter(|(id, _, _)| *id == tab_id)
                .map(|(_, from, to)| (*from).min(*to));
            let Some(tab) = self.tabs.iter_mut().find(|item| item.id == tab_id) else { return };
            let at = at.unwrap_or(tab.draft.len());
            let (draft, end) = nav::insert_text_at(&tab.draft, at, &text);
            tab.draft = draft;
            // 连续插入时接在刚插入的文本后面。
            self.draft_cursor = Some((tab_id, end, end));
            self.shell.page = AppPage::Workspace;
            self.shell.focus = FocusTarget::Editor;
        } else {
            self.open_bound_query(
                text,
                Some(object.connection_id.clone()),
                Some(object.connection_name.clone()),
                Some(object.database.clone()),
                Some(object.engine.as_str().to_owned()),
            );
        }
    }

    /// 打开危险操作确认层。只接受关系型连接里的表/视图，种类不符时说明原因。
    fn open_danger(&mut self, menu_id: &str, node_id: &str) {
        let Some(object) = self.nav_target(node_id) else {
            self.notice_key = Some("catalog.tree.staleObject");
            self.notice_detail.clear();
            return;
        };
        if !object.engine.is_relational() {
            self.notice_key = Some("catalog.tree.relationalOnly");
            self.notice_detail = object.name.clone();
            return;
        }
        let Some(kind) = DangerKind::from_menu(menu_id, object.kind) else {
            self.notice_key = Some("catalog.tree.actionUnavailable");
            self.notice_detail = object.name.clone();
            return;
        };
        if self.danger.as_ref().is_some_and(DangerPrompt::in_flight) || self.danger_background.iter().any(|prompt| prompt.object == object) {
            self.notice_key = Some("writes.running");
            self.notice_detail = object.name.clone();
            return;
        }
        let env = self.nav_environment(&object.connection_id);
        let prompt = DangerPrompt::new(kind, node_id, object, &env);
        self.focused_field = if kind == DangerKind::Rename {
            Some(DraftField::DangerNewName)
        } else if prompt.prod {
            Some(DraftField::DangerConfirm)
        } else {
            None
        };
        self.danger = Some(prompt);
    }

    /// 视图取走确认层要做的一步异步工作。
    pub fn take_danger_request(&mut self) -> Option<(DangerStep, DangerPrompt)> {
        let prompt = self.danger.as_mut()?;
        let step = prompt.take_request()?;
        Some((step, prompt.clone()))
    }

    /// 计划与标签表读完。确认层已关闭或换了一次时丢弃。
    pub fn danger_planned(&mut self, epoch: u64, tags: Option<Vec<crate::connections::model::EnvTag>>, result: Result<crate::ddl::Plan, String>) {
        let Some(prompt) = self.danger.as_mut().filter(|prompt| prompt.epoch == epoch) else { return };
        prompt.apply_tags(tags.as_deref());
        prompt.apply_plan(result);
    }

    /// 按编号取出发起的那一次；第二项说明确认层是不是还开着。
    fn claim_danger(&mut self, epoch: u64) -> Option<(DangerPrompt, bool)> {
        if let Some(prompt) = self.danger.take_if(|prompt| prompt.epoch == epoch) {
            return Some((prompt, true));
        }
        let index = self.danger_background.iter().position(|prompt| prompt.epoch == epoch)?;
        Some((self.danger_background.remove(index), false))
    }

    /// 没有全部成功：确认层开着就留在里面说明，收起了就用通知。
    fn danger_unfinished(&mut self, prompt: DangerPrompt, open: bool) {
        if prompt.unknown {
            self.request_nav_refresh(Some(prompt.object.connection_id.clone()));
        }
        if open {
            self.danger = Some(prompt);
            return;
        }
        self.notice_key = Some(if prompt.unknown { "catalog.danger.unknownLater" } else { "catalog.danger.failedLater" });
        self.notice_detail = format!("{} · {}", prompt.object.name, prompt.error_text(self.locale()).unwrap_or_default());
    }

    /// 执行没有收到结果：可能已经生效，不说成失败。
    pub fn danger_interrupted(&mut self, epoch: u64) {
        let Some((mut prompt, open)) = self.claim_danger(epoch) else { return };
        let message = crate::i18n::fill(&self.text("writes.interrupted"), &[("target", &prompt.object.name)]);
        prompt.interrupt(message);
        self.danger_unfinished(prompt, open);
    }

    /// 执行结束。成功：收起确认层，把这个对象从树上拿掉并重读所属连接；
    /// 失败：数据库原因留在确认层里，树保持执行前的样子。
    pub fn danger_finished(&mut self, epoch: u64, result: Result<crate::ddl::Receipt, String>) -> bool {
        let Some((mut prompt, open)) = self.claim_danger(epoch) else { return false };
        if !prompt.apply_receipt(result) {
            self.danger_unfinished(prompt, open);
            return false;
        }
        match prompt.kind {
            DangerKind::DropTable | DangerKind::DropView => {
                self.forget_cached_object(&prompt.object.connection_id, &prompt.object.database, &prompt.object.schema, &prompt.object.name, prompt.object.kind);
                self.nav.forget(&prompt.node_id);
                self.close_tabs_for_dropped(&prompt.object.connection_id, &prompt.object.database, &prompt.object.schema, &prompt.object.name);
            }
            DangerKind::Rename => {
                self.forget_cached_object(&prompt.object.connection_id, &prompt.object.database, &prompt.object.schema, &prompt.object.name, prompt.object.kind);
                self.nav.forget(&prompt.node_id);
                self.retarget_tabs_after_rename(&prompt.object.connection_id, &prompt.object.database, &prompt.object.schema, &prompt.object.name, prompt.new_name.trim());
            }
            DangerKind::Truncate => {}
        }
        self.request_nav_refresh(Some(prompt.object.connection_id.clone()));
        self.notice_key = Some("catalog.danger.done");
        self.notice_detail = prompt.object.name.clone();
        if matches!(self.focused_field, Some(DraftField::DangerConfirm | DraftField::DangerNewName)) {
            self.focused_field = None;
        }
        true
    }

    /// 新建的表落到发起它的标签上；标签已经关掉时只刷新对象树。
    pub fn adopt_created_table(&mut self, tab: Option<&str>, spec: String) {
        let connection = spec.split('|').next().unwrap_or("").to_owned();
        if let Some(tab) = tab.and_then(|id| self.tabs.iter_mut().find(|tab| tab.id == id)).filter(|tab| tab.kind == WorkItemKind::Structure) {
            let shown = tab.spec.take();
            tab.title = spec.split('|').nth(4).unwrap_or("").to_owned();
            tab.spec = Some(spec.clone());
            // 两侧里哪一侧正显示它，哪一侧跟着换目标。
            self.rewrite_shown_specs(|current| (Some(current) == shown.as_deref()).then(|| spec.clone()));
        }
        self.note_recent(WorkItemKind::Structure, &spec);
        if !connection.is_empty() {
            self.request_nav_refresh(Some(connection));
        }
    }

    fn close_tabs_for_dropped(&mut self, connection_id: &str, database: &str, schema: &str, name: &str) {
        self.shortcuts_dropped(connection_id, database, schema, name);
        let doomed_ids: Vec<String> = self
            .tabs
            .iter()
            .filter(|tab| {
                matches!(tab.kind, WorkItemKind::Structure | WorkItemKind::Table)
                    && !tab.uncommitted_cells
                    && tab
                        .spec
                        .as_deref()
                        .and_then(ObjectTarget::parse)
                        .is_some_and(|target| {
                            target.connection_id == connection_id
                                && target.database == database
                                && target.schema == schema
                                && target.name == name
                        })
            })
            .map(|tab| tab.id.clone())
            .collect();
        for id in doomed_ids {
            self.remove_tab(&id);
        }
    }

    fn retarget_tabs_after_rename(&mut self, connection_id: &str, database: &str, schema: &str, old_name: &str, new_name: &str) {
        if new_name.is_empty() {
            return;
        }
        self.shortcuts_renamed(connection_id, database, schema, old_name, new_name);
        let rewrite = |spec: &str| -> Option<String> {
            let mut target = ObjectTarget::parse(spec)?;
            if target.connection_id == connection_id && target.database == database && target.schema == schema && target.name == old_name {
                target.name = new_name.to_owned();
                Some(target.spec())
            } else {
                None
            }
        };
        for tab in &mut self.tabs {
            if matches!(tab.kind, WorkItemKind::Structure | WorkItemKind::Table) {
                if let Some(updated) = tab.spec.as_deref().and_then(rewrite) {
                    tab.title = new_name.to_owned();
                    tab.spec = Some(updated);
                }
            }
        }
        self.rewrite_shown_specs(rewrite);
        if let Some(updated) = self.object_spec.as_deref().and_then(rewrite) {
            self.object_spec = Some(updated);
        }
    }

    fn forget_cached_object(&mut self, connection_id: &str, database: &str, schema: &str, name: &str, kind: crate::catalog::model::ObjectKind) {
        for connection in self.nav_source.iter_mut().filter(|connection| connection.id == connection_id) {
            for database in connection.databases.iter_mut().filter(|item| item.name == database) {
                for scope in database.schemas.iter_mut().filter(|item| item.name == schema) {
                    let before = scope.objects.len();
                    scope.objects.retain(|object| !(object.name == name && object.kind == kind));
                    let removed = before - scope.objects.len();
                    scope.total = scope.total.saturating_sub(removed);
                    for report in scope.kind_reports.iter_mut().filter(|report| report.kind == kind) {
                        report.total = report.total.saturating_sub(removed);
                    }
                }
            }
        }
    }

    pub fn table_dropped(&mut self, connection_id: &str, database: &str, schema: &str, table: &str) {
        self.object_dropped(connection_id, database, schema, table, crate::catalog::model::ObjectKind::Table);
    }

    pub fn object_dropped(&mut self, connection_id: &str, database: &str, schema: &str, name: &str, kind: crate::catalog::model::ObjectKind) {
        self.forget_cached_object(connection_id, database, schema, name, kind);
        let id = self
            .nav
            .object_by_key(connection_id, database, schema, name, kind)
            .map(|node| node.id.clone());
        if let Some(id) = id {
            self.nav.forget(&id);
        }
        self.close_tabs_for_dropped(connection_id, database, schema, name);
        self.notice_key = Some("catalog.danger.done");
        self.notice_detail = name.to_owned();
        if !connection_id.is_empty() {
            self.request_nav_refresh(Some(connection_id.to_owned()));
        }
    }

    pub fn table_renamed(&mut self, connection_id: &str, database: &str, schema: &str, old_name: &str, new_name: &str) {
        let kind = crate::catalog::model::ObjectKind::Table;
        self.forget_cached_object(connection_id, database, schema, old_name, kind);
        let id = self
            .nav
            .object_by_key(connection_id, database, schema, old_name, kind)
            .map(|node| node.id.clone());
        if let Some(id) = id {
            self.nav.forget(&id);
        }
        self.retarget_tabs_after_rename(connection_id, database, schema, old_name, new_name);
        if !connection_id.is_empty() {
            self.request_nav_refresh(Some(connection_id.to_owned()));
        }
    }

    pub fn table_structure_changed(&mut self, connection_id: &str, database: &str, schema: &str, name: &str, is_view: bool) {
        let kind = if is_view { crate::catalog::model::ObjectKind::View } else { crate::catalog::model::ObjectKind::Table };
        let id = self
            .nav
            .object_by_key(connection_id, database, schema, name, kind)
            .map(|node| node.id.clone());
        if let Some(id) = id {
            self.nav.invalidate_details(&id);
            if self.nav.is_expanded(&id) {
                self.request_nav_details(&id);
            }
        }
        if !connection_id.is_empty() {
            self.request_nav_refresh(Some(connection_id.to_owned()));
        }
    }

    /// 对象列表真正按页读取的范围：往上找到库/模式/连接节点。
    fn nav_storage_scope(&self, node_id: &str) -> String {
        let mut current = node_id.to_owned();
        loop {
            let Some(node) = self.nav.node(&current) else { return node_id.to_owned() };
            if node.kind == NavKind::Group && node.paged { return current; }
            match node.kind {
                NavKind::Group | NavKind::Column | NavKind::ColumnGroup | NavKind::Index | NavKind::IndexGroup => {
                    match node.parent.clone() {
                        Some(parent) => current = parent,
                        None => return node_id.to_owned(),
                    }
                }
                _ => return current,
            }
        }
    }

    pub(super) fn nav_connection_name(&self, connection_id: &str) -> String {
        self.lookup_connection_name(connection_id).unwrap_or_else(|| connection_id.to_owned())
    }

    /// 对象树焦点行对应的连接目标摘要：没有活动页签时供状态栏与顶栏回落显示，
    /// 连接名按当前连接清单归一化，不沿用树节点快照里的旧名。
    pub(super) fn nav_focus_connection_display(&self) -> Option<(String, String, String, String)> {
        let node = self.nav.focus_node().filter(|node| !node.connection_id.is_empty())?;
        let name = self.nav_connection_name(&node.connection_id);
        Some((node.connection_id.clone(), node.engine.as_str().to_owned(), name, node.database.clone()))
    }

    /// 当前连接清单里的展示名；清单还没同步时退回目录快照。没有可用名字返回 None。
    fn lookup_connection_name(&self, connection_id: &str) -> Option<String> {
        self.connections
            .rows
            .iter()
            .find(|row| row.saved.id == connection_id)
            .map(|row| row.saved.name.clone())
            .filter(|name| !name.trim().is_empty())
            .or_else(|| {
                self.nav_source
                    .iter()
                    .find(|item| item.id == connection_id)
                    .map(|item| item.name.clone())
                    .filter(|name| !name.trim().is_empty())
            })
    }

    /// 快速打开里的真实表 / 视图。label 用对象名，保证搜索匹配的是对象；
    /// 库、模式与连接放在 detail 里，不干扰排序。
    pub fn catalog_entries(&self) -> Vec<PaletteEntry> {
        self.catalog
            .iter()
            // 断开、删除或连接失败的旧对象不再冒充“当前可打开”；
            // 状态未知时保留（离线读取与测试），状态为已连接时仍要求连接记录存在。
            .filter(|object| self.palette_connection_usable(&object.connection_id))
            .filter(|object| relational_engine(&object.engine))
            .map(|object| {
                let environment = self
                    .connections
                    .rows
                    .iter()
                    .find(|row| row.saved.id == object.connection_id)
                    .map(|row| row.saved.env.clone())
                    .unwrap_or_default();
                // 不再只收窄到表/视图：每类对象按自己的类型标注，打开动作按类型区分。
                let group = palette_object_group(&object.kind);
                let spec = object_spec(object, &environment);
                let id = if matches!(group, "table" | "view") {
                    format!("open-table:{spec}")
                } else {
                    format!("palette-object:{spec}\u{1}{}", object.kind)
                };
                PaletteEntry {
                    id,
                    group,
                    label_key: palette_kind_key(group),
                    label: object.name.clone(),
                    detail: object_detail(object),
                    shortcut: None,
                    blocked: false,
                }
            })
            .collect()
    }

    /// 某一连接下已读取的对象，按对象名做不区分大小写的包含匹配。
    /// 对象树展示索引里的全部关系型对象；当前目录读取只产出表与视图，索引层
    /// 不丢弃其他 kind，留给后续结构工具接入。快速打开再收窄到表与视图。
    pub fn catalog_for(&self, connection_id: &str, filter: &str) -> Vec<&TreeObject> {
        let needle = filter.trim().to_lowercase();
        self.catalog
            .iter()
            .filter(|object| object.connection_id == connection_id)
            .filter(|object| relational_engine(&object.engine))
            .filter(|object| needle.is_empty() || object.name.to_lowercase().contains(&needle))
            .collect()
    }

    /// 连接是否有任何已读取的对象（不受对象筛选影响），用来区分空目录与筛选无命中。
    pub fn has_objects(&self, connection_id: &str) -> bool {
        !self.catalog_for(connection_id, "").is_empty()
    }

    /// 资源管理器按真实元数据分组；筛选词来自独立的 object_filter。
    pub fn object_groups(&self, connection_id: &str) -> Vec<ObjectGroup> {
        let objects = self.catalog_for(connection_id, &self.object_filter);
        group_objects(&objects)
    }

    /// 对象区空态文案：读取失败、目录为空、筛选无命中必须能分辨。
    pub fn object_notice(&self, connection_id: &str) -> Option<&'static str> {
        if !self.object_groups(connection_id).is_empty() {
            return None;
        }
        if !self.catalog_error.is_empty() {
            return Some("ui.explorer.error");
        }
        if !self.has_objects(connection_id) {
            return Some("ui.explorer.noObjects");
        }
        Some("ui.explorer.noMatch")
    }

    /// 目录读取失败的原因；快速打开的“目录失败”与“无命中”靠它分开。
    pub fn palette_error(&self) -> &str {
        if self.nav_error.is_empty() {
            &self.catalog_error
        } else {
            &self.nav_error
        }
    }

    /// 快速打开的空态文案；只在筛选结果为空时调用。
    pub fn palette_empty_key(&self) -> &'static str {
        let scope = self.effective_palette_scope();
        if scope == PaletteScope::Objects {
            return self.object_search_empty_key(super::search::SearchSlotKind::Palette);
        }
        if !self.palette_error().is_empty() {
            return "ui.palette.error";
        }
        if scope == PaletteScope::Saved && self.palette_query.trim().is_empty() && self.saved_entries().is_empty() {
            return "ui.history.emptySaved";
        }
        if scope == PaletteScope::Connections && self.palette_query.trim().is_empty() && self.connections.rows.is_empty() {
            return "ui.explorer.empty";
        }
        // 目录或保存的查询还在读：结果还会变，不能先说没有匹配。
        let reading = match scope {
            PaletteScope::Commands => false,
            PaletteScope::Saved => self.history.loading,
            _ => self.nav_loading > 0,
        };
        if reading {
            return "ui.objectSearch.loading";
        }
        if self.palette_query.trim().is_empty() {
            "ui.palette.empty"
        } else {
            // 有搜索词却没命中：提示调整搜索，不和目录读取失败混用一条文案。
            "ui.palette.noMatch"
        }
    }

    // ------------------------------------------------------------ 工作项上下文

    /// 从活动工作项与连接清单派生唯一的 `WorkspaceContext`；展示字段优先取连接清单的当前值，
    /// 身份字段来自工作项/规格，草稿、结果与暂存不受影响。
    fn workspace_context_for_tab(&self, tab: &WorkItem) -> WorkspaceContext {
        let mut context = WorkspaceContext {
            item_id: Some(tab.id.clone()),
            kind: tab.kind,
            title: tab.title.clone(),
            connection_id: tab.connection_id.clone().unwrap_or_default(),
            connection_name: tab.connection_name.clone().unwrap_or_default(),
            database: tab.database.clone().unwrap_or_default(),
            schema: String::new(),
            object: String::new(),
            engine: tab.engine.clone().unwrap_or_default(),
            env: String::new(),
            read_only: false,
            prod: false,
            missing: false,
            connected: None,
            pending_connect: None,
            running: tab.running,
            uncommitted: tab.uncommitted_cells,
            submitting: tab.submitting_cells,
        };
        match tab.kind {
            WorkItemKind::Table | WorkItemKind::Structure | WorkItemKind::Admin => {
                if let Some(target) = tab.spec.as_deref().and_then(ObjectTarget::parse) {
                    context.connection_id = target.connection_id;
                    context.connection_name = target.connection_name;
                    context.database = target.database;
                    context.schema = target.schema;
                    if matches!(tab.kind, WorkItemKind::Table | WorkItemKind::Structure) {
                        context.object = target.name;
                    }
                    if !target.engine.is_empty() {
                        context.engine = target.engine;
                    }
                    context.env = target.environment;
                }
            }
            WorkItemKind::Overview => {
                if let Some(target) = tab.spec.as_deref().and_then(crate::app::views::overview::OverviewTarget::parse) {
                    context.connection_id = target.connection_id;
                    context.connection_name = target.connection_name;
                    context.database = target.database;
                    context.schema = target.schema;
                    context.engine = target.engine.as_str().to_owned();
                    context.env = target.environment;
                }
            }
            WorkItemKind::Redis | WorkItemKind::Mongo => {
                let mut parts = tab.spec.as_deref().unwrap_or_default().splitn(4, '|');
                if let Some(id) = parts.next().map(str::trim).filter(|id| !id.is_empty()) {
                    context.connection_id = id.to_owned();
                }
                if let Some(name) = parts.next().map(str::trim).filter(|name| !name.is_empty()) {
                    context.connection_name = name.to_owned();
                }
                if let Some(db) = parts.next().map(str::trim).filter(|db| !db.is_empty()) {
                    context.database = db.to_owned();
                }
            }
            WorkItemKind::Query => {}
        }
        if let Some(row) = self.connections.rows.iter().find(|row| row.saved.id == context.connection_id) {
            if !row.saved.name.trim().is_empty() {
                context.connection_name = row.saved.name.clone();
            }
            context.env = row.saved.env.clone();
            context.read_only = row.saved.read_only;
        } else if self.connections.loaded && !context.connection_id.trim().is_empty() {
            context.missing = true;
        }
        context.prod = super::danger::env_is_prod(&context.env, Some(&self.env_tags));
        context.connected = (!context.connection_id.trim().is_empty()).then(|| self.connections.connection_health(&context.connection_id));
        context.pending_connect = self.pending_target_connection().and_then(|id| {
            self.connections
                .rows
                .iter()
                .find(|row| row.saved.id == id)
                .map(|row| row.saved.name.clone())
                .filter(|name| !name.trim().is_empty())
                .or(Some(id))
        });
        context
    }

    /// 当前活动工作项的上下文；没有活动工作项时为 None。
    pub fn workspace_context(&self) -> Option<WorkspaceContext> {
        self.active_tab().map(|tab| self.workspace_context_for_tab(tab))
    }

    /// 没有活动工作项时由对象树焦点连接回退的展示上下文（仅用于上下文栏/安全标记，不提供工作项动作）。
    pub fn fallback_workspace_context(&self) -> Option<WorkspaceContext> {
        if self.active_tab().is_some() {
            return None;
        }
        let (connection_id, engine, connection_name, database) = self.nav_focus_connection_display()?;
        // 清单已读完而这条连接不在里面（刚删掉、树还没同步）：没有工作项依赖它，不把它当目标警告。
        if self.connections.loaded && !self.connections.rows.iter().any(|row| row.saved.id == connection_id) {
            return None;
        }
        let mut context = WorkspaceContext {
            item_id: None,
            kind: WorkItemKind::Query,
            title: String::new(),
            connection_id,
            connection_name,
            database: String::new(),
            schema: String::new(),
            object: String::new(),
            engine,
            env: String::new(),
            read_only: false,
            prod: false,
            missing: false,
            connected: None,
            pending_connect: None,
            running: false,
            uncommitted: false,
            submitting: false,
        };
        if let Some(row) = self.connections.rows.iter().find(|row| row.saved.id == context.connection_id) {
            if !row.saved.name.trim().is_empty() {
                context.connection_name = row.saved.name.clone();
            }
            context.env = row.saved.env.clone();
            context.read_only = row.saved.read_only;
            if context.database.trim().is_empty() {
                context.database = database;
            }
        } else {
            context.database = database;
        }
        context.prod = super::danger::env_is_prod(&context.env, Some(&self.env_tags));
        context.connected = (!context.connection_id.trim().is_empty()).then(|| self.connections.connection_health(&context.connection_id));
        Some(context)
    }

    /// 活动工作项上下文优先，其次对象树焦点回退；都没有时为 None。
    pub fn visible_workspace_context(&self) -> Option<WorkspaceContext> {
        self.workspace_context().or_else(|| self.fallback_workspace_context())
    }

    // ------------------------------------------------------------ 共享事务控件（ADR-5）

    /// 当前业务标签的事务目标：查询、网格与结构共享同一连接；其他工作区不画事务控件。
    pub fn transaction_target(&self) -> Option<TransactionTarget> {
        let tab = self.active_tab()?;
        if !matches!(tab.kind, WorkItemKind::Query | WorkItemKind::Table | WorkItemKind::Structure) {
            return None;
        }
        let connection_id = tab.connection_id.clone().filter(|id| !id.trim().is_empty())?;
        let engine = tab.engine.clone().unwrap_or_default();
        if !crate::adapters::is_relational_named(&engine) {
            return None;
        }
        Some(TransactionTarget {
            connection_id,
            connection_name: tab.connection_name.clone().unwrap_or_default(),
            engine,
            database: tab.database.clone().unwrap_or_default(),
        })
    }

    /// 事务命令统一入口：按钮、隔离/模式选项和保存点条目都只排一次请求，由视图执行。
    pub fn request_transaction(&mut self, command: TransactionCommand) -> bool {
        let Some(target) = self.transaction_target() else {
            self.notice_key = Some("transaction.needTarget");
            self.notice_detail.clear();
            return false;
        };
        self.transactions.align(&target.connection_id);
        self.transactions.begin_request();
        self.transaction_request = Some(TransactionRequest { target, command, guard: None, redis_owner: None });
        true
    }

    /// 事务控件与关闭保护的动作分派。返回 false 表示不是这些命令，交回原有分派。
    fn transaction_local(&mut self, id: &str) -> bool {
        match id {
            transaction::SAVEPOINT_MENU => {
                self.transactions.toggle_menu(TransactionMenu::Savepoints);
                true
            }
            transaction::ISOLATION_MENU => {
                self.transactions.toggle_menu(TransactionMenu::Isolation);
                true
            }
            transaction::MODE_MENU => {
                self.transactions.toggle_menu(TransactionMenu::Mode);
                true
            }
            transaction::GUARD_CANCEL => {
                // 提交/回滚已经发出：取消不能假装请求没发生，后台结果仍会写回。
                let in_flight = self.transaction_guard.as_ref().is_some_and(|guard| guard.busy || guard.pending.is_some());
                if !in_flight {
                    self.transaction_guard = None;
                }
                true
            }
            transaction::GUARD_COMMIT => {
                self.guard_decide(GuardDecision::Commit);
                true
            }
            transaction::GUARD_ROLLBACK => {
                self.guard_decide(GuardDecision::Rollback);
                true
            }
            _ => match TransactionCommand::parse(id) {
                Some(command) => {
                    self.request_transaction(command);
                    true
                }
                None => false,
            },
        }
    }

    /// 关闭、断开或安装更新前，把活动事务纳入保护。
    ///
    /// 返回 true 表示流程被拦下：有活动/中止事务就打开逐连接的选择层；存在结果未知的当前事务，
    /// 或更早事务的结果仍未核对（`state` 可能已是 Idle）时直接中止，要求先独立核对——这两种情况
    /// 都不提供“直接离开”的旁路（R10、R11）。
    pub fn open_transaction_guard(&mut self, cause: GuardCause, facts: Vec<GuardFact>) -> bool {
        let followup = match cause {
            GuardCause::Update => GuardFollowup::Update,
            GuardCause::Disconnect => GuardFollowup::Disconnect(facts.iter().find(|fact| fact.state != TransactionState::Idle).map(|fact| fact.connection_id.clone()).unwrap_or_default()),
            _ => GuardFollowup::Quit,
        };
        self.guard_until(cause, facts, followup)
    }

    /// 还开着的 Redis 控制台事务里，符合条件的那些（参数：连接 id、归属标签）。
    pub fn redis_facts(&self, wanted: impl Fn(&str, &str) -> bool) -> Vec<GuardFact> {
        let held = self.redis_transactions.open();
        held.into_iter()
            .filter(|tx| wanted(&tx.connection, &tx.owner))
            .map(|tx| {
                let tab = self.tabs.iter().find(|tab| format!("{}#{}", tab.id, tab.epoch) == tx.owner);
                let saved = self.connections.rows.iter().find(|row| row.saved.id == tx.connection).map(|row| &row.saved);
                GuardFact {
                    connection_name: saved.map(|saved| saved.name.clone()).or_else(|| tab.and_then(|tab| tab.connection_name.clone())).unwrap_or_default(),
                    connection_id: tx.connection,
                    engine: saved.map(|saved| saved.engine.as_str().to_owned()).unwrap_or_default(),
                    database: tx.view.db.to_string(),
                    state: TransactionState::Active,
                    unresolved: false,
                    redis: Some(RedisHold {
                        owner: tx.owner,
                        tab: tab.map(|tab| tab.title.clone()).unwrap_or_default(),
                        queued: tx.view.queued.len(),
                        executing: tx.view.executing,
                    }),
                }
            })
            .collect()
    }

    /// 要关的标签里还有没结束的 Redis 事务：先问，放弃之后再接着关。
    fn redis_holds_tabs(&mut self, ids: &[String]) -> bool {
        let owners: Vec<String> = self.tabs.iter().filter(|tab| ids.contains(&tab.id)).map(|tab| format!("{}#{}", tab.id, tab.epoch)).collect();
        let facts = self.redis_facts(|_, owner| owners.iter().any(|held| held == owner));
        self.guard_until(GuardCause::CloseTab, facts, GuardFollowup::CloseTabs(ids.to_vec()))
    }

    /// 同 [`Self::open_transaction_guard`]，全部确认结束后继续 `followup`。
    pub fn guard_until(&mut self, cause: GuardCause, facts: Vec<GuardFact>, followup: GuardFollowup) -> bool {
        if let Some(sent) = facts.iter().find(|fact| fact.redis.as_ref().is_some_and(|hold| hold.executing)) {
            self.notice_key = Some("transaction.guard.redisExecuting");
            self.notice_detail = sent.connection_name.clone();
            return true;
        }
        if let Some(unknown) = facts.iter().find(|fact| fact.state == TransactionState::Unknown || fact.unresolved) {
            self.notice_key = Some("transaction.guard.unknown");
            self.notice_detail = unknown.connection_name.clone();
            self.transaction_guard = None;
            return true;
        }
        let mut blocked: Vec<GuardFact> = facts.into_iter().filter(|fact| fact.state != TransactionState::Idle).collect();
        if blocked.is_empty() {
            return false;
        }
        let current = blocked.remove(0);
        self.transaction_guard = Some(TransactionGuard { cause, current, queue: blocked, pending: None, busy: false, error: None, followup });
        true
    }

    pub fn guard_open(&self) -> bool {
        self.transaction_guard.is_some()
    }

    /// 保护层里已有提交/回滚在途：取消不生效，按钮也必须禁用。
    pub fn guard_in_flight(&self) -> bool {
        self.transaction_guard.as_ref().is_some_and(|guard| guard.busy || guard.pending.is_some())
    }

    /// 一条普通事务命令的可见回执。只在结果属于当前活动业务标签的连接时写入共享控件：
    /// 执行期间切到别的连接时，旧连接的结果不能挂到新连接的控件上（R5）。
    /// 回执按发起时的连接落点：哪一侧还开着这条连接，哪一侧的事务条就显示它。
    pub fn apply_transaction_result(&mut self, target: &TransactionTarget, command: &TransactionCommand, result: &Result<TransactionEffect, String>) {
        self.land_transaction_result(target, command, result);
        if self.split_on() {
            self.swap_sides();
            self.land_transaction_result(target, command, result);
            self.swap_sides();
        }
    }

    fn land_transaction_result(&mut self, target: &TransactionTarget, command: &TransactionCommand, result: &Result<TransactionEffect, String>) {
        let active = self.transaction_target().map(|target| target.connection_id);
        if active.as_deref() != Some(target.connection_id.as_str()) {
            return;
        }
        self.transactions.align(&target.connection_id);
        match result {
            Ok(effect) => {
                let key = transaction::command_effect_key(command, *effect);
                self.transactions.note(*effect, key, String::new());
                // 事务结束后横幅会收起：回执同时写进状态栏，用户仍能看到“已提交/已回滚”。
                if effect.ends_transaction() {
                    self.notice_key = key;
                    self.notice_detail.clear();
                }
            }
            Err(message) => {
                self.transactions.note_error(message.clone());
                self.notice_key = Some("transaction.command.failed");
                self.notice_detail = message.clone();
            }
        }
    }

    fn guard_decide(&mut self, decision: GuardDecision) {
        let denied = self.text("transaction.guard.notAllowed");
        let Some(guard) = self.transaction_guard.as_mut() else { return };
        if guard.busy || guard.pending.is_some() {
            return;
        }
        if !guard.allows(decision) {
            guard.error = Some(denied);
            return;
        }
        guard.busy = true;
        guard.pending = Some(decision);
        guard.error = None;
        let target = guard.current.target();
        let redis_owner = guard.current.redis.as_ref().map(|hold| hold.owner.clone());
        self.transaction_request = Some(TransactionRequest { target, command: decision.command(), guard: Some(decision), redis_owner });
    }

    /// 关闭保护里当前连接的结果。`Pending` 表示还要问下一条；`Continue` 是所有连接都确认后
    /// 要继续的流程；`Stopped` 表示关闭已中止（失败或未知），状态保留给使用者处理。
    pub fn guard_finished(&mut self, result: Result<TransactionEffect, String>) -> GuardOutcome {
        let unconfirmed = self.text("transaction.guard.unconfirmed");
        let Some(guard) = self.transaction_guard.as_mut() else { return GuardOutcome::Pending };
        match result {
            Ok(effect) => match guard.accept(effect) {
                GuardStep::Next => GuardOutcome::Pending,
                GuardStep::Complete(followup) => {
                    self.transaction_guard = None;
                    GuardOutcome::Continue(followup)
                }
                GuardStep::Mismatch => {
                    guard.busy = false;
                    guard.pending = None;
                    guard.error = Some(unconfirmed);
                    GuardOutcome::Stopped
                }
            },
            Err(message) => {
                guard.busy = false;
                guard.pending = None;
                guard.error = Some(message);
                GuardOutcome::Stopped
            }
        }
    }

    pub fn facts(&self) -> CloseFacts {
        let running = self.running_jobs > 0
            || self.exchange_running
            || self.compare_running
            || self.redis_running
            || self.mongo_running
            || self.tools_writing
            || self.danger.as_ref().is_some_and(DangerPrompt::in_flight)
            || !self.danger_background.is_empty()
            || self.tabs.iter().any(|tab| tab.running || tab.submitting_cells);
        let uncommitted = self.grid_dirty || self.tabs.iter().any(|tab| tab.uncommitted_cells);
        let draft = self.tabs.iter().any(WorkItem::is_draft_dirty);
        CloseFacts { running, uncommitted, draft }
    }

    pub fn tab_facts(&self, id: &str) -> CloseFacts {
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == id) else {
            return CloseFacts { running: false, uncommitted: false, draft: false };
        };
        CloseFacts {
            running: tab.running || tab.submitting_cells,
            uncommitted: tab.uncommitted_cells,
            draft: tab.is_draft_dirty(),
        }
    }

    pub fn request_close_active(&mut self) {
        let Some(id) = self.active_tab.clone() else { return };
        self.request_close_tab(&id);
    }

    pub fn request_close_tab(&mut self, id: &str) {
        if self.tabs.iter().any(|tab| tab.id == id && tab.submitting_cells) {
            self.notice_key = Some("shell.closeGuard.submitting");
            self.notice_detail.clear();
            self.close_prompt = None;
            return;
        }
        if self.redis_holds_tabs(&[id.to_owned()]) {
            return;
        }
        let facts = self.tab_facts(id);
        match evaluate(facts) {
            CloseKind::Allow => self.remove_tab(id),
            kind => {
                self.notice_key = message_key(CloseScope::Tab, kind);
                if !matches!(kind, CloseKind::BlockedRunning) {
                    self.close_prompt = Some(ClosePrompt { scope: CloseScope::Tab, tab_id: Some(id.to_owned()), kind });
                }
            }
        }
    }

    pub fn allow_system_close(&mut self) -> bool {
        if self.release_close {
            self.release_close = false;
            return true;
        }
        if self.tabs.iter().any(|tab| tab.submitting_cells) {
            self.notice_key = Some("shell.closeGuard.windowSubmitting");
            self.notice_detail.clear();
            return false;
        }
        let facts = self.facts();
        match evaluate(facts) {
            CloseKind::Allow => true,
            kind => {
                self.notice_key = message_key(CloseScope::Window, kind);
                if let CloseKind::Confirm { .. } = kind {
                    self.close_prompt = Some(ClosePrompt { scope: CloseScope::Window, tab_id: None, kind });
                }
                false
            }
        }
    }

    /// 更新检查的唯一入口。关闭自动检查时直接返回 false，不发起网络检查；
    /// 开启时只在这里记账，真正的检查任务由调用方在返回 true 后启动。
    pub fn begin_update_check(&mut self) -> bool {
        if !self.settings.auto_check_updates || !self.update.begin_check(false) {
            return false;
        }
        self.update_checks = self.update_checks.saturating_add(1);
        self.update_job = Some(super::update::UpdateJob::Check);
        true
    }

    /// 用户点“检查更新”：不看自动检查开关；正在检查、下载或待重启时不重复发起。
    pub fn begin_manual_update_check(&mut self) -> bool {
        if !self.update.begin_check(true) {
            return false;
        }
        self.update_checks = self.update_checks.saturating_add(1);
        self.update_job = Some(super::update::UpdateJob::Check);
        true
    }

    /// 下载并安装：先过“没有运行中的任务、没有未提交修改”的门禁，再排下载任务。
    /// 被挡住时原因同时写在更新卡片与状态栏上，当前版本不动。
    pub fn request_update_download(&mut self) -> Result<(), &'static str> {
        self.request_update_install()?;
        if !self.update.can_install(&self.update_route) || !self.update.begin_download() {
            return Err("update.unavailable");
        }
        self.update_job = Some(super::update::UpdateJob::Download);
        Ok(())
    }

    pub fn request_update_install(&mut self) -> Result<(), &'static str> {
        if self.tabs.iter().any(|tab| tab.submitting_cells) {
            let key = "shell.update.submitting";
            self.notice_key = Some(key);
            if self.update.offer.is_some() {
                self.update.fail(self.text(key));
            }
            return Err(key);
        }
        match update_block_key(self.facts()) {
            None => Ok(()),
            Some(key) => {
                self.notice_key = Some(key);
                if self.update.offer.is_some() {
                    self.update.fail(self.text(key));
                }
                Err(key)
            }
        }
    }

    fn choose_stay(&mut self) {
        self.close_prompt = None;
        self.close_batch.clear();
    }

    fn choose_leave(&mut self) {
        let Some(prompt) = self.close_prompt.take() else { return };
        match prompt.scope {
            CloseScope::Tab => {
                if let Some(id) = prompt.tab_id {
                    self.remove_tab(&id);
                    self.close_batch.retain(|queued| queued != &id);
                    self.close_next_queued();
                }
            }
            CloseScope::Window => self.release_close = true,
        }
    }

    fn remove_tab(&mut self, id: &str) {
        let index = self.tabs.iter().position(|tab| tab.id == id);
        let removed = self.tabs.iter().find(|tab| tab.id == id).cloned();
        // 工作项关闭：它名下等待连接/重试的动作一并作废，连接结果不再落到任何其他页签。
        if let Some(epoch) = removed.as_ref().map(|tab| tab.epoch) {
            let owns = |intent: &ConnectIntent| {
                intent.origin.as_ref().is_some_and(|origin| origin.work_item == id && origin.epoch == epoch)
            };
            self.connect_intents.retain(|intent| !owns(intent));
            self.connect_retry_extra.retain(|intent| !owns(intent));
            if self.connect_retry.as_ref().is_some_and(owns) {
                self.connect_retry = None;
            }
        }
        // 走到这里的 Redis 事务已经放弃或失效：记录不再留着。
        if let Some(tab) = &removed {
            self.redis_transactions.forget_owner(&format!("{}#{}", tab.id, tab.epoch));
        }
        // 关的是另一侧的标签：在那一侧里挑邻居，做完换回来，不把用户带过去。
        let side = removed.as_ref().map_or(self.side(), |tab| tab.side);
        let away = self.split_on() && side != self.side();
        if away {
            self.swap_sides();
        }
        self.drop_tab(id, index, removed);
        if away && self.split_on() && self.side() == side {
            self.swap_sides();
        }
        self.settle_split();
    }

    fn drop_tab(&mut self, id: &str, index: Option<usize>, removed: Option<WorkItem>) {
        self.tabs.retain(|tab| tab.id != id);
        self.relabel_query_tabs();
        if self.active_tab.as_deref() != Some(id) {
            // 关闭的不是当前项：只有它正好被当前工具显示时才重新绑定视图。
            if let Some(removed) = removed {
                if self.view_shows(&removed) {
                    let page = self.shell.page;
                    self.rebind_to_active();
                    if !matches!(page, AppPage::Workspace | AppPage::Structure) {
                        self.shell.page = page;
                    }
                }
            }
            return;
        }
        // 桌面习惯：优先激活右侧邻居，其次左侧；都带未提交暂存时先不切换。
        let next = self.pick_neighbour(index);
        self.active_tab = None;
        let page = self.shell.page;
        match next {
            Some((next, kind, spec)) => {
                self.show_item(&next, kind, spec);
                // 用户可能正停在设置/历史/对比页，只在工作页上跟随标签切换。
                if !matches!(page, AppPage::Workspace | AppPage::Structure) {
                    self.shell.page = page;
                }
            }
            None => {
                self.reset_work_view();
                if page == AppPage::Structure {
                    self.shell.page = AppPage::Workspace;
                }
                if !self.tabs.is_empty() && !self.split_on() {
                    self.notice_key = Some("shell.tabs.pendingCells");
                }
            }
        }
    }

    /// 关闭当前项后选一个邻居：优先右侧邻居，其次左侧邻居。表数据页签独立持有网格，
    /// 切换已不会清空暂存，不再因为别处有未提交修改而改变选择规则。
    fn pick_neighbour(&self, index: Option<usize>) -> Option<(String, WorkItemKind, Option<String>)> {
        let index = index?.min(self.tabs.len());
        // 分屏时只在同一侧里挑。
        let (before, after) = self.tabs.split_at(index);
        let near = |tab: &&WorkItem| tab.side == self.side();
        after.iter().find(near).or_else(|| before.iter().rev().find(near)).map(|tab| (tab.id.clone(), tab.kind, tab.spec.clone()))
    }

    /// 当前标签离开了这一侧：改显示邻居，没有邻居时清空这一侧。
    pub(super) fn show_neighbour(&mut self, index: usize) {
        let next = self.pick_neighbour(Some(index));
        self.active_tab = None;
        match next {
            Some((id, kind, spec)) => self.show_item(&id, kind, spec),
            None => self.reset_work_view(),
        }
    }

    fn view_shows(&self, item: &WorkItem) -> bool {
        if self.tool != item.kind.tool() {
            return false;
        }
        match item.kind {
            WorkItemKind::Table | WorkItemKind::Structure | WorkItemKind::Admin => {
                self.table_spec.is_some() && self.table_spec == item.spec
            }
            WorkItemKind::Redis => self.redis_spec.is_some() && self.redis_spec == item.spec,
            WorkItemKind::Mongo => self.mongo_spec.is_some() && self.mongo_spec == item.spec,
            WorkItemKind::Overview => self.overview_spec.is_some() && self.overview_spec == item.spec,
            WorkItemKind::Query => false,
        }
    }

    fn rebind_to_active(&mut self) {
        let active = self.active_tab.clone();
        match active {
            Some(id) => {
                let target = self
                    .tabs
                    .iter()
                    .find(|tab| tab.id == id)
                    .map(|tab| (tab.id.clone(), tab.kind, tab.spec.clone()));
                if let Some((id, kind, spec)) = target {
                    self.show_item(&id, kind, spec);
                }
            }
            None => self.reset_work_view(),
        }
    }

    fn reset_work_view(&mut self) {
        self.tool = WorkTool::Query;
        self.table_spec = None;
        self.redis_spec = None;
        self.mongo_spec = None;
        self.overview_spec = None;
        self.shell.focus = FocusTarget::Editor;
    }

    // 批量关闭都跳过固定标签：固定就是“别被顺手关掉”。单个关闭（× 按钮、中键、Ctrl+W）不受影响。
    fn close_others_of(&mut self, target: Option<String>) {
        let Some(id) = target else { return };
        let others: Vec<String> = self.tabs.iter().filter(|tab| tab.id != id && !tab.pinned && self.same_strip(tab, &id)).map(|tab| tab.id.clone()).collect();
        self.close_sequence(others);
    }

    fn close_right_of(&mut self, target: Option<String>) {
        let Some(id) = target else { return };
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else { return };
        let right: Vec<String> = self.tabs.iter().skip(index + 1).filter(|tab| !tab.pinned && self.same_strip(tab, &id)).map(|tab| tab.id.clone()).collect();
        self.close_sequence(right);
    }

    /// 两个标签画在同一条标签条里：分屏时批量关闭只管这一侧。
    fn same_strip(&self, tab: &WorkItem, id: &str) -> bool {
        !self.strips_split() || self.side_of(id) == Some(tab.side)
    }

    /// 拖拽重排标签顺序：固定标签只在固定区内移动，普通标签只在普通区内移动，避免破坏固定区边界。
    pub fn reorder_tab(&mut self, from_id: &str, to_id: &str) -> bool {
        if from_id == to_id {
            return false;
        }
        let Some(from_index) = self.tabs.iter().position(|tab| tab.id == from_id) else { return false };
        let Some(to_index) = self.tabs.iter().position(|tab| tab.id == to_id) else { return false };
        if self.tabs[from_index].pinned != self.tabs[to_index].pinned {
            return false;
        }
        let tab = self.tabs.remove(from_index);
        self.tabs.insert(to_index, tab);
        true
    }

    /// Alt+1..9 按从左到右序号切换标签；越界或无标签时静默忽略。
    pub fn select_tab_index(&mut self, index: usize) -> bool {
        let Some(id) = self.tabs.iter().filter(|tab| self.in_strip(tab)).nth(index).map(|tab| tab.id.clone()) else { return false };
        self.activate_item(&id)
    }

    fn request_close_all(&mut self) {
        let ids: Vec<String> = self.tabs.iter().filter(|tab| !tab.pinned && self.in_strip(tab)).map(|tab| tab.id.clone()).collect();
        self.close_sequence(ids);
    }

    /// 不需要确认就能关的标签：没有未执行草稿、未提交修改，也没有正在执行，并且没有固定。
    pub fn unmodified_tabs(&self) -> Vec<String> {
        self.tabs
            .iter()
            .filter(|tab| !tab.pinned && self.in_strip(tab) && evaluate(self.tab_facts(&tab.id)) == CloseKind::Allow)
            .filter(|tab| self.redis_facts(|_, owner| owner == format!("{}#{}", tab.id, tab.epoch)).is_empty())
            .map(|tab| tab.id.clone())
            .collect()
    }

    /// “关闭全部未修改”：只关不需要确认的标签，有草稿、有修改、正在执行和固定的都留下，不弹确认。
    pub fn close_unmodified(&mut self) {
        for id in self.unmodified_tabs() {
            self.remove_tab(&id);
        }
    }

    pub fn is_pinned(&self, id: &str) -> bool {
        self.tabs.iter().any(|tab| tab.id == id && tab.pinned)
    }

    /// 固定或取消固定。固定标签排在最左侧（固定区内保持固定的先后），取消固定的放在固定区之后的第一个。
    pub fn set_pinned(&mut self, id: &str, pinned: bool) -> bool {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else { return false };
        if self.tabs[index].pinned == pinned {
            return false;
        }
        let mut tab = self.tabs.remove(index);
        tab.pinned = pinned;
        if pinned && self.preview_tab.as_deref() == Some(id) {
            // 固定的标签不再是会被替换的预览标签。
            self.preview_tab = None;
        }
        let boundary = self.tabs.iter().take_while(|tab| tab.pinned).count();
        self.tabs.insert(boundary, tab);
        true
    }

    /// Redis 键浏览器的「在新标签中固定打开」（双击、回车、菜单）：规格 `连接|名称|库|键`。
    /// 同一个键已有标签时只切过去；新建的标签固定在左侧。键名里的 `|` 不会被当成引擎段。
    pub fn open_redis_key(&mut self, spec: &str) -> bool {
        // 键浏览器里的连接名可能还是改名前的展示段：按当前连接清单归一化后再比对固定标签。
        let spec = self.freshen_spec_display(WorkItemKind::Redis, spec.to_owned());
        let parts: Vec<&str> = spec.splitn(4, '|').collect();
        if parts.len() < 4 || parts[0].trim().is_empty() || parts[3].is_empty() {
            return false;
        }
        self.open_item(WorkItemKind::Redis, spec.clone());
        let Some(id) = self.active_tab.clone() else { return false };
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) else { return false };
        if tab.kind != WorkItemKind::Redis || tab.spec.as_deref() != Some(spec.as_str()) {
            return false;
        }
        tab.engine = None;
        self.set_pinned(&id, true);
        true
    }

    /// 会话恢复和外部插入之后把固定标签收拢到左侧，相对顺序不变。
    fn group_pinned(&mut self) {
        if self.tabs.iter().skip_while(|tab| tab.pinned).any(|tab| tab.pinned) {
            self.tabs.sort_by_key(|tab| !tab.pinned);
        }
    }

    /// 逐项关闭：需要确认时停下；确认后从断点继续，运行中的项保留在原位。
    pub(super) fn close_sequence(&mut self, ids: Vec<String>) {
        if self.redis_holds_tabs(&ids) {
            return;
        }
        self.close_batch = ids;
        self.close_next_queued();
    }

    fn close_next_queued(&mut self) {
        while let Some(id) = self.close_batch.first().cloned() {
            if self.tabs.iter().any(|tab| tab.id == id && tab.submitting_cells) {
                self.close_batch.remove(0);
                self.notice_key = Some("shell.closeGuard.submitting");
                self.notice_detail.clear();
                continue;
            }
            match evaluate(self.tab_facts(&id)) {
                CloseKind::Allow => {
                    self.close_batch.remove(0);
                    self.remove_tab(&id);
                }
                CloseKind::BlockedRunning => {
                    self.close_batch.remove(0);
                    self.notice_key = message_key(CloseScope::Tab, CloseKind::BlockedRunning);
                }
                kind => {
                    self.notice_key = message_key(CloseScope::Tab, kind);
                    self.close_prompt = Some(ClosePrompt { scope: CloseScope::Tab, tab_id: Some(id), kind });
                    return;
                }
            }
        }
    }

    /// 打开或聚焦一个异构工作项；同一对象按身份（对象：连接/库/模式/对象名/引擎；
    /// Redis：连接/库号/键；Mongo：连接/库/集合；概览：连接/库/模式/引擎）重复打开只激活已有项，
    /// 复用后刷新连接名、环境等展示字段，不复制或重建草稿、结果与暂存。
    ///
    /// 已有项在另一侧、而当前侧有确认没处理时不打开，返回 false；调用方记下的后续动作要一并放弃。
    pub fn open_item(&mut self, kind: WorkItemKind, spec: String) -> bool {
        // 展示段以当前连接清单为准：目录里带来的旧连接名/环境不能把刚刷新的页签改回去。
        let spec = self.freshen_spec_display(kind, spec);
        let existing = self
            .tabs
            .iter()
            .position(|item| item.kind == kind && same_item_identity(kind, item.spec.as_deref(), &spec));
        if existing.is_some_and(|index| self.side_refused(self.tabs[index].side)) {
            return false;
        }
        self.note_recent(kind, &spec);
        if let Some(index) = existing {
            match kind {
                WorkItemKind::Table | WorkItemKind::Structure | WorkItemKind::Admin => {
                    let tab = &mut self.tabs[index];
                    if let Some(target) = ObjectTarget::parse(&spec) {
                        tab.connection_id = Some(target.connection_id);
                        tab.connection_name = Some(target.connection_name);
                        tab.database = (!target.database.is_empty()).then_some(target.database);
                        tab.engine = Some(target.engine);
                        // 对象规格按身份重绑，展示段跟着新连接名/环境走。
                        tab.spec = Some(spec);
                    }
                }
                WorkItemKind::Redis | WorkItemKind::Mongo | WorkItemKind::Overview => {
                    // 专属规格是它们自己的状态键：只刷新展示段（连接名/环境），不把对象字段写进页签。
                    if let Some((name, environment)) = item_display(kind, &spec) {
                        self.refresh_tab_display(index, &name, &environment);
                    }
                }
                WorkItemKind::Query => {}
            }
            let id = self.tabs[index].id.clone();
            return self.activate_item(&id);
        }
        let title = self.item_title(kind, &spec);
        let id = self.next_item_id(kind);
        let epoch = next_epoch();
        // 目标规格开头几段就是连接、库和引擎；把它一并带进工作项，状态栏与关闭保护看到同一目标。
        let parts: Vec<&str> = spec.split('|').collect();
        let part = |index: usize| {
            parts
                .get(index)
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty())
        };
        let (connection_id, connection_name, database, engine) = match kind {
            // Redis/Mongo 的规格没有引擎段：键/集合名里带 `|` 时多出来的段不能当引擎。
            WorkItemKind::Redis | WorkItemKind::Mongo => (part(0), part(1), part(2), None),
            _ => (part(0), part(1), part(2), part(5)),
        };
        self.tabs.push(WorkItem {
            id: id.clone(),
            epoch,
            title,
            kind,
            spec: Some(spec),
            path: None,
            draft: String::new(),
            last_executed_sql: None,
            saved_sql: None,
            uncommitted_cells: false,
            submitting_cells: false,
            structure_dirty: false,
            cell_note: String::new(),
            running: false,
            connection_id,
            connection_name,
            database,
            engine,
            pinned: false,
            side: self.side(),
        });
        self.activate_item(&id)
    }

    /// 打开对象的规格展示段以当前连接清单为准（连接名、环境）：清单里没有这条连接或规格识别不了时原样返回。
    fn freshen_spec_display(&self, kind: WorkItemKind, spec: String) -> String {
        let Some(connection_id) = item_connection_id(kind, &spec) else { return spec };
        let Some(row) = self.connections.rows.iter().find(|row| row.saved.id == connection_id) else { return spec };
        refresh_item_display(kind, &spec, &row.saved.name, &row.saved.env).unwrap_or(spec)
    }

    /// 激活工作项并把视图、工具与目标一起切到该工作项。表数据页签各自持有独立网格，
    /// 切换不再清空或阻止：选择、筛选、排序、滚动与暂存随页签保留，只在关闭/离开时确认。
    ///
    /// 标签在另一侧、当前侧有确认没处理时返回 false，什么都不变。
    pub fn activate_item(&mut self, id: &str) -> bool {
        let Some((kind, spec, side)) = self
            .tabs
            .iter()
            .find(|item| item.id == id)
            .map(|item| (item.kind, item.spec.clone(), item.side))
        else {
            return false;
        };
        if self.side_refused(side) {
            return false;
        }
        self.show_item(id, kind, spec);
        true
    }

    fn show_item(&mut self, id: &str, kind: WorkItemKind, spec: Option<String>) {
        // 标签在另一侧（同一张表已经在那边打开、跳转返回、标签列表里选中）：换到那一侧显示它。
        if self.split_on() && self.side_of(id).is_some_and(|side| side != self.side()) {
            self.swap_sides();
        }
        // 换到别的工作项时，打开着的右键菜单属于上一个工作项：直接关掉，不让它的动作落到新标签上。
        if self.active_tab.as_deref() != Some(id) {
            self.close_menu();
        }
        // 正在重命名别的标签时切走：按当前输入确认，不丢掉已经输入的名字。
        if self.tab_rename.as_ref().is_some_and(|(renaming, _)| renaming != id) {
            let _ = self.confirm_tab_rename();
        }
        self.active_tab = Some(id.to_owned());
        self.tool = kind.tool();
        self.shell.page = kind.page();
        self.shell.focus = kind.focus();
        self.keyboard_follows = true;
        match kind {
            WorkItemKind::Table | WorkItemKind::Structure | WorkItemKind::Admin => self.table_spec = spec,
            WorkItemKind::Redis => self.redis_spec = spec,
            WorkItemKind::Mongo => self.mongo_spec = spec,
            WorkItemKind::Overview => self.overview_spec = spec,
            WorkItemKind::Query => {
                // 查询项不继承上一个表/专用页面的目标，避免 open-admin、导出等消费者取到旧目标。
                self.table_spec = None;
                self.redis_spec = None;
                self.mongo_spec = None;
            }
        }
    }

    fn cycle_item(&mut self, delta: isize) {
        let ids: Vec<String> = self.tabs.iter().filter(|tab| self.in_strip(tab)).map(|tab| tab.id.clone()).collect();
        if ids.is_empty() {
            return;
        }
        let index = self.active_tab.as_deref().and_then(|active| ids.iter().position(|id| id == active)).unwrap_or(0);
        let len = ids.len() as isize;
        let next = (index as isize + delta).rem_euclid(len) as usize;
        let id = ids[next].clone();
        let _ = self.activate_item(&id);
    }

    fn next_item_id(&self, kind: WorkItemKind) -> String {
        let mut serial = self.tabs.len() + 1;
        loop {
            let id = format!("{}-{serial}", kind.as_str());
            if !self.tabs.iter().any(|item| item.id == id) {
                return id;
            }
            serial += 1;
        }
    }

    fn item_title(&self, kind: WorkItemKind, spec: &str) -> String {
        let field = |index: usize| spec.split('|').nth(index).unwrap_or("").trim().to_owned();
        match kind {
            WorkItemKind::Query => String::new(),
            WorkItemKind::Table | WorkItemKind::Structure => {
                let name = field(4);
                if name.is_empty() {
                    field(1)
                } else {
                    name
                }
            }
            WorkItemKind::Admin => self.text("ui.tool.admin"),
            WorkItemKind::Redis => {
                // 带键的规格（键浏览器里「在新标签中固定打开」）：标题就是键名（键里可以有 `|`）。
                if let Some(key) = spec.splitn(4, '|').nth(3).filter(|key| !key.is_empty()) {
                    return key.to_owned();
                }
                let db = field(2);
                let db = db.trim().trim_start_matches("db");
                if db.is_empty() {
                    field(1)
                } else {
                    format!("{} · db{db}", field(1))
                }
            }
            WorkItemKind::Mongo => field(1),
            WorkItemKind::Overview => crate::app::views::overview::OverviewTarget::parse(spec)
                .map(|target| target.title())
                .unwrap_or_else(|| field(1)),
        }
    }

    fn clear_editor(&mut self) {
        if let Some(tab) = self.active_mut() {
            if !tab.running {
                tab.draft.clear();
            }
        }
    }

    fn load_selected_history(&mut self) {
        let known = self.known_ids();
        let plan = if self.history.section == HistorySection::Saved {
            self.history.plan_saved(&known)
        } else {
            self.history.plan_run(&known)
        };
        if let Some(plan) = plan {
            self.apply_load(plan);
        }
    }

    pub fn apply_load(&mut self, plan: LoadPlan) {
        let _ignored = plan.execute;
        self.loads += 1;
        self.history.loads += 1;
        self.open_query_draft(plan.sql, false);
        if let Some(tab) = self.active_mut() {
            tab.connection_id = plan.connection_id;
            tab.connection_name = Some(plan.connection_name);
            tab.database = plan.database;
            tab.engine = Some(plan.engine);
            tab.last_executed_sql = None;
        }
        if let Some(key) = plan.notice_key {
            self.notice_key = Some(key);
        }
        self.shell.page = AppPage::Workspace;
        self.shell.focus = FocusTarget::Editor;
    }

    fn copy_selected_sql(&mut self) {
        let sql = if let Some(target_id) = self.tab_menu_target.take() {
            self.tabs
                .iter()
                .find(|tab| tab.id == target_id)
                .map(|tab| tab.draft.clone())
                .unwrap_or_default()
        } else if self.shell.page == AppPage::History && self.history.multi_selected() {
            // 多选时 ⌘C / 复制得到含表头的 TSV（SQL 在第一列，其余为连接、库、状态、时间等）。
            self.history.copy_text(|key| self.text(key), None).unwrap_or_default()
        } else if self.history.section == HistorySection::Saved {
            self.history.plan_saved(&self.known_ids()).map(|plan| plan.sql).unwrap_or_default()
        } else if self.shell.page == AppPage::Workspace {
            self.active_tab().map(|tab| tab.draft.clone()).unwrap_or_default()
        } else {
            self.history.plan_run(&self.known_ids()).map(|plan| plan.sql).unwrap_or_default()
        };
        self.copied = sql.clone();
        if !sql.is_empty() {
            self.clipboard_out = Some(sql);
        }
    }

    fn save_history_preview(&mut self) {
        let Some(plan) = self.history.preview_plan(&self.known_ids()) else {
            self.notice_key = Some("history.page.noMatch");
            self.notice_detail.clear();
            return;
        };
        if plan.sql.trim().is_empty() {
            self.notice_key = Some("history.page.needName");
            self.notice_detail.clear();
            return;
        }
        if self.history.save_name.trim().is_empty() {
            let line = plan.sql.lines().find(|line| !line.trim().is_empty()).unwrap_or("query");
            self.history.save_name = line.chars().take(48).collect();
        }
        self.preview_save = Some(crate::query::SaveRequest {
            name: self.history.save_name.trim().to_owned(),
            sql: plan.sql,
            connection_id: plan.connection_id.unwrap_or_default(),
            connection_name: plan.connection_name,
            database_name: plan.database.unwrap_or_default(),
            engine: plan.engine,
        });
        self.enqueue(PendingJob::SaveNamed);
    }

    fn focus_status_target(&mut self) {
        let on_query = self.shell.page == AppPage::Workspace && self.tool == WorkTool::Query;
        if on_query {
            self.shell.focus = FocusTarget::Editor;
            return;
        }
        let tree = || self.nav.focus_node().map(|node| node.connection_id.clone()).filter(|id| !id.is_empty());
        let id = match self.active_tab() {
            Some(tab) => tab.connection_id.clone(),
            None => tree(),
        };
        if let Some(id) = id {
            self.connections.selected = Some(id);
        }
        self.shell.page = AppPage::Connections;
        self.shell.focus = FocusTarget::Settings;
    }

    fn open_admin(&mut self) {
        if let Some(spec) = self.admin_scope_spec().or_else(|| self.table_spec.clone()).or_else(|| self.object_spec.clone()) {
            self.nav_menu_node = None;
            self.open_item(WorkItemKind::Admin, spec);
        } else {
            self.notice_key = Some("shell.tabs.needObject");
            self.notice_detail.clear();
        }
    }

    /// 连接、库或模式节点打开管理页：带上这条连接和默认库，不借用上一张表。
    fn admin_scope_spec(&self) -> Option<String> {
        let id = self.nav_menu_node.clone().or_else(|| self.nav.focus().map(str::to_owned))?;
        let node = self.nav.node(&id)?;
        if !matches!(node.kind, NavKind::Connection | NavKind::Database | NavKind::Schema) {
            return None;
        }
        self.scope_spec(node)
    }

    fn begin_create_table(&mut self) {
        let id = self.nav_menu_node.clone().or_else(|| self.nav.focus().map(str::to_owned));
        let Some(node) = id.as_deref().and_then(|id| self.nav.node(id)).cloned() else {
            self.notice_key = Some("catalog.tree.actionUnavailable");
            self.notice_detail.clear();
            return;
        };
        if !matches!(node.kind, NavKind::Connection | NavKind::Database | NavKind::Schema | NavKind::Group) || !node.engine.is_relational() {
            self.notice_key = Some("catalog.tree.actionUnavailable");
            self.notice_detail = node.name.clone();
            return;
        }
        let Some(spec) = self.scope_spec(&node) else {
            self.notice_key = Some("shell.tabs.needObject");
            self.notice_detail.clear();
            return;
        };
        self.nav_menu_node = None;
        self.pending_create = self.open_item(WorkItemKind::Structure, spec.clone()).then_some(spec);
    }

    fn scope_spec(&self, node: &NavNode) -> Option<String> {
        if node.connection_id.is_empty() || !node.engine.is_relational() {
            return None;
        }
        let database = if !node.database.is_empty() {
            node.database.clone()
        } else {
            self.connections
                .rows
                .iter()
                .find(|row| row.saved.id == node.connection_id)
                .and_then(|row| row.saved.database.clone())
                .unwrap_or_default()
        };
        let connection_name = self.nav_connection_name(&node.connection_id);
        let name = if database.is_empty() { connection_name.clone() } else { database.clone() };
        if name.is_empty() {
            return None;
        }
        let env = self.nav_environment(&node.connection_id);
        Some(format!(
            "{}|{}|{}|{}|{}|{}|{}",
            node.connection_id,
            connection_name,
            database,
            node.schema,
            name,
            node.engine.as_str(),
            env
        ))
    }

    fn open_blank_query(&mut self) {
        // 新查询沿用当前上下文的目标：当前标签连着哪个库就写到哪个库；
        // 没有当前目标、但恰好只有一条已打开的连接时就用它。不替用户在多条连接里猜。
        let inherited = self.blank_query_target();
        self.open_query_draft(String::new(), true);
        if let Some((connection_id, connection_name, database, engine)) = inherited {
            if let Some(tab) = self.active_mut() {
                tab.connection_id = Some(connection_id);
                tab.connection_name = Some(connection_name);
                tab.database = database;
                tab.engine = Some(engine);
            }
        }
    }

    fn blank_query_target(&self) -> Option<(String, String, Option<String>, String)> {
        if let Some(tab) = self.active_tab().filter(|tab| tab.connection_id.as_deref().is_some_and(|id| !id.is_empty())) {
            let id = tab.connection_id.clone()?;
            let row = self.connections.rows.iter().find(|row| row.saved.id == id)?;
            let engine = tab.engine.clone().unwrap_or_else(|| row.saved.engine.as_str().to_owned());
            if !row.saved.engine.workbench().has_query_editor() {
                return None;
            }
            let database = tab.database.clone().filter(|db| !db.is_empty()).or_else(|| self.default_query_database(&row.saved));
            return Some((id, tab.connection_name.clone().unwrap_or_else(|| row.saved.name.clone()), database, engine));
        }
        let mut connected = self.connections.rows.iter().filter(|row| {
            self.connections.row_status(&row.saved.id) == LinkStatus::Connected
                && row.saved.engine.workbench().has_query_editor()
        });
        let row = connected.next()?;
        if connected.next().is_some() {
            return None;
        }
        let database = self.default_query_database(&row.saved);
        Some((row.saved.id.clone(), row.saved.name.clone(), database, row.saved.engine.as_str().to_owned()))
    }

    fn default_query_database(&self, saved: &SavedConnection) -> Option<String> {
        saved.database.clone().filter(|db| !db.is_empty())
            // 没配默认库时，对象树里正选着这条连接下的某个库（或它里面的对象）就用那个库。
            .or_else(|| {
                self.nav
                    .focus_node()
                    .filter(|node| node.connection_id == saved.id && !node.stale && !node.database.is_empty())
                    .map(|node| node.database.clone())
            })
            .or_else(|| Some(crate::adapters::adapter(saved.engine).meta().default_database().to_owned()).filter(|db| !db.is_empty()))
            .or_else(|| self.only_database(&saved.id))
    }

    /// 树上这条连接只有一个库时返回它（SQLite 的 main、只配了一个库的服务器）；多个库不替用户选。
    fn only_database(&self, connection_id: &str) -> Option<String> {
        let root = self.nav.node(&crate::catalog::hierarchy::connection_node_id(connection_id))?;
        let mut names: Vec<&str> = root
            .children
            .iter()
            .filter_map(|child| self.nav.node(child))
            .map(|node| node.database.as_str())
            .filter(|name| !name.is_empty())
            .collect();
        names.sort_unstable();
        names.dedup();
        match names.as_slice() {
            [only] => Some((*only).to_owned()),
            _ => None,
        }
    }

    /// 对象树或文件打开查询：写入草稿和目标，不执行。
    pub fn open_bound_query(&mut self, draft: String, connection_id: Option<String>, connection_name: Option<String>, database: Option<String>, engine: Option<String>) {
        self.open_query_draft(draft, false);
        if let Some(tab) = self.active_mut() {
            tab.connection_id = connection_id;
            tab.connection_name = connection_name;
            tab.database = database;
            tab.engine = engine;
            tab.last_executed_sql = None;
            tab.running = false;
        }
        self.shell.focus = FocusTarget::Editor;
    }

    pub fn set_query_target(&mut self, id: &str, connection_id: Option<String>, connection_name: Option<String>, database: Option<String>, engine: Option<String>) {
        // 用户给这个工作项选定了新目标：它名下还挂着的待连接/待重试/待执行动作都按旧目标记录，
        // 一并作废——连接完成或重试时不会把页签改回旧目标，也不会按旧意图在别的目标上执行。
        self.drop_pending_intents_for(id);
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
            tab.connection_id = connection_id;
            tab.connection_name = connection_name;
            tab.database = database;
            tab.engine = engine;
        }
    }

    fn open_query_draft(&mut self, draft: String, keep_page: bool) {
        // 关掉的标签可能留下改名标记；新标签的 id 可能复用，先清掉不存在的。
        let tabs = &self.tabs;
        self.renamed_tabs.retain(|id| tabs.iter().any(|tab| &tab.id == id));
        let id = self.next_item_id(WorkItemKind::Query);
        // 标签标题是界面文案，不是用户数据；按当前语言生成并在语言切换时重排。
        self.tabs.push(WorkItem { side: self.side(), ..WorkItem::query(id.clone(), String::new(), draft) });
        self.relabel_query_tabs();
        self.activate_item(&id);
        if !keep_page {
            self.shell.page = AppPage::Workspace;
        }
    }

    /// 打开外部 `.sql` 文件：保留文件名作为标签标题，自动继承当前连接与数据库上下文（只载入草稿，不自动执行）。
    pub fn open_sql_file(&mut self, path: &std::path::Path, sql: String) {
        let title = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or("query.sql")
            .to_owned();
        let path_str = path.display().to_string();
        let inherited = self
            .active_tab()
            .filter(|tab| tab.connection_id.as_deref().is_some_and(|id| !id.is_empty()))
            .map(|tab| {
                (
                    tab.connection_id.clone(),
                    tab.connection_name.clone(),
                    tab.database.clone(),
                    tab.engine.clone(),
                )
            })
            .or_else(|| {
                self.active_scope().map(|scope| {
                    (
                        Some(scope.connection_id),
                        Some(scope.connection_name),
                        (!scope.database.is_empty()).then_some(scope.database),
                        Some(scope.engine),
                    )
                })
            })
            .or_else(|| {
                self.connections
                    .rows
                    .iter()
                    .find(|row| {
                        self.connections.row_status(&row.saved.id)
                            == crate::app::views::connections::LinkStatus::Connected
                    })
                    .map(|row| {
                        (
                            Some(row.saved.id.clone()),
                            Some(row.saved.name.clone()),
                            row.saved.database.clone(),
                            Some(row.saved.engine.as_str().to_owned()),
                        )
                    })
            });

        if let Some(existing_id) = self
            .tabs
            .iter()
            .find(|tab| tab.kind.is_query() && tab.path.as_deref() == Some(path_str.as_str()) && !tab.running)
            .map(|tab| tab.id.clone())
        {
            // 换不过去就连草稿也不动。
            if self.side_of(&existing_id).is_some_and(|side| self.side_refused(side)) {
                return;
            }
            if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == existing_id) {
                tab.draft = sql;
                tab.title = title;
                tab.last_executed_sql = None;
            }
            self.activate_item(&existing_id);
        } else if let Some(blank_id) = self
            .active_tab()
            .filter(|tab| tab.kind.is_query() && tab.draft.trim().is_empty() && tab.path.is_none() && !tab.running)
            .map(|tab| tab.id.clone())
        {
            let mut retargeted = false;
            if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == blank_id) {
                tab.draft = sql;
                tab.path = Some(path_str);
                tab.title = title;
                tab.last_executed_sql = None;
                if tab.connection_id.is_none() {
                    if let Some((cid, cname, db, eng)) = inherited {
                        tab.connection_id = cid;
                        tab.connection_name = cname;
                        tab.database = db;
                        tab.engine = eng;
                        retargeted = true;
                    }
                }
            }
            if retargeted {
                // 空白查询换了目标：它名下按旧目标挂着的待连接/待执行动作作废。
                self.drop_pending_intents_for(&blank_id);
            }
            self.activate_item(&blank_id);
        } else {
            let (cid, cname, db, eng) = inherited.unwrap_or((None, None, None, None));
            self.open_bound_query(sql, cid, cname, db, eng);
            if let Some(tab) = self.active_mut() {
                tab.path = Some(path_str);
                tab.title = title;
            }
        }
        self.shell.page = AppPage::Workspace;
        self.tool = WorkTool::Query;
        self.shell.focus = FocusTarget::Editor;
        self.notice_key = Some("history.page.loadOnlySql");
        self.notice_detail.clear();
    }

    /// 查询标签按当前语言的“查询 N / Query N”重新编号；从 `.sql` 文件打开的标签保留文件名。
    fn relabel_query_tabs(&mut self) {
        let tabs = &self.tabs;
        self.renamed_tabs.retain(|id| tabs.iter().any(|tab| &tab.id == id));
        let template = i18n::text(self.locale(), "ui.query.tabTitle");
        let mut ordinal = 0;
        for tab in &mut self.tabs {
            if tab.kind.is_query() {
                ordinal += 1;
                if tab.path.is_none() && !self.renamed_tabs.contains(&tab.id) {
                    tab.title = i18n::fill(&template, &[("n", &ordinal.to_string())]);
                }
            }
        }
    }

    /// 双击查询标签：就地重命名当前查询标签。其他种类的标签标题来自目标，不能改。
    pub fn begin_tab_rename(&mut self) -> bool {
        let active = self.active_tab.clone();
        self.begin_tab_rename_for(active.as_deref())
    }

    pub fn begin_tab_rename_for(&mut self, target: Option<&str>) -> bool {
        let Some(id) = target else { return false };
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == id && tab.kind.is_query()) else { return false };
        self.tab_rename = Some((tab.id.clone(), tab.title.clone()));
        self.focused_field = Some(DraftField::TabTitle);
        true
    }

    /// 回车确认：去掉首尾空白；清空时恢复自动编号的标题。只改界面标题，不碰草稿、文件和连接。
    pub fn confirm_tab_rename(&mut self) -> bool {
        let Some((id, text)) = self.tab_rename.take() else { return false };
        let title = text.trim().to_owned();
        if title.is_empty() {
            self.renamed_tabs.remove(&id);
            if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
                if let Some(path) = tab.path.as_deref() {
                    tab.title = std::path::Path::new(path).file_name().and_then(|name| name.to_str()).unwrap_or("query.sql").to_owned();
                }
            }
            self.relabel_query_tabs();
            return true;
        }
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) else { return false };
        tab.title = title;
        self.renamed_tabs.insert(id);
        true
    }

    pub fn active_tab(&self) -> Option<&WorkItem> {
        let id = self.active_tab.as_deref()?;
        self.tabs.iter().find(|tab| tab.id == id)
    }

    /// 对象树里选中的对象目标。菜单动作以它为准，避免被活动工作项的旧目标顶掉。
    pub fn object_target(&self) -> Option<ObjectTarget> {
        self.object_spec.as_deref().and_then(ObjectTarget::parse)
    }

    /// 对象树里的连接/库/模式/种类分组范围目标：供连接或库右键直达关系图、对比库时携带当前库身份。
    pub fn nav_scope_target(&self) -> Option<ObjectTarget> {
        let id = self.nav_menu_node.clone().or_else(|| self.nav.focus().map(str::to_owned))?;
        let node = self.nav.node(&id)?;
        if !matches!(node.kind, NavKind::Connection | NavKind::Database | NavKind::Schema | NavKind::Group) {
            return None;
        }
        self.scope_spec(node).as_deref().and_then(ObjectTarget::parse)
    }

    /// 当前对象：优先活动工作项自己的目标，其次对象树里的选择。
    pub fn current_object(&self) -> Option<ObjectTarget> {
        self.active_tab()
            .and_then(|tab| tab.spec.as_deref())
            .and_then(ObjectTarget::parse)
            .or_else(|| self.object_target())
    }

    /// 只有连接/库、没有具体对象时的范围（查询项就是这样）。
    pub fn active_scope(&self) -> Option<ObjectTarget> {
        let tab = self.active_tab()?;
        let connection_id = tab.connection_id.clone()?;
        if connection_id.is_empty() {
            return None;
        }
        Some(ObjectTarget::new(
            connection_id,
            tab.connection_name.clone().unwrap_or_default(),
            tab.database.clone().unwrap_or_default(),
            String::new(),
            String::new(),
            tab.engine.clone().unwrap_or_default(),
            String::new(),
        ))
    }

    /// 对比入口带入的目标：优先当前对象，其次当前连接/库范围。
    pub fn compare_target(&self) -> Option<ObjectTarget> {
        self.current_object().or_else(|| self.active_scope())
    }

    /// 资源树里 Ctrl/⌘ 多选的表（按选中先后）对应的对象目标；第一张是基准，第二张是对照。
    pub fn selected_table_targets(&self) -> Vec<ObjectTarget> {
        self.nav
            .selection()
            .iter()
            .filter_map(|id| self.nav.node(id))
            .map(|node| self.normalize_nav_node(node.clone()))
            .filter_map(|node| nav::target_for(&node, &self.nav_environment(&node.connection_id)))
            .collect()
    }

    /// 命令面板“对比”条目要说明的上下文；缺失条件也要说清楚。
    pub fn compare_detail(&self) -> String {
        match self.compare_target() {
            Some(target) if !target.name.is_empty() => {
                i18n::fill(&self.text("compare.context.carried"), &[("path", &target.path())])
            }
            Some(target) => target.path(),
            None => self.text("compare.context.none"),
        }
    }

    /// 交换/导入导出条目的来源说明：查询项是结果，表格/结构等项用它的对象；
    /// 抽屉实际按活动工作项导出，所以这里也只看活动工作项，并说明缺什么。
    pub fn exchange_detail(&self) -> String {
        let Some(tab) = self.active_tab() else {
            return self.text("shell.palette.exchange.none");
        };
        if tab.kind.is_query() {
            return self.text("shell.paletteGroup.queryResult");
        }
        match tab.spec.as_deref().and_then(ObjectTarget::parse) {
            Some(target) => target.path(),
            None => self.text("shell.palette.exchange.none"),
        }
    }

    /// 从对比、设置等页面回到当前工作项：页面、工具与焦点跟着工作项走，
    /// 草稿、暂存、选择与滚动都不重建。
    pub fn return_to_work(&mut self) -> bool {
        let Some(id) = self.active_tab.clone() else {
            self.shell.page = AppPage::Workspace;
            self.shell.focus = FocusTarget::Editor;
            return false;
        };
        self.activate_item(&id)
    }

    pub(super) fn active_mut(&mut self) -> Option<&mut WorkItem> {
        let id = self.active_tab.clone()?;
        self.tabs.iter_mut().find(|tab| tab.id == id)
    }

    pub fn known_ids(&self) -> BTreeSet<String> {
        self.connections.rows.iter().map(|row| row.saved.id.clone()).collect()
    }

    pub fn show_welcome(&self) -> bool {
        self.shell.page == AppPage::Workspace && self.tabs.is_empty()
    }

    pub fn set_field(&mut self, field: DraftField, value: String) {
        self.focused_field = Some(field);
        match field {
            DraftField::Password => {
                self.connections.secrets.password = value;
                self.connections.clear_issue("password");
                // 服务端拒绝凭据的结论挂在用户名+密码这一组上：改了其中一个就不再成立。
                self.connections.clear_issue("credentials");
                self.conn_touched();
            }
            DraftField::SshPassword => {
                self.conn_touched();
                self.connections.secrets.ssh_password = value.clone();
                self.connections.clear_issue("ssh_password");
                if !value.trim().is_empty() {
                    if let Some(draft) = self.connections.editor.as_mut() {
                        draft.ssh_auth = SshAuthKind::Password;
                    }
                }
            }
            DraftField::Passphrase => {
                self.connections.secrets.ssh_passphrase = value;
                self.conn_touched();
            }
            DraftField::BundlePassphrase => self.bundle_passphrase = value,
            DraftField::ImportProfile(index, field) => {
                if let super::conn_import::ImportState::Preview(preview) = &mut self.profile_import {
                    if preview.editing == Some(index) {
                        if let Some(draft) = preview.rows.get_mut(index).and_then(|row| row.draft.as_mut()) {
                            field.set(draft, value);
                            preview.refresh();
                        }
                    }
                }
            }
            DraftField::Url => {
                // 一次多出好几个字符基本就是粘贴：能完整解析就直接填好下面的字段，省掉再点“解析”。
                // 逐字输入时不解析，半截地址不会把已经填好的字段冲掉。
                let pasted = value.trim().len() > self.url_buffer.trim().len() + 1;
                self.url_buffer = value;
                self.connections.clear_issue("url");
                self.conn_modal.url_applied = false;
                if pasted && !self.url_buffer.trim().is_empty() && self.connections.apply_url(&self.url_buffer).is_ok() {
                    self.note_url_applied();
                }
            }
            DraftField::Filter => self.connections.filter_text = value,
            DraftField::ObjectFilter => {
                // 本地树过滤：只收窄已加载节点；全删（含框内 × 与 Esc）走同一个清除入口。
                if value.trim().is_empty() {
                    self.clear_object_filter();
                    self.object_filter = value;
                    return;
                }
                self.object_filter = value;
                let query = self.object_filter.clone();
                self.nav_search(&query);
            }
            DraftField::ObjectSearch => {
                self.set_object_search_query(super::search::SearchSlotKind::Sidebar, value);
            }
            DraftField::SavedQuickFilter | DraftField::RunQuickFilter => {
                if field == DraftField::SavedQuickFilter {
                    self.shortcuts.saved_filter = value;
                } else {
                    self.shortcuts.run_filter = value;
                }
                self.shortcuts.list_cursor = None;
            }
            DraftField::HistorySearch => {
                self.history.set_filter_text(value);
                self.history_reveal = true;
            }
            DraftField::SaveName => self.history.save_name = value,
            DraftField::RenameName => self.history.rename_text = value,
            DraftField::TabTitle => {
                if let Some((_, text)) = self.tab_rename.as_mut() {
                    *text = value;
                }
            }
            DraftField::PaletteQuery => {
                self.palette_query = value;
                if self.effective_palette_scope() == PaletteScope::Objects {
                    self.palette_index = 0;
                    self.set_object_search_query(super::search::SearchSlotKind::Palette, self.palette_query.clone());
                }
            }
            DraftField::HelpQuery => self.help_query = value,
            DraftField::OverviewFilter => self.set_overview_filter(value),
            DraftField::GroupName => {
                if let Some(prompt) = self.group_prompt.as_mut() {
                    prompt.text = value;
                    prompt.error = None;
                }
            }
            DraftField::TagLabel => {
                if let Some(manager) = self.tag_manager.as_mut() {
                    if let Some(draft) = manager.editing.as_mut() {
                        draft.label = value;
                    }
                    manager.error = None;
                }
            }
            DraftField::DangerConfirm => {
                if let Some(prompt) = self.danger.as_mut() {
                    prompt.set_typed(value);
                }
            }
            DraftField::DangerNewName => {
                if let Some(prompt) = self.danger.as_mut() {
                    prompt.set_new_name(value);
                }
            }
            DraftField::PromptPassword => {
                if let Some(prompt) = self.password_prompt.as_mut() {
                    prompt.text = value;
                }
            }
            DraftField::IndexNamingNormal => self.settings.index_naming.normal = value,
            DraftField::IndexNamingUnique => self.settings.index_naming.unique = value,
            DraftField::IndexNamingJoiner => self.settings.index_naming.joiner = value,
            DraftField::SnippetName => self.snippets.set(SnippetField::Name, value),
            DraftField::SnippetPrefix => self.snippets.set(SnippetField::Prefix, value),
            DraftField::SnippetBody => self.snippets.set(SnippetField::Body, value),
            DraftField::KeybindingChord => self.keybindings.set_chord(value),
            other => {
                if other == DraftField::Host && value.contains("://") && value.trim().len() > 6 {
                    let trimmed = value.trim().to_owned();
                    if self.connections.apply_url(&trimmed).is_ok() {
                        self.note_url_applied();
                        return;
                    }
                }
                if let Some(draft) = self.connections.editor.as_mut() {
                    *field_slot(draft, other) = value;
                    if other == DraftField::CaFile && !draft.ca_file.trim().is_empty() {
                        draft.ca_mode = CaMode::File;
                    }
                }
                if let Some(name) = issue_field(other) {
                    self.connections.clear_issue(name);
                }
                if other == DraftField::Username {
                    self.connections.clear_issue("credentials");
                }
                self.conn_touched();
            }
        }
    }

    pub fn type_into(&mut self, text: &str) {
        let Some(field) = self.focused_field else { return };
        if text == "backspace" {
            let current = self.field_value(field);
            let mut chars: Vec<char> = current.chars().collect();
            chars.pop();
            self.set_field(field, chars.into_iter().collect());
            return;
        }
        let mut current = self.field_value(field);
        current.push_str(text);
        self.set_field(field, current);
    }

    pub(crate) fn field_value(&self, field: DraftField) -> String {
        match field {
            DraftField::Password => self.connections.secrets.password.clone(),
            DraftField::SshPassword => self.connections.secrets.ssh_password.clone(),
            DraftField::Passphrase => self.connections.secrets.ssh_passphrase.clone(),
            DraftField::BundlePassphrase => self.bundle_passphrase.clone(),
            DraftField::ImportProfile(index, field) => match &self.profile_import {
                super::conn_import::ImportState::Preview(preview) => preview.rows.get(index)
                    .and_then(|row| row.draft.as_ref()).map(|draft| field.get(draft).to_owned()).unwrap_or_default(),
                _ => String::new(),
            },
            DraftField::Url => self.url_buffer.clone(),
            DraftField::Filter => self.connections.filter_text.clone(),
            DraftField::ObjectFilter => self.object_filter.clone(),
            DraftField::ObjectSearch => self.object_search.sidebar.query.clone(),
            DraftField::SavedQuickFilter => self.shortcuts.saved_filter.clone(),
            DraftField::RunQuickFilter => self.shortcuts.run_filter.clone(),
            DraftField::HistorySearch => self.history.filter_text.clone(),
            DraftField::SaveName => self.history.save_name.clone(),
            DraftField::RenameName => self.history.rename_text.clone(),
            DraftField::TabTitle => self.tab_rename.as_ref().map(|(_, text)| text.clone()).unwrap_or_default(),
            DraftField::PaletteQuery => self.palette_query.clone(),
            DraftField::HelpQuery => self.help_query.clone(),
            DraftField::OverviewFilter => self.active_overview().map(|state| state.filter.clone()).unwrap_or_default(),
            DraftField::GroupName => self.group_prompt.as_ref().map(|prompt| prompt.text.clone()).unwrap_or_default(),
            DraftField::TagLabel => self.tag_manager.as_ref().and_then(|manager| manager.editing.as_ref()).map(|draft| draft.label.clone()).unwrap_or_default(),
            DraftField::DangerConfirm => self.danger.as_ref().map(|prompt| prompt.typed.clone()).unwrap_or_default(),
            DraftField::DangerNewName => self.danger.as_ref().map(|prompt| prompt.new_name.clone()).unwrap_or_default(),
            DraftField::PromptPassword => self.password_prompt.as_ref().map(|prompt| prompt.text.clone()).unwrap_or_default(),
            DraftField::IndexNamingNormal => self.settings.index_naming.normal.clone(),
            DraftField::IndexNamingUnique => self.settings.index_naming.unique.clone(),
            DraftField::IndexNamingJoiner => self.settings.index_naming.joiner.clone(),
            DraftField::SnippetName => self.snippets.value(SnippetField::Name),
            DraftField::SnippetPrefix => self.snippets.value(SnippetField::Prefix),
            DraftField::SnippetBody => self.snippets.value(SnippetField::Body),
            DraftField::KeybindingChord => self.keybindings.chord(),
            other => self.connections.editor.as_ref().map(|draft| field_slot_ref(draft, other).to_owned()).unwrap_or_default(),
        }
    }

    pub fn access_nodes(&self) -> Vec<A11yNode> {
        let mut nodes = vec![
            node("menu-bar", "MenuBar", "shell.menu.file", "expanded", "menu"),
            node("toolbar", "Toolbar", "shell.command.newQuery", "enabled", "toolbar"),
            node("activity", "Navigation", "shell.nav.main", "current", "navigate"),
            node("open-exchange", "Button", "export.open", if self.exchange_open { "expanded" } else { "enabled" }, "open-exchange"),
            node("sidebar", "Navigation", "shell.sidebar.explorer", if self.shell.sidebar_open { "expanded" } else { "collapsed" }, "navigate"),
            node("tabs", "TabList", "shell.tabs.tablist", "selected", "select"),
            node("context-bar", "Toolbar", "shell.context.title", "enabled", "toolbar"),
            node("status", "Status", "shell.statusbar.noTarget", "live", "status"),
            node("palette", "Dialog", "shell.palette.title", if self.shell.palette_open { "open" } else { "closed" }, "dialog"),
            node("density-compact", "Button", "shell.settings.densityCompact", if self.settings.density == "compact" { "selected" } else { "enabled" }, "set-density"),
            node("density-standard", "Button", "shell.settings.densityStandard", if self.settings.density == "standard" { "selected" } else { "enabled" }, "set-density"),
            node("density-relaxed", "Button", "shell.settings.densityRelaxed", if self.settings.density == "relaxed" { "selected" } else { "enabled" }, "set-density"),
            node("settings-nav", "Navigation", "ui.settings.nav", "current", "navigate"),
            node("settings-nav-appearance", "Button", "ui.settings.navAppearance", if self.settings_section == SettingsSection::Appearance { "selected" } else { "enabled" }, SettingsSection::Appearance.command()),
            node("settings-nav-data", "Button", "ui.settings.navData", if self.settings_section == SettingsSection::Data { "selected" } else { "enabled" }, SettingsSection::Data.command()),
            node("settings-nav-editor", "Button", "ui.settings.navEditor", if self.settings_section == SettingsSection::Editor { "selected" } else { "enabled" }, SettingsSection::Editor.command()),
            node("settings-nav-local", "Button", "ui.settings.navLocal", if self.settings_section == SettingsSection::Local { "selected" } else { "enabled" }, SettingsSection::Local.command()),
            node("editor", "MultilineTextInput", "query.editor.area", "editable", "edit"),
            node("grid", "Grid", "shell.shortcuts.groupGrid", if self.grid_writable { "editable" } else { "readonly" }, "grid"),
        ];
        if let Some(menu) = &self.menu {
            nodes.push(node("context-menu", "Menu", menu.place.label_key(), "open", "menu"));
            for item in flatten_items(&menu.items) {
                nodes.push(A11yNode {
                    id: item.command(),
                    role: "MenuItem",
                    label_key: item.label_key,
                    state: if item.enabled { "enabled" } else { "disabled" },
                    action: item.id,
                });
            }
        }
        nodes
    }

    pub fn visible_keys(&self) -> Vec<&'static str> {
        let mut keys = vec![
            "shell.menu.file",
            "shell.menu.edit",
            "shell.menu.view",
            "shell.menu.query",
            "shell.menu.tools",
            "shell.menu.window",
            "shell.menu.help",
            "shell.nav.workspace",
            "shell.nav.connections",
            "shell.nav.history",
            "shell.nav.settings",
            "export.open",
            "shell.sidebar.explorer",
            "shell.command.newQuery",
            "shell.command.execute",
            "shell.command.openFile",
            "shell.command.saveQuery",
            "shell.command.history",
            "shell.palette.title",
            "shell.settings.title",
            "shell.settings.density",
            "shell.settings.densityCompact",
            "shell.settings.densityStandard",
            "shell.settings.densityRelaxed",
            "shell.settings.editorFont",
            "shell.settings.editorTheme",
            "shell.settings.language",
            "shell.welcome.title",
            "shell.welcome.factEngines",
            "connections.page.title",
            "connections.page.emptyFirstHint",
            "connections.page.note",
            "history.page.titleRuns",
            "history.page.loadOnlySql",
            "history.savedPanel.openNote",
            "shell.closeGuard.windowDraft",
            "shell.closeGuard.windowCells",
            "shell.closeGuard.windowBoth",
            "shell.update.busy",
            "shell.update.pending",
            "ui.query.tabTitle",
        ];
        keys.extend(self.page_keys());
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    fn page_keys(&self) -> Vec<&'static str> {
        match self.shell.page {
            AppPage::Connections => vec![
                "connections.editor.newTitle",
                "connections.editor.tls.title",
                "connections.editor.ssh.title",
                "connections.editor.test.button",
                "connections.page.importRillSql",
                "connections.page.exportButton",
                "connections.editor.ssh.authLabel",
                "connections.editor.ssh.authKey",
                "connections.editor.ssh.authPassword",
                "connections.editor.ssh.keyFile",
                "connections.editor.ssh.port",
                "connections.editor.tls.caLabel",
                "connections.editor.tls.caSystem",
                "connections.editor.tls.caFile",
                "connections.editor.tls.clientCert",
                "connections.editor.tls.clientKey",
                "connections.editor.replicaSet",
                "connections.exportDialog.passphrase",
                "connections.importReport.skippedTitle",
                "connections.deleteDialog.title",
                "connections.deleteDialog.confirm",
                "connections.deleteDialog.willKeepDb",
            ],
            AppPage::History => vec![
                "history.page.runs",
                "history.page.saved",
                "history.page.loadToEditor",
                "history.savedPanel.save",
                "history.page.noMatch",
                "history.page.noMatchSaved",
                "history.page.rename",
                "history.page.needName",
                "history.status.ok",
                "history.status.failed",
                "history.filter.all",
                "history.filter.reset",
                "history.page.loading",
                "history.page.loadingSaved",
                "history.page.retryLoad",
            ],
            AppPage::Compare => vec![
                "compare.dialog.title",
                "compare.dialog.subtitle",
                "compare.dialog.compareStructure",
                "compare.dialog.compareData",
                "common.cancel",
            ],
            AppPage::Diagram => vec!["diagram.readonly", "diagram.foreignKeys", "catalog.tree.diagram", "diagram.loading"],
            AppPage::Settings => vec![
                "shell.settings.theme",
                "shell.settings.editorThemeAuto",
                "shell.settings.editorThemeWarm",
                "shell.theme.light",
                "shell.theme.dark",
                "shell.theme.system",
                "common.localeZh",
                "common.localeEn",
                "shell.settings.rowsPerPage",
                "shell.settings.objectPage",
                "shell.settings.nullCopy",
                "shell.settings.timeout",
                "shell.update.autoCheck",
                "ui.settings.nav",
                "ui.settings.navAppearance",
                "ui.settings.navData",
                "ui.settings.navLocal",
                "ui.settings.saving",
                "ui.settings.saved",
                "ui.settings.saveFailed",
                "ui.settings.saveFailedHint",
                "ui.settings.retrySave",
                "ui.settings.localHint",
            ],
            _ if self.show_welcome() => vec!["shell.welcome.resumeTitle", "shell.welcome.recent", "shell.welcome.saved", "common.newConnection", "shell.command.openFile"],
            _ => vec!["shell.statusbar.noTarget", "query.editor.area"],
        }
    }

    pub fn missing_copy(&self, locale: i18n::Locale) -> Vec<&'static str> {
        self.visible_keys().into_iter().filter(|key| i18n::text(locale, key) == *key || i18n::text(locale, key).is_empty()).collect()
    }

    /// 文案按实际内容宽度衡量：侧栏停靠时页面只有 `content_width` 可用，
    /// 不能拿整窗宽度代替内容区，否则窄窗口里的溢出会被放过。
    pub fn copy_overflow(&self, locale: i18n::Locale) -> i32 {
        let layout = self.layout();
        let mut overflow = layout.overflow;
        // 实际可写宽度是扣掉根 padding 之后的内容盒；用未减 padding 的宽度会漏掉窄窗口里的裁切。
        let limit = self.painted().content_width.max(160);
        for key in self.visible_keys() {
            let text = i18n::text(locale, key);
            let width = unbreakable_px(&text);
            if width > limit {
                overflow += width - limit;
            }
        }
        overflow
    }

    pub fn snapshot(&self) -> AppState {
        let session = SessionState {
            active_id: self.active_tab.clone(),
            tabs: self
                .tabs
                .iter()
                .map(|tab| {
                    let mut stored = tab_to_session(tab);
                    stored.result_pane = self.result_panes.get(&tab.id).copied();
                    if self.renamed_tabs.contains(&tab.id) {
                        stored.title_key = serde_json::from_value(serde_json::json!({ "key": CUSTOM_TITLE_KEY })).ok();
                    }
                    stored
                })
                .collect(),
            pinned: self.tabs.iter().filter(|tab| tab.pinned).map(|tab| tab.id.clone()).collect(),
            split: self.split_snapshot(),
        };
        AppState::new(self.settings.to_settings(), session)
            .with_templates(self.column_templates.clone())
            .with_sidebar(self.sidebar_snapshot())
    }

    pub fn restore_session(&mut self, session: &SessionState) {
        self.tabs = session.tabs.iter().filter_map(session_to_item).collect();
        for tab in &mut self.tabs {
            tab.pinned = session.pinned.contains(&tab.id);
        }
        self.tab_rename = None;
        self.renamed_tabs = session
            .tabs
            .iter()
            .filter(|tab| tab.title_key.as_ref().is_some_and(|key| key.key == CUSTOM_TITLE_KEY) && !tab.title.trim().is_empty())
            .map(|tab| tab.id.clone())
            .filter(|id| self.tabs.iter().any(|tab| &tab.id == id && tab.kind.is_query()))
            .collect();
        self.result_panes = session
            .tabs
            .iter()
            .filter_map(|tab| Some((tab.id.clone(), tab.result_pane?)))
            .filter(|(id, _)| self.tabs.iter().any(|tab| &tab.id == id && tab.kind.is_query()))
            .collect();
        self.result_panes_restored = true;
        self.group_pinned();
        self.relabel_query_tabs();
        self.tool = WorkTool::Query;
        self.table_spec = None;
        self.redis_spec = None;
        self.mongo_spec = None;
        self.overview_spec = None;
        self.preview_tab = None;
        let active = session
            .active_id
            .clone()
            .filter(|id| self.tabs.iter().any(|tab| &tab.id == id))
            .or_else(|| self.tabs.first().map(|tab| tab.id.clone()));
        self.active_tab = None;
        self.restore_split(session.split.as_ref(), active.as_deref());
        if let Some(id) = active {
            self.activate_item(&id);
        }
    }

    pub fn secrets(&self) -> &Secrets {
        &self.connections.secrets
    }
}

/// 会话里标记「用户改过名」的标题键：恢复时保留存下的标题，不再自动编号。旧版本读取时忽略这个键。
const CUSTOM_TITLE_KEY: &str = "custom";

fn tab_to_session(tab: &WorkItem) -> SessionTab {
    SessionTab {
        id: tab.id.clone(),
        title: tab.title.clone(),
        kind: tab.kind.as_str().to_owned(),
        spec: tab.spec.clone(),
        draft: tab.draft.clone(),
        connection_id: tab.connection_id.clone(),
        connection_name: tab.connection_name.clone(),
        database: tab.database.clone(),
        engine: tab.engine.clone(),
        connection_status: None,
        target_text: None,
        target_notice: None,
        path: tab.path.clone(),
        last_executed_sql: tab.last_executed_sql.clone(),
        table_pane: None,
        structure_section: None,
        definition: None,
        diagram_schema: None,
        redis_key: None,
        doc_database: None,
        doc_collection: None,
        admin_schema: None,
        title_key: None,
        result_pane: None,
    }
}

fn session_to_item(tab: &SessionTab) -> Option<WorkItem> {
    let kind = WorkItemKind::stored(&tab.kind)?;
    let spec = tab.spec.clone().filter(|spec| !spec.trim().is_empty());
    // 没有目标规格的表、结构或专用页面无法安全恢复；宁可少恢复，也不显示空壳工作项。
    if !kind.is_query() && spec.is_none() {
        return None;
    }
    Some(WorkItem {
        id: tab.id.clone(),
        epoch: next_epoch(),
        title: tab.title.clone(),
        kind,
        spec,
        path: tab.path.clone(),
        draft: tab.draft.clone(),
        last_executed_sql: tab.last_executed_sql.clone(),
        saved_sql: None,
        uncommitted_cells: false,
        submitting_cells: false,
        structure_dirty: false,
        cell_note: String::new(),
        running: false,
        connection_id: tab.connection_id.clone(),
        connection_name: tab.connection_name.clone(),
        database: tab.database.clone(),
        engine: tab.engine.clone(),
        // 固定状态与所在侧记在 SessionState 上，由 restore_session 补上。
        pinned: false,
        side: Default::default(),
    })
}

/// 规格的展示段（连接名、环境）：只在能解析出完整对象身份时重写，身份段原样保留。
fn refresh_display_fields(spec: &str, connection_name: &str, environment: &str) -> Option<String> {
    let mut target = ObjectTarget::parse(spec)?;
    let mut changed = false;
    if target.connection_name != connection_name {
        target.connection_name = connection_name.to_owned();
        changed = true;
    }
    if target.environment != environment {
        target.environment = environment.to_owned();
        changed = true;
    }
    if changed {
        Some(target.spec())
    } else {
        None
    }
}

/// 规格的身份段，按工作项类型解析；展示用的连接名与环境不参与。
/// 对象：连接/库/模式/对象/引擎；概览：连接/库/模式/引擎；Redis：连接/库号/键（键可含 `|`）；
/// Mongo：连接/库/集合。识别不了返回 None，由调用方按原串比较。
pub(crate) fn item_identity(kind: WorkItemKind, spec: &str) -> Option<String> {
    match kind {
        WorkItemKind::Table | WorkItemKind::Structure | WorkItemKind::Admin => ObjectTarget::parse(spec)
            .map(|target| format!("object|{}|{}|{}|{}|{}", target.connection_id, target.database, target.schema, target.name, target.engine)),
        WorkItemKind::Overview => crate::app::views::overview::OverviewTarget::parse(spec).map(|target| {
            format!("overview|{}|{}|{}|{}", target.connection_id, target.database, target.schema, target.engine.as_str())
        }),
        WorkItemKind::Redis => {
            let mut parts = spec.splitn(4, '|');
            let connection_id = parts.next()?.trim();
            let _name = parts.next()?;
            let database = parts.next().unwrap_or("0").trim();
            if connection_id.is_empty() {
                return None;
            }
            // 库号与 Redis 面板同一套归一化：去掉 db 前缀，空值为 0。
            let database = database.trim_start_matches("db");
            let database = if database.is_empty() { "0" } else { database };
            let key = parts.next().unwrap_or("");
            Some(format!("redis|{connection_id}|{database}|{key}"))
        }
        WorkItemKind::Mongo => {
            let mut parts = spec.splitn(4, '|');
            let connection_id = parts.next()?.trim();
            let _name = parts.next()?;
            let database = parts.next()?.trim();
            let collection = parts.next().unwrap_or("");
            if connection_id.is_empty() {
                return None;
            }
            Some(format!("mongo|{connection_id}|{database}|{collection}"))
        }
        WorkItemKind::Query => None,
    }
}

/// 规格里的连接 id（用于把展示段对齐到当前连接清单）。
fn item_connection_id(kind: WorkItemKind, spec: &str) -> Option<String> {
    match kind {
        WorkItemKind::Table | WorkItemKind::Structure | WorkItemKind::Admin => ObjectTarget::parse(spec).map(|target| target.connection_id),
        WorkItemKind::Overview => crate::app::views::overview::OverviewTarget::parse(spec).map(|target| target.connection_id),
        WorkItemKind::Redis | WorkItemKind::Mongo => {
            let mut parts = spec.splitn(4, '|');
            let connection_id = parts.next()?.trim();
            parts.next()?;
            parts.next()?;
            (!connection_id.is_empty()).then(|| connection_id.to_owned())
        }
        WorkItemKind::Query => None,
    }
}

/// 规格里的展示字段（连接名、环境）；专属页签按自己的规格形状解析，不套用对象字段。
pub(super) fn item_display(kind: WorkItemKind, spec: &str) -> Option<(String, String)> {
    match kind {
        WorkItemKind::Table | WorkItemKind::Structure | WorkItemKind::Admin => {
            ObjectTarget::parse(spec).map(|target| (target.connection_name, target.environment))
        }
        WorkItemKind::Overview => {
            crate::app::views::overview::OverviewTarget::parse(spec).map(|target| (target.connection_name, target.environment))
        }
        WorkItemKind::Redis | WorkItemKind::Mongo => {
            let mut parts = spec.splitn(4, '|');
            parts.next()?;
            let name = parts.next()?.trim();
            parts.next()?;
            Some((name.to_owned(), String::new()))
        }
        WorkItemKind::Query => None,
    }
}

/// 按工作项类型重写规格的展示段（连接名、环境），身份段与专属页签的状态段原样保留；
/// 展示段没有变化或识别不了规格时返回 None。
fn refresh_item_display(kind: WorkItemKind, spec: &str, connection_name: &str, environment: &str) -> Option<String> {
    match kind {
        WorkItemKind::Table | WorkItemKind::Structure | WorkItemKind::Admin => refresh_display_fields(spec, connection_name, environment),
        WorkItemKind::Overview => {
            let mut target = crate::app::views::overview::OverviewTarget::parse(spec)?;
            let mut changed = false;
            if target.connection_name != connection_name {
                target.connection_name = connection_name.to_owned();
                changed = true;
            }
            if target.environment != environment {
                target.environment = environment.to_owned();
                changed = true;
            }
            changed.then(|| target.spec())
        }
        WorkItemKind::Redis | WorkItemKind::Mongo => {
            let mut parts = spec.splitn(4, '|');
            let connection_id = parts.next()?;
            let name = parts.next()?;
            let rest: Vec<&str> = parts.collect();
            if rest.is_empty() || name.trim() == connection_name {
                return None;
            }
            // 只换连接名那一段；库号、键/集合（里面的 `|` 原样保留）不动。
            let mut updated = format!("{connection_id}|{connection_name}");
            for part in rest {
                updated.push('|');
                updated.push_str(part);
            }
            Some(updated)
        }
        WorkItemKind::Query => None,
    }
}

/// 对象树展示路径里的连接名段替换成当前名：只换开头那一段，其余路径原样保留。
fn rename_nav_path(path: &str, old_name: &str, new_name: &str) -> String {
    if old_name.is_empty() || old_name == new_name {
        return path.to_owned();
    }
    match path.strip_prefix(old_name) {
        Some(rest) if rest.is_empty() || rest.starts_with(" / ") || rest.starts_with('.') => format!("{new_name}{rest}"),
        _ => path.to_owned(),
    }
}

/// 两个规格是否指向同一工作项对象：按工作项类型取身份段比较，
/// 识别不了规格时按原字符串比较。
pub(super) fn same_item_identity(kind: WorkItemKind, a: Option<&str>, b: &str) -> bool {
    let Some(a) = a else { return false };
    match (item_identity(kind, a), item_identity(kind, b)) {
        (Some(left), Some(right)) => left == right,
        _ => a == b,
    }
}

fn field_slot(draft: &mut crate::connections::model::ConnectionDraft, field: DraftField) -> &mut String {
    match field {
        DraftField::Name => &mut draft.name,
        DraftField::Host => &mut draft.host,
        DraftField::Port => &mut draft.port,
        DraftField::Database => &mut draft.database,
        DraftField::Username => &mut draft.username,
        DraftField::File => &mut draft.file_path,
        DraftField::CaFile => &mut draft.ca_file,
        DraftField::ClientCert => &mut draft.client_cert,
        DraftField::ClientKey => &mut draft.client_key,
        DraftField::SshHost => &mut draft.ssh_host,
        DraftField::SshPort => &mut draft.ssh_port,
        DraftField::SshUser => &mut draft.ssh_user,
        DraftField::SshKey => &mut draft.ssh_key,
        DraftField::Replica => &mut draft.replica_set,
        _ => &mut draft.name,
    }
}

/// 草稿字段对应的校验字段名，与 connections::validate_draft 里的 field 字符串一致。
/// 没有校验规则的字段返回 None：改它不需要清错误。
fn issue_field(field: DraftField) -> Option<&'static str> {
    match field {
        DraftField::Host => Some("host"),
        DraftField::Port => Some("port"),
        DraftField::Database => Some("database"),
        DraftField::Username => Some("username"),
        DraftField::File => Some("file_path"),
        DraftField::CaFile => Some("ca_file"),
        DraftField::SshHost => Some("ssh_host"),
        DraftField::SshPort => Some("ssh_port"),
        DraftField::SshUser => Some("ssh_user"),
        _ => None,
    }
}

fn field_slot_ref(draft: &crate::connections::model::ConnectionDraft, field: DraftField) -> &str {
    match field {
        DraftField::Name => &draft.name,
        DraftField::Host => &draft.host,
        DraftField::Port => &draft.port,
        DraftField::Database => &draft.database,
        DraftField::Username => &draft.username,
        DraftField::File => &draft.file_path,
        DraftField::CaFile => &draft.ca_file,
        DraftField::ClientCert => &draft.client_cert,
        DraftField::ClientKey => &draft.client_key,
        DraftField::SshHost => &draft.ssh_host,
        DraftField::SshPort => &draft.ssh_port,
        DraftField::SshUser => &draft.ssh_user,
        DraftField::SshKey => &draft.ssh_key,
        DraftField::Replica => &draft.replica_set,
        _ => &draft.name,
    }
}

#[derive(Clone, Debug)]
pub struct PaletteEntry {
    pub id: String,
    /// 条目类型：command / connection / database / table / view / saved。
    /// 类型既是分组标题也是每行的类型标注，表与视图不再共用一种。
    pub group: &'static str,
    pub label_key: &'static str,
    /// 搜索与显示都用它；对象条目是对象名，命令和连接是各自的文案。
    pub label: String,
    /// 上下文，例如对象的“库.模式 · 连接”、连接的“PostgreSQL · 库”；没有时为空。
    pub detail: String,
    /// 命令的快捷键，与菜单/快捷键表同源；其它类型没有。
    pub shortcut: Option<&'static str>,
    /// 现在做不了：`detail` 是原因，排在能用的条目之后，回车与点击都不执行。
    pub blocked: bool,
}

fn palette_object_group(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        "view" => "view",
        "function" => "function",
        "procedure" => "procedure",
        "trigger" => "trigger",
        "sequence" => "sequence",
        "enum" => "enum",
        "domain" => "domain",
        "extension" => "extension",
        "event" => "event",
        _ => "table",
    }
}

/// 条目类型的文案键：分组标题与行内类型标注读同一份。
pub fn palette_kind_key(group: &str) -> &'static str {
    match group {
        "connection" => "shell.paletteGroup.connection",
        "database" => "shell.paletteGroup.databases",
        "table" => "shell.paletteGroup.tables",
        "view" => "shell.paletteGroup.views",
        "column" => "catalog.kind.column",
        "function" => "catalog.kind.function",
        "procedure" => "catalog.kind.procedure",
        "trigger" => "catalog.kind.trigger",
        "sequence" => "catalog.kind.sequence",
        "enum" => "catalog.kind.enum",
        "domain" => "catalog.kind.domain",
        "extension" => "catalog.kind.extension",
        "event" => "catalog.kind.event",
        "saved" => "shell.paletteGroup.savedQueries",
        _ => "shell.paletteGroup.command",
    }
}

/// 结果分组顺序：命令最常用，其次是能定位的对象与查询。
const PALETTE_GROUPS: [&str; 16] = [
    "command", "connection", "database", "table", "view", "column", "function", "procedure", "trigger", "sequence", "enum",
    "domain", "extension", "event", "saved", "queryResult",
];

fn palette_group_rank(group: &str) -> usize {
    PALETTE_GROUPS.iter().position(|item| *item == group).unwrap_or(PALETTE_GROUPS.len())
}

/// 对象树一行的菜单范围：对象按能否开数据页分，列/索引只给自己的动作，
/// 库/模式/种类分组是范围行，不提供对象动作。
fn tree_menu_target(node: &NavNode) -> MenuTarget {
    match node.kind {
        NavKind::Column | NavKind::Index => MenuTarget::Column,
        NavKind::Object => match node.object() {
            Some(object) if object.engine.workbench() == Workbench::Mongo => MenuTarget::DocumentObject,
            Some(object) if object.opens_data() => MenuTarget::Object,
            Some(_) => MenuTarget::NonDataObject,
            None => MenuTarget::Scope,
        },
        _ => MenuTarget::Scope,
    }
}

/// 资源管理器里的一个层级组：同一连接下相同的 (database, schema)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectGroup {
    pub database: String,
    pub schema: String,
    pub objects: Vec<TreeObject>,
}

/// 专项引擎（键值、文档）的对象不是关系型表，不能参与表层级或“打开表”。由适配器能力决定。
pub fn relational_engine(engine: &str) -> bool {
    crate::adapters::is_relational_named(engine)
}

/// 只有真实表 / 视图才进入对象索引（历史分类保留给测试辅助判断）。
#[allow(dead_code)]
pub fn is_table_object(object: &TreeObject) -> bool {
    relational_engine(&object.engine) && matches!(object.kind.as_str(), "table" | "view")
}

/// 按 (database, schema) 分组，保持对象原有顺序；非关系型对象不产生层级。
/// 渲染时同一 database 只显示一次标题，分组本身仍按模式拆分。
pub fn group_objects(objects: &[&TreeObject]) -> Vec<ObjectGroup> {
    let mut groups: Vec<ObjectGroup> = Vec::new();
    for object in objects {
        // 资源管理器保留全部关系型对象；表 / 视图的收窄只发生在快速打开。
        if !relational_engine(&object.engine) {
            continue;
        }
        match groups
            .iter_mut()
            .find(|group| group.database == object.database && group.schema == object.schema)
        {
            Some(group) => group.objects.push((*object).clone()),
            None => groups.push(ObjectGroup {
                database: object.database.clone(),
                schema: object.schema.clone(),
                objects: vec![(*object).clone()],
            }),
        }
    }
    groups
}

/// 连接条目的上下文：“引擎 · 库”；没有库就只写引擎。
pub fn connection_detail(row: &crate::connections::ConnectionRecord) -> String {
    let engine = crate::ui::kit::engine_label(row.saved.engine.as_str());
    match row.saved.database.as_deref().map(str::trim).filter(|database| !database.is_empty()) {
        Some(database) => format!("{engine} · {database}"),
        None => engine.to_owned(),
    }
}

/// 保存查询的上下文：“连接 · 库”；缺哪段就少哪段。
pub fn saved_detail(item: &crate::query::SavedQuery) -> String {
    let connection = item.connection_name.trim();
    let database = item.database_name.trim();
    match (connection.is_empty(), database.is_empty()) {
        (true, _) => String::new(),
        (false, true) => connection.to_owned(),
        (false, false) => format!("{connection} · {database}"),
    }
}

/// 对象条目的补充说明：“库.模式 · 连接”；缺哪段就少哪段。
pub fn object_detail(object: &TreeObject) -> String {
    let mut scope = object.database.clone();
    if !object.schema.is_empty() {
        if !scope.is_empty() {
            scope.push('.');
        }
        scope.push_str(&object.schema);
    }
    match (scope.is_empty(), object.connection_name.is_empty()) {
        (true, _) => object.connection_name.clone(),
        (false, true) => scope,
        (false, false) => format!("{scope} · {}", object.connection_name),
    }
}

pub fn next_epoch() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn filter_palette(entries: Vec<PaletteEntry>, query: &str, scope: PaletteScope) -> Vec<PaletteEntry> {
    let trimmed = query.trim().to_lowercase();
    let query = trimmed.strip_prefix('>').map(str::trim).unwrap_or(trimmed.as_str());
    // 所有权一路移动到结果；不在筛选、评分、分组时复制整份目录三次。
    let mut scored: Vec<_> = entries.into_iter().enumerate().filter_map(|(index, entry)| {
        let included = match scope {
            PaletteScope::All => true,
            PaletteScope::Objects => matches!(entry.group, "table" | "view"),
            PaletteScope::Commands => entry.group == "command",
            PaletteScope::Connections => matches!(entry.group, "connection" | "database"),
            PaletteScope::Saved => entry.group == "saved",
        };
        if !included { return None; }
        let score = if query.is_empty() { 1 } else { palette_score(&entry, query) };
        (score > 0).then_some((entry.blocked, palette_group_rank(entry.group), std::cmp::Reverse(score), index, entry))
    }).collect();
    if query.is_empty() {
        // 不可用的命令只排到自己这一组的末尾，分组标题仍只出现一次。
        scored.sort_unstable_by_key(|(blocked, group, score, index, _)| (*group, *blocked, *score, *index));
    } else {
        // 有查询词时匹配度优先于分组顺序，避免高匹配项被压在低匹配分组之后。
        scored.sort_unstable_by_key(|(blocked, group, score, index, _)| (*blocked, *score, *group, *index));
    }
    scored.into_iter().map(|(_, _, _, _, entry)| entry).collect()
}

/// 名字命中优先，其次是上下文（库.模式 · 连接）命中；两类都不命中就不出现。
fn palette_score(entry: &PaletteEntry, query: &str) -> u8 {
    let label = match_score(&entry.label, query);
    // 不可用命令的说明是原因，不参与匹配：搜“表”不该命中“先选择表”。
    if label > 0 || entry.blocked {
        return label * 2;
    }
    match_score(&entry.detail, query)
}

fn match_score(text: &str, query: &str) -> u8 {
    let haystack = text.to_lowercase();
    if haystack == query {
        return 5;
    }
    if haystack.starts_with(query) {
        return 4;
    }
    if has_word_boundary_match(&haystack, query) {
        return 3;
    }
    if haystack.contains(query) {
        return 2;
    }
    let mut at = 0;
    for ch in query.chars() {
        let Some(found) = haystack[at..].find(ch) else { return 0 };
        at += found + ch.len_utf8();
    }
    1
}

fn has_word_boundary_match(haystack: &str, query: &str) -> bool {
    if query.is_empty() {
        return false;
    }
    let mut prev_sep = false;
    for (idx, ch) in haystack.char_indices() {
        if prev_sep && haystack[idx..].starts_with(query) {
            return true;
        }
        prev_sep = matches!(ch, '_' | '-' | '.' | '/' | ' ' | ':' | '·');
    }
    false
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct A11yNode {
    pub id: String,
    pub role: &'static str,
    pub label_key: &'static str,
    pub state: &'static str,
    pub action: &'static str,
}

fn node(id: &str, role: &'static str, label_key: &'static str, state: &'static str, action: &'static str) -> A11yNode {
    A11yNode { id: id.to_owned(), role, label_key, state, action }
}

pub struct Startup {
    pub state: AppState,
    pub warning_key: Option<&'static str>,
    pub warning_detail: String,
}

pub async fn load_startup(services: &AppServices, legacy: Option<&Path>, platform: Platform) -> Startup {
    // 表格列布局（R3）在后台预读：第一次打开表时不在界面线程读盘。
    services.state.column_layouts().preload().await;
    let path = services.state.path();
    if path.exists() {
        return match services.load_state().await {
            Ok(state) => Startup { state, warning_key: None, warning_detail: String::new() },
            Err(err) => Startup {
                state: AppState::new(ShellSettings::default(), SessionState::default()),
                warning_key: Some(state_warning_key(&err)),
                warning_detail: err.to_string(),
            },
        };
    }
    if let Some(root) = legacy {
        let report = services.import_legacy(root, platform).await;
        if report.wrote_state {
            if let Ok(state) = services.load_state().await {
                return Startup { state, warning_key: None, warning_detail: String::new() };
            }
        }
    }
    Startup { state: AppState::new(ShellSettings::default(), SessionState::default()), warning_key: None, warning_detail: String::new() }
}

fn state_warning_key(err: &StateError) -> &'static str {
    match err {
        StateError::UnknownVersion(_) => "shell.state.unknown",
        StateError::Forbidden(_) => "shell.state.forbidden",
        StateError::Malformed => "shell.state.malformed",
    }
}

pub async fn persist_state(services: &AppServices, state: &AppState) -> Result<(), String> {
    if services.state.path().exists() {
        services.load_state().await.map_err(|err| err.to_string())?;
    }
    let blob = serde_json::to_string(state).unwrap_or_default();
    if blob.contains("sshPassphrase") || blob.contains("\"password\"") {
        return Err("shell.state.forbidden".into());
    }
    services.save_state(state).await
}

#[allow(dead_code)]
pub fn blank_engine(engine: Engine) -> crate::connections::model::ConnectionDraft {
    blank_draft(engine)
}

#[allow(dead_code)]
fn _command_spec(command: &CommandSpec) -> &str {
    command.id
}

#[allow(dead_code)]
fn _density(density: Density) -> i32 {
    density.row_height()
}

#[allow(dead_code)]
fn _theme(theme: ThemePreference) -> &'static str {
    match theme {
        ThemePreference::Light => "light",
        ThemePreference::Dark => "dark",
        ThemePreference::System => "system",
    }
}
