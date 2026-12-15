//! PostgreSQL 的查询执行：simple_query 收行集（先 prepare 取列类型），错误位置按字符换算回用户语句。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::error_info::{ErrorCategory, FailureSource};
use crate::query::exec::{map_rewritten_char, reveal_rows, ErrorAt, Failure, RowSink, StatementValue};

/// PostgreSQL 的 position 从 1 开始、按字符计数。换成语句内从 0 开始的字符偏移；
/// 超出语句长度时落在语句末尾（执行时追加的 LIMIT 不在用户文本里）。
pub(crate) fn pg_error_char(position: u32, statement: &str) -> Option<usize> {
    if position == 0 {
        return None;
    }
    let count = statement.chars().count();
    Some(((position as usize) - 1).min(count))
}

/// 从 tokio-postgres 错误里取位置；只认原语句里的位置，内部生成语句的位置不对应用户文本。
fn pg_error_at(err: &tokio_postgres::Error, statement: &str) -> Option<ErrorAt> {
    match err.as_db_error()?.position()? {
        tokio_postgres::error::ErrorPosition::Original(position) => pg_error_char(*position, statement).map(ErrorAt::Char),
        tokio_postgres::error::ErrorPosition::Internal { .. } => None,
    }
}

/// SQLSTATE 到共享类别：只映射确定的事实；认不出时 Unrecognized，不做文本猜测。
fn pg_category(state: &str) -> ErrorCategory {
    match state {
        "42601" => ErrorCategory::Syntax,
        "42P01" | "42883" => ErrorCategory::MissingObject,
        "42703" => ErrorCategory::MissingColumn,
        "42501" => ErrorCategory::Permission,
        "25P02" | "40P01" => ErrorCategory::TransactionAborted,
        _ if state.starts_with("23") || state.starts_with("22") => ErrorCategory::TypeOrConstraint,
        _ if state.starts_with("28") => ErrorCategory::Authentication,
        _ if state.starts_with("08") => ErrorCategory::ConnectionLost,
        _ => ErrorCategory::Unrecognized,
    }
}

/// 服务器报错的来源信号：取消与语句超时共用 SQLSTATE 57014，只能靠服务器消息区分；
/// 其余按错误码/语句类别映射。
fn pg_signal(state: &str, message: &str) -> (FailureSource, ErrorCategory) {
    if state == "57014" {
        let lower = message.to_ascii_lowercase();
        if lower.contains("statement timeout") || lower.contains("lock timeout") {
            return (FailureSource::Timeout, ErrorCategory::Timeout);
        }
        return (FailureSource::Server, ErrorCategory::Cancelled);
    }
    (FailureSource::Server, pg_category(state))
}

/// sent 是实际发出的文本（可能加了行数上限），位置先在 sent 里换算，再映射回用户写的 statement。
fn pg_failure(err: &tokio_postgres::Error, sent: &str, statement: &str) -> Failure {
    let at = match pg_error_at(err, sent) {
        Some(ErrorAt::Char(offset)) => Some(ErrorAt::Char(map_rewritten_char(statement, sent, offset))),
        other => other,
    };
    if let Some(db) = err.as_db_error() {
        let code = pg_error_code(err).unwrap_or_default();
        let (source, category) = pg_signal(&code, db.message());
        // message / DETAIL / HINT 分开保存，不拼成一串；原始消息保持服务器原文。
        return Failure::plain(db.message().trim().to_owned())
            .with_position(at)
            .with_code(Some(code))
            .with_detail_hint(non_empty(db.detail()), non_empty(db.hint()))
            .with_signal(source, category);
    }
    // 没有服务器错误对象：传输/协议层失败。连接已关闭是确定的断线；其余不猜测。
    let category = if err.is_closed() { ErrorCategory::ConnectionLost } else { ErrorCategory::Unrecognized };
    Failure::plain(crate::error_text::chain(err))
        .with_position(at)
        .with_signal(FailureSource::Transport, category)
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value.map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned)
}

/// 服务器报错的 SQLSTATE（如 23505 唯一约束冲突）。tokio-postgres 的错误文本里不含它，
/// 只能从 DbError 取；连接层错误没有 SQLSTATE。
pub(crate) fn pg_error_code(err: &tokio_postgres::Error) -> Option<String> {
    err.code().map(|state| state.code().to_owned())
}

pub(in crate::adapters) async fn run_postgres_statements(client: &tokio_postgres::Client, statements: &[String]) -> Result<(), String> {
    for statement in statements {
        client.simple_query(statement).await.map_err(|err| crate::error_text::chain(&err))?;
    }
    Ok(())
}

pub(in crate::adapters) async fn postgres_current(client: &tokio_postgres::Client) -> Result<String, String> {
    let row = client.query_one("SELECT current_database()", &[]).await.map_err(|err| crate::error_text::chain(&err))?;
    row.try_get(0).map_err(|err| crate::error_text::chain(&err))
}

/// sent 是实际发出的文本（可能带上读取上限），sql 是用户写的那条：错误位置先在 sent 里换算，
/// 再映射回 sql，界面因此永远定位到草稿里自己的语句。
pub(in crate::adapters) async fn postgres_run(
    client: &tokio_postgres::Client,
    sent: &str,
    sql: &str,
    limit: usize,
    cancel: &Arc<AtomicBool>,
    sink: &dyn RowSink,
    index: usize,
) -> Result<StatementValue, Failure> {
    let prepared = match client.prepare(sent).await {
        Ok(statement) => {
            let columns = statement.columns().iter().map(|column| column.name().to_owned()).collect::<Vec<_>>();
            let types = statement.columns().iter().map(|column| column.type_().name().to_owned()).collect::<Vec<_>>();
            drop(statement);
            Some((columns, types))
        }
        Err(_) => None,
    };
    let messages = client.simple_query(sent).await.map_err(|err| pg_failure(&err, sent, sql))?;
    let mut columns = prepared.as_ref().map(|item| item.0.clone()).unwrap_or_default();
    let mut types = prepared.as_ref().map(|item| item.1.clone()).unwrap_or_default();
    let mut rows = Vec::new();
    let mut affected = None;
    let mut truncated = false;
    for message in messages {
        if cancel.load(Ordering::SeqCst) {
            return Err(Failure::from("已取消".to_owned()));
        }
        match message {
            tokio_postgres::SimpleQueryMessage::RowDescription(description) => {
                if columns.is_empty() {
                    columns = description.iter().map(|column| column.name().to_owned()).collect();
                }
            }
            tokio_postgres::SimpleQueryMessage::Row(row) => {
                if rows.len() >= limit {
                    truncated = true;
                    break;
                }
                let width = row.len();
                if columns.is_empty() {
                    columns = (0..width).map(|column| format!("col{}", column + 1)).collect();
                }
                if types.is_empty() {
                    types = vec!["类型未知".to_owned(); columns.len().max(width)];
                } else if types.len() < width {
                    types.resize(width, "类型未知".to_owned());
                }
                let cells = (0..width).map(|cell| row.get(cell).map(str::to_owned)).collect();
                rows.push(cells);
            }
            tokio_postgres::SimpleQueryMessage::CommandComplete(count) => affected = Some(count),
            _ => {}
        }
    }
    if columns.is_empty() {
        let value = StatementValue {
            columns,
            column_types: Vec::new(),
            rows,
            truncated: false,
            affected,
        };
        sink.publish(index, &value).await;
        return Ok(value);
    }
    if types.is_empty() {
        types = vec!["类型未知".to_owned(); columns.len()];
    }
    reveal_rows(sink, index, columns, types, rows, truncated, None, limit, cancel).await.map_err(Failure::from)
}

#[cfg(test)]
mod error_signal_tests {
    use super::*;

    #[test]
    fn sqlstates_map_to_shared_categories_without_guessing() {
        assert_eq!(pg_category("42601"), ErrorCategory::Syntax);
        assert_eq!(pg_category("42P01"), ErrorCategory::MissingObject);
        assert_eq!(pg_category("42703"), ErrorCategory::MissingColumn);
        assert_eq!(pg_category("23505"), ErrorCategory::TypeOrConstraint);
        assert_eq!(pg_category("22012"), ErrorCategory::TypeOrConstraint);
        assert_eq!(pg_category("42501"), ErrorCategory::Permission);
        assert_eq!(pg_category("28000"), ErrorCategory::Authentication);
        assert_eq!(pg_category("25P02"), ErrorCategory::TransactionAborted);
        assert_eq!(pg_category("08006"), ErrorCategory::ConnectionLost);
        assert_eq!(pg_category("XX000"), ErrorCategory::Unrecognized);
        assert_eq!(pg_category("99999"), ErrorCategory::Unrecognized);
    }

    #[test]
    fn cancel_and_statement_timeout_share_sqlstate_and_use_the_server_message() {
        let (source, category) = pg_signal("57014", "canceling statement due to statement timeout");
        assert_eq!((source, category), (FailureSource::Timeout, ErrorCategory::Timeout));
        let (source, category) = pg_signal("57014", "canceling statement due to user request");
        assert_eq!((source, category), (FailureSource::Server, ErrorCategory::Cancelled));
        // 非超时/取消的码不会因为消息里出现 timeout 字样就被改判。
        let (source, category) = pg_signal("42703", "column \"timeout\" does not exist");
        assert_eq!((source, category), (FailureSource::Server, ErrorCategory::MissingColumn));
    }

    #[test]
    fn position_only_uses_the_original_statement() {
        assert_eq!(pg_error_char(0, "SELECT 1"), None);
        assert_eq!(pg_error_char(1, "SELECT 1"), Some(0));
        assert_eq!(pg_error_char(99, "SELECT 1"), Some("SELECT 1".chars().count()));
    }
}
