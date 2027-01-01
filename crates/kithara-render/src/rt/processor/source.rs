use std::{cell::RefCell, mem, num::NonZeroU32, ops::Range};

use firewheel::node::{ProcInfo, ProcStore};
use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use kithara_command::{Due, LevelInbox, Target};
use kithara_effects::eq::EqError;
use kithara_signal::{FrameCount, SegmentId, SessionFrame};
use kithara_warp::RenderContext;

use super::{Deck, StreamShape};
use crate::{
    bridge::{DeckPart, DeckProtocol, DeckRefusal, Returned, SlotState},
    rt::{
        DeckMixerConfig, TrackSlots,
        command::{Armed, answer_stop, output_curve},
        tail::SlotTail,
        track::{RtSink, TrackBuffers},
    },
};

/// The bypass and latency requirements of a prepared source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceLayout {
    /// The source writes a dry audition pair past the deck strip.
    pub bypass: bool,
    /// The signal delay the source adds before the strip input.
    pub latency_frames: FrameCount,
}

/// One deck's planar stereo producer on the audio thread.
pub trait DeckSource: Send {
    /// Stages this block's events before the mixer borrows its command scope.
    fn stage_block(&mut self, _store: &ProcStore, _info: &ProcInfo) {}

    /// Ends every voice of this source at `at` without further dry output.
    fn release_notes(&mut self, at: SessionFrame);

    /// Writes dry samples inside `range` of both `bus` channels and returns
    /// whether the range sounds. `bypass` takes the post-strip audition pair.
    fn render_stereo(
        &mut self,
        bus: [&mut [f32]; 2],
        range: Range<usize>,
        context: Option<&RenderContext<'_>>,
        bypass: Option<[&mut [f32]; 2]>,
    ) -> bool;

    /// Follows a change of the stream sample rate.
    fn set_sample_rate(&mut self, _rate: NonZeroU32) {}
}

/// A source prepared off the audio thread for one deck.
pub struct PreparedSource {
    /// The channels and delay the source needs.
    pub layout: SourceLayout,
    /// The erased instrument.
    pub source: Box<dyn DeckSource>,
}

/// The source and slot state a swap exchanges with its deck.
pub struct SourceSwap {
    source: RefCell<Option<PreparedSource>>,
    tracks: TrackSlots,
    tails: Vec<SlotTail>,
    armed: Vec<Option<Armed>>,
    held: Vec<Option<SegmentId>>,
    recycle: Vec<usize>,
    /// The stream rate the source was prepared for.
    rate: NonZeroU32,
}

impl SourceSwap {
    /// Stages events for a candidate that can start inside this block.
    pub fn stage_block(&self, store: &ProcStore, info: &ProcInfo) {
        if let Some(candidate) = self.source.borrow_mut().as_mut() {
            candidate.source.stage_block(store, info);
        }
    }

    /// The displaced tracks as the PCM receipts their owner settles, so each
    /// attached lane releases through its player.
    #[must_use]
    pub fn into_returns(mut self) -> Vec<DeckPart> {
        self.tracks
            .slots()
            .filter_map(|slot| self.tracks.take(slot).map(|track| (slot, track)))
            .map(|(slot, track)| {
                let (pcm, packet) = track.into_pcm();
                DeckPart::Returned(Returned::Pcm { slot, pcm, packet })
            })
            .collect()
    }

    /// Prepares empty slot state for `config` around `source`. The slot tails
    /// cover `tail_frames`, the ramp the incumbent deck retained.
    ///
    /// # Errors
    /// Returns an EQ error when a slot tail cannot allocate.
    pub fn prepare<S>(
        source: Option<PreparedSource>,
        config: DeckMixerConfig,
        shape: StreamShape,
        pools: &PoolRegion<S>,
        tail_frames: FrameCount,
    ) -> Result<Box<Self>, EqError>
    where
        S: HasPool<f32>,
    {
        let storage = slot_storage(config, shape, pools, tail_frames)?;
        Ok(Box::new(Self {
            source: RefCell::new(source),
            tracks: storage.tracks,
            tails: storage.tails,
            armed: storage.armed,
            held: storage.held,
            recycle: storage.recycle,
            rate: shape.sample_rate,
        }))
    }
}

/// The per-slot owning arrays of a deck.
pub(super) struct SlotStorage {
    pub(super) tracks: TrackSlots,
    pub(super) tails: Vec<SlotTail>,
    pub(super) armed: Vec<Option<Armed>>,
    pub(super) held: Vec<Option<SegmentId>>,
    pub(super) recycle: Vec<usize>,
}

/// The ramp a deck's slot tails MUST cover: its declick or its eviction fade.
pub(super) fn tail_requirement(config: DeckMixerConfig, shape: StreamShape) -> FrameCount {
    FrameCount::new(
        config
            .declick_frames(shape.sample_rate)
            .get()
            .max(config.evict_fade().get()),
    )
}

/// Allocates every slot array once, off the audio thread. The tails cover
/// `tail_frames` when it exceeds the configured ramp.
pub(super) fn slot_storage<S>(
    config: DeckMixerConfig,
    shape: StreamShape,
    pools: &PoolRegion<S>,
    tail_frames: FrameCount,
) -> Result<SlotStorage, EqError>
where
    S: HasPool<f32>,
{
    let slots = config.slots().get();
    let tail_frames = tail_frames.max(tail_requirement(config, shape));
    let tails = (0..slots)
        .map(|_| SlotTail::new(pools, tail_frames))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(SlotStorage {
        tracks: TrackSlots::new(slots),
        tails,
        armed: vec![None; slots],
        held: vec![None; slots],
        recycle: std::iter::repeat_n(0, slots).collect(),
    })
}

/// The deck's own tracks and tails as a source, borrowed for one range.
pub(super) struct TrackSlotsSource<'a, 'level> {
    pub(super) deck: &'a mut Deck,
    pub(super) scratch: &'a mut [SampleBuffer; crate::consts::MIN_STEREO],
    pub(super) level: &'a mut LevelInbox<'level, DeckProtocol>,
    pub(super) start: SessionFrame,
}

impl TrackSlotsSource<'_, '_> {
    /// Sums the playing tracks and their tails into `bus`.
    pub(super) fn render_stereo(
        &mut self,
        bus: [&mut [f32]; 2],
        range: Range<usize>,
        context: Option<&RenderContext<'_>>,
    ) -> bool {
        let Some(context) = context else {
            for tail in &mut self.deck.tails {
                tail.advance(range.len());
            }
            return false;
        };
        let [scratch_left, scratch_right] = &mut *self.scratch;
        let capacity = scratch_left.len().min(scratch_right.len());
        let mut read = [
            &mut scratch_left[..capacity],
            &mut scratch_right[..capacity],
        ];
        let [left, right] = bus;
        let mut bus = [left, right];
        let deck = &mut *self.deck;
        let mut sounded = false;
        for slot in deck.tracks.slots() {
            let Some(track) = deck.tracks.at_mut(slot) else {
                continue;
            };
            if track.state() != SlotState::Playing {
                continue;
            }
            let mut sink = RtSink::new(&mut deck.events, &deck.metrics, slot, self.start);
            let curve = output_curve(self.level, track.output_program(), slot);
            let outcome = track.render(
                Some(&**context),
                TrackBuffers {
                    scratch: &mut read,
                    bus: &mut bus,
                },
                range.clone(),
                &mut deck.recycle[slot.index()],
                &mut sink,
                curve,
            );
            if let Some(offset) = outcome.ended_at(&range)
                && track.poll_end(offset, &mut deck.recycle[slot.index()], &mut sink)
                && let Some(seq) = track.cancel_output()
            {
                let until = sink.at(offset);
                deck.finish_gain(self.level, seq, slot, until);
            }
            sounded = true;
        }
        let [left, right] = &mut bus;
        for tail in &mut deck.tails {
            if tail.is_sounding() {
                tail.mix(left, right, range.clone());
                sounded = true;
            }
        }
        sounded
    }
}

impl Deck {
    /// Settles every receipt of the displaced tracks and shuts them.
    fn retire_tracks(&mut self, due: &mut Due<'_, DeckProtocol>, at: SessionFrame) {
        for slot in self.tracks.slots() {
            let Some(track) = self.tracks.at_mut(slot) else {
                continue;
            };
            track.interrupt_stop(at);
            let stop = track.take_stop();
            let output = track.cancel_output();
            track.shut();
            if let Some((seq, resume)) = stop
                && due.committed_mut(seq).is_some_and(|commands| {
                    answer_stop(commands, slot, resume) && self.output_finished(commands, seq)
                })
            {
                due.complete(seq, ());
            }
            if let Some(seq) = output
                && due
                    .committed_mut(seq)
                    .is_some_and(|commands| self.output_finished(commands, seq))
            {
                due.complete(seq, ());
            }
        }
    }

    /// Exchanges the active source and slot state with `prepared` at the
    /// generation `next`. `stale_armed` holds the parked deferrals of the
    /// displaced source until the next pass refuses them. The slot tails of
    /// `prepared` MUST cover the deck's retained ramp lengths.
    pub(in crate::rt) fn swap_source(
        &mut self,
        due: &mut Due<'_, DeckProtocol>,
        prepared: &mut SourceSwap,
        next: crate::bridge::SourceGeneration,
    ) -> Result<(), DeckRefusal> {
        let required = self.declick_frames.max(self.evict_frames);
        if prepared.rate != self.sample_rate
            || prepared.tails.iter().any(|tail| tail.capacity() < required)
        {
            return Err(DeckRefusal::InvalidSource);
        }
        let at = due.at();
        self.retire_tracks(due, at);
        if let Some(active) = self.source.as_mut() {
            active.source.release_notes(at);
        }
        mem::swap(&mut self.source, prepared.source.get_mut());
        mem::swap(&mut self.tracks, &mut prepared.tracks);
        mem::swap(&mut self.tails, &mut prepared.tails);
        mem::swap(&mut self.stale_armed, &mut self.armed);
        mem::swap(&mut self.armed, &mut prepared.armed);
        mem::swap(&mut self.held, &mut prepared.held);
        mem::swap(&mut self.recycle, &mut prepared.recycle);
        self.generation = next;
        Ok(())
    }
}
