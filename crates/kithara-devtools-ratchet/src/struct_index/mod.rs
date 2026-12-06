mod assignments;
mod index;
mod literals;

pub use assignments::crate_name_from_rel;
pub(crate) use index::build;
pub use index::{LiteralSite, StructInfo, WorkspaceStructIndex};
pub use literals::{full_literal_sites, unique_consumer};

/// Shared struct facts for a selected scope and exemption policy.
///
/// # Errors
/// Returns a declaration or source scan error.
pub fn build_index<C>(
    ctx: &crate::CheckContext<'_, C>,
    exemptions: &[glob::Pattern],
) -> anyhow::Result<std::sync::Arc<WorkspaceStructIndex>> {
    ctx.indexes.structs(ctx, exemptions)
}
