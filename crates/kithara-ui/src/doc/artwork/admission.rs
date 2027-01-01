use std::collections::{BTreeMap, BTreeSet};

use kithara_platform::sync::Arc;
use thiserror::Error;

use super::{Assets, ControlArt};
use crate::{
    compile::CompiledUi,
    draw::{Caps, StopsError, SvgError, Unsupported},
    error::UiDocError,
    expand::ControlSite,
    ids::SourceUri,
    lottie::{ArtworkError, LottieError},
    module::{ArtRef, ArtState},
    render::SheetError,
    skin::SkinDoc,
    source::{SourceResolver, UiConfig},
};

/// The host that must replay every state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum ArtBackend {
    #[cfg_attr(any(feature = "iced", not(feature = "vello")), default)]
    Iced,
    #[cfg_attr(all(not(feature = "iced"), feature = "vello"), default)]
    Vello,
}

impl ArtBackend {
    pub(crate) const fn caps(self) -> Caps {
        match self {
            Self::Iced => Caps {
                radial_gradient: false,
                ..Caps::EVERYTHING
            },
            Self::Vello => Caps::EVERYTHING,
        }
    }
}

/// A failed control image, before the host installs the document.
#[derive(Debug, Error)]
#[error("{origin}: {path} {state:?} image {asset:?} on {backend:?}: {source}")]
#[non_exhaustive]
pub struct ArtError {
    pub origin: SourceUri,
    pub path: String,
    pub asset: ArtRef,
    pub state: ArtState,
    pub backend: ArtBackend,
    pub source: ArtFailure,
}

/// The first failed check for a control image.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ArtFailure {
    #[error("undeclared image")]
    Missing,
    #[error("frame {frame} outside a sheet of {count} frames")]
    Frame { frame: usize, count: usize },
    #[error("empty or duplicate segment key {key:?}")]
    Key { key: String },
    #[error("empty accessible label")]
    Label,
    #[error("invalid local hit region")]
    Region,
    #[error("cannot mix graphical and indexed items")]
    Mixed,
    #[error("asset exceeds the source or frame budget")]
    Limit,
    #[error(transparent)]
    Source(#[from] Box<UiDocError>),
    #[error(transparent)]
    Outline(#[from] SvgError),
    #[error(transparent)]
    Sheet(#[from] SheetError),
    #[error(transparent)]
    Artwork(#[from] ArtworkError),
    #[error(transparent)]
    FramePaint(#[from] LottieError),
    #[error(transparent)]
    Stops(#[from] StopsError),
    #[error(transparent)]
    Unsupported(#[from] Unsupported),
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct ArtLibrary {
    pub(crate) assets: Assets,
    pub(crate) controls: BTreeMap<String, Vec<Option<Arc<ControlArt>>>>,
}

impl CompiledUi {
    /// The admitted images and names if the path identifies one control.
    #[must_use]
    pub fn control_art(&self, path: &str) -> Option<&Arc<ControlArt>> {
        match self.art.controls.get(path)?.as_slice() {
            [Some(control)] => Some(control),
            _ => None,
        }
    }
}

impl ArtLibrary {
    pub(crate) fn animates(&self) -> bool {
        !self.assets.pictures.artworks.is_empty()
    }

    pub(crate) fn check(
        &mut self,
        site: ControlSite<'_>,
        origin: &SourceUri,
        skin: &SkinDoc,
        resolver: &dyn SourceResolver,
        config: &UiConfig,
    ) -> Result<Option<usize>, UiDocError> {
        let Some(control) = site.art else {
            let controls = self.controls.entry(site.path.to_owned()).or_default();
            let index = controls.len();
            controls.push(None);
            return Ok((index > 0).then_some(index));
        };
        let mut keys = BTreeSet::new();
        for item in &control.items {
            let error = |asset: &ArtRef, state, source| {
                UiDocError::ControlArt(Box::new(ArtError {
                    origin: origin.clone(),
                    path: site.path.to_owned(),
                    asset: asset.clone(),
                    state,
                    backend: config.art_backend,
                    source,
                }))
            };
            let invalid = |source| error(&item.art.normal, ArtState::Normal, source);
            if control.mixed {
                return Err(invalid(ArtFailure::Mixed));
            }
            if item.key.trim().is_empty() || !keys.insert(&item.key) {
                return Err(invalid(ArtFailure::Key {
                    key: item.key.clone(),
                }));
            }
            if item.label.trim().is_empty()
                || control
                    .active_label
                    .as_ref()
                    .is_some_and(|s| s.trim().is_empty())
            {
                return Err(invalid(ArtFailure::Label));
            }
            if item.hit.is_some_and(|hit| !hit.valid()) {
                return Err(invalid(ArtFailure::Region));
            }
            for (state, asset) in item.art.states() {
                self.assets
                    .admit(asset, skin, resolver, config)
                    .map_err(|source| error(asset, state, source))?;
            }
        }
        let controls = self.controls.entry(site.path.to_owned()).or_default();
        let index = controls.len();
        controls.push(Some(Arc::new(control.clone())));
        Ok(Some(index))
    }
}
