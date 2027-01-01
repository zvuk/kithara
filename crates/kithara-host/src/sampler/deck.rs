use std::{num::NonZeroU32, ops::Range};

use firewheel::node::{ProcInfo, ProcStore};
use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use kithara_output::LiveOutput;
use kithara_play::{DeckMixerConfig, PlayError, StreamShape};
use kithara_render::rt::{DeckSource, SourceLayout};
use kithara_sampler::{BlockRange, BusId, Refusal, Sampler, SamplerControl, SamplerRender};
use kithara_signal::{AudioSpec, OutputContext, SessionEpoch, SessionFrame};
use kithara_warp::RenderContext;
use ringbuf::{
    HeapCons, HeapProd, HeapRb,
    traits::{Consumer, Producer, Split},
};
use triple_buffer::{Input, Output, triple_buffer};

use super::{SamplerError, SamplerOutputs, SamplerRegistration, projection::Projection};
use crate::{
    BeatCycle, EventBatch, EventSink, EventSource, InstrumentDeck, MusicalEvent, OccurrenceId,
    PrepareInstrument, ReleaseScope, open_cycle_block,
};

#[derive(Clone, Copy, Default)]
struct Transport {
    stopped: bool,
    serial: u64,
}

/// The most recent cycle group refusal and the number of refused groups.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SamplerFailures {
    pub count: u64,
    pub last: Option<(OccurrenceId, Refusal)>,
}

/// The single producer of a deck bank.
#[non_exhaustive]
pub struct SamplerDeckControl {
    receive: HeapCons<SamplerControl>,
    live: Option<SamplerControl>,
    transport: Input<Transport>,
    state: Transport,
    failures: Output<SamplerFailures>,
    applied: Output<Option<OutputContext>>,
}

impl SamplerDeckControl {
    /// Returns the producer after admission.
    ///
    /// # Errors
    /// Returns `Unavailable` before the owner transfers the bank.
    pub fn live(&mut self) -> Result<&mut SamplerControl, SamplerError> {
        if self.live.is_none() {
            self.live = self.receive.try_pop();
        }
        self.live.as_mut().ok_or(SamplerError::Unavailable)
    }

    /// The last complete output interval for timed live submissions.
    pub fn applied(&mut self) -> Option<&OutputContext> {
        self.applied.read().as_ref()
    }

    pub fn failures(&mut self) -> SamplerFailures {
        *self.failures.read()
    }

    /// Silences all voices and cancels outstanding attacks at the next block.
    pub fn stop(&mut self) {
        self.state.serial = self.state.serial.wrapping_add(1);
        self.state.stopped = true;
        self.transport.write(self.state);
    }

    /// Accepts new attacks after the stop fence.
    pub fn resume(&mut self) {
        self.state.stopped = false;
        self.transport.write(self.state);
    }
}

struct Publish {
    transport: Output<Transport>,
    failures: Input<SamplerFailures>,
    applied: Input<Option<OutputContext>>,
}

/// The sequencer and bus partition of one resident instrument.
#[non_exhaustive]
pub struct SamplerDeck<Seq> {
    seq: Seq,
    buses: Buses,
    send: HeapProd<SamplerControl>,
    publish: Publish,
}

type Registration<Seq> = (
    InstrumentDeck<SamplerDeck<Seq>, Sampler>,
    SamplerDeckControl,
);

impl SamplerDeck<BeatCycle> {
    /// Binds MIDI note numbers to slot indices. The binding must dispatch at the target.
    ///
    /// # Errors
    /// Rejects a nonzero lead, an invalid partition or a mixer with track slots.
    pub fn try_new(
        sampler: Sampler,
        seq: BeatCycle,
        deck: &[BusId],
        bypass: &[BusId],
        outputs: SamplerOutputs,
        config: DeckMixerConfig,
    ) -> Result<Registration<BeatCycle>, SamplerError> {
        if seq.binding().lead != 0 {
            return Err(SamplerError::Incompatible);
        }
        let buses = Buses::partition(&sampler, deck, bypass, outputs)?;
        let (send, receive) = HeapRb::new(1).split();
        let (transport, requests) = triple_buffer(&Transport::default());
        let (report, failures) = triple_buffer(&SamplerFailures::default());
        let (clock, applied) = triple_buffer(&None);
        let source = Self {
            seq,
            buses,
            send,
            publish: Publish {
                transport: requests,
                failures: report,
                applied: clock,
            },
        };
        let control = SamplerDeckControl {
            receive,
            live: None,
            transport,
            state: Transport::default(),
            failures,
            applied,
        };
        Ok((InstrumentDeck::try_new(source, sampler, config)?, control))
    }
}

struct Buses {
    deck: u32,
    bypass: u32,
    outputs: SamplerOutputs,
}

impl Buses {
    fn partition(
        sampler: &Sampler,
        deck: &[BusId],
        bypass: &[BusId],
        outputs: SamplerOutputs,
    ) -> Result<Self, SamplerError> {
        SamplerRegistration::check_bus_count(sampler.buses().len())?;
        let mut used = 0;
        let mut mask = |ids: &[BusId]| -> Result<u32, SamplerError> {
            let mut result = 0;
            for &id in ids {
                if sampler.bus(id.index()) != Some(id) || used & (1_u32 << id.index()) != 0 {
                    return Err(SamplerError::Bus(id));
                }
                result |= 1_u32 << id.index();
                used |= result;
            }
            Ok(result)
        };
        let deck = mask(deck)?;
        let bypass = mask(bypass)?;
        if deck == 0
            || usize::try_from(used.count_ones()).unwrap_or_default() != sampler.buses().len()
        {
            return Err(SamplerError::Incompatible);
        }
        if let Some((bus, _)) = outputs
            .routes
            .iter()
            .find(|(bus, _)| sampler.bus(bus.index()) != Some(*bus))
        {
            return Err(SamplerError::Bus(*bus));
        }
        Ok(Self {
            deck,
            bypass,
            outputs,
        })
    }

    fn mix(
        &mut self,
        planes: &[&mut [f32]],
        active: u32,
        bus: [&mut [f32]; 2],
        bypass: Option<[&mut [f32]; 2]>,
        range: Range<usize>,
    ) -> bool {
        for (id, output) in &mut self.outputs.routes {
            let index = 2 * id.index();
            output.write_stereo(range.len(), planes[index], planes[index + 1]);
        }
        sum(planes, active & self.deck, bus, range.clone());
        if let Some(pair) = bypass {
            sum(planes, active & self.bypass, pair, range);
        }
        active & self.deck != 0
    }
}

fn sum(planes: &[&mut [f32]], mut mask: u32, [left, right]: [&mut [f32]; 2], range: Range<usize>) {
    let (left, right) = (&mut left[range.clone()], &mut right[range]);
    left.fill(0.0);
    right.fill(0.0);
    while mask != 0 {
        let index = 2 * usize::try_from(mask.trailing_zeros()).unwrap_or_default();
        kithara_dsp::add(planes[index], left);
        kithara_dsp::add(planes[index + 1], right);
        mask &= mask - 1;
    }
}

/// One event producer and its prepared instrument.
#[non_exhaustive]
pub struct SequencedSource<Seq, Inst> {
    seq: Seq,
    instrument: Inst,
}

impl<S: HasPool<f32>, Seq: EventSource<Event = MusicalEvent> + Send + 'static>
    PrepareInstrument<S, SamplerDeck<Seq>> for Sampler
{
    type Source = SequencedSource<Seq, SamplerDeckSource>;

    fn prepare(
        self,
        mut deck: SamplerDeck<Seq>,
        shape: StreamShape,
        pools: &PoolRegion<S>,
    ) -> Result<(Self::Source, SourceLayout), PlayError> {
        let (live, render) = self.split_resident().ok_or(PlayError::InvalidSource)?;
        if !render.supports_stereo(shape.sample_rate) {
            return Err(PlayError::InvalidSource);
        }
        let frames =
            usize::try_from(shape.max_block_frames.get()).map_err(|_| PlayError::InvalidSource)?;
        let len = frames.checked_mul(2).ok_or(PlayError::InvalidSource)?;
        let scratch = (0..render.bus_count())
            .map(|_| pools.get_with_len::<f32>(len))
            .collect::<Result<Box<[_]>, _>>()
            .map_err(|error| PlayError::Internal(error.to_string()))?;
        for (_, output) in &mut deck.buses.outputs.routes {
            output.reconfigure(AudioSpec::stereo(shape.sample_rate));
        }
        let layout = SourceLayout {
            bypass: deck.buses.bypass != 0,
            ..SourceLayout::default()
        };
        let instrument = SamplerDeckSource {
            projection: Projection::new(render.voice_capacity()),
            render,
            buses: deck.buses,
            scratch,
            rate: shape.sample_rate,
            publish: deck.publish,
            epoch: None,
            state: Transport::default(),
            retired: false,
            first: true,
            enabled: false,
        };
        let _ = deck.send.try_push(live);
        Ok((
            SequencedSource {
                seq: deck.seq,
                instrument,
            },
            layout,
        ))
    }
}

impl<Seq, Inst> DeckSource for SequencedSource<Seq, Inst>
where
    Seq: EventSource<Event = MusicalEvent> + Send,
    Inst: EventSink<MusicalEvent> + DeckSource,
{
    fn stage_block(&mut self, store: &ProcStore, info: &ProcInfo) {
        self.instrument.stage_block(store, info);
        if let Some(block) = open_cycle_block(store, info) {
            self.instrument.handle_batch(self.seq.events(&block));
        }
    }

    delegate::delegate! {
        to self.instrument {
            fn release_notes(&mut self, at: SessionFrame);
            fn render_stereo(&mut self, bus: [&mut [f32]; 2], range: Range<usize>, context: Option<&RenderContext<'_>>, bypass: Option<[&mut [f32]; 2]>) -> bool;
            fn set_sample_rate(&mut self, rate: NonZeroU32);
        }
    }
}

/// The sole render owner of a resident bank on the deck strip.
#[non_exhaustive]
pub struct SamplerDeckSource {
    projection: Projection,
    render: SamplerRender,
    buses: Buses,
    scratch: Box<[SampleBuffer]>,
    rate: NonZeroU32,
    publish: Publish,
    epoch: Option<SessionEpoch>,
    state: Transport,
    retired: bool,
    first: bool,
    enabled: bool,
}

impl EventSink<MusicalEvent> for SamplerDeckSource {
    delegate::delegate! {
        to self.projection {
            fn handle_batch(&mut self, batch: EventBatch<'_>);
            fn release_revisions(&mut self, releases: &[ReleaseScope]);
        }
    }
}

impl SamplerDeckSource {
    fn fence(&mut self, at: SessionFrame) {
        self.render.refuse_pending(at, Refusal::Inactive);
        self.render.stop_voices();
        self.projection.clear_gates();
        self.publish.applied.write(None);
    }

    fn begin(&mut self, context: &RenderContext<'_>) -> bool {
        let epoch = context.session_epoch();
        let request = *self.publish.transport.read();
        let changed = self.epoch.replace(epoch).is_some_and(|old| old != epoch);
        let incompatible = context.sample_rate() != self.rate;
        let fenced =
            changed || incompatible || request.stopped || request.serial != self.state.serial;
        if fenced {
            self.fence(context.output_frames().start);
        }
        self.state = request;
        self.enabled = !request.stopped && !incompatible;
        !fenced
    }
}

impl DeckSource for SamplerDeckSource {
    fn stage_block(&mut self, _store: &ProcStore, _info: &ProcInfo) {
        self.projection.reset();
        self.first = true;
    }

    fn release_notes(&mut self, at: SessionFrame) {
        self.retired = true;
        self.fence(at);
    }

    #[kithara_test_utils::kithara::rtsan_forbid_blocking]
    fn render_stereo(
        &mut self,
        bus: [&mut [f32]; 2],
        range: Range<usize>,
        context: Option<&RenderContext<'_>>,
        bypass: Option<[&mut [f32]; 2]>,
    ) -> bool {
        let Some(context) = context else { return false };
        let drain = std::mem::take(&mut self.first) && !self.retired && self.begin(context);
        if self.retired || !self.enabled {
            return false;
        }
        let Some(output) = context.for_output_range(range.clone()) else {
            return false;
        };
        let frames = range.len();
        let channels = self.scratch.len() * 2;
        let mut planes: [&mut [f32]; firewheel::channel_config::MAX_CHANNELS] =
            std::array::from_fn(|_| &mut [][..]);
        let planes = &mut planes[..channels];
        for (pair, storage) in planes
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(&mut self.scratch)
        {
            let Some(storage) = storage.get_mut(..2 * frames) else {
                return false;
            };
            let (left, right) = storage.split_at_mut(frames);
            pair[0] = left;
            pair[1] = right;
        }
        let events = self.projection.range(&mut self.render, &output);
        let part = if drain {
            BlockRange::First
        } else {
            BlockRange::Remaining
        };
        let Ok(report) = self.render.render_projected(&output, planes, events, part) else {
            return false;
        };
        self.projection.observe(report, &mut self.publish.failures);
        if Some(range.end) == context.frame_count() {
            self.publish.applied.write(Some((**context).clone()));
        }
        self.buses
            .mix(planes, report.active_buses(), bus, bypass, range)
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::sum;

    #[kithara::test]
    fn sparse_stereo_sum_matches_scalar_at_odd_boundaries() {
        for frames in [1, 3, 7, 15, 127, 128] {
            let mut raw = vec![vec![0.0; frames]; 8];
            for (bus, channel) in raw.iter_mut().enumerate() {
                for (i, sample) in channel.iter_mut().enumerate() {
                    *sample = f32::from(u16::try_from(i + bus).expect("short plane")) / 13.0;
                }
            }
            let mut left = vec![-1.0; frames + 2];
            let mut right = left.clone();
            let planes: Vec<_> = raw.iter_mut().map(Vec::as_mut_slice).collect();
            sum(&planes, 0b1101, [&mut left, &mut right], 1..frames + 1);
            for (channel, out) in [left, right].iter().enumerate() {
                assert_eq!([out[0], out[frames + 1]], [-1.0; 2]);
                for i in 0..frames {
                    let expected = raw[channel][i] + raw[channel + 4][i] + raw[channel + 6][i];
                    assert_eq!(out[i + 1].to_bits(), expected.to_bits());
                }
            }
        }
    }
}
