use serde::Deserialize;

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, serde::Serialize)]
#[serde(transparent)]
pub(crate) struct TrackId(pub(crate) String);

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, serde::Serialize)]
#[serde(transparent)]
pub(crate) struct PlaylistId(pub(crate) String);

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, serde::Serialize)]
#[serde(transparent)]
pub(crate) struct ArtistId(pub(crate) String);

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, serde::Serialize)]
#[serde(transparent)]
pub(crate) struct ReleaseId(pub(crate) String);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub(crate) struct Artist {
    pub(crate) title: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Track {
    pub(crate) id: TrackId,
    pub(crate) title: String,
    pub(crate) duration: u64,
    pub(crate) artists: Vec<Artist>,
    release: Option<Release>,
    pub(crate) collection_item_data: Option<CollectionItemData>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
struct Release {
    title: Option<String>,
    image: Option<ReleaseImage>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
struct ReleaseImage {
    src: Option<String>,
}

impl Track {
    #[must_use]
    pub(crate) fn album(&self) -> Option<&str> {
        self.release.as_ref()?.title.as_deref()
    }

    #[must_use]
    pub(crate) fn artwork(&self) -> Option<&str> {
        self.release.as_ref()?.image.as_ref()?.src.as_deref()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CollectionItemData {
    pub(crate) item_status: Option<ItemStatus>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ItemStatus {
    Liked,
    Disliked,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub(crate) struct SearchArtist {
    pub(crate) id: ArtistId,
    pub(crate) title: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub(crate) struct SearchRelease {
    pub(crate) id: ReleaseId,
    pub(crate) title: String,
    pub(crate) artists: Vec<Artist>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub(crate) struct Playlist {
    pub(crate) id: PlaylistId,
    pub(crate) title: String,
}
