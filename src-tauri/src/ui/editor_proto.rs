//! SQL editor prototype on GPUI Kit's Editor.
#![cfg_attr(not(test), allow(dead_code, unused_imports))]
//! Dialect rules stay out of this gate; the prototype checks IME, long text,
//! selection, completion, lint, folding and undo against the real control.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::base::input::{Diagnostic, DiagnosticSeverity};
use gpui_kit::component::input::{
    BufferPoint, CompletionProvider, DefinitionProvider, Editor, EditorState, FoldRange, GutterDecoration, GutterDecorationCollection,
    HoverProvider, InputEvent, RangeDecoration, RangeDecorationCollection, RangeDecorationStyle, Rope, RopeExt as _,
};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    deferred, point, AnyElement, App, AppContext as _, AvailableSpace, Bounds, ClipboardItem, Context, Element, ElementId, Entity,
    EntityInputHandler as _, Focusable as _, FontWeight, GlobalElementId, InspectorElementId, InteractiveElement as _, IntoElement,
    LayoutId, ParentElement as _, Pixels, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Task, TestSupportExt as _, Window, div, px, rgb,
};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit, Documentation, Hover, HoverContents,
    LocationLink, MarkupContent, MarkupKind, TextEdit,
};

use crate::app::accept_versioned;
use crate::app::views::settings::{self, ObjectHints};
use crate::i18n::{self, Locale};
use crate::query::assist::{CompletionScope, EntryInfo};
use crate::query::complete::{self, Resolved};
use crate::query::functions;
use crate::ui::kit::{Palette, Radius, ScrollAreaExt as _, Space, Tip as _, TypeScale};

/// Ctrl/⌘+点击跳转定义用的自定义 URI 方案：`rillsql-object://<连接>/<库>/<模式>/<对象>?kind=<种类>`。
pub const OBJECT_SCHEME: &str = "rillsql-object";

/// 跳转定义解析出的目录对象。连接与库来自查询标签的目标，模式、名字和种类来自目录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectLink {
    pub connection_id: String,
    pub database: String,
    pub schema: String,
    pub name: String,
    pub kind: String,
}

impl ObjectLink {
    pub fn uri(&self) -> String {
        format!(
            "{OBJECT_SCHEME}://{}/{}/{}/{}?kind={}",
            encode_segment(&self.connection_id),
            encode_segment(&self.database),
            encode_segment(&self.schema),
            encode_segment(&self.name),
            encode_segment(&self.kind)
        )
    }

    /// 只认本方案的 URI；段数不对或编码坏了返回 None。
    pub fn parse(uri: &str) -> Option<Self> {
        let rest = uri.strip_prefix(OBJECT_SCHEME)?.strip_prefix("://")?;
        let (path, kind) = match rest.split_once("?kind=") {
            Some((path, kind)) => (path, decode_segment(kind)?),
            None => (rest, String::new()),
        };
        let parts: Vec<&str> = path.split('/').collect();
        let [connection_id, database, schema, name] = parts.as_slice() else {
            return None;
        };
        let name = decode_segment(name)?;
        if name.is_empty() {
            return None;
        }
        Some(Self {
            connection_id: decode_segment(connection_id)?,
            database: decode_segment(database)?,
            schema: decode_segment(schema)?,
            name,
            kind,
        })
    }
}

fn encode_segment(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn decode_segment(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// 签名提示的内容：函数名、形参、返回值和当前高亮的形参（超出固定参数时没有高亮）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureHint {
    pub name: String,
    pub params: Vec<String>,
    pub variadic: bool,
    pub returns: String,
    pub active: Option<usize>,
    /// 左括号在全文里的字节偏移；Esc 关闭后同一对括号里不再弹出。
    pub open: usize,
}

/// 光标所在的已知函数调用的签名提示。光标不在括号里、函数未知或不写括号的函数都没有。
pub fn signature_at(engine: &str, text: &str, cursor: usize) -> Option<SignatureHint> {
    let call = functions::call_context(text, cursor)?;
    let sig = functions::call_signature(engine, &call.name)?;
    Some(SignatureHint {
        name: sig.name.to_owned(),
        params: sig.params.iter().map(|param| (*param).to_owned()).collect(),
        variadic: sig.variadic,
        returns: sig.returns.to_owned(),
        active: sig.active_param(call.argument),
        open: call.open,
    })
}

/// “运行当前语句”会执行的那一条，与执行走同一份定位：光标在语句里是它自己，在语句之间的空白里是前一条。
/// 空白、只有注释或无法切分时没有，那时执行同样会拒绝并说明原因。
pub fn statement_at(engine: &str, text: &str, cursor: usize) -> Option<Range<usize>> {
    // 与大纲同一套切分：未绑定或未知引擎按 postgres 切。
    let engine = crate::adapters::query::sql_dialect_id(engine);
    let located = crate::query::assist::locate_statement(engine, text, cursor);
    located.piece.filter(|_| located.refusal.is_none()).map(|piece| piece.start..piece.end)
}

struct ObjectHintsGlobal(ObjectHints);

impl gpui_kit::Global for ObjectHintsGlobal {}

/// 外壳在设置变化时下发（见 SqlEditor::publish_object_hints）；所有 SQL 编辑器的补全与悬停提供者读取同一份值。
fn publish_object_hints(hints: ObjectHints, cx: &mut App) {
    if cx.try_global::<ObjectHintsGlobal>().is_some_and(|current| current.0 == hints) {
        return;
    }
    cx.set_global(ObjectHintsGlobal(hints));
}

pub fn object_hints(cx: &App) -> ObjectHints {
    cx.try_global::<ObjectHintsGlobal>().map(|global| global.0).unwrap_or_default()
}

struct AutoAliasGlobal(bool);

impl gpui_kit::Global for AutoAliasGlobal {}

/// 设置“补全表名时自动添加别名”；没有下发过时按默认开启。
pub fn completion_auto_alias(cx: &App) -> bool {
    cx.try_global::<AutoAliasGlobal>().map(|global| global.0).unwrap_or(true)
}

/// 最近一次按键之后这段时间内不弹悬停卡：边打字边弹卡会挡住正在写的语句。
pub const HOVER_TYPING_QUIET: std::time::Duration = std::time::Duration::from_secs(1);

/// 最近一次按键距今是否还在静默窗口内。
pub fn typing_recently(last_key: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    last_key.is_some_and(|last| now.saturating_duration_since(last) < HOVER_TYPING_QUIET)
}

/// 悬停对象卡最多列出的字段数。
pub const HOVER_MAX_COLUMNS: usize = 5;

/// 补全项右侧的说明：对象只有一行“名称 · 类型 · 注释 · N 列”，不列字段；列与函数同悬停。
pub fn completion_markdown(info: &EntryInfo, locale: Locale) -> String {
    match info {
        EntryInfo::Object { schema, name, kind, comment, columns } => {
            let t = |key: &str| i18n::text(locale, key);
            let qualified = if schema.is_empty() { name.clone() } else { format!("{schema}.{name}") };
            let mut parts = vec![code_span(&qualified), t(object_kind_key(kind))];
            if !comment.trim().is_empty() {
                parts.push(escape_markdown(comment.trim()));
            }
            if !columns.is_empty() {
                parts.push(i18n::fill(&t("query.info.columnCount"), &[("count", &columns.len().to_string())]));
            }
            parts.join(" · ")
        }
        _ => info_markdown(info, locale),
    }
}

fn object_kind_key(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        "table" => "query.complete.kind.table",
        "view" | "materialized" => "query.complete.kind.view",
        "function" => "query.complete.kind.function",
        "procedure" => "query.complete.kind.procedure",
        "trigger" => "query.complete.kind.trigger",
        "sequence" => "query.complete.kind.sequence",
        _ => "query.complete.kind.object",
    }
}

/// 悬停和对象信息共用的说明文本（Markdown）。只写读到的元数据；读不到的项明说。
/// 对象卡只列前 5 个字段，其余折成一行“还有 N 列”。
pub fn info_markdown(info: &EntryInfo, locale: Locale) -> String {
    let t = |key: &str| i18n::text(locale, key);
    let fill = |key: &str, name: &str, value: &str| i18n::fill(&t(key), &[(name, &escape_markdown(value))]);
    let mut lines = Vec::new();
    match info {
        EntryInfo::Column { source, column } => {
            let type_text = if column.type_name.trim().is_empty() { t("query.info.typeUnknown") } else { fill("query.info.type", "type", &column.type_name) };
            let nullable = match column.nullable {
                Some(true) => t("query.info.nullable"),
                Some(false) => t("query.info.notNull"),
                None => t("query.info.nullUnknown"),
            };
            let mut flags = vec![nullable];
            if column.primary {
                flags.push(t("query.side.primary"));
            }
            if column.foreign_key {
                flags.push(t("query.side.foreign"));
            }
            lines.push(format!("{} · {type_text} · {}", code_span(&column.name), flags.join(" · ")));
            if !source.is_empty() {
                lines.push(fill("query.info.source", "source", source));
            }
            if !column.comment.trim().is_empty() {
                lines.push(fill("query.info.comment", "comment", &column.comment));
            }
        }
        EntryInfo::Object { schema, name, kind, comment, columns } => {
            let qualified = if schema.is_empty() { name.clone() } else { format!("{schema}.{name}") };
            lines.push(format!("{} · {}", code_span(&qualified), t(object_kind_key(kind))));
            if !schema.is_empty() {
                lines.push(fill("query.info.schema", "schema", schema));
            }
            if !comment.trim().is_empty() {
                lines.push(fill("query.info.comment", "comment", comment));
            }
            if !columns.is_empty() {
                const MAX_DOC_COLS: usize = HOVER_MAX_COLUMNS;
                let mut col_lines = vec![format!("**{}**", i18n::fill(&t("query.info.columnsHeader"), &[("count", &columns.len().to_string())]))];
                for col in columns.iter().take(MAX_DOC_COLS) {
                    let mut parts = vec![code_span(&col.name)];
                    if !col.type_name.trim().is_empty() {
                        parts.push(escape_markdown(col.type_name.trim()));
                    }
                    if col.primary {
                        parts.push(t("query.side.primary"));
                    }
                    if col.foreign_key {
                        parts.push(t("query.side.foreign"));
                    }
                    if col.nullable == Some(false) && !col.primary {
                        parts.push(t("query.info.notNull"));
                    }
                    if !col.comment.trim().is_empty() {
                        parts.push(format!("— {}", escape_markdown(col.comment.trim())));
                    }
                    col_lines.push(format!("- {}", parts.join(" · ")));
                }
                if columns.len() > MAX_DOC_COLS {
                    let rest = columns.len() - MAX_DOC_COLS;
                    col_lines.push(format!("_{}_", i18n::fill(&t("query.info.moreColumns"), &[("count", &rest.to_string())])));
                }
                lines.push(col_lines.join("\n"));
            }
        }
        EntryInfo::Function { signature } => lines.push(code_span(signature)),
    }
    lines.join("\n\n")
}

/// Markdown 行内代码的反引号（不是 SQL 标识符引号）。
const TICK: char = '\u{60}';

fn code_span(text: &str) -> String {
    format!("{TICK}{}{TICK}", text.replace(TICK, "'"))
}

fn escape_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '\\' | TICK | '*' | '_' | '[' | ']' | '<' | '>' | '#' | '|') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// 悬停内容：先按语句解析对象/列；认不出时，紧跟左括号的已知内置函数给签名。其余没有悬停。
pub fn hover_info(scope: &CompletionScope, text: &str, offset: usize) -> Option<(Range<usize>, EntryInfo)> {
    if let Some(found) = complete::resolve(scope, text, offset) {
        return Some((found.span.start..found.span.end, found.target.info()));
    }
    let offset = offset.min(text.len());
    if !text.is_char_boundary(offset) {
        return None;
    }
    let is_word = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    let start = offset - text[..offset].chars().rev().take_while(|ch| is_word(*ch)).map(char::len_utf8).sum::<usize>();
    let end = offset + text[offset..].chars().take_while(|ch| is_word(*ch)).map(char::len_utf8).sum::<usize>();
    if start == end || !text[end..].starts_with('(') {
        return None;
    }
    let sig = functions::call_signature(&scope.engine, &text[start..end])?;
    Some((start..end, EntryInfo::Function { signature: sig.text() }))
}

/// 跳转定义的目标：对象本身，或列所在的目录对象。目标连接/库未知、解析不到时为 None。
pub fn definition_link(scope: &CompletionScope, target: Option<&(String, String)>, text: &str, offset: usize) -> Option<(Range<usize>, ObjectLink)> {
    let (connection_id, database) = target?;
    let found = complete::resolve(scope, text, offset)?;
    let (schema, name, kind) = match found.target {
        Resolved::Object { schema, name, kind, .. } => (schema, name, kind),
        Resolved::Column { schema, table, .. } => {
            let object = scope
                .objects
                .iter()
                .find(|object| object.name.eq_ignore_ascii_case(&table) && object.schema.eq_ignore_ascii_case(&schema))?;
            (object.schema.clone(), object.name.clone(), object.kind.clone())
        }
    };
    Some((
        found.span.start..found.span.end,
        ObjectLink { connection_id: connection_id.clone(), database: database.clone(), schema, name, kind },
    ))
}

/// 跳转定义的出口：拿到解析出的对象后交给外壳。
pub type ObjectHandler = Rc<dyn Fn(ObjectLink, &mut App)>;

type ObjectSink = Rc<RefCell<Option<ObjectHandler>>>;

/// show_document 的处理：本方案的 URI 交给外壳定位；其它 URI 走编辑器默认行为。
fn follow_uri(sink: &ObjectSink, uri: &str, cx: &mut App) -> bool {
    if !uri.starts_with(OBJECT_SCHEME) {
        return false;
    }
    // 认不出的本方案 URI 也算处理过：不能退回到“在当前文档里跳到 0 行”。
    if let Some(link) = ObjectLink::parse(uri) {
        let handler = sink.borrow().clone();
        if let Some(handler) = handler {
            handler(link, cx);
        }
    }
    true
}

/// track 的去重键：(文本版本, 光标, 选区起止, 文本长度, 深色, 联动主题预设)。
type TrackKey = (u64, usize, (usize, usize), usize, bool, crate::ui::kit::ThemePreset);

pub struct SqlEditor {
    state: Entity<EditorState>,
    /// 连接 Redis 时按 Redis 命令高亮；否则按 SQL。
    redis: bool,
    /// 已经装上带 Redis 分支的高亮工厂（第一次切到 Redis 时安装，之后一直沿用）。
    redis_factory: bool,
    version: Rc<Cell<u64>>,
    extra: Rc<RefCell<Vec<(String, String)>>>,
    scope: Rc<RefCell<Option<CompletionScope>>>,
    /// 补全详情与状态说明按当前语言生成；切换语言后新请求立即生效。
    locale: Rc<Cell<Locale>>,
    /// 最近一次请求的元数据状态说明；失败、部分失败或空目录时非空。
    note: Rc<RefCell<Option<String>>>,
    /// 跳转定义用的连接与库；查询标签没有目标时为 None，不生成链接。
    link_target: Rc<RefCell<Option<(String, String)>>>,
    /// 跳转定义的出口：查询页把它接到外壳的树定位/结构页。
    object_sink: ObjectSink,
    /// 当前签名提示；光标离开括号、Esc 或函数未知时为 None。
    signature: Option<SignatureHint>,
    /// Esc 关掉的那对括号（左括号偏移）；光标离开或换了调用后失效。
    dismissed: Option<usize>,
    /// 将要执行的语句的范围（行号左侧细线）。
    current_statement: Option<Range<usize>>,
    /// 上次按光标计算时的 (版本, 光标, 选区, 长度, 深色)，同一帧内只算一次。
    tracked: Option<TrackKey>,
    /// GPUI 在窗口未激活时不绘制原生选区，复用已有填色集合保留当前执行范围。
    window_active: bool,
    /// 底部状态行：光标行列与选区大小，随 track 一起更新。
    caret: Caret,
    /// 是否显示编辑器内置 22px 光标状态栏：独立原型模式默认开启，嵌入查询窗口时关闭（光标信息并入全局状态栏）。
    show_status_bar: bool,
    /// 窗口未激活时代替原生选区的底色；当前语句不铺底色，不盖住内容。
    statement_marks: RangeDecorationCollection,
    /// 将要执行的语句或选区在行号左侧的细线。
    statement_gutter: GutterDecorationCollection,
    error_marks: RangeDecorationCollection,
    /// 出错语句的整段底色（比错误位置本身浅一档）。
    error_statements: RangeDecorationCollection,
    error_gutter: GutterDecorationCollection,
    /// 当前错误标记的范围；下一次编辑或重新执行时清除。
    errors: Vec<Range<usize>>,
    /// 当前执行错误（行尾标记与非遮挡错误摘要条读取）；与 errors 同时清除。
    exec_errors: Vec<ExecError>,
    /// 用户在摘要条里点了“查看错误详情”：由查询页在下一帧消费并把焦点送进输出区诊断。
    detail_requested: Option<usize>,
    /// 点击行尾错误 chip 后展开的非遮挡错误详情条索引（再点一次、Esc 或关闭按钮收起）。
    lens_pinned: Option<usize>,
    /// 标记错误时的草稿全文；下一次编辑与它比较，只清除被改动语句的标记。
    marked_text: Option<String>,
    /// 执行错误和静态 lint 的原文，悬停与诊断共用。
    facts: Rc<RefCell<HoverFacts>>,
    stale_lint: u32,
    stale_completion: u32,
    folded_lines: u32,
    /// 设置里的编辑器字号与配色；渲染时直接作用到 Editor 的文本样式。
    font_size: f32,
    theme: String,
    _subscription: gpui_kit::Subscription,
    /// Tab 接受补全：弹层打开时把 Tab 当成 Enter，其它时候仍然缩进。
    _accept_tab: gpui_kit::Subscription,
    /// Esc 关闭签名提示。
    _dismiss_signature: gpui_kit::Subscription,
    /// 光标移动后重算当前语句高亮和签名提示。
    _track: gpui_kit::Subscription,
    /// 记录最近一次输入按键（悬停静默窗口）。
    _typing: gpui_kit::Subscription,
}

/// 一条执行错误：标记位置、所在语句、错误码、摘要与原文。
/// 编辑器只呈现标记、摘要与动作；完整原文在结果语句卡/消息页里显示一次。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecError {
    /// 本次执行的物理结果页。只有实际画到编辑器上的错误才会进入列表，不能用列表下标推断页号。
    pub page: Option<usize>,
    /// 错误位置（驱动给的偏移/行；没有时是整条语句）。
    pub range: Range<usize>,
    /// 出错语句在草稿里的范围；铺语句底色用。
    pub statement: Option<Range<usize>>,
    /// 驱动给出的错误码（如 1064 / 42601）；只取结构化字段，不从消息猜。
    pub code: Option<String>,
    pub message: String,
    /// 本地化的类别摘要（如“语法错误”“未识别错误”）；空时退回截断后的原文。
    pub summary: String,
}

impl ExecError {
    /// 复制按钮写入剪贴板的完整文本：统一使用原始消息，不拼接错误码（错误码单独显示）。
    pub fn copy_text(&self) -> String {
        if !self.message.trim().is_empty() {
            self.message.clone()
        } else if let Some(code) = self.code.as_deref().filter(|code| !code.trim().is_empty()) {
            code.to_owned()
        } else {
            self.summary.clone()
        }
    }

    /// 行尾标记里的简短说明：原文第一行，过长时截断。
    pub fn short(&self) -> String {
        let first = self.message.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("");
        let mut out: String = first.chars().take(SHORT_CHARS).collect();
        if first.chars().count() > SHORT_CHARS {
            out.push('…');
        }
        out
    }

    /// 编辑器和诊断弹层显示的简明摘要：本地化类别优先，没有摘要时退回截断的短文本。
    pub fn summary_text(&self) -> String {
        if !self.summary.trim().is_empty() {
            self.summary.clone()
        } else {
            self.short()
        }
    }
}

/// 一次编辑之后还成立的错误：与编辑范围相交或相接的语句（没有语句范围时按错误位置）丢掉，
/// 编辑之后的错误整体平移。编辑范围由前后文本的公共前后缀求出。
pub fn surviving_errors(before: &str, after: &str, errors: &[ExecError]) -> Vec<ExecError> {
    let prefix = before.bytes().zip(after.bytes()).take_while(|(left, right)| left == right).count();
    let mut prefix = prefix.min(before.len()).min(after.len());
    while prefix > 0 && !(before.is_char_boundary(prefix) && after.is_char_boundary(prefix)) {
        prefix -= 1;
    }
    let room = before.len().min(after.len()) - prefix;
    let mut suffix = before.bytes().rev().zip(after.bytes().rev()).take_while(|(left, right)| left == right).count().min(room);
    while suffix > 0 && !(before.is_char_boundary(before.len() - suffix) && after.is_char_boundary(after.len() - suffix)) {
        suffix -= 1;
    }
    if prefix == before.len() && prefix == after.len() {
        return errors.to_vec();
    }
    let edit = prefix..before.len() - suffix;
    let blank_edit = before[edit.clone()].trim().is_empty() && after[prefix..after.len() - suffix].trim().is_empty();
    let delta = after.len() as isize - before.len() as isize;
    let shift = |range: &Range<usize>| {
        let move_by = |at: usize| (at as isize + delta).max(0) as usize;
        move_by(range.start)..move_by(range.end)
    };
    errors
        .iter()
        .filter_map(|error| {
            let span = error.statement.clone().unwrap_or_else(|| error.range.clone());
            // 编辑落在语句内部，或贴着语句首尾写入了非空白内容，都算改动了这条语句。
            let inside = edit.start < span.end && span.start < edit.end;
            let touches = edit.start <= span.end && span.start <= edit.end;
            if inside || (touches && !blank_edit) {
                return None;
            }
            if span.end < edit.start {
                return Some(error.clone());
            }
            Some(ExecError { range: shift(&error.range), statement: error.statement.as_ref().map(shift), ..error.clone() })
        })
        .collect()
}

/// 行尾标记的文字：一行一个错误时是“错误码 · 原文首行”；同一行有多个错误时显示“N 个错误”，卡片逐条列出。
pub fn lens_label(first: &ExecError, count: usize, locale: Locale) -> String {
    if count > 1 {
        return i18n::fill(&i18n::text(locale, "query.errors.lineCount"), &[("count", &count.to_string())]);
    }
    let summary = first.summary_text();
    match first.code.as_deref() {
        Some(code) => format!("{code} · {summary}"),
        None => summary,
    }
}

/// 行尾错误标记最多显示的字符数。
const SHORT_CHARS: usize = 48;

/// 悬停要优先展示的诊断：执行错误和静态 lint，都带着原文。
#[derive(Default)]
struct HoverFacts {
    errors: Vec<(Range<usize>, String)>,
    lint: Vec<(Range<usize>, String)>,
}

struct SqlHover {
    scope: Rc<RefCell<Option<CompletionScope>>>,
    locale: Rc<Cell<Locale>>,
    facts: Rc<RefCell<HoverFacts>>,
    /// 最近一次在本编辑器里按键的时刻；静默窗口内不弹悬停。
    last_key: Rc<Cell<Option<std::time::Instant>>>,
}

fn covers(range: &Range<usize>, offset: usize) -> bool {
    !range.is_empty() && offset >= range.start && offset < range.end
}

/// 执行错误优先于静态 lint；同一类里取最短的那一段。
fn diagnostic_at(facts: &HoverFacts, offset: usize) -> Option<(Range<usize>, String)> {
    let pick = |items: &[(Range<usize>, String)]| {
        items
            .iter()
            .filter(|(range, message)| !message.is_empty() && covers(range, offset))
            .min_by_key(|(range, _)| range.end.saturating_sub(range.start))
            .cloned()
    };
    pick(&facts.errors).or_else(|| pick(&facts.lint))
}

fn diagnostic_markdown(message: &str, locale: Locale) -> String {
    format!("**{}**\n\n{}", i18n::text(locale, "query.log.error"), escape_markdown(message))
}

/// 执行错误在诊断弹层里的说明：只显示标题、错误码与简明摘要；完整原文在结果/消息区查看。
fn exec_error_markdown(error: &ExecError, locale: Locale) -> String {
    let title = i18n::text(locale, "query.log.error");
    let title = match error.code.as_deref() {
        Some(code) => format!("{title} · {}", code_span(code)),
        None => title,
    };
    let summary = error.summary_text();
    let body = if summary.trim().is_empty() { String::new() } else { escape_markdown(&summary) };
    format!("**{title}**\n\n{body}")
}

/// LSP 悬停的内容。诊断（执行错误、静态 lint）只经编辑器的诊断弹层展示：
/// 悬停在诊断范围里时这里不再给第二个弹层，两个弹层叠在一起、此起彼伏正是闪烁的来源。
/// 正在输入（最近按键在静默窗口内）时没有悬停；对象提示关闭时只保留函数签名。
fn hover_markdown(
    scope: Option<&CompletionScope>,
    facts: &HoverFacts,
    text: &str,
    offset: usize,
    locale: Locale,
    hints: ObjectHints,
    typing: bool,
) -> Option<(Range<usize>, String)> {
    if typing || diagnostic_at(facts, offset).is_some() {
        return None;
    }
    let (span, info) = hover_info(scope?, text, offset)?;
    if hints == ObjectHints::Off && !matches!(info, EntryInfo::Function { .. }) {
        return None;
    }
    Some((span, info_markdown(&info, locale)))
}

struct SqlDefinition {
    scope: Rc<RefCell<Option<CompletionScope>>>,
    target: Rc<RefCell<Option<(String, String)>>>,
}

struct SqlSuggest {
    version: Rc<Cell<u64>>,
    extra: Rc<RefCell<Vec<(String, String)>>>,
    scope: Rc<RefCell<Option<CompletionScope>>>,
    locale: Rc<Cell<Locale>>,
    note: Rc<RefCell<Option<String>>>,
    request: Rc<Cell<u64>>,
    /// 补全表名时是否自动附带别名；每次请求前从全局设置读取。
    auto_alias: Cell<bool>,
}

impl SqlEditor {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let version = Rc::new(Cell::new(1));
        let extra = Rc::new(RefCell::new(Vec::new()));
        let scope = Rc::new(RefCell::new(None));
        let locale = Rc::new(Cell::new(Locale::ZhCn));
        let facts = Rc::new(RefCell::new(HoverFacts::default()));
        let last_key: Rc<Cell<Option<std::time::Instant>>> = Rc::new(Cell::new(None));
        let note = Rc::new(RefCell::new(None));
        let request = Rc::new(Cell::new(0));
        let link_target: Rc<RefCell<Option<(String, String)>>> = Rc::new(RefCell::new(None));
        let object_sink: ObjectSink = Rc::new(RefCell::new(None));
        let state = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language("sql")
                .line_number(true)
                .folding(true)
                .default_value("select 1;\n");
            state.lsp_mut().completion_menu.max_width = px(440.);
            state.lsp_mut().set_completion_highlighter(Rc::new(highlight_sql_completion));
            state.lsp_mut().completion_provider = Some(Rc::new(SqlSuggest {
                version: version.clone(),
                extra: extra.clone(),
                scope: scope.clone(),
                locale: locale.clone(),
                note: note.clone(),
                request: request.clone(),
                auto_alias: Cell::new(true),
            }));
            state.lsp_mut().hover_provider =
                Some(Rc::new(SqlHover { scope: scope.clone(), locale: locale.clone(), facts: facts.clone(), last_key: last_key.clone() }));
            state.lsp_mut().definition_provider = Some(Rc::new(SqlDefinition { scope: scope.clone(), target: link_target.clone() }));
            let sink = object_sink.clone();
            state.lsp_mut().show_document = Some(Rc::new(move |params, _window, cx| follow_uri(&sink, params.uri.as_str(), cx)));
            state
        });
        // 装饰集合一开始就建好：槽位常驻，出现错误标记时文本不会横移。
        let (statement_marks, statement_gutter, error_statements, error_marks, error_gutter) = state.update(cx, |state, cx| {
            (
                state.create_range_decorations_collection(Vec::new(), cx),
                state.create_gutter_decorations_collection(Vec::new(), cx),
                state.create_range_decorations_collection(Vec::new(), cx),
                state.create_range_decorations_collection(Vec::new(), cx),
                state.create_gutter_decorations_collection(Vec::new(), cx),
            )
        });
        let subscription = cx.subscribe(&state, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.version.set(this.version.get().wrapping_add(1));
                // 错误标记属于上一次执行：只清除被改动语句的标记，其余语句的标记随文本平移保留。
                // 静态诊断的偏移一起失效。
                this.prune_errors_after_edit(cx);
                this.facts.borrow_mut().lint.clear();
                let _ = this.track(cx);
                cx.notify();
            }
        });
        let track = cx.observe(&state, |this, _, cx| {
            if this.track(cx) {
                cx.notify();
            }
        });
        let this = cx.weak_entity();
        let dismiss_signature = cx.intercept_keystrokes({
            move |event, window, cx| {
                if event.keystroke.key != "escape" || event.keystroke.modifiers.modified() {
                    return;
                }
                let _ = this.update(cx, |editor, cx| {
                    // 错误摘要条：Esc 收起（标记保留），焦点回到编辑器。
                    if editor.error_popover_open().is_some() && !editor.completion_open(cx) {
                        editor.dismiss_error_popover(cx);
                        editor.state.update(cx, |state, cx| state.focus(window, cx));
                        return;
                    }
                    if editor.signature.is_some() && editor.is_focused(window, cx) && !editor.completion_open(cx) {
                        editor.dismiss_signature(cx);
                    }
                });
            }
        });
        // 记下本编辑器里最近一次输入按键：悬停在此后 1s 内保持安静。快捷键和 Esc 不算输入。
        let typing = cx.intercept_keystrokes({
            let state = state.downgrade();
            let last_key = last_key.clone();
            move |event, window, cx| {
                let modifiers = &event.keystroke.modifiers;
                if modifiers.platform || modifiers.control || event.keystroke.key == "escape" {
                    return;
                }
                let ours = state.update(cx, |state, cx| state.focus_handle(cx).is_focused(window)).unwrap_or(false);
                if ours {
                    last_key.set(Some(std::time::Instant::now()));
                }
            }
        });
        // 弹层由编辑器自己画，键盘接受原本只绑了 Enter；Tab 在这里补上。
        let accept_tab = cx.intercept_keystrokes({
            let state = state.downgrade();
            move |event, window, cx| {
                if event.keystroke.key != "tab" || event.keystroke.modifiers.modified() {
                    return;
                }
                // 只在这个编辑器的弹层打开、并且焦点还在它上面时才改写 Tab。
                let ours = state
                    .update(cx, |state, cx| {
                        state.completion_menu_state().open && state.focus_handle(cx).is_focused(window)
                    })
                    .unwrap_or(false);
                if !ours {
                    return;
                }
                cx.stop_propagation();
                // 走和 Enter 同一条路径：接受当前选中项并收起弹层。
                window.dispatch_action(Box::new(gpui_kit::base::input::Enter { secondary: false, shift: false }), cx);
            }
        });
        Self {
            state,
            redis: false,
            redis_factory: false,
            version,
            extra,
            scope,
            locale,
            note,
            link_target,
            object_sink,
            signature: None,
            dismissed: None,
            current_statement: None,
            tracked: None,
            window_active: window.is_window_active(),
            caret: Caret::default(),
            show_status_bar: true,
            statement_marks,
            statement_gutter,
            error_marks,
            error_statements,
            error_gutter,
            errors: Vec::new(),
            exec_errors: Vec::new(),
            detail_requested: None,
            lens_pinned: None,
            marked_text: None,
            facts,
            stale_lint: 0,
            stale_completion: 0,
            folded_lines: 0,
            font_size: 14.0,
            theme: "auto".to_owned(),
            _subscription: subscription,
            _accept_tab: accept_tab,
            _dismiss_signature: dismiss_signature,
            _track: track,
            _typing: typing,
        }
    }

    /// 按连接类型切换高亮语言：Redis 用命令词法高亮，其余回到 SQL。从未连过 Redis 的编辑器不动组件库的默认高亮。
    pub fn set_redis(&mut self, redis: bool, cx: &mut Context<Self>) {
        if self.redis == redis {
            return;
        }
        self.redis = redis;
        let install = redis && !self.redis_factory;
        self.redis_factory |= install;
        self.state.update(cx, |state, cx| {
            if install {
                state.set_highlighter_factory(super::redis_highlight::highlighter_factory(), cx);
            }
            state.set_highlighter(if redis { super::redis_highlight::REDIS_LANGUAGE } else { "sql" }, cx);
        });
        cx.notify();
    }

    pub fn is_redis(&self) -> bool {
        self.redis
    }

    /// 编辑器当前的高亮语言名（测试用）。
    pub fn language(&self, cx: &App) -> SharedString {
        self.state.read(cx).language_name()
    }

    fn engine(&self) -> String {
        self.scope.borrow().as_ref().map(|scope| scope.engine.clone()).unwrap_or_default()
    }

    /// 光标移动或文本变化后重算当前语句高亮和签名提示；同一状态只算一次。
    fn track(&mut self, cx: &mut Context<Self>) -> bool {
        let (text, cursor, selection) = {
            let state = self.state.read(cx);
            (state.text().clone(), state.cursor(), state.selected_range())
        };
        let dark = cx.theme().is_dark();
        let preset = crate::ui::kit::active_preset(cx);
        let key = (self.version.get(), cursor, (selection.start, selection.end), text.len(), dark, preset);
        let previous = self.tracked;
        if previous == Some(key) {
            return false;
        }
        self.tracked = Some(key);
        // 拖选时不要为每一帧复制、分句整份脚本。选区本身已明确执行范围，
        // 暂停当前语句填色和签名弹层，只在行号旁标出被选行。
        let selecting = !selection.is_empty();
        let value = (!selecting).then(|| text.to_string());
        // 状态行只在光标或选区真的变了时才要求重绘；文本变化本来就会重绘。
        let caret = match value.as_deref() {
            Some(value) => caret_of(value, selection.clone(), cursor),
            None => selection_caret(&text, selection.clone(), cursor),
        };
        let caret_moved = caret != self.caret;
        self.caret = caret;
        let engine = self.engine();
        let current = value.as_deref().and_then(|value| statement_at(&engine, value, cursor));
        let theme_changed = previous.is_some_and(|(_, _, _, _, was_dark, was_preset)| was_dark != dark || was_preset != preset);
        let was_selecting = previous.is_some_and(|(_, _, (start, end), ..)| start != end);
        if current != self.current_statement || theme_changed || selecting || was_selecting {
            self.current_statement = current.clone();
            let accent = Palette::of(cx).accent;
            let marks = (selecting && !self.window_active)
                .then(|| RangeDecoration::new(selection.clone()).with_style(RangeDecorationStyle::Fill).with_color(cx.theme().selection));
            let gutter = (if selecting { Some(selection) } else { current }).map(|range| GutterDecoration::new(range).with_color(accent));
            let (marks, gutter): (Vec<_>, Vec<_>) = (marks.into_iter().collect(), gutter.into_iter().collect());
            self.statement_marks.set(marks, cx);
            self.statement_gutter.set(gutter, cx);
        }
        let mut hint = value.as_deref().and_then(|value| signature_at(&engine, value, cursor));
        match (&hint, self.dismissed) {
            (Some(found), Some(open)) if found.open == open => hint = None,
            (_, Some(_)) => self.dismissed = None,
            _ => {}
        }
        if hint == self.signature {
            return caret_moved;
        }
        self.signature = hint;
        true
    }

    /// 底部状态行读到的光标与选区（测试和查询页读取）。
    pub fn caret(&self) -> Caret {
        self.caret
    }

    /// 控制是否显示编辑器自带的底部 22px 光标栏（查询页嵌入时关闭，把空间还给 SQL 编辑区）。
    pub fn set_show_status_bar(&mut self, show: bool) {
        self.show_status_bar = show;
    }

    pub fn show_status_bar(&self) -> bool {
        self.show_status_bar
    }

    /// Esc：关掉这对括号的签名提示，直到光标离开或进入另一个调用。
    pub fn dismiss_signature(&mut self, cx: &mut Context<Self>) {
        if let Some(hint) = self.signature.take() {
            self.dismissed = Some(hint.open);
            cx.notify();
        }
    }

    /// 当前签名提示（测试和外壳读取）。
    pub fn signature(&self) -> Option<&SignatureHint> {
        self.signature.as_ref()
    }

    /// 将要执行的语句标出的范围；随编辑移动，没有可执行的语句时为 None。
    pub fn statement_highlight(&self, cx: &App) -> Option<Range<usize>> {
        self.current_statement.as_ref()?;
        self.statement_gutter.get_ranges(cx).into_iter().next()
    }

    /// 执行失败的位置：每个范围同时画在行号旁和文本底色上。
    /// 兼容只给范围的调用；悬停没有对应消息时仍显示表/列说明。
    pub fn mark_errors(&mut self, ranges: Vec<Range<usize>>, cx: &mut Context<Self>) {
        self.mark_error_messages(ranges.into_iter().map(|range| (range, String::new())).collect(), cx);
    }

    /// 执行失败的位置和错误原文（没有错误码与语句范围的旧入口）。
    pub fn mark_error_messages(&mut self, marked: Vec<(Range<usize>, String)>, cx: &mut Context<Self>) {
        let errors = marked.into_iter().map(|(range, message)| ExecError { range, message, ..ExecError::default() }).collect();
        self.mark_exec_errors(errors, cx);
    }

    /// 执行错误的呈现：行号侧标记 + 出错语句底色 + 错误位置底色与波浪线 + 行尾简短标记。
    /// 原文只经编辑器的诊断弹层展示（与静态 lint 同一个弹层），行尾标记展开后可以复制。
    pub fn mark_exec_errors(&mut self, errors: Vec<ExecError>, cx: &mut Context<Self>) {
        let palette = Palette::of(cx);
        let mut fill = palette.danger;
        fill.a = 0.18;
        let mut soft = palette.danger;
        soft.a = 0.07;
        let ranges: Vec<Range<usize>> = errors.iter().map(|error| error.range.clone()).collect();
        let gutter = ranges.iter().cloned().map(|range| GutterDecoration::new(range).with_color(palette.danger)).collect();
        let marks = ranges.iter().cloned().map(|range| RangeDecoration::new(range).with_style(RangeDecorationStyle::Fill).with_color(fill)).collect();
        let statements = errors
            .iter()
            .filter_map(|error| error.statement.clone().filter(|statement| !statement.is_empty()))
            .map(|range| RangeDecoration::new(range).with_style(RangeDecorationStyle::Fill).with_color(soft))
            .collect();
        self.error_gutter.set(gutter, cx);
        self.error_marks.set(marks, cx);
        self.error_statements.set(statements, cx);
        self.errors = ranges;
        let locale = self.locale.get();
        self.facts.borrow_mut().errors = errors.iter().map(|error| (error.range.clone(), exec_error_markdown(error, locale))).collect();
        self.detail_requested = None;
        self.exec_errors = errors;
        self.marked_text = Some(self.state.read(cx).text().to_string());
        self.reset_lens();
        self.sync_diagnostics(cx);
        cx.notify();
    }

    /// 草稿变化后：被改动的语句（编辑范围与语句相交或相接）清除标记，其余语句的标记按偏移平移后保留。
    fn prune_errors_after_edit(&mut self, cx: &mut Context<Self>) {
        let Some(before) = self.marked_text.take() else {
            self.clear_errors(cx);
            return;
        };
        if self.exec_errors.is_empty() {
            self.clear_errors(cx);
            return;
        }
        let after = self.state.read(cx).text().to_string();
        let kept = surviving_errors(&before, &after, &self.exec_errors);
        if kept.is_empty() {
            self.clear_errors(cx);
        } else {
            self.mark_exec_errors(kept, cx);
        }
    }

    /// 收起错误摘要条（Esc、关闭按钮）；错误标记本身保留。
    pub fn dismiss_error_popover(&mut self, cx: &mut Context<Self>) -> bool {
        if self.lens_pinned.is_none() {
            return false;
        }
        self.lens_pinned = None;
        cx.notify();
        true
    }

    /// 摘要条里点了“查看错误详情”：查询页下一帧取走请求，把输出区切到诊断并聚焦。
    pub fn take_detail_request(&mut self) -> Option<usize> {
        self.detail_requested.take()
    }

    /// 是否有待消费的“查看错误详情”请求（观察者据此触发重绘）。
    pub fn detail_request_pending(&self) -> bool {
        self.detail_requested.is_some()
    }

    /// 行尾错误标记的点击/键盘切换：展开或收起底部摘要条，并收起编辑器诊断弹层避免重叠。
    fn toggle_error_detail(&mut self, index: usize, cx: &mut Context<Self>) {
        self.lens_pinned = if self.lens_pinned == Some(index) { None } else { Some(index) };
        if self.lens_pinned.is_some() {
            self.state.update(cx, |state, cx| state.clear_diagnostic_popover(cx));
        }
        cx.notify();
    }

    /// 展开指定索引对应的非遮挡错误摘要条（与结果区错误定位/查看联动）。
    pub fn open_error_detail(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.exec_errors.len() {
            return;
        }
        self.lens_pinned = Some(index);
        self.state.update(cx, |state, cx| state.clear_diagnostic_popover(cx));
        cx.notify();
    }

    /// 行尾标记的分组：每个出错行一个标记，值是这一行的全部错误序号（按出现顺序）。
    pub fn error_lines(&self, cx: &App) -> Vec<(usize, Vec<usize>)> {
        let text = self.state.read(cx).text().clone();
        let mut lines: Vec<(usize, Vec<usize>)> = Vec::new();
        for (index, error) in self.exec_errors.iter().enumerate() {
            let line = text.offset_to_point(error.range.start.min(text.len())).row;
            match lines.iter_mut().find(|(row, _)| *row == line) {
                Some((_, items)) => items.push(index),
                None => lines.push((line, vec![index])),
            }
        }
        lines
    }

    pub fn clear_errors(&mut self, cx: &mut Context<Self>) {
        if self.errors.is_empty() && self.facts.borrow().errors.is_empty() {
            return;
        }
        self.errors.clear();
        self.exec_errors.clear();
        self.detail_requested = None;
        self.marked_text = None;
        self.reset_lens();
        self.facts.borrow_mut().errors.clear();
        self.error_gutter.clear(cx);
        self.error_marks.clear(cx);
        self.error_statements.clear(cx);
        self.sync_diagnostics(cx);
        cx.notify();
    }

    /// 当前执行错误（行尾标记、错误弹层与复制读取同一份）。
    pub fn exec_errors(&self) -> &[ExecError] {
        &self.exec_errors
    }

    /// 诊断弹层的唯一来源：执行错误在前、静态 lint 在后，一起写进编辑器的诊断集合。
    fn sync_diagnostics(&mut self, cx: &mut Context<Self>) {
        let facts = self.facts.borrow();
        let locale = self.locale.get();
        let entries: Vec<(Range<usize>, String)> = facts
            .errors
            .iter()
            .cloned()
            .chain(facts.lint.iter().map(|(range, message)| (range.clone(), diagnostic_markdown(message, locale))))
            .collect();
        drop(facts);
        self.state.update(cx, |state, _| {
            let text = state.text().clone();
            let Some(set) = state.diagnostics_mut() else {
                return;
            };
            set.reset(&text);
            for (range, message) in entries {
                if range.is_empty() || message.is_empty() {
                    continue;
                }
                let start = offset_to_position(&text, range.start);
                let end = offset_to_position(&text, range.end.min(text.len()));
                set.push(Diagnostic::new(start..end, message).with_severity(DiagnosticSeverity::Error));
            }
        });
    }

    /// 当前的错误标记范围（随编辑跟踪）。
    pub fn error_ranges(&self, cx: &App) -> Vec<Range<usize>> {
        if self.errors.is_empty() {
            return Vec::new();
        }
        self.error_marks.get_ranges(cx)
    }

    /// 跳转定义生成链接用的连接与库。
    pub fn set_link_target(&self, target: Option<(String, String)>) {
        let mut slot = self.link_target.borrow_mut();
        if *slot != target {
            *slot = target;
        }
    }

    /// Ctrl/⌘+点击对象后的出口。
    pub fn set_object_sink(&self, sink: ObjectHandler) {
        *self.object_sink.borrow_mut() = Some(sink);
    }

    /// 与 Ctrl/⌘+点击同一条路径：按偏移解析链接，再交给 show_document 处理。解析不到时什么也不做。
    pub fn follow_definition_at(&self, offset: usize, cx: &mut App) -> bool {
        let text = self.value(cx);
        let link = {
            let scope = self.scope.borrow();
            let target = self.link_target.borrow();
            scope.as_ref().and_then(|scope| definition_link(scope, target.as_ref(), &text, offset))
        };
        match link {
            Some((_, link)) => follow_uri(&self.object_sink, &link.uri(), cx),
            None => false,
        }
    }

    /// 设置“编辑器 → 对象提示”变化时由外壳调用；对所有 SQL 编辑器即时生效。
    pub fn publish_object_hints(hints: ObjectHints, cx: &mut App) {
        publish_object_hints(hints, cx);
    }

    /// 设置“补全表名时自动添加别名”变化时由外壳调用。
    pub fn publish_auto_alias(enabled: bool, cx: &mut App) {
        if cx.try_global::<AutoAliasGlobal>().is_some_and(|current| current.0 == enabled) {
            return;
        }
        cx.set_global(AutoAliasGlobal(enabled));
    }

    /// 悬停在偏移处会显示的说明（与悬停提供者同一份数据）；没有时为 None。
    /// 执行错误和静态 lint 优先于表、列、函数文档。
    pub fn hover_text(&self, offset: usize, cx: &App) -> Option<String> {
        if diagnostic_at(&self.facts.borrow(), offset).is_some() {
            return self.diagnostic_text(offset, cx);
        }
        self.lsp_hover_text(offset, cx)
    }

    /// LSP 悬停提供者在偏移处给出的内容（诊断范围里为 None：诊断只走诊断弹层）。
    pub fn lsp_hover_text(&self, offset: usize, cx: &App) -> Option<String> {
        let text = self.value(cx);
        let scope = self.scope.borrow();
        hover_markdown(scope.as_ref(), &self.facts.borrow(), &text, offset, self.locale.get(), object_hints(cx), false).map(|(_, markdown)| markdown)
    }

    /// 诊断弹层在偏移处显示的内容（编辑器诊断集合里的那一条）。
    pub fn diagnostic_text(&self, offset: usize, cx: &App) -> Option<String> {
        let state = self.state.read(cx);
        let set = state.diagnostics()?;
        set.for_offset(offset).map(|entry| entry.diagnostic.message.to_string())
    }

    /// 设置里的查询编辑器字号；渲染时作为 Editor 的文本尺寸。
    pub fn font_size(&self) -> i64 {
        self.font_size.round() as i64
    }

    pub fn set_font_size(&mut self, size: i64) {
        self.font_size = size.clamp(settings::FONT_RANGE.0, settings::FONT_RANGE.1) as f32;
    }

    /// 当前编辑器配色档位（auto / contrast / warm / cool / mono）。
    pub fn theme(&self) -> &str {
        &self.theme
    }

    pub fn set_theme(&mut self, theme: &str) {
        self.theme = settings::normalize_editor_theme(theme).to_owned();
    }

    /// 当前档位在给定明暗下的背景和前景，与渲染使用的是同一份映射。
    pub fn theme_colors(&self, dark: bool) -> (u32, u32) {
        settings::editor_theme_colors(&self.theme, dark)
    }

    pub fn version(&self) -> u64 {
        self.version.get()
    }

    pub fn stale_lint(&self) -> u32 {
        self.stale_lint
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        self.state.update(cx, |state, cx| state.focus(window, cx));
    }

    pub fn is_focused(&self, window: &Window, cx: &App) -> bool {
        self.state.read(cx).focus_handle(cx).is_focused(window)
    }

    /// 光标前连续的标识符，作为补全前缀。
    pub fn completion_prefix(&self, cx: &App) -> String {
        let value = self.value(cx);
        let mut end = self.selected_range(cx).end.min(value.len());
        while end > 0 && !value.is_char_boundary(end) {
            end -= 1;
        }
        value[..end]
            .chars()
            .rev()
            .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
            .collect::<String>()
            .chars()
            .rev()
            .collect()
    }

    pub fn value(&self, cx: &App) -> String {
        self.state.read(cx).value().to_string()
    }

    /// 空白编辑器的提示每帧会问一次，直接读 Rope 长度以免复制整个脚本。
    pub(crate) fn is_empty(&self, cx: &App) -> bool {
        self.state.read(cx).text().len() == 0
    }

    pub fn selected_text(&self, cx: &App) -> String {
        self.state.read(cx).selected_text().to_string()
    }

    pub fn set_sql(&mut self, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        let version = self.version.clone();
        self.state.update(cx, |state, cx| {
            state.set_value(sql, window, cx);
        });
        version.set(version.get().wrapping_add(1));
    }

    pub fn selected_range(&self, cx: &App) -> Range<usize> {
        self.state.read(cx).selected_range()
    }

    pub fn selection_head(&self, cx: &App) -> usize {
        self.state.read(cx).cursor()
    }

    pub fn select_range(&self, range: Range<usize>, cx: &mut App) {
        self.state.update(cx, |state, cx| {
            state.set_selected_range(range, cx);
        });
    }

    /// 一次性替换一个字节范围，并把选区恢复成 replace 之后的样子。
    /// 整个替换只进撤销栈一次：一次 Ctrl/Cmd+Z 就回到替换前。
    pub fn replace_bytes(
        &mut self,
        range: Range<usize>,
        text: &str,
        selection: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let applied = self.state.update(cx, |state, cx| {
            // replace_text_in_range 收的是 UTF-16 偏移，先按当前文本换算。
            let value = state.value();
            let start = utf16_offset(&value, range.start);
            let end = utf16_offset(&value, range.end);
            state.replace_text_in_range(Some(start..end), text, window, cx);
            state.set_selected_range(selection, cx);
            state.focus(window, cx);
            true
        });
        if applied {
            // 只清除被替换范围涉及的语句的错误标记（格式化整篇时就是全部）。
            self.prune_errors_after_edit(cx);
        }
        applied
    }

    /// Ctrl/⌘+/：切换选区触及行的行注释；没有选区时作用于光标所在语句的全部逻辑行。
    /// 整段连续行只替换一次（一次撤销即可还原），不执行查询；输入法组合输入期间不动作。
    pub fn toggle_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.composing(window, cx) {
            return false;
        }
        let value = self.value(cx);
        let selection = self.selected_range(cx);
        let engine = crate::adapters::query::sql_dialect_id(&self.engine());
        let Some(edit) = crate::query::toggle_statement_comment(engine, &value, selection) else {
            return false;
        };
        self.replace_bytes(edit.range, &edit.text, edit.selection, window, cx)
    }

    /// Ctrl/⌘+Shift+/：切换块注释。有选区时包裹/去掉选区，没有选区时作用于光标所在的块注释或语句。
    pub fn toggle_block_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.composing(window, cx) {
            return false;
        }
        let value = self.value(cx);
        let selection = self.selected_range(cx);
        let engine = crate::adapters::query::sql_dialect_id(&self.engine());
        let Some(edit) = crate::query::toggle_block_comment(engine, &value, selection) else {
            return false;
        };
        self.replace_bytes(edit.range, &edit.text, edit.selection, window, cx)
    }

    fn composing(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.state.update(cx, |state, cx| state.marked_text_range(window, cx).is_some())
    }

    /// 在当前光标或选区插入文本。`None` 表示用当前选区（字节偏移），
    /// 由 `EditorState::replace_text_in_range` 记入撤销栈；随后聚焦，Ctrl+Z 才能落到这次插入。
    pub fn insert_at_selection(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.replace_text_in_range(None, text, window, cx);
            state.focus(window, cx);
        });
    }

    /// Apply lint only when `response_version` is still the editor's version.
    pub fn apply_lint(
        &mut self,
        response_version: u64,
        message: &str,
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.apply_lint_all(response_version, &[(range, message.to_owned())], cx)
    }

    /// 写入全部静态诊断，不再只保留第一条。版本过期时一条都不写。
    pub fn apply_lint_all(
        &mut self,
        response_version: u64,
        findings: &[(Range<usize>, String)],
        cx: &mut Context<Self>,
    ) -> bool {
        if !accept_versioned(self.version.get(), response_version) {
            self.stale_lint += 1;
            return false;
        }
        self.facts.borrow_mut().lint = findings.to_vec();
        self.sync_diagnostics(cx);
        true
    }

    /// 当前全部静态诊断原文，按写入顺序。
    pub fn lint_messages(&self) -> Vec<String> {
        self.facts.borrow().lint.iter().map(|(_, message)| message.clone()).collect()
    }

    /// 第一条静态诊断的原文；只有它确实写进了编辑器的诊断集合时才算数。
    pub fn lint_message(&self, cx: &App) -> Option<String> {
        let first = self.facts.borrow().lint.first().map(|(_, message)| message.clone())?;
        let written = self.state.read(cx).diagnostics().is_some_and(|set| !set.is_empty());
        written.then_some(first)
    }

    pub fn show_completions(&self, window: &mut Window, cx: &mut App) {
        self.state
            .update(cx, |state, cx| state.show_completions(window, cx));
    }

    pub fn completion_labels(&self, cx: &App) -> Vec<String> {
        self.state
            .read(cx)
            .completion_menu_state()
            .items
            .iter()
            .map(|item| item.label.clone())
            .collect()
    }

    pub fn completion_open(&self, cx: &App) -> bool {
        self.state.read(cx).completion_menu_state().open
    }

    /// Insert a completion that was computed for `response_version`.
    pub fn apply_completion_insert(
        &mut self,
        response_version: u64,
        label: &str,
        insert: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !accept_versioned(self.version.get(), response_version) {
            self.stale_completion += 1;
            return false;
        }
        self.state.update(cx, |state, cx| {
            let selected = state.selected_range();
            let text = state.text().clone();
            // 有选区时替换选区；否则替换光标所在的整个词（光标停在词中间也不留半截）。
            let start = if selected.is_empty() { selected.end - word_before(&text, selected.end).len() } else { selected.start };
            let end = if selected.is_empty() { word_end(&text, selected.end) } else { selected.end };
            let range = offset_to_position(&text, start)..offset_to_position(&text, end);
            let item = completion_edit(label, insert, None, range, None);
            state.insert_completion(&item, selected, window, cx);
        });
        true
    }

    pub fn completion_insert(&self, label: &str, cx: &App) -> Option<String> {
        self.state.read(cx).completion_menu_state().items.iter().find(|item| item.label == label).and_then(|item| item.insert_text.clone())
    }

    /// 补全项的详情文档（Markdown）；没有元数据的候选为 None。
    pub fn completion_documentation(&self, label: &str, cx: &App) -> Option<String> {
        self.state.read(cx).completion_menu_state().items.iter().find(|item| item.label == label).and_then(|item| match item.documentation.as_ref()? {
            Documentation::String(text) => Some(text.clone()),
            Documentation::MarkupContent(content) => Some(content.value.clone()),
        })
    }

    /// 方言模块给出的 (显示名, 插入文本)。编辑器按插入文本写入。
    pub fn set_extra_suggestions(&self, items: Vec<(String, String)>) {
        *self.extra.borrow_mut() = items;
    }

    /// 补全详情与状态说明跟随当前语言。
    pub fn set_locale(&mut self, locale: Locale) {
        self.locale.set(locale);
    }

    /// 最近一次补全请求的元数据状态说明；正常且已读时为空。
    pub fn completion_note(&self) -> Option<String> {
        self.note.borrow().clone()
    }

    /// 打字补全的上下文（方言、对象、列）。与当前快照相同时不替换。
    pub fn set_completion_scope(&self, scope: Option<CompletionScope>) {
        let mut slot = self.scope.borrow_mut();
        if *slot != scope {
            *slot = scope;
        }
    }

    pub fn apply_folds(&mut self, ranges: &[(usize, usize)], cx: &mut Context<Self>) -> bool {
        let folded = ranges.iter().copied().map(|(start, end)| FoldRange::new(start, end)).collect();
        self.state.update(cx, |state, cx| {
            state.apply_highlighter_fold_candidates(folded, cx);
        });
        !ranges.is_empty()
    }

    pub fn clear_lint(&mut self, response_version: u64, cx: &mut Context<Self>) -> bool {
        if !accept_versioned(self.version.get(), response_version) {
            self.stale_lint += 1;
            return false;
        }
        self.facts.borrow_mut().lint.clear();
        self.sync_diagnostics(cx);
        true
    }

    pub fn fold_first_block(&mut self, cx: &mut Context<Self>) -> bool {
        let folded = self.state.update(cx, |state, cx| {
            state.apply_highlighter_fold_candidates(vec![FoldRange::new(0, 3)], cx);
            state.display_map().is_fold_candidate(0)
        });
        if folded {
            self.folded_lines = 1;
        }
        folded
    }

    pub fn fold_candidate(&self, line: usize, cx: &App) -> bool {
        self.state.read(cx).display_map().is_fold_candidate(line)
    }

    pub fn is_folded(&self, line: usize, cx: &App) -> bool {
        self.state.read(cx).display_map().is_folded_at(line)
    }

    pub fn line_hidden(&self, line: usize, cx: &App) -> bool {
        self.state.read(cx).display_map().is_buffer_line_hidden(line)
    }
}

impl Render for SqlEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active = window.is_window_active();
        if active != self.window_active {
            self.window_active = active;
            if !self.selected_range(cx).is_empty() {
                self.tracked = None;
            }
        }
        let _ = self.track(cx);
        let (background, foreground) = self.theme_colors(cx.theme().is_dark());
        let focused = self.is_focused(window, cx);
        let popup = self.signature.clone().filter(|_| focused).map(|hint| self.signature_popup(&hint, cx));
        let lenses = self.error_lenses(cx);
        let error_bar = self.error_detail_bar(cx);
        let status = self.show_status_bar.then(|| self.caret_status(cx));
        div()
            .id("sql-editor")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .text_size(px(self.font_size))
            .text_color(rgb(foreground))
            .child(
                div().flex_1().min_h(px(0.)).child(
                    Editor::new(&self.state)
                        .h(gpui_kit::relative(1.))
                        .bordered(false)
                        .aria_label("SQL")
                        .text_size(px(self.font_size))
                        .bg(rgb(background))
                        .text_color(rgb(foreground)),
                ),
            )
            .children(error_bar)
            .children(status)
            .children(lenses)
            .children(popup)
    }
}

/// 贴着编辑器文本定位的浮层。位置在本帧编辑器 prepaint 之后计算（作为 deferred 子元素，
/// 它的 prepaint 排在编辑器之后），读到的是本帧的光标几何与滚动偏移，不用上一帧的布局：
/// 滚动时不会先跳到旧位置再跳回来。几何缺失或目标不在可见区时整块不画（不回退到固定位置）。
/// 给定浮层尺寸，返回它的左上角（窗口坐标）；None 表示这一帧不显示。
type Placer = Box<dyn Fn(&EditorState, gpui_kit::Size<Pixels>) -> Option<gpui_kit::Point<Pixels>>>;

/// 外壳此刻有没有盖在工作区上的浮层（模态、命令面板、右键菜单……）。浮层是普通层，
/// 编辑器的 [`Floating`] 是 deferred 绘制、会画在它们上面，所以有浮层时这一帧不画。
/// 按窗口记录：一个工作台窗口的浮层只影响该窗口里的编辑器，不会藏掉其他窗口的错误标记。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShellOverlayOpen {
    covered: std::collections::HashSet<gpui::WindowId>,
}

impl gpui_kit::Global for ShellOverlayOpen {}

impl ShellOverlayOpen {
    /// 外壳每帧报告当前窗口是否有盖在工作区上的浮层。状态未变时不写全局，避免无谓的观察者通知。
    pub fn set(window: &Window, covered: bool, cx: &mut App) {
        let id = window.window_handle().window_id();
        if cx.try_global::<Self>().is_some_and(|state| state.covered.contains(&id) == covered) {
            return;
        }
        let state = cx.default_global::<Self>();
        if covered {
            state.covered.insert(id);
        } else {
            state.covered.remove(&id);
        }
    }

    pub fn is_covered(window: &Window, cx: &App) -> bool {
        let id = window.window_handle().window_id();
        cx.try_global::<Self>().is_some_and(|state| state.covered.contains(&id))
    }
}

fn shell_overlay_open(window: &Window, cx: &App) -> bool {
    ShellOverlayOpen::is_covered(window, cx)
}

struct Floating {
    id: ElementId,
    state: Entity<EditorState>,
    place: Placer,
    child: Option<AnyElement>,
}

impl Floating {
    fn new(
        id: impl Into<ElementId>,
        state: Entity<EditorState>,
        child: impl IntoElement,
        place: impl Fn(&EditorState, gpui_kit::Size<Pixels>) -> Option<gpui_kit::Point<Pixels>> + 'static,
    ) -> Self {
        Self { id: id.into(), state, place: Box::new(place), child: Some(child.into_any_element()) }
    }
}

impl IntoElement for Floating {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for Floating {
    type RequestLayoutState = ();
    type PrepaintState = bool;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        let mut empty = div().into_any_element();
        (empty.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        if shell_overlay_open(window, cx) {
            return false;
        }
        let size = child.layout_as_root(AvailableSpace::min_size(), window, cx);
        let Some(origin) = (self.place)(self.state.read(cx), size) else {
            return false;
        };
        window.with_absolute_element_offset(origin, |window| child.prepaint(window, cx));
        true
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        visible: &mut bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        if *visible {
            if let Some(child) = self.child.as_mut() {
                child.paint(window, cx);
            }
        }
    }
}

/// 字节偏移在本帧的显示行顶边（窗口坐标）与行高。以本帧光标为基准按显示行差推算，
/// 软换行与折叠都由编辑器自己的显示映射换算。光标几何还没有、或这一行被折叠隐藏时为 None。
fn row_top(state: &EditorState, offset: usize) -> Option<(Pixels, Pixels)> {
    let geometry = state.prepaint_caret_geometry()?;
    let text = state.text();
    let map = state.display_map();
    let display_row = |at: usize| {
        let at = at.min(text.len());
        let point = text.offset_to_point(at);
        map.buffer_pos_to_display_pos(BufferPoint::new(point.row, point.column)).row
    };
    let line = text.offset_to_point(offset.min(text.len())).row;
    if map.is_buffer_line_hidden(line) {
        return None;
    }
    let caret_row = display_row(state.cursor()) as f32;
    let target_row = display_row(offset) as f32;
    let line_height = geometry.line_height();
    let caret_top = geometry.cursor_bounds().origin.y;
    Some((caret_top + line_height * (target_row - caret_row), line_height))
}

/// 浮层能放在编辑器可见区里（上下都不越界）。
fn inside_input(state: &EditorState, top: Pixels, height: Pixels) -> bool {
    let Some(geometry) = state.prepaint_caret_geometry() else {
        return false;
    };
    let input = geometry.input_bounds();
    top >= input.origin.y && top + height <= input.origin.y + input.size.height
}

/// 非遮挡错误详情条的最大高度：多条同错行可在条内滚动，不挤占过多代码视野。
const ERROR_DETAIL_BAR_MAX_H: f32 = 132.;

fn kit_icon_alert(color: gpui_kit::Hsla) -> AnyElement {
    crate::ui::kit::icon(gpui_kit::assets::IconName::TriangleAlert, 11., color).into_any_element()
}

/// 编辑器底部状态行要显示的光标位置与选区大小。行列从 1 开始，列按字符数计。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caret {
    pub line: usize,
    pub col: usize,
    /// 选中的字符数；没有选区时为 0。
    pub chars: usize,
    /// 选区跨过的行数；没有选区时为 0。
    pub lines: usize,
}

/// 按字节偏移算出光标行列与选区大小。偏移越界或不在字符边界上时向前收到最近的边界。
pub fn caret_of(text: &str, selection: Range<usize>, head: usize) -> Caret {
    let floor = |offset: usize| {
        let mut offset = offset.min(text.len());
        while !text.is_char_boundary(offset) {
            offset -= 1;
        }
        offset
    };
    let head = floor(head);
    let before = &text[..head];
    let line_start = before.rfind('\n').map(|at| at + 1).unwrap_or(0);
    let line = before.matches('\n').count() + 1;
    let col = before[line_start..].chars().count() + 1;
    let (start, end) = (floor(selection.start.min(selection.end)), floor(selection.start.max(selection.end)));
    if start == end {
        return Caret { line, col, chars: 0, lines: 0 };
    }
    let picked = &text[start..end];
    let chars = picked.chars().count();
    // 选区停在下一行行首时，那一行没有被选中任何字符，不算进去。
    let lines = picked.strip_suffix('\n').unwrap_or(picked).matches('\n').count() + 1;
    Caret { line, col, chars, lines }
}

/// EditorState 的选区端点已是规范化的 UTF-8 字节偏移。末端在行首时，最后一行未被选中。
fn selection_caret(text: &Rope, selection: Range<usize>, head: usize) -> Caret {
    let point = text.offset_to_point(head);
    let first = text.offset_to_point(selection.start);
    let last = text.offset_to_point(selection.end);
    let chars = text.byte_to_char_idx(selection.end) - text.byte_to_char_idx(selection.start);
    let lines = last.row - first.row + usize::from(last.column > 0);
    let col = text.byte_to_char_idx(head) - text.byte_to_char_idx(head - point.column) + 1;
    Caret { line: point.row + 1, col, chars, lines }
}

impl SqlEditor {
    /// 底部状态行：右对齐的“已选…”与“行 n，列 m”。比编辑器正文低一档，不和代码抢视线。
    fn caret_status(&self, cx: &App) -> gpui_kit::AnyElement {
        let p = Palette::of(cx);
        let locale = self.locale.get();
        let caret = self.caret;
        let position = i18n::fill(&i18n::text(locale, "query.editor.caret"), &[("line", &caret.line.max(1).to_string()), ("col", &caret.col.max(1).to_string())]);
        let selection = match caret.lines {
            0 => None,
            1 => Some(i18n::fill(&i18n::text(locale, "query.editor.selection"), &[("chars", &caret.chars.to_string())])),
            lines => Some(i18n::fill(&i18n::text(locale, "query.editor.selectionLines"), &[("chars", &caret.chars.to_string()), ("lines", &lines.to_string())])),
        };
        div()
            .id("sql-editor-status")
            .flex_none()
            .h(px(22.))
            .px(px(10.))
            .flex()
            .items_center()
            .justify_end()
            .gap(px(14.))
            .border_t_1()
            .border_color(p.line_soft)
            .bg(p.surface)
            .text_size(px(TypeScale::XS))
            .text_color(p.text_faint)
            .children(selection.map(|text| div().id("sql-editor-selection")
                .test_support()
                .rounded(px(Radius::CONTROL))
                .bg(p.accent_soft)
                .px(px(Space::SM))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.accent_text)
                .child(SharedString::from(text))))
            .child(div().id("sql-editor-caret").test_support().child(SharedString::from(position)))
            .into_any_element()
    }
}

impl SqlEditor {
    fn reset_lens(&mut self) {
        self.lens_pinned = None;
    }

    /// 当前展开的非遮挡错误详情条对应的错误序号（测试与联动读取）。
    pub fn error_popover_open(&self) -> Option<usize> {
        self.lens_pinned
    }

    /// 紧凑行尾错误标记：只呈现 18px 错误 chip，悬停不自动弹出覆盖代码的浮层卡片；
    /// 点击 chip 切换底部停靠的非遮挡错误详情条（`#sql-error-detail-bar`）。
    fn error_lenses(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if self.exec_errors.is_empty() {
            return Vec::new();
        }
        let p = Palette::of(cx);
        let locale = self.locale.get();
        let shown = self.lens_pinned;
        let toggle_tip = SharedString::from(i18n::text(locale, "query.error.toggleDetail"));
        let mut out = Vec::new();
        for (_, members) in self.error_lines(cx) {
            let index = members[0];
            let error = &self.exec_errors[index];
            let label = lens_label(error, members.len(), locale);
            let active = shown.is_some_and(|at| members.contains(&at));
            let toggle_index = shown.filter(|_| active).unwrap_or(index);
            let ring = p.danger;
            let chip = div()
                .id(("sql-error-lens-chip", index))
                .test_support()
                .role(gpui_kit::Role::Button)
                .aria_label(SharedString::from(label.clone()))
                .tab_index(0)
                .focus_visible(move |style| style.border_color(ring))
                .flex()
                .items_center()
                .gap(px(Space::XS))
                .px(px(Space::SM))
                .h(px(18.))
                .rounded(px(Radius::CONTROL))
                .bg(p.danger_soft)
                .when(active, |this| this.border_1().border_color(p.danger))
                .text_color(p.danger)
                .text_size(px(TypeScale::XS))
                .cursor_pointer()
                .occlude()
                .tooltip_text(toggle_tip.clone())
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_error_detail(toggle_index, cx)))
                .on_key_down(cx.listener(move |this, event: &gpui_kit::KeyDownEvent, _, cx| {
                    let mods = event.keystroke.modifiers;
                    if !mods.control && !mods.alt && !mods.platform && matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        cx.stop_propagation();
                        this.toggle_error_detail(toggle_index, cx);
                    }
                }))
                .child(kit_icon_alert(p.danger))
                .child(SharedString::from(label));
            let offset = error.range.start;
            let floating = Floating::new(("sql-error-lens-anchor", index), self.state.clone(), chip, move |state, size| {
                let (top, line_height) = row_top(state, offset)?;
                let geometry = state.prepaint_caret_geometry()?;
                let input = geometry.input_bounds();
                let chip_top = top + (line_height - px(18.)).max(px(0.)) / 2.;
                if !inside_input(state, chip_top, px(18.)) {
                    return None;
                }
                // 右缘留出纵向滚动条的位置。
                let x = (input.origin.x + input.size.width - size.width - px(14.)).max(input.origin.x);
                Some(point(x, chip_top))
            });
            out.push(deferred(floating).with_priority(1).into_any_element());
        }
        out
    }

    /// 非遮挡错误详情条：作为编辑器容器的底部 `flex_none` 兄弟节点停靠，绝不覆盖正在编辑的代码行。
    fn error_detail_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let index = self.lens_pinned?;
        if index >= self.exec_errors.len() {
            return None;
        }
        let members = self
            .error_lines(cx)
            .into_iter()
            .find(|(_, members)| members.contains(&index))
            .map(|(_, members)| members)
            .unwrap_or_else(|| vec![index]);
        let p = Palette::of(cx);
        let locale = self.locale.get();
        let mut entries = div()
            .id("sql-error-detail-list")
            .flex_1()
            .min_w_0()
            .max_h(px(ERROR_DETAIL_BAR_MAX_H))
            .scroll_area_y()
            .flex()
            .flex_col()
            .gap(px(Space::XXS));
        // 同行只画一个入口，展开后每条错误都有自己的操作。定位打开时将命中项置顶。
        for (at, &member) in std::iter::once(&index).chain(members.iter().filter(|&&member| member != index)).enumerate() {
            let error = &self.exec_errors[member];
            let slot = error_slot(index, at);
            let range = error.range.clone();
            let copy_text = error.copy_text();
            let summary = SharedString::from(error.summary_text());
            let code = error.code.as_deref().filter(|code| !code.trim().is_empty());
            let text = self.state.read(cx).text();
            let location = text.offset_to_point(range.start.min(text.len()));
            let column = text.slice_line(location.row).byte_to_char_idx(location.column) + 1;
            let position = i18n::fill(&i18n::text(locale, "query.editor.caret"), &[
                ("line", &(location.row + 1).to_string()), ("col", &column.to_string()),
            ]);
            entries = entries.child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(Space::SM))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(Space::SM))
                            .child(kit_icon_alert(p.danger))
                            .child(
                                div()
                                    .id(("sql-error-detail-message", slot))
                                    .test_support()
                                    .aria_label(summary.clone())
                                    .text_size(px(TypeScale::SM))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child(summary),
                            )
                            .when_some(code, |this, code| {
                                this.child(div().id(("sql-error-detail-title", slot))
                                    .text_size(px(TypeScale::XS)).text_color(p.danger)
                                    .child(SharedString::from(code.to_owned())))
                            })
                            .child(div().text_size(px(TypeScale::XS)).text_color(p.text_muted).child(SharedString::from(position))),
                    )
                    .child(crate::ui::kit::icon_button(
                        ("sql-error-detail-locate", member),
                        gpui_kit::assets::IconName::Crosshair,
                        SharedString::from(i18n::text(locale, "query.error.locate")),
                        cx.listener(move |this, _, window, cx| {
                            this.select_range(range.clone(), cx);
                            this.focus(window, cx);
                        }),
                    ).small())
                    .child(crate::ui::kit::icon_button(
                        ("sql-error-detail-copy", member),
                        gpui_kit::assets::IconName::Copy,
                        SharedString::from(i18n::text(locale, "query.error.copy")),
                        move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone())),
                    ).small())
                    .child(crate::ui::kit::tool_button(
                        ("sql-error-detail-details", member),
                        None,
                        SharedString::from(i18n::text(locale, "query.error.showDetails")),
                        cx.listener(move |this, _, _, cx| {
                            this.detail_requested = Some(member);
                            this.dismiss_error_popover(cx);
                        }),
                    ).small()),
            );
        }
        Some(
            div()
                .id("sql-error-detail-bar")
                .test_support()
                .flex_none()
                .flex()
                .items_start()
                .bg(p.raised)
                .border_t_1()
                .border_color(p.line)
                .px(px(Space::SM))
                .py(px(Space::XS))
                .gap(px(Space::XS))
                .child(entries)
                .child(crate::ui::kit::icon_button(
                    ("sql-error-detail-clear", index),
                    gpui_kit::assets::IconName::Eraser,
                    SharedString::from(i18n::text(locale, "query.errors.clearMarks")),
                    cx.listener(|this, _, window, cx| {
                        this.clear_errors(cx);
                        this.focus(window, cx);
                    }),
                ).small())
                .child(crate::ui::kit::icon_button(
                    ("sql-error-detail-dismiss", index),
                    gpui_kit::assets::IconName::X,
                    SharedString::from(i18n::text(locale, "query.error.dismiss")),
                    cx.listener(|this, _, window, cx| {
                        this.dismiss_error_popover(cx);
                        this.focus(window, cx);
                    }),
                ).small())
                .into_any_element(),
        )
    }

    /// 签名提示浮层：贴在光标上方，不压住下方的补全弹层；还没有光标几何时不显示。
    fn signature_popup(&self, hint: &SignatureHint, cx: &App) -> gpui_kit::AnyElement {
        let p = Palette::of(cx);
        let mut row = crate::ui::kit::popover_surface(&p)
            .id("sql-signature")
            .flex()
            .flex_wrap()
            .max_w(px(520.))
            .px(px(8.))
            .py(px(4.))
            .text_size(px(TypeScale::SM))
            .text_color(p.text_muted)
            .font_family(cx.theme().mono_font_family.clone())
            .child(div().text_color(p.text).child(SharedString::from(format!("{}(", hint.name))));
        for (index, param) in hint.params.iter().enumerate() {
            let active = hint.active == Some(index);
            if index > 0 {
                row = row.child(SharedString::from(", "));
            }
            row = row.child(
                div()
                    .id(("sql-signature-param", index))
                    .when(active, |this| this.text_color(p.accent_text).font_weight(FontWeight::SEMIBOLD).bg(p.accent_soft).rounded(px(Radius::CONTROL)))
                    .child(SharedString::from(param.clone())),
            );
        }
        if hint.variadic {
            row = row.child(SharedString::from(", …"));
        }
        row = row.child(SharedString::from(format!(") → {}", hint.returns)));
        // 位置在本帧编辑器 prepaint 之后算：光标几何已经是本帧的（含滚动），不再额外叠加滚动偏移；
        // 几何缺失时不画，不跳到固定位置。
        let floating = Floating::new("sql-signature-anchor", self.state.clone(), row, |state, size| {
            let geometry = state.prepaint_caret_geometry()?;
            let caret = geometry.cursor_bounds();
            let input = geometry.input_bounds();
            if caret.origin.y < input.origin.y || caret.origin.y > input.origin.y + input.size.height {
                return None;
            }
            let x = (caret.origin.x - px(4.)).max(input.origin.x).min((input.origin.x + input.size.width - size.width).max(input.origin.x));
            let above = caret.origin.y - px(4.) - size.height;
            // 上方放不下时放到光标行下方，仍然不压住光标所在行。
            let y = if above >= px(0.) { above } else { caret.origin.y + geometry.line_height() + px(4.) };
            Some(point(x, y))
        });
        deferred(floating).with_priority(1).into_any_element()
    }
}

impl SqlSuggest {
    /// 一次补全请求：整段语句、光标、编辑器版本和元数据快照都参与计算。
    /// 返回请求代次，迟到结果用 deliver 丢弃。
    fn respond(&self, text: &Rope, offset: usize, hints: ObjectHints) -> (u64, Vec<CompletionItem>) {
        let request = self.request.get().wrapping_add(1);
        self.request.set(request);
        let offset = offset.min(text.len());
        let word = word_before(text, offset);
        let lower = word.to_ascii_lowercase();
        let locale = self.locale.get();
        *self.note.borrow_mut() = None;
        let mut items: Vec<CompletionItem> = Vec::new();
        {
            let scope = self.scope.borrow();
            match scope.as_ref() {
                Some(scope) => {
                    let statement = text.slice(0..text.len()).to_string();
                    let planned = complete::plan_with(scope, &statement, offset, locale, self.auto_alias.get());
                    *self.note.borrow_mut() = planned.note.clone();
                    // 只替换当前词；限定符和前后文本保持原样。
                    let start = planned.span.start.min(offset);
                    let end = planned.span.end.min(text.len());
                    let range = offset_to_position(text, start)..offset_to_position(text, end);
                    // 超过 8 条候选时弹层右侧会出现纵向滚动条；给右侧详情预留 1em 安全边距，防止滚动条压住文字。
                    let scroll_gutter = planned.candidates.len() > 8;
                    for entry in &planned.candidates {
                        let detail = if entry.detail.is_empty() {
                            None
                        } else if scroll_gutter {
                            Some(format!("{}\u{2003}", entry.detail))
                        } else {
                            Some(entry.detail.clone())
                        };
                        let mut item = completion_edit(
                            &entry.label,
                            &entry.insert,
                            completion_kind(entry.kind),
                            range.clone(),
                            detail,
                        );
                        // 详情面板：仅当确实有列数、注释、模式或函数签名等增值信息时才展开右侧卡片，
                        // 避免没有任何附加元数据的表重复弹出仅写着 "`logs` · 表" 的冗余空气泡。
                        // 对象只给一行摘要（不列字段）；设置关闭对象提示时不附任何文档。
                        item.documentation = match hints {
                            ObjectHints::Off => None,
                            ObjectHints::Compact => entry.info.as_ref().filter(|info| has_meaningful_doc(info)).map(|info| {
                                Documentation::MarkupContent(MarkupContent { kind: MarkupKind::Markdown, value: completion_markdown(info, locale) })
                            }),
                        };
                        items.push(item);
                    }
                }
                None => {
                    let range = offset_to_position(text, offset - word.len())..offset_to_position(text, word_end(text, offset));
                    for keyword in FALLBACK_KEYWORDS {
                        if lower.is_empty() || keyword.to_ascii_lowercase().starts_with(&lower) {
                            items.push(completion_edit(keyword, keyword, Some(CompletionItemKind::KEYWORD), range.clone(), None));
                        }
                    }
                }
            }
        }
        let range = offset_to_position(text, offset - word.len())..offset_to_position(text, word_end(text, offset));
        for (label, insert) in self.extra.borrow().iter() {
            if items.iter().any(|item| item.label == *label) {
                continue;
            }
            if lower.is_empty() || label.to_ascii_lowercase().starts_with(&lower) || insert.to_ascii_lowercase().starts_with(&lower) {
                items.push(completion_edit(label, insert, None, range.clone(), None));
            }
        }
        // 已经打完整的唯一候选不必再弹出。
        if items.len() == 1 && items[0].insert_text.as_deref().is_some_and(|insert| insert.eq_ignore_ascii_case(&word)) {
            items.clear();
        }
        (request, items)
    }

    /// 只有最新请求且编辑器版本未变时才交付候选；迟到结果一律丢弃。
    fn deliver(&self, version: u64, request: u64, items: Vec<CompletionItem>) -> Vec<CompletionItem> {
        if !accept_versioned(self.version.get(), version) || self.request.get() != request {
            return Vec::new();
        }
        items
    }
}

const FALLBACK_KEYWORDS: [&str; 12] = ["SELECT", "FROM", "WHERE", "INSERT", "UPDATE", "DELETE", "JOIN", "GROUP BY", "ORDER BY", "LIMIT", "VALUES", "SET"];

fn completion_kind(kind: &str) -> Option<CompletionItemKind> {
    Some(match kind {
        "keyword" => CompletionItemKind::KEYWORD,
        "snippet" => CompletionItemKind::SNIPPET,
        "column" => CompletionItemKind::FIELD,
        "alias" => CompletionItemKind::VARIABLE,
        "condition" => CompletionItemKind::OPERATOR,
        "cte" => CompletionItemKind::CLASS,
        "database" | "schema" => CompletionItemKind::MODULE,
        "view" => CompletionItemKind::INTERFACE,
        "function" | "procedure" => CompletionItemKind::FUNCTION,
        _ => CompletionItemKind::STRUCT,
    })
}

fn has_meaningful_doc(info: &EntryInfo) -> bool {
    match info {
        EntryInfo::Column { .. } | EntryInfo::Function { .. } => true,
        EntryInfo::Object { schema, comment, columns, .. } => {
            !columns.is_empty() || !comment.trim().is_empty() || !schema.trim().is_empty()
        }
    }
}

/// SQL 补全项匹配高亮：优先在裸标识符（跳过 `schema.` 前缀）中寻找词首、下划线分段或连续子串命中，
/// 退化为字符序列命中；绝不把未命中的整段标签全部染蓝。
pub fn highlight_sql_completion(query: &str, item: &CompletionItem) -> Vec<Range<usize>> {
    let raw = if !item.label.contains('.') {
        query.rsplit_once('.').map(|(_, tail)| tail).unwrap_or(query)
    } else {
        query
    };
    let q = raw.trim();
    if q.is_empty() {
        return Vec::new();
    }
    let (bare_offset, bare) = match item.label.rsplit_once('.') {
        Some((head, tail)) if !q.contains('.') => (head.len() + 1, tail),
        _ => (0, item.label.as_str()),
    };
    if let Some(span) = contiguous_match_in(bare, q) {
        return std::iter::once((bare_offset + span.start)..(bare_offset + span.end)).collect();
    }
    if let Some(span) = contiguous_match_in(&item.label, q) {
        return std::iter::once(span).collect();
    }
    let subseq = subseq_ranges_in(bare, q);
    if !subseq.is_empty() {
        return subseq.into_iter().map(|r| (bare_offset + r.start)..(bare_offset + r.end)).collect();
    }
    gpui_kit::base::input::highlight_characters(q, item)
}

fn contiguous_match_in(haystack: &str, needle: &str) -> Option<Range<usize>> {
    let q_chars: Vec<char> = needle.chars().collect();
    if q_chars.is_empty() {
        return None;
    }
    let h_chars: Vec<(usize, char)> = haystack.char_indices().collect();
    let last_start = h_chars.len().checked_sub(q_chars.len())?;
    let eq_at = |start: usize| {
        q_chars
            .iter()
            .zip(h_chars[start..].iter())
            .all(|(qc, (_, hc))| qc.eq_ignore_ascii_case(hc) || qc.to_lowercase().eq(hc.to_lowercase()))
    };
    let span_at = |start: usize| {
        let byte_start = h_chars[start].0;
        let (last_ix, last_ch) = h_chars[start + q_chars.len() - 1];
        byte_start..(last_ix + last_ch.len_utf8())
    };
    if eq_at(0) {
        return Some(span_at(0));
    }
    for start in 1..=last_start {
        if h_chars[start - 1].1 == '_' && eq_at(start) {
            return Some(span_at(start));
        }
    }
    for start in 1..=last_start {
        if eq_at(start) {
            return Some(span_at(start));
        }
    }
    None
}

fn subseq_ranges_in(haystack: &str, needle: &str) -> Vec<Range<usize>> {
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut rest = haystack;
    let mut base = 0usize;
    for qc in needle.chars() {
        let Some((idx, matched)) = rest
            .char_indices()
            .find(|(_, hc)| qc.eq_ignore_ascii_case(hc) || qc.to_lowercase().eq(hc.to_lowercase()))
        else {
            return Vec::new();
        };
        let start = base + idx;
        let end = start + matched.len_utf8();
        let next = idx + matched.len_utf8();
        base += next;
        rest = &rest[next..];
        if let Some(last) = ranges.last_mut() {
            if last.end == start {
                last.end = end;
                continue;
            }
        }
        ranges.push(start..end);
    }
    ranges
}

fn completion_edit(
    label: &str,
    insert: &str,
    kind: Option<CompletionItemKind>,
    range: Range<lsp_types::Position>,
    detail: Option<String>,
) -> CompletionItem {
    CompletionItem {
        label: label.to_string(),
        kind,
        detail,
        insert_text: Some(insert.to_string()),
        filter_text: None,
        text_edit: Some(CompletionTextEdit::Edit(TextEdit { range: lsp_types::Range { start: range.start, end: range.end }, new_text: insert.to_string() })),
        ..CompletionItem::default()
    }
}

impl CompletionProvider for SqlSuggest {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        _trigger: CompletionContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<gpui_kit::Result<CompletionResponse>> {
        let started = self.version.get();
        self.auto_alias.set(completion_auto_alias(cx));
        let (request, items) = self.respond(text, offset, object_hints(cx));
        let items = self.deliver(started, request, items);
        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _offset: usize, new_text: &str, _cx: &mut App) -> bool {
        // IME 组合和中文正文不触发弹层，避免打断输入；下划线和数字继续刷新当前标识符补全。
        new_text.chars().any(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '.')
    }
}

impl HoverProvider for SqlHover {
    fn hover(&self, text: &Rope, offset: usize, _window: &mut Window, cx: &mut App) -> Task<gpui_kit::Result<Option<Hover>>> {
        let locale = self.locale.get();
        let scope = self.scope.borrow();
        let value = text.to_string();
        let typing = typing_recently(self.last_key.get(), std::time::Instant::now());
        // 诊断范围里没有悬停（诊断弹层已经在显示）；认不出的名字也没有，不弹空气泡。
        let hover = hover_markdown(scope.as_ref(), &self.facts.borrow(), &value, offset, locale, object_hints(cx), typing).map(|(span, markdown)| Hover {
            contents: HoverContents::Markup(MarkupContent { kind: MarkupKind::Markdown, value: markdown }),
            range: Some(lsp_types::Range { start: offset_to_position(text, span.start), end: offset_to_position(text, span.end) }),
        });
        Task::ready(Ok(hover))
    }
}

impl DefinitionProvider for SqlDefinition {
    fn definitions(&self, text: &Rope, offset: usize, _window: &mut Window, _cx: &mut App) -> Task<gpui_kit::Result<Vec<LocationLink>>> {
        let scope = self.scope.borrow();
        let target = self.target.borrow();
        let value = text.to_string();
        let links = scope
            .as_ref()
            .and_then(|scope| definition_link(scope, target.as_ref(), &value, offset))
            .and_then(|(span, link)| {
                let uri = link.uri().parse::<lsp_types::Uri>().ok()?;
                Some(LocationLink {
                    origin_selection_range: Some(lsp_types::Range { start: offset_to_position(text, span.start), end: offset_to_position(text, span.end) }),
                    target_uri: uri,
                    target_range: lsp_types::Range::default(),
                    target_selection_range: lsp_types::Range::default(),
                })
            })
            .into_iter()
            .collect();
        Task::ready(Ok(links))
    }
}

/// 字节偏移换成 UTF-16 偏移（编辑器输入接口用的单位）；落在字符中间时按字符边界往回取。
fn utf16_offset(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    text[..at].encode_utf16().count()
}

fn word_before(text: &Rope, offset: usize) -> String {
    let offset = offset.min(text.len());
    let head = text.slice(0..offset).to_string();
    head.chars()
        .rev()
        .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
        .collect::<String>()
        .chars()
        .rev()
        .collect()
}

/// 光标之后当前词的结尾；替换范围据此覆盖整个词。
fn word_end(text: &Rope, offset: usize) -> usize {
    let offset = offset.min(text.len());
    let tail = text.slice(offset..text.len()).to_string();
    offset
        + tail
            .chars()
            .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
            .map(char::len_utf8)
            .sum::<usize>()
}

fn offset_to_position(text: &Rope, offset: usize) -> lsp_types::Position {
    let offset = offset.min(text.len());
    let prefix = text.slice(0..offset).to_string();
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() as u32;
    let character = prefix
        .rsplit_once('\n')
        .map(|(_, rest)| rest.encode_utf16().count())
        .unwrap_or_else(|| prefix.encode_utf16().count()) as u32;
    lsp_types::Position { line, character }
}

/// 错误卡片里第 at 条错误的元素序号：卡片序号（index）放在高位，同一行再多错误也不会和下一张卡片撞号。
fn error_slot(index: usize, at: usize) -> usize {
    const PER_LINE: usize = 1 << 20;
    index.saturating_mul(PER_LINE).saturating_add(at.min(PER_LINE - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marked_statement_is_the_one_run_current_executes() {
        let text = "select 1;\n\nselect 2;\n\nselect 3;";
        let second = text.find("select 2").unwrap();
        let range = statement_at("sqlite", text, second + 3).expect("光标在第二条语句里");
        assert!(text[range.clone()].contains("select 2") && !text[range].contains("select 1"));
        let gap = statement_at("sqlite", text, text.find("\n\n").unwrap() + 1).expect("语句之间的空白标出将执行的前一条");
        assert!(text[gap].contains("select 1"));
        assert_eq!(statement_at("sqlite", "select 1", 3), Some(0..8), "只有一条语句时也标出");
        for (sql, why) in [("  \n", "空白"), ("-- 只有注释\n", "只有注释"), ("select 'open", "引号没闭合")] {
            assert_eq!(statement_at("sqlite", sql, sql.len()), None, "{why}：没有可执行的语句就不标");
            let pick = crate::query::assist::sql_to_run(sql, sql.len(), sql.len(), sql.len(), crate::query::assist::RunScope::Auto, "sqlite");
            assert!(crate::query::assist::prepare_send(sql, &pick, "sqlite").is_err(), "{why}：执行同样拒绝");
        }
        // 标出的范围始终就是执行的范围。
        for cursor in 0..=text.len() {
            let pick = crate::query::assist::sql_to_run(text, cursor, cursor, cursor, crate::query::assist::RunScope::Auto, "sqlite");
            assert_eq!(statement_at("sqlite", text, cursor), Some(pick.from..pick.to), "光标 {cursor}");
        }
        // 中文开头的语句不能切在字符中间。
        let chinese = "中文;
select 1;";
        assert!(statement_at("sqlite", chinese, chinese.len()).is_some());
    }

}
