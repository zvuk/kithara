use std::task::Waker;

use kithara::{
    events::TrackId,
    link::{GridAnswer, GridRefusal, LinkedDeck, LinkedPlayer, SyncStatus, TempoTrajectory},
    platform::{
        sync::{Arc, Mutex},
        tokio::sync::watch,
    },
    play::{
        DeckControl, DeckMixerConfig, DeckPass, HostedDeck, Outbox, PlayError, PlayWorker, Player,
        ResourcePrep, Track, TrackReceipt,
    },
};
use kithara_command::Seq;
use kithara_signal::{FrameCount, SessionFrame};

use crate::{
    native::pools::FfiQueue,
    pools::{FfiPools, FfiQueueControl},
    registry::ItemRegistry,
    types::{FfiSyncSnapshot, FfiSyncStatus, FfiTrackSync},
};

/// Native surface projection of the linked queue; the queue retains all playback state.
pub(crate) struct PreparedQueue {
    queue: FfiQueue,
    items: Arc<Mutex<ItemRegistry>>,
    delivered: Vec<(TrackId, Option<Seq>)>,
    state: watch::Sender<FfiSyncSnapshot>,
}

pub(crate) struct PreparedQueueControl {
    pub(crate) queue: FfiQueueControl,
    pub(crate) sync: watch::Receiver<FfiSyncSnapshot>,
}

impl PreparedQueue {
    pub(crate) fn new(queue: FfiQueue, items: Arc<Mutex<ItemRegistry>>) -> Self {
        let (state, _) = watch::channel(FfiSyncSnapshot::default());
        Self {
            queue,
            items,
            state,
            delivered: Vec::new(),
        }
    }

    fn deliver(&mut self, out: &mut Outbox<'_>) {
        self.delivered.retain(|(id, _)| {
            self.queue
                .tracks_active()
                .any(|track| track.snapshot().track.item == *id)
        });
        let control = self.queue.control();
        let items = &self.items;
        for track in self.queue.tracks_mut() {
            let id = track.snapshot().track.item;
            let request = track.source_request();
            if self
                .delivered
                .iter()
                .any(|(item, sent)| *item == id && (request.is_none() || *sent == request))
            {
                continue;
            }
            let Some(entry) = control.track(id) else {
                continue;
            };
            let refusal = items
                .lock()
                .get(&id)
                .and_then(|item| item.beat_grid().err());
            let model = if let Some(reason) = refusal {
                Err(GridRefusal {
                    reason: reason.to_string(),
                })
            } else {
                match entry.beat_grid() {
                    Some(Ok(model)) => Ok((**model).clone()),
                    Some(Err(reason)) => Err(GridRefusal {
                        reason: reason.clone(),
                    }),
                    None if entry.beat_grid_requested => continue,
                    None => Err(GridRefusal {
                        reason: "this item has no prepared beat grid".to_owned(),
                    }),
                }
            };
            LinkedPlayer::grid(track, GridAnswer { item: id, model }, out);
            self.delivered.retain(|(item, _)| *item != id);
            self.delivered.push((id, request));
        }
    }

    fn publish(&self, out: &Outbox<'_>) {
        let epoch = out.pass().and_then(|pass| pass.deck.epoch);
        let control = self.queue.control();
        let tracks = self
            .queue
            .tracks_active()
            .filter_map(|track| {
                let mut snapshot = track.snapshot().track;
                snapshot.retain_epoch(epoch);
                let status = match snapshot.sync?.status {
                    SyncStatus::Off => FfiSyncStatus::Off,
                    SyncStatus::On => FfiSyncStatus::On,
                    SyncStatus::WaitingForGrid { .. } => FfiSyncStatus::WaitingForGrid,
                    SyncStatus::Preparing => FfiSyncStatus::Preparing,
                    SyncStatus::Scheduled { .. } => FfiSyncStatus::Scheduled,
                    SyncStatus::Unsyncable => FfiSyncStatus::Unsyncable,
                    SyncStatus::Correcting { .. } => FfiSyncStatus::Correcting,
                };
                let refusal = self
                    .items
                    .lock()
                    .get(&snapshot.item)
                    .and_then(|item| item.beat_grid().err());
                let reason = match refusal {
                    Some(error) => Some(error.to_string()),
                    None => control.track(snapshot.item).and_then(|entry| {
                        entry
                            .beat_grid()
                            .as_ref()
                            .and_then(|grid| grid.as_ref().err())
                            .cloned()
                    }),
                };
                Some(FfiTrackSync {
                    item: snapshot.item,
                    status,
                    reason,
                })
            })
            .collect();
        let snapshot = FfiSyncSnapshot {
            requested: LinkedPlayer::synced(&self.queue),
            key_lock: control
                .applied_controls()
                .map(|controls| controls.pitch().keylock()),
            tracks,
        };
        let changed = *self.state.borrow() != snapshot;
        if changed {
            drop(self.state.send_replace(snapshot));
        }
    }
}

impl DeckControl for PreparedQueue {
    type Control = PreparedQueueControl;

    fn control(&self) -> Self::Control {
        PreparedQueueControl {
            queue: self.queue.control(),
            sync: self.state.subscribe(),
        }
    }
}

impl HostedDeck<FfiPools> for PreparedQueue {
    fn drain(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        HostedDeck::drain(&mut self.queue, pass, out);
        self.deliver(out);
        self.publish(out);
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        HostedDeck::settle(&mut self.queue, receipt, pass, out);
        self.deliver(out);
        self.publish(out);
    }

    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        HostedDeck::tick(&mut self.queue, pass, out);
        self.deliver(out);
        self.publish(out);
    }

    delegate::delegate! {
        to self.queue {
            fn accept_tempo(&mut self, trajectory: &TempoTrajectory);
            fn tempo_bounds(&self, pass: DeckPass<'_>) -> kithara::play::TempoBounds;
            fn prepare_tempo(&mut self, proposal: &mut kithara::play::TempoProposal<'_>, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn wants_output(&self) -> bool;
            fn worker(&self) -> Option<&PlayWorker<FfiPools>>;
            fn resource_prep(&self) -> Option<&ResourcePrep<FfiPools>>;
            fn mixer_config(&self) -> DeckMixerConfig;
            fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn hold(&mut self, waker: Waker);
            fn release(&mut self);
        }
    }
}

impl LinkedDeck<FfiPools> for PreparedQueue {
    fn grid(&mut self, answer: GridAnswer, out: &mut Outbox<'_>) {
        LinkedPlayer::grid(&mut self.queue, answer, out);
    }

    fn lane_room(&self) -> usize {
        LinkedPlayer::lane_room(&self.queue)
    }

    fn lead(&self, delivery: FrameCount) -> Option<FrameCount> {
        LinkedPlayer::lead(&self.queue, delivery)
    }

    fn realign(&mut self, trajectory: &TempoTrajectory, at: SessionFrame, out: &mut Outbox<'_>) {
        LinkedPlayer::realign(&mut self.queue, trajectory, at, out);
    }

    fn retime(
        &mut self,
        trajectory: &TempoTrajectory,
        frames: &[SessionFrame],
        out: &mut Outbox<'_>,
    ) {
        LinkedPlayer::retime(&mut self.queue, trajectory, frames, out);
    }

    fn scope_parts(&self) -> usize {
        LinkedPlayer::scope_parts(&self.queue)
    }

    fn sync(&mut self, on: bool, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError> {
        let result = LinkedPlayer::sync(&mut self.queue, on, out);
        if result.is_ok() {
            self.delivered.clear();
            self.deliver(out);
            self.publish(out);
        }
        result
    }

    fn synced(&self) -> bool {
        LinkedPlayer::synced(&self.queue)
    }
}

#[cfg(all(test, feature = "uniffi"))]
mod tests {
    use kithara_test_utils::kithara;
    use uniffi::FfiConverter;

    use super::FfiSyncStatus;
    use crate::UniFfiTag;

    #[kithara::test]
    fn native_sync_status_round_trips_its_wire_tag() {
        let statuses = [
            FfiSyncStatus::Off,
            FfiSyncStatus::On,
            FfiSyncStatus::WaitingForGrid,
            FfiSyncStatus::Unsyncable,
            FfiSyncStatus::Correcting,
            FfiSyncStatus::Preparing,
            FfiSyncStatus::Scheduled,
        ];
        for (tag, status) in (1_i32..).zip(statuses) {
            let mut bytes = Vec::new();
            <FfiSyncStatus as FfiConverter<UniFfiTag>>::write(status, &mut bytes);
            assert_eq!(bytes, tag.to_be_bytes());
            let mut input = bytes.as_slice();
            let decoded = <FfiSyncStatus as FfiConverter<UniFfiTag>>::try_read(&mut input);
            assert_eq!(decoded.expect("native sync status"), status);
            assert!(input.is_empty());
        }
    }
}
