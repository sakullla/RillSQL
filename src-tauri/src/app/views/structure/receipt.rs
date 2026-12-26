//! 结构页、管理页、对象编辑器与危险操作层共用的逐步回执。
//!
//! 一处判定“这次执行算不算完成”，一处渲染逐步状态（label、SQL、状态、原始 message）。
//! 只有被拦下为空、至少一条语句、且每一条都 Ok 才算完成；其余结局一律逐条展示，
//! 调用方不再无条件写“完成”，也不再自己拼一套失败判定。

use std::ops::Range;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::input::HighlightStyleResolver;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClipboardItem, HighlightStyle, InteractiveElement as _, IntoElement, ParentElement as _, RenderOnce, SharedString, Styled as _, StyledText,
    TestSupportExt as _, Window, div, px,
};

use crate::ddl::english::localize;
use crate::ddl::model::Recovery;
use crate::ddl::{Receipt, StepStatus};
use crate::i18n::{self, Locale};
use gpui_kit::assets::IconName;
use crate::ui::kit::{self, Palette, Radius, ScrollAreaExt as _, Space, TypeScale};

/// 回执里有一步不知道结果（执行到一半断线）：可能已经生效。
pub(crate) fn outcome_unknown(receipt: &Receipt) -> bool {
    receipt.steps.iter().any(|step| step.status == StepStatus::Unknown)
}

/// 一次执行的结局。判定只在这里做，四个调用方都按它决定关不关预览、读不读回、留不留草稿。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReceiptOutcome {
    /// 计划阶段就被拦下，一条语句都没发送。
    Blocked,
    /// 没有被拦下，但也没有任何语句（例如没有改动）。
    NothingRun,
    /// 每一条都 Ok：改动已经在服务器上生效。
    Done,
    /// 有回执但没全部成功：Failed / Skipped / Unknown / RolledBack 任一出现就算部分成功。
    Partial,
}

impl ReceiptOutcome {
    pub(crate) fn of(receipt: &Receipt) -> Self {
        if !receipt.blocked.is_empty() {
            return Self::Blocked;
        }
        if receipt.steps.is_empty() {
            return Self::NothingRun;
        }
        if receipt.steps.iter().all(|step| step.status == StepStatus::Ok) {
            Self::Done
        } else {
            Self::Partial
        }
    }

    /// 唯一的成功：全部语句都执行成功。成功才允许收起预览、显示统一的“已执行”。
    pub(crate) fn is_success(self) -> bool {
        self == Self::Done
    }

    /// 结局自带的提示键。被拦下与没有语句没有专属文案：原始原因直接写进提示。
    pub(crate) fn note_key(self) -> Option<&'static str> {
        match self {
            Self::Done => Some("structure.preview.done"),
            // 同一句“部分完成：下面的逐步回执里标出了没有成功的语句，表单还是你提交的那份”。
            Self::Partial => Some("objectEditor.partial"),
            Self::Blocked | Self::NothingRun => None,
        }
    }

    /// 执行后要不要读回目标：成功与部分成功都可能已经改了服务器上的东西，必须重新读。
    pub(crate) fn rereads_target(self) -> bool {
        matches!(self, Self::Done | Self::Partial)
    }

    /// 用户填的草稿留不留：只有全部成功才收起表单；其余结局都留着让他改了再试。
    pub(crate) fn keeps_draft(self) -> bool {
        !self.is_success()
    }
}

/// 一条逐步回执。label 与 sql 来自预览计划，message 是数据库或执行层给的原文。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReceiptRow {
    pub label: String,
    pub sql: String,
    pub status: StepStatus,
    pub message: String,
}

/// 一步的执行状态：固定技术标识，不跟着界面语言变，免得和服务端原文混在一起看不懂。
pub(crate) fn step_text(status: StepStatus, _locale: Locale) -> &'static str {
    match status {
        StepStatus::Ok => "ok",
        StepStatus::Failed => "failed",
        StepStatus::Skipped => "skipped",
        StepStatus::Unknown => "unknown",
        StepStatus::RolledBack => "rolled back",
    }
}

pub(crate) fn rows(receipt: &Receipt) -> Vec<ReceiptRow> {
    receipt
        .steps
        .iter()
        .map(|step| ReceiptRow {
            label: step.label.clone(),
            sql: step.sql.clone(),
            status: step.status,
            message: step.message.clone(),
        })
        .collect()
}

/// 要原样告诉用户的原因：被拦下的原因，或者没成功的每一步的原始 message（没有 message 用 SQL）。
/// 全部成功时为空。
pub(crate) fn problems(receipt: &Receipt) -> Vec<String> {
    if !receipt.blocked.is_empty() {
        return receipt.blocked.clone();
    }
    if receipt.steps.is_empty() {
        return vec!["没有执行任何语句".to_owned()];
    }
    let failed = receipt.steps.iter().filter(|step| step.status != StepStatus::Ok).map(|step| if step.message.is_empty() { step.sql.clone() } else { step.message.clone() });
    failed.chain(receipt.recovery.as_ref().map(recovery_text)).collect()
}

/// 替换没有成功之后，原对象现在怎么样。
pub(crate) fn recovery_text(recovery: &Recovery) -> String {
    match recovery {
        Recovery::Kept => "原对象还在，没有变化。".to_owned(),
        Recovery::Restored => "原对象已被删除，已按原定义重新创建。对它单独授予的权限可能需要重新授予。".to_owned(),
        Recovery::Failed(reason) => format!("原对象已被删除，按原定义重新创建也失败了，现在不存在。请复制下面的原定义手动创建。服务器的原因：{reason}"),
        Recovery::Unknown => "连接中断，不知道原对象还在不在。请先核对；如果不在，用下面的原定义重新创建。".to_owned(),
    }
}

/// 逐步回执面板：被拦下的原因 + 每一步的 label、SQL、状态与原始 message。
///
/// id_prefix 决定测试与无障碍用的元素 id（{prefix}-receipt、{prefix}-step-{label}），
/// 各页面沿用自己原来的前缀，行为不变。
pub(crate) fn panel(id_prefix: &str, receipt: &Receipt, p: &Palette, locale: Locale) -> AnyElement {
    // 全部成功时原定义已经没有用处。
    let original = if ReceiptOutcome::of(receipt).is_success() { String::new() } else { receipt.original.clone() };
    ReceiptPanel { id_prefix: id_prefix.to_owned(), blocked: receipt.blocked.clone(), rows: rows(receipt), recovery: receipt.recovery.clone(), original, p: *p, locale }.into_any_element()
}

/// 被替换对象的原定义：完整显示并可以整段复制。
pub(crate) fn original_block(id_prefix: &str, original: &str, p: &Palette, locale: Locale, cx: &App) -> AnyElement {
    let copy = original.to_owned();
    div()
        .id(SharedString::from(format!("{id_prefix}-original")))
        .test_support()
        .flex()
        .flex_col()
        .gap(px(Space::XS))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(kit::muted(SharedString::from(i18n::text(locale, "receipt.original")), p))
                .child(
                    kit::tool_button(SharedString::from(format!("{id_prefix}-original-copy")), Some(IconName::Copy), SharedString::from(i18n::text(locale, "receipt.originalCopy")), move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                    })
                    .xsmall(),
                ),
        )
        .child(
            kit::code_block(p)
                .id(SharedString::from(format!("{id_prefix}-original-sql")))
                .max_h(px(Space::XXL * 6.))
                .scroll_area_y()
                .font_family(cx.theme().mono_font_family.clone())
                .child(highlighted_sql(original, cx)),
        )
        .into_any_element()
}

/// 已经取好原因与逐步行时的同一套渲染：危险操作层从自己的回执读出这些行再交给它，
/// 渲染代码仍然只有这一份。通过 `RenderOnce` 在渲染时读取当前主题的等宽字体与 SQL 语法配色，
/// 不必破坏既有调用方签名。
pub(crate) fn panel_rows(
    id_prefix: &str,
    blocked: &[String],
    rows: &[ReceiptRow],
    p: &Palette,
    locale: Locale,
) -> AnyElement {
    ReceiptPanel {
        id_prefix: id_prefix.to_owned(),
        blocked: blocked.to_vec(),
        rows: rows.to_vec(),
        recovery: None,
        original: String::new(),
        p: *p,
        locale,
    }
    .into_any_element()
}

#[derive(IntoElement)]
struct ReceiptPanel {
    id_prefix: String,
    blocked: Vec<String>,
    rows: Vec<ReceiptRow>,
    recovery: Option<Recovery>,
    original: String,
    p: Palette,
    locale: Locale,
}

impl RenderOnce for ReceiptPanel {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let p = &self.p;
        let locale = self.locale;
        let id_prefix = &self.id_prefix;
        let mono = cx.theme().mono_font_family.clone();
        let mut panel = div()
            .id(SharedString::from(format!("{id_prefix}-receipt")))
            .test_support()
            .flex()
            .flex_col()
            .gap(px(Space::XS));
        if !self.blocked.is_empty() {
            let blocked: Vec<String> = self.blocked.iter().map(|text| localize(text, locale)).collect();
            panel = panel.child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-receipt-blocked")))
                    .test_support()
                    .p(px(Space::SM))
                    .rounded(px(Radius::PANEL))
                    .bg(p.danger_soft)
                    .text_color(p.danger)
                    .text_size(px(TypeScale::SM))
                    .child(SharedString::from(blocked.join(" "))),
            );
        }
        for row in &self.rows {
            let ok = row.status == StepStatus::Ok;
            let (fg, bg, dot) = if ok {
                (p.text_muted, p.sunken, p.ok)
            } else {
                (p.danger, p.danger_soft, p.danger)
            };
            let head = format!("{} · {}", localize(&row.label, locale), step_text(row.status, locale));
            panel = panel.child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-step-{}", row.label)))
                    .test_support()
                    .flex()
                    .flex_col()
                    .gap(px(Space::XXS))
                    .px(px(Space::SM))
                    .py(px(Space::XS))
                    .rounded(px(Radius::PANEL))
                    .bg(bg)
                    .when(ok, |this| this.border_1().border_color(p.line_soft))
                    .text_color(fg)
                    .text_size(px(TypeScale::SM))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(Space::XS))
                            .child(kit::status_dot(dot))
                            .child(SharedString::from(head)),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("{id_prefix}-step-{}-sql", row.label)))
                            .max_h(px(Space::XXL * 6.))
                            .scroll_area_y()
                            .font_family(mono.clone())
                            .text_size(px(TypeScale::XS))
                            .text_color(if ok { p.text } else { fg })
                            .child(highlighted_sql(&row.sql, cx)),
                    )
                    .when(!row.message.is_empty(), |this| {
                        this.child(
                            div()
                                .id(SharedString::from(format!("{id_prefix}-step-{}-message", row.label)))
                                .child(SharedString::from(localize(&row.message, locale))),
                        )
                    }),
            );
        }
        if let Some(recovery) = &self.recovery {
            let (tone, icon) = match recovery {
                Recovery::Kept | Recovery::Restored => (kit::BannerTone::Info, IconName::Info),
                Recovery::Failed(_) | Recovery::Unknown => (kit::BannerTone::Danger, IconName::CircleAlert),
            };
            panel = panel.child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-recovery")))
                    .test_support()
                    .child(kit::banner(tone, icon, localize(&recovery_text(recovery), locale), None, p)),
            );
        }
        if !self.original.is_empty() {
            panel = panel.child(original_block(id_prefix, &self.original, p, locale, cx));
        }
        panel
    }
}

/// 用当前主题预设的 `highlight_theme` 为只读 DDL / SQL 预览文本着色。
/// 结构页（建表实时预览、DDL 预览弹窗、触发器定义）、对象编辑器预览与回执共用。
pub(crate) fn highlighted_sql(sql: &str, cx: &App) -> StyledText {
    let runs = sql_highlight_runs(sql, cx.theme().highlight_theme.as_ref());
    StyledText::new(SharedString::from(sql.to_owned())).with_highlights(runs)
}

/// 轻量只读 SQL 词法着色：范围按 UTF-8 字节对齐且严格升序不重叠，直接查当前主题的语法色板。
pub(crate) fn sql_highlight_runs(sql: &str, resolver: &dyn HighlightStyleResolver) -> Vec<(Range<usize>, HighlightStyle)> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut runs = Vec::new();
    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // 行注释：-- ... 或 # ...
        if (b == b'-' && i + 1 < len && bytes[i + 1] == b'-') || b == b'#' {
            let start = i;
            i += if b == b'-' { 2 } else { 1 };
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            push_run(&mut runs, start..i, "comment", resolver);
            continue;
        }
        // 块注释：/* ... */
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let start = i;
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = if i + 1 < len { i + 2 } else { len };
            push_run(&mut runs, start..i, "comment", resolver);
            continue;
        }
        // 单引号字符串：支持 '' 与 \' 转义
        if b == b'\'' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                } else if bytes[i] == b'\'' {
                    i += 1;
                    if i < len && bytes[i] == b'\'' {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            push_run(&mut runs, start..i, "string", resolver);
            continue;
        }
        // 引号标识符（含 ASCII 0x60 反引号或双引号）
        const BACKTICK_BYTE: u8 = 0x60;
        if b == BACKTICK_BYTE || b == b'"' {
            let quote = b;
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == quote {
                    i += 1;
                    if i < len && bytes[i] == quote {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            push_run(&mut runs, start..i, "variable", resolver);
            continue;
        }
        // 数值字面量
        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            if b == b'0' && i < len && matches!(bytes[i], b'x' | b'X') {
                i += 1;
                while i < len && bytes[i].is_ascii_hexdigit() {
                    i += 1;
                }
            } else {
                while i < len && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i + 1 < len && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
                    i += 1;
                    while i < len && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            push_run(&mut runs, start..i, "number", resolver);
            continue;
        }
        // ASCII 关键字 / 类型 / 函数 / 标识符
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$') {
                i += 1;
            }
            let word = &sql[start..i];
            let next_non_ws = bytes[i..].iter().find(|c| !c.is_ascii_whitespace()).copied();
            let scope = if is_sql_boolean(word) {
                "boolean"
            } else if is_sql_type(word) {
                "type"
            } else if is_sql_keyword(word) {
                "keyword"
            } else if next_non_ws == Some(b'(') {
                "function"
            } else {
                "variable"
            };
            push_run(&mut runs, start..i, scope, resolver);
            continue;
        }
        // 标点符号
        if matches!(b, b'(' | b')' | b',' | b';' | b'.' | b'[' | b']') {
            let start = i;
            i += 1;
            push_run(&mut runs, start..i, "punctuation", resolver);
            continue;
        }
        // 运算符
        if matches!(b, b'=' | b'<' | b'>' | b'!' | b'+' | b'-' | b'*' | b'/' | b'%' | b'|' | b'&' | b'^' | b'~' | b':') {
            let start = i;
            i += 1;
            while i < len && matches!(bytes[i], b'=' | b'<' | b'>' | b'|' | b'&' | b':') {
                i += 1;
            }
            push_run(&mut runs, start..i, "operator", resolver);
            continue;
        }
        // 其他（含多字节 UTF-8 字符）：按完整字符步进，保证 UTF-8 字节边界有效。
        if let Some(ch) = sql[i..].chars().next() {
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    runs
}

fn push_run(runs: &mut Vec<(Range<usize>, HighlightStyle)>, range: Range<usize>, scope: &str, resolver: &dyn HighlightStyleResolver) {
    if range.start < range.end {
        if let Some(style) = resolver.style(scope) {
            runs.push((range, style));
        }
    }
}

fn is_sql_boolean(word: &str) -> bool {
    word.eq_ignore_ascii_case("TRUE") || word.eq_ignore_ascii_case("FALSE")
}

fn is_sql_type(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "INT"
            | "INTEGER"
            | "BIGINT"
            | "SMALLINT"
            | "TINYINT"
            | "MEDIUMINT"
            | "VARCHAR"
            | "CHAR"
            | "NVARCHAR"
            | "NCHAR"
            | "TEXT"
            | "TINYTEXT"
            | "MEDIUMTEXT"
            | "LONGTEXT"
            | "BLOB"
            | "TINYBLOB"
            | "MEDIUMBLOB"
            | "LONGBLOB"
            | "BINARY"
            | "VARBINARY"
            | "DECIMAL"
            | "NUMERIC"
            | "FLOAT"
            | "DOUBLE"
            | "REAL"
            | "BIT"
            | "BOOL"
            | "BOOLEAN"
            | "DATE"
            | "TIME"
            | "DATETIME"
            | "TIMESTAMP"
            | "TIMESTAMPTZ"
            | "YEAR"
            | "JSON"
            | "JSONB"
            | "UUID"
            | "ENUM"
            | "SERIAL"
            | "BIGSERIAL"
            | "SMALLSERIAL"
            | "BYTEA"
            | "CLOB"
            | "INTERVAL"
            | "MONEY"
            | "INET"
            | "CIDR"
            | "GEOMETRY"
            | "POINT"
            | "POLYGON"
    )
}

fn is_sql_keyword(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "ACTION"
            | "ADD"
            | "AFTER"
            | "ALL"
            | "ALTER"
            | "ALWAYS"
            | "AND"
            | "AS"
            | "ASC"
            | "AT"
            | "AUTOINCREMENT"
            | "BEFORE"
            | "BEGIN"
            | "BETWEEN"
            | "BTREE"
            | "BY"
            | "CASCADE"
            | "CASE"
            | "CHANGE"
            | "CHARACTER"
            | "CHARSET"
            | "CHECK"
            | "COALESCE"
            | "COLLATE"
            | "COLUMN"
            | "COMMENT"
            | "COMPLETION"
            | "CONSTRAINT"
            | "CREATE"
            | "CURRENT_TIMESTAMP"
            | "DATABASE"
            | "DECLARE"
            | "DEFAULT"
            | "DEFINER"
            | "DELETE"
            | "DESC"
            | "DETERMINISTIC"
            | "DISABLE"
            | "DISTINCT"
            | "DO"
            | "DROP"
            | "EACH"
            | "ELSE"
            | "ENABLE"
            | "END"
            | "ENDS"
            | "ENGINE"
            | "EVENT"
            | "EVERY"
            | "EXISTS"
            | "FIRST"
            | "FOR"
            | "FOREIGN"
            | "FROM"
            | "FULLTEXT"
            | "FUNCTION"
            | "GENERATED"
            | "GROUP"
            | "HASH"
            | "HAVING"
            | "IF"
            | "IN"
            | "INDEX"
            | "INNER"
            | "INOUT"
            | "INSERT"
            | "INTO"
            | "INVISIBLE"
            | "INVOKER"
            | "IS"
            | "JOIN"
            | "KEY"
            | "LEFT"
            | "LESS"
            | "LIKE"
            | "LIMIT"
            | "LIST"
            | "MATERIALIZED"
            | "MAXVALUE"
            | "MODIFY"
            | "NO"
            | "NOT"
            | "NULL"
            | "OFFSET"
            | "ON"
            | "OR"
            | "ORDER"
            | "OUT"
            | "OUTER"
            | "PARTITION"
            | "PARTITIONING"
            | "PARTITIONS"
            | "PERSISTENT"
            | "PRESERVE"
            | "PRIMARY"
            | "PROCEDURE"
            | "RANGE"
            | "RECURSIVE"
            | "REFERENCES"
            | "REMOVE"
            | "RENAME"
            | "REORGANIZE"
            | "REPLACE"
            | "RESTRICT"
            | "RETURN"
            | "RETURNS"
            | "RIGHT"
            | "ROW"
            | "SCHEDULE"
            | "SCHEMA"
            | "SECURITY"
            | "SELECT"
            | "SET"
            | "SPATIAL"
            | "SQL"
            | "STARTS"
            | "STORED"
            | "TABLE"
            | "TEMPORARY"
            | "THAN"
            | "THEN"
            | "TO"
            | "TRIGGER"
            | "TRUNCATE"
            | "UNION"
            | "UNIQUE"
            | "UNSIGNED"
            | "UPDATE"
            | "USING"
            | "VALUES"
            | "VIEW"
            | "VIRTUAL"
            | "VISIBLE"
            | "WHEN"
            | "WHERE"
            | "WITH"
            | "ZEROFILL"
    )
}
