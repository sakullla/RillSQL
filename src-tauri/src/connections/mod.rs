//! 连接：保存、测试、打开和删除，TLS 校验名与 SSH 通道分开。

pub mod commands;
pub(crate) mod drivers;
pub mod error_codes;
pub mod export;
pub(crate) mod forward;
pub mod groups;
mod hostkey;
pub mod model;
pub(crate) mod route;
pub mod secrets;
mod service;
#[cfg(any(test, feature = "test-support"))]
#[path = "tests/fixtures.rs"]
mod fixtures;
pub mod stages;
pub mod store;
pub mod transaction;
pub mod vault;
pub(crate) mod verify;

pub(crate) use service::default_config_path;
pub use service::{report_failure_text, CancelTransport, CatalogSession, EphemeralRead, Service, SessionCondition, SessionHealth, SessionStatus};
pub use service::{ConnectionRecord, DeleteOutcome, OpenOutcome, SaveOutcome, ServiceError};

pub fn module_id() -> &'static str {
    let _linked = (
        std::any::type_name::<commands::ConnectionsState>(),
        std::any::type_name_of_val(&commands::ConnectionsState::new),
        std::any::type_name_of_val(&commands::connections_list),
        std::any::type_name_of_val(&commands::connections_save),
        std::any::type_name_of_val(&commands::connections_delete),
        std::any::type_name_of_val(&commands::connections_test),
        std::any::type_name_of_val(&commands::connections_open),
        std::any::type_name_of_val(&commands::connections_focus_database),
        std::any::type_name_of_val(&commands::connections_disconnect),
        std::any::type_name_of_val(&commands::connections_confirm_host_key),
        std::any::type_name_of_val(&commands::connections_forget_host_key),
        std::any::type_name_of_val(&commands::connections_export),
        std::any::type_name_of_val(&commands::connections_import_file),
        std::any::type_name_of_val(&commands::env_tags_list),
        std::any::type_name_of_val(&commands::env_tags_save),
        std::any::type_name_of_val(&commands::env_tags_delete),
    );
    "connections"
}

#[cfg(test)]
mod tests;
