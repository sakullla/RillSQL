//! 对象编辑器的 GPUI 视图：事件、函数/存储过程与触发器的表单、预览、执行与逐步回执。
//!
//! 只做三件事：把表单写进 ObjectEditorSession、把草稿交给 ddl 计划层生成 SQL、把
//! Plan / Receipt 显示出来。不在这里拼 SQL，也不另建执行路径。

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::input::{Editor, EditorState, InputEvent, Textarea, TextareaState};
use gpui_kit::component::Sizable as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, TestSupportExt as _,
    Window, div, px, relative,
};

use crate::app::views::structure;
use crate::app::views::writes::{self, End, Report, Runs};
use crate::app::model::ObjectTarget;
use crate::application::AppServices;
use crate::catalog::model::ObjectKind;
use crate::connections::model::Engine;
use crate::ddl::model::{TriggerEvent, TriggerTiming};
use crate::i18n::{self, Locale};
use crate::ui::kit::ScrollAreaExt as _;
use crate::ui::kit::{self, FieldSpec, Fields, Palette, Radius, Space, Tip as _, TypeScale};

use super::{editable, title_key, EditorVerb, ObjectEditorSession};

/// 并排输入项的最小宽度：窄窗口里折成一列。
const FIELD_MIN_W: f32 = 150.;

/// 打开编辑器时要知道的目标：哪个连接、哪个库、哪类对象、叫什么。
pub struct EditorRequest {
    pub connection_id: String,
    pub database: String,
    pub schema: String,
    pub engine: String,
    pub kind: ObjectKind,
    /// 为空表示新建。
    pub name: String,
}

impl EditorRequest {
    /// 从对象树的目标起一份请求。
    pub fn of_object(target: &ObjectTarget, kind: ObjectKind) -> Self {
        Self {
            connection_id: target.connection_id.clone(),
            database: target.database.clone(),
            schema: target.schema.clone(),
            engine: target.engine.clone(),
            kind,
            name: target.name.clone(),
        }
    }

    /// 在某个库里新建一个对象。
    pub fn blank(connection_id: &str, database: &str, schema: &str, engine: &str, kind: ObjectKind) -> Self {
        Self {
            connection_id: connection_id.to_owned(),
            database: database.to_owned(),
            schema: schema.to_owned(),
            engine: engine.to_owned(),
            kind,
            name: String::new(),
        }
    }
}

/// 表单里的开关项：点击只改草稿，语句留到预览时由计划层生成。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorToggle {
    OneTime,
    Recurring,
    Enabled,
    Preserve,
    Before,
    After,
    Event(TriggerEvent),
}

pub struct ObjectEditorPane {
    pub session: ObjectEditorSession,
    services: Arc<AppServices>,
    fields: Fields<&'static str>,
    body_editor: Option<Entity<EditorState>>,
    body_sync: String,
    body_sub: Option<Subscription>,
    /// 参数一行一个，要用多行输入：单行输入框会吃掉换行，把几个参数连成一个。
    params_editor: Option<Entity<TextareaState>>,
    params_sync: String,
    params_sub: Option<Subscription>,
    focus: Option<FocusHandle>,
    focused_on_open: bool,
    previous_focus: Option<FocusHandle>,
    restore_focus: Option<FocusHandle>,
    open: bool,
    loading: bool,
    previewing: bool,
    executing: bool,
    /// 每次打开或换目标自增：旧目标的异步回执不再写进新会话。
    epoch: u64,
    /// 执行成功后要让外壳刷新的对象：连接、库、种类、名字。
    changed: Option<(String, String, ObjectKind, String)>,
    runs: Runs,
    /// 最近一次执行的目标：结果未知时只有重新读到它才算核对过。
    written: Option<WrittenObject>,
    /// 执行期间编辑器被关掉或换了对象：结局交给外壳用通知说明。
    closed_report: Option<Report>,
}

/// 一次执行落在哪个对象上：连接、库、模式、种类、名字。
type WrittenObject = (String, String, String, ObjectKind, String);

impl ObjectEditorPane {
    pub fn new(services: Arc<AppServices>) -> Self {
        Self {
            session: ObjectEditorSession::default(),
            services,
            fields: Fields::default(),
            body_editor: None,
            body_sync: String::new(),
            body_sub: None,
            params_editor: None,
            params_sync: String::new(),
            params_sub: None,
            focus: None,
            focused_on_open: false,
            previous_focus: None,
            restore_focus: None,
            open: false,
            loading: false,
            previewing: false,
            executing: false,
            epoch: 0,
            changed: None,
            runs: Runs::default(),
            written: None,
            closed_report: None,
        }
    }

    pub fn take_closed_report(&mut self) -> Option<Report> {
        self.closed_report.take()
    }

    #[cfg(test)]
    pub fn runs(&mut self) -> &mut Runs {
        &mut self.runs
    }

    fn verified(&mut self) {
        if self.runs.verify() {
            self.session.note = i18n::text(self.session.locale, "writes.checked");
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn set_locale(&mut self, locale: Locale) {
        self.session.locale = locale;
    }

    pub fn take_changed(&mut self) -> Option<(String, String, ObjectKind, String)> {
        self.changed.take()
    }

    /// 关闭编辑器：草稿与预览一起丢掉，不留半份状态给下一次打开。
    pub fn close(&mut self) {
        self.open = false;
        self.focused_on_open = false;
        if let Some(prev) = self.previous_focus.take() {
            self.restore_focus = Some(prev);
        }
        self.epoch += 1;
        self.loading = false;
        self.previewing = false;
        self.executing = false;
        self.session.cancel();
        self.session.note.clear();
        self.reset_editors();
    }

    fn reset_editors(&mut self) {
        self.body_editor = None;
        self.body_sync.clear();
        self.body_sub = None;
        self.params_editor = None;
        self.params_sync.clear();
        self.params_sub = None;
    }

    /// 在窗口上下文里关闭编辑器，并立即把焦点归还给打开模态前的控件。
    fn close_in_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close();
        if let Some(prev) = self.restore_focus.take() {
            window.focus(&prev, cx);
        }
    }

    /// 打开编辑器。已有对象先从服务器读回真实状态；新建只起一份空草稿。
    pub fn open_request(&mut self, request: EditorRequest, cx: &mut Context<Self>) {
        if !editable(request.kind) {
            self.session.note = super::unsupported_kind_error(self.session.locale);
            return;
        }
        let locale = self.session.locale;
        let new_object = request.name.trim().is_empty();
        self.session = ObjectEditorSession {
            locale,
            connection_id: request.connection_id,
            database: request.database,
            schema: request.schema,
            engine: request.engine,
            kind: request.kind,
            name: request.name.trim().to_owned(),
            unread: !new_object,
            ..ObjectEditorSession::default()
        };
        self.open = true;
        self.focused_on_open = false;
        self.previous_focus = None;
        self.restore_focus = None;
        self.epoch += 1;
        self.previewing = false;
        self.executing = false;
        self.loading = !new_object;
        self.reset_editors();
        if !new_object {
            self.load(cx);
        }
        cx.notify();
    }

    /// 首次打开时读回对象定义并填进表单。执行后不要走这条路径：seed 会覆盖草稿并清掉回执。
    pub fn load(&mut self, cx: &mut Context<Self>) {
        self.read_detail(true, false, cx);
    }

    /// 执行结束后读回对象真实状态：只更新 detail，不清表单、不清回执、不动提示、不关窗口。
    pub fn refresh_detail(&mut self, cx: &mut Context<Self>) {
        self.read_detail(false, false, cx);
    }

    fn current_object(&self) -> WrittenObject {
        let session = &self.session;
        (session.connection_id.clone(), session.database.clone(), session.schema.clone(), session.kind, session.name.trim().to_owned())
    }

    /// 重新读取结果未知的那次执行所在的对象；读到之后才解除限制。
    pub(crate) fn reload_to_verify(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.runs.unverified().map(|run| run.target.clone()) else { return };
        if self.written.as_ref() == Some(&self.current_object()) {
            self.read_detail(false, true, cx);
        } else {
            // 编辑器已经换到别的对象，或者改了名字。
            self.session.note = i18n::fill(&i18n::text(self.session.locale, "writes.elsewhere"), &[("target", &target)]);
        }
        cx.notify();
    }

    /// 读回对象当前状态。读失败只把原始原因记进 detail_error，不动服务器。
    ///
    /// `seed_form` 决定读回之后要不要用服务器状态填表单：首次打开要，执行后不要。
    fn read_detail(&mut self, seed_form: bool, verifying: bool, cx: &mut Context<Self>) {
        if self.session.name.trim().is_empty() {
            return;
        }
        let Ok(engine) = Engine::parse(&self.session.engine) else {
            self.session.detail_error = format!("不支持的数据库 {}", self.session.engine);
            self.loading = false;
            cx.notify();
            return;
        };
        let services = Arc::clone(&self.services);
        let connection = self.session.connection_id.clone();
        let database = self.session.database.clone();
        let kind = self.session.kind;
        let name = self.session.name.clone();
        let expected = name.clone();
        let epoch = self.epoch;
        self.loading = true;
        let pane = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            crate::app::views::grid::runtime_for_views().spawn(async move {
                let result = match services.connections.catalog_session(&connection) {
                    Some(session) => crate::catalog::objects::read_object_detail(&session, engine, &database, kind, &name).await,
                    None => Err("这条连接还没有打开，没有另开新的连接。".to_owned()),
                };
                let _ = tx.send(result);
            });
            let Ok(result) = rx.await else { return };
            cx.update(|cx| {
                let Some(pane) = pane.upgrade() else { return };
                pane.update(cx, |this, cx| {
                    if this.epoch != epoch || this.session.kind != kind || this.session.name != expected {
                        return;
                    }
                    this.loading = false;
                    if verifying && result.is_ok() {
                        this.verified();
                    }
                    match result {
                        // 还没读到过定义时，任何一次读回都要填表单：不能让空表单顶着已有对象的名字。
                        Ok(detail) if seed_form || this.session.unread => {
                            // 首次打开：读回的结构化状态填进表单；主体由编辑器在下一帧按模型同步。
                            this.session.seed(&detail);
                        }
                        Ok(detail) => {
                            // 执行后：只记下服务器现状用来核对，表单、回执与提示都保持原样。
                            this.session.apply_detail(detail);
                        }
                        Err(message) => {
                            this.session.detail = None;
                            this.session.detail_error = message;
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// 表单里的一个文本框写回模型。任何输入都作废上一次预览。
    fn on_field(pane: &mut Self, key: &'static str, value: String, cx: &mut Context<Self>) {
        pane.session.set_field(key, value);
        if key == "name" {
            // 改了名字就不再是读回来的那个对象：清掉原对象状态，避免拿旧名去改新名。
            pane.session.detail = None;
            pane.session.detail_error.clear();
        }
        cx.notify();
    }

    /// 换对象种类：换一份草稿，避免把事件主体当成触发器主体提交。
    pub fn choose_kind(&mut self, kind: ObjectKind, cx: &mut Context<Self>) {
        if !editable(kind) {
            return;
        }
        let connection_id = self.session.connection_id.clone();
        let database = self.session.database.clone();
        let schema = self.session.schema.clone();
        let engine = self.session.engine.clone();
        self.session.set_kind(kind);
        self.session.connection_id = connection_id;
        self.session.database = database;
        self.session.schema = schema;
        self.session.engine = engine;
        self.body_sync = String::new();
        cx.notify();
    }

    fn ensure_body_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<EditorState> {
        if let Some(editor) = self.body_editor.clone() {
            return editor;
        }
        let initial = self.session.body.clone();
        let editor = cx.new(|cx| EditorState::new(window, cx).language("sql").line_number(true).soft_wrap(true).default_value(initial));
        self.body_sync = self.session.body.clone();
        self.body_sub = Some(cx.subscribe(&editor, |this, state, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let text = state.read(cx).value().to_string();
                if this.session.body != text {
                    this.session.body = text;
                    this.session.cancel();
                    cx.notify();
                }
            }
        }));
        self.body_editor = Some(editor.clone());
        editor
    }

    fn ensure_params_editor(&mut self, label: &str, window: &mut Window, cx: &mut Context<Self>) -> Entity<TextareaState> {
        if let Some(editor) = self.params_editor.clone() {
            return editor;
        }
        let initial = self.session.params.clone();
        let placeholder = SharedString::from(label.to_owned());
        let editor = cx.new(|cx| TextareaState::new(window, cx).placeholder(placeholder).default_value(initial));
        self.params_sync = self.session.params.clone();
        self.params_sub = Some(cx.subscribe(&editor, |this, state, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let text = state.read(cx).value().to_string();
                if this.session.params != text {
                    Self::on_field(this, "params", text, cx);
                }
            }
        }));
        self.params_editor = Some(editor.clone());
        editor
    }

    /// 预览当前草稿。语句由 ddl 计划层生成，这里只把结果收进来。
    pub fn preview_with(&mut self, verb: EditorVerb, cx: &mut Context<Self>) {
        if self.previewing || self.executing {
            return;
        }
        self.session.verb = verb;
        let action = match self.session.action() {
            Ok(action) => action,
            Err(message) => {
                self.session.note = message;
                cx.notify();
                return;
            }
        };
        let request = match crate::application::ddl::request(
            self.session.database.clone(),
            self.session.schema.clone(),
            &self.session.engine,
            action,
        ) {
            Ok(request) => request,
            Err(message) => {
                self.session.note = message;
                cx.notify();
                return;
            }
        };
        let services = Arc::clone(&self.services);
        let connection = self.session.connection_id.clone();
        let epoch = self.epoch;
        let pane = cx.entity().downgrade();
        self.previewing = true;
        self.session.note.clear();
        cx.notify();
        cx.spawn(async move |_, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            crate::app::views::grid::runtime_for_views().spawn(async move {
                let result = crate::application::ddl::preview_request(&services.connections, &connection, &request).await;
                let _ = tx.send(result);
            });
            let Ok(result) = rx.await else { return };
            cx.update(|cx| {
                let Some(pane) = pane.upgrade() else { return };
                pane.update(cx, |this, cx| {
                    if this.epoch != epoch {
                        return;
                    }
                    this.previewing = false;
                    match result {
                        Ok(plan) => this.session.plan = Some(plan),
                        Err(message) => this.session.note = message,
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// 执行已确认的预览：语句必须与预览时逐字一致（由执行链再核对一次）。
    pub fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.executing || self.previewing {
            return;
        }
        // 上一次写入（可能是关掉之前的那个对象）还没有结果，或者结果未知。
        if let Some(key) = self.runs.block() {
            self.session.note = i18n::text(self.session.locale, key);
            cx.notify();
            return;
        }
        let Some(sql) = self.session.confirmed_sql() else {
            self.session.note = i18n::text(self.session.locale, "structure.preview.need");
            cx.notify();
            return;
        };
        let action = match self.session.action() {
            Ok(action) => action,
            Err(message) => {
                self.session.note = message;
                cx.notify();
                return;
            }
        };
        let request = match crate::application::ddl::request(
            self.session.database.clone(),
            self.session.schema.clone(),
            &self.session.engine,
            action,
        ) {
            Ok(request) => request,
            Err(message) => {
                self.session.note = message;
                cx.notify();
                return;
            }
        };
        let services = Arc::clone(&self.services);
        let connection = self.session.connection_id.clone();
        let changed_connection = connection.clone();
        let epoch = self.epoch;
        let kind = self.session.kind;
        let name = self.session.name.trim().to_owned();
        let database = self.session.database.clone();
        self.executing = true;
        self.session.original = self.session.plan.as_ref().map(|plan| plan.original.clone()).unwrap_or_default();
        let original = self.session.original.clone();
        self.written = Some(self.current_object());
        let (id, gate) = self.runs.begin("", format!("{connection} / {database}.{name}"), sql.clone());
        cx.notify();
        cx.spawn_in(window, async move |pane, cx| {
            let result =
                writes::deliver(gate, async move { crate::application::ddl::execute_request(&services.connections, &connection, &request, &sql, true).await }).await;
            let _ = pane.update_in(cx, |this, window, cx| {
                let end = match &result {
                    None => End::Unknown,
                    Some(Ok(receipt)) if structure::receipt::outcome_unknown(receipt) => End::Unknown,
                    Some(Ok(receipt)) if super::receipt_all_ok(receipt) => End::Done,
                    Some(Ok(receipt)) => End::Failed(structure::receipt::problems(receipt).join(" ")),
                    Some(Err(message)) => End::Failed(message.clone()),
                };
                if let Some(run) = this.runs.settle(id) {
                    this.runs.conclude(run, end.clone());
                }
                if this.epoch != epoch {
                    // 编辑器已经关掉或换了对象：不动现在的表单，结果用通知说明，对象树照样刷新。
                    this.closed_report = this.runs.take_report();
                    // 原对象可能已经不在：表单没了，原定义跟着通知走。
                    let kept = matches!(&result, Some(Ok(receipt)) if receipt.recovery == Some(crate::ddl::model::Recovery::Kept));
                    if let Some(report) = this.closed_report.as_mut().filter(|_| end != End::Done && !kept && !original.is_empty()) {
                        report.run.target.push_str(&format!("\n{}\n{original}", i18n::text(this.session.locale, "receipt.original")));
                    }
                    if end == End::Done {
                        this.changed = Some((changed_connection, database, kind, name));
                    }
                    cx.notify();
                    return;
                }
                let Some(result) = result else {
                    this.executing = false;
                    this.session.plan = None;
                    cx.notify();
                    return;
                };
                this.executing = false;
                let verb = this.session.verb;
                this.session.plan = None;
                let target = (changed_connection, database, kind, name);
                match result {
                    Ok(receipt) => {
                        let decision = super::after_execute(verb, Some(&receipt));
                        this.session.receipt = Some(receipt);
                        // 结局自带的文案直接写进提示，读回真实状态时不会被冲掉。
                        if let Some(key) = decision.outcome.note_key() {
                            this.session.note = i18n::text(this.session.locale, key);
                        }
                        this.settle_after_execute(decision, target, window, cx);
                    }
                    Err(message) => {
                        // 执行链直接报错：一份输入都不丢，原始错误原样留在提示里。
                        let decision = super::after_execute(verb, None);
                        this.session.receipt = None;
                        this.session.note = message;
                        this.settle_after_execute(decision, target, window, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 执行后收尾：留草稿、收窗口、读回真实定义，只在这里落地。
    ///
    /// 决策来自 after_execute（纯函数，单测覆盖）：草稿不该留就意味着窗口收起，
    /// 其余情况一律保留表单与回执，只是再读一次服务器现状。
    pub(crate) fn settle_after_execute(
        &mut self,
        decision: super::AfterExecute,
        target: (String, String, ObjectKind, String),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if decision.changed {
            self.changed = Some(target);
        }
        if !decision.keep_draft {
            self.close_in_window(window, cx);
            return;
        }
        if decision.refresh_detail && !self.session.name.trim().is_empty() {
            self.refresh_detail(cx);
        }
    }

    // ---------------------------------------------------------------- 渲染

    fn heading(&self, entity: &Entity<Self>, metrics: &kit::Metrics, p: &Palette) -> AnyElement {
        let locale = self.session.locale;
        let title = SharedString::from(i18n::text(locale, title_key(self.session.kind)));
        let close_owner = entity.clone();
        // 改已有对象时标题带上对象名；库名是目标，写在后面。
        let existing = self.session.is_edit() || self.session.unread;
        let mut place = Vec::new();
        if existing {
            place.push(self.session.name.trim().to_owned());
        }
        if !self.session.database.is_empty() {
            place.push(self.session.database.clone());
        }
        let place = SharedString::from(place.join(" · "));
        let head = div()
            .id("object-editor-header")
            .test_support()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(Space::MD))
            .px(px(metrics.card_pad()))
            .pt(px(Space::LG))
            .pb(px(Space::MD))
            .child(kit::title(title, TypeScale::LG, p))
            .child(div().id("object-editor-target").test_support().min_w_0().truncate().text_size(px(TypeScale::SM)).text_color(p.text_muted).tooltip_text(place.clone()).child(place));
        head.child(div().flex_1().min_w_0())
            .child(
                kit::icon_button(
                    "object-editor-header-close",
                    IconName::X,
                    SharedString::from(i18n::text(locale, "common.close")),
                    move |_, window, cx| {
                        close_owner.update(cx, |pane, cx| {
                            pane.close_in_window(window, cx);
                            cx.notify();
                        });
                    },
                )
                .xsmall(),
            )
            .into_any_element()
    }

    fn kind_choices(&self, entity: &Entity<Self>, p: &Palette, metrics: &kit::Metrics, locale: Locale) -> AnyElement {
        let items = super::EDITABLE_KINDS
            .iter()
            .map(|&kind| {
                let owner = entity.clone();
                let selected = self.session.kind == kind;
                let label = SharedString::from(i18n::text(locale, title_key(kind)));
                let id = SharedString::from(format!("object-editor-kind-{}", kind_name(kind)));
                let click = kit::click(move |_, _, cx| {
                    owner.update(cx, |pane, cx| pane.choose_kind(kind, cx));
                });
                (id, label, selected, click)
            })
            .collect();
        kit::segmented_sized(items, p, metrics.control_h)
    }

    fn field(&mut self, key: &'static str, label: SharedString, placeholder: &str, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let value = self.session.field(key);
        let p = Palette::of(cx);
        let state = self.fields.bind(key, &value, FieldSpec { placeholder, masked: false }, window, cx, Self::on_field);
        let input = kit::text_input(SharedString::from(format!("object-editor-field-{key}")), &state, label.clone()).small();
        div().flex_1().min_w(px(FIELD_MIN_W)).child(kit::form_row(label, input, &p)).into_any_element()
    }

    fn params_field(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = Palette::of(cx);
        let label = i18n::text(self.session.locale, "objectEditor.params");
        let value = self.session.params.clone();
        let editor = self.ensure_params_editor("IN name VARCHAR(64)", window, cx);
        if self.params_sync != value {
            self.params_sync = value.clone();
            if editor.read(cx).value().as_ref() != value {
                editor.update(cx, |state, cx| state.set_value(value.clone(), window, cx));
            }
        }
        // 至少两行，看得出能写多个；多了在框里滚动。
        let rows = value.lines().count().clamp(2, 6) as f32;
        let height = rows * kit::line_height(TypeScale::MD) + Space::LG;
        kit::form_row(
            label.clone(),
            div().id("object-editor-params").test_support().child(Textarea::new(&editor).small().h(px(height)).aria_label(label)),
            &p,
        )
    }

    fn body_field(&mut self, label: SharedString, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = Palette::of(cx);
        let locale = self.session.locale;
        let value = self.session.body.clone();
        let editor = self.ensure_body_editor(window, cx);
        // 模型改过主体（读回、换种类、换目标）就推给编辑器；模型没变时不碰输入框，免得冲掉刚打的字。
        kit::sync_editor(&editor, &mut self.body_sync, &value, window, cx);
        kit::form_row(
            label,
            div()
                .id("object-editor-body")
                .test_support()
                .h(px(Space::XXL * 8.))
                .border_1()
                .border_color(p.line)
                .rounded(px(Radius::CONTROL))
                .overflow_hidden()
                .child(
                    Editor::new(&editor)
                        .h(relative(1.))
                        .bordered(false)
                        .aria_label(SharedString::from(i18n::text(locale, "objectEditor.bodyAria"))),
                ),
            &p,
        )
    }

    /// 开关只改草稿：任何一次点击都作废上一次预览，语句仍由计划层重新生成。
    fn apply_toggle(&mut self, toggle: EditorToggle, cx: &mut Context<Self>) {
        match toggle {
            EditorToggle::OneTime => self.session.one_time = true,
            EditorToggle::Recurring => self.session.one_time = false,
            EditorToggle::Enabled => self.session.enabled = !self.session.enabled,
            EditorToggle::Preserve => self.session.preserve = !self.session.preserve,
            EditorToggle::Before => self.session.timing_after = false,
            EditorToggle::After => self.session.timing_after = true,
            EditorToggle::Event(event) => self.session.event_kind = event,
        }
        self.session.cancel();
        cx.notify();
    }

    fn toggle(&self, id: &'static str, on: bool, label: SharedString, entity: &Entity<Self>, toggle: EditorToggle, p: &Palette) -> AnyElement {
        let owner = entity.clone();
        kit::switch(id, label, on, p, move |_, _, cx| owner.update(cx, |pane, cx| pane.apply_toggle(toggle, cx)))
    }

    fn event_form(&mut self, entity: &Entity<Self>, p: &Palette, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let locale = self.session.locale;
        let mut form = div().flex().flex_col().gap(px(Space::MD));
        form = form.child(self.field("name", SharedString::from(i18n::text(locale, "catalog.overview.name")), "e.g. purge_sessions", window, cx));
        // 单次 / 周期：只决定下面出现哪几个输入框，语句仍由计划层生成。
        let one_time = self.session.one_time;
        let metrics = kit::Metrics::of(cx);
        let one_time_owner = entity.clone();
        let recurring_owner = entity.clone();
        let schedule = kit::segmented_sized(
            vec![
                (
                    SharedString::from("object-editor-one-time"),
                    SharedString::from(i18n::text(locale, "objectEditor.oneTime")),
                    one_time,
                    kit::click(move |_, _, cx| one_time_owner.update(cx, |pane, cx| pane.apply_toggle(EditorToggle::OneTime, cx))),
                ),
                (
                    SharedString::from("object-editor-recurring"),
                    SharedString::from(i18n::text(locale, "objectEditor.recurring")),
                    !one_time,
                    kit::click(move |_, _, cx| recurring_owner.update(cx, |pane, cx| pane.apply_toggle(EditorToggle::Recurring, cx))),
                ),
            ],
            p,
            metrics.control_h,
        );
        form = form.child(kit::form_row(i18n::text(locale, "objectEditor.schedule"), schedule, p));
        if one_time {
            form = form.child(self.field("at", SharedString::from(i18n::text(locale, "objectEditor.at")), "2026-01-01 00:00:00", window, cx));
        } else {
            let mut recurring = div().flex().flex_wrap().items_end().gap(px(Space::LG));
            recurring = recurring.child(self.field("every", SharedString::from(i18n::text(locale, "objectEditor.every")), "1", window, cx));
            recurring = recurring.child(self.field("unit", SharedString::from(i18n::text(locale, "objectEditor.unit")), "DAY", window, cx));
            recurring = recurring.child(self.field("starts", SharedString::from(i18n::text(locale, "objectEditor.starts")), "2026-01-01 00:00:00", window, cx));
            recurring = recurring.child(self.field("ends", SharedString::from(i18n::text(locale, "objectEditor.ends")), "2030-01-01 00:00:00", window, cx));
            form = form.child(recurring);
        }
        let enabled = self.session.enabled;
        let preserve = self.session.preserve;
        let mut flags = div().flex().flex_wrap().items_center().gap_x(px(Space::XXL)).gap_y(px(Space::MD));
        flags = flags.child(self.toggle(
            "object-editor-enabled",
            enabled,
            SharedString::from(i18n::text(locale, "objectEditor.enabled")),
            entity,
            EditorToggle::Enabled,
            p,
        ));
        flags = flags.child(self.toggle(
            "object-editor-preserve",
            preserve,
            SharedString::from(i18n::text(locale, "objectEditor.preserveOn")),
            entity,
            EditorToggle::Preserve,
            p,
        ));
        form = form.child(flags);
        let comment_label = i18n::text(locale, "structure.field.comment");
        form = form.child(self.field("comment", SharedString::from(comment_label.clone()), &comment_label, window, cx));
        form = form.child(self.body_field(SharedString::from(i18n::text(locale, "objectEditor.doBody")), window, cx));
        if self.session.detail.as_ref().and_then(|detail| detail.scheduler_running()) == Some(false) {
            form = form.child(
                div()
                    .id("object-editor-scheduler-off")
                    .test_support()
                    .child(kit::banner(kit::BannerTone::Warn, IconName::TriangleAlert, i18n::text(locale, "objectEditor.schedulerOff"), None, p)),
            );
        }
        form.into_any_element()
    }

    fn routine_form(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let locale = self.session.locale;
        let function = self.session.kind == ObjectKind::Function;
        let mut form = div().flex().flex_col().gap(px(Space::MD));
        form = form.child(self.field("name", SharedString::from(i18n::text(locale, "catalog.overview.name")), "e.g. total_orders", window, cx));
        form = form.child(self.params_field(window, cx));
        if function {
            form = form.child(self.field("returns", SharedString::from(i18n::text(locale, "objectEditor.returns")), "BIGINT", window, cx));
        }
        form = form.child(self.body_field(SharedString::from(i18n::text(locale, "structure.section.definition")), window, cx));
        form.into_any_element()
    }

    fn trigger_form(&mut self, entity: &Entity<Self>, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let locale = self.session.locale;
        let mut form = div().flex().flex_col().gap(px(Space::MD));
        form = form.child(self.field("name", SharedString::from(i18n::text(locale, "catalog.overview.name")), "e.g. audit_orders", window, cx));
        form = form.child(self.field(
            "table",
            SharedString::from(i18n::text(locale, "objectEditor.table")),
            "orders",
            window,
            cx,
        ));
        let p = Palette::of(cx);
        let metrics = kit::Metrics::of(cx);
        let before = !self.session.timing_after;
        let before_owner = entity.clone();
        let after_owner = entity.clone();
        let timing = kit::segmented_sized(
            vec![
                (
                    SharedString::from("object-editor-before"),
                    SharedString::from(TriggerTiming::Before.keyword()),
                    before,
                    kit::click(move |_, _, cx| before_owner.update(cx, |pane, cx| pane.apply_toggle(EditorToggle::Before, cx))),
                ),
                (
                    SharedString::from("object-editor-after"),
                    SharedString::from(TriggerTiming::After.keyword()),
                    !before,
                    kit::click(move |_, _, cx| after_owner.update(cx, |pane, cx| pane.apply_toggle(EditorToggle::After, cx))),
                ),
            ],
            &p,
            metrics.control_h,
        );
        let event_items = [TriggerEvent::Insert, TriggerEvent::Update, TriggerEvent::Delete]
            .into_iter()
            .map(|event| {
                let on = self.session.event_kind == event;
                let id = match event {
                    TriggerEvent::Insert => "object-editor-insert",
                    TriggerEvent::Update => "object-editor-update",
                    TriggerEvent::Delete => "object-editor-delete",
                };
                let owner = entity.clone();
                (
                    SharedString::from(id),
                    SharedString::from(event.keyword()),
                    on,
                    kit::click(move |_, _, cx| owner.update(cx, |pane, cx| pane.apply_toggle(EditorToggle::Event(event), cx))),
                )
            })
            .collect();
        let events = kit::segmented_sized(event_items, &p, metrics.control_h);
        form = form.child(kit::form_row(
            i18n::text(locale, "objectEditor.fires"),
            div().flex().flex_wrap().items_center().gap(px(Space::MD)).child(timing).child(events),
            &p,
        ));
        form = form.child(self.body_field(SharedString::from(i18n::text(locale, "objectEditor.triggerBody")), window, cx));
        form.into_any_element()
    }

    fn actions(&self, entity: &Entity<Self>, metrics: &kit::Metrics, p: &Palette, locale: Locale) -> AnyElement {
        if let Some(plan) = &self.session.plan {
            let back = entity.clone();
            let owner = entity.clone();
            let danger = self.session.verb == EditorVerb::Drop || plan.rebuild;
            let confirm = move |_: &gpui_kit::ClickEvent, window: &mut Window, cx: &mut App| {
                owner.update(cx, |pane, cx| pane.confirm(window, cx));
            };
            let label = SharedString::from(i18n::text(locale, "structure.action.confirm"));
            return div()
                .id("object-editor-footer")
                .test_support()
                .flex_none()
                .flex()
                .flex_wrap()
                .justify_end()
                .items_center()
                .gap(px(Space::SM))
                .px(px(metrics.card_pad()))
                .py(px(Space::MD))
                .border_t_1()
                .border_color(p.line_soft)
                .child(kit::secondary_button(
                    "object-editor-cancel",
                    Some(IconName::ArrowLeft),
                    SharedString::from(i18n::text(locale, "structure.action.cancel")),
                    move |_, _, cx| {
                        back.update(cx, |pane, cx| {
                            pane.session.cancel();
                            cx.notify();
                        });
                    },
                ).disabled(self.executing))
                .when(plan.blocked.is_empty(), |this| {
                    let button = if danger {
                        kit::danger_button("object-editor-confirm", Some(IconName::TriangleAlert), label, confirm)
                    } else {
                        kit::primary_button("object-editor-confirm", Some(IconName::Check), label, confirm)
                    };
                    this.child(button.disabled(self.executing))
                })
                .into_any_element();
        }
        let mut left = div().flex().flex_wrap().items_center().gap(px(Space::SM));
        if self.session.is_edit() {
            let owner = entity.clone();
            left = left.child(kit::danger_soft_button(
                "object-editor-drop",
                Some(IconName::Trash),
                SharedString::from(i18n::text(locale, super::drop_key(self.session.kind))),
                move |_, _, cx| owner.update(cx, |pane, cx| pane.preview_with(EditorVerb::Drop, cx)),
            ));
        }
        if self.session.kind == ObjectKind::Event && self.session.is_edit() {
            // 启停是独立动作：走现成的 SetEventEnabled 计划，不重写整个事件定义。
            let enable = !self.session.enabled;
            let owner = entity.clone();
            let text = i18n::text(locale, if enable { "objectEditor.enable" } else { "objectEditor.disable" });
            left = left.child(kit::secondary_button(
                "object-editor-enable",
                None,
                SharedString::from(text),
                move |_, _, cx| {
                    owner.update(cx, |pane, cx| {
                        let verb = if enable { EditorVerb::Enable } else { EditorVerb::Disable };
                        pane.preview_with(verb, cx);
                    })
                },
            ));
        }
        let close_owner = entity.clone();
        let preview_owner = entity.clone();
        let right = div()
            .flex()
            .items_center()
            .gap(px(Space::SM))
            .child(kit::subtle_button(
                "object-editor-close",
                None,
                SharedString::from(i18n::text(locale, "common.close")),
                move |_, window, cx| {
                    close_owner.update(cx, |pane, cx| {
                        pane.close_in_window(window, cx);
                        cx.notify();
                    })
                },
            ))
            // 没读到定义时没有可保存的内容，按钮也不出现。
            .when(self.form_ready(), |this| {
                this.child(kit::primary_button(
                    "object-editor-preview",
                    Some(IconName::Eye),
                    SharedString::from(i18n::text(locale, "structure.action.preview")),
                    move |_, _, cx| preview_owner.update(cx, |pane, cx| pane.preview_with(EditorVerb::Save, cx)),
                ))
            });
        div()
            .id("object-editor-footer")
            .test_support()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(Space::SM))
            .px(px(metrics.card_pad()))
            .py(px(Space::MD))
            .border_t_1()
            .border_color(p.line_soft)
            .child(left)
            .child(div().flex_1().min_w_0())
            .child(right)
            .into_any_element()
    }

    /// 表单可以编辑：新建的草稿，或已经读到非空定义的对象。
    fn form_ready(&self) -> bool {
        !self.session.unread && !self.session.hollow()
    }

    /// 已有对象的定义读不到或是空的：说明原因并能重新读取，不拿空表单顶替。
    fn unread_state(&self, entity: &Entity<Self>, metrics: &kit::Metrics, p: &Palette, locale: Locale) -> AnyElement {
        if self.loading {
            return div().id("object-editor-loading").test_support().child(kit::loading_state(i18n::text(locale, "objectEditor.loading"), p)).into_any_element();
        }
        let owner = entity.clone();
        let retry = kit::secondary_button("object-editor-retry", Some(IconName::RefreshCw), i18n::text(locale, "admin.action.retry"), move |_, _, cx| {
            owner.update(cx, |pane, cx| {
                pane.load(cx);
                cx.notify();
            })
        });
        if self.session.unread {
            let kind = i18n::text(locale, title_key(self.session.kind));
            let heading = i18n::fill(&i18n::text(locale, "objectEditor.loadFailed"), &[("kind", &kind), ("name", self.session.name.trim())]);
            let reason = crate::ddl::english::localize(&self.session.detail_error, locale);
            return div()
                .id("object-editor-detail-error")
                .test_support()
                .flex()
                .flex_col()
                .child(kit::error_state_with_action(heading, format!("{reason}\n{}", i18n::text(locale, "objectEditor.loadFailedHint")), retry, p))
                .into_any_element();
        }
        let _ = metrics;
        div()
            .id("object-editor-empty")
            .test_support()
            .child(kit::empty_state_with_action(IconName::FileCode, i18n::text(locale, "objectEditor.empty"), i18n::text(locale, "objectEditor.emptyHint"), retry, p))
            .into_any_element()
    }

    fn risk_rows(&self, plan: &crate::ddl::Plan, p: &Palette, locale: Locale) -> Option<AnyElement> {
        let mut rows = div().flex().flex_col().gap(px(Space::XS));
        let mut any = false;
        // 替换（DROP + CREATE）在计划里是重建：先把对象可能已经不在的风险说清楚。
        if plan.rebuild || self.session.verb == EditorVerb::Drop {
            rows = rows.child(
                div()
                    .id("object-editor-replace-risk")
                    .test_support()
                    .child(kit::banner(kit::BannerTone::Danger, IconName::TriangleAlert, i18n::text(locale, "objectEditor.replaceRisk"), None, p)),
            );
            any = true;
        }
        for risk in &plan.risks {
            let tone = match risk.level.as_str() {
                "danger" => kit::BannerTone::Danger,
                "warn" => kit::BannerTone::Warn,
                _ => kit::BannerTone::Info,
            };
            let icon = if tone == kit::BannerTone::Info { IconName::Info } else { IconName::TriangleAlert };
            rows = rows.child(kit::banner(tone, icon, crate::ddl::english::localize(&risk.text, locale), None, p));
            any = true;
        }
        any.then(|| rows.into_any_element())
    }

    fn preview_panel(&self, p: &Palette, locale: Locale, cx: &App) -> AnyElement {
        let mut panel = div().flex().flex_col().gap(px(Space::MD));
        if let Some(plan) = self.session.plan.as_ref() {
            if !plan.rule.is_empty() {
                panel = panel.child(kit::muted(SharedString::from(crate::ddl::english::localize(&plan.rule, locale)), p));
            }
            if let Some(risks) = self.risk_rows(plan, p, locale) {
                panel = panel.child(risks);
            }
            if !plan.blocked.is_empty() {
                let blocked: Vec<String> = plan.blocked.iter().map(|text| crate::ddl::english::localize(text, locale)).collect();
                panel = panel.child(
                    div()
                        .id("object-editor-blocked")
                        .test_support()
                        .child(kit::banner(kit::BannerTone::Danger, IconName::CircleAlert, blocked.join(" "), None, p)),
                );
            }
            let mono = cx.theme().mono_font_family.clone();
            for step in &plan.steps {
                panel = panel.child(
                    kit::code_block(p)
                        .id(SharedString::from(format!("object-editor-sql-{}", step.label)))
                        .max_h(px(Space::XXL * 8.))
                        .scroll_area_y()
                        .font_family(mono.clone())
                        .child(crate::app::views::structure::receipt::highlighted_sql(&step.sql, cx)),
                );
            }
            if !plan.original.is_empty() {
                panel = panel.child(crate::app::views::structure::receipt::original_block("object-editor-preview", &plan.original, p, locale, cx));
            }
        }
        panel.into_any_element()
    }

    /// 逐步回执：与结构页、管理页、危险操作层同一个组件，前缀保持 object-editor。
    fn receipt_panel(&self, p: &Palette, locale: Locale) -> Option<AnyElement> {
        let receipt = self.session.receipt.as_ref()?;
        Some(crate::app::views::structure::receipt::panel("object-editor", receipt, p, locale))
    }

    fn dialog_focus_handle(&mut self, cx: &mut Context<Self>) -> FocusHandle {
        self.focus.get_or_insert_with(|| cx.focus_handle()).clone()
    }

    fn panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let dialog_focus = self.dialog_focus_handle(cx);
        if !self.focused_on_open {
            self.focused_on_open = true;
            self.previous_focus = window.focused(cx).filter(|prev| prev != &dialog_focus);
            window.focus(&dialog_focus, cx);
        }
        let p = Palette::of(cx);
        let metrics = kit::Metrics::of(cx);
        let locale = self.session.locale;
        let entity = cx.entity().clone();
        let title = SharedString::from(i18n::text(locale, title_key(self.session.kind)));
        let mut body = div().p(px(metrics.card_pad())).flex().flex_col().gap(px(metrics.section_gap()));
        if self.session.plan.is_some() {
            body = body.child(self.preview_panel(&p, locale, cx));
        } else if !self.form_ready() {
            body = body.child(self.unread_state(&entity, &metrics, &p, locale));
        } else {
            if !self.session.is_edit() {
                body = body.child(self.kind_choices(&entity, &p, &metrics, locale));
            }
            if self.loading {
                body = body.child(kit::inline_loading(i18n::text(locale, "objectEditor.loading"), &metrics, &p));
            }
            // 执行后读回现状失败：表单还是用户提交的那份，只说明原因并能再读一次。
            if !self.session.detail_error.is_empty() {
                let owner = entity.clone();
                let retry = kit::secondary_button("object-editor-retry", Some(IconName::RefreshCw), i18n::text(locale, "admin.action.retry"), move |_, _, cx| {
                    owner.update(cx, |pane, cx| {
                        pane.refresh_detail(cx);
                        cx.notify();
                    })
                })
                .small()
                .into_any_element();
                let reason = crate::ddl::english::localize(&self.session.detail_error, locale);
                body = body.child(
                    div()
                        .id("object-editor-detail-error")
                        .test_support()
                        .child(kit::banner_selectable(kit::BannerTone::Danger, IconName::CircleAlert, "object-editor-detail-text", reason, Some(retry), &p)),
                );
            }
            body = body.child(match self.session.kind {
                ObjectKind::Event => self.event_form(&entity, &p, window, cx),
                ObjectKind::Function | ObjectKind::Procedure => self.routine_form(window, cx),
                ObjectKind::Trigger => self.trigger_form(&entity, window, cx),
                _ => div().into_any_element(),
            });
        }
        if self.previewing {
            body = body.child(kit::inline_loading(i18n::text(locale, "structure.action.preview"), &metrics, &p));
        }
        if let Some(run) = self.runs.unverified() {
            let (reload, checked) = (entity.clone(), entity.clone());
            body = body.child(writes::unverified_banner(
                "object-editor",
                run,
                Box::new(move |_, _, cx| {
                    reload.update(cx, |pane, cx| pane.reload_to_verify(cx))
                }),
                Box::new(move |_, _, cx| {
                    checked.update(cx, |pane, cx| {
                        pane.verified();
                        cx.notify();
                    })
                }),
                locale,
                &p,
            ));
        }
        if !self.session.note.is_empty() {
            body = body.child(
                div()
                    .id("object-editor-note")
                    .test_support()
                    .child(kit::banner(kit::BannerTone::Info, IconName::Info, crate::ddl::english::localize(&self.session.note, locale), None, &p)),
            );
        }
        if let Some(receipt) = self.receipt_panel(&p, locale) {
            body = body.child(receipt);
        } else if !self.executing && self.session.plan.is_none() && !self.session.original.is_empty() {
            // 没有回执（断线或直接报错）：原定义仍然给出来。
            body = body.child(structure::receipt::original_block("object-editor", &self.session.original, &p, locale, cx));
        }
        let scrim_owner = entity.clone();
        let key_owner = entity.clone();
        div()
            .id("object-editor-scrim")
            .test_support()
            .occlude()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(p.scrim)
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                cx.stop_propagation();
                scrim_owner.update(cx, |pane, cx| {
                    if !pane.executing {
                        pane.close_in_window(window, cx);
                        cx.notify();
                    }
                });
            })
            .child(
                kit::modal_surface("object-editor", title, kit::ModalWidth::WIDE, &p)
                    .test_support()
                    .overflow_hidden()
                    .track_focus(&dialog_focus)
                    .focus_trap("object-editor", &dialog_focus)
                    .on_key_down(move |event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key.as_str() == "escape" {
                            let closed = key_owner.update(cx, |pane, cx| {
                                if !pane.executing {
                                    if pane.session.plan.is_some() {
                                    pane.session.cancel();
                                } else {
                                    pane.close_in_window(window, cx);
                                }
                                    cx.notify();
                                    true
                                } else {
                                    false
                                }
                            });
                            if closed {
                                cx.stop_propagation();
                            }
                        }
                    })
                    .child(self.heading(&entity, &metrics, &p))
                    .child(div().id("object-editor-scroll").test_support().flex_1().min_h(relative(0.)).scroll_area_y().child(body))
                    .child(self.actions(&entity, &metrics, &p, locale)),
            )
            .into_any_element()
    }
}

impl Render for ObjectEditorPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.open {
            if let Some(prev) = self.restore_focus.take() {
                window.focus(&prev, cx);
            }
            return div().into_any_element();
        }
        self.panel(window, cx)
    }
}

/// 对象种类在元素 id 里的稳定写法（不随界面语言变）。
pub fn kind_name(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Event => "event",
        ObjectKind::Function => "function",
        ObjectKind::Procedure => "procedure",
        ObjectKind::Trigger => "trigger",
        _ => "object",
    }
}
