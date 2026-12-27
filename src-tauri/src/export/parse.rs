//! CSV / JSON 导入解析。无引号空字段是空值，引号空字段是空字符串。

use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedTable {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
}

#[derive(Clone, Debug)]
pub struct TableField {
    pub name: String,
    pub nullable: bool,
    pub auto: bool,
}

pub fn parse_csv(text: &str, delimiter: char) -> Result<ParsedTable, String> {
    let mut table = parse_csv_fields(text, delimiter).into_iter();
    let header = table.next().filter(|row| !row.is_empty()).ok_or("文件不是可用的 CSV。")?;
    let mut columns = Vec::with_capacity(header.len());
    for field in header {
        let name = field.as_deref().unwrap_or("").trim();
        if name.is_empty() {
            return Err("CSV 缺少列名。".to_owned());
        }
        if columns.iter().any(|column: &String| column == name) {
            return Err(format!("CSV 列名重复：{name}"));
        }
        columns.push(name.to_owned());
    }
    // A quoted empty field is Some(""), so only wholly unquoted blank rows disappear.
    let rows = table
        .filter(|row| row.iter().any(Option::is_some))
        .map(|mut row| {
            row.resize(columns.len(), None);
            row
        })
        .collect();
    Ok(ParsedTable { columns, rows })
}

pub fn parse_json(text: &str) -> Result<ParsedTable, String> {
    let source = text.strip_prefix('\u{feff}').unwrap_or(text);
    const INVALID: &str = "JSON 必须是由对象组成的数组。";
    let items: Vec<serde_json::Value> = serde_json::from_str(source).map_err(|_| INVALID)?;
    let mut columns = Vec::new();
    let mut positions = HashMap::new();
    let mut rows = Vec::with_capacity(items.len());
    for item in items {
        let serde_json::Value::Object(object) = item else {
            return Err(INVALID.to_owned());
        };
        let mut cells = vec![None; columns.len()];
        for (key, value) in object {
            let index = *positions.entry(key).or_insert_with_key(|name| {
                columns.push(name.clone());
                cells.push(None);
                columns.len() - 1
            });
            cells[index] = json_cell(value)?;
        }
        rows.push(cells);
    }
    // A field can first occur in any row. Pad earlier rows once the schema is known.
    for row in &mut rows {
        row.resize(columns.len(), None);
    }
    Ok(ParsedTable { columns, rows })
}

pub fn suggest_mapping(fields: &[TableField], file_columns: &[String]) -> BTreeMap<String, String> {
    let mut mapping = BTreeMap::new();
    for field in fields {
        let exact = file_columns.iter().find(|name| *name == &field.name);
        let loose = file_columns.iter().find(|name| name.eq_ignore_ascii_case(&field.name));
        mapping.insert(field.name.clone(), exact.or(loose).cloned().unwrap_or_default());
    }
    mapping
}

pub fn required_gaps(fields: &[TableField], mapping: &BTreeMap<String, String>) -> Vec<String> {
    fields
        .iter()
        .filter(|field| !field.nullable && !field.auto && mapping.get(&field.name).is_none_or(String::is_empty))
        .map(|field| field.name.clone())
        .collect()
}

fn json_cell(value: serde_json::Value) -> Result<Option<String>, String> {
    match value {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(text) => Ok(Some(text)),
        serde_json::Value::Number(number) => Ok(Some(number.to_string())),
        serde_json::Value::Bool(flag) => Ok(Some(if flag { "true" } else { "false" }.to_owned())),
        _ => Err("JSON 字段只能是字符串、数字、布尔或空值。".to_owned()),
    }
}

fn parse_csv_fields(text: &str, delimiter: char) -> Vec<Vec<Option<String>>> {
    let source = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut saw_quote = false;
    let mut chars = source.chars().peekable();
    let push_field = |row: &mut Vec<Option<String>>, field: &mut String, saw_quote: &mut bool| {
        let value = if !*saw_quote && field.is_empty() { None } else { Some(std::mem::take(field)) };
        row.push(value);
        *saw_quote = false;
    };
    while let Some(char) = chars.next() {
        if quoted {
            if char == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                    continue;
                }
                quoted = false;
            } else {
                field.push(char);
            }
            continue;
        }
        if char == '"' {
            quoted = true;
            saw_quote = true;
            continue;
        }
        if char == delimiter {
            push_field(&mut row, &mut field, &mut saw_quote);
            continue;
        }
        if char == '\n' {
            if field.ends_with('\r') {
                field.pop();
            }
            push_field(&mut row, &mut field, &mut saw_quote);
            rows.push(std::mem::take(&mut row));
            continue;
        }
        field.push(char);
    }
    if !field.is_empty() || saw_quote || !row.is_empty() {
        if field.ends_with('\r') {
            field.pop();
        }
        push_field(&mut row, &mut field, &mut saw_quote);
        rows.push(row);
    }
    rows
}
