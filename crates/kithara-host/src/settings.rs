use std::num::NonZeroU32;

use kithara_config::Config;
use kithara_effects::{Ceiling, LimiterConfig};
use kithara_signal::SessionFrame;
use kithara_sync::{SessionBeat, TempoStep, TempoTrajectory};
use num_traits::AsPrimitive;

use crate::{
    MetronomeConfig, MetronomeConfigChange, PlayError,
    api::{SESSION_BEATS_PER_BAR, SessionDuckingMode, Tempo},
    consts,
};

/// What a Host runs with that changes while it runs.
///
/// A single-field change goes to the Host through
/// [`kithara_config::Configure`] at the next block or a session frame.
/// Getters read the last settings applied by the render.
#[derive(Clone, Copy, Debug, PartialEq, Config)]
#[config(
    default,
    builder(state_mod(vis = "pub")),
    check(error = PlayError),
    fields(value, get(copy))
)]
#[non_exhaustive]
pub struct HostSettings {
    /// Rate the Host asks the output to run at, 44.1 kHz unless changed,
    /// bounded by the session maximum. A change restarts the output route at
    /// the new rate.
    #[config(
        live(owner),
        check = Self::sample_rate_bounds,
        builder(default = consts::DEFAULT_SAMPLE_RATE)
    )]
    sample_rate: NonZeroU32,
    /// Tempo the session transport counts beats in, 120 BPM unless changed.
    #[config(live(owner), builder(default = Tempo::DEFAULT))]
    tempo: Tempo,
    /// How the Host metronome sounds, switched off unless changed.
    #[config(nested, live, builder(default))]
    metronome: MetronomeConfig,
    /// How far the whole session output is lowered under a competing sound,
    /// not at all unless changed.
    #[config(live, builder(default))]
    ducking: SessionDuckingMode,
    /// Linear volume of the whole session mix, from zero to one, at unity
    /// unless changed. It scales the mix together with the ducking and leaves
    /// the metronome alone.
    #[config(live, check = Self::master_volume_bounds, builder(default = 1.0))]
    master_volume: f32,
    /// Linear peak the session limiter holds the output under. A Host starts
    /// at the ceiling of the limiter it is built with; a change reaches the
    /// output within 5 ms.
    #[config(live, builder(skip = Ceiling::DEFAULT))]
    limiter_ceiling: Ceiling,
    /// Whether the session limiter limits; off, it passes its delayed input
    /// at unity. Every Host starts with it on; a switch takes 5 ms.
    #[config(live, builder(skip = true))]
    limiter_enabled: bool,
}

impl HostSettings {
    /// These settings with the session limiter on at the ceiling of `limiter`,
    /// as every Host starts.
    pub(crate) fn started(self, limiter: LimiterConfig) -> Self {
        Self {
            limiter_ceiling: limiter.ceiling(),
            limiter_enabled: true,
            ..self
        }
    }

    fn master_volume_bounds(master_volume: f32) -> Result<f32, PlayError> {
        if (0.0..=1.0).contains(&master_volume) {
            Ok(master_volume)
        } else {
            Err(PlayError::InvalidParameter {
                name: "master_volume".into(),
                value: master_volume,
            })
        }
    }

    /// The static setting check uses the global sample rate ceiling.
    fn sample_rate_bounds(sample_rate: NonZeroU32) -> Result<NonZeroU32, PlayError> {
        if sample_rate <= consts::MAX_SAMPLE_RATE_CEILING {
            Ok(sample_rate)
        } else {
            Err(PlayError::InvalidParameter {
                name: "sample_rate".into(),
                value: sample_rate.get().as_(),
            })
        }
    }

    /// The accepted tempo map a session starts from: session beat 0 on frame
    /// 0 at these settings' tempo and rate, [`SESSION_BEATS_PER_BAR`] beats
    /// to the bar.
    #[must_use]
    pub fn trajectory(&self) -> TempoTrajectory {
        TempoTrajectory::new(
            TempoStep {
                frame: SessionFrame::new(0),
                beat: SessionBeat::default(),
                tempo: self.tempo,
            },
            SESSION_BEATS_PER_BAR,
            self.sample_rate,
        )
    }
}
