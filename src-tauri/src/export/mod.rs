//! 导入、导出、全库导出和跨库迁移。工作簿编解码只在 xlsx 读写函数里初始化。

mod desk;
mod infer;
mod parse;
mod tasks;
mod write;
mod xlsx;

pub use desk::{
    commit_import_guarded, create_table_and_import, export_full, open_import, preview_create_table, watch_dump, watch_migrate, CancelPoint, CreateTablePlan,
    ImportEntry, ImportPreview, ImportReport,
};
#[cfg(test)]
pub use desk::export_loaded;
#[allow(unused_imports)]
pub use infer::{column_name_problem, column_type_for, create_columns, infer_columns, CreateColumn, InferredColumn, InferredFamily};
pub use parse::{suggest_mapping, TableField};
pub use parse::ParsedTable;
pub use tasks::{prefer_cancel, Phase, TaskLog, TaskView};
pub use write::{render, render_insert_for, LoadedExport, ExportControl};
#[allow(unused_imports)]
pub use xlsx::{read_xlsx, workbook_initializations, workbook_test_lock, write_xlsx, XlsxStream};

#[cfg(test)]
mod tests;
