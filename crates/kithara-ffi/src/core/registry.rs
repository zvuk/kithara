use std::collections::HashMap;

use kithara::{events::TrackId, platform::sync::Arc};

use crate::item::AudioPlayerItem;

/// Client identities retained through in-flight queue mutations.
#[derive(Default, derive_more::Deref, derive_more::DerefMut)]
pub(crate) struct ItemRegistry {
    #[deref]
    #[deref_mut]
    entries: HashMap<TrackId, Arc<AudioPlayerItem>>,
    pub(crate) pending: usize,
    pub(crate) revision: u64,
}
