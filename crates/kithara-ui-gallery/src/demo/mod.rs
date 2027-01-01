pub mod consts;
pub mod data;
mod endpoints;
mod pages;
pub mod quality;
pub mod reads;
mod static_reads;

pub use endpoints::registry;
pub use kithara_ui::registry::MapEndpoints;
pub(crate) use pages::menu::drawn_menu;
pub use reads::DemoReads;
#[cfg(feature = "mock")]
pub use static_reads::read as constant_read;
