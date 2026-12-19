use kithara_platform::maybe_send::{MaybeSend, MaybeSync};

use super::{BeatGridId, BeatGridSnapshot};

/// Live publisher of immutable beat-grid snapshots.
///
/// Implementors are grid owners, not grid data. A player owns its decoder
/// and reader, which on wasm bind to the creating worker. The bound is
/// `MaybeSend`, which is `Send` on threaded targets and empty on wasm.
pub trait BeatGrid: MaybeSend + MaybeSync + 'static {
    /// Returns the stable identity of this grid owner.
    fn id(&self) -> BeatGridId;

    /// Returns one immutable snapshot for a complete multi-step calculation.
    ///
    /// Implementors must preserve `snapshot().id() == id()`. Revisions for one
    /// grid identity never move backward, and every published replacement uses
    /// a later revision than the snapshot it replaces.
    fn snapshot(&self) -> BeatGridSnapshot;
}
