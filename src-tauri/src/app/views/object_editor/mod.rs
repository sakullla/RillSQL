//! 对象编辑器：事件、函数/存储过程与触发器的统一编辑入口。
//!
//! 这里只放编辑器的目标、草稿状态与类型登记：表单渲染、预览确认与结果展示复用既有的
//! DDL 计划（plan）与 Receipt 视图，不另建执行或 SQL 拼接路径。各对象的语句生成在
//! adapters/mysql/object_ddl.rs，读回在 adapters/mysql/object_read.rs。

pub mod view;

pub use view::{EditorRequest, ObjectEditorPane};

use crate::catalog::model::ObjectKind;
use crate::ddl::model::{EventDraft, RoutineDraft, TriggerDraft};
use crate::i18n::{self, Locale};

/// 本轮对象编辑器能打开的对象类型。表与视图仍走结构页与定义页。
pub const EDITABLE_KINDS: [ObjectKind; 4] = [ObjectKind::Event, ObjectKind::Function, ObjectKind::Procedure, ObjectKind::Trigger];

/// 对象编辑器是否负责这类对象。
pub fn editable(kind: ObjectKind) -> bool {
    EDITABLE_KINDS.contains(&kind)
}

/// 标题的 i18n 键。没有专门文案的对象返回通用键，不拼未知字符串。
pub fn title_key(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Event => "objectEditor.event",
        ObjectKind::Function => "objectEditor.function",
        ObjectKind::Procedure => "objectEditor.procedure",
        ObjectKind::Trigger => "objectEditor.trigger",
        _ => "objectEditor.title",
    }
}

/// 删除按钮的文案：写明删的是哪类对象。
pub fn drop_key(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Event => "objectEditor.dropEvent",
        ObjectKind::Function => "objectEditor.dropFunction",
        ObjectKind::Procedure => "objectEditor.dropProcedure",
        ObjectKind::Trigger => "objectEditor.dropTrigger",
        _ => "structure.section.danger",
    }
}

/// 编辑器打开的目标：哪个库、哪类对象、叫什么。新建时 name 为空。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObjectEditorTarget {
    pub database: String,
    pub kind: Option<ObjectKind>,
    pub name: String,
}

impl ObjectEditorTarget {
    /// 新建对象：还没有名字，保存前由草稿决定。
    pub fn new_object(database: &str, kind: ObjectKind) -> Self {
        Self { database: database.to_owned(), kind: Some(kind), name: String::new() }
    }

    /// 打开已有对象。
    pub fn existing(database: &str, kind: ObjectKind, name: &str) -> Self {
        Self { database: database.to_owned(), kind: Some(kind), name: name.to_owned() }
    }

    /// 是否在改已有对象。新建的草稿没有 original。
    pub fn is_new(&self) -> bool {
        self.name.is_empty()
    }

    pub fn title(&self, locale: Locale) -> String {
        let key = self.kind.map(title_key).unwrap_or("objectEditor.title");
        i18n::text(locale, key)
    }
}

/// 编辑器里的草稿。一类对象一个草稿，保存时只提交这一份。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObjectEditorDraft {
    Event(EventDraft),
    Routine(RoutineDraft),
    Trigger(TriggerDraft),
}

impl ObjectEditorDraft {
    /// 草稿对应的对象类型。函数与存储过程分开，不能互相替换。
    pub fn kind(&self) -> ObjectKind {
        match self {
            ObjectEditorDraft::Event(_) => ObjectKind::Event,
            ObjectEditorDraft::Routine(routine) => match routine.kind {
                crate::ddl::model::RoutineKind::Function => ObjectKind::Function,
                crate::ddl::model::RoutineKind::Procedure => ObjectKind::Procedure,
            },
            ObjectEditorDraft::Trigger(_) => ObjectKind::Trigger,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            ObjectEditorDraft::Event(event) => event.name.trim(),
            ObjectEditorDraft::Routine(routine) => routine.name.trim(),
            ObjectEditorDraft::Trigger(trigger) => trigger.name.trim(),
        }
    }

    /// 是否在改已有对象。
    pub fn is_edit(&self) -> bool {
        match self {
            ObjectEditorDraft::Event(event) => event.original.is_some(),
            ObjectEditorDraft::Routine(routine) => routine.original.is_some(),
            ObjectEditorDraft::Trigger(trigger) => trigger.original.is_some(),
        }
    }

    /// 草稿与目标是否对得上：类型一致、名字一致。对不上时不能保存，避免把函数写成存储过程。
    pub fn matches(&self, target: &ObjectEditorTarget) -> bool {
        target.kind == Some(self.kind()) && (target.is_new() || target.name == self.name())
    }
}

// ---------------------------------------------------------------- 表单模型

/// 表单里的动作：保存（新建或替换）、删除、启停（只对事件）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorVerb {
    Save,
    Drop,
    Enable,
    Disable,
}

impl EditorVerb {
    /// 动作标签对应的 i18n 键。
    pub fn label_key(self) -> &'static str {
        match self {
            EditorVerb::Save => "common.save",
            EditorVerb::Drop => "structure.section.danger",
            EditorVerb::Enable | EditorVerb::Disable => "admin.action.event",
        }
    }
}

/// 对象编辑器的表单状态。这里是唯一的事实来源：文本框只把输入写回它，
/// 语句由 ddl 的计划层生成（不在这里拼 SQL），执行走既有的确认链。
#[derive(Clone, Debug)]
pub struct ObjectEditorSession {
    pub locale: Locale,
    pub connection_id: String,
    pub database: String,
    /// 模式：MySQL 与 MariaDB 为空，只为和 Request 的字段对齐。
    pub schema: String,
    pub engine: String,
    pub kind: ObjectKind,
    /// 目标对象名；改已有对象时与读回的名字一致。
    pub name: String,
    /// 触发器的目标表。
    pub table: String,
    pub timing_after: bool,
    pub event_kind: crate::ddl::model::TriggerEvent,
    /// 事件：单次（AT）或周期（EVERY）。
    pub one_time: bool,
    pub at: String,
    pub every: String,
    pub unit: String,
    pub starts: String,
    pub ends: String,
    pub enabled: bool,
    pub preserve: bool,
    pub comment: String,
    /// 例程参数，每行一个：模式 名字 类型（函数的模式留空）。
    pub params: String,
    pub returns: String,
    pub body: String,
    pub verb: EditorVerb,
    /// 已读到的对象状态。None 表示还没打开或读失败。
    pub detail: Option<crate::catalog::objects::ObjectDetail>,
    pub detail_error: String,
    /// 打开的是已有对象，但定义还没读到（读取中或失败）：表单不显示，也不生成任何语句。
    pub unread: bool,
    pub plan: Option<crate::ddl::Plan>,
    pub receipt: Option<crate::ddl::Receipt>,
    /// 正在替换的对象原来的定义。没有收到回执（断线、报错）时也要能复制。
    pub original: String,
    pub note: String,
}

impl Default for ObjectEditorSession {
    fn default() -> Self {
        Self {
            locale: Locale::ZhCn,
            connection_id: String::new(),
            database: String::new(),
            schema: String::new(),
            engine: String::new(),
            kind: ObjectKind::Event,
            name: String::new(),
            table: String::new(),
            timing_after: false,
            event_kind: crate::ddl::model::TriggerEvent::Insert,
            one_time: true,
            at: String::new(),
            every: "1".to_owned(),
            unit: "DAY".to_owned(),
            starts: String::new(),
            ends: String::new(),
            enabled: false,
            preserve: true,
            comment: String::new(),
            params: String::new(),
            returns: String::new(),
            body: String::new(),
            verb: EditorVerb::Save,
            detail: None,
            detail_error: String::new(),
            unread: false,
            plan: None,
            receipt: None,
            original: String::new(),
            note: String::new(),
        }
    }
}

impl ObjectEditorSession {
    pub fn new(locale: Locale) -> Self {
        Self { locale, ..Self::default() }
    }

    /// 换连接/库/引擎：旧对象的草稿与预览都不再适用。
    pub fn rebind(&mut self, connection_id: &str, database: &str, engine: &str) {
        if self.connection_id == connection_id && self.database == database && self.engine == engine {
            return;
        }
        let locale = self.locale;
        let kind = self.kind;
        *self = Self { locale, kind, ..Self::default() };
        self.connection_id = connection_id.to_owned();
        self.database = database.to_owned();
        self.engine = engine.to_owned();
    }

    /// 是否在改已有对象（读到了服务器上的定义）。
    pub fn is_edit(&self) -> bool {
        self.detail.is_some()
    }

    /// 切换对象类型：换类型就换一份草稿，避免把事件主体当成触发器主体提交。
    pub fn set_kind(&mut self, kind: ObjectKind) {
        if self.kind == kind {
            return;
        }
        let locale = self.locale;
        let connection_id = self.connection_id.clone();
        let database = self.database.clone();
        let engine = self.engine.clone();
        *self = Self { locale, kind, ..Self::default() };
        self.connection_id = connection_id;
        self.database = database;
        self.engine = engine;
    }

    /// 清除预览与结果：改任何输入都要重新预览。
    pub fn cancel(&mut self) {
        self.plan = None;
        self.receipt = None;
        self.original.clear();
    }

    /// 文本框当前值。键与界面上渲染的文本框一一对应。
    pub fn field(&self, key: &'static str) -> String {
        match key {
            "name" => self.name.clone(),
            "table" => self.table.clone(),
            "at" => self.at.clone(),
            "every" => self.every.clone(),
            "unit" => self.unit.clone(),
            "starts" => self.starts.clone(),
            "ends" => self.ends.clone(),
            "comment" => self.comment.clone(),
            "params" => self.params.clone(),
            "returns" => self.returns.clone(),
            _ => String::new(),
        }
    }

    /// 写回一个文本框的值，并作废这次预览。
    pub fn set_field(&mut self, key: &'static str, value: String) {
        match key {
            "name" => self.name = value,
            "table" => self.table = value,
            "at" => self.at = value,
            "every" => self.every = value,
            "unit" => self.unit = value,
            "starts" => self.starts = value,
            "ends" => self.ends = value,
            "comment" => self.comment = value,
            "params" => self.params = value,
            "returns" => self.returns = value,
            _ => {}
        }
        self.cancel();
    }

    /// 用读回的对象状态起稿：已读到的属性原样带进表单，改的时候不会丢。
    pub fn seed(&mut self, detail: &crate::catalog::objects::ObjectDetail) {
        use crate::catalog::objects::ObjectDetail;
        use crate::ddl::model::EventSchedule;
        match detail {
            ObjectDetail::Event(state) => {
                self.name = state.name.clone();
                self.body = state.body.clone();
                self.enabled = state.enabled;
                self.preserve = state.on_completion == crate::ddl::model::EventCompletion::Preserve;
                self.comment = state.comment.clone();
                match &state.schedule {
                    EventSchedule::OneTime { at } => {
                        self.one_time = true;
                        self.at = at.clone();
                    }
                    EventSchedule::Recurring { every, unit, starts, ends } => {
                        self.one_time = false;
                        self.every = every.clone();
                        self.unit = unit.clone();
                        self.starts = starts.clone();
                        self.ends = ends.clone();
                    }
                }
            }
            ObjectDetail::Routine(state) => {
                self.name = state.name.clone();
                self.body = state.body.clone();
                self.returns = state.returns.clone();
                self.comment = state.comment.clone();
                self.params = params_text(&state.params);
            }
            ObjectDetail::Trigger(state) => {
                self.name = state.name.clone();
                self.table = state.table.clone();
                self.body = state.body.clone();
                self.timing_after = state.timing == crate::ddl::model::TriggerTiming::After;
                self.event_kind = state.event;
            }
        }
        self.apply_detail(detail.clone());
        self.cancel();
        self.note.clear();
    }

    /// 只把读回的对象状态记下来：表单、回执与提示都不动。
    ///
    /// 执行之后的刷新走这条路径——服务器状态用来核对，不是用来覆盖用户刚提交的那份草稿，
    /// 也不会把成功提示或失败原因冲掉。首次打开仍走 seed()，那时才要把定义填进表单。
    pub fn apply_detail(&mut self, detail: crate::catalog::objects::ObjectDetail) {
        self.detail = Some(detail);
        self.detail_error.clear();
        self.unread = false;
    }

    /// 读回的定义主体是空的：多半是没有查看权限，不能当成真的空定义来改。
    pub fn hollow(&self) -> bool {
        use crate::catalog::objects::ObjectDetail;
        let body = match &self.detail {
            Some(ObjectDetail::Event(state)) => &state.body,
            Some(ObjectDetail::Routine(state)) => &state.body,
            Some(ObjectDetail::Trigger(state)) => &state.body,
            None => return false,
        };
        body.trim().is_empty()
    }

    /// 把表单变成动作。动作名与目标名都来自这份草稿，SQL 由 ddl 计划层生成。
    pub fn action(&self) -> Result<crate::ddl::Action, String> {
        use crate::ddl::model::{Action, EventCompletion, EventDraft, EventSchedule, RoutineDraft, RoutineKind, TriggerDraft, TriggerTiming};
        if self.name.trim().is_empty() {
            return Err(crate::ddl::english::localize("缺少对象名", self.locale));
        }
        if self.unread || (self.verb == EditorVerb::Save && self.hollow()) {
            return Err(i18n::text(self.locale, if self.unread { "objectEditor.unread" } else { "objectEditor.emptyHint" }));
        }
        let original = self.detail.as_ref().map(|detail| detail.name().to_owned());
        match self.kind {
            ObjectKind::Event => {
                let schedule = if self.one_time {
                    EventSchedule::OneTime { at: self.at.clone() }
                } else {
                    EventSchedule::Recurring {
                        every: self.every.clone(),
                        unit: self.unit.clone(),
                        starts: self.starts.clone(),
                        ends: self.ends.clone(),
                    }
                };
                let event = EventDraft {
                    original: original.clone(),
                    name: self.name.trim().to_owned(),
                    schedule,
                    body: self.body.clone(),
                    enabled: self.enabled,
                    on_completion: if self.preserve { EventCompletion::Preserve } else { EventCompletion::NotPreserve },
                    comment: self.comment.clone(),
                };
                Ok(match self.verb {
                    EditorVerb::Save if original.is_some() => Action::AlterEvent { event },
                    EditorVerb::Save => Action::CreateEvent { event },
                    EditorVerb::Drop => Action::DropEvent { event: self.name.trim().to_owned() },
                    EditorVerb::Enable => Action::SetEventEnabled { event: self.name.trim().to_owned(), enabled: true },
                    EditorVerb::Disable => Action::SetEventEnabled { event: self.name.trim().to_owned(), enabled: false },
                })
            }
            ObjectKind::Function | ObjectKind::Procedure => {
                let kind = if self.kind == ObjectKind::Function { RoutineKind::Function } else { RoutineKind::Procedure };
                let routine = RoutineDraft {
                    kind,
                    original: original.clone(),
                    name: self.name.trim().to_owned(),
                    params: parse_params_for_locale(&self.params, kind, self.locale)?,
                    returns: if kind == RoutineKind::Function { self.returns.clone() } else { String::new() },
                    body: self.body.clone(),
                    comment: self.comment.clone(),
                };
                Ok(match self.verb {
                    // 修改已有例程是 DROP + CREATE；新建就是 CREATE。
                    EditorVerb::Save if original.is_some() => Action::ReplaceRoutine { routine },
                    EditorVerb::Save => Action::CreateRoutine { routine },
                    EditorVerb::Drop => Action::DropRoutine { routine_kind: kind, name: self.name.trim().to_owned() },
                    _ => return Err(no_toggle_error(self.kind, self.locale)),
                })
            }
            ObjectKind::Trigger => {
                let trigger = TriggerDraft {
                    original: original.clone(),
                    name: self.name.trim().to_owned(),
                    table: self.table.trim().to_owned(),
                    timing: if self.timing_after { TriggerTiming::After } else { TriggerTiming::Before },
                    event: self.event_kind,
                    body: self.body.clone(),
                };
                Ok(match self.verb {
                    EditorVerb::Save if original.is_some() => Action::ReplaceTrigger { trigger },
                    EditorVerb::Save => Action::CreateTrigger { trigger },
                    EditorVerb::Drop => Action::DropTrigger { trigger: self.name.trim().to_owned() },
                    _ => return Err(no_toggle_error(self.kind, self.locale)),
                })
            }
            _ => Err(unsupported_kind_error(self.locale)),
        }
    }

    /// 预览过的语句：确认时提交给执行链，与计划逐字比对。
    pub fn confirmed_sql(&self) -> Option<Vec<String>> {
        self.plan.as_ref().map(|plan| plan.steps.iter().map(|step| step.sql.clone()).collect())
    }
}

pub(crate) fn unsupported_kind_error(locale: Locale) -> String {
    let kinds = [ObjectKind::Event, ObjectKind::Function, ObjectKind::Procedure, ObjectKind::Trigger]
        .into_iter()
        .map(|kind| i18n::text(locale, title_key(kind)))
        .collect::<Vec<_>>();
    match locale {
        Locale::ZhCn => format!("这里只编辑{}。", kinds.join("、")),
        Locale::En => format!("Only {} can be edited here.", kinds.join(", ")),
    }
}

fn no_toggle_error(kind: ObjectKind, locale: Locale) -> String {
    let label = i18n::text(locale, title_key(kind));
    match locale {
        Locale::ZhCn => format!("{label}不支持启停动作。"),
        Locale::En => format!("{label} does not support enable or disable actions."),
    }
}

/// 参数原文：每行一个「模式 名字 类型」。函数的参数不写模式。
pub fn params_text(params: &[crate::ddl::model::RoutineParamState]) -> String {
    use crate::ddl::model::ParamMode;
    params
        .iter()
        .map(|param| {
            let mode = match param.mode {
                ParamMode::In => "",
                ParamMode::Out => "OUT ",
                ParamMode::InOut => "INOUT ",
            };
            format!("{mode}{} {}", param.name, param.type_name)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 解析参数行。空行跳过；缺名字或缺类型时给出具体行号，不把半行参数发给服务器。
pub fn parse_params(text: &str, kind: crate::ddl::model::RoutineKind) -> Result<Vec<crate::ddl::model::RoutineParamDraft>, String> {
    parse_params_for_locale(text, kind, Locale::ZhCn)
}

/// 按当前界面语言解析参数行并返回本地化错误。
pub fn parse_params_for_locale(
    text: &str,
    kind: crate::ddl::model::RoutineKind,
    locale: Locale,
) -> Result<Vec<crate::ddl::model::RoutineParamDraft>, String> {
    use crate::ddl::model::{ParamMode, RoutineKind, RoutineParamDraft};
    let mut params = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut words = line.split_whitespace();
        let first = words.next().unwrap_or_default();
        let (mode, name) = match first.to_ascii_uppercase().as_str() {
            "IN" => (ParamMode::In, words.next().unwrap_or_default()),
            "OUT" => (ParamMode::Out, words.next().unwrap_or_default()),
            "INOUT" => (ParamMode::InOut, words.next().unwrap_or_default()),
            _ => (ParamMode::In, first),
        };
        let row = index + 1;
        if name.is_empty() {
            return Err(match locale {
                Locale::ZhCn => format!("第 {row} 个参数缺名字。"),
                Locale::En => format!("Parameter #{row} is missing a name."),
            });
        }
        if kind == RoutineKind::Function && mode != ParamMode::In {
            return Err(match locale {
                Locale::ZhCn => format!("第 {row} 个参数：函数的参数只能是 IN。"),
                Locale::En => format!("Parameter #{row}: function parameters must be IN."),
            });
        }
        let type_name: String = words.collect::<Vec<_>>().join(" ");
        if type_name.is_empty() {
            return Err(match locale {
                Locale::ZhCn => format!("第 {row} 个参数缺类型。"),
                Locale::En => format!("Parameter #{row} is missing a type."),
            });
        }
        params.push(RoutineParamDraft { mode, name: name.to_owned(), type_name });
    }
    Ok(params)
}
// ---------------------------------------------------------------- 回执与失败判定

/// 逐步回执是否算完成：被拦下、失败、跳过、未知、回滚都不算。
///
/// 只有全部 Ok 才允许显示统一的“已执行”，与结构页、管理页一致。
pub fn receipt_all_ok(receipt: &crate::ddl::Receipt) -> bool {
    // 和结构页、管理页、危险操作层同一处判定：只有每一条都 Ok 才算完成。
    crate::app::views::structure::receipt::ReceiptOutcome::of(receipt).is_success()
}

/// 一步的执行状态：用固定的技术标识，不跟着界面语言变，免得和服务端原文混在一起看不懂。
pub fn step_status_text(status: crate::ddl::StepStatus, locale: Locale) -> &'static str {
    crate::app::views::structure::receipt::step_text(status, locale)
}

/// 执行失败后要不要保留草稿：除了“只删除成功”，其它结果都留着。
///
/// 删除成功时对象已经不在了，草稿再留着只会让人以为还能再删一次。
pub fn keeps_draft(verb: EditorVerb, receipt: Option<&crate::ddl::Receipt>) -> bool {
    match (verb, receipt) {
        (EditorVerb::Drop, Some(receipt)) => {
            crate::app::views::structure::receipt::ReceiptOutcome::of(receipt).keeps_draft()
        }
        _ => true,
    }
}

/// 一次执行的结局。只有这三种，界面据此决定留什么、读什么、关不关。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecuteOutcome {
    /// 全部步骤 Ok：这次改动已经在服务器上生效。
    Done,
    /// 执行链直接返回错误，连逐步回执都没有。
    Failed,
    /// 有回执但没全部成功：可能做了一半（例如 DROP 成功、CREATE 失败）。
    Partial,
}

impl ExecuteOutcome {
    /// 这个结局自带的说明文案键。失败没有：原始错误由调用方原样写进提示。
    pub fn note_key(self) -> Option<&'static str> {
        match self {
            ExecuteOutcome::Done => Some("structure.preview.done"),
            ExecuteOutcome::Partial => Some("objectEditor.partial"),
            ExecuteOutcome::Failed => None,
        }
    }
}

/// 执行结束后界面该做什么。纯决策：不碰会话、不发起 IO，可以直接单测。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AfterExecute {
    pub outcome: ExecuteOutcome,
    /// 读回对象真实定义，且只更新 detail：不清表单、不清回执、不动提示。
    pub refresh_detail: bool,
    /// 表单草稿留着：失败后还能改了再试。为 false 时窗口收起——那是对象已经不存在的删除成功。
    pub keep_draft: bool,
    /// 让外壳刷新这个对象：对象树与定义页跟着变。
    pub changed: bool,
}

/// 执行后的决策。`receipt` 为 None 表示执行链直接报错，没有逐步回执。
///
/// 留不留草稿只由 keeps_draft 推出来，界面不再另写一套「什么时候算失败」，
/// 免得两处判断各说一套、一半成功时窗口照样被收掉。
pub fn after_execute(verb: EditorVerb, receipt: Option<&crate::ddl::Receipt>) -> AfterExecute {
    let keep_draft = keeps_draft(verb, receipt);
    let Some(receipt) = receipt else {
        // 服务器或连接层直接拒绝：一行输入都没丢，读回真实状态用来核对，不关窗口。
        return AfterExecute { outcome: ExecuteOutcome::Failed, refresh_detail: true, keep_draft, changed: false };
    };
    if receipt_all_ok(receipt) {
        // 全部成功：保存要读回生效后的定义；删除后对象已经不在，读了只会得到错误。
        return AfterExecute { outcome: ExecuteOutcome::Done, refresh_detail: keep_draft, keep_draft, changed: true };
    }
    // 没全部成功：回执和草稿都留着，还要读回真实状态——可能只做了一半。
    AfterExecute { outcome: ExecuteOutcome::Partial, refresh_detail: true, keep_draft, changed: true }
}

#[cfg(test)]
mod receipt_tests {
    use super::*;
    use crate::ddl::model::StepReceipt;
    use crate::ddl::{Receipt, StepStatus};

    fn step(status: StepStatus) -> StepReceipt {
        StepReceipt { sql: "CREATE EVENT e ON SCHEDULE AT CURRENT_TIMESTAMP DO SELECT 1".to_owned(), label: "create".to_owned(), status, message: String::new() }
    }

    fn receipt(steps: Vec<StepReceipt>) -> Receipt {
        Receipt { blocked: Vec::new(), rule: String::new(), steps, target: "app.e".to_owned(), rebuild: false, ..Default::default() }
    }

    fn routine(body: &str) -> crate::catalog::objects::ObjectDetail {
        use crate::ddl::model::{ParamMode, RoutineKind, RoutineParamState, RoutineState};
        let param = |position, name: &str| RoutineParamState { position, mode: ParamMode::In, name: name.into(), type_name: "INT".into() };
        crate::catalog::objects::ObjectDetail::Routine(RoutineState {
            kind: RoutineKind::Procedure,
            name: "close_order".into(),
            params: vec![param(1, "p_order"), param(2, "p_total")],
            body: body.into(),
            ..RoutineState::default()
        })
    }

    /// 已有对象没读到定义：不显示表单，也生成不了任何语句；重新读取能再试；读到后才能编辑。
    /// 读到空定义（多半没有权限）时同样不能保存。
    #[gpui_kit::test]
    fn an_unread_definition_never_becomes_an_empty_form(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;
        use gpui_kit::test::TestWindowExt;
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let dir = std::env::temp_dir().join(format!("rillsql-object-editor-unread-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = std::sync::Arc::new(crate::application::AppServices::new(std::sync::Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
        let bounds = gpui_kit::Bounds { origin: gpui_kit::Point::default(), size: gpui_kit::size(gpui_kit::px(900.), gpui_kit::px(700.)) };
        let options = gpui_kit::WindowOptions { window_bounds: Some(gpui_kit::WindowBounds::Windowed(bounds)), ..Default::default() };
        let (window, pane) = cx
            .update(|cx| {
                gpui_kit::open_window(options, cx, |_, cx| {
                    cx.new(|cx| {
                        let mut pane = ObjectEditorPane::new(services);
                        pane.open_request(EditorRequest { name: "close_order".into(), ..EditorRequest::blank("conn-1", "app", "", "mysql", ObjectKind::Procedure) }, cx);
                        pane
                    })
                })
            })
            .unwrap();
        let shown = |cx: &mut gpui_kit::TestAppContext, id: &'static str| {
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.try_find(id).is_some_and(|found| found.visible())
            })
            .unwrap()
        };
        let form = ["object-editor-field-name", "object-editor-body", "object-editor-preview", "object-editor-drop"];
        assert!(shown(cx, "object-editor-loading"));
        assert!(form.iter().all(|id| !shown(cx, id)), "读取中不显示表单");
        let failed = |cx: &mut gpui_kit::TestAppContext| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while cx.update(|cx| pane.read(cx).session.detail_error.is_empty()) {
                assert!(std::time::Instant::now() < deadline, "读取没有结束");
                cx.run_until_parked();
            }
        };
        failed(cx);
        assert!(shown(cx, "object-editor-detail-error") && shown(cx, "object-editor-retry"));
        assert!(form.iter().all(|id| !shown(cx, id)), "读取失败不显示表单");
        for verb in [EditorVerb::Save, EditorVerb::Drop] {
            let refused = cx.update(|cx| pane.update(cx, |pane, _| {
                pane.session.verb = verb;
                pane.session.action()
            }));
            assert_eq!(refused.unwrap_err(), i18n::text(Locale::ZhCn, "objectEditor.unread"), "{verb:?}");
        }
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, _| pane.session.detail_error.clear());
            window.click("object-editor-retry", cx);
        })
        .unwrap();
        failed(cx);

        // 没有权限：定义是空的。能删，不能存。
        cx.update(|cx| pane.update(cx, |pane, cx| {
            pane.session.seed(&routine(""));
            cx.notify();
        }));
        assert!(shown(cx, "object-editor-empty") && shown(cx, "object-editor-retry") && shown(cx, "object-editor-drop"));
        assert!(!shown(cx, "object-editor-body") && !shown(cx, "object-editor-preview"));
        cx.update(|cx| pane.update(cx, |pane, cx| {
            pane.session.verb = EditorVerb::Save;
            assert!(pane.session.action().is_err());
            pane.session.seed(&routine("BEGIN END"));
            cx.notify();
        }));
        assert!(form.iter().all(|id| shown(cx, id)), "读到定义后可以编辑");
        // 删除按钮写明删的是什么；两个参数各占一行，编辑后仍是两个。
        cx.update_window(window, |_, window, cx| {
            assert_eq!(window.find("object-editor-drop").label(), Some("删除存储过程"));
            window.click("object-editor-params", cx);
            window.press("ctrl-end", cx);
            window.input("UNSIGNED", cx);
            window.render_frame(cx);
        })
        .unwrap();
        let params = cx.update(|cx| pane.read(cx).session.params.clone());
        assert!(params.contains("UNSIGNED"), "{params:?}");
        assert_eq!(params.lines().count(), 2, "{params:?}");

        // 替换没有成功：说清原对象怎么样了，原定义始终能复制；全部成功时不再给。
        use crate::ddl::model::Recovery;
        const ORIGINAL: &str = "CREATE PROCEDURE app.close_order()\nBEGIN END";
        let failed = |recovery| crate::ddl::Receipt { original: ORIGINAL.into(), recovery, ..receipt(vec![step(StepStatus::Ok), step(StepStatus::Failed)]) };
        for (recovery, said) in [
            (Recovery::Kept, "原对象还在"),
            (Recovery::Restored, "已按原定义重新创建"),
            (Recovery::Failed("ERROR 1418".into()), "ERROR 1418"),
            (Recovery::Unknown, "不知道原对象还在不在"),
        ] {
            let shown_receipt = failed(Some(recovery));
            assert!(crate::app::views::structure::receipt::problems(&shown_receipt).join(" ").contains(said), "{said}");
            cx.update(|cx| pane.update(cx, |pane, cx| {
                pane.session.receipt = Some(shown_receipt);
                cx.notify();
            }));
            assert!(shown(cx, "object-editor-recovery"), "{said}");
            cx.update_window(window, |_, window, cx| {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(String::new()));
                window.click("object-editor-original-copy", cx);
                assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(ORIGINAL));
            })
            .unwrap();
        }
        let gone = |cx: &mut gpui_kit::TestAppContext| cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.try_find("object-editor-original").is_none()
        }).unwrap();
        cx.update(|cx| pane.update(cx, |pane, cx| {
            pane.session.receipt = Some(crate::ddl::Receipt { original: ORIGINAL.into(), ..receipt(vec![step(StepStatus::Ok)]) });
            cx.notify();
        }));
        assert!(gone(cx), "成功之后不再给原定义");
        // 断线没有回执。
        cx.update(|cx| pane.update(cx, |pane, cx| {
            pane.session.receipt = None;
            pane.session.original = ORIGINAL.into();
            cx.notify();
        }));
        assert!(!gone(cx), "没有回执时也给原定义");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 执行没有回执：不停在执行中，也不说成失败；核对之前不能再确认。执行期间关掉则由外壳通知。
    #[gpui_kit::test]
    fn an_interrupted_save_is_unknown_and_a_closed_one_is_reported(cx: &mut gpui_kit::TestAppContext) {
        use crate::app::views::writes::End;
        use gpui_kit::AppContext as _;
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let dir = std::env::temp_dir().join(format!("rillsql-object-editor-run-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = std::sync::Arc::new(crate::application::AppServices::new(std::sync::Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
        let mut pane = None;
        let window = cx
            .update(|cx| {
                gpui_kit::open_window(gpui_kit::WindowOptions::default(), cx, |_, cx| {
                    let editor = cx.new(|_| ObjectEditorPane::new(services));
                    pane = Some(editor.clone());
                    editor
                })
            })
            .unwrap()
            .0;
        let editor = pane.unwrap();
        let start = |cx: &mut gpui_kit::TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                editor.update(cx, |pane, cx| {
                    pane.open_request(EditorRequest::blank("conn-1", "app", "", "mysql", ObjectKind::Event), cx);
                    pane.session.name = "purge".into();
                    pane.session.verb = EditorVerb::Drop;
                    pane.session.plan = Some(crate::ddl::Plan { blocked: Vec::new(), risks: Vec::new(), steps: Vec::new(), rule: String::new(), rebuild: false, target: String::new(), ..Default::default() });
                    let gate = pane.runs().hold();
                    pane.confirm(window, cx);
                    assert!(pane.runs().running());
                    gate
                })
            })
            .unwrap()
        };
        let settled = |cx: &mut gpui_kit::TestAppContext| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while cx.update(|cx| editor.update(cx, |pane, _| pane.runs().running())) {
                assert!(std::time::Instant::now() < deadline, "没有结束");
                cx.run_until_parked();
            }
        };

        drop(start(cx));
        settled(cx);
        cx.update_window(window, |_, window, cx| {
            editor.update(cx, |pane, cx| {
                assert_eq!(pane.runs().block(), Some("writes.unverified"));
                pane.session.plan = Some(crate::ddl::Plan { blocked: Vec::new(), risks: Vec::new(), steps: Vec::new(), rule: String::new(), rebuild: false, target: String::new(), ..Default::default() });
                pane.confirm(window, cx);
                assert!(!pane.runs().running(), "核对之前不再发送");
                assert!(pane.take_closed_report().is_none(), "编辑器还开着，在里面说明");
                // 换到别的对象再重新加载：读到的不是那一个，不解除。
                pane.open_request(EditorRequest::blank("conn-1", "app", "", "mysql", ObjectKind::Event), cx);
                pane.session.name = "other".into();
                pane.reload_to_verify(cx);
                assert_eq!(pane.runs().block(), Some("writes.unverified"));
                assert!(pane.session.note.contains("purge") && pane.session.note.contains("没有解除限制"), "{}", pane.session.note);
                pane.session.name = "purge".into();
                pane.reload_to_verify(cx);
            });
        })
        .unwrap();
        // 同一个对象，但连接没开着：没读到，也不解除。
        for _ in 0..10 {
            std::thread::sleep(std::time::Duration::from_millis(30));
            cx.run_until_parked();
        }
        cx.update_window(window, |_, _, cx| {
            editor.update(cx, |pane, _| {
                assert!(!pane.session.detail_error.is_empty(), "确实读过了");
                assert_eq!(pane.runs().block(), Some("writes.unverified"));
                assert!(pane.runs().verify());
            });
        })
        .unwrap();

        let gate = start(cx);
        cx.update(|cx| editor.update(cx, |pane, _| pane.close()));
        let _ = gate.send(());
        settled(cx);
        let report = cx.update(|cx| editor.update(cx, |pane, _| pane.take_closed_report())).expect("关掉后仍有结果");
        assert!(matches!(report.end, End::Failed(_)), "{:?}", report.end);
        assert!(report.run.target.contains("purge"));
        let _ = std::fs::remove_dir_all(&dir);
    }

}
