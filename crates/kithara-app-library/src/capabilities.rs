/// Playlist mutations a source can confirm.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PlaylistOps {
    #[default]
    None,
    AddRemove,
    Reorder,
}

impl PlaylistOps {
    #[must_use]
    pub const fn can_modify(self) -> bool {
        !matches!(self, Self::None)
    }

    #[must_use]
    pub const fn can_reorder(self) -> bool {
        matches!(self, Self::Reorder)
    }
}

/// Independent entities from which a source can create radio.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RadioSeeds {
    pub track: bool,
    pub playlist: bool,
    pub search: bool,
    pub album: bool,
    pub artist: bool,
}

/// Declarative affordances, independent of provider identity.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SourceCapabilities {
    pub can_search: bool,
    pub has_account: bool,
    pub supports_quality: bool,
    pub offline_supported: bool,
    pub playlist_ops: PlaylistOps,
    pub radio_seeds: RadioSeeds,
}
