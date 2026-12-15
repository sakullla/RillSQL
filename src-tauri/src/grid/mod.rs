//! 表数据浏览、逐条提交和 CSV 导出。正式路径使用已经打开的连接会话。

use crate::error_info::{ErrorCategory, ErrorInfo, FailureSource, WriteOutcome};

pub mod commands;
mod export;
mod live;
mod sql;
mod store;

pub(crate) use live::{
    assemble_foreign_keys, commit_with_preview as commit_mutations_with_preview, describe, fetch_cells, foreign_keys, insert_line, plan_count, plan_page, push_foreign_key, read_full_cell,
    request_cancel as request_grid_export_cancel, run_count, run_export, run_page, ExportMode, ExportSpec, ForeignKey, Mutation, MutationKind, LivePage,
};
pub(crate) use sql::{
    compile_where, decimal_text, delete_sql, gate_filter_expression, insert_sql, integer_text, looks_like_preview, preview_envelope, qualified_name, quote_ident, reject_literal,
    reject_literal_with, select_list, sql_cell, update_sql, value_family, PreviewValue, ValueFamily, DEFAULT_PREVIEW_BYTES,
};
pub(crate) use store::{refresh_located, Cell, Column, Engine, Filter, FilterOp, Sort, TableSchema};

/// 本地校验/参数拒绝产生的失败诊断：没有发送 SQL，不伪造服务器原文。
pub(crate) fn local_failure_info(sql: &str) -> ErrorInfo {
    failure_info(sql, String::new(), FailureSource::LocalValidation, ErrorCategory::Unrecognized, WriteOutcome::NotSent)
}

/// 数据库执行失败产生的诊断。网格执行通道目前只回传驱动/服务器原文：
/// - 能由共享文本回退确认的断连/语句超时按共享规则标注为推断（写入语句为未知）；
/// - 明确识别为服务器拒绝的原文归为服务器拒绝，即使其中带 timeout 也不当作断连；
/// - 其余无法确认来源的文本保持 `Unknown`：可能写入的语句仍是写入未知，
///   不能把“没认出来”强改成已拒绝/未写入。
pub(crate) fn database_failure_info(sql: &str, message: &str) -> ErrorInfo {
    let (_, mut info) = crate::query::exec::classify_failure_with(
        "",
        sql,
        &crate::query::exec::Failure::plain(message),
        false,
    );
    if is_explicit_server_rejection(message) {
        info.source = FailureSource::Server;
        info.category = ErrorCategory::Unrecognized;
        info.write_outcome = crate::error_info::write_outcome(info.effect, info.source);
        info.inferred = true;
    }
    info
}

/// 文本能明确确认是服务器拒绝了语句（约束、锁等待超时、死锁等）。
/// 不在这里猜传输中断：没认出来的错误保持 `Unknown`，按保守写入未知处理。
fn is_explicit_server_rejection(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        // PostgreSQL `lock_timeout` 与 MySQL `innodb_lock_wait_timeout`：服务器确认拒绝，不是连接中断。
        "lock timeout",
        "lock wait timeout",
        "deadlock",
        // 约束与唯一冲突（SQLite / PostgreSQL / MySQL / SQL Server 常见原文）。
        "unique constraint",
        "duplicate entry",
        "duplicate key",
        "constraint failed",
        "constraint violation",
        "not-null constraint",
        "not null constraint",
        "check constraint",
        "foreign key constraint",
        // 权限、语法与对象不存在的明确服务器拒绝。
        "permission denied",
        "access denied",
        "authentication failed",
        "syntax error",
        "no such table",
        "no such column",
        "readonly database",
        "read-only",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// 语句已经发出，但驱动报告的影响行数与单行变更不符（例如更新/删除命中多行）。
/// 具体影响了哪些行无法确认，因此写入结果按未知处理，禁止盲目重试。
pub(crate) fn unknown_write_failure_info(sql: &str) -> ErrorInfo {
    failure_info(sql, String::new(), FailureSource::Unknown, ErrorCategory::Unrecognized, WriteOutcome::Unknown)
}

/// 语句已经执行完，但服务器明确回报没有写入任何行（例如 INSERT 影响 0 行）。
/// 这是最终的“未写入”结果，不是未知写入；本地说明放在 Failed.message，不伪造服务器原文。
pub(crate) fn no_effect_failure_info(sql: &str) -> ErrorInfo {
    failure_info(sql, String::new(), FailureSource::Server, ErrorCategory::Unrecognized, WriteOutcome::Rejected)
}

fn failure_info(sql: &str, raw_message: String, source: FailureSource, category: ErrorCategory, write_outcome: WriteOutcome) -> ErrorInfo {
    ErrorInfo {
        source,
        category,
        raw_message,
        code: None,
        detail: None,
        hint: None,
        position: None,
        write_outcome,
        effect: crate::query::split::statement_effect("", sql),
        statement: None,
        result_set: None,
        sent_sql: None,
        inferred: false,
    }
}

/// 用现有定位规则判断结果行。调用方只提供列名和单元格，不复制主键比较。
pub(crate) fn locate_sheet<'a>(schema: &TableSchema, columns: &[String], rows: impl IntoIterator<Item = &'a Vec<Option<String>>>) -> Vec<LocatedSheetRow> {
    // 同名列沿用原来的最后一列取值规则；定位只需要唯一键，不能复制正文/BLOB。
    let keys: Vec<_> = schema.key.iter().map(|name| (name, columns.iter().enumerate().filter_map(|(index, column)| (column == name).then_some(index)).collect::<Vec<_>>())).collect();
    let mut stored = rows
        .into_iter()
        .enumerate()
        .map(|(index, values)| {
            let mut cells = std::collections::BTreeMap::new();
            for (name, indices) in &keys {
                let Some(value) = indices.iter().rev().find_map(|index| values.get(*index)) else { continue };
                let cell = match value {
                    Some(text) => Cell::Text(text.clone()),
                    None => Cell::Null,
                };
                cells.insert((*name).clone(), cell);
            }
            store::Row { id: index.to_string(), cells, locator: None, located: false }
        })
        .collect::<Vec<_>>();
    refresh_located(schema, &mut stored);
    stored
        .into_iter()
        .map(|row| LocatedSheetRow {
            located: row.located,
            locator: row
                .locator
                .map(|locator| locator.columns.into_iter().zip(locator.values).map(|(name, cell)| (name, cell_text(cell))).collect())
                .unwrap_or_default(),
        })
        .collect()
}

fn cell_text(cell: Cell) -> Option<String> {
    match cell {
        Cell::Null => None,
        Cell::Text(text) => Some(text),
    }
}

pub(crate) struct LocatedSheetRow {
    pub located: bool,
    pub locator: Vec<(String, Option<String>)>,
}

pub fn module_id() -> &'static str {
    let _linked = (
        std::any::type_name::<export::ExportPlan>(),
        std::any::type_name::<store::TableStore>(),
        std::any::type_name_of_val(&sql::select_export_gate),
        std::any::type_name_of_val(&store::query_page),
        std::any::type_name_of_val(&store::commit_changes),
        std::any::type_name_of_val(&export::plan_export),
        std::any::type_name_of_val(&export::touch_api),
        std::any::type_name_of_val(&export::start_export),
        std::any::type_name_of_val(&commands::grid_page),
        std::any::type_name_of_val(&live::describe),
        std::any::type_name_of_val(&store::touch_api),
    );
    let _ = store::touch_api();
    let _ = export::touch_api();
    "grid"
}

#[cfg(test)]
mod filter_tests;
#[cfg(test)]
mod tests;
