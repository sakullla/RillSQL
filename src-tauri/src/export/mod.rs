//! 导入、导出、全库导出和跨库迁移。工作簿编解码只在 xlsx 读写函数里初始化。

use std::path::Path;

mod desk;
mod infer;
use rillsql_formats::{parse, xlsx};
mod tasks;
mod write;

pub use desk::{
    commit_import_guarded, create_table_and_import, export_full, open_import, preview_create_table, watch_dump, watch_migrate, CancelPoint, CreateTablePlan,
    ImportEntry, ImportPreview, ImportReport,
};
#[cfg(any(test, feature = "test-support"))]
pub use desk::export_loaded;
pub use infer::{column_name_problem, create_columns, CreateColumn};
pub use parse::{suggest_mapping, TableField};
pub use parse::ParsedTable;
pub use tasks::{prefer_cancel, Phase, TaskLog, TaskView};
pub use write::{render, render_insert_for, LoadedExport, ExportControl};
#[allow(unused_imports)]
pub use xlsx::{read_xlsx, workbook_initializations, workbook_test_lock, write_xlsx, XlsxStream};

/// 仅用于界面文案。文件操作和任务记录保留原路径，避免影响 Windows 长路径和网络共享。
pub fn display_path(path: impl AsRef<Path>) -> String {
    let path = path.as_ref().to_string_lossy();
    #[cfg(windows)]
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        if let Some(share) = rest.strip_prefix(r"UNC\") {
            return format!(r"\\{share}");
        }
        if matches!(rest.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic()) {
            return rest.to_owned();
        }
    }
    path.into_owned()
}

pub(crate) fn export_summary(rows: u64, target: &Path, partial: bool) -> String {
    let key = if partial { "export.file.partial" } else { "export.file.done" };
    let summary = crate::i18n::text(crate::i18n::interface_locale(), key);
    crate::i18n::fill(&summary, &[("n", &rows.to_string()), ("path", &display_path(target))])
}

#[cfg(test)]
mod tests;
