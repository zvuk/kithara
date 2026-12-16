use std::sync::{
    OnceLock, Weak,
    atomic::{AtomicBool, Ordering},
};

use bitflags::bitflags;
use kithara_bufpool::HasPool;
use kithara_net::NetError;
use kithara_platform::sync::Arc;
use portable_atomic::AtomicU8;

use crate::{
    segment::fetch::{FetchClaim, PlannedFetch},
    signal::SizeSignal,
    variant::{HlsVariant, PlanRevision},
};

bitflags! {
    /// Lock-free slot flags packed into one `AtomicU8`. The cache state is
    /// mutually exclusive — at most one of [`DOWNLOADING`](SlotFlags::DOWNLOADING),
    /// [`LOADED`](SlotFlags::LOADED), [`FAILED`](SlotFlags::FAILED),
    /// [`UNPUBLISHED`](SlotFlags::UNPUBLISHED) is set
    /// (none = `Missing`) because every transition `store`s a single state
    /// value. [`SLOW`](SlotFlags::SLOW) is an orthogonal flag OR-ed on top
    /// while the in-flight fetch outlasts the downloader's `soft_timeout`, and
    /// [`EVICTED`](SlotFlags::EVICTED) one OR-ed on top when the store drops
    /// the resource before that fetch settles. A state `store` clears both for
    /// free, so they are only ever observed alongside `DOWNLOADING`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct SlotFlags: u8 {
        const DOWNLOADING = 1 << 0;
        const LOADED      = 1 << 1;
        const FAILED      = 1 << 2;
        const SLOW        = 1 << 3;
        const EVICTED     = 1 << 4;
        const UNPUBLISHED = 1 << 5;
    }
}

/// Lock-free segment/init state; claiming `Missing -> Downloading` deduplicates fetches.
/// A claim settles to Loaded, Missing, Unpublished or terminal Failed.
/// Only a newer playlist rearms Unpublished media or expires it as Failed.
/// Eviction cannot steal a Downloading claim; if it races first, that claim settles to Missing.
/// Failed is never claimable. Typed phase transitions own mutation; ABR scans remain atomic reads.
#[derive(Debug)]
pub(crate) struct SegmentSlotState {
    /// Whether a parked read needs the in-flight fetch's bytes. Set only
    /// while `DOWNLOADING`, cleared by every terminal transition, read back
    /// by the command's live demand probe. Kept beside the flags for the
    /// same reason as `acquire_failures`: a bit packed in there would break
    /// the claim CAS.
    reader_demand: AtomicBool,
    /// Consecutive dispatch-side acquire failures on this slot, kept beside
    /// the flags rather than inside them: [`Self::try_claim`] CAS's the flag
    /// byte against a bare zero, so a counter packed in there would make the
    /// slot unclaimable for good. Survives the `Downloading -> Missing`
    /// requeue — that is the whole point — and is cleared the moment an
    /// acquire succeeds.
    acquire_failures: AtomicU8,
    flags: AtomicU8,
    /// The typed fetch cause behind [`FAILED`](SlotFlags::FAILED), set once at
    /// the terminal settle so a reader reports the refusal that ended the
    /// slot instead of an untyped absence.
    failure_cause: OnceLock<NetError>,
}

impl SegmentSlotState {
    /// A newer live window either keeps the resource available for publication or expires it.
    pub(crate) fn apply_publication(&self, advertised: bool) -> bool {
        let next = if advertised {
            SlotFlags::empty()
        } else {
            SlotFlags::FAILED
        };
        self.flags
            .compare_exchange(
                SlotFlags::UNPUBLISHED.bits(),
                next.bits(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
            && advertised
    }

    /// Forget the acquire failures: the resource opened, so whatever was in
    /// the way is gone and the next obstruction starts its own budget.
    pub(crate) fn clear_acquire_failures(&self) {
        self.acquire_failures.store(0, Ordering::Release);
    }

    fn flags(&self) -> SlotFlags {
        SlotFlags::from_bits_truncate(self.flags.load(Ordering::Acquire))
    }

    /// True while a parked read needs the current in-flight fetch's bytes.
    pub(crate) fn is_reader_demanded(&self) -> bool {
        self.is_downloading() && self.reader_demand.load(Ordering::Acquire)
    }

    /// The store dropped this slot's bytes. A settled slot returns to `Missing`;
    /// an in-flight one stays with its claim, marked so the claim's `Loaded`
    /// settle cannot publish bytes the eviction already took.
    pub(crate) fn mark_evicted(&self) {
        let _ = self
            .flags
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |bits| {
                let flags = SlotFlags::from_bits_truncate(bits);
                let next = if flags.contains(SlotFlags::DOWNLOADING) {
                    flags | SlotFlags::EVICTED
                } else if flags.contains(SlotFlags::UNPUBLISHED) {
                    flags
                } else {
                    SlotFlags::empty()
                };
                Some(next.bits())
            });
    }

    pub(crate) fn mark_failed(&self, cause: Option<NetError>) {
        if let Some(cause) = cause {
            let _ = self.failure_cause.set(cause);
        }
        self.settle(SlotFlags::FAILED);
    }

    /// The typed fetch cause this slot settled terminally with, when it
    /// failed on one: a refused request names its HTTP status, which the
    /// reader propagates instead of an untyped absence.
    pub(crate) fn failure_cause(&self) -> Option<&NetError> {
        self.failure_cause.get()
    }

    /// Settle `Loaded`, unless an eviction reached the slot while its fetch
    /// was in flight: those bytes are gone, so the slot lands `Missing`.
    /// Returns whether it landed `Loaded`.
    pub(crate) fn mark_loaded(&self) -> bool {
        let (Ok(prior) | Err(prior)) =
            self.flags
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |bits| {
                    let next = if SlotFlags::from_bits_truncate(bits).contains(SlotFlags::EVICTED) {
                        SlotFlags::empty()
                    } else {
                        SlotFlags::LOADED
                    };
                    Some(next.bits())
                });
        self.reader_demand.store(false, Ordering::Release);
        !SlotFlags::from_bits_truncate(prior).contains(SlotFlags::EVICTED)
    }

    pub(crate) fn mark_missing(&self) {
        self.settle(SlotFlags::empty());
    }

    /// Mark the in-flight fetch slow (the `on_slow` hook fired). Idempotent;
    /// the next state `store` (terminal transition or fresh claim) clears it.
    pub(crate) fn mark_slow(&self) {
        self.flags
            .fetch_or(SlotFlags::SLOW.bits(), Ordering::AcqRel);
    }

    pub(crate) fn mark_unpublished(&self) {
        self.settle(SlotFlags::UNPUBLISHED);
    }

    pub(crate) fn missing() -> Arc<Self> {
        Arc::new(Self {
            flags: AtomicU8::new(SlotFlags::empty().bits()),
            acquire_failures: AtomicU8::new(0),
            reader_demand: AtomicBool::new(false),
            failure_cause: OnceLock::new(),
        })
    }

    /// Record one dispatch-side acquire failure and return the running count.
    /// Saturates, so a slot retried past the budget keeps reporting the
    /// budget rather than wrapping back under it.
    pub(crate) fn note_acquire_failure(&self) -> u8 {
        let prior = self.acquire_failures.load(Ordering::Acquire);
        let next = prior.saturating_add(1);
        self.acquire_failures.store(next, Ordering::Release);
        next
    }

    /// File a parked read on the in-flight fetch. A slot that is not
    /// `DOWNLOADING` is left alone: a planned one is owed, and the owed
    /// dispatch stamps it `High` at emit.
    pub(crate) fn note_reader_demand(&self) {
        if self.is_downloading() {
            self.reader_demand.store(true, Ordering::Release);
        }
    }

    fn settle(&self, state: SlotFlags) {
        self.flags.store(state.bits(), Ordering::Release);
        self.reader_demand.store(false, Ordering::Release);
    }

    /// Atomic `Missing -> Downloading` claim. Returns the owned
    /// [`FetchClaim<Downloading>`](FetchClaim) handle when the caller now owns
    /// the in-flight slot, `None` when another caller already claimed it.
    /// `plan_revision` records the plan the fetch was taken from, so a
    /// cancelled settle can tell a still-current plan from a superseded one.
    pub(crate) fn try_claim<S>(
        self: &Arc<Self>,
        planned: PlannedFetch,
        plan_revision: PlanRevision,
        variant: Weak<HlsVariant<S>>,
        signal: SizeSignal,
    ) -> Option<FetchClaim<Downloading, S>>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        self.flags
            .compare_exchange(
                SlotFlags::empty().bits(),
                SlotFlags::DOWNLOADING.bits(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .ok()
            .map(|_| FetchClaim::claim(planned, plan_revision, variant, Arc::clone(self), signal))
    }

    delegate::delegate! {
        to self {
            #[expr($.contains(SlotFlags::DOWNLOADING))]
            #[call(flags)]
            pub(crate) fn is_downloading(&self) -> bool;
            /// Terminal-failure probe. A `Failed` slot will never load (the
            /// downloader gave up); readers surface a terminal error on it.
            #[expr($.contains(SlotFlags::FAILED))]
            #[call(flags)]
            pub(crate) fn is_failed(&self) -> bool;
            #[expr($.contains(SlotFlags::LOADED))]
            #[call(flags)]
            pub(crate) fn is_loaded(&self) -> bool;
            #[expr($.contains(SlotFlags::UNPUBLISHED))]
            #[call(flags)]
            pub(crate) fn is_unpublished(&self) -> bool;
            /// True while the current in-flight fetch has crossed `soft_timeout`
            /// without settling. Meaningful only together with [`Self::is_downloading`].
            #[expr($.contains(SlotFlags::SLOW))]
            #[call(flags)]
            pub(crate) fn is_slow(&self) -> bool;
        }
    }
}

mod sealed {
    pub(crate) trait Sealed {}
}

/// Compile-time download phase of a segment / init slot. The phantom
/// parameter on [`FetchClaim`](crate::segment::FetchClaim) encodes which transitions are legal, so the
/// invariants that `SegmentSlotState` used to check at runtime become
/// type errors: only a `FetchClaim<Downloading>` can settle, and it settles
/// by consuming itself into a `FetchClaim<Loaded>` or `FetchClaim<Missing>`.
///
/// Sealed — the phase set is closed to this module. Each phase carries its
/// own [`Data`](SegmentPhase::Data) payload; phases without state use `()`.
pub(crate) trait SegmentPhase<S>: sealed::Sealed
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    type Data;
}

/// In-flight: claimed via a `Missing -> Downloading` CAS, fetch pending.
#[derive(kithara_derive::Phase)]
#[phase(
    trait = SegmentPhase,
    sealed = sealed::Sealed,
    data = super::fetch::DownloadClaim<S>,
    generic = S,
    bound = S: HasPool<u8> + Send + Sync + 'static
)]
pub(crate) struct Downloading;

/// Committed on disk; carries the resolved `final_len`.
#[derive(kithara_derive::Phase)]
#[phase(
    trait = SegmentPhase,
    sealed = sealed::Sealed,
    data = super::fetch::LoadedProof,
    generic = S,
    bound = S: HasPool<u8> + Send + Sync + 'static
)]
pub(crate) struct Loaded;

/// Returned to the dispatch pool (recoverable failure / cancel / evict).
#[derive(kithara_derive::Phase)]
#[phase(
    trait = SegmentPhase,
    sealed = sealed::Sealed,
    data = (),
    generic = S,
    bound = S: HasPool<u8> + Send + Sync + 'static
)]
pub(crate) struct Missing;

/// Announced live media whose body is not published yet; a newer playlist owns rearming it.
#[derive(kithara_derive::Phase)]
#[phase(
    trait = SegmentPhase,
    sealed = sealed::Sealed,
    data = (),
    generic = S,
    bound = S: HasPool<u8> + Send + Sync + 'static
)]
pub(crate) struct Unpublished;

/// Terminal: the downloader exhausted its retry budget on this slot. Never
/// re-dispatched (`try_claim` only CAS's from `Missing`) and surfaced to
/// readers as a terminal error via [`SegmentSlotState::is_failed`].
#[derive(kithara_derive::Phase)]
#[phase(
    trait = SegmentPhase,
    sealed = sealed::Sealed,
    data = (),
    generic = S,
    bound = S: HasPool<u8> + Send + Sync + 'static
)]
pub(crate) struct Failed;
