mod assignments;
mod index;
mod literals;

pub use assignments::crate_name_from_rel;
pub(crate) use index::build;
pub use index::{LiteralSite, StructInfo, WorkspaceStructIndex, build_index};
pub use literals::{full_literal_sites, unique_consumer};
