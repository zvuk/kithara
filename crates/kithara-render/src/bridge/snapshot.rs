use std::num::NonZeroUsize;

use kithara_command::Seq;
use kithara_effects::GainDb;
use kithara_signal::AudioChunkInfo;

use super::{
    DeckParameter, FilterSnapshot, FxTarget, LayoutRevision, RtMetricsSnapshot, SlotBinding,
    SlotMark, SlotOutputSnapshot, SlotState,
};

/// What a deck's mixer last published of each slot and of itself, once per block.
#[derive(Debug, Default, PartialEq)]
pub struct DeckSnapshot {
    /// One entry per slot, in slot order.
    pub slots: Vec<SlotSnapshot>,
    /// The mixer's next unrendered session frame.
    pub at: kithara_signal::SessionFrame,
    /// Current output sample rate.
    pub sample_rate: u32,
    /// Blocks the mixer rendered.
    pub blocks: u64,
    /// The mixer's real-time counters.
    pub metrics: RtMetricsSnapshot,
    pub eq: EqSnapshot,
    pub filter: FilterSnapshot,
    pub epoch: Option<kithara_signal::SessionEpoch>,
    pub channels: [ParameterSnapshot; DeckParameter::CHANNELS],
    /// One entry per FX unit, in unit order.
    pub fx: Vec<FxSnapshot>,
    /// Latest complete stereo peak window for the active measurement.
    pub output_meter: Option<OutputMeterReport>,
}

impl Clone for DeckSnapshot {
    fn clone(&self) -> Self {
        Self {
            slots: self.slots.clone(),
            at: self.at,
            sample_rate: self.sample_rate,
            blocks: self.blocks,
            metrics: self.metrics,
            eq: self.eq.clone(),
            filter: self.filter,
            epoch: self.epoch,
            channels: self.channels,
            fx: self.fx.clone(),
            output_meter: self.output_meter,
        }
    }

    fn clone_from(&mut self, source: &Self) {
        let Self {
            slots,
            at,
            sample_rate,
            blocks,
            metrics,
            eq,
            filter,
            epoch,
            channels,
            fx,
            output_meter,
        } = source;
        self.slots.clone_from(slots);
        self.at.clone_from(at);
        self.sample_rate.clone_from(sample_rate);
        self.blocks.clone_from(blocks);
        self.metrics.clone_from(metrics);
        self.eq.clone_from(eq);
        self.filter.clone_from(filter);
        self.epoch.clone_from(epoch);
        self.channels.clone_from(channels);
        self.fx.clone_from(fx);
        self.output_meter.clone_from(output_meter);
    }
}

/// One complete post-fader window of a deck's output.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputMeterReport {
    /// The batch that started this measurement.
    pub activation: Seq,
    /// Successive completed windows have distinct sequences.
    pub sequence: u64,
    /// Linear absolute sample peaks in left, right order.
    pub peaks: [f32; 2],
}

/// One FX unit as its mixer last published it.
#[derive(Debug, Default, PartialEq)]
pub struct FxSnapshot {
    /// The unit's route as set: its manual target from the frame it takes
    /// effect, or its program's value.
    pub route: ParameterSnapshot,
    /// The effect parameters the unit last delivered, one entry for each its
    /// effect declares.
    pub params: Vec<ParameterSnapshot>,
}

impl Clone for FxSnapshot {
    fn clone(&self) -> Self {
        Self {
            route: self.route,
            params: self.params.clone(),
        }
    }

    fn clone_from(&mut self, source: &Self) {
        let Self { route, params } = source;
        self.route.clone_from(route);
        self.params.clone_from(params);
    }
}

impl DeckSnapshot {
    /// Allocates an empty snapshot for the deck's fixed slot and EQ
    /// capacities, with no FX section until its mixer publishes one.
    #[must_use]
    pub fn new(slots: NonZeroUsize, eq_bands: usize) -> Self {
        Self {
            slots: vec![SlotSnapshot::default(); slots.get()],
            eq: EqSnapshot {
                active: eq_bands,
                bands: vec![EqBandSnapshot::default(); eq_bands],
                layout: None,
            },
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ParameterSnapshot {
    value: Option<f64>,
    program: Option<Seq>,
    authority: Option<Seq>,
}

impl ParameterSnapshot {
    pub(crate) const fn new(
        value: Option<f64>,
        program: Option<Seq>,
        authority: Option<Seq>,
    ) -> Self {
        Self {
            value,
            program,
            authority,
        }
    }

    #[must_use]
    pub fn authority(&self) -> Option<Seq> {
        self.authority
    }

    #[must_use]
    pub fn program(&self) -> Option<Seq> {
        self.program
    }

    /// The applied value, or none before an effect parameter's first delivery.
    #[must_use]
    pub fn value(&self) -> Option<f64> {
        self.value
    }
}

impl DeckSnapshot {
    #[must_use]
    pub fn parameter(&self, parameter: DeckParameter) -> Option<ParameterSnapshot> {
        match parameter {
            DeckParameter::Filter => Some(ParameterSnapshot::new(
                Some(self.filter.knob()),
                self.filter.program(),
                self.filter.authority(),
            )),
            DeckParameter::EqBand { band, layout } if self.eq.layout() == Some(layout) => {
                self.eq.gain(band).map(|gain| {
                    ParameterSnapshot::new(
                        Some(f64::from(f32::from(gain))),
                        self.eq.program(band),
                        self.eq.authority(band),
                    )
                })
            }
            DeckParameter::EqBand { .. } => None,
            DeckParameter::Fx { unit, target } => {
                let unit = self.fx.get(unit)?;
                match target {
                    FxTarget::Route => Some(unit.route),
                    FxTarget::Param(index) => unit.params.get(index).copied(),
                }
            }
            parameter => parameter
                .fixed()
                .and_then(|index| self.channels.get(index))
                .copied(),
        }
    }
}

#[derive(Debug, Default, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get_mut)]
pub struct EqSnapshot {
    /// Bands of the layout that receives commands; at most `bands.len()`.
    active: usize,
    /// Every band the snapshot has room for, active or not.
    #[field(get_mut = bands_mut, vis = "pub(crate)")]
    bands: Vec<EqBandSnapshot>,
    layout: Option<LayoutRevision>,
}

impl Clone for EqSnapshot {
    fn clone(&self) -> Self {
        Self {
            active: self.active,
            bands: self.bands.clone(),
            layout: self.layout,
        }
    }

    fn clone_from(&mut self, source: &Self) {
        let Self {
            active,
            bands,
            layout,
        } = source;
        self.active.clone_from(active);
        self.bands.clone_from(bands);
        self.layout.clone_from(layout);
    }
}

/// One EQ band as its mixer last published it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct EqBandSnapshot {
    pub(crate) gain: GainDb,
    pub(crate) killed: bool,
    program: Option<Seq>,
    authority: Option<Seq>,
}

impl EqSnapshot {
    #[must_use]
    pub fn authority(&self, band: usize) -> Option<Seq> {
        let record = self.band(band)?;
        record.authority
    }

    fn band(&self, band: usize) -> Option<&EqBandSnapshot> {
        self.bands.get(band).filter(|_| band < self.active)
    }

    #[must_use]
    pub const fn bands(&self) -> usize {
        self.active
    }

    #[must_use]
    pub fn gain(&self, band: usize) -> Option<GainDb> {
        let record = self.band(band)?;
        Some(record.gain)
    }

    /// Whether kill is engaged for a band in the observed layout.
    #[must_use]
    pub fn killed(&self, band: usize) -> Option<bool> {
        let record = self.band(band)?;
        Some(record.killed)
    }

    #[must_use]
    pub fn layout(&self) -> Option<LayoutRevision> {
        self.layout
    }

    #[must_use]
    pub fn program(&self, band: usize) -> Option<Seq> {
        let record = self.band(band)?;
        record.program
    }

    pub(crate) fn publish_program(
        &mut self,
        band: usize,
        program: Option<Seq>,
        authority: Option<Seq>,
    ) {
        if let Some(record) = self.bands.get_mut(band) {
            record.program = program;
            record.authority = authority;
        }
    }

    pub(crate) fn set_active(&mut self, active: usize) {
        self.active = active;
    }

    pub(crate) fn set_layout(&mut self, layout: Option<LayoutRevision>) {
        self.layout = layout;
    }
}

/// One slot as its mixer last published it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SlotSnapshot {
    pub binding: Option<SlotBinding>,
    pub output: SlotOutputSnapshot,
    pub state: SlotState,
    pub mark: Option<SlotMark>,
    /// Raw decoded-source position in seconds.
    pub position: f64,
    /// Immutable source facts from the current segment's observed PCM or terminal packet.
    pub source: Option<AudioChunkInfo>,
    /// Decoded-ahead frontier in seconds, never behind `position`.
    pub frontier: f64,
    /// The slot's envelope gain on its last mixed frame.
    pub gain: f32,
    /// Where the slot's outgoing fade ends, if it is fading out.
    pub fade_end: Option<crate::FadeEnd>,
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn clone_from_reuses_snapshot_storage() {
        let value = ParameterSnapshot::new(Some(0.75), None, None);
        let mut source = DeckSnapshot {
            slots: vec![
                SlotSnapshot {
                    position: 2.5,
                    frontier: 3.0,
                    gain: 0.25,
                    ..SlotSnapshot::default()
                };
                2
            ],
            sample_rate: 48_000,
            blocks: 17,
            eq: EqSnapshot {
                active: 2,
                bands: vec![EqBandSnapshot::default(); 2],
                layout: None,
            },
            fx: vec![FxSnapshot {
                route: value,
                params: vec![value; 2],
            }],
            ..DeckSnapshot::default()
        };
        source.eq.bands[0].killed = true;
        source.channels[0] = value;
        let mut target = DeckSnapshot::new(NonZeroUsize::new(4).expect("slots"), 4);
        target.fx = vec![FxSnapshot {
            params: vec![ParameterSnapshot::default(); 4],
            ..FxSnapshot::default()
        }];
        let allocations = (
            target.slots.as_ptr(),
            target.eq.bands.as_ptr(),
            target.fx.as_ptr(),
            target.fx[0].params.as_ptr(),
        );

        target.clone_from(&source);

        assert_eq!(target, source);
        assert_eq!(target.slots.as_ptr(), allocations.0);
        assert_eq!(target.eq.bands.as_ptr(), allocations.1);
        assert_eq!(target.fx.as_ptr(), allocations.2);
        assert_eq!(target.fx[0].params.as_ptr(), allocations.3);
        assert_eq!(source.clone(), source);
        assert_eq!(source.eq.clone(), source.eq);
        assert_eq!(source.fx[0].clone(), source.fx[0]);

        target.clone_from(&DeckSnapshot::default());
        assert_eq!(target, DeckSnapshot::default());
    }
}
