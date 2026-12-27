//! 新建/编辑连接的全局模态生命周期。
//!
//! 草稿、机密与字段错误仍然只有一份（ConnectionPage），这里只持有“弹窗开着吗、
//! 关闭后还给谁、这一次测试属于哪一代、里面有哪些可 Tab 的控件”这类生命周期。
//! 启动台、命令面板、对象树空态和连接行操作都调用同一入口，因此不存在第二个编辑面。

use crate::app::model::FocusTarget;
use crate::adapters::FormField;
use crate::app::views::connections::{engines, file_based, ConnectionPage};
use crate::connections::model::{CaMode, Engine, EnvTag, SshAuthKind, TlsMode};

use super::model::DraftField;

/// 关闭后把真实焦点还给哪个控件。
///
/// 列表行按 S12.3 由容器持有焦点、行本身不是 Tab 停靠，所以行触发时还给列表容器；
/// 静态主入口（启动台“新建”、对象树空态的“新建”）还给按钮自己。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModalControl {
    LauncherNew,
    SidebarNew,
}

// ------------------------------------------------------------ 模态里的控件 id

/// 关闭图标（头部右端）。
pub const CLOSE: &str = "conn-modal-close";
/// 展开/收起连接串快速解析栏。
pub const URL_TOGGLE: &str = "conn-url-toggle";
/// 连接表单的三个平铺分栏（常规 / SSH 隧道 / SSL·TLS）。
pub const TAB_GENERAL: &str = "conn-tab-general";
pub const TAB_SSH: &str = "conn-tab-ssh";
pub const TAB_TLS: &str = "conn-tab-tls";
/// URL 行的“解析”按钮。
pub const APPLY_URL: &str = "conn-apply-url";
/// 文件型连接的“浏览”按钮。
pub const BROWSE_FILE: &str = "conn-browse";
pub const BROWSE_CA: &str = "conn-browse-ca";
pub const BROWSE_CERT: &str = "conn-browse-cert";
pub const BROWSE_KEY: &str = "conn-browse-key";
pub const BROWSE_SSH: &str = "conn-browse-ssh";
/// SSH 开关。
pub const SSH_TOGGLE: &str = "conn-ssh-toggle";
/// “保存密码”开关。
pub const SAVE_PASSWORD: &str = "conn-save-password";
/// “只读连接”开关（R1）。
pub const READ_ONLY_TOGGLE: &str = "conn-read-only-toggle";
/// 放弃修改确认条上的两个按钮：继续编辑 / 放弃修改。
pub const DISCARD_KEEP: &str = "conn-discard-keep";
pub const DISCARD_CONFIRM: &str = "conn-discard";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModalTab {
    #[default]
    General,
    Ssh,
    Tls,
}

impl ModalTab {
    pub fn control_id(self) -> &'static str {
        match self {
            ModalTab::General => TAB_GENERAL,
            ModalTab::Ssh => TAB_SSH,
            ModalTab::Tls => TAB_TLS,
        }
    }
}

pub fn engine_control_id(engine: Engine) -> String {
    format!("conn-engine-{}", engine.as_str())
}

pub fn env_control_id(env: &str) -> String {
    format!("conn-env-{env}")
}

pub fn group_control_id(group: Option<&str>) -> String {
    match group {
        Some(id) => format!("conn-group-opt-{id}"),
        None => "conn-group-opt-none".to_owned(),
    }
}

pub fn group_ids(groups: &[crate::connections::groups::ConnectionGroup]) -> Vec<String> {
    groups.iter().map(|g| g.id.clone()).collect()
}

pub fn tls_control_id(mode: TlsMode) -> &'static str {
    match mode {
        TlsMode::Off => "conn-tls-off",
        TlsMode::Require => "conn-tls-require",
        TlsMode::Verify => "conn-tls-verify",
    }
}

pub fn ca_control_id(mode: CaMode) -> &'static str {
    match mode {
        CaMode::System => "conn-ca-system",
        CaMode::File => "conn-ca-file",
    }
}

pub fn ssh_auth_control_id(kind: SshAuthKind) -> &'static str {
    match kind {
        SshAuthKind::Key => "conn-ssh-auth-key",
        SshAuthKind::Password => "conn-ssh-auth-password",
    }
}

/// 环境选项：内置四个 + 自定义标签 + 无标签（none），表单与停靠点序列读同一份。
pub fn env_ids(tags: &[EnvTag]) -> Vec<String> {
    let mut ids = vec!["dev".to_owned(), "test".to_owned(), "prod".to_owned(), "local".to_owned()];
    for tag in tags {
        if !ids.iter().any(|id| id == &tag.id) {
            ids.push(tag.id.clone());
        }
    }
    if !ids.iter().any(|id| id == crate::connections::model::ENV_NONE) {
        ids.push(crate::connections::model::ENV_NONE.to_owned());
    }
    ids
}

/// 模态内部的一个 Tab 停靠点。
///
/// 字段用输入框自己的焦点句柄；Control 是这一帧真实画出来的可交互元素（引擎徽标、
/// 环境/TLS/CA 分段、SSH 开关、解析/浏览按钮、关闭图标）；页脚四个动作各有一个句柄。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModalStop {
    Field(DraftField),
    Control(String),
    Cancel,
    Test,
    Save,
    SaveConnect,
}

/// 模态里一个可交互控件的动作。渲染登记、鼠标点击和回车激活读同一份登记，
/// 因此“画出来的控件”和“键盘能到的控件”不会各写一套。
#[derive(Clone, Debug, PartialEq)]
pub enum ModalAction {
    Engine(Engine),
    Tab(ModalTab),
    ToggleUrl,
    Env(String),
    Group(Option<String>),
    Tls(TlsMode),
    Ca(CaMode),
    SshAuth(SshAuthKind),
    /// 走既有命令（关闭、测试、保存、解析 URL、SSH 开关）。
    Command(&'static str),
    /// 选择文件型连接的数据文件。
    DraftFile,
    /// 浏览某个路径字段（CA / 客户端证书 / 私钥 / SSH 私钥）。
    Path(DraftField),
}

impl ModalStop {
    /// 这个停靠点在屏幕上对应的元素 id；字段由输入框自己注册，返回 None。
    pub fn control_id(&self) -> Option<&str> {
        match self {
            ModalStop::Field(_) => None,
            ModalStop::Control(id) => Some(id.as_str()),
            ModalStop::Cancel => Some("conn-cancel"),
            ModalStop::Test => Some("conn-test"),
            ModalStop::Save => Some("conn-save"),
            ModalStop::SaveConnect => Some("conn-save-connect"),
        }
    }
}

/// 模态的开合、还焦与测试代号。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionModal {
    pub open: bool,
    pub origin: FocusTarget,
    pub control: Option<ModalControl>,
    /// 触发控件 id：只用于无障碍描述与测试，焦点归还走 control/列表容器。
    pub trigger: Option<String>,
    /// 每次发起测试自增。过期结果只能收回自己那一代，不能关掉更新的“正在测试”。
    pub test_generation: u64,
    pub test_running: bool,
    /// 这次保存成功后是否续接连接（“保存并连接”）。普通保存永远为 false。
    pub save_and_connect: bool,
    /// 打开后下一帧把焦点交给首个字段。
    pub focus_first_pending: bool,
    /// 上一次关闭时该还焦的控件；视图取走后清空，保证只还焦一次。
    pub last_control: Option<ModalControl>,
    /// 视图下一帧把焦点还给来源区域。
    pub restore_origin: bool,
    /// 这一帧真正画出来的可交互 id（渲染登记）。测试拿它和 stops 对账，
    /// 保证“画出来的控件”与“Tab 能到的控件”是同一份清单。
    pub rendered: Vec<String>,
    /// 打开那一刻草稿 + 机密的指纹：关闭时和它比，判断有没有未保存的修改。
    pub baseline: u64,
    /// 有未保存的修改时按了 Esc / 取消 / 关闭：先问一句，不直接丢掉填好的表单。
    pub discard_armed: bool,
    /// 下一帧把焦点交给确认条上的“继续编辑”。
    pub focus_discard_pending: bool,
    /// 保存请求已发出、结果还没回来：期间不再接受第二次保存，否则新建会存出两条。
    pub saving: bool,
    /// 连接串刚被解析并填进了下面的字段；连接串再被改动就收起。
    pub url_applied: bool,
    /// 当前激活的配置分栏（常规 / SSH 隧道 / SSL·TLS）。
    pub tab: ModalTab,
    /// 是否展开连接串快速解析栏。
    pub url_open: bool,
    /// 表单中选择的所属分组（保存成功后同步落库；None 表示不归组）。
    pub draft_group: Option<String>,
    /// 打开模态时的初始所属分组，用于判断未保存修改。
    pub initial_group: Option<String>,
}

impl Default for ConnectionModal {
    fn default() -> Self {
        Self {
            open: false,
            origin: FocusTarget::Sidebar,
            control: None,
            trigger: None,
            test_generation: 0,
            test_running: false,
            save_and_connect: false,
            focus_first_pending: false,
            last_control: None,
            restore_origin: false,
            rendered: Vec::new(),
            baseline: 0,
            discard_armed: false,
            focus_discard_pending: false,
            saving: false,
            url_applied: false,
            tab: ModalTab::General,
            url_open: false,
            draft_group: None,
            initial_group: None,
        }
    }
}

impl ConnectionModal {
    /// 打开：来源区域与触发控件都记下来，关闭时按它们还焦。
    pub fn open_from(&mut self, origin: FocusTarget, control: Option<ModalControl>, trigger: impl Into<String>) {
        self.open = true;
        self.origin = origin;
        self.control = control;
        self.trigger = Some(trigger.into());
        self.save_and_connect = false;
        self.focus_first_pending = true;
        self.test_running = false;
        self.test_generation = self.test_generation.saturating_add(1);
        self.rendered.clear();
        self.discard_armed = false;
        self.focus_discard_pending = false;
        self.saving = false;
        self.url_applied = false;
        self.tab = ModalTab::General;
        self.url_open = false;
        self.draft_group = None;
        self.initial_group = None;
    }

    /// 关闭并交还焦点归属；重复关闭不产生第二次还焦。
    pub fn close(&mut self) -> Option<(FocusTarget, Option<ModalControl>)> {
        if !self.open {
            return None;
        }
        self.open = false;
        self.save_and_connect = false;
        self.test_running = false;
        self.focus_first_pending = false;
        self.discard_armed = false;
        self.focus_discard_pending = false;
        self.saving = false;
        self.url_applied = false;
        self.tab = ModalTab::General;
        self.url_open = false;
        self.draft_group = None;
        self.initial_group = None;
        let origin = self.origin;
        let control = self.control.take();
        self.trigger = None;
        self.last_control = control.clone();
        self.restore_origin = true;
        self.rendered.clear();
        Some((origin, control))
    }

    /// 发起一次测试：拿到本次的代号。只有代号仍是最新的那次结果才能收回指示。
    pub fn begin_test(&mut self) -> u64 {
        self.test_generation = self.test_generation.saturating_add(1);
        self.test_running = true;
        self.test_generation
    }

    /// 结果回来（成功、失败或过期）：代号仍是最新才清“正在测试”，返回是否仍是当前。
    pub fn end_test(&mut self, generation: u64) -> bool {
        if generation != self.test_generation {
            return false;
        }
        self.test_running = false;
        true
    }

    pub fn is_current_test(&self, generation: u64) -> bool {
        self.test_generation == generation
    }

    /// 渲染时登记这一帧画出来的可交互 id。
    pub fn note_rendered(&mut self, id: impl Into<String>) {
        self.rendered.push(id.into());
    }

    /// 连接串输入框当前是否展示：手动展开、刚完成解析或存在 URL 校验错误时展示。
    pub fn url_visible(&self, page: &ConnectionPage) -> bool {
        self.url_open || self.url_applied || page.issues.iter().any(|issue| issue.field == "url")
    }

    pub fn effective_tab(&self, engine: Engine) -> ModalTab {
        if file_based(engine) {
            ModalTab::General
        } else {
            self.tab
        }
    }

    /// 校验或测试落到某个具体字段时，自动切到包含该字段的分栏（或展开 URL 栏）。
    pub fn sync_tab_for_issue(&mut self, field: &str) {
        match field {
            "url" => self.url_open = true,
            "ssh_host" | "ssh_port" | "ssh_user" | "ssh_key" | "ssh_password" | "passphrase" => {
                self.tab = ModalTab::Ssh;
            }
            "ca_file" | "client_cert" | "client_key" => {
                self.tab = ModalTab::Tls;
            }
            _ => {
                self.tab = ModalTab::General;
            }
        }
    }

    /// 指定分栏是否存在未解决的字段校验错误，用于在分栏上标示错误圆点。
    pub fn tab_has_issue(tab: ModalTab, issues: &[crate::app::views::connections::FieldIssue]) -> bool {
        issues.iter().any(|issue| {
            let field = issue.field.as_str();
            if field == "url" {
                return false;
            }
            match tab {
                ModalTab::Ssh => matches!(field, "ssh_host" | "ssh_port" | "ssh_user" | "ssh_key" | "ssh_password" | "passphrase"),
                ModalTab::Tls => matches!(field, "ca_file" | "client_cert" | "client_key"),
                ModalTab::General => !matches!(
                    field,
                    "ssh_host" | "ssh_port" | "ssh_user" | "ssh_key" | "ssh_password" | "passphrase" | "ca_file" | "client_cert" | "client_key"
                ),
            }
        })
    }

    /// 默认初始形态（常规分栏、URL 栏收起）下的 Tab 序列。
    pub fn stops(page: &ConnectionPage, envs: &[String]) -> Vec<ModalStop> {
        Self::default().stops_for(page, envs)
    }

    /// 这一帧的完整停靠点：严格与 connection_modal_layer 当前分栏和展开态的绘制顺序一致。
    pub fn stops_for(&self, page: &ConnectionPage, envs: &[String]) -> Vec<ModalStop> {
        self.stops_for_with_groups(page, envs, &[])
    }

    pub fn stops_for_with_groups(&self, page: &ConnectionPage, envs: &[String], groups: &[String]) -> Vec<ModalStop> {
        let Some(draft) = page.editor.as_ref() else {
            return Vec::new();
        };
        let mut stops = vec![
            ModalStop::Control(URL_TOGGLE.to_owned()),
            ModalStop::Control(CLOSE.to_owned()),
        ];
        for engine in engines() {
            stops.push(ModalStop::Control(engine_control_id(engine)));
        }
        if !file_based(draft.engine) {
            for tab in [ModalTab::General, ModalTab::Ssh, ModalTab::Tls] {
                stops.push(ModalStop::Control(tab.control_id().to_owned()));
            }
        }
        if self.url_visible(page) {
            stops.push(ModalStop::Field(DraftField::Url));
            stops.push(ModalStop::Control(APPLY_URL.to_owned()));
        }

        let push_groups = |stops: &mut Vec<ModalStop>| {
            if !groups.is_empty() {
                stops.push(ModalStop::Control(group_control_id(None)));
                for group in groups {
                    stops.push(ModalStop::Control(group_control_id(Some(group))));
                }
            }
        };

        if file_based(draft.engine) {
            stops.push(ModalStop::Field(DraftField::File));
            stops.push(ModalStop::Control(BROWSE_FILE.to_owned()));
            stops.push(ModalStop::Control(READ_ONLY_TOGGLE.to_owned()));
            stops.push(ModalStop::Field(DraftField::Name));
            for env in envs {
                stops.push(ModalStop::Control(env_control_id(env)));
            }
            push_groups(&mut stops);
        } else {
            match self.effective_tab(draft.engine) {
                ModalTab::General => {
                    // 字段顺序来自引擎适配器（EngineMeta::general_fields）。
                    for field in crate::adapters::adapter(draft.engine).meta().general_fields() {
                        stops.push(match field {
                            FormField::Host => ModalStop::Field(DraftField::Host),
                            FormField::Port => ModalStop::Field(DraftField::Port),
                            FormField::Username => ModalStop::Field(DraftField::Username),
                            FormField::Password => ModalStop::Field(DraftField::Password),
                            FormField::Database => ModalStop::Field(DraftField::Database),
                            FormField::ReplicaSet => ModalStop::Field(DraftField::Replica),
                            FormField::SavePassword => ModalStop::Control(SAVE_PASSWORD.to_owned()),
                        });
                    }
                    // 只读开关画在“保存密码”之后、身份区之前：停靠点顺序跟着绘制顺序走。
                    stops.push(ModalStop::Control(READ_ONLY_TOGGLE.to_owned()));
                    stops.push(ModalStop::Field(DraftField::Name));
                    for env in envs {
                        stops.push(ModalStop::Control(env_control_id(env)));
                    }
                    push_groups(&mut stops);
                }
                ModalTab::Ssh => {
                    stops.push(ModalStop::Control(SSH_TOGGLE.to_owned()));
                    if draft.ssh_on {
                        stops.push(ModalStop::Field(DraftField::SshHost));
                        stops.push(ModalStop::Field(DraftField::SshPort));
                        stops.push(ModalStop::Field(DraftField::SshUser));
                        for kind in [SshAuthKind::Key, SshAuthKind::Password] {
                            stops.push(ModalStop::Control(ssh_auth_control_id(kind).to_owned()));
                        }
                        if draft.ssh_auth == SshAuthKind::Key {
                            stops.push(ModalStop::Field(DraftField::SshKey));
                            stops.push(ModalStop::Control(BROWSE_SSH.to_owned()));
                            stops.push(ModalStop::Field(DraftField::Passphrase));
                        } else {
                            stops.push(ModalStop::Field(DraftField::SshPassword));
                        }
                    }
                }
                ModalTab::Tls => {
                    for mode in [TlsMode::Off, TlsMode::Require, TlsMode::Verify] {
                        stops.push(ModalStop::Control(tls_control_id(mode).to_owned()));
                    }
                    if draft.tls_mode == TlsMode::Verify {
                        for mode in [CaMode::System, CaMode::File] {
                            stops.push(ModalStop::Control(ca_control_id(mode).to_owned()));
                        }
                        if draft.ca_mode == CaMode::File {
                            stops.push(ModalStop::Field(DraftField::CaFile));
                            stops.push(ModalStop::Control(BROWSE_CA.to_owned()));
                        }
                        stops.push(ModalStop::Field(DraftField::ClientCert));
                        stops.push(ModalStop::Control(BROWSE_CERT.to_owned()));
                        stops.push(ModalStop::Field(DraftField::ClientKey));
                        stops.push(ModalStop::Control(BROWSE_KEY.to_owned()));
                    }
                }
            }
        }

        if self.discard_armed {
            stops.push(ModalStop::Control(DISCARD_KEEP.to_owned()));
            stops.push(ModalStop::Control(DISCARD_CONFIRM.to_owned()));
        }
        // 页脚：测试在左，取消 / 保存 / 保存并连接在右。
        stops.push(ModalStop::Test);
        stops.push(ModalStop::Cancel);
        stops.push(ModalStop::Save);
        stops.push(ModalStop::SaveConnect);
        stops
    }
}

/// 按需连接要续接的动作。鼠标和键盘走同一条路径，因此这里只描述“连上之后做什么”。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectAction {
    /// 查询标签已打开，只需建立连接。
    ConnectOnly,
    /// 展开对象树（chevron）。
    Expand,
    /// 连上后进入工作区（启动台/命令搜索里的连接行双击）。
    OpenWorkspace,
    /// 打开数据页（对象树“打开数据”、双击表）。
    OpenData,
    /// 打开结构页。
    OpenStructure,
    /// 在此对象/连接上新建查询。
    NewQuery,
    /// 连上后重放这次执行命令（执行查询 / 执行当前语句 / 执行选区）。
    Run,
}

/// 发起续接动作的工作项身份。标签 id 会被回收，epoch 不会：工作项关闭或 id 被新项复用后，
/// 旧动作靠这两段判定过期，不再落到别的页签。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntentOrigin {
    pub work_item: String,
    pub epoch: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingQuery {
    pub database: Option<String>,
    pub engine: Option<String>,
    pub input: crate::app::views::query::RunInput,
}

/// 一个等待连接的续接动作。spec 是触发时的对象规格，replay 是连上后要重放的命令：
/// 都按触发那一刻记下来，避免连接期间换了焦点就打开/执行别的对象。
/// origin 是发起动作的工作项：连接完成、失败或取消都只回送这一项。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectIntent {
    pub connection_id: String,
    pub action: ConnectAction,
    pub spec: Option<String>,
    pub replay: Option<String>,
    pub origin: Option<IntentOrigin>,
    pub(super) query: Option<PendingQuery>,
}

impl ConnectIntent {
    pub fn new(connection_id: impl Into<String>, action: ConnectAction, spec: Option<String>) -> Self {
        Self { connection_id: connection_id.into(), action, spec, replay: None, origin: None, query: None }
    }

    /// 连上后要重放的执行命令（只有 Run 用得到）。
    pub fn with_replay(mut self, command: impl Into<String>) -> Self {
        self.replay = Some(command.into());
        self
    }

    /// 记下发起动作的工作项；连接结果只回送这个工作项，不落到当时活动的其他页签。
    pub fn with_origin(mut self, work_item: impl Into<String>, epoch: u64) -> Self {
        self.origin = Some(IntentOrigin { work_item: work_item.into(), epoch });
        self
    }

    /// 连接成功后要执行的命令；Expand 只改树状态，没有命令。
    pub fn command(&self) -> Option<&str> {
        match self.action {
            ConnectAction::ConnectOnly | ConnectAction::Expand => None,
            ConnectAction::OpenWorkspace => Some("activity-workspace"),
            ConnectAction::OpenData => Some("tree-open-data"),
            ConnectAction::OpenStructure => Some("open-structure"),
            ConnectAction::NewQuery => Some("tree-new-query"),
            ConnectAction::Run => self.replay.as_deref(),
        }
    }
}
