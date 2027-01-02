#[cfg(feature = "sources")]
use kithara_bufpool::HasPool;
use kithara_platform::CancelToken;
#[cfg(feature = "sources")]
use kithara_play::{ResourceConfig, SourceProtocol};

#[cfg(feature = "sources")]
use crate::error::QueueError;

#[cfg(feature = "sources")]
mod sources {
    use std::num::NonZeroU32;

    use kithara_analysis::TrackAnalysis;
    use kithara_beat::BeatGridModel;
    use kithara_bufpool::HasPool;
    use kithara_events::TrackId;
    use kithara_platform::{CancelToken, sync::Arc};
    use kithara_play::{AnalysisSource, BeatGridSource, ResourceConfig, SourceProtocol};

    #[doc(hidden)]
    pub enum LoadReport {
        /// The downloader found the load's transfer slow. `watch` ends with the
        /// load, so a report from a load that ended since is past news.
        Slow { id: TrackId, watch: CancelToken },
        Protocol {
            id: TrackId,
            watch: CancelToken,
            protocol: SourceProtocol,
        },
        /// The track's cover, read beside its audio. `load` is the track's token,
        /// which outlives the load in the resource it built: the audio never
        /// waits for the cover.
        Cover {
            id: TrackId,
            load: CancelToken,
            cover: Arc<Vec<u8>>,
        },
        /// What the read of the track's analysis document answered: the analysis,
        /// or `None` when the read failed. `read` names the read it answers for;
        /// an answer for a read the track no longer holds is past news.
        Analysis {
            id: TrackId,
            read: u64,
            analysis: Option<Arc<TrackAnalysis<Option<NonZeroU32>>>>,
        },
        BeatGrid {
            id: TrackId,
            read: u64,
            grid: Result<Arc<BeatGridModel>, String>,
        },
    }

    pub(crate) struct BeatGridRead<S>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        pub(crate) id: TrackId,
        pub(crate) number: u64,
        pub(crate) token: CancelToken,
        pub(crate) config: ResourceConfig<S>,
        pub(crate) source: BeatGridSource,
    }

    pub(crate) struct AnalysisRead<S>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        pub(crate) id: TrackId,
        pub(crate) number: u64,
        pub(crate) token: CancelToken,
        pub(crate) config: ResourceConfig<S>,
        pub(crate) source: AnalysisSource,
    }

    /// A track's hold on one artifact read: the read's token, a child of
    /// the queue's master cancel, and its number. Dropping it cancels the read,
    /// so removing the track or replacing its request ends the read it no longer
    /// wants.
    pub(crate) struct ArtifactClaim {
        token: CancelToken,
        number: u64,
    }

    impl ArtifactClaim {
        pub(crate) const fn new(token: CancelToken, number: u64) -> Self {
            Self { token, number }
        }

        pub(crate) const fn holds(&self, read: u64) -> bool {
            self.number == read
        }
    }

    impl Drop for ArtifactClaim {
        fn drop(&mut self) {
            self.token.cancel();
        }
    }
}

#[cfg(feature = "sources")]
pub use sources::LoadReport;
#[cfg(feature = "sources")]
pub(crate) use sources::{AnalysisRead, ArtifactClaim, BeatGridRead};

/// A track's live load: the token its open and its resource are cancelled
/// with, and the watch that ends the tasks beside it. Dropping it armed
/// cancels the track's token, so removing a track aborts its load; dropping
/// it always ends the tasks that watch the load.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct TrackLoad {
    #[field(get, vis = "pub(crate)")]
    token: CancelToken,
    #[cfg_attr(feature = "sources", field(get, vis = "pub(crate)"))]
    watch: CancelToken,
    #[cfg(feature = "sources")]
    #[field(get, vis = "pub(crate)", copy)]
    protocol: Option<SourceProtocol>,
    armed: bool,
}

impl From<CancelToken> for TrackLoad {
    fn from(token: CancelToken) -> Self {
        Self {
            watch: token.child(),
            token,
            #[cfg(feature = "sources")]
            protocol: None,
            armed: true,
        }
    }
}

impl TrackLoad {
    #[cfg(feature = "sources")]
    /// # Errors
    /// [`QueueError::Resource`] when `config` carries no per-track token.
    pub(crate) fn new<S>(config: &ResourceConfig<S>) -> Result<Self, QueueError>
    where
        S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    {
        let Some(token) = config.cancel().cloned() else {
            return Err(QueueError::Resource(
                "resource config missing per-track cancel".to_owned(),
            ));
        };
        let mut load = Self::from(token);
        load.protocol = SourceProtocol::initial(config.source());
        Ok(load)
    }

    /// Give the track's token up to its next owner; dropping then cancels
    /// nothing but the load's watches.
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TrackLoad {
    fn drop(&mut self) {
        if self.armed {
            self.token.cancel();
        }
        self.watch.cancel();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use kithara_assets::AssetStore;
    use kithara_play::ResourceSrc;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::test_pools::{TestPools, pools};

    pub(crate) fn config(url: &str, token: CancelToken) -> ResourceConfig<TestPools> {
        let mut config =
            ResourceConfig::for_src(ResourceSrc::parse(url).expect("BUG: test URL is valid"))
                .store(AssetStore::builder(pools()).build())
                .build();
        config.set_cancel(token);
        config
    }

    fn load(token: &CancelToken) -> TrackLoad {
        TrackLoad::new(&config("https://x/a.mp3", token.clone()))
            .expect("the config carries its token")
    }

    #[kithara::test]
    fn dropping_an_armed_load_cancels_its_track() {
        let token = CancelToken::never().child();
        drop(load(&token));
        assert!(token.is_cancelled());
    }

    #[kithara::test]
    fn dropping_a_disarmed_load_leaves_its_track_to_the_resource() {
        let token = CancelToken::never().child();
        let mut load = load(&token);
        let watch = load.watch().clone();
        load.disarm();
        drop(load);
        assert!(!token.is_cancelled());
        assert!(watch.is_cancelled(), "a load's watches end with it");
    }

    #[kithara::test]
    fn a_config_without_a_track_token_is_refused() {
        let config = ResourceConfig::<TestPools>::for_src(
            ResourceSrc::parse("https://x/a.mp3").expect("BUG: test URL is valid"),
        )
        .store(AssetStore::builder(pools()).build())
        .build();
        assert!(matches!(
            TrackLoad::new(&config),
            Err(QueueError::Resource(_))
        ));
    }
}
