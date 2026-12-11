use std::{collections::VecDeque, future::Future, mem::take, ops::Range};

use futures::task::AtomicWaker;
use kithara_platform::{
    CancelWakerGuard,
    sync::{Arc, Notify},
};
use kithara_test_utils::kithara;
use thunderdome::Index;
use tracing::trace;

use crate::{
    DownloaderEvent, RequestPriority,
    batch::{AdmissionLimits, BatchGroup, CancelledBatch, is_speculative_low},
    consts,
    peer::SlotEntry,
};

#[repr(usize)]
enum Slot {
    HighHigh = 0,
    HighLow = 1,
    LowHigh = 2,
    LowLow = 3,
}

/// Map (`peer_priority`, `cmd_priority`) → slot index.
/// Processing order: 0 → 1 → 2 → 3.
pub(super) const fn slot_index(peer_prio: RequestPriority, cmd_prio: RequestPriority) -> usize {
    match (peer_prio, cmd_prio) {
        (RequestPriority::High, RequestPriority::High) => Slot::HighHigh as usize,
        (RequestPriority::High, RequestPriority::Low) => Slot::HighLow as usize,
        (RequestPriority::Low, RequestPriority::High) => Slot::LowHigh as usize,
        (RequestPriority::Low, RequestPriority::Low) => Slot::LowLow as usize,
    }
}

/// Owns queued commands, their priority order and urgent wakeups.
#[derive(Default)]
pub(super) struct Slots {
    urgent_notify: Notify,
    cancel_waker: Arc<AtomicWaker>,
    slots: [VecDeque<Queued>; consts::SLOT_COUNT],
}

struct Queued {
    entry: SlotEntry,
    _cancel_wakes: Vec<CancelWakerGuard>,
}

impl Slots {
    pub(super) fn register_waker(&self, waker: &std::task::Waker) {
        self.cancel_waker.register(waker);
    }

    fn queued(&self, entry: SlotEntry) -> Queued {
        let waker = Arc::clone(&self.cancel_waker);
        let guards = entry.cmd.cancel.on_cancel(move || waker.wake());
        Queued {
            entry,
            _cancel_wakes: guards,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.slots.iter().map(VecDeque::len).sum()
    }

    pub(super) fn has_work(&self) -> bool {
        self.slots.iter().any(|slot| !slot.is_empty())
    }

    /// Whether any queued entry can be admitted under the given limits.
    /// Used by `Registry::tick` to decide if the scheduler should park
    /// instead of busy-spinning when the reserve blocks all Low work.
    /// Shares the exact `can_admit` predicate with `BatchGroup::process`.
    pub(super) fn has_admissible_work(&self, limits: AdmissionLimits) -> bool {
        if limits.capacity == 0 {
            return false;
        }
        if limits.low_capacity > 0 {
            return self.has_work();
        }
        // Low room is exhausted: High-cmd slots (0,2) are always admissible;
        // Low-cmd slots (1,3) need per-entry check for probe-less commands
        // that bypass the reserve.
        !self.slots[0].is_empty()
            || !self.slots[2].is_empty()
            || self.slots[1].iter().chain(&self.slots[3]).any(|q| {
                limits.can_admit(is_speculative_low(
                    &q.entry.cmd.cmd,
                    q.entry.cmd.effective_priority(),
                ))
            })
    }

    delegate::delegate! {
        to self.urgent_notify {
            #[call(notify_one)]
            pub(super) fn notify_urgent(&self);
            #[call(notified)]
            pub(super) fn urgent_notified(&self) -> impl Future<Output = ()> + '_;
        }
    }

    pub(super) fn take(&mut self, range: Range<usize>) -> BatchGroup {
        BatchGroup::from_iter(
            self.slots[range]
                .iter_mut()
                .flat_map(|slot| slot.drain(..))
                .map(|queued| queued.entry),
        )
    }

    pub(super) fn cancel_all(&mut self, cancelled: &mut CancelledBatch) {
        for slot in &mut self.slots {
            for entry in slot.drain(..) {
                cancelled.push(entry.entry);
            }
        }
    }

    /// Push a fetch command onto its priority slot — the moment a request
    /// becomes eligible for dispatch. Wakes the urgent slot (`High`/`High`
    /// or `High`/`Low`) consumer so it doesn't sit on the queue until the
    /// next periodic poll, and fans the descriptor out to bus subscribers.
    #[kithara::probe(request_id = entry.cmd.request_id, priority = entry.cmd.priority)]
    pub(super) fn enqueue(&mut self, slot: usize, entry: SlotEntry) {
        let request_id = entry.cmd.request_id;
        let priority = entry.cmd.priority;
        let bus = entry.cmd.bus.clone();
        let url = entry.cmd.cmd.url.clone();
        let method = entry.cmd.cmd.method;

        let queued = self.queued(entry);
        self.slots[slot].push_back(queued);

        if slot <= 1 {
            self.urgent_notify.notify_one();
        }

        if let Some(b) = bus {
            b.publish(DownloaderEvent::RequestEnqueued {
                request_id,
                url,
                method,
                priority,
            });
        }
    }

    pub(super) fn requeue_pending(
        &mut self,
        pending: Vec<SlotEntry>,
        peer_priority: impl Fn(Index) -> Option<RequestPriority>,
    ) {
        // .rev() + push_front preserves FIFO order. Never mix .rev() with
        // push_back — that reverses the queue.
        for entry in pending.into_iter().rev() {
            let cmd_priority = entry.cmd.effective_priority();
            let peer_priority = entry
                .cmd
                .peer
                .and_then(&peer_priority)
                .unwrap_or(RequestPriority::Low);
            let slot = slot_index(peer_priority, cmd_priority);
            let queued = self.queued(entry);
            self.slots[slot].push_front(queued);
        }
    }

    /// Re-ask `peer.priority()` and the command's live demand probe for
    /// each queued command, and move it to the correct slot when either
    /// answer changed. An escalation goes to the *front* of its new slot:
    /// a reader now blocks on those bytes, and the point is overtaking the
    /// queue that starved it. A demotion goes to the back.
    ///
    /// Each slot is rebuilt in one pass rather than patched by index: a
    /// slot can be both a source and a destination in the same pass, and
    /// a `push_front` shifts every index recorded before it.
    pub(super) fn reschedule(
        &mut self,
        peer_priority: impl Fn(Index) -> Option<RequestPriority>,
        cancelled: &mut CancelledBatch,
    ) {
        let mut escalated: Vec<(usize, Queued)> = Vec::new();
        let mut demoted: Vec<(usize, Queued)> = Vec::new();

        for (slot_idx, slot) in self.slots.iter_mut().enumerate() {
            for slot_entry in take(slot) {
                let cmd = &slot_entry.entry.cmd;
                if cmd.cancel.is_cancelled() {
                    cancelled.push(slot_entry.entry);
                    continue;
                }
                let Some(peer_idx) = cmd.peer else {
                    slot.push_back(slot_entry);
                    continue;
                };
                let Some(priority) = peer_priority(peer_idx) else {
                    cancelled.push(slot_entry.entry);
                    continue;
                };
                let correct_slot = slot_index(priority, cmd.effective_priority());
                if correct_slot == slot_idx {
                    slot.push_back(slot_entry);
                } else if correct_slot < slot_idx {
                    trace!(
                        request_id = ?cmd.request_id,
                        url = %cmd.cmd.url,
                        from_slot = slot_idx,
                        to_slot = correct_slot,
                        demanded = cmd.cmd.is_demanded(),
                        "reschedule: queued fetch escalated"
                    );
                    escalated.push((correct_slot, slot_entry));
                } else {
                    demoted.push((correct_slot, slot_entry));
                }
            }
        }

        for (slot, slot_entry) in demoted {
            self.slots[slot].push_back(slot_entry);
        }
        for (slot, slot_entry) in escalated.into_iter().rev() {
            self.slots[slot].push_front(slot_entry);
            if slot <= 1 {
                self.urgent_notify.notify_one();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroU64,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    use kithara_abr::AbrPeerId;
    use kithara_platform::{CancelGroup, CancelToken, time::Instant, tokio::sync::oneshot};
    use url::Url;

    use super::*;
    use crate::{
        FetchCmd, RequestId, RequestPriority,
        peer::{InternalCmd, ResponseTarget},
    };

    fn make_entry(url: &str, priority: RequestPriority) -> SlotEntry {
        let cancel = CancelToken::never();
        let (response, _receiver) = oneshot::channel();
        SlotEntry {
            peer_cancel: cancel.clone(),
            cmd: InternalCmd {
                peer_id: AbrPeerId::new(NonZeroU64::MIN),
                cancel: CancelGroup::new(vec![cancel.child()]),
                cmd: FetchCmd::get(Url::parse(url).expect("valid URL")).build(),
                enqueued_at: Instant::now(),
                bus: None,
                peer: None,
                request_id: RequestId::new(NonZeroU64::MIN),
                priority,
                response: ResponseTarget::Channel(response),
            },
        }
    }

    /// `requeue_pending` preserves FIFO order: pending entries re-enter their
    /// slot in original order (`.rev()` + `push_front`).
    #[test]
    fn requeue_pending_preserves_fifo_order() {
        let mut slots = Slots::default();
        // Seed one existing entry so the slot deque has a known tail.
        slots.enqueue(3, make_entry("http://example.test/4", RequestPriority::Low));
        let entries = vec![
            make_entry("http://example.test/1", RequestPriority::Low),
            make_entry("http://example.test/2", RequestPriority::Low),
            make_entry("http://example.test/3", RequestPriority::Low),
        ];
        slots.requeue_pending(entries, |_| None);
        // All 4 entries must be in slot 3 (LowLow = slot 3 for Low peer + Low cmd).
        // FIFO: requeue inserts 3,2,1 at front -> 1,2,3,4.
        let urls: Vec<String> = slots.slots[3]
            .iter()
            .map(|q| q.entry.cmd.cmd.url().to_string())
            .collect();
        assert_eq!(
            urls,
            vec![
                "http://example.test/1",
                "http://example.test/2",
                "http://example.test/3",
                "http://example.test/4"
            ],
            "requeue must preserve FIFO order"
        );
    }

    /// `has_admissible_work` parks on denied speculative Low and wakes when
    /// a demand probe flips to `true`.
    #[test]
    fn has_admissible_work_parks_on_denied_speculative_low() {
        let mut slots = Slots::default();
        let cancel = CancelToken::never();
        let (response, _receiver) = oneshot::channel();
        let demand_flag = Arc::new(AtomicBool::new(false));
        let demand_flag_clone = demand_flag.clone();
        let entry = SlotEntry {
            peer_cancel: cancel.clone(),
            cmd: InternalCmd {
                peer_id: AbrPeerId::new(NonZeroU64::MIN),
                cancel: CancelGroup::new(vec![cancel.child()]),
                cmd: FetchCmd::get(Url::parse("http://example.test/low").expect("valid URL"))
                    .demand(Box::new(move || demand_flag_clone.load(Ordering::Relaxed)))
                    .build(),
                enqueued_at: Instant::now(),
                bus: None,
                peer: None,
                request_id: RequestId::new(NonZeroU64::MIN),
                priority: RequestPriority::Low,
                response: ResponseTarget::Channel(response),
            },
        };
        slots.enqueue(1, entry);

        let limits_park = AdmissionLimits {
            capacity: 1,
            low_capacity: 0,
        };
        assert!(
            !slots.has_admissible_work(limits_park),
            "speculative Low must park when `low_capacity` == 0"
        );

        demand_flag.store(true, Ordering::Relaxed);
        assert!(
            slots.has_admissible_work(limits_park),
            "demand flip must wake the scheduler"
        );
    }

    /// `try_admit` decrements `capacity` and `low_capacity` correctly.
    #[test]
    fn try_admit_decrements_correctly() {
        let mut limits = AdmissionLimits {
            capacity: 3,
            low_capacity: 2,
        };
        assert!(limits.try_admit(false), "High admits");
        assert_eq!(limits.capacity, 2);
        assert_eq!(
            limits.low_capacity, 2,
            "`low_capacity` clamped to `capacity`"
        );

        assert!(limits.try_admit(true), "speculative Low admits");
        assert_eq!(limits.capacity, 1);
        assert_eq!(limits.low_capacity, 1);

        assert!(limits.try_admit(true), "speculative Low admits");
        assert_eq!(limits.capacity, 0);
        assert_eq!(limits.low_capacity, 0);

        assert!(!limits.try_admit(false), "denied when `capacity` == 0");
        assert!(!limits.try_admit(true), "denied when `low_capacity` == 0");
    }
}
