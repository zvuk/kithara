use std::hash::Hash;

pub(in crate::flash) use super::system::CvId;
use crate::common::thread_id::thread_id_hash;

/// Park/wake backend latched from `flash_ambient()` at primitive construction.
/// All waits and signals retain this choice, including notifications from raw
/// threads without inherited ambient. Per-call selection would silently lose
/// wakes between an engine waiter and a native notifier, or vice versa.
/// Engine primitives carry their [`CvId`]; native ones mint none. Bounded mpsc
/// carries the corresponding pair-form backend locally.
#[derive(Clone, Copy, Debug)]
pub(in crate::flash) enum Backend {
    /// Engine-backed: the creating context was flash-eligible (ambient).
    Engine(CvId),
    /// Real OS mechanism (the default-real path).
    Native,
}

/// Diagnostic for [`Backend::Native`] arms. A wait or signal reaching a
/// native-latched primitive from a flash-ambient thread means it was created
/// before `ambient_scope`, hiding stalls from the quiescence engine.
/// Engine-latched primitives signaled from non-ambient threads are intentional
/// (see [`Backend`]) and stay silent. Uses `debug`, not `warn`, because
/// legitimate carve-outs in `flash(false)` tests land here too.
#[inline]
pub(in crate::flash) fn trace_native_from_ambient(primitive: &'static str, op: &'static str) {
    if crate::flash::flash_ambient() {
        tracing::debug!(
            primitive,
            op,
            "native-latched primitive used from a flash-ambient thread \
             (created before ambient_scope; invisible to the engine)"
        );
    }
}

/// Hashed [`ThreadId`] key targeting a parked thread.
/// Park and wake paths must derive it through the same `thread_id_hash`.
#[derive(Clone, Copy, Debug, derive_more::From, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(in crate::flash) struct ThreadKey(u64);

impl ThreadKey {
    pub(in crate::flash) fn of<I: Hash>(id: I) -> Self {
        Self(thread_id_hash(id))
    }

    /// The raw hash, for keeping a key in an atomic cell (a task's driver
    /// thread, written lock-free at poll entry). Round-trips through `From`.
    pub(in crate::flash) fn raw(self) -> u64 {
        self.0
    }
}
