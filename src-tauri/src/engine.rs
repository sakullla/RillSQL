//! Database services and domain logic. This library has no windowing dependencies.
pub mod adapters;
pub mod application;
pub mod catalog;
pub mod compare;
pub mod connections;
pub mod ddl;
pub mod diagram;
pub mod dropped;
pub mod dump;
pub mod error_info;
pub mod error_text;
pub mod export;
pub mod grid;
pub mod migrate;
pub mod query;
pub mod state;
mod native_export;

pub use rillsql_i18n as i18n;
pub mod transaction {
    pub use rillsql_transaction::*;

    #[cfg(test)]
    mod live_tests;
}

#[cfg(test)]
fn test_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("tokio"))
}

#[cfg(test)]
const SOURCE_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

pub fn command_surface() -> usize {
    let linked = (
        std::any::type_name_of_val(&native_export::export_write_loaded),
        std::any::type_name_of_val(&dropped::read_dropped_preview),
        std::any::type_name_of_val(&connections::commands::connections_list),
        std::any::type_name_of_val(&connections::commands::connections_save),
        std::any::type_name_of_val(&connections::commands::connections_delete),
        std::any::type_name_of_val(&connections::commands::connections_test),
        std::any::type_name_of_val(&connections::commands::connections_open),
        std::any::type_name_of_val(&connections::commands::connections_focus_database),
        std::any::type_name_of_val(&connections::commands::connections_disconnect),
        std::any::type_name_of_val(&connections::commands::connections_confirm_host_key),
        std::any::type_name_of_val(&connections::commands::connections_forget_host_key),
        std::any::type_name_of_val(&connections::commands::connections_export),
        std::any::type_name_of_val(&connections::commands::connections_import_file),
        std::any::type_name_of_val(&connections::commands::env_tags_list),
        std::any::type_name_of_val(&connections::commands::env_tags_save),
        std::any::type_name_of_val(&connections::commands::env_tags_delete),
        std::any::type_name_of_val(&catalog::commands::catalog_sessions),
        std::any::type_name_of_val(&catalog::commands::catalog_refresh),
        std::any::type_name_of_val(&catalog::commands::catalog_page),
        std::any::type_name_of_val(&catalog::commands::catalog_definition),
        std::any::type_name_of_val(&compare::commands::compare_structure),
        std::any::type_name_of_val(&compare::commands::compare_data),
        std::any::type_name_of_val(&compare::commands::compare_cancel),
        std::any::type_name_of_val(&compare::commands::compare_schemas),
        std::any::type_name_of_val(&grid::commands::grid_describe),
        std::any::type_name_of_val(&grid::commands::grid_page),
        std::any::type_name_of_val(&grid::commands::grid_count),
        std::any::type_name_of_val(&grid::commands::grid_commit),
        std::any::type_name_of_val(&grid::commands::grid_export),
        std::any::type_name_of_val(&grid::commands::grid_export_cancel),
        std::any::type_name_of_val(&dump::commands::database_dump),
        std::any::type_name_of_val(&dump::commands::database_dump_cancel),
        std::any::type_name_of_val(&migrate::commands::migrate_data),
        std::any::type_name_of_val(&migrate::commands::migrate_cancel),
        std::any::type_name_of_val(&adapters::redis::commands::redis_scan_keys),
        std::any::type_name_of_val(&adapters::redis::commands::redis_read_key),
        std::any::type_name_of_val(&adapters::redis::commands::redis_set_ttl),
        std::any::type_name_of_val(&adapters::redis::commands::redis_delete_keys),
        std::any::type_name_of_val(&adapters::redis::commands::redis_rename_key),
        std::any::type_name_of_val(&adapters::redis::commands::redis_exec),
        std::any::type_name_of_val(&adapters::mongodb::commands::mongo_list_databases),
        std::any::type_name_of_val(&adapters::mongodb::commands::mongo_list_collections),
        std::any::type_name_of_val(&adapters::mongodb::commands::mongo_find_documents),
        std::any::type_name_of_val(&adapters::mongodb::commands::mongo_read_document),
        std::any::type_name_of_val(&adapters::mongodb::commands::mongo_replace_document),
        std::any::type_name_of_val(&adapters::mongodb::commands::mongo_insert_document),
        std::any::type_name_of_val(&adapters::mongodb::commands::mongo_delete_document),
        std::any::type_name_of_val(&ddl::commands::ddl_describe),
        std::any::type_name_of_val(&ddl::commands::ddl_preview),
        std::any::type_name_of_val(&ddl::commands::ddl_execute),
        std::any::type_name_of_val(&diagram::commands::diagram_read),
        std::any::type_name_of_val(&query::commands::query_start),
        std::any::type_name_of_val(&query::commands::query_poll),
        std::any::type_name_of_val(&query::commands::query_release),
        std::any::type_name_of_val(&query::commands::query_cancel),
        std::any::type_name_of_val(&query::commands::query_history),
        std::any::type_name_of_val(&query::commands::query_history_clear),
        std::any::type_name_of_val(&query::commands::query_history_delete),
        std::any::type_name_of_val(&query::commands::query_saved_list),
        std::any::type_name_of_val(&query::commands::query_saved_save),
        std::any::type_name_of_val(&query::commands::query_saved_rename),
        std::any::type_name_of_val(&query::commands::query_saved_delete),
    );
    std::mem::size_of_val(&linked)
}

#[derive(thiserror::Error, Debug)]
#[allow(dead_code)]
enum FixedDependencyError {
    #[error("占位错误，后续模块替换为真实失败")]
    Placeholder,
}

#[async_trait::async_trait]
#[allow(dead_code)]
trait FixedDependencyEntry: Send {
    async fn ready(&self) -> bool;
}

pub fn fixed_dependency_markers() -> usize {
    let markers: &[&str] = &[
        std::any::type_name::<sqlx::sqlite::SqliteConnectOptions>(),
        std::any::type_name::<tokio_postgres::Config>(),
        std::any::type_name::<tokio_postgres_rustls::MakeRustlsConnect>(),
        std::any::type_name::<mysql_async::Opts>(),
        std::any::type_name::<tiberius::Config>(),
        std::any::type_name::<tiberius::EncryptionLevel>(),
        std::any::type_name::<::redis::Client>(),
        std::any::type_name::<::redis::aio::MultiplexedConnection>(),
        std::any::type_name::<::mongodb::Client>(),
        std::any::type_name::<mongodb::options::ClientOptions>(),
        std::any::type_name::<tokio_util::compat::Compat<tokio::net::TcpStream>>(),
        std::any::type_name::<keyring::Entry>(),
        std::any::type_name::<russh::client::Config>(),
        std::any::type_name::<csv::Writer<Vec<u8>>>(),
        std::any::type_name::<chrono::DateTime<chrono::Utc>>(),
        std::any::type_name::<uuid::Uuid>(),
        std::any::type_name::<tracing::Level>(),
        std::any::type_name::<futures::future::Ready<()>>(),
        std::any::type_name::<FixedDependencyError>(),
        std::any::type_name::<&dyn FixedDependencyEntry>(),
        std::any::type_name::<tokio::runtime::Runtime>(),
        connections::module_id(),
        catalog::module_id(),
        query::module_id(),
        grid::module_id(),
        ddl::module_id(),
        diagram::module_id(),
        compare::module_id(),
        dump::module_id(),
        migrate::module_id(),
        adapters::redis::module_id(),
        adapters::mongodb::module_id(),
        transaction::module_id(),
    ];
    markers.len()
}
