use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::palette::{ColorRole, parse_color};
use crate::{error::UiDocError, ids::SourceUri};

/// One value a skin writes for an extension it dresses.
///
/// The toolkit does not know what an extension draws or what these values mean.
/// It knows each value's kind, so it resolves each once and passes it typed.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[non_exhaustive]
pub enum SettingDoc {
    /// A colour of this skin's own, written the way the palette writes one.
    Color(String),
    /// A colour the palette already names, so an extension dressed in the
    /// accent follows whichever skin redefines the accent.
    Role(ColorRole),
    /// A plain number: a count, a radius, a proportion. What it counts is the
    /// extension's own business.
    Number(f32),
}

/// The settings one kind is dressed in, by name.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(transparent)]
pub struct KindDoc {
    pub settings: BTreeMap<String, SettingDoc>,
}

/// What a skin says about the extensions a document places, by kind.
///
/// An extension is external content, so skins cannot declare a dedicated
/// section like a fader has. Skins carry a table instead that the extension
/// reads by name. Base settings apply to every widget; extension overrides live
/// here.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(transparent)]
pub struct CustomDoc {
    pub kinds: BTreeMap<String, KindDoc>,
}

/// What one skin restates of another skin's dressing.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(transparent)]
pub struct CustomPatch {
    pub kinds: BTreeMap<String, KindDoc>,
}

impl CustomDoc {
    /// Takes every setting the patch restates, keeping the rest.
    ///
    /// Merges two levels deep. Restating one colour of one extension keeps that
    /// extension's other settings, as restating one palette role keeps the
    /// other roles.
    pub(crate) fn patch(&mut self, patch: CustomPatch) {
        for (kind, restated) in patch.kinds {
            self.kinds
                .entry(kind)
                .or_default()
                .settings
                .extend(restated.settings);
        }
    }

    /// Reads every colour written here, so a skin that misspells one is
    /// refused where it was written rather than where it is drawn.
    pub(crate) fn validate(&self, origin: &SourceUri) -> Result<(), UiDocError> {
        for kind in self.kinds.values() {
            for setting in kind.settings.values() {
                if let SettingDoc::Color(written) = setting {
                    parse_color(written, origin)?;
                }
            }
        }
        Ok(())
    }
}
