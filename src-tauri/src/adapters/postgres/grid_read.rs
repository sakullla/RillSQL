//! PostgreSQL 的表网格读写：描述表结构、读一页、计数、逐条执行、外键与流式导出。都在已打开的客户端上进行。

use futures::TryStreamExt;
use tokio_postgres::types::{FromSql, Kind, Type};

use crate::adapters::grid::{db_err, other_database, ExportSink};
use crate::connections::model::Engine;
use crate::grid::{push_foreign_key, Cell, Column, ForeignKey, TableSchema};

pub(in crate::adapters) async fn describe(client: &tokio_postgres::Client, database: &str, schema: &str, table: &str) -> Result<TableSchema, String> {
    ensure_postgres_database(client, database).await?;
    if schema.is_empty() {
        return Err("PostgreSQL 需要指定 schema（表所在的分组名），没有另开连接。".to_owned());
    }
    describe_postgres(client, schema, table).await
}

pub(in crate::adapters) async fn fetch_cells(client: &tokio_postgres::Client, sql: &str, width: usize) -> Result<Vec<Vec<Cell>>, String> {
    let rows = client.query(sql, &[]).await.map_err(db_err)?;
    rows.iter()
        .map(|row| (0..width).map(|index| pg_cell(row, index)).collect::<Result<Vec<_>, _>>())
        .collect()
}

pub(in crate::adapters) async fn fetch_count(client: &tokio_postgres::Client, sql: &str) -> Result<i64, String> {
    let row = client.query_one(sql, &[]).await.map_err(db_err)?;
    row.try_get(0).map_err(db_err)
}

pub(in crate::adapters) async fn execute(client: &tokio_postgres::Client, sql: &str) -> Result<u64, String> {
    client.execute(sql, &[]).await.map_err(db_err)
}

pub(in crate::adapters) async fn foreign_keys(client: &tokio_postgres::Client, database: &str, schema_name: &str, table: &str) -> Result<Vec<ForeignKey>, String> {
    ensure_postgres_database(client, database).await?;
    if schema_name.is_empty() {
        return Ok(Vec::new());
    }
    let rows = client
        .query(
            "SELECT c.conname AS name, a.attname AS column_name, fs.nspname AS ref_schema, ft.relname AS ref_table, af.attname AS ref_column \
             FROM pg_constraint c \
             JOIN pg_class t ON t.oid = c.conrelid \
             JOIN pg_namespace s ON s.oid = t.relnamespace \
             JOIN pg_class ft ON ft.oid = c.confrelid \
             JOIN pg_namespace fs ON fs.oid = ft.relnamespace \
             JOIN LATERAL unnest(c.conkey, c.confkey) WITH ORDINALITY AS k(attnum, fattnum, ord) ON true \
             JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = k.attnum \
             JOIN pg_attribute af ON af.attrelid = ft.oid AND af.attnum = k.fattnum \
             WHERE s.nspname = $1 AND t.relname = $2 AND c.contype = 'f' \
             ORDER BY c.conname, k.ord",
            &[&schema_name, &table],
        )
        .await
        .map_err(db_err)?;
    let mut list: Vec<ForeignKey> = Vec::new();
    for row in &rows {
        let name: String = row.get("name");
        let column: String = row.get("column_name");
        let ref_schema: String = row.get("ref_schema");
        let ref_table: String = row.get("ref_table");
        let ref_column: String = row.get("ref_column");
        push_foreign_key(&mut list, &name, &column, &ref_schema, &ref_table, &ref_column);
    }
    Ok(list)
}

/// 流式导出：列名已知时直接用，否则先 prepare 取列名；按 query_raw 逐行读。
pub(in crate::adapters) async fn stream(client: &tokio_postgres::Client, sql: &str, known_names: Option<Vec<String>>, sink: &mut dyn ExportSink) {
    let names = match known_names {
        Some(names) => names,
        None => {
            let statement = match client.prepare(sql).await {
                Ok(statement) => statement,
                Err(err) => return sink.fail(&crate::error_text::chain(&err)),
            };
            statement.columns().iter().map(|column| column.name().to_owned()).collect()
        }
    };
    let statement = match client.prepare(sql).await {
        Ok(statement) => statement,
        Err(err) => return sink.fail(&crate::error_text::chain(&err)),
    };
    if !sink.start(&names) {
        return;
    }
    let params: [&(dyn tokio_postgres::types::ToSql + Sync); 0] = [];
    let stream = match client.query_raw(&statement, params).await {
        Ok(stream) => stream,
        Err(err) => return sink.fail(&crate::error_text::chain(&err)),
    };
    futures::pin_mut!(stream);
    loop {
        if !sink.proceed() {
            return;
        }
        match stream.try_next().await {
            Ok(Some(row)) => {
                let cells = match (0..names.len()).map(|index| pg_cell(&row, index)).collect::<Result<Vec<_>, _>>() {
                    Ok(cells) => cells,
                    Err(message) => return sink.fail(&message),
                };
                if !sink.row(&cells) {
                    return;
                }
            }
            Ok(None) => return sink.finish(),
            Err(err) => return sink.fail(&crate::error_text::chain(&err)),
        }
    }
}

/// 一列的原始字节：任何类型都接受，NULL 记为 None。解码由调用方按 PostgreSQL 类型决定，
/// 这样用户原文语句（没有把列转成文本）里的数值、日期时间、uuid、json、数组也能导出。
struct PgRaw(Option<Vec<u8>>);

impl<'a> FromSql<'a> for PgRaw {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(PgRaw(Some(raw.to_vec())))
    }

    fn from_sql_null(_: &Type) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(PgRaw(None))
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

/// 一列解码失败的原因：没有可用解码器的类型，或解码过程本身出错。
enum PgTextError {
    Unsupported(Type),
    Failed(Type, String),
}

fn pg_cell(row: &tokio_postgres::Row, index: usize) -> Result<Cell, String> {
    // 调用方给的列数超过真实列数时不能直接下标越界：按读不到这一列处理。
    let Some(column) = row.columns().get(index) else {
        return Err(crate::i18n::fill(
            &crate::i18n::text(crate::i18n::interface_locale(), "export.sink.columnReadFailed"),
            &[("index", &index.to_string())],
        ));
    };
    let ty = column.type_().clone();
    let raw = row.try_get::<_, PgRaw>(index).map_err(|err| decode_failed_message(index, &ty, &err.to_string()))?;
    match raw.0 {
        None => Ok(Cell::Null),
        Some(bytes) => match pg_text(&ty, &bytes) {
            Ok(text) => Ok(Cell::Text(text)),
            Err(PgTextError::Unsupported(failing)) => Err(unsupported_type_message(index, &failing)),
            Err(PgTextError::Failed(failing, error)) => Err(decode_failed_message(index, &failing, &error)),
        },
    }
}

fn unsupported_type_message(index: usize, ty: &Type) -> String {
    crate::i18n::fill(
        &crate::i18n::text(crate::i18n::interface_locale(), "export.sink.unsupportedColumnType"),
        &[("index", &index.to_string()), ("type", &pg_type_label(ty))],
    )
}

fn decode_failed_message(index: usize, ty: &Type, error: &str) -> String {
    crate::i18n::fill(
        &crate::i18n::text(crate::i18n::interface_locale(), "export.sink.columnDecodeFailed"),
        &[("index", &index.to_string()), ("type", &pg_type_label(ty)), ("error", error)],
    )
}

/// 类型在消息里的名字：内置类型用 SQL 写法（integer[] 而不是 _int4），其余用线上名称。
fn pg_type_label(ty: &Type) -> String {
    let name = match *ty {
        Type::BOOL => "boolean",
        Type::INT2 => "smallint",
        Type::INT4 => "integer",
        Type::INT8 => "bigint",
        Type::FLOAT4 => "real",
        Type::FLOAT8 => "double precision",
        Type::NUMERIC => "numeric",
        Type::VARCHAR => "character varying",
        Type::BPCHAR => "character",
        Type::TEXT => "text",
        Type::NAME => "name",
        Type::BYTEA => "bytea",
        Type::DATE => "date",
        Type::TIME => "time without time zone",
        Type::TIMETZ => "time with time zone",
        Type::TIMESTAMP => "timestamp without time zone",
        Type::TIMESTAMPTZ => "timestamp with time zone",
        Type::UUID => "uuid",
        Type::JSON => "json",
        Type::JSONB => "jsonb",
        Type::INET => "inet",
        Type::CIDR => "cidr",
        _ => {
            return match ty.kind() {
                Kind::Array(member) => format!("{}[]", pg_type_label(member)),
                _ => ty.name().to_owned(),
            }
        }
    };
    name.to_owned()
}

fn decode<'a, T: FromSql<'a>>(ty: &Type, raw: &'a [u8]) -> Result<T, PgTextError> {
    T::from_sql(ty, raw).map_err(|err| PgTextError::Failed(ty.clone(), err.to_string()))
}

fn utf8_text(ty: &Type, raw: &[u8]) -> Result<String, PgTextError> {
    std::str::from_utf8(raw).map(|text| text.to_owned()).map_err(|err| PgTextError::Failed(ty.clone(), err.to_string()))
}

fn hex_text(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 按 PostgreSQL 类型把二进制值解成服务器文本协议下会看到的文本。
/// 没有可用解码器的类型（interval、范围、复合、自定义类型…）报出类型名而不是笼统的失败。
fn pg_text(ty: &Type, raw: &[u8]) -> Result<String, PgTextError> {
    match *ty {
        Type::BOOL => decode::<bool>(ty, raw).map(|value| if value { "t".to_owned() } else { "f".to_owned() }),
        Type::INT2 => decode::<i16>(ty, raw).map(|value| value.to_string()),
        Type::INT4 => decode::<i32>(ty, raw).map(|value| value.to_string()),
        Type::INT8 => decode::<i64>(ty, raw).map(|value| value.to_string()),
        Type::FLOAT4 => decode::<f32>(ty, raw).map(|value| pg_float_text(&format!("{value:e}"), 6)),
        Type::FLOAT8 => decode::<f64>(ty, raw).map(|value| pg_float_text(&format!("{value:e}"), 15)),
        // 查询窗口看到的是服务器文本形式的 bytea（\x…），这里按同一写法输出。
        Type::BYTEA => Ok(format!("\\x{}", hex_text(raw))),
        Type::NUMERIC => pg_numeric_text(ty, raw),
        Type::DATE => decode::<chrono::NaiveDate>(ty, raw).map(|value| value.to_string()),
        Type::TIME => decode::<chrono::NaiveTime>(ty, raw).map(|value| value.to_string()),
        Type::TIMESTAMP => decode::<chrono::NaiveDateTime>(ty, raw).map(|value| value.to_string()),
        Type::TIMESTAMPTZ => decode::<chrono::DateTime<chrono::Utc>>(ty, raw).map(pg_timestamptz_text),
        Type::UUID => decode::<uuid::Uuid>(ty, raw).map(|value| value.to_string()),
        Type::JSON => utf8_text(ty, raw),
        // jsonb 的二进制开头是格式版本字节，后面才是文本。
        Type::JSONB => raw.get(1..).ok_or_else(|| PgTextError::Failed(ty.clone(), "jsonb 缺少版本字节".to_owned())).and_then(|body| utf8_text(ty, body)),
        Type::INET | Type::CIDR => pg_inet_text(ty, raw),
        Type::VARCHAR | Type::BPCHAR | Type::TEXT | Type::NAME | Type::UNKNOWN => utf8_text(ty, raw),
        _ => match ty.kind() {
            Kind::Array(member) => pg_array_text(ty, member, raw),
            // 域类型按底层类型解码；枚举的二进制就是标签文本。
            Kind::Domain(inner) => pg_text(inner, raw),
            Kind::Enum(_) => utf8_text(ty, raw),
            _ => Err(PgTextError::Unsupported(ty.clone())),
        },
    }
}

/// timestamptz 的解码值固定是 UTC：按服务器的文本写法输出，偏移写 +00。
/// 会话时区不是 UTC 时，查询窗口按会话时区显示，这里与它不同（见结果里的说明）。
fn pg_timestamptz_text(value: chrono::DateTime<chrono::Utc>) -> String {
    format!("{}+00", value.format("%Y-%m-%d %H:%M:%S%.f"))
}

/// 按服务器的文本写法输出浮点数：最短可往返的数字，幂次小于 -4 或不小于 precision 时用指数形式（e+NN / e-NN），
/// 无穷与 NaN 写 Infinity / -Infinity / NaN。precision 是 float4 的 6 与 float8 的 15。
fn pg_float_text(exponential: &str, precision: i32) -> String {
    let (mantissa, exponent) = exponential.split_once('e').unwrap_or((exponential, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let (negative, mantissa) = match mantissa.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, mantissa),
    };
    let sign = if negative { "-" } else { "" };
    if mantissa == "inf" {
        return format!("{sign}Infinity");
    }
    if mantissa == "NaN" {
        return "NaN".to_owned();
    }
    let digits: String = mantissa.chars().filter(|ch| ch.is_ascii_digit()).collect();
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    if (-4..precision).contains(&exponent) {
        // 普通小数写法。
        let point = exponent + 1;
        if point > 0 {
            let point = point as usize;
            if digits.len() > point {
                return format!("{sign}{}.{}", &digits[..point], &digits[point..]);
            }
            return format!("{sign}{digits}{}", "0".repeat(point - digits.len()));
        }
        return format!("{sign}0.{}{digits}", "0".repeat((-point) as usize));
    }
    // 指数形式：幂次至少两位。
    let head = &digits[..1];
    let tail = &digits[1..];
    let mantissa = if tail.is_empty() { head.to_owned() } else { format!("{head}.{tail}") };
    format!("{sign}{mantissa}e{exponent:+03}")
}

/// numeric 的二进制：ndigits、weight、sign、dscale 各一个 int16，后面是 base-10000 的位。
fn pg_numeric_text(ty: &Type, raw: &[u8]) -> Result<String, PgTextError> {
    let fail = |what: &str| PgTextError::Failed(ty.clone(), what.to_owned());
    if raw.len() < 8 {
        return Err(fail("numeric 头部不完整"));
    }
    let word = |at: usize| i16::from_be_bytes([raw[at], raw[at + 1]]);
    let ndigits = word(0).max(0) as usize;
    let weight = word(2) as i32;
    let sign = u16::from_be_bytes([raw[4], raw[5]]);
    let dscale = word(6).max(0) as usize;
    if raw.len() < 8 + ndigits * 2 {
        return Err(fail("numeric 位数不完整"));
    }
    if sign == 0xC000 {
        return Ok("NaN".to_owned());
    }
    if sign == 0xD000 {
        return Ok("Infinity".to_owned());
    }
    if sign == 0xF000 {
        return Ok("-Infinity".to_owned());
    }
    let digit = |index: usize| word(8 + index * 2).max(0) as u32;
    let mut integer = String::new();
    if weight >= 0 {
        for index in 0..=weight as usize {
            let value = if index < ndigits { digit(index) } else { 0 };
            if index == 0 {
                integer.push_str(&value.to_string());
            } else {
                integer.push_str(&format!("{value:04}"));
            }
        }
    } else {
        integer.push('0');
    }
    // 小数部分按 base-10000 的组幂次从 -1 往下排：第 i 组的幂次是 weight - i，
    // 幂次还没到第一个有效位时（weight ≤ -2）先补 0000，不能从第一个有效位开始。
    let mut fraction = String::new();
    let mut power = -1i32;
    while fraction.len() < dscale {
        let index = weight - power;
        let value = if index >= 0 && (index as usize) < ndigits { digit(index as usize) } else { 0 };
        fraction.push_str(&format!("{value:04}"));
        power -= 1;
    }
    fraction.truncate(dscale);
    let mut text = String::new();
    if sign == 0x4000 {
        text.push('-');
    }
    text.push_str(&integer);
    if dscale > 0 {
        text.push('.');
        text.push_str(&fraction);
    }
    Ok(text)
}

/// inet / cidr 的二进制：地址族、掩码位数、是否 cidr、地址字节数，后面是地址。
fn pg_inet_text(ty: &Type, raw: &[u8]) -> Result<String, PgTextError> {
    let fail = |what: &str| PgTextError::Failed(ty.clone(), what.to_owned());
    if raw.len() < 4 {
        return Err(fail("inet 头部不完整"));
    }
    let family = raw[0];
    let bits = raw[1];
    let is_cidr = raw[2] != 0;
    let nbytes = raw[3] as usize;
    let address = raw.get(4..4 + nbytes).ok_or_else(|| fail("inet 地址不完整"))?;
    let (text, full) = match (family, nbytes) {
        (2, 4) => (std::net::Ipv4Addr::new(address[0], address[1], address[2], address[3]).to_string(), 32),
        (3, 16) => {
            let mut bytes = [0u8; 16];
            bytes.copy_from_slice(address);
            (std::net::Ipv6Addr::from(bytes).to_string(), 128)
        }
        _ => return Err(fail("inet 地址族不支持")),
    };
    if is_cidr || bits != full {
        Ok(format!("{text}/{bits}"))
    } else {
        Ok(text)
    }
}

/// 一维数组的二进制：维度、标志、元素类型，各维的长度与下界，然后是每个元素的长度与字节。
fn pg_array_text(array: &Type, member: &Type, raw: &[u8]) -> Result<String, PgTextError> {
    let fail = |what: &str| PgTextError::Failed(array.clone(), what.to_owned());
    if raw.len() < 12 {
        return Err(fail("数组头部不完整"));
    }
    let int = |at: usize| i32::from_be_bytes([raw[at], raw[at + 1], raw[at + 2], raw[at + 3]]);
    let ndim = int(0);
    if ndim == 0 {
        return Ok("{}".to_owned());
    }
    // 多维数组没有可用的解码器：报出数组类型（integer[]），不猜文本。
    if ndim != 1 {
        return Err(PgTextError::Unsupported(array.clone()));
    }
    let len = int(12).max(0) as usize;
    // 下界不是 1 时，服务器在花括号前写 [lbound:ubound]=。
    let lbound = int(16);
    let prefix = if lbound != 1 { format!("[{}:{}]=", lbound, lbound + len as i32 - 1) } else { String::new() };
    let mut at = 20;
    let mut parts = Vec::with_capacity(len);
    for _ in 0..len {
        if at + 4 > raw.len() {
            return Err(fail("数组元素不完整"));
        }
        let size = int(at);
        at += 4;
        if size < 0 {
            parts.push("NULL".to_owned());
            continue;
        }
        let size = size as usize;
        let bytes = raw.get(at..at + size).ok_or_else(|| fail("数组元素不完整"))?;
        at += size;
        parts.push(quote_array_element(&pg_text(member, bytes)?));
    }
    Ok(format!("{prefix}{{{}}}", parts.join(",")))
}

/// 数组元素的引号规则与服务器一致：空串、NULL、与 { } , " \ 或空白都会加引号。
fn quote_array_element(text: &str) -> String {
    let needs_quotes = text.is_empty()
        || text.eq_ignore_ascii_case("null")
        || text.chars().any(|ch| matches!(ch, '{' | '}' | ',' | '"' | '\\') || ch.is_whitespace());
    if !needs_quotes {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        if ch == '"' || ch == '\\' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

async fn ensure_postgres_database(client: &tokio_postgres::Client, database: &str) -> Result<(), String> {
    if database.is_empty() {
        return Ok(());
    }
    let row = client.query_one("SELECT current_database()", &[]).await.map_err(db_err)?;
    let current: Option<String> = row.try_get(0).map_err(db_err)?;
    let current = current.unwrap_or_default();
    if current != database {
        return Err(other_database(&current, database));
    }
    Ok(())
}

async fn describe_postgres(client: &tokio_postgres::Client, schema: &str, table: &str) -> Result<TableSchema, String> {
    let kind_rows = client
        .query(
            "SELECT c.relkind::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('r','p','v','m')",
            &[&schema, &table],
        )
        .await
        .map_err(db_err)?;
    let kind_text: String = kind_rows.first().ok_or_else(|| format!("找不到表或视图 {schema}.{table}"))?.get(0);
    let kind = if kind_text == "r" || kind_text == "p" { "table" } else { "view" };
    let columns_rows = client
        .query(
            "SELECT a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnotnull, a.attidentity::text, pg_get_expr(ad.adbin, ad.adrelid) FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum WHERE n.nspname = $1 AND c.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
            &[&schema, &table],
        )
        .await
        .map_err(db_err)?;
    let pk_rows = client
        .query(
            "SELECT a.attname FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid JOIN pg_namespace n ON n.oid = c.relnamespace JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = ANY (i.indkey) WHERE n.nspname = $1 AND c.relname = $2 AND i.indisprimary ORDER BY array_position(i.indkey, a.attnum)",
            &[&schema, &table],
        )
        .await
        .map_err(db_err)?;
    let pk = pk_rows.iter().map(|row| row.get::<_, String>(0)).collect::<Vec<_>>();
    let unique_rows = client
        .query(
            "SELECT i.indexrelid::text, a.attname FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid JOIN pg_namespace n ON n.oid = c.relnamespace JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = ANY (i.indkey) WHERE n.nspname = $1 AND c.relname = $2 AND i.indisunique AND NOT i.indisprimary AND i.indpred IS NULL AND i.indexprs IS NULL AND NOT (0 = ANY (i.indkey)) ORDER BY i.indexrelid, array_position(i.indkey, a.attnum)",
            &[&schema, &table],
        )
        .await
        .map_err(db_err)?;
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for row in &unique_rows {
        let id: String = row.get(0);
        let name: String = row.get(1);
        if let Some(group) = groups.iter_mut().find(|group| group.0 == id) {
            group.1.push(name);
        } else {
            groups.push((id, vec![name]));
        }
    }
    let key = if !pk.is_empty() { pk.clone() } else { groups.first().map(|group| group.1.clone()).unwrap_or_default() };
    // 生成列与枚举值各读一次：information_schema.columns.is_generated 在没有生成列的旧版本里恒为 NEVER，
    // 不需要按服务器版本分支；枚举值来自 pg_enum，按定义顺序。
    let generated_rows = client
        .query(
            "SELECT column_name::text FROM information_schema.columns WHERE table_schema = $1 AND table_name = $2 AND is_generated = 'ALWAYS'",
            &[&schema, &table],
        )
        .await
        .map_err(db_err)?;
    let generated_names = generated_rows.iter().map(|row| row.get::<_, String>(0)).collect::<Vec<_>>();
    let enum_rows = client
        .query(
            "SELECT a.attname, e.enumlabel::text FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace JOIN pg_enum e ON e.enumtypid = a.atttypid WHERE n.nspname = $1 AND c.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum, e.enumsortorder",
            &[&schema, &table],
        )
        .await
        .map_err(db_err)?;
    let mut columns = Vec::new();
    for row in &columns_rows {
        let name: String = row.get(0);
        let type_name: String = row.get(1);
        let not_null: bool = row.get(2);
        let identity: String = row.get(3);
        let default: Option<String> = row.get(4);
        let generated = generated_names.iter().any(|item| item == &name);
        let (auto, default) = column_traits(&identity, default.as_deref(), generated);
        let choices = enum_rows.iter().filter(|item| item.get::<_, String>(0) == name).map(|item| item.get::<_, String>(1)).collect();
        let primary = pk.iter().any(|item| item == &name);
        let unique = primary || groups.iter().any(|group| group.1.len() == 1 && group.1[0] == name);
        columns.push(Column { name, type_name, nullable: !not_null, primary, unique, auto, default, generated, choices });
    }
    Ok(TableSchema { engine: Engine::Postgres, schema: schema.to_owned(), name: table.to_owned(), kind, columns, key })
}

/// 网格列的自增与默认值（R7）：标识列和 nextval 默认是自增，不再另记默认值；生成列的表达式不是默认值；
/// 默认 NULL（含 `NULL::type`）与没有默认值一样记为 None。
pub(crate) fn column_traits(identity: &str, raw_default: Option<&str>, generated: bool) -> (bool, Option<String>) {
    let auto = identity == "a" || identity == "d" || raw_default.unwrap_or("").starts_with("nextval(");
    if auto || generated {
        return (auto, None);
    }
    let default = raw_default
        .filter(|raw| {
            !matches!(
                crate::ddl::sql::existing_default(Engine::Postgres, Some(raw)),
                crate::ddl::DefaultSpec::None | crate::ddl::DefaultSpec::Null
            )
        })
        .map(str::to_owned);
    (false, default)
}

#[cfg(test)]
mod column_trait_tests {
    use super::column_traits;

    #[test]
    fn describe_keeps_defaults_and_marks_identity_and_generated_columns() {
        assert_eq!(column_traits("", Some("CURRENT_TIMESTAMP"), false), (false, Some("CURRENT_TIMESTAMP".to_owned())));
        assert_eq!(column_traits("", Some("'active'::character varying"), false), (false, Some("'active'::character varying".to_owned())));
        assert_eq!(column_traits("", Some("nextval('orders_id_seq'::regclass)"), false), (true, None));
        assert_eq!(column_traits("a", None, false), (true, None));
        assert_eq!(column_traits("d", None, false), (true, None));
        assert_eq!(column_traits("", Some("NULL::text"), false), (false, None));
        assert_eq!(column_traits("", None, false), (false, None));
        // 生成列：pg_attrdef 里存的是生成表达式，不是默认值。
        assert_eq!(column_traits("", Some("(price * qty)"), true), (false, None));
    }
}

#[cfg(test)]
mod pg_text_tests {
    use super::*;

    fn from_hex(hex: &str) -> Vec<u8> {
        (0..hex.len() / 2).map(|index| u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).expect("十六进制")).collect()
    }

    fn text_of(ty: &Type, raw: &[u8]) -> String {
        match pg_text(ty, raw) {
            Ok(text) => text,
            Err(PgTextError::Unsupported(ty)) => panic!("{} 没有解码器", ty.name()),
            Err(PgTextError::Failed(ty, error)) => panic!("{} 解码失败：{error}", ty.name()),
        }
    }

    /// (numeric_send 十六进制, 服务器文本)：全部在 PostgreSQL 16 夹具上实测得到。
    const NUMERIC_CASES: &[(&str, &str)] = &[
        ("0001fffe0000000804d2", "0.00001234"),
        ("0001fffe000000051388", "0.00005"),
        ("0001fffd0000000903e8", "0.000000001"),
        ("0001fffe4000000804d2", "-0.00001234"),
        ("0000000000000000", "0"),
        ("0000000000000004", "0.0000"),
        ("000200000000000200801388", "128.50"),
        ("000200000000000100011388", "1.5"),
        ("00010001000000000001", "10000"),
        ("000500040000000004d2162e23340d801ed2", "12345678901234567890"),
        ("00010005000000000001", "100000000000000000000"),
        ("0001ffff000000011388", "0.5"),
        ("0001ffff0000000201f4", "0.05"),
        ("0001ffff000000030032", "0.005"),
        ("0001ffff000000040005", "0.0005"),
        ("0002000000000004000c0d48", "12.3400"),
        ("0002000000000004000108fc", "1.2300"),
        ("00000000c0000000", "NaN"),
        ("00000000d0000020", "Infinity"),
        ("00000000f0000020", "-Infinity"),
    ];

    const FLOAT8_CASES: &[(&str, &str)] = &[
        ("0000000000000000", "0"),
        ("8000000000000000", "-0"),
        ("3ff0000000000000", "1"),
        ("3ff8000000000000", "1.5"),
        ("4002000000000000", "2.25"),
        ("4008000000000000", "3"),
        ("3fb999999999999a", "0.1"),
        ("3fe0000000000000", "0.5"),
        ("3f847ae147ae147b", "0.01"),
        ("3f50624dd2f1a9fc", "0.001"),
        ("3f1f75104d551d69", "0.00012"),
        ("3f1a36e2eb1c432d", "0.0001"),
        ("3ee4f8b588e368f1", "1e-05"),
        ("3eb0c6f7a0b5ed8d", "1e-06"),
        ("3ddb7cdfd9d7bdbb", "1e-10"),
        ("01a56e1fc2f8f359", "1e-300"),
        ("4059000000000000", "100"),
        ("42a2309ce5400000", "10000000000000"),
        ("42d6bcc41e900000", "100000000000000"),
        ("42dc12218377de40", "123456789012345"),
        ("430c6bf526340000", "1e+15"),
        ("4341c37937e08000", "1e+16"),
        ("4376345785d8a000", "1e+17"),
        ("437b69b4ba630f35", "1.2345678901234568e+17"),
        ("444b1ae4d6e2ef50", "1e+21"),
        ("4480f0cf064dd592", "1e+22"),
        ("7e37e43c8800759c", "1e+300"),
        ("fe37e43c8800759c", "-1e+300"),
        ("7ff0000000000000", "Infinity"),
        ("fff0000000000000", "-Infinity"),
        ("7ff8000000000000", "NaN"),
    ];

    const FLOAT4_CASES: &[(&str, &str)] = &[
        ("00000000", "0"),
        ("80000000", "-0"),
        ("3fc00000", "1.5"),
        ("3f000000", "0.5"),
        ("3dcccccd", "0.1"),
        ("38d1b717", "0.0001"),
        ("3727c5ac", "1e-05"),
        ("358637bd", "1e-06"),
        ("47c34f80", "99999"),
        ("47c35000", "100000"),
        ("49742400", "1e+06"),
        ("4b189680", "1e+07"),
        ("4b800000", "1.6777216e+07"),
        ("7e967699", "1e+38"),
        ("7f800000", "Infinity"),
        ("7fc00000", "NaN"),
    ];

    #[test]
    fn numeric_matches_the_server_text_for_every_boundary() {
        for (hex, text) in NUMERIC_CASES {
            assert_eq!(text_of(&Type::NUMERIC, &from_hex(hex)), *text, "numeric_send {hex}");
        }
        // 服务器不会发出负零：'-0'::numeric 的 sign 为 0（已实测），
        // 手工构造的负零仍焹写出负号。
        let negative_zero = from_hex("0000000040000000");
        assert_eq!(text_of(&Type::NUMERIC, &negative_zero), "-0");
    }

    #[test]
    fn float8_matches_the_server_text() {
        for (hex, text) in FLOAT8_CASES {
            assert_eq!(text_of(&Type::FLOAT8, &from_hex(hex)), *text, "float8send {hex}");
        }
    }

    #[test]
    fn float4_matches_the_server_text() {
        for (hex, text) in FLOAT4_CASES {
            assert_eq!(text_of(&Type::FLOAT4, &from_hex(hex)), *text, "float4send {hex}");
        }
    }

    #[test]
    fn scalars_render_like_the_text_protocol() {
        assert_eq!(text_of(&Type::BOOL, &[1]), "t");
        assert_eq!(text_of(&Type::BOOL, &[0]), "f");
        assert_eq!(text_of(&Type::INT2, &7i16.to_be_bytes()), "7");
        assert_eq!(text_of(&Type::INT4, &(-3i32).to_be_bytes()), "-3");
        assert_eq!(text_of(&Type::INT8, &9_000_000_000i64.to_be_bytes()), "9000000000");
        assert_eq!(text_of(&Type::TEXT, "demo".as_bytes()), "demo");
        assert_eq!(text_of(&Type::BYTEA, &[0x41, 0x42]), "\\x4142");
    }

    #[test]
    fn json_and_jsonb_keep_the_server_text() {
        assert_eq!(text_of(&Type::JSON, b"{\"a\": 1}"), "{\"a\": 1}");
        let mut jsonb = vec![1u8];
        jsonb.extend_from_slice(b"{\"b\": 2}");
        assert_eq!(text_of(&Type::JSONB, &jsonb), "{\"b\": 2}");
    }

    #[test]
    fn uuid_date_time_and_timestamptz_render_like_the_server() {
        let bytes = [0x11u8; 16];
        assert_eq!(text_of(&Type::UUID, &bytes), uuid::Uuid::from_bytes(bytes).to_string());
        let micros = (chrono::NaiveDate::from_ymd_opt(2026, 1, 2).unwrap().and_hms_opt(3, 4, 5).unwrap() - chrono::NaiveDate::from_ymd_opt(2000, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap()).num_microseconds().unwrap();
        assert_eq!(text_of(&Type::TIMESTAMP, &micros.to_be_bytes()), "2026-01-02 03:04:05");
        assert_eq!(text_of(&Type::TIMESTAMPTZ, &micros.to_be_bytes()), "2026-01-02 03:04:05+00");
    }

    #[test]
    fn inet_and_cidr_render_like_the_server() {
        let mut ipv4 = vec![2u8, 32, 0, 4];
        ipv4.extend_from_slice(&[192, 168, 0, 1]);
        assert_eq!(text_of(&Type::INET, &ipv4), "192.168.0.1");
        let mut cidr = vec![2u8, 8, 1, 4];
        cidr.extend_from_slice(&[10, 0, 0, 0]);
        assert_eq!(text_of(&Type::CIDR, &cidr), "10.0.0.0/8");
    }

    #[test]
    fn arrays_quote_elements_and_write_non_one_lower_bounds() {
        // 服务器实测：'[2:3]={a,b}'::text[] 的 array_send。
        assert_eq!(text_of(&Type::TEXT_ARRAY, &from_hex("000000010000000000000019000000020000000200000001610000000162")), "[2:3]={a,b}");
        // 下界为 1 时不写前缀：'{1,2}'::int[] 的 array_send。
        assert_eq!(text_of(&Type::INT4_ARRAY, &from_hex("000000010000000000000017000000020000000100000004000000010000000400000002")), "{1,2}");
        assert_eq!(text_of(&Type::INT4_ARRAY, &from_hex("000000000000000000000017")), "{}");
        // 引号规则：空串、NULL、空白与引号都加引号。
        assert_eq!(text_of(&Type::TEXT_ARRAY, &from_hex("000000010000000000000019000000030000000100000003612062000000044e554c4c00000003782279")), "{\"a b\",\"NULL\",\"x\\\"y\"}");
        assert_eq!(quote_array_element(""), "\"\"");
        assert_eq!(quote_array_element("NULL"), "\"NULL\"");
    }

    #[test]
    fn unsupported_types_name_the_postgres_type() {
        let interval = Type::new("interval".to_owned(), 1186, Kind::Simple, "pg_catalog".to_owned());
        assert!(matches!(pg_text(&interval, &[0; 16]), Err(PgTextError::Unsupported(_))));
        let message = unsupported_type_message(3, &interval);
        assert!(message.contains("interval"), "{message}");
        assert!(message.contains('3'), "{message}");
        // 多维数组报数组类型（integer[]），不是元素类型。
        let mut raw = Vec::new();
        raw.extend_from_slice(&2i32.to_be_bytes());
        raw.extend_from_slice(&0i32.to_be_bytes());
        raw.extend_from_slice(&23i32.to_be_bytes());
        for _ in 0..2 {
            raw.extend_from_slice(&2i32.to_be_bytes());
            raw.extend_from_slice(&1i32.to_be_bytes());
        }
        for value in [1i32, 2, 3, 4] {
            raw.extend_from_slice(&4i32.to_be_bytes());
            raw.extend_from_slice(&value.to_be_bytes());
        }
        let Err(PgTextError::Unsupported(ty)) = pg_text(&Type::INT4_ARRAY, &raw) else {
            panic!("多维数组应该报不支持");
        };
        let message = unsupported_type_message(0, &ty);
        assert!(message.contains("integer[]"), "{message}");
        assert_eq!(pg_type_label(&Type::INT4), "integer");
        assert_eq!(pg_type_label(&Type::TIMESTAMPTZ), "timestamp with time zone");
    }
}
