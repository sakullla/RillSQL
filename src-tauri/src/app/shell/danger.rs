//! 对象树的危险操作确认层：删除表/视图、清空表、重命名表。
//!
//! 和结构页同一套规则：先按 `ddl` 生成计划与风险，预览里看到要执行的语句；
//! 第一次点“执行”只是待确认，第二次才执行。连接的环境标签 tone 为 `prod` 时，
//! 还必须输入与对象名完全一致的文本，执行才可用。取消或关闭不发送任何语句。
//! 这里只有纯状态；读取计划与执行由视图在已打开的会话上发起。

use crate::catalog::hierarchy::ObjectKey;
use crate::catalog::model::{Engine, ObjectKind};
use crate::connections::model::{EnvTag, ENV_NONE};
use crate::app::views::structure::receipt as receipt_view;
use crate::app::views::structure::receipt::ReceiptRow;
use crate::ddl::{Action, Plan, Receipt};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DangerKind {
    DropTable,
    DropView,
    Truncate,
    Rename,
}

impl DangerKind {
    /// 菜单项 → 操作。种类不符（对视图清空/重命名）时返回 None。
    pub fn from_menu(id: &str, kind: ObjectKind) -> Option<Self> {
        match (id, kind) {
            ("tree-drop-object", ObjectKind::Table) => Some(Self::DropTable),
            ("tree-drop-object", ObjectKind::View) => Some(Self::DropView),
            ("tree-truncate-table", ObjectKind::Table) => Some(Self::Truncate),
            ("tree-rename-table", ObjectKind::Table) => Some(Self::Rename),
            _ => None,
        }
    }

    pub fn title_key(self) -> &'static str {
        match self {
            Self::DropTable => "catalog.tree.dropTable",
            Self::DropView => "catalog.tree.dropView",
            Self::Truncate => "catalog.tree.truncateTable",
            Self::Rename => "catalog.tree.renameTable",
        }
    }
}

/// 连接的环境是不是生产：按环境标签表里这条标签的 tone 判断，默认标签和自建标签一样。
/// 标签表读不到时，只要连接挂着标签就按生产处理（宁可多输一次名字）。
pub fn env_is_prod(env: &str, tags: Option<&[EnvTag]>) -> bool {
    let env = env.trim();
    if env.is_empty() || env == ENV_NONE {
        return false;
    }
    match tags {
        Some(tags) => tags.iter().find(|tag| tag.id == env).is_some_and(|tag| tag.tone == "prod"),
        None => true,
    }
}

/// 预览里要展示的计划。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DangerPlan {
    pub sql: Vec<String>,
    /// (level, text)，level 为 danger / warn / info。
    pub risks: Vec<(String, String)>,
    pub blocked: Vec<String>,
    pub rule: String,
}

impl DangerPlan {
    pub fn of(plan: &Plan) -> Self {
        Self {
            sql: plan.steps.iter().map(|step| step.sql.clone()).collect(),
            risks: plan.risks.iter().map(|risk| (risk.level.clone(), risk.text.clone())).collect(),
            blocked: plan.blocked.clone(),
            rule: plan.rule.clone(),
        }
    }
}

/// 执行结果：被拦下或任何一条语句没有成功都算失败，带上数据库给的原因。
/// 判定与结构页、管理页、对象编辑器同一处（`receipt::problems`），这里不再自写一套。
/// 原因逐条给出：英文界面先逐条换成英文再拼起来（拼好的整句不在句型表里）。
pub fn receipt_problems(receipt: &Receipt) -> Result<(), Vec<String>> {
    let problems = receipt_view::problems(receipt);
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// 视图要替模型做的一步异步工作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DangerStep {
    Preview,
    Execute,
}

#[derive(Clone, Debug)]
pub struct DangerPrompt {
    /// 每次打开一个新编号；迟到的预览/执行结果按编号丢弃。
    pub epoch: u64,
    pub kind: DangerKind,
    pub node_id: String,
    pub object: ObjectKey,
    /// 连接上保存的环境标签 id。
    pub env: String,
    /// 展示用的标签名；标签表到之前先用 id。
    pub env_label: String,
    pub prod: bool,
    /// 生产环境要求输入的对象名。
    pub typed: String,
    /// 重命名的新名字。
    pub new_name: String,
    pub plan: Option<DangerPlan>,
    pub loading: bool,
    pub armed: bool,
    pub running: bool,
    /// 上一次执行没有收到结果：可能已经生效。重新预览（按服务器现状）之前不能再执行。
    pub unknown: bool,
    pub error: Option<String>,
    /// `error` 拆开的各条原因（按界面语言逐条显示）。
    error_parts: Vec<String>,
    request: Option<DangerStep>,
    /// 最近一次执行的逐步回执。失败时和 error 一起留着：确认层据此逐条列出 label、SQL、状态与原文。
    receipt: Option<Receipt>,
}

impl DangerPrompt {
    pub fn new(kind: DangerKind, node_id: &str, object: ObjectKey, env: &str) -> Self {
        let mut prompt = Self {
            epoch: super::model::next_epoch(),
            kind,
            node_id: node_id.to_owned(),
            object,
            env: env.to_owned(),
            env_label: env.to_owned(),
            prod: env_is_prod(env, None),
            typed: String::new(),
            new_name: String::new(),
            plan: None,
            loading: false,
            armed: false,
            running: false,
            unknown: false,
            error: None,
            error_parts: Vec::new(),
            request: None,
            receipt: None,
        };
        // 重命名要先有新名字才生成计划；其余打开即生成预览。
        if kind != DangerKind::Rename {
            prompt.request_preview();
        }
        prompt
    }

    pub fn engine(&self) -> Engine {
        self.object.engine
    }

    pub fn action(&self) -> Action {
        let name = self.object.name.clone();
        match self.kind {
            DangerKind::DropTable => Action::DropTable { table: name },
            DangerKind::DropView => Action::DropView { view: name },
            DangerKind::Truncate => Action::TruncateTable { table: name },
            DangerKind::Rename => Action::RenameTable { table: name, new_name: self.new_name.trim().to_owned() },
        }
    }

    fn set_error(&mut self, parts: Vec<String>) {
        self.error = Some(parts.join(" "));
        self.error_parts = parts;
    }

    fn clear_error(&mut self) {
        self.error = None;
        self.error_parts.clear();
    }

    /// 确认层显示的错误：英文界面逐条换成英文后再拼接；数据库原文不改。
    pub fn error_text(&self, locale: crate::i18n::Locale) -> Option<String> {
        self.error.as_ref()?;
        Some(self.error_parts.iter().map(|part| crate::ddl::english::localize(part, locale)).collect::<Vec<_>>().join(" "))
    }

    pub fn take_request(&mut self) -> Option<DangerStep> {
        self.request.take()
    }

    pub fn request_preview(&mut self) {
        self.plan = None;
        self.armed = false;
        self.unknown = false;
        self.receipt = None;
        self.clear_error();
        self.loading = true;
        self.request = Some(DangerStep::Preview);
    }

    /// 最近一次执行的逐步回执（被拦下、部分成功、全部成功都有）。
    pub fn receipt(&self) -> Option<&Receipt> {
        self.receipt.as_ref()
    }

    /// 逐步回执的行：label、SQL、状态、原始 message。确认层按它逐条渲染，不再只给一句合并后的错误。
    pub(crate) fn receipt_rows(&self) -> Vec<ReceiptRow> {
        self.receipt.as_ref().map(receipt_view::rows).unwrap_or_default()
    }

    /// 回执里被拦下的原因（确认层与逐步行一起显示）。
    pub(crate) fn receipt_blocked(&self) -> Vec<String> {
        self.receipt.as_ref().map(|receipt| receipt.blocked.clone()).unwrap_or_default()
    }

    /// 标签表到了：按 tone 重新判断是否生产。
    pub fn apply_tags(&mut self, tags: Option<&[EnvTag]>) {
        self.prod = env_is_prod(&self.env, tags);
        if let Some(tag) = tags.and_then(|tags| tags.iter().find(|tag| tag.id == self.env)) {
            self.env_label = tag.label.clone();
        }
    }

    pub fn apply_plan(&mut self, result: Result<Plan, String>) {
        self.loading = false;
        self.armed = false;
        match result {
            Ok(plan) => {
                self.plan = Some(DangerPlan::of(&plan));
                self.clear_error();
            }
            Err(message) => {
                self.plan = None;
                self.set_error(vec![message]);
            }
        }
    }

    pub fn set_typed(&mut self, text: String) {
        self.typed = text;
    }

    /// 新名字一改，旧计划就作废：必须重新预览才能执行。
    pub fn set_new_name(&mut self, text: String) {
        if self.new_name == text {
            return;
        }
        self.new_name = text;
        self.plan = None;
        self.armed = false;
        self.receipt = None;
        self.clear_error();
    }

    pub fn typed_matches(&self) -> bool {
        self.typed == self.object.name
    }

    /// 执行按钮是否可点：有可执行的计划、不在读取或执行中，生产环境还要输对对象名。
    pub fn execute_ready(&self) -> bool {
        let plan_ok = self.plan.as_ref().is_some_and(|plan| plan.blocked.is_empty() && !plan.sql.is_empty());
        plan_ok && !self.loading && !self.running && !self.unknown && (!self.prod || self.typed_matches())
    }

    /// 点击“执行”：第一次只进入待确认，第二次才排队执行。返回是否真的排队了执行。
    pub fn click_execute(&mut self) -> bool {
        if !self.execute_ready() {
            return false;
        }
        if !self.armed {
            self.armed = true;
            return false;
        }
        self.armed = false;
        self.running = true;
        self.clear_error();
        self.request = Some(DangerStep::Execute);
        true
    }

    /// 执行结束。成功返回 true；失败把数据库原因留在确认层里，计划保留可重试。
    ///
    /// 回执本身也留着：确认层要逐条显示每一步的状态与原始 message，而不是一句合并后的错误。
    pub fn apply_receipt(&mut self, result: Result<Receipt, String>) -> bool {
        self.running = false;
        self.armed = false;
        self.receipt = None;
        match result {
            Ok(receipt) => {
                let problems = receipt_problems(&receipt);
                self.unknown = crate::app::views::structure::receipt::outcome_unknown(&receipt);
                self.receipt = Some(receipt);
                match problems {
                    Ok(()) => true,
                    Err(parts) => {
                        self.set_error(parts);
                        false
                    }
                }
            }
            Err(message) => {
                self.set_error(vec![message]);
                false
            }
        }
    }

    /// 语句已经交出去、还没有结果。
    pub fn in_flight(&self) -> bool {
        self.running && self.request.is_none()
    }

    /// 没有收到结果就结束了。
    pub fn interrupt(&mut self, message: String) {
        self.running = false;
        self.armed = false;
        self.unknown = true;
        self.set_error(vec![message]);
    }

    pub fn confirmed_sql(&self) -> Vec<String> {
        self.plan.as_ref().map(|plan| plan.sql.clone()).unwrap_or_default()
    }
}
