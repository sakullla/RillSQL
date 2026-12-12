//! 导入建新表的列类型推断（R3）。
//!
//! 纯函数，不碰连接：扫描文件每一列的全部行，按值形状给出值家族，再从引擎的类型候选里
//! 取一个与该家族一致的类型。推断结果只是草稿，用户在确认前可以改列名、类型与可空。

use super::parse::ParsedTable;
use crate::adapters::ddl::{type_base, types_named};
use crate::grid::{value_family, ValueFamily};

/// 一列推断出的值家族。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InferredFamily {
    Integer,
    Decimal,
    Boolean,
    Date,
    Timestamp,
    Text,
}

/// 推断出的一列：列名、值家族与是否可空（含空值的列可空）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InferredColumn {
    pub name: String,
    pub family: InferredFamily,
    pub nullable: bool,
}

/// 建表草稿里的一列。名称、类型与可空都可以在确认前改；`source` 是它取自文件的哪一列，
/// 建表后按它把文件列映射到新表的列。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateColumn {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub source: String,
}

/// 文件里没有可用的列名时的原因（i18n 键）；有可用列名时为 None。
pub fn column_name_problem(table: &ParsedTable) -> Option<&'static str> {
    if table.columns.is_empty() {
        return Some("export.create.noColumns");
    }
    if table.columns.iter().any(|name| name.trim().is_empty()) {
        return Some("export.create.blankColumn");
    }
    let mut seen: Vec<&str> = Vec::new();
    for name in table.columns.iter().map(|name| name.trim()) {
        if seen.iter().any(|other| other.eq_ignore_ascii_case(name)) {
            return Some("export.create.duplicateColumn");
        }
        seen.push(name);
    }
    None
}

/// 扫描每列的全部行推断值家族；含空值（空单元格或缺列）的列记为可空。
pub fn infer_columns(table: &ParsedTable) -> Vec<InferredColumn> {
    table
        .columns
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let mut nullable = false;
            let mut values: Vec<&str> = Vec::new();
            for row in &table.rows {
                match row.get(index) {
                    Some(Some(text)) => values.push(text.trim()),
                    _ => nullable = true,
                }
            }
            InferredColumn { name: name.clone(), family: classify(&values), nullable }
        })
        .collect()
}

/// 推断家族对应到引擎候选类型里的哪一类值。
fn wanted_family(family: InferredFamily) -> ValueFamily {
    match family {
        InferredFamily::Integer => ValueFamily::Integer,
        InferredFamily::Decimal => ValueFamily::Decimal,
        InferredFamily::Boolean => ValueFamily::Bool,
        InferredFamily::Date => ValueFamily::Date,
        InferredFamily::Timestamp => ValueFamily::Datetime,
        InferredFamily::Text => ValueFamily::Text,
    }
}

/// 按引擎的类型候选给出这一列的类型：先取候选里值家族与推断家族一致的第一项；
/// 小数再退到「数值类型」，布尔再退到方言自己的开关类型；都不匹配用新字段的默认类型。
pub fn column_type_for(engine: &str, family: InferredFamily) -> String {
    let types = types_named(engine);
    let choices = types.type_choices();
    if let Some(choice) = choices.iter().find(|choice| value_family(choice) == wanted_family(family)) {
        return (*choice).to_owned();
    }
    if family == InferredFamily::Decimal {
        if let Some(choice) = choices.iter().find(|choice| types.numeric_type(&type_base(choice))) {
            return (*choice).to_owned();
        }
    }
    if family == InferredFamily::Boolean {
        if let Some(choice) = choices.iter().find(|choice| types.flag_type(choice)) {
            return (*choice).to_owned();
        }
    }
    types.default_column_type().to_owned()
}

/// 推断出的建表草稿：每列的类型按引擎候选给出。
pub fn create_columns(engine: &str, table: &ParsedTable) -> Vec<CreateColumn> {
    infer_columns(table)
        .into_iter()
        .map(|column| CreateColumn {
            name: column.name.trim().to_owned(),
            type_name: column_type_for(engine, column.family),
            nullable: column.nullable,
            source: column.name.clone(),
        })
        .collect()
}

/// 按规则顺序判一列的值家族：整数 → 小数 → 布尔 → 日期 → 时间戳 → 其余或全空为文本。
fn classify(values: &[&str]) -> InferredFamily {
    if values.is_empty() {
        return InferredFamily::Text;
    }
    if values.iter().all(|value| is_integer(value)) {
        InferredFamily::Integer
    } else if values.iter().all(|value| is_decimal(value)) {
        InferredFamily::Decimal
    } else if values.iter().all(|value| is_boolean(value)) {
        InferredFamily::Boolean
    } else if values.iter().all(|value| is_date(value)) {
        InferredFamily::Date
    } else if values.iter().all(|value| is_timestamp(value)) {
        InferredFamily::Timestamp
    } else {
        InferredFamily::Text
    }
}

/// 可选正负号加一串数字，没有小数点与指数。
fn is_integer(text: &str) -> bool {
    let body = text.strip_prefix('+').or_else(|| text.strip_prefix('-')).unwrap_or(text);
    !body.is_empty() && body.chars().all(|ch| ch.is_ascii_digit())
}

/// 数字，可带一个小数点与可选指数；至少要有一位数字（`NaN`、`inf`、空串都不算）。
fn is_decimal(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut at = 0usize;
    if matches!(bytes.first(), Some(b'+') | Some(b'-')) {
        at += 1;
    }
    let mut digits = 0usize;
    let mut dot = false;
    while at < bytes.len() {
        match bytes[at] {
            b'0'..=b'9' => digits += 1,
            b'.' if !dot => dot = true,
            _ => break,
        }
        at += 1;
    }
    if digits == 0 {
        return false;
    }
    if at < bytes.len() && matches!(bytes[at], b'e' | b'E') {
        at += 1;
        if at < bytes.len() && matches!(bytes[at], b'+' | b'-') {
            at += 1;
        }
        let mut exponent = 0usize;
        while at < bytes.len() && bytes[at].is_ascii_digit() {
            exponent += 1;
            at += 1;
        }
        if exponent == 0 {
            return false;
        }
    }
    at == bytes.len()
}

fn is_boolean(text: &str) -> bool {
    text.eq_ignore_ascii_case("true") || text.eq_ignore_ascii_case("false")
}

/// `YYYY-MM-DD`，月与日要在各自的取值范围里。
fn is_date(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    if parts.len() != 3 || parts[0].len() != 4 || parts[1].len() != 2 || parts[2].len() != 2 {
        return false;
    }
    if !parts.iter().all(|part| part.chars().all(|ch| ch.is_ascii_digit())) {
        return false;
    }
    let month = parts[1].parse::<u32>().unwrap_or(0);
    let day = parts[2].parse::<u32>().unwrap_or(0);
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

/// `YYYY-MM-DD[T ]HH:MM[:SS]`。
fn is_timestamp(text: &str) -> bool {
    let Some(separator) = text.find(['T', ' ']) else {
        return false;
    };
    if !is_date(&text[..separator]) {
        return false;
    }
    let time: Vec<&str> = text[separator + 1..].split(':').collect();
    if time.len() != 2 && time.len() != 3 {
        return false;
    }
    if !time.iter().all(|part| part.len() == 2 && part.chars().all(|ch| ch.is_ascii_digit())) {
        return false;
    }
    let hour = time[0].parse::<u32>().unwrap_or(99);
    let minute = time[1].parse::<u32>().unwrap_or(99);
    if hour > 23 || minute > 59 {
        return false;
    }
    time.get(2).is_none_or(|second| second.parse::<u32>().unwrap_or(99) <= 59)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(columns: &[&str], rows: &[&[Option<&str>]]) -> ParsedTable {
        ParsedTable {
            columns: columns.iter().map(|name| (*name).to_owned()).collect(),
            rows: rows.iter().map(|row| row.iter().map(|cell| cell.map(|text| text.to_owned())).collect()).collect(),
        }
    }

    #[test]
    fn families_follow_the_rule_order_over_every_row() {
        let parsed = table(
            &["id", "price", "flag", "day", "at", "note", "blank"],
            &[
                &[Some("1"), Some("1.50"), Some("true"), Some("2026-01-02"), Some("2026-01-02 03:04"), Some("甲"), None],
                &[Some("-2"), Some("2"), Some("FALSE"), Some("2026-12-31"), Some("2026-01-02T03:04:05"), Some(""), None],
            ],
        );
        let columns = infer_columns(&parsed);
        let family = |name: &str| columns.iter().find(|column| column.name == name).map(|column| (column.family, column.nullable));
        assert_eq!(family("id"), Some((InferredFamily::Integer, false)));
        assert_eq!(family("price"), Some((InferredFamily::Decimal, false)));
        assert_eq!(family("flag"), Some((InferredFamily::Boolean, false)));
        assert_eq!(family("day"), Some((InferredFamily::Date, false)));
        assert_eq!(family("at"), Some((InferredFamily::Timestamp, false)));
        assert_eq!(family("note"), Some((InferredFamily::Text, false)));
        assert_eq!(family("blank"), Some((InferredFamily::Text, true)), "全空的列是文本且可空");
    }

    #[test]
    fn one_outlier_drops_the_column_to_text_and_nulls_make_it_nullable() {
        let parsed = table(&["amount", "mixed"], &[&[Some("1"), Some("1")], &[None, Some("甲")]]);
        let columns = infer_columns(&parsed);
        assert_eq!(columns[0], InferredColumn { name: "amount".to_owned(), family: InferredFamily::Integer, nullable: true });
        assert_eq!(columns[1].family, InferredFamily::Text);
        // 缺列按空值处理。
        let short = ParsedTable { columns: vec!["a".to_owned(), "b".to_owned()], rows: vec![vec![Some("1".to_owned())]] };
        assert!(infer_columns(&short)[1].nullable);
    }

    #[test]
    fn shapes_reject_what_they_should() {
        assert!(is_integer("12") && is_integer("-12") && is_integer("+7"));
        assert!(!is_integer("") && !is_integer("1.0") && !is_integer("1e3") && !is_integer("甲"));
        assert!(is_decimal("1.5") && is_decimal("2") && is_decimal("-0.25") && is_decimal("1e3"));
        assert!(!is_decimal("") && !is_decimal(".") && !is_decimal("NaN") && !is_decimal("inf") && !is_decimal("1e"));
        assert!(is_boolean("true") && is_boolean("FALSE"));
        assert!(!is_boolean("1") && !is_boolean("yes"));
        assert!(is_date("2026-01-02"));
        assert!(!is_date("2026-1-2") && !is_date("2026-13-01") && !is_date("20260102"));
        assert!(is_timestamp("2026-01-02 03:04") && is_timestamp("2026-01-02T03:04:05"));
        assert!(!is_timestamp("2026-01-02") && !is_timestamp("2026-01-02 03") && !is_timestamp("2026-01-02 24:00"));
    }

    #[test]
    fn unusable_column_names_are_reported() {
        assert_eq!(column_name_problem(&table(&[], &[])), Some("export.create.noColumns"));
        assert_eq!(column_name_problem(&table(&["a", " "], &[])), Some("export.create.blankColumn"));
        assert_eq!(column_name_problem(&table(&["a", "A"], &[])), Some("export.create.duplicateColumn"));
        assert_eq!(column_name_problem(&table(&["a", "b"], &[])), None);
    }
}
