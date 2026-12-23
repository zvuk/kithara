#![forbid(unsafe_code)]

use std::{
    fmt::{self, Debug},
    sync::atomic::AtomicBool,
};

use arc_swap::ArcSwap;
use kithara_platform::{
    CancelToken,
    sync::{Arc, CondvarGate, Mutex, MutexGuard, Retired},
};
use rangemap::RangeSet;

use crate::{
    StorageError, StorageResult,
    backend::traits::{AvailabilityObserver, Driver, DriverIo, DriverState},
};

/// Common state tracked by `Resource<D>`.
pub(super) struct CommonState {
    pub(super) failed: Option<String>,
    pub(super) final_len: Option<u64>,
    pub(super) committed: bool,
}

/// Shared inner storage.
pub(super) struct Inner<D: DriverIo> {
    pub(super) available: ArcSwap<RangeSet<u64>>,
    /// Lock-free lifecycle flag: `true` while committed, `false` after `reactivate`.
    /// Unlike the snapshot (kept published for reads across reactivate), this tracks
    /// lifecycle so `len()` returns `None` during rewrites without locking.
    pub(super) committed: AtomicBool,
    /// Cleared by [`ResourceCore::abandon_inner`]: release the writer without
    /// the anti-hang failure stamp, for a caller that owns the refill.
    /// Lives on the shared inner because upper layers hold an `Arc` and use `&self`.
    pub(super) stamp_on_drop: AtomicBool,
    pub(super) cancel: CancelToken,
    /// Guarded readiness state plus its condvar, unified in the shared
    /// [`CondvarGate`] - the gold-standard single-lock event-driven wait the
    /// project's other readiness gates are modelled on. `lock()` guards
    /// [`CommonState`]; `wait()`/`notify_all()` coordinate `wait_range_inner`.
    pub(super) gate: CondvarGate<CommonState>,
    pub(super) driver: D,
    /// Snapshots displaced from `available`, held until quiesced.
    /// Only writers lock it, and only after releasing `gate`.
    /// The produce core takes `gate` on slow paths and must never wait on frees.
    pub(super) retired: Mutex<Retired<RangeSet<u64>>>,
    pub(super) observer: Option<Arc<dyn AvailabilityObserver>>,
}

impl<D: DriverIo> Inner<D> {
    /// Edit availability under the gate, then retire the displaced snapshot
    /// after releasing it so readers never free a range tree or wait on frees.
    pub(super) fn edit_available(
        &self,
        state: MutexGuard<'_, CommonState>,
        edit: impl FnOnce(&mut RangeSet<u64>),
    ) {
        let mut available = self.available.load().as_ref().clone();
        edit(&mut available);
        let displaced = self.available.swap(Arc::new(available));
        drop(state);
        self.retired.lock().retire(displaced);
    }

    /// Wake every parked `wait_range_inner`. Taking the gate lock first means a
    /// waiter that checked cancellation but has not parked yet cannot miss it.
    pub(super) fn wake_waiters(&self) {
        let _guard = self.gate.lock();
        self.gate.notify_all();
    }
}

/// Generic storage resource state machine, parameterized by backend driver.
///
/// Owns the common state machine (range tracking, committed/failed flags,
/// condvar wait coordination, cancellation) and delegates backend-specific
/// I/O to `D`. This is the shared backing for the typed handles
/// [`Resource<Active, D>`](crate::Resource), [`Resource<Committed, D>`] and
/// [`ReadHandle<D>`](crate::ReadHandle); it is crate-internal and never exposed
/// directly.
#[derive_where::derive_where(Clone; D: DriverIo)]
pub(crate) struct ResourceCore<D: DriverIo> {
    pub(super) inner: Arc<Inner<D>>,
}

impl<D: DriverIo + Debug> Debug for ResourceCore<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.inner.gate.lock();
        f.debug_struct("ResourceCore")
            .field("driver", &self.inner.driver)
            .field("committed", &state.committed)
            .field("final_len", &state.final_len)
            .finish()
    }
}

impl<D: Driver> ResourceCore<D> {
    /// Open a resource from driver options with no availability observer.
    ///
    /// `D` is resolved at the call site by the type of `opts` (for example
    /// `Resource::open(token, MmapOptions { .. })` resolves to
    /// `Resource<MmapDriver>::open`). The crate-private `Driver` trait
    /// drives the binding without exposing its `Options` associated type
    /// as a second canonical path to the public `MemOptions` / `MmapOptions`.
    ///
    /// # Errors
    ///
    /// Returns error if `D::open(opts)` fails (for example file I/O failure).
    pub(crate) fn open(cancel: CancelToken, opts: D::Options) -> StorageResult<Self> {
        Self::open_with_observer(cancel, opts, None)
    }

    /// Open a resource with an optional [`AvailabilityObserver`]. The
    /// observer (if any) fires after every successful `write_at` and
    /// after a successful `commit` that supplies a final length. Hooks
    /// run after the state lock is released.
    ///
    /// # Errors
    ///
    /// Returns error if `D::open(opts)` fails.
    pub(crate) fn open_with_observer(
        cancel: CancelToken,
        opts: D::Options,
        observer: Option<Arc<dyn AvailabilityObserver>>,
    ) -> StorageResult<Self> {
        let (driver, init) = D::open(opts)?;
        Ok(Self::from((cancel, driver, init, observer)))
    }
}

impl<D: DriverIo>
    From<(
        CancelToken,
        D,
        DriverState,
        Option<Arc<dyn AvailabilityObserver>>,
    )> for ResourceCore<D>
{
    fn from(
        (cancel, driver, init, observer): (
            CancelToken,
            D,
            DriverState,
            Option<Arc<dyn AvailabilityObserver>>,
        ),
    ) -> Self {
        let available = init.available;
        let final_len = init.final_len;
        let is_committed = init.is_committed;
        Self {
            inner: Arc::new(Inner {
                cancel,
                driver,
                observer,
                committed: AtomicBool::new(is_committed),
                stamp_on_drop: AtomicBool::new(true),
                available: ArcSwap::from_pointee(available),
                retired: Mutex::new(Retired::default()),
                gate: CondvarGate::new(CommonState {
                    final_len,
                    failed: None,
                    committed: is_committed,
                }),
            }),
        }
    }
}

impl<D: DriverIo> ResourceCore<D> {
    /// Check if the resource is cancelled or failed, returning error if so.
    pub(super) fn check_health(&self) -> StorageResult<()> {
        if self.inner.cancel.is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        let failed = {
            let state = self.inner.gate.lock();
            state.failed.clone()
        };
        if let Some(reason) = failed {
            return Err(StorageError::Failed(reason));
        }
        Ok(())
    }
}
