//! 导入建新表的列类型推断（R3）。
//!
//! 纯函数，不碰连接：扫描文件每一列的全部行，按值形状给出值家族，再从引擎的类型候选里
//! 取一个与该家族一致、并且不窄于文件实际内容的类型。推断结果只是草稿，用户在确认前可以改
//! 列名、类型与可空；默认类型装不下文件里的值时，草稿上带一条提示。

use super::parse::ParsedTable;
use crate::adapters::ddl::{type_base, types_named, TypeRules};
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

/// 一列在文件里的实际宽度：默认类型必须装得下它，否则会静默改值或中途报错。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ColumnShape {
    /// 最长值的字符数。
    pub max_chars: usize,
    /// 数值里整数部分最多的位数（不计前导零）。
    pub int_digits: usize,
    /// 数值里小数部分最多的位数。
    pub scale: usize,
    /// 有值带指数：宽度推不出来，只能要无界类型。
    pub exponent: bool,
}

/// 建表草稿里的一列。名称、类型与可空都可以在确认前改；`source` 是它取自文件的哪一列，
/// 建表后按它把文件列映射到新表的列；`note` 是当前类型可能丢数据时的提示（i18n 键）。
/// 推断家族与文件宽度不公开：用户改选类型后经 [`CreateColumn::note_for`] 重新评估提示。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateColumn {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub source: String,
    pub note: Option<&'static str>,
    family: InferredFamily,
    shape: ColumnShape,
}

impl CreateColumn {
    /// 按这一列的推断家族与文件宽度复核一个类型写法：装不下时返回提示键。
    pub fn note_for(&self, type_name: &str) -> Option<&'static str> {
        type_note(self.family, self.shape, type_name)
    }
}

/// 默认类型，以及它在文件宽度下可能丢数据时的提示（i18n 键）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeChoice {
    pub type_name: String,
    pub warning: Option<&'static str>,
}

/// 引擎候选里没有装得下这一列的类型：值会被拒绝或截断。
const TOO_NARROW: &str = "export.create.type.tooNarrow";
/// 引擎候选里根本没有这一类类型。
const NO_CANDIDATE: &str = "export.create.type.noCandidate";
/// 类型写法长度的上限（与 DDL 校验同一个上限）：超过它生成的类型会被计划拦下。
const TYPE_TEXT_LIMIT: usize = 80;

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

/// 扫描每列的全部行给出实际宽度：最长字符数，以及数值列的整数位、小数位与指数。
pub fn column_shapes(table: &ParsedTable) -> Vec<ColumnShape> {
    table
        .columns
        .iter()
        .enumerate()
        .map(|(index, _)| {
            let mut shape = ColumnShape::default();
            for row in &table.rows {
                let Some(Some(text)) = row.get(index) else { continue };
                let value = text.trim();
                shape.max_chars = shape.max_chars.max(value.chars().count());
                let body = value.strip_prefix('+').or_else(|| value.strip_prefix('-')).unwrap_or(value);
                if body.contains(['e', 'E']) {
                    shape.exponent = true;
                }
                let (head, tail) = match body.split_once('.') {
                    Some((head, tail)) => (head, Some(tail)),
                    None => (body, None),
                };
                let int_digits = head.trim_start_matches('0').chars().filter(char::is_ascii_digit).count();
                shape.int_digits = shape.int_digits.max(int_digits);
                if let Some(tail) = tail {
                    shape.scale = shape.scale.max(tail.chars().filter(char::is_ascii_digit).count());
                }
            }
            shape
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

/// 类型写法里括号内的参数（小写、去空白）；没有括号时为 None。
fn declared_args(choice: &str) -> Option<Vec<String>> {
    let start = choice.find('(')?;
    let end = choice.rfind(')')?;
    if end <= start {
        return None;
    }
    Some(choice[start + 1..end].split(',').map(|part| part.trim().to_ascii_lowercase()).collect())
}

/// 没有精度上限的小数类型（`money` 这类固定精度的也不算）。
const UNBOUNDED_DECIMAL: &[&str] = &["numeric", "decimal", "number"];
/// 字节估算按每字符最多 4 字节：一个中日韩字符在常见编码下不超过 4 字节。
const MAX_BYTES_PER_CHAR: usize = 4;

fn has_max_argument(choice: &str) -> bool {
    declared_args(choice).is_some_and(|args| args.iter().any(|arg| arg == "max"))
}

/// 小数类型没有精度上限：基名是可变精度类型且没有写精度。
fn is_unbounded_decimal(choice: &str) -> bool {
    UNBOUNDED_DECIMAL.contains(&type_base(choice).as_str()) && declared_args(choice).is_none()
}

fn declared_number(choice: &str, index: usize) -> Option<usize> {
    declared_args(choice)?.get(index)?.parse::<usize>().ok()
}

/// 文本类型按名字估的容量（字节）。None 表示足够宽，不需要再估。
/// 引擎自己的上限在适配器之外核对不到，所以这里只按类型名字给保守值：
/// 声明了长度的按「每字符最多 4 字节」折算，`text` 与 `mediumtext` 按通用上限估，
/// `longtext` / `clob` / `ntext` / `string` 与 `max` 写法视为足够宽；
/// 既没有声明长度又不在这些名字里的（如 `uuid`、`json`）按 0 算，不会被当成宽类型。
fn text_capacity(choice: &str) -> Option<usize> {
    if has_max_argument(choice) {
        return None;
    }
    match type_base(choice).as_str() {
        "longtext" | "clob" | "nclob" | "ntext" | "string" => None,
        "mediumtext" => Some(16 * 1024 * 1024),
        "text" => Some(64 * 1024),
        _ => Some(declared_number(choice, 0).unwrap_or(0).saturating_mul(MAX_BYTES_PER_CHAR)),
    }
}

/// 文本类型从窄到宽的排序键：先按类别，声明长度的再按长度。
fn text_width(choice: &str) -> (u8, usize) {
    if has_max_argument(choice) {
        return (4, 0);
    }
    match type_base(choice).as_str() {
        "longtext" | "clob" | "nclob" | "ntext" | "string" => (4, 0),
        "mediumtext" => (3, 0),
        "text" => (2, 0),
        _ => (1, declared_number(choice, 0).unwrap_or(0)),
    }
}

/// 这个写法能不能当文本列的默认类型：`uuid`、`json` 这类既没有声明长度、名字也不在已知文本类型里的不算。
fn is_named_text_type(choice: &str) -> bool {
    has_max_argument(choice)
        || declared_number(choice, 0).is_some()
        || matches!(
            type_base(choice).as_str(),
            "longtext" | "clob" | "nclob" | "ntext" | "string" | "mediumtext" | "text"
        )
}

/// 按这一列的推断家族与文件宽度复核一个类型写法：装不下时返回提示键。
/// 用户改选类型后也走这里，提示不会因为改过一次就消失。
pub fn type_note(family: InferredFamily, shape: ColumnShape, type_name: &str) -> Option<&'static str> {
    match family {
        InferredFamily::Text => {
            let needed = shape.max_chars.saturating_mul(MAX_BYTES_PER_CHAR);
            match text_capacity(type_name) {
                Some(capacity) if capacity < needed => Some(TOO_NARROW),
                _ => None,
            }
        }
        InferredFamily::Decimal => {
            if is_unbounded_decimal(type_name) {
                return None;
            }
            let (Some(precision), Some(scale)) = (declared_number(type_name, 0), declared_number(type_name, 1)) else {
                return None;
            };
            if shape.exponent || precision.saturating_sub(scale) < shape.int_digits || scale < shape.scale {
                Some(TOO_NARROW)
            } else {
                None
            }
        }
        InferredFamily::Integer => (shape.int_digits > 18).then_some(TOO_NARROW),
        _ => None,
    }
}

fn exact(type_name: &str) -> TypeChoice {
    TypeChoice { type_name: type_name.to_owned(), warning: None }
}

fn warned(type_name: &str, warning: &'static str) -> TypeChoice {
    TypeChoice { type_name: type_name.to_owned(), warning: Some(warning) }
}

/// 文本列：优先更宽的候选（longtext > mediumtext > text > 声明长度的），装得下的里面取最宽的；
/// 都装不下就取最宽的候选并提示。
fn pick_text(types: &dyn TypeRules, matching: &[&str], shape: ColumnShape) -> TypeChoice {
    let needed = shape.max_chars.saturating_mul(MAX_BYTES_PER_CHAR);
    let mut fitting: Option<(&str, (u8, usize))> = None;
    let mut widest: Option<(&str, (u8, usize))> = None;
    for choice in matching.iter().filter(|choice| is_named_text_type(choice)) {
        let width = text_width(choice);
        if text_capacity(choice).is_none_or(|capacity| capacity >= needed) {
            // 装得下的里面取最宽的；同级里声明长度的取最小的够用长度。
            let better = fitting.is_none_or(|(_, current)| width.0 > current.0 || (width.0 == current.0 && width.1 < current.1));
            if better {
                fitting = Some((choice, width));
            }
        }
        let wider = widest.is_none_or(|(_, current)| width.0 > current.0 || (width.0 == current.0 && width.1 > current.1));
        if wider {
            widest = Some((choice, width));
        }
    }
    match fitting.or(widest) {
        Some((choice, _)) => TypeChoice { type_name: (*choice).to_owned(), warning: type_note(InferredFamily::Text, shape, choice) },
        None => warned(types.default_column_type(), NO_CANDIDATE),
    }
}

/// 小数列：优先无界类型；有界候选够宽就用，否则按文件实际需要的整数位与小数位重新生成，
/// 生成的精度不超过候选表里最宽的有界写法，超出时退回该最宽候选并提示。
fn pick_decimal(types: &dyn TypeRules, matching: &[&str], shape: ColumnShape) -> TypeChoice {
    if let Some(choice) = matching.iter().find(|choice| is_unbounded_decimal(choice)) {
        // 无界小数类型本身装得下任何位数；带指数的值只有它能保证不丢。
        return exact(choice);
    }
    if !shape.exponent {
        for choice in matching {
            let precision = declared_number(choice, 0).unwrap_or(0);
            let scale = declared_number(choice, 1).unwrap_or(0);
            if precision.saturating_sub(scale) >= shape.int_digits && scale >= shape.scale {
                return exact(choice);
            }
        }
    }
    // 候选表里最宽的有界写法：生成的精度以它为上限。
    let widest = matching
        .iter()
        .filter_map(|choice| declared_number(choice, 0).map(|precision| (*choice, precision)))
        .max_by_key(|(_, precision)| *precision);
    if let Some((choice, max_precision)) = widest {
        if !shape.exponent {
            let scale = shape.scale;
            let precision = (shape.int_digits + shape.scale).max(1);
            if precision <= max_precision && scale <= max_precision {
                let widened = format!("{}({precision},{scale})", type_base(choice));
                if widened.len() <= TYPE_TEXT_LIMIT {
                    return exact(&widened);
                }
            }
        }
        return TypeChoice { type_name: choice.to_owned(), warning: type_note(InferredFamily::Decimal, shape, choice).or(Some(TOO_NARROW)) };
    }
    match types.type_choices().iter().find(|choice| types.numeric_type(&type_base(choice))) {
        Some(choice) => warned(choice, TOO_NARROW),
        None => warned(types.default_column_type(), NO_CANDIDATE),
    }
}

/// 整数列：优先方言自己的宽整数类型（主键 id 的类型），避免窄候选装不下文件里的值。
fn pick_integer(types: &dyn TypeRules, matching: &[&str], shape: ColumnShape) -> TypeChoice {
    let wide = types.id_column_type();
    if value_family(wide) == ValueFamily::Integer {
        // 64 位整数也只装得下 18 位十进制；超过就得在预览里提醒。
        return TypeChoice { type_name: wide.to_owned(), warning: type_note(InferredFamily::Integer, shape, wide) };
    }
    match matching.first() {
        Some(choice) if shape.int_digits <= 9 => exact(choice),
        Some(choice) => warned(choice, TOO_NARROW),
        None => warned(types.default_column_type(), NO_CANDIDATE),
    }
}

/// 按引擎的类型候选与文件实际宽度给出这一列的默认类型。
pub fn column_type_for(engine: &str, family: InferredFamily, shape: ColumnShape) -> TypeChoice {
    let types = types_named(engine);
    let wanted = wanted_family(family);
    let matching: Vec<&str> = types.type_choices().iter().copied().filter(|choice| value_family(choice) == wanted).collect();
    match family {
        InferredFamily::Text => return pick_text(types, &matching, shape),
        InferredFamily::Decimal => return pick_decimal(types, &matching, shape),
        InferredFamily::Integer => return pick_integer(types, &matching, shape),
        _ => {}
    }
    if let Some(choice) = matching.first() {
        return exact(choice);
    }
    if family == InferredFamily::Boolean {
        if let Some(choice) = types.type_choices().iter().find(|choice| types.flag_type(choice)) {
            return exact(choice);
        }
    }
    warned(types.default_column_type(), NO_CANDIDATE)
}

/// 推断出的建表草稿：每列的类型按引擎候选与文件宽度给出，装不下时带提示。
/// `family` 与 `shape` 留着：用户改选类型后要按它们重新评估提示。
pub fn create_columns(engine: &str, table: &ParsedTable) -> Vec<CreateColumn> {
    let shapes = column_shapes(table);
    infer_columns(table)
        .into_iter()
        .zip(shapes)
        .map(|(column, shape)| {
            let choice = column_type_for(engine, column.family, shape);
            CreateColumn {
                name: column.name.trim().to_owned(),
                type_name: choice.type_name,
                nullable: column.nullable,
                source: column.name.clone(),
                note: choice.warning,
                family: column.family,
                shape,
            }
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

/// 当月天数（按公历闰年规则）。
fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) => 29,
        2 => 28,
        _ => 0,
    }
}

/// `YYYY-MM-DD`，并且是日历上真实存在的日期（`2026-02-31` 不算）。
fn is_date(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    if parts.len() != 3 || parts[0].len() != 4 || parts[1].len() != 2 || parts[2].len() != 2 {
        return false;
    }
    if !parts.iter().all(|part| part.chars().all(|ch| ch.is_ascii_digit())) {
        return false;
    }
    let year = parts[0].parse::<u32>().unwrap_or(0);
    let month = parts[1].parse::<u32>().unwrap_or(0);
    let day = parts[2].parse::<u32>().unwrap_or(0);
    (1..=12).contains(&month) && day >= 1 && day <= days_in_month(year, month)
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
        assert!(is_date("2026-01-02") && is_date("2024-02-29"));
        assert!(!is_date("2026-1-2") && !is_date("2026-13-01") && !is_date("20260102"));
        assert!(!is_date("2026-02-31") && !is_date("2026-02-29") && !is_date("2026-04-31"), "日历上不存在的日期不算日期");
        assert!(is_timestamp("2026-01-02 03:04") && is_timestamp("2026-01-02T03:04:05"));
        assert!(!is_timestamp("2026-01-02") && !is_timestamp("2026-01-02 03") && !is_timestamp("2026-01-02 24:00"));
        assert!(!is_timestamp("2026-02-31 03:04"), "非法日期的时间戳也不算时间戳");
    }

    #[test]
    fn shapes_measure_the_widest_value_in_the_column() {
        let parsed = table(
            &["amount", "note"],
            &[&[Some("123456789.123456"), Some("甲")], &[Some("-1.5"), Some("一二三四五")], &[None, None]],
        );
        let shapes = column_shapes(&parsed);
        assert_eq!(shapes[0], ColumnShape { max_chars: 16, int_digits: 9, scale: 6, exponent: false });
        assert_eq!(shapes[1], ColumnShape { max_chars: 5, int_digits: 0, scale: 0, exponent: false });
        let exponent = column_shapes(&table(&["n"], &[&[Some("1e30")]]));
        assert!(exponent[0].exponent);
    }

    #[test]
    fn unusable_column_names_are_reported() {
        assert_eq!(column_name_problem(&table(&[], &[])), Some("export.create.noColumns"));
        assert_eq!(column_name_problem(&table(&["a", " "], &[])), Some("export.create.blankColumn"));
        assert_eq!(column_name_problem(&table(&["a", "A"], &[])), Some("export.create.duplicateColumn"));
        assert_eq!(column_name_problem(&table(&["a", "b"], &[])), None);
    }

    /// 默认类型必须装得下文件里的值：文本不截断、小数不四舍五入、整数不溢出；装不下时必须带提示。
    #[test]
    fn default_types_never_narrower_than_the_file() {
        let long = "x".repeat(1000);
        let parsed = table(
            &["amount", "note", "id"],
            &[&[Some("123456789.123456"), Some(long.as_str()), Some("123456789012345678")]],
        );
        let shapes = column_shapes(&parsed);
        for engine in crate::adapters::registry::ENGINES {
            let id = crate::adapters::adapter(engine).meta().id();
            let types = types_named(id);
            // 文本与小数：默认类型装得下，或者在草稿上带提示，二者必居其一。
            for (family, shape) in [(InferredFamily::Text, shapes[1]), (InferredFamily::Decimal, shapes[0])] {
                let choice = column_type_for(id, family, shape);
                let fits = type_note(family, shape, &choice.type_name).is_none();
                assert!(fits || choice.warning.is_some(), "{id} {family:?} 默认类型 {} 装不下 {shape:?} 且没有提示", choice.type_name);
            }
            // 整数：默认类型是方言自己的宽整数类型。
            let integer = column_type_for(id, InferredFamily::Integer, shapes[2]);
            assert_eq!(integer.type_name, types.id_column_type(), "{id}");
            assert_eq!(integer.warning, None, "{id} 的宽整数类型装得下 18 位");
        }
    }

    /// 中日韩长文本按字节估算：候选里最宽的只有 `text` 时不能既选它又不给提示。
    #[test]
    fn cjk_text_beyond_the_generic_text_capacity_gets_a_note() {
        let long = "甲".repeat(20_000);
        let parsed = table(&["note"], &[&[Some(long.as_str())]]);
        let columns = create_columns("mysql", &parsed);
        assert_eq!(columns[0].type_name, "text", "候选里最宽的文本类型就是 text：{:?}", columns[0]);
        assert_eq!(columns[0].note, Some(TOO_NARROW), "两万字符按 4 字节估已超过通用 text 上限，必须提示");
        // 短的中日韩文本不需要提示。
        let short = table(&["note"], &[&[Some("甲乙丙")]]);
        assert_eq!(create_columns("mysql", &short)[0].note, None);
    }

    /// 候选表里只有有界类型时，装不下的值要在草稿上带提示，而不是静默截断。
    #[test]
    fn a_column_wider_than_every_candidate_carries_a_note() {
        let long = "x".repeat(5000);
        let parsed = table(&["note"], &[&[Some(long.as_str())]]);
        let columns = create_columns("sqlserver", &parsed);
        assert_eq!(columns[0].note, Some(TOO_NARROW));
        // 小数位超过候选的精度：按文件实际位数重新生成，不四舍五入。
        let wide = table(&["amount"], &[&[Some("1.005")]]);
        let decimal = create_columns("mysql", &wide);
        assert_eq!(decimal[0].type_name, "decimal(4,3)", "{:?}", decimal[0]);
        assert_eq!(decimal[0].note, None);
        // 生成的精度不超过候选表里最宽的有界写法：超出时退回该最宽候选并提示。
        let huge = format!("{}.123456", "1".repeat(40));
        let overflow = create_columns("mysql", &table(&["amount"], &[&[Some(huge.as_str())]]));
        assert_eq!(overflow[0].type_name, "decimal(10,2)", "{:?}", overflow[0]);
        assert_eq!(overflow[0].note, Some(TOO_NARROW));
        // 带指数的值推不出宽度：没有无界候选时也要提示。
        let exponent = table(&["amount"], &[&[Some("1e30")]]);
        assert_eq!(create_columns("mysql", &exponent)[0].note, Some(TOO_NARROW));
    }

    /// 用户改选类型后重新评估提示：把 5000 字符的文本改回 varchar(255) 时提示要重新出现。
    #[test]
    fn re_picking_a_narrow_type_brings_the_note_back() {
        let long = "x".repeat(5000);
        let parsed = table(&["note"], &[&[Some(long.as_str())]]);
        let column = &create_columns("sqlserver", &parsed)[0];
        assert_eq!(column.note_for("varchar(255)"), Some(TOO_NARROW));
        assert_eq!(column.note_for("nvarchar(max)"), None);
    }
}
