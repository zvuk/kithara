//! Lazy owned facts shared across checks; syntax trees stay on the asking thread.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

use anyhow::{Result, anyhow};
use glob::Pattern;
use kithara_devtools_context::common::scope::Scope;

use crate::{
    CheckContext,
    declaration_index::DeclarationIndex,
    struct_index::{WorkspaceStructIndex, build},
};

type StructQuery = (Scope, Vec<String>);

/// Per-run indexes. Scope and exemptions are part of a struct query's identity.
#[derive(Default)]
pub struct SharedIndexes {
    declarations: OnceLock<Result<DeclarationIndex>>,
    structs: Mutex<HashMap<StructQuery, Arc<WorkspaceStructIndex>>>,
}

impl SharedIndexes {
    /// Resolve declarations from the same source generations used by checks.
    ///
    /// # Errors
    /// Returns an error when the workspace declaration graph cannot be read.
    pub fn declarations<C>(&self, ctx: &CheckContext<'_, C>) -> Result<&DeclarationIndex> {
        self.declarations
            .get_or_init(|| DeclarationIndex::build(ctx))
            .as_ref()
            .map_err(|error| anyhow!("{error:#}"))
    }

    /// Reuse struct facts only for the same scope and exemption policy.
    ///
    /// # Errors
    /// Returns a declaration, scan or poisoned-lock error.
    pub fn structs<C>(
        &self,
        ctx: &CheckContext<'_, C>,
        exemptions: &[Pattern],
    ) -> Result<Arc<WorkspaceStructIndex>> {
        let key = (
            ctx.scope.clone(),
            exemptions
                .iter()
                .map(|pattern| pattern.as_str().to_owned())
                .collect(),
        );
        let mut indexes = self
            .structs
            .lock()
            .map_err(|error| anyhow!("struct index lock: {error}"))?;
        if let Some(index) = indexes.get(&key) {
            return Ok(Arc::clone(index));
        }
        let index = Arc::new(build(ctx, exemptions)?);
        indexes.insert(key, Arc::clone(&index));
        drop(indexes);
        Ok(index)
    }
}
