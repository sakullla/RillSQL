//! MySQL 家族的字面量编码与解析：单引号字符串、ENUM/SET 候选值列表。
//!
//! ENUM/SET 的候选值可以是空串、含单引号、反斜杠、逗号或中文，序列化与解析必须能够互相还原，
//! 且写进语句的写法要被服务器接受。反斜杠是否为转义符取决于会话 sql_mode 的 NO_BACKSLASH_ESCAPES，
//! 因此编码与解析都带上 LiteralQuoting，不假设用户界面里已经转义过。

use crate::ddl::model::{EnumSetKind, EnumSetState, LiteralQuoting};

/// 候选值里单个元素的最大字符数（MySQL 与 MariaDB 的 ENUM/SET 元素上限都是 255 个字符）。
pub(in crate::adapters) const MAX_ELEMENT_CHARS: usize = 255;

/// 单引号字符串字面量。反斜杠转义模式下反斜杠与单引号都翻倍；NO_BACKSLASH_ESCAPES 下只把单引号写成两个。
pub(in crate::adapters) fn text(value: &str, quoting: LiteralQuoting) -> String {
    let escaped = if quoting.backslash_escapes {
        value.replace('\\', "\\\\").replace('\'', "''")
    } else {
        value.replace('\'', "''")
    };
    format!("'{escaped}'")
}

/// ENUM/SET 的完整类型写法，如 enum('a','b')、set('x','y,z')。候选值为空或元素过长时给出原因。
pub(in crate::adapters) fn enum_set_type(kind: EnumSetKind, values: &[String], quoting: LiteralQuoting) -> Result<String, String> {
    if values.is_empty() {
        return Err(format!("{} 至少要有一个候选值。", kind.keyword().to_uppercase()));
    }
    let mut rendered = Vec::with_capacity(values.len());
    for value in values {
        if value.chars().count() > MAX_ELEMENT_CHARS {
            return Err(format!(
                "候选值 {}… 超过 {MAX_ELEMENT_CHARS} 个字符，服务器会拒绝这个定义。",
                value.chars().take(12).collect::<String>()
            ));
        }
        rendered.push(text(value, quoting));
    }
    Ok(format!("{}({})", kind.keyword(), rendered.join(",")))
}

/// 读回的 COLUMN_TYPE 转成 ENUM/SET 候选值。不是 enum/set 时返回 None（调用方按普通类型处理）。
pub(in crate::adapters) fn parse_enum_set(type_name: &str, quoting: LiteralQuoting) -> Option<EnumSetState> {
    let text = type_name.trim();
    let lower = text.to_ascii_lowercase();
    let (kind, body) = if lower.starts_with("enum(") {
        (EnumSetKind::Enum, text.get(5..)?)
    } else if lower.starts_with("set(") {
        (EnumSetKind::Set, text.get(4..)?)
    } else {
        return None;
    };
    let body = body.strip_suffix(')')?;
    let values = parse_elements(body, quoting)?;
    Some(EnumSetState { kind, values })
}

/// 候选值列表本体（不带括号）转成各个值。写法不完整时返回 None，调用方不要当成“没有候选值”。
fn parse_elements(body: &str, quoting: LiteralQuoting) -> Option<Vec<String>> {
    let mut values = Vec::new();
    let mut chars = body.chars().peekable();
    loop {
        // 跳过值之间的空白与逗号。
        while chars.peek().is_some_and(|ch| ch.is_whitespace() || *ch == ',') {
            chars.next();
        }
        if chars.peek().is_none() {
            return Some(values);
        }
        if chars.next() != Some('\'') {
            return None;
        }
        let mut value = String::new();
        loop {
            let ch = chars.next()?;
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    value.push('\'');
                    continue;
                }
                break;
            }
            if ch == '\\' && quoting.backslash_escapes {
                let next = chars.next()?;
                match next {
                    '0' => value.push('\0'),
                    'n' => value.push('\n'),
                    'r' => value.push('\r'),
                    't' => value.push('\t'),
                    'b' => value.push('\u{8}'),
                    'Z' => value.push('\u{1a}'),
                    other => value.push(other),
                }
                continue;
            }
            value.push(ch);
        }
        values.push(value);
    }
}
