use kithara_platform::{CancelToken, sync::Arc};
use kithara_test_utils::kithara;

use crate::{AbrProgressSnapshot, VariantInfo, state::AbrState};

/// Protocol-agnostic interface the shared [`AbrController`](crate::AbrController)
/// uses to drive per-peer decisions.
///
/// `HlsPeer` gives the full set of capabilities. Simpler peers (for example a
/// direct file download) use the default methods: no variants, no state, and
/// no progress. [`AbrHandle`](crate::AbrHandle) owns the track-scoped event bus;
/// peers do not juggle it.
#[kithara::mock(api = AbrMock)]
pub trait Abr: Send + Sync + 'static {
    /// Cancellation scope of the protocol track represented by this peer.
    ///
    /// The controller observes this token but never cancels it. Cancelling the
    /// track stops only this peer's ABR work.
    fn cancel(&self) -> CancelToken;

    /// Pull-model buffer observation used for buffer-aware decisions.
    /// Returning `None` disables buffer gates for this peer.
    fn progress(&self) -> Option<AbrProgressSnapshot> {
        None
    }

    /// Per-peer ABR state. Peers without variant switching return `None`.
    fn state(&self) -> Option<Arc<AbrState>> {
        None
    }

    /// All variants known to the peer.
    fn variants(&self) -> Vec<VariantInfo> {
        Vec::new()
    }

    /// Wake the peer's poll loop. The controller calls this after
    /// `request_target` writes a pending decision (for example on
    /// `AbrHandle::set_mode`). The peer then sees the pending intent without
    /// waiting for an unrelated event (seek, eviction, ...).
    ///
    /// Without this hook, caching all variant segments then clicking Manual(N)
    /// drops the request. The peer stays parked in `Poll::Pending` and
    /// `set_mode` updates the state slot. `apply_boundary_crossing` never runs,
    /// so the variant never flips. The default no-op fits peers without
    /// variants. `HlsPeer` overrides it to wake `reader_advanced`.
    fn wake(&self) {}
}
