use kithara_play::{PlayError, PlayerConfig, TrackFactory};

use crate::{LinkConfig, Linked, LinkedConfig, SyncMode};

/// Builds every queue track with the deck's mode default.
pub struct LinkedFactory<F> {
    inner: F,
    config: LinkConfig,
    synced: bool,
}

impl<F> LinkedFactory<F> {
    /// Decorates a track factory with synchronization initially off.
    #[must_use]
    pub fn new(config: LinkedConfig<F>) -> Self {
        let LinkedConfig {
            inner,
            settings: config,
        } = config;
        Self {
            inner,
            config,
            synced: false,
        }
    }

    /// Sets the mode inherited by subsequent tracks, without sending a command.
    pub fn set_synced(&mut self, synced: bool) {
        self.synced = synced;
    }

    /// Whether subsequent tracks inherit synchronization.
    #[must_use]
    pub fn synced(&self) -> bool {
        self.synced
    }
}

impl<F: TrackFactory> TrackFactory for LinkedFactory<F> {
    type Track = Linked<F::Track>;

    fn track(&self, config: PlayerConfig) -> Result<Self::Track, PlayError> {
        let mut track = Linked::new(
            LinkedConfig::builder()
                .inner(self.inner.track(config)?)
                .settings(self.config)
                .build(),
        );
        track.mode = if self.synced {
            SyncMode::On
        } else {
            SyncMode::Off
        };
        Ok(track)
    }
}
