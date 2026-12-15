//! SQLite 的查询执行：在连接池借出的连接上逐条执行，进度回调轮询取消标志，结果分块交给调用方。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures::TryStreamExt;
use sqlx::Column;
use sqlx::Row;
use sqlx::TypeInfo;
use sqlx::ValueRef;

use crate::adapters::exec::{looks_like_rows, to_hex};
use crate::error_info::{ErrorCategory, FailureSource};
use crate::query::exec::{chunk_rows, Failure, RowSink, StatementValue};

/// SQLite 扩展错误码的主码（低 8 位）。
fn sqlite_primary_code(code: &str) -> Option<i32> {
    code.trim().parse::<i32>().ok().map(|code| code & 0xff)
}

/// SQLite 服务器错误的共享类别：优先用结构化扩展码/错误种类；
/// 主码 1（通用错误）没有具体类别时，才按已核对的驱动消息做**文本回退**并明确标注 `inferred`。
fn sqlite_signal(db: &dyn sqlx::error::DatabaseError) -> (FailureSource, ErrorCategory, bool) {
    let code = db.code();
    sqlite_signal_parts(code.as_deref(), db.kind(), db.message())
}

fn sqlite_signal_parts(
    code: Option<&str>,
    kind: sqlx::error::ErrorKind,
    message: &str,
) -> (FailureSource, ErrorCategory, bool) {
    use sqlx::error::ErrorKind;
    use ErrorCategory::*;
    match kind {
        ErrorKind::UniqueViolation
        | ErrorKind::ForeignKeyViolation
        | ErrorKind::NotNullViolation
        | ErrorKind::CheckViolation
        | ErrorKind::ExclusionViolation => {
            return (FailureSource::Server, TypeOrConstraint, false);
        }
        _ => {}
    }
    match code.and_then(sqlite_primary_code) {
        // SQLITE_CONSTRAINT 家族。
        Some(19) => return (FailureSource::Server, TypeOrConstraint, false),
        // SQLITE_INTERRUPT：取消标志经进度回调中断了语句。
        Some(9) => return (FailureSource::Server, Cancelled, false),
        _ => {}
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("syntax error") {
        return (FailureSource::Server, Syntax, true);
    }
    if lower.contains("no such table") || lower.contains("no such view") || lower.contains("no such function") {
        return (FailureSource::Server, MissingObject, true);
    }
    if lower.contains("no such column") || lower.contains("has no column named") {
        return (FailureSource::Server, MissingColumn, true);
    }
    if lower.contains("constraint failed") {
        return (FailureSource::Server, TypeOrConstraint, true);
    }
    if lower.contains("readonly database") || lower.contains("read-only database") {
        return (FailureSource::Server, ReadOnly, true);
    }
    // 类别认不出时保留原文并返回 Unrecognized，不猜测。
    (FailureSource::Server, Unrecognized, false)
}

/// 驱动错误 → 结构化失败。SQLite 不提供语句内位置，因此位置恒为 None（不伪造）。
fn sqlx_failure(err: &sqlx::Error) -> Failure {
    let message = crate::error_text::chain(err);
    match err {
        sqlx::Error::Database(db) => {
            let (source, category, inferred) = sqlite_signal(db.as_ref());
            let failure = Failure::plain(message)
                .with_code(db.code().map(|code| code.into_owned()))
                .with_signal(source, category);
            if inferred { failure.inferred() } else { failure }
        }
        sqlx::Error::Io(_) | sqlx::Error::PoolClosed | sqlx::Error::PoolTimedOut | sqlx::Error::WorkerCrashed => {
            Failure::plain(message).with_signal(FailureSource::Transport, ErrorCategory::ConnectionLost)
        }
        _ => Failure::plain(message).with_signal(FailureSource::Transport, ErrorCategory::Unrecognized),
    }
}

/// 本地取消：没有服务器错误对象，来源是取消。
fn sqlite_cancelled() -> Failure {
    Failure::plain("已取消").with_signal(FailureSource::Cancelled, ErrorCategory::Cancelled)
}

pub(in crate::adapters) async fn sqlite_run(
    pool: &sqlx::SqlitePool,
    sql: &str,
    limit: usize,
    cancel: &Arc<AtomicBool>,
    sink: &dyn RowSink,
    index: usize,
) -> Result<StatementValue, Failure> {
    let mut conn = pool.acquire().await.map_err(|err| sqlx_failure(&err))?;
    let watched = Arc::clone(cancel);
    conn.lock_handle()
        .await
        .map_err(|err| sqlx_failure(&err))?
        .set_progress_handler(64, move || !watched.load(Ordering::SeqCst));
    let outcome = sqlite_dispatch(&mut conn, sql, limit, cancel, sink, index).await;
    if let Ok(mut handle) = conn.lock_handle().await {
        handle.remove_progress_handler();
    }
    outcome
}

async fn sqlite_dispatch(
    conn: &mut sqlx::SqliteConnection,
    sql: &str,
    limit: usize,
    cancel: &Arc<AtomicBool>,
    sink: &dyn RowSink,
    index: usize,
) -> Result<StatementValue, Failure> {
    // 读取上限已由 LiveDriver 改写过，这里发出去的就是实际语句。
    let safe = sqlx::AssertSqlSafe(sql);
    if looks_like_rows(sql) {
        let mut stream = sqlx::query(safe).fetch(&mut *conn);
        let mut columns = Vec::new();
        let mut column_types = Vec::new();
        let mut rows = Vec::new();
        let mut truncated = false;
        let mut pending: Option<sqlx::sqlite::SqliteRow> = None;
        let step = chunk_rows(limit);
        loop {
            if cancel.load(Ordering::SeqCst) {
                drop(stream);
                return Err(sqlite_cancelled());
            }
            let row = if let Some(row) = pending.take() {
                row
            } else {
                match stream.try_next().await.map_err(|err| sqlx_failure(&err))? {
                    Some(row) => row,
                    None => break,
                }
            };
            if columns.is_empty() {
                columns = row.columns().iter().map(|column| column.name().to_owned()).collect();
                column_types = sqlite_type_names(&row);
            }
            if rows.len() >= limit {
                truncated = true;
                break;
            }
            let width = columns.len();
            rows.push((0..width).map(|cell| sqlite_text(&row, cell)).collect());
            if rows.len() < limit && rows.len() % step == 0 {
                let peek = stream.try_next().await.map_err(|err| sqlx_failure(&err))?;
                let partial = StatementValue {
                    columns: columns.clone(),
                    column_types: column_types.clone(),
                    rows: std::mem::take(&mut rows),
                    truncated: false,
                    affected: None,
                };
                sink.publish(index, &partial).await;
                match peek {
                    None => {
                        drop(stream);
                        return Ok(partial);
                    }
                    Some(next) => {
                        sink.pause(cancel).await.map_err(Failure::plain)?;
                        rows = partial.rows;
                        pending = Some(next);
                    }
                }
            }
        }
        drop(stream);
        let value = StatementValue {
            columns,
            column_types,
            rows,
            truncated,
            affected: None,
        };
        sink.publish(index, &value).await;
        return Ok(value);
    }
    let done = sqlx::query(safe).execute(&mut *conn).await.map_err(|err| sqlx_failure(&err))?;
    let value = StatementValue {
        columns: Vec::new(),
        column_types: Vec::new(),
        rows: Vec::new(),
        truncated: false,
        affected: Some(done.rows_affected()),
    };
    sink.publish(index, &value).await;
    Ok(value)
}

fn sqlite_type_names(row: &sqlx::sqlite::SqliteRow) -> Vec<String> {
    row.columns()
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let declared = column.type_info().name();
            if declared.is_empty() || declared == "NULL" {
                sqlite_storage_name(row, index).unwrap_or_else(|| "类型未知".to_owned())
            } else {
                declared.to_owned()
            }
        })
        .collect()
}

fn sqlite_storage_name(row: &sqlx::sqlite::SqliteRow, index: usize) -> Option<String> {
    let raw = row.try_get_raw(index).ok()?;
    let name = raw.type_info().name().to_owned();
    drop(raw);
    if name.is_empty() || name == "NULL" { None } else { Some(name) }
}

fn sqlite_text(row: &sqlx::sqlite::SqliteRow, index: usize) -> Option<String> {
    let storage = {
        let raw = row.try_get_raw(index).ok()?;
        let name = raw.type_info().name().to_owned();
        drop(raw);
        name
    };
    match storage.as_str() {
        "NULL" => None,
        "INTEGER" | "INT4" | "BOOLEAN" => {
            if let Ok(value) = row.try_get::<Option<i64>, _>(index) {
                return value.map(|number| number.to_string());
            }
            row.try_get::<Option<String>, _>(index).ok().flatten()
        }
        // 浮点（含 avg()、带小数的表达式）：按 f64 读，不再落到文本解码而被当成 NULL。
        "REAL" | "FLOAT" | "DOUBLE" => {
            if let Ok(value) = row.try_get::<Option<f64>, _>(index) {
                return value.map(|number| number.to_string());
            }
            row.try_get::<Option<String>, _>(index).ok().flatten()
        }
        "BLOB" => row.try_get::<Option<Vec<u8>>, _>(index).ok().flatten().map(to_hex),
        _ => row
            .try_get::<Option<String>, _>(index)
            .ok()
            .flatten()
            // 声明类型与存储类不一致时（如 TEXT 列里存了数字），按实际值再读一次，不静默变成 NULL。
            .or_else(|| row.try_get_unchecked::<Option<String>, _>(index).ok().flatten()),
    }
}

#[cfg(test)]
mod sqlite_error_signal_tests {
    use super::*;
    use sqlx::error::ErrorKind;

    #[test]
    fn structured_codes_and_kinds_map_to_shared_categories() {
        let (source, category, inferred) =
            sqlite_signal_parts(Some("2067"), ErrorKind::UniqueViolation, "UNIQUE constraint failed");
        assert_eq!((source, category, inferred), (FailureSource::Server, ErrorCategory::TypeOrConstraint, false));
        let (_, category, inferred) = sqlite_signal_parts(Some("1299"), ErrorKind::Other, "NOT NULL constraint failed");
        assert_eq!((category, inferred), (ErrorCategory::TypeOrConstraint, false));
        let (_, category, inferred) = sqlite_signal_parts(Some("9"), ErrorKind::Other, "interrupted");
        assert_eq!((category, inferred), (ErrorCategory::Cancelled, false));
        let (_, category, inferred) = sqlite_signal_parts(Some("5"), ErrorKind::Other, "database is locked");
        assert_eq!((category, inferred), (ErrorCategory::Unrecognized, false), "未知码不猜");
    }

    #[test]
    fn generic_code_falls_back_to_marked_text_patterns() {
        let (_, category, inferred) = sqlite_signal_parts(Some("1"), ErrorKind::Other, "near \"selec\": syntax error");
        assert_eq!((category, inferred), (ErrorCategory::Syntax, true));
        let (_, category, inferred) = sqlite_signal_parts(Some("1"), ErrorKind::Other, "no such table: missing");
        assert_eq!((category, inferred), (ErrorCategory::MissingObject, true));
        let (_, category, inferred) = sqlite_signal_parts(Some("1"), ErrorKind::Other, "no such column: missing");
        assert_eq!((category, inferred), (ErrorCategory::MissingColumn, true));
        let (_, category, inferred) = sqlite_signal_parts(Some("1"), ErrorKind::Other, "attempt to write a readonly database");
        assert_eq!((category, inferred), (ErrorCategory::ReadOnly, true));
        let (_, category, inferred) = sqlite_signal_parts(Some("1"), ErrorKind::Other, "unknown database problem");
        assert_eq!((category, inferred), (ErrorCategory::Unrecognized, false));
    }
}
