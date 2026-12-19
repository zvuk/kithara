use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    error::UiDocError,
    ids::SourceUri,
    source::{base_dir, join_rel},
};

/// One picture a skin carries: where the file is, and the grid it is cut on.
///
/// The grid is explicit because sheets and single pictures use the same file
/// format. A single picture is a grid of one frame.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct SheetDoc {
    /// Where the picture is, relative to the skin that names it.
    pub source: String,
    pub columns: u32,
    pub rows: u32,
}

/// Every picture a skin carries, by the name a document asks for it by.
///
/// A document names pictures without embedding them, so this defines the names
/// it can use. Changing the skin swaps the pictures for the same document.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(transparent)]
pub struct PictureDoc {
    pub sheets: BTreeMap<String, SheetDoc>,
}

/// What a skin restates of another skin's pictures.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(transparent)]
pub struct PicturePatch {
    pub sheets: BTreeMap<String, SheetDoc>,
}

/// Rewrites every picture path to stand on its own, against the document that
/// named it.
///
/// A skin names pictures relative to itself, like its base skin. Stacked skins
/// come from different directories, so paths resolve beside their declaring
/// document. Stored paths are rooted for any later reader.
pub(crate) fn rebase_sources<'a>(
    sources: impl IntoIterator<Item = &'a mut String>,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    let dir = base_dir(Some(origin));
    for source in sources {
        if source.starts_with('/') {
            return Err(UiDocError::RootEscape {
                origin: origin.clone(),
                rel: source.clone(),
            });
        }
        *source = join_rel(dir, source).ok_or_else(|| UiDocError::RootEscape {
            origin: origin.clone(),
            rel: source.clone(),
        })?;
    }
    Ok(())
}

impl PictureDoc {
    /// Takes every picture the patch names, keeping the rest.
    ///
    /// A name restated by the patch replaces that picture. This lets one skin
    /// redraw another skin's spinner without listing unchanged pictures.
    pub(crate) fn patch(&mut self, patch: PicturePatch) {
        self.sheets.extend(patch.sheets);
    }

    /// Resolves every picture path against the document that named it.
    ///
    /// # Errors
    /// Returns [`UiDocError::RootEscape`] when a path leaves the source root.
    pub(crate) fn rebase(&mut self, origin: &SourceUri) -> Result<(), UiDocError> {
        rebase_sources(
            self.sheets.values_mut().map(|sheet| &mut sheet.source),
            origin,
        )
    }
}

impl PicturePatch {
    /// Resolves every picture path against the skin that restated it.
    ///
    /// # Errors
    /// Returns [`UiDocError::RootEscape`] when a path leaves the source root.
    pub(crate) fn rebase(&mut self, origin: &SourceUri) -> Result<(), UiDocError> {
        rebase_sources(
            self.sheets.values_mut().map(|sheet| &mut sheet.source),
            origin,
        )
    }
}
