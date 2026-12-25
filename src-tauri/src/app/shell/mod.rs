//! 应用外壳：布局、关闭守卫、六类菜单和 GPUI 视图。

mod chrome;
mod close;
mod conn_import;
mod context_bar;
mod conn_import_view;
mod conn_modal;
mod conn_page;
mod danger;
pub(crate) mod explorer;
pub(crate) mod jobs;
mod layers;
pub(crate) mod layout;
mod menus;
mod model;
pub(crate) mod nav;
mod overview;
mod search;
mod shortcuts;
mod side_host;
mod sidebar;
pub(crate) mod split;
pub(crate) mod transaction;
mod update;
mod view;

pub use close::{update_block_key, CloseFacts};
pub use model::{WorkItemKind, WorkbenchModel};
pub use split::PaneSide;
pub use view::Workbench;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod overview_tests;
#[cfg(test)]
mod ux_verification;
