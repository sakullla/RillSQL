//! 在已经打开的会话上预览并逐条执行结构变更。不新开数据库连接。

pub mod commands;
pub mod english;
pub mod exec;
pub(crate) mod introspect;
pub mod model;
pub mod naming;
pub mod plan;
pub mod sql;
pub mod templates;

pub use exec::Receipt;
pub use introspect::{load, load_partial};
pub(crate) use introspect::load_comments;
#[allow(unused_imports)]
pub use model::{Action, Column, ColumnDraft, DefaultMode, DefaultSpec, Engine as DdlEngine, ForeignKey, ForeignKeyDraft, IncomingForeignKey, Index, IndexColumn, IndexColumnDraft, IndexDraft, IndexKind, Plan, Request, SequenceState, Snapshot, StepStatus, TableOptions};
pub use plan::plan as preview_plan;
pub use plan::{fk_sql_for_display, index_sql_for_display, is_no_change, rebuilt_definition};

pub fn module_id() -> &'static str {
    let _linked = (
        std::any::type_name_of_val(&commands::ddl_describe),
        std::any::type_name_of_val(&commands::ddl_preview),
        std::any::type_name_of_val(&commands::ddl_execute),
        std::any::type_name_of_val(&plan::plan),
        std::any::type_name_of_val(&exec::preview),
        std::any::type_name_of_val(&exec::execute),
        std::any::type_name_of_val(&load),
        std::any::type_name_of_val(&load_partial),
    );
    "ddl"
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod view_replace_live_tests;
