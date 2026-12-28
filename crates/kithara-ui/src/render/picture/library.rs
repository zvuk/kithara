use std::collections::BTreeMap;

use kithara_platform::sync::Arc;

use super::sprite::Sheet;
use crate::{
    doc::artwork::Vector, error::UiDocError, ids::SourceUri, lottie::Artwork, skin::SkinDoc,
    source::SourceResolver,
};

/// Only an immutable skin revision carries decoded pictures. A document copy
/// can change any source and must resolve its own pictures.
#[derive(Debug, Default)]
pub(crate) struct ResolvedPictures(pub(crate) Option<Arc<Pictures>>);

impl Clone for ResolvedPictures {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl PartialEq for ResolvedPictures {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// Every picture one skin carries, cut into frames and kept by the name a
/// document asks for it by.
///
/// Sheets cut once during skin resolution. Each frame gets its own
/// picture identity, so the rasteriser uploads once and animates by
/// lookup.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct Pictures {
    pub(crate) outlines: BTreeMap<String, (usize, Arc<Vector>)>,
    pub(crate) sheets: BTreeMap<String, (usize, Arc<Sheet>)>,
    pub(crate) artworks: BTreeMap<String, (usize, Arc<Artwork>)>,
}

impl std::fmt::Debug for Pictures {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Pictures")
            .field("outlines", &self.outlines.keys())
            .field("sheets", &self.sheets)
            .field("artworks", &self.artworks.keys())
            .finish()
    }
}

impl PartialEq for Pictures {
    fn eq(&self, other: &Self) -> bool {
        self.outlines == other.outlines
            && self.sheets == other.sheets
            && self.artworks.len() == other.artworks.len()
            && self.artworks.iter().all(|(name, (_, art))| {
                other
                    .artworks
                    .get(name)
                    .is_some_and(|(_, other)| Arc::ptr_eq(art, other))
            })
    }
}

impl Eq for Pictures {}

impl Pictures {
    pub(crate) fn artwork(&self, name: &str) -> Option<&Arc<Artwork>> {
        self.artworks.get(name).map(|(_, artwork)| artwork)
    }

    pub(crate) fn complete(
        mut self,
        document: &SkinDoc,
        origin: &SourceUri,
        resolver: &dyn SourceResolver,
    ) -> Result<Self, UiDocError> {
        for (name, icon) in &document.icons {
            if self.outlines.contains_key(name) {
                continue;
            }
            let loaded = resolver.load(None, &icon.source)?;
            let vector =
                Vector::try_new(&loaded.text, icon.paint).map_err(|error| UiDocError::Artwork {
                    origin: loaded.uri,
                    name: name.clone(),
                    reason: error.to_string(),
                })?;
            self.outlines
                .insert(name.clone(), (loaded.text.len(), Arc::new(vector)));
        }
        for (name, declared) in &document.pictures.sheets {
            if self.sheets.contains_key(name) {
                continue;
            }
            let loaded = resolver.bytes(None, &declared.source)?;
            let cut = Sheet::cut(name, &loaded.bytes, declared.columns, declared.rows).map_err(
                |source| UiDocError::Picture {
                    name: name.clone(),
                    origin: loaded.uri,
                    source: Box::new(source),
                },
            )?;
            self.sheets
                .insert(name.clone(), (loaded.bytes.len(), Arc::new(cut)));
        }
        if document.artworks.len() > 64 {
            return Err(UiDocError::Artwork {
                origin: origin.clone(),
                name: String::new(),
                reason: "more than 64 artworks".into(),
            });
        }
        for (name, source) in &document.artworks {
            if self.artworks.contains_key(name) {
                continue;
            }
            let loaded = resolver.bytes(None, source).map_err(|error| match error {
                UiDocError::NotFound { rel, .. } => UiDocError::NotFound {
                    origin: origin.clone(),
                    rel,
                },
                other => other,
            })?;
            let invalid = |reason: String| UiDocError::Artwork {
                origin: loaded.uri.clone(),
                name: name.clone(),
                reason,
            };
            let artwork =
                Artwork::parse(&loaded.bytes).map_err(|error| invalid(error.to_string()))?;
            self.artworks
                .insert(name.clone(), (loaded.bytes.len(), Arc::new(artwork)));
        }
        Ok(self)
    }

    /// Reads every picture the skin names and cuts it on the grid it declares.
    ///
    /// Missing pictures fail with an error instead of leaving empty slots.
    /// A skin that lacks a declared picture is broken.
    ///
    /// # Errors
    /// Returns [`UiDocError`] when a picture is missing, escapes the root, or
    /// does not cut into the frames the skin declares.
    pub(crate) fn load(
        document: &SkinDoc,
        origin: &SourceUri,
        resolver: &dyn SourceResolver,
    ) -> Result<Self, UiDocError> {
        Self::default().complete(document, origin, resolver)
    }

    /// The picture one name means, or nothing when this skin carries none by
    /// that name.
    #[must_use]
    pub fn sheet(&self, name: &str) -> Option<&Arc<Sheet>> {
        self.sheets.get(name).map(|(_, sheet)| sheet)
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{builtin, ids::SourceUri};

    #[kithara::test]
    fn a_skin_owns_its_artworks_and_clones_share_the_parsed_resource() {
        const PULSE: &[u8] =
            include_bytes!("../../../../kithara-ui-lottie/assets/lottie/pulse.json");

        let mut resolver = builtin::resolver();
        resolver.insert_bytes("party.json", PULSE);
        let mut document = builtin::skin_doc().clone();
        document.artworks = BTreeMap::from([("party".into(), "party.json".into())]);
        let origin = SourceUri("party.kskin.ron".into());
        let first = Pictures::load(&document, &origin, &resolver).unwrap();
        let clone = first.clone();
        assert!(Arc::ptr_eq(
            first.artwork("party").unwrap(),
            clone.artwork("party").unwrap()
        ));
        let second = Pictures::load(&document, &origin, &resolver).unwrap();
        assert!(!Arc::ptr_eq(
            first.artwork("party").unwrap(),
            second.artwork("party").unwrap()
        ));
        assert!(first.artwork("undeclared").is_none());
    }

    #[kithara::test]
    fn declared_malformed_and_oversized_artwork_is_a_load_error() {
        let mut resolver = builtin::resolver();
        let mut document = builtin::skin_doc().clone();
        document.artworks = BTreeMap::from([("party".into(), "party.json".into())]);
        let origin = SourceUri("party.kskin.ron".into());
        resolver.insert_bytes("party.json", b"not-json");
        assert!(matches!(
            Pictures::load(&document, &origin, &resolver),
            Err(UiDocError::Artwork { .. })
        ));
        resolver.insert_bytes("party.json", &vec![b' '; 128 * 1024 + 1]);
        assert!(matches!(
            Pictures::load(&document, &origin, &resolver),
            Err(UiDocError::Artwork { .. })
        ));
    }
}
