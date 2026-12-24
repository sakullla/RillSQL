//! 网格与查询的方言门面（ADR-0 / R22，A4）。
//!
//! 主代码以 `Engine` 或引擎 id 字符串调用，这里经注册表找到该引擎的 [`SqlSyntax`]；
//! 没有 SQL 语法组的引擎（Redis/MongoDB）落到 [`NoSqlSyntax`]，保持原来的占位写法。

use std::sync::OnceLock;

use super::{adapter, identifier_quotes, registry, standard_quote, Lexis, SqlSyntax, Workbench};
use crate::connections::model::Engine;

/// 没有 SQL 生成面的引擎：网格/查询不会把它们送进 SQL 编译（描述表结构时已拒绝），
/// 万一被调用时按原样投影、标准 SQL 双引号与通用写法，不编造方言。
struct NoSqlSyntax;

impl SqlSyntax for NoSqlSyntax {
    fn quote_always(&self, name: &str) -> String {
        standard_quote(name)
    }

    fn reserved_words(&self) -> &'static [&'static str] {
        &[]
    }

    fn quote_ident(&self, name: &str) -> String {
        standard_quote(name)
    }

    fn text_cast(&self, ident: &str) -> String {
        ident.to_owned()
    }

    fn text_preview(&self, plain: &str, _cap: usize) -> String {
        plain.to_owned()
    }

    fn binary_length(&self, ident: &str) -> String {
        format!("CASE WHEN {ident} IS NULL THEN NULL ELSE {ident} END")
    }

    fn binary_hex(&self, ident: &str) -> String {
        ident.to_owned()
    }

    fn lexis(&self) -> Lexis {
        Lexis::UNKNOWN
    }
}

/// 引擎的 SQL 语法；没有语法组的引擎给占位实现。
pub fn sql_syntax(engine: Engine) -> &'static dyn SqlSyntax {
    adapter(engine).syntax().unwrap_or(&NoSqlSyntax)
}

/// 按引擎 id 取 SQL 语法；未知引擎或没有 SQL 语法组时为 None。
pub fn syntax_named(engine: &str) -> Option<&'static dyn SqlSyntax> {
    registry::parse(engine).and_then(|engine| adapter(engine).syntax())
}

/// 这个引擎 id 是有 SQL 方言的引擎（编辑器的格式化、计划、补全据此启用）。
pub fn known_sql_engine(engine: &str) -> bool {
    syntax_named(engine).is_some()
}

/// 引擎 id 的词法特征；未知引擎保守处理。
pub fn lexis_named(engine: &str) -> Lexis {
    syntax_named(engine).map(|syntax| syntax.lexis()).unwrap_or(Lexis::UNKNOWN)
}

/// SELECT 列表去掉开头的限定写法（见 [`SqlSyntax::skip_select_modifiers`]）；未知引擎按标准 SQL。
pub fn select_items_text<'a>(engine: &str, list: &'a str) -> &'a str {
    syntax_named(engine).unwrap_or(&NoSqlSyntax).skip_select_modifiers(list)
}

/// 去掉开头的一个词（大小写不敏感，须是完整的词）。
pub(in crate::adapters) fn skip_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let text = text.trim_start();
    let rest = text.get(word.len()..)?;
    let whole = !rest.starts_with(|ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '$' | '#'));
    (whole && text[..word.len()].eq_ignore_ascii_case(word)).then_some(rest)
}

/// 去掉开头连续出现的这些词。后面紧跟逗号、点、AS 或 FROM 的是同名的列，不去。
pub(in crate::adapters) fn skip_words<'a>(mut text: &'a str, words: &[&str]) -> &'a str {
    while let Some(rest) = words.iter().find_map(|word| skip_word(text, word)) {
        if rest.trim_start().starts_with([',', '.']) || skip_word(rest, "AS").is_some() || skip_word(rest, "FROM").is_some() {
            break;
        }
        text = rest;
    }
    text
}

/// 去掉开头的一对括号及其内容；引号里的括号不算。没有括号或没配对时为 None。
pub(in crate::adapters) fn skip_group(text: &str) -> Option<&str> {
    let text = text.trim_start();
    if !text.starts_with('(') {
        return None;
    }
    let mut depth = 0usize;
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        let close = if ch == '\'' { Some(ch) } else { super::identifier_quote_close(ch) };
        if let Some(close) = close {
            loop {
                if chars.next()?.1 == close && chars.next_if(|(_, next)| *next == close).is_none() {
                    break;
                }
            }
            continue;
        }
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.checked_sub(1)?,
            _ => {}
        }
        if depth == 0 {
            return Some(&text[at + 1..]);
        }
    }
    None
}

/// 引擎 id 的方言副作用词（见 [`SqlSyntax::side_effect_words`]）。
/// 未知引擎保守地取所有方言的并集。
pub fn side_effect_words_named(engine: &str) -> Vec<&'static str> {
    match syntax_named(engine) {
        Some(syntax) => syntax.side_effect_words().to_vec(),
        None => registry::ENGINES
            .into_iter()
            .filter_map(|engine| adapter(engine).syntax())
            .flat_map(|syntax| syntax.side_effect_words().iter().copied())
            .collect(),
    }
}

/// 引擎 id 的显示名；未知引擎为空。
pub fn label_named(engine: &str) -> &'static str {
    registry::parse(engine).map(|engine| adapter(engine).meta().label()).unwrap_or_default()
}

/// 引擎 id 的工作台类型；未知引擎为 None。
pub fn workbench_named(engine: &str) -> Option<Workbench> {
    registry::parse(engine).map(|engine| adapter(engine).meta().workbench())
}

/// 没有 SQL 方言的工作台（键值/文档引擎）的命令效果（R6、R8）：这些命令不是 SQL 语句，
/// 不套用 SQL 词法（Redis 的 `SET k v` 是写入、`GET k` 是读取）。
///
/// 查询台执行的命令按适配器自己的只读命令白名单判定：白名单内已证明只读，其余（含认不出的）一律按可能写入。
/// 没有命令查询台的文档工作台一律按可能写入。有 SQL 方言的引擎返回 None，由调用方按 SQL 语句分类。
pub fn command_engine_effect(engine: &str, sql: &str) -> Option<crate::error_info::StatementEffect> {
    use crate::error_info::StatementEffect;
    match workbench_named(engine) {
        Some(Workbench::Redis) => Some(if crate::adapters::redis::exec::read_only_console_script(sql).is_ok() {
            StatementEffect::ProvenReadOnly
        } else {
            StatementEffect::MayWrite
        }),
        Some(Workbench::Mongo) => Some(StatementEffect::MayWrite),
        _ => None,
    }
}

/// 用于切分/大纲/高亮的方言 id：有 SQL 方言的引擎原样返回，其余（未绑定、未知、键值/文档引擎）按未绑定方言。
pub fn sql_dialect_id(engine: &str) -> &'static str {
    adapter(registry::sql_engine(engine)).meta().id()
}

/// 所有方言里系统内部对象的名字前缀（小写）。
pub fn system_object_prefixes() -> impl Iterator<Item = &'static str> {
    registry::ENGINES
        .into_iter()
        .filter_map(|engine| adapter(engine).syntax())
        .flat_map(|syntax| syntax.system_object_prefixes().iter().copied())
}

/// 所有方言专有的语句关键字（大写），筛选表达式等只接受条件的地方据此拒绝。
pub fn dialect_statement_keywords() -> impl Iterator<Item = &'static str> {
    registry::ENGINES
        .into_iter()
        .filter_map(|engine| adapter(engine).syntax())
        .flat_map(|syntax| syntax.statement_keywords().iter().copied())
}

/// 通用词法认的引号字符：字符串单引号，加上各方言开闭相同的标识符引号。
fn quote_chars() -> &'static [char] {
    static CHARS: OnceLock<Vec<char>> = OnceLock::new();
    CHARS.get_or_init(|| {
        let mut chars = vec!['\''];
        for (open, close) in identifier_quotes() {
            if open == close && !chars.contains(&open) {
                chars.push(open);
            }
        }
        chars
    })
}

/// 任一方言标识符引号的开、闭字符。
fn identifier_quote_chars() -> &'static [char] {
    static CHARS: OnceLock<Vec<char>> = OnceLock::new();
    CHARS.get_or_init(|| {
        let mut chars = Vec::new();
        for (open, close) in identifier_quotes() {
            for ch in [open, close] {
                if !chars.contains(&ch) {
                    chars.push(ch);
                }
            }
        }
        chars
    })
}

/// 这个字符会开始一段引号文本（字符串或开闭相同的引用标识符）。
pub fn is_quote_char(ch: char) -> bool {
    quote_chars().contains(&ch)
}

/// [`is_quote_char`] 的字节形态（多字节字符的字节一律不是引号）。
pub fn is_quote_byte(byte: u8) -> bool {
    byte.is_ascii() && is_quote_char(byte as char)
}

/// 在这种引号里反斜杠是否转义下一个字符：MySQL 家族的字符串（'…'、"…"）是，反引号标识符不是。
pub fn backslash_escapes_in(lexis: Lexis, quote: u8) -> bool {
    lexis.backslash_escapes && quote != b'`'
}

/// 这种引号里的反斜杠在其他会话设置或字符串前缀下可能有另一种读法（见 [`Lexis::backslash_ambiguous`]）。
/// 反引号标识符里的反斜杠总是普通字符。
pub fn backslash_ambiguous_in(lexis: Lexis, quote: u8) -> bool {
    lexis.backslash_ambiguous && quote != b'`'
}

/// 这个字符是某个方言的标识符引号（开或闭）。
pub fn is_identifier_quote(ch: char) -> bool {
    identifier_quote_chars().contains(&ch)
}

/// 驱动错误原文里的错误码（**文本回退**）。各驱动写法不同，这里认常见的几种：
/// `ERROR 1064 (42000)` / `1064 (42000):`（数字码 + SQLSTATE）、`SQLSTATE 42601` / `SQLSTATE[42S02]`、
/// `code: 2627` / `(code 1)`。认不出时返回 None，不猜。
///
/// 只作为没有结构化错误码时的回退使用；结构化错误码（驱动的错误对象给出的码）始终优先，
/// 这里的结果不得覆盖它。查询路径的结构化码见各引擎适配器的失败信号。
pub fn error_code(message: &str) -> Option<String> {
    let bytes = message.as_bytes();
    // 数字码紧跟括号里的五位 SQLSTATE。
    let mut at = 0usize;
    while at < bytes.len() {
        if bytes[at].is_ascii_digit() && (at == 0 || !bytes[at - 1].is_ascii_alphanumeric()) {
            let start = at;
            while at < bytes.len() && bytes[at].is_ascii_digit() {
                at += 1;
            }
            let digits = &message[start..at];
            let rest = &message[at..];
            if (3..=6).contains(&digits.len()) {
                if let Some(state) = rest.strip_prefix(" (").and_then(|tail| tail.get(..6)) {
                    if state.ends_with(')') && state[..5].bytes().all(|b| b.is_ascii_alphanumeric()) {
                        return Some(digits.to_owned());
                    }
                }
            }
            continue;
        }
        at += 1;
    }
    let lower = message.to_ascii_lowercase();
    for marker in ["sqlstate", "error code", "code"] {
        let mut from = 0usize;
        while let Some(found) = lower[from..].find(marker) {
            let begin = from + found;
            from = begin + marker.len();
            if begin > 0 && lower.as_bytes()[begin - 1].is_ascii_alphanumeric() {
                continue;
            }
            let tail = &message[from..];
            let trimmed = tail.trim_start_matches([' ', ':', '=', '[', '#']);
            let code: String = trimmed.chars().take_while(|ch| ch.is_ascii_alphanumeric()).collect();
            let valid = if marker == "sqlstate" { code.len() == 5 } else { !code.is_empty() && code.len() <= 6 && code.bytes().all(|b| b.is_ascii_digit()) };
            if valid {
                return Some(code);
            }
        }
    }
    None
}

#[cfg(test)]
mod select_modifier_tests {
    use super::select_items_text;

    #[test]
    fn each_dialect_skips_only_its_own_modifiers() {
        for (engine, list, items) in [
            ("sqlserver", " TOP 10 id FROM t", "id FROM t"),
            ("sqlserver", " TOP 10* FROM t", "* FROM t"),
            ("sqlserver", " TOP (10) id FROM t", "id FROM t"),
            ("sqlserver", " TOP(@n * (2 + 1)) PERCENT WITH TIES id FROM t", "id FROM t"),
            ("sqlserver", " DISTINCT TOP (SELECT COUNT(*) FROM [a)]]b]) id FROM t", "id FROM t"),
            ("sqlserver", " DISTINCT TOP 5 PERCENT id FROM t", "id FROM t"),
            ("sqlserver", " TOP 5 WITH TIES id FROM t", "id FROM t"),
            // 数量认不出来或括号没配对：原样留下，不猜。
            ("sqlserver", " TOP id FROM t", "TOP id FROM t"),
            ("sqlserver", " TOP (5 id FROM t", "TOP (5 id FROM t"),
            ("sqlserver", " topic FROM t", "topic FROM t"),
            ("mysql", " DISTINCT SQL_CALC_FOUND_ROWS STRAIGHT_JOIN id FROM t", "id FROM t"),
            ("mariadb", " HIGH_PRIORITY SQL_CACHE id FROM t", "id FROM t"),
            ("mysql", " SQL_CACHE id FROM t", "SQL_CACHE id FROM t"),
            ("mysql", " SQL_NO_CACHE SQL_CACHE id FROM t", "SQL_CACHE id FROM t"),
            ("mysql", " sql_no_cache, id FROM t", "sql_no_cache, id FROM t"),
            ("mysql", " SQL_NO_CACHE sql_cache AS id FROM t", "sql_cache AS id FROM t"),
            ("mysql", " sql_buffer_result.id FROM t", "sql_buffer_result.id FROM t"),
            ("postgres", " DISTINCT ON (a, lower(b || ')')) id FROM t", "id FROM t"),
            ("postgres", " ALL id FROM t", "id FROM t"),
            // 别的方言里这些是列名加别名。
            ("postgres", " high_priority id FROM t", "high_priority id FROM t"),
            ("sqlite", " top id FROM t", "top id FROM t"),
            ("sqlite", " DISTINCT id FROM t", "id FROM t"),
            ("unknown", " DISTINCT id FROM t", "id FROM t"),
        ] {
            assert_eq!(select_items_text(engine, list).trim_start(), items, "{engine}: {list}");
        }
    }
}

#[cfg(test)]
mod error_code_tests {
    use super::error_code;

    #[test]
    fn error_codes_are_read_from_common_driver_messages() {
        assert_eq!(error_code("ERROR 1064 (42000): You have an error in your SQL syntax").as_deref(), Some("1064"));
        assert_eq!(error_code("Server error: `ERROR 42S02 (1146): Table 'x' doesn't exist'").as_deref(), None);
        assert_eq!(error_code("1146 (42S02): Table 'shop.x' doesn't exist").as_deref(), Some("1146"));
        assert_eq!(error_code("db error: ERROR: syntax error at or near \"form\" (SQLSTATE 42601)").as_deref(), Some("42601"));
        assert_eq!(error_code("SQLSTATE[42S02]: Base table not found").as_deref(), Some("42S02"));
        assert_eq!(error_code("Token error: 'Invalid object name' on server x executing  on line 1 (code: 208, state: 1, class: 16)").as_deref(), Some("208"));
        assert_eq!(error_code("near \"selec\": syntax error").as_deref(), None);
        assert_eq!(error_code("barcode 12 is wrong").as_deref(), None);
    }
}
