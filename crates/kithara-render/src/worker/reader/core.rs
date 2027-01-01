use std::fmt;

use kithara_audio::AudioEvent;
use kithara_events::EventBus;
use kithara_platform::{
    sync::{Arc, ThreadGate, WaitGate, Weak},
    time::Duration,
};
use kithara_signal::{AudioSpec, SegmentId};
use kithara_worker::Wake;
use ringbuf::{
    HeapCons, HeapProd, HeapRb,
    traits::{Consumer, Observer, Producer, Split},
};
use triple_buffer::{Input, Output, triple_buffer};

use super::{lead::PcmLead, packet::PcmPacket};

pub(in crate::worker) struct PcmProducer {
    pub(in crate::worker) forward: HeapProd<PcmPacket>,
    pub(in crate::worker) reverse: HeapCons<PcmPacket>,
    pub(in crate::worker) lead: PcmLead,
    pub(in crate::worker) playing: Output<bool>,
    pub(super) ready: FinalWake,
    pub(in crate::worker) events: EventBus,
    pub(in crate::worker) output_pending: bool,
}

pub(super) struct FinalWake(pub(super) Option<Arc<ThreadGate>>);

impl Drop for FinalWake {
    fn drop(&mut self) {
        if let Some(ready) = &self.0 {
            ready.signal();
        }
    }
}

impl PcmProducer {
    /// The reverse ring fits the forward slots, the reader-held packet, and one
    /// worker push between recycles, so returning an in-flight packet never fails.
    pub(in crate::worker) fn new(
        lead: PcmLead,
        block_on_underrun: bool,
        wake: Wake,
        spec: AudioSpec,
        position: Duration,
        events: EventBus,
    ) -> (PcmReceiver, Self) {
        let (forward_tx, forward_rx) = HeapRb::new(lead.slots()).split();
        let (reverse_tx, reverse_rx) = HeapRb::new(lead.slots() + 2).split();
        let (playing_tx, playing_rx) = triple_buffer(&false);
        let ready = block_on_underrun.then(|| Arc::new(ThreadGate::default()));
        (
            PcmReceiver {
                forward: forward_rx,
                reverse: reverse_tx,
                playing: playing_tx,
                ready: ready.as_ref().map(Arc::downgrade),
                wake,
                spec,
                position,
                frontier: position,
            },
            Self {
                forward: forward_tx,
                reverse: reverse_rx,
                lead,
                playing: playing_rx,
                ready: FinalWake(ready),
                events,
                output_pending: false,
            },
        )
    }

    pub(in crate::worker) fn flush(&mut self) {
        if std::mem::take(&mut self.output_pending) {
            self.events.publish(AudioEvent::OutputAvailable);
        }
    }

    pub(in crate::worker) fn is_full(&self) -> bool {
        self.forward.is_full() || !self.lead.admits_quantum(self.forward.occupied_len())
    }

    pub(in crate::worker) fn push(&mut self, packet: PcmPacket) -> Result<(), PcmPacket> {
        let frames = packet.lead_frames();
        let queued = self.forward.occupied_len();
        if !self.lead.admits(frames, queued) {
            return Err(packet);
        }
        self.forward.try_push(packet)?;
        self.lead.add(frames, queued);
        Ok(())
    }

    pub(in crate::worker) fn reclaim(&mut self) -> Option<PcmPacket> {
        let packet = self.reverse.try_pop()?;
        self.lead.count_return();
        Some(packet)
    }

    pub(in crate::worker) fn signal(&mut self) {
        self.output_pending = true;
        if let Some(ready) = &self.ready.0 {
            ready.signal();
        }
    }
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
pub struct PcmReceiver {
    pub(super) forward: HeapCons<PcmPacket>,
    pub(super) reverse: HeapProd<PcmPacket>,
    pub(super) playing: Input<bool>,
    pub(super) ready: Option<Weak<ThreadGate>>,
    pub(super) wake: Wake,
    pub(super) spec: AudioSpec,
    #[field(set(
        chain = false,
        doc = "Record the exact consumed source position supplied by the PCM owner."
    ))]
    pub(super) position: Duration,
    pub(super) frontier: Duration,
}

impl PcmReceiver {
    #[must_use]
    pub fn decoded_frontier(&self) -> Duration {
        match self.forward.last() {
            Some(PcmPacket::Chunk(chunk)) => chunk
                .meta
                .source_span
                .and_then(|span| span.position_at(span.output_frames()))
                .unwrap_or(self.frontier),
            _ => self.frontier,
        }
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        !self.forward.write_is_held() && self.forward.try_peek().is_none()
    }

    #[must_use]
    pub fn next_chunk_info(&self) -> Option<kithara_signal::AudioChunkInfo> {
        match self.forward.try_peek()? {
            PcmPacket::Chunk(chunk) => Some(chunk.meta),
            PcmPacket::Failed { .. } => None,
        }
    }

    pub(crate) fn packets(&self) -> impl Iterator<Item = &PcmPacket> {
        self.forward.iter()
    }

    #[must_use]
    pub fn peek(&self) -> Option<&PcmPacket> {
        let packet = self.forward.try_peek();
        if packet.is_none() {
            self.request_refill();
        }
        packet
    }

    pub fn pop(&mut self) -> Option<PcmPacket> {
        let packet = self.take_packet();
        self.request_refill();
        packet
    }

    #[must_use]
    pub const fn position(&self) -> Duration {
        self.position
    }

    /// # Errors
    /// Returns the original packet when the reverse ring is full.
    pub fn recycle(&mut self, packet: PcmPacket) -> Result<(), PcmPacket> {
        let result = self.reverse.try_push(packet);
        self.wake.defer();
        result
    }

    /// Return queued PCM from older segments. Keep failures and the selected segment.
    pub fn recycle_before(&mut self, segment: SegmentId) {
        for _ in 0..self.forward.occupied_len() {
            let head = self.next_chunk_info();
            if head.is_none_or(|info| info.segment >= segment) || !self.recycle_head() {
                break;
            }
        }
    }

    pub(crate) fn recycle_head(&mut self) -> bool {
        if self.reverse.is_full() {
            return false;
        }
        let Some(packet) = self.pop() else {
            return false;
        };
        let Ok(()) = self.recycle(packet) else {
            unreachable!("the reverse reader can only free space");
        };
        true
    }

    pub(crate) fn request_refill(&self) {
        self.wake.defer();
    }

    pub fn set_playing(&mut self, playing: bool) {
        self.playing.write(playing);
        self.wake.defer();
    }

    #[must_use]
    pub const fn spec(&self) -> AudioSpec {
        self.spec
    }

    fn take_packet(&mut self) -> Option<PcmPacket> {
        let packet = self.forward.try_pop();
        if let Some(PcmPacket::Chunk(chunk)) = &packet {
            self.spec = chunk.spec();
            if let Some(position) = chunk
                .meta
                .source_span
                .and_then(|span| span.position_at(span.output_frames()))
            {
                self.frontier = position;
            }
        }
        packet
    }

    pub(crate) fn terminal_info(&self) -> Option<kithara_signal::AudioChunkInfo> {
        let PcmPacket::Chunk(chunk) = self.forward.last()? else {
            return None;
        };
        chunk.meta.end_of_track.then_some(chunk.meta)
    }

    pub(crate) fn waits_offline(&self) -> bool {
        self.ready.is_some()
    }

    delegate::delegate! {
        to self {
            #[must_use]
            #[expr($?.media_origin)]
            #[call(next_chunk_info)]
            pub fn media_origin(&self) -> Option<Duration>;
            #[must_use]
            #[expr($?.visible_origin)]
            #[call(next_chunk_info)]
            pub fn visible_origin(&self) -> Option<Duration>;
        }
    }
}

impl fmt::Debug for PcmReceiver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PcmReceiver")
            .field("spec", &self.spec)
            .field("position", &self.position)
            .finish_non_exhaustive()
    }
}
