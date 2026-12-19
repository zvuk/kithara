use std::{collections::VecDeque, num::NonZeroUsize};

/// Frames rendered ahead of the reader's read mark.
///
/// The lead is bounded in frames, not packets.
/// A short revision-ending packet counts only its own frames, so the next fits beside it.
/// Taking a packet spends all earlier packets, returned or not.
/// The latest is spent once every taken packet returns, keeping lead below `chunks + 1` quanta.
///
/// The ring has `chunks + 1` slots: `chunks` whole quanta plus one short boundary packet.
/// Sub-quantum sources queue one more packet than before frame-based counting.
/// Admission weights remain fixed; a reader can trim or keep taken packets.
pub(in crate::worker) struct PcmLead {
    limit: usize,
    quantum: usize,
    frames: usize,
    weights: VecDeque<usize>,
    admitted: usize,
    returned: usize,
}

impl PcmLead {
    /// `chunks` quanta queued behind the packet the reader holds.
    pub(in crate::worker) fn new(chunks: NonZeroUsize, quantum: NonZeroUsize) -> Self {
        let quanta = chunks.get().saturating_add(1);
        Self {
            limit: quanta.saturating_mul(quantum.get()).saturating_sub(1),
            quantum: quantum.get(),
            frames: 0,
            weights: VecDeque::with_capacity(quanta.saturating_add(2)),
            admitted: 0,
            returned: 0,
        }
    }

    /// Admit `frames` once every packet taken before the latest one is spent.
    pub(super) fn add(&mut self, frames: usize, queued: usize) {
        let taken = self.weights.len().saturating_sub(queued);
        for spent in self.weights.drain(..taken.saturating_sub(1)) {
            self.frames -= spent;
        }
        self.frames += frames;
        self.weights.push_back(frames);
        self.admitted += 1;
    }

    /// Whether `frames` more fit the lead while `queued` packets still wait in
    /// the forward ring.
    pub(super) fn admits(&self, frames: usize, queued: usize) -> bool {
        let lead = self.lead(queued);
        lead == 0 || lead.saturating_add(frames) <= self.limit
    }

    /// Whether a whole quantum more fits the lead.
    pub(super) fn admits_quantum(&self, queued: usize) -> bool {
        self.admits(self.quantum, queued)
    }

    /// Count one packet the reader handed back.
    pub(super) const fn count_return(&mut self) {
        self.returned += 1;
    }

    /// The lead while `queued` packets still wait in the forward ring.
    fn lead(&self, queued: usize) -> usize {
        let taken = self.weights.len().saturating_sub(queued);
        let Some(latest) = taken.checked_sub(1) else {
            return self.frames;
        };
        let spent: usize = self.weights.range(..latest).sum();
        let held = self.admitted.saturating_sub(queued) > self.returned;
        let behind = if held { 1 } else { self.weights[latest] };
        self.frames - spent - behind
    }

    /// The lead holds more than one quantum behind the reader's packet.
    pub(in crate::worker) const fn queues_ahead(&self) -> bool {
        self.limit > self.quantum.saturating_mul(2)
    }

    /// Forward ring slots: one per quantum of lead.
    pub(in crate::worker) const fn slots(&self) -> usize {
        (self.limit + 1) / self.quantum
    }
}
