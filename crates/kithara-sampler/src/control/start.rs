use std::ops::Range;

use kithara_platform::sync::Arc;

use super::AppliedVoice;
use crate::{
    Adsr, BusId, Direction, Lfo, ModRoute, SampleBacking, SlotId, VoiceFilter, VoiceId,
    ZeroRateMode,
};

/// Immutable backing and defaults for new voices on one bank slot.
#[derive(Clone, Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, with)]
#[non_exhaustive]
pub struct SlotConfig {
    #[field(get)]
    pub(crate) backing: SampleBacking,
    #[field(with, option_set_some)]
    bus: Option<BusId>,
    #[field(with)]
    adsr: Adsr,
    #[field(with)]
    direction: Direction,
    #[field(with)]
    filter: VoiceFilter,
    #[field(with)]
    gain: f32,
    #[field(with)]
    lfo: Lfo,
    #[field(with = with_loop, option_set_some)]
    loop_range: Option<Range<usize>>,
    #[field(with)]
    rate: f64,
    #[field(with)]
    routes: Vec<ModRoute>,
    #[field(with)]
    zero_rate: ZeroRateMode,
}

impl SlotConfig {
    #[must_use]
    pub fn new<B: Into<SampleBacking>>(backing: B) -> Self {
        Self {
            backing: backing.into(),
            bus: None,
            adsr: Adsr::default(),
            direction: Direction::Forward,
            filter: VoiceFilter::bypass(),
            gain: 1.0,
            lfo: Lfo::default(),
            loop_range: None,
            rate: 1.0,
            routes: Vec::new(),
            zero_rate: ZeroRateMode::Refuse,
        }
    }
}

impl<T: Into<SampleBacking>> From<T> for SlotConfig {
    fn from(backing: T) -> Self {
        Self::new(backing)
    }
}

/// A trigger inherits omitted parameters at its execution frame.
/// Retry unsent commands on the same sampler to retain their voice IDs.
/// The control consumes the retry token before it sends the start to the renderer.
#[derive(Debug, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, with)]
#[non_exhaustive]
pub struct Start {
    #[field(get, copy)]
    slot: SlotId,
    pub(crate) voice: VoiceId,
    pub(crate) previous: Option<AppliedVoice>,
    pub(crate) skipped: bool,
    pub(super) retry_owner: Option<Arc<()>>,
    #[field(with, option_set_some)]
    adsr: Option<Adsr>,
    #[field(with, option_set_some)]
    bus: Option<BusId>,
    #[field(with, option_set_some)]
    direction: Option<Direction>,
    #[field(with, option_set_some)]
    filter: Option<VoiceFilter>,
    #[field(with, option_set_some)]
    gain: Option<f32>,
    #[field(with, option_set_some)]
    lfo: Option<Lfo>,
    loop_range: Option<Option<Range<usize>>>,
    #[field(with, option_set_some)]
    rate: Option<f64>,
    #[field(with, option_set_some)]
    routes: Option<Vec<ModRoute>>,
    #[field(with, option_set_some)]
    zero_rate: Option<ZeroRateMode>,
}

impl Start {
    #[must_use]
    pub const fn new(slot: SlotId) -> Self {
        Self {
            slot,
            voice: VoiceId {
                scope: None,
                serial: 0,
            },
            previous: None,
            skipped: false,
            retry_owner: None,
            adsr: None,
            bus: None,
            direction: None,
            filter: None,
            gain: None,
            lfo: None,
            loop_range: None,
            rate: None,
            routes: None,
            zero_rate: None,
        }
    }

    pub(crate) fn resolve<'params>(
        &'params self,
        defaults: &'params SlotConfig,
    ) -> Trigger<'params> {
        Trigger {
            voice: self.voice,
            slot: self.slot,
            adsr: self.adsr.unwrap_or(defaults.adsr),
            bus: self.bus.or(defaults.bus),
            direction: self.direction.unwrap_or(defaults.direction),
            filter: self.filter.unwrap_or(defaults.filter),
            gain: self.gain.unwrap_or(defaults.gain),
            lfo: self.lfo.unwrap_or(defaults.lfo),
            span: self
                .loop_range
                .as_ref()
                .unwrap_or(&defaults.loop_range)
                .as_ref(),
            rate: self.rate.unwrap_or(defaults.rate),
            routes: self.routes.as_deref().unwrap_or(&defaults.routes),
            zero_rate: self.zero_rate.unwrap_or(defaults.zero_rate),
        }
    }

    #[must_use]
    pub fn with_loop<R: Into<Option<Range<usize>>>>(mut self, range: R) -> Self {
        self.loop_range = Some(range.into());
        self
    }

    #[must_use]
    pub fn with_route(mut self, route: ModRoute) -> Self {
        self.routes.get_or_insert_default().push(route);
        self
    }

    #[must_use]
    pub fn with_semitones(self, semitones: f64) -> Self {
        self.with_rate((semitones / crate::consts::SEMITONES_PER_OCTAVE).exp2())
    }
}

pub(crate) struct Trigger<'params> {
    pub(crate) voice: VoiceId,
    pub(crate) slot: SlotId,
    pub(crate) adsr: Adsr,
    pub(crate) bus: Option<BusId>,
    pub(crate) direction: Direction,
    pub(crate) filter: VoiceFilter,
    pub(crate) gain: f32,
    pub(crate) lfo: Lfo,
    pub(crate) span: Option<&'params Range<usize>>,
    pub(crate) rate: f64,
    pub(crate) routes: &'params [ModRoute],
    pub(crate) zero_rate: ZeroRateMode,
}
