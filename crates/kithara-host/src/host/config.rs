use std::num::{NonZeroU16, NonZeroU32, NonZeroUsize};

use kithara_bufpool::PoolRegion;
use kithara_command::{ChannelConfig, ScopedConfig};
use kithara_effects::{LimiterConfig, graphic_eq::BandLevelReader};
use kithara_render::rt::DeckMixerConfig;
#[cfg(feature = "offline")]
use {
    kithara_platform::time::Duration,
    kithara_worker::{DispatcherConfig, TaskConfig, WorkerConfig},
};

use crate::{
    HostSettings, PlayError, RealtimeOutput, consts,
    rt::{FxRack, SessionOutput},
};

/// Configuration for the shared output session owned by `Host`.
#[cfg_attr(not(feature = "offline"), derive_where::derive_where(Clone))]
#[non_exhaustive]
pub enum HostConfig<S> {
    /// Realtime platform session.
    #[non_exhaustive]
    Realtime {
        /// Typed pool the session output chain takes its storage from.
        pools: PoolRegion<S>,
        /// Output backend for the realtime session. Default: [`RealtimeOutput::Device`].
        output: RealtimeOutput,
        /// Physical output to pin, or follow the system default.
        output_device: crate::OutputDeviceSelection,
        /// Optional native output callback-size override. `None` preserves the backend default.
        output_block_frames: Option<NonZeroU32>,
        /// Maximum simultaneously open or closing deck scopes. Default: 8.
        max_decks: NonZeroU16,
        /// Batches in flight per deck scope. Default: 32.
        deck_capacity: NonZeroUsize,
        /// Maximum slots an opened deck scope can address.
        max_deck_slots: NonZeroUsize,
        /// Effects installed on each deck, in signal order.
        fx_rack: FxRack<S>,
        /// Effects the mix passes through ahead of ducking, in signal order.
        master_fx: FxRack<S>,
        /// Reader paired with the band level writer of the production master EQ.
        master_band_levels: Option<BandLevelReader>,
        /// Session output limiter policy.
        limiter: LimiterConfig,
        /// Highest output rate the session serves. Default: 192 kHz. Ceiling: 768 kHz.
        max_sample_rate: NonZeroU32,
        /// Settings the Host starts with; they change while it runs.
        settings: HostSettings,
    },
    /// Device-free finite renderer.
    #[cfg(feature = "offline")]
    #[non_exhaustive]
    Offline {
        /// Typed output pool shared with the Host's players.
        pools: PoolRegion<S>,
        /// Maximum frames processed by one backend/task quantum.
        max_block_frames: NonZeroU32,
        /// Firewheel smoothing window for graph changes.
        declick_frames: NonZeroU32,
        /// Declared device-equivalent latency used by transport calculations.
        declared_latency: Duration,
        /// Maximum simultaneously open or closing deck scopes. Default: 8.
        max_decks: NonZeroU16,
        /// Batches in flight per deck scope. Default: 32.
        deck_capacity: NonZeroUsize,
        /// Maximum slots an opened deck scope can address.
        max_deck_slots: NonZeroUsize,
        /// Effects installed on each deck, in signal order.
        fx_rack: FxRack<S>,
        /// Effects the mix passes through ahead of ducking, in signal order.
        master_fx: FxRack<S>,
        /// Reader paired with the band level writer of the production master EQ.
        master_band_levels: Option<BandLevelReader>,
        /// Session output limiter policy.
        limiter: LimiterConfig,
        /// Highest output rate the session serves. Default: 192 kHz. Ceiling: 768 kHz.
        max_sample_rate: NonZeroU32,
        /// Settings the Host starts with; they change while it runs.
        settings: HostSettings,
        /// Shared worker configuration for the session scheduler.
        worker: WorkerConfig,
        /// Dispatcher budgets for the single offline session task.
        dispatcher: Box<DispatcherConfig>,
        /// Admission, priority, and cancellation configuration for the session task.
        task: TaskConfig,
    },
}

#[bon::bon]
impl<S> HostConfig<S> {
    /// Configure a platform realtime session.
    #[builder(
        builder_type(vis = "pub"),
        state_mod(vis = "pub"),
        start_fn(name = builder, vis = "pub")
    )]
    fn new(
        #[builder(start_fn)] pools: PoolRegion<S>,
        #[builder(default)] output: RealtimeOutput,
        #[builder(default)] output_device: crate::OutputDeviceSelection,
        output_block_frames: Option<NonZeroU32>,
        #[builder(default = consts::MAX_DECKS)] max_decks: NonZeroU16,
        #[builder(default = consts::DECK_CAPACITY)] deck_capacity: NonZeroUsize,
        #[builder(default = DeckMixerConfig::default().slots())] max_deck_slots: NonZeroUsize,
        #[builder(default)] fx_rack: FxRack<S>,
        #[builder(default)] master_fx: FxRack<S>,
        master_band_levels: Option<BandLevelReader>,
        #[builder(default)] limiter: LimiterConfig,
        #[builder(default = consts::DEFAULT_MAX_SAMPLE_RATE)] max_sample_rate: NonZeroU32,
        #[builder(default)] settings: HostSettings,
    ) -> Self {
        Self::Realtime {
            pools,
            output,
            output_device,
            output_block_frames,
            max_decks,
            deck_capacity,
            max_deck_slots,
            fx_rack,
            master_fx,
            master_band_levels,
            limiter,
            max_sample_rate,
            settings: settings.started(limiter),
        }
    }

    pub(crate) fn channel_config(&self) -> ScopedConfig {
        ScopedConfig::builder()
            .root(ChannelConfig::builder().build())
            .scopes(self.max_decks())
            .scope(
                ChannelConfig::builder()
                    .capacity(self.deck_capacity())
                    .targets(self.max_deck_slots().get())
                    .build(),
            )
            .build()
    }

    /// Batches in flight per deck scope.
    #[must_use]
    pub const fn deck_capacity(&self) -> NonZeroUsize {
        match self {
            Self::Realtime { deck_capacity, .. } => *deck_capacity,
            #[cfg(feature = "offline")]
            Self::Offline { deck_capacity, .. } => *deck_capacity,
        }
    }

    /// Maximum slots an opened deck scope can address.
    #[must_use]
    pub const fn max_deck_slots(&self) -> NonZeroUsize {
        match self {
            Self::Realtime { max_deck_slots, .. } => *max_deck_slots,
            #[cfg(feature = "offline")]
            Self::Offline { max_deck_slots, .. } => *max_deck_slots,
        }
    }

    /// Maximum simultaneously open or closing deck scopes.
    #[must_use]
    pub const fn max_decks(&self) -> NonZeroU16 {
        match self {
            Self::Realtime { max_decks, .. } => *max_decks,
            #[cfg(feature = "offline")]
            Self::Offline { max_decks, .. } => *max_decks,
        }
    }

    /// The session output chain this config describes.
    ///
    /// # Errors
    /// Returns [`PlayError::InvalidParameter`] for a `max_sample_rate` above the
    /// ceiling or a starting `sample_rate` above `max_sample_rate`.
    pub(crate) fn session_output(&self) -> Result<SessionOutput<S>, PlayError> {
        let (pools, limiter, fx_rack, master_fx, max_sample_rate, settings) = match self {
            Self::Realtime {
                pools,
                limiter,
                fx_rack,
                master_fx,
                max_sample_rate,
                settings,
                ..
            } => (
                pools,
                limiter,
                fx_rack,
                master_fx,
                max_sample_rate,
                settings,
            ),
            #[cfg(feature = "offline")]
            Self::Offline {
                pools,
                limiter,
                fx_rack,
                master_fx,
                max_sample_rate,
                settings,
                ..
            } => (
                pools,
                limiter,
                fx_rack,
                master_fx,
                max_sample_rate,
                settings,
            ),
        };
        SessionOutput::new(
            *limiter,
            fx_rack.clone(),
            master_fx.clone(),
            *max_sample_rate,
            settings.sample_rate(),
            pools.clone(),
        )
    }

    /// The reader of the production master EQ band levels.
    pub(crate) fn master_band_levels(&self) -> Option<BandLevelReader> {
        match self {
            Self::Realtime {
                master_band_levels, ..
            } => master_band_levels.clone(),
            #[cfg(feature = "offline")]
            Self::Offline {
                master_band_levels, ..
            } => master_band_levels.clone(),
        }
    }

    /// Settings the Host starts with.
    #[must_use]
    pub const fn settings(&self) -> HostSettings {
        match self {
            Self::Realtime { settings, .. } => *settings,
            #[cfg(feature = "offline")]
            Self::Offline { settings, .. } => *settings,
        }
    }
}
