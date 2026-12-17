//! What the preferences owner answers for one edit the window handed it.

use crate::document::preferences::Edit;

/// One answer, which the window folds back into what it shows.
pub(crate) struct Outcome {
    /// The document key the edit was for.
    pub(crate) key: &'static str,
    /// What the window asked the owner to write.
    pub(crate) edit: Edit,
    /// Why the owner refused, when it did.
    pub(crate) refused: Option<String>,
}
