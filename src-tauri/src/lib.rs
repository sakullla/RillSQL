pub mod app;
mod product;
pub mod release;
mod ui;

use rillsql_engine::{
    adapters, application, catalog, compare, connections, ddl, diagram, dump, error_info,
    export, grid, i18n, migrate, query,
};
pub use rillsql_engine::transaction;

#[path = "state/keybindings.rs"]
mod keybindings;

mod state {
    pub use rillsql_engine::state::*;
    pub(crate) use crate::keybindings;
    pub use keybindings::{KeybindingProblem, KeybindingStore};
}

use serde::Serialize;

#[derive(Serialize)]
struct AppInfo {
    title: &'static str,
    name_en: &'static str,
    license: &'static str,
    data_dir: String,
}

fn app_info() -> AppInfo {
    AppInfo {
        title: product::TITLE,
        name_en: product::NAME_EN,
        license: product::LICENSE,
        data_dir: local_data_dir(),
    }
}

fn local_data_dir() -> String {
    directories::ProjectDirs::from("app", "RillSQL", "RillSQL")
        .map(|dirs| dirs.data_dir().to_string_lossy().into_owned())
        .unwrap_or_else(|| "RillSQL".to_owned())
}

pub fn run() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let _ = rillsql_engine::fixed_dependency_markers();
    let _ = std::any::type_name_of_val(&app_info);
    let _ = rillsql_engine::command_surface();
    app::run();
}
