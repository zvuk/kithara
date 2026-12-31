use std::num::{NonZeroU16, NonZeroU32, NonZeroUsize};

use kithara_bufpool::PoolRegion;
use kithara_command::{ChannelConfig, ScopedConfig};
use kithara_effects::LimiterConfig;
use kithara_play::SlotCount;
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

#[cfg_attr(not(feature = "offline"), derive_where::derive_where(Clone))]
#[non_exhaustive]
pub enum HostConfig<S> {
    #[non_exhaustive]
    Realtime {
        pools: PoolRegion<S>,
        /// Output backend for the realtime session. Default: [`RealtimeOutput::Device`].
        output: RealtimeOutput,
        output_device: crate::OutputDeviceSelection,
        /// Optional native output callback-size override. `None` preserves the backend default.
        output_block_frames: Option<NonZeroU32>,
        /// Maximum simultaneously open or closing deck scopes. Default: 8.
        max_decks: NonZeroU16,
        /// Batches in flight per deck scope. Default: 32.
        deck_capacity: NonZeroUsize,
        max_deck_slots: SlotCount,
        fx_rack: FxRack<S>,
        /// Effects the mix passes through ahead of ducking, in signal order.
        master_fx: FxRack<S>,
        limiter: LimiterConfig,
        /// Highest output rate the session serves. Default: 192 kHz. Ceiling: 768 kHz.
        max_sample_rate: NonZeroU32,
        settings: HostSettings,
    },
    #[cfg(feature = "offline")]
    #[non_exhaustive]
    Offline {
        pools: PoolRegion<S>,
        max_block_frames: NonZeroU32,
        declick_frames: NonZeroU32,
        declared_latency: Duration,
        /// Maximum simultaneously open or closing deck scopes. Default: 8.
        max_decks: NonZeroU16,
        /// Batches in flight per deck scope. Default: 32.
        deck_capacity: NonZeroUsize,
        max_deck_slots: SlotCount,
        fx_rack: FxRack<S>,
        /// Effects the mix passes through ahead of ducking, in signal order.
        master_fx: FxRack<S>,
        limiter: LimiterConfig,
        /// Highest output rate the session serves. Default: 192 kHz. Ceiling: 768 kHz.
        max_sample_rate: NonZeroU32,
        settings: HostSettings,
        worker: WorkerConfig,
        dispatcher: Box<DispatcherConfig>,
        task: TaskConfig,
    },
}

#[bon::bon]
impl<S> HostConfig<S> {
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
        #[builder(default = DeckMixerConfig::default().slots(), into)] max_deck_slots: SlotCount,
        #[builder(default)] fx_rack: FxRack<S>,
        #[builder(default)] master_fx: FxRack<S>,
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

    #[must_use]
    pub const fn deck_capacity(&self) -> NonZeroUsize {
        match self {
            Self::Realtime { deck_capacity, .. } => *deck_capacity,
            #[cfg(feature = "offline")]
            Self::Offline { deck_capacity, .. } => *deck_capacity,
        }
    }

    #[must_use]
    pub const fn max_deck_slots(&self) -> SlotCount {
        match self {
            Self::Realtime { max_deck_slots, .. } => *max_deck_slots,
            #[cfg(feature = "offline")]
            Self::Offline { max_deck_slots, .. } => *max_deck_slots,
        }
    }

    #[must_use]
    pub const fn max_decks(&self) -> NonZeroU16 {
        match self {
            Self::Realtime { max_decks, .. } => *max_decks,
            #[cfg(feature = "offline")]
            Self::Offline { max_decks, .. } => *max_decks,
        }
    }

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

    #[must_use]
    pub const fn settings(&self) -> HostSettings {
        match self {
            Self::Realtime { settings, .. } => *settings,
            #[cfg(feature = "offline")]
            Self::Offline { settings, .. } => *settings,
        }
    }
}
