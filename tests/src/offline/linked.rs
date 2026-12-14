use std::{collections::VecDeque, num::NonZeroU32, ops::Deref, task::Waker};

use kithara::{
    bufpool::HasPool,
    events::TrackId,
    host::{DeckControl, DeckId, HostCore, HostOwner, HostRegistration},
    link::{
        GridAnswer, LinkedDeck, LinkedFactory, LinkedHost, LinkedHostDeck, LinkedPlayer,
        LinkedSnapshot, TempoTrajectory,
    },
    platform::{
        sync::{Arc, Mutex},
        tokio::sync::oneshot,
    },
    play::{
        Bound, DeckPass, HostedDeck, Outbox, PlayError, PlayWorker, Player, PlayerConfig,
        PlayerFactory, PlayerImpl, Position, ResourcePrep, SeekBatch, Settled, Track, TrackCommand,
        TrackFactory, TrackReceipt, TrackSettings, TrackSettingsChange, TrackSnapshot,
    },
    queue::{Queue, QueueCommand, QueueControl, TrackSource, Transition},
    signal::{FrameCount, SegmentId, SessionFrame},
};
use kithara_command::{Outcome, Participant, PublicationGuard, Rejection, Seq, When};
use kithara_render::{
    LaneFrame, LoadRefusal,
    bridge::{DeckEvent, DeckPart, DeckSnapshot, SlotSnapshot, SlotState},
    rt::DeckMixerConfig,
};

use super::{OfflineHostHarness, PublicationOwner};

pub type LinkedOwner<S> = LinkedHost<S, HostCore<S, LinkedHostDeck<S>>>;
pub type LinkedQueue<S> = Queue<S, LinkedFactory<ObservedFactory>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkVerdict {
    Applied,
    Capacity,
    Stale,
    Cancelled,
    Refused,
}

type SnapshotRead =
    Box<dyn FnOnce(&LinkObservation, Vec<(LinkedSnapshot<TrackSnapshot>, SlotSnapshot)>) + Send>;

pub enum LinkProbeCommand<S: HasPool<u8> + Send + Sync + 'static> {
    ReadSnapshot {
        read: SnapshotRead,
    },
    Track {
        item: TrackId,
        command: TrackCommand,
    },
    Incoming {
        item: TrackId,
        source: TrackSource<S>,
        cue: Option<Position>,
    },
}

struct LinkProbes<S: HasPool<u8> + Send + Sync + 'static> {
    commands: Vec<LinkProbeCommand<S>>,
    wake: Option<Waker>,
}

#[derive(Default)]
pub struct LinkObservation {
    pub mixer: Option<DeckSnapshot>,
    pub capture: Option<LinkCapture>,
    pub tracks: Vec<LinkedSnapshot<TrackSnapshot>>,
    pub consumed: Vec<(TrackId, SlotSnapshot)>,
    pub consumed_rate: Option<NonZeroU32>,
    pub placements: Vec<LinkPlacement>,
    pub speeds: Vec<LinkSpeed>,
    pub cue_curves: Vec<LinkCue>,
    pub owner_inputs: Vec<LinkOwnerInput>,
    pub placement_applied: Vec<(TrackId, Seq, bool)>,
    pub placement_receipts: Vec<(TrackId, LinkReceiptOrigin, Settled)>,
    pub sync_requests: Vec<LinkSyncRequest>,
    pub settled: Vec<(TrackId, Settled)>,
    pub loads: Vec<(TrackId, Seq)>,
    pub cues: Vec<(TrackId, Seq)>,
    pub starts: Vec<(TrackId, Seq)>,
    pub play_requests: Vec<(TrackId, When<SessionFrame>)>,
    pub commands: Vec<(TrackId, Seq)>,
    pub seeks: Vec<(TrackId, LinkReceiptOrigin, Seq)>,
    pub seek_applied: Vec<(TrackId, Seq, bool)>,
    pub source_clocks: Vec<(TrackId, kithara::signal::AudioChunkInfo)>,
    pub dispatcher: Vec<(Seq, LinkVerdict)>,
    pub deck: Vec<(Seq, LinkVerdict)>,
    pub ready_cues: Vec<(TrackId, Seq)>,
    pub timeline: Vec<serde_json::Value>,
    /// Keeps the next shared tempo vote out of the lane.
    pub hold_tempo_vote: bool,
    /// Records the next shared tempo vote and still delivers it to the lane.
    pub watch_tempo_vote: bool,
    /// The decision of a vote this harness watched or held.
    pub publication: Option<PublicationGuard>,
    /// Participants kept out of the lane so their preparation cannot publish.
    ///
    /// Host shutdown aborts the decision while these votes are still alive.
    pub held_votes: Vec<Participant>,
    /// Track and speed programme of a `ProposeSpeed` withheld from the lane.
    /// The participant is in [`Self::held_votes`].
    pub held_vote: Option<(TrackId, kithara::sync::SpeedCurve, SessionFrame)>,
    /// The withheld vote, applied on the next owner drain.
    pub release_vote: Option<(TrackId, TrackCommand)>,
    /// The lane's refusal of a vote released after its frame was already rendered.
    pub vote_refusal: Option<PlayError>,
}

impl LinkObservation {
    pub fn timeline_evidence(&self) -> impl Iterator<Item = serde_json::Value> + '_ {
        self.timeline.iter().map(|entry| {
            let mut entry = entry.clone();
            for operation in ["SetSpeed", "Align"] {
                if let Some(input) = entry["details"][operation]["speed"]["input"].as_u64() {
                    let speed = self
                        .speeds
                        .get(usize::try_from(input).expect("speed input index"))
                        .expect("an admitted command retains its exact curve");
                    assert_eq!(entry["item"].as_u64(), Some(u64::from(speed.item)));
                    entry["details"][operation]["speed"] =
                        serde_json::Value::String(format!("{:?}", speed.curve));
                }
            }
            entry
        })
    }
}

#[derive(Default)]
pub struct LinkCapture {
    pub consumed: Vec<(
        SessionFrame,
        TrackId,
        kithara_render::bridge::Slot,
        SlotSnapshot,
    )>,
    pub starts: Vec<(
        TrackId,
        kithara_render::bridge::Slot,
        SessionFrame,
        kithara_render::bridge::Fade,
    )>,
    pub fades: Vec<(
        TrackId,
        kithara_render::bridge::Slot,
        SessionFrame,
        kithara_render::CrossfadeSettings,
        kithara_render::bridge::FadeDir,
    )>,
    pub segments: Vec<(
        TrackId,
        kithara_render::bridge::Slot,
        SessionFrame,
        u64,
        u64,
    )>,
    pub faded: Vec<(TrackId, kithara_render::bridge::Slot, SessionFrame)>,
    pub ended: Vec<(TrackId, kithara_render::bridge::Slot, SessionFrame)>,
    pub faults: Vec<DeckEvent>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkReceiptOrigin {
    Deck,
    Lane,
}

#[derive(Debug)]
pub struct LinkPlacement {
    pub item: TrackId,
    pub seq: Seq,
    pub aligned: bool,
    pub to: Position,
    pub at: SessionFrame,
    pub now: SessionFrame,
    pub delivery: FrameCount,
    pub before: TrackSnapshot,
    pub consumed: SlotSnapshot,
    pub planned: Result<(Position, f64), PlayError>,
    pub input: Option<usize>,
}

#[derive(Debug)]
pub struct LinkSyncRequest {
    pub on: bool,
    pub seq: Option<Seq>,
    pub input: usize,
    pub tracks: Vec<LinkedSnapshot<TrackSnapshot>>,
    pub placements: std::ops::Range<usize>,
}

#[derive(Debug)]
pub struct LinkSpeed {
    pub item: TrackId,
    pub seq: Seq,
    pub curve: kithara::sync::SpeedCurve,
    pub at: When<SessionFrame>,
    pub landing: Option<(Position, SessionFrame)>,
    pub before: TrackSnapshot,
    pub consumed: Option<SlotSnapshot>,
    pub sample_rate: Option<NonZeroU32>,
    pub input: Option<usize>,
    pub host_input: Option<usize>,
    pub planned: Option<Result<(Position, f64), PlayError>>,
}

#[derive(Debug)]
pub struct LinkOwnerInput {
    pub item: Option<TrackId>,
    pub at: Option<SessionFrame>,
    pub trajectory: Option<TempoTrajectory>,
    pub kind: LinkOwnerInputKind,
}

#[derive(Clone, Debug)]
pub enum LinkOwnerInputKind {
    Retime,
    Realign,
    /// A sounding deck renewed its speed plan on its own pass.
    Renewal,
    Sync {
        on: bool,
    },
    Grid {
        answer: Box<GridAnswer>,
    },
}

#[derive(Debug)]
pub struct LinkCue {
    pub item: TrackId,
    pub seq: Seq,
    pub position: Position,
    pub curve: kithara::sync::SpeedCurve,
    pub before: TrackSnapshot,
    pub consumed: Option<SlotSnapshot>,
    pub host_input: Option<usize>,
    pub native: Option<LinkReceiptOrigin>,
    pub segment: Option<SegmentId>,
}

pub struct ObservedFactory {
    observation: Arc<Mutex<LinkObservation>>,
}

impl ObservedFactory {
    pub fn new(observation: Arc<Mutex<LinkObservation>>) -> Self {
        Self { observation }
    }
}

pub struct ObservedTrack {
    inner: PlayerImpl,
    observation: Arc<Mutex<LinkObservation>>,
    /// The owner inputs recorded when this track last ticked: the linked
    /// owner ticks its track first in its own pass, so a timed speed change
    /// sent before any further input renews the owner's plan.
    ticked: Option<usize>,
    receipts: VecDeque<Settled<LaneFrame>>,
}

impl TrackFactory for ObservedFactory {
    type Track = ObservedTrack;

    fn track(&self, config: PlayerConfig) -> Result<Self::Track, PlayError> {
        Ok(ObservedTrack {
            inner: PlayerFactory.track(config)?,
            observation: self.observation.clone(),
            ticked: None,
            receipts: VecDeque::new(),
        })
    }
}

fn speed_trace_evidence(
    result: &Result<Option<Seq>, PlayError>,
    curve: &kithara::sync::SpeedCurve,
    input: usize,
) -> serde_json::Value {
    if matches!(result, Ok(Some(_))) {
        serde_json::json!({"input": input})
    } else {
        serde_json::Value::String(format!("{curve:?}"))
    }
}

impl ObservedTrack {
    fn native_seek(&self, command: &TrackCommand) -> Option<(Position, TrackSnapshot)> {
        match command {
            TrackCommand::Seek { to }
                if !matches!(
                    self.inner.snapshot().status,
                    kithara::play::TrackStatus::Playing { .. }
                ) =>
            {
                Some((*to, self.inner.snapshot()))
            }
            _ => None,
        }
    }

    fn record(&self, settled: &Settled, origin: Option<LinkReceiptOrigin>) {
        if !matches!(settled, Settled::Pending) {
            let item = self.inner.snapshot().item;
            let mut observation = self.observation.lock();
            observation.settled.push((item, settled.clone()));
            if let Some(origin) = origin {
                observation
                    .placement_receipts
                    .push((item, origin, settled.clone()));
            }
        }
    }

    fn record_lane(&self, receipt: &Settled<LaneFrame>) {
        let (seq, applied) = match receipt {
            Settled::Applied { seq, .. } => (*seq, true),
            Settled::Rejected { seq, .. } => (*seq, false),
            Settled::Pending => return,
        };
        let track = self.inner.snapshot();
        let item = track.item;
        let mut observation = self.observation.lock();
        observation.timeline.push(serde_json::json!({
            "event": "lane receipt", "item": u64::from(item), "seq": seq.get(),
            "outcome": format!("{receipt:?}"),
        }));
        if observation
            .seeks
            .contains(&(item, LinkReceiptOrigin::Lane, seq))
        {
            observation.seek_applied.push((item, seq, applied));
        }
        if observation
            .placements
            .iter()
            .any(|placement| placement.item == item && placement.seq == seq)
        {
            observation.placement_applied.push((item, seq, applied));
        }
        if applied
            && (observation.cues.contains(&(item, seq))
                || observation.cue_curves.iter().any(|cue| {
                    cue.item == item
                        && cue.seq == seq
                        && cue.native == Some(LinkReceiptOrigin::Lane)
                }))
            && !observation.ready_cues.contains(&(item, seq))
        {
            observation.ready_cues.push((item, seq));
        }
        // A lane numbers its own commands; a same-item source continuation
        // moves the track to another slot whose lane restarts that numbering.
        let timed = observation.speeds.iter().find(|speed| {
            speed.item == item
                && speed.seq == seq
                && speed.before.slot == track.slot
                && matches!(
                    speed.before.status,
                    kithara::play::TrackStatus::Playing { .. }
                )
        });
        let settled = timed.map(|speed| match receipt {
            Settled::Applied { seq, at } => Settled::Applied {
                seq: *seq,
                at: speed
                    .before
                    .mark
                    .expect("an admitted sounding speed has a mark")
                    .session_at(*at)
                    .expect("the receipt maps through its admitted source clock"),
            },
            Settled::Rejected { seq, reason } => Settled::Rejected {
                seq: *seq,
                reason: reason.clone(),
            },
            Settled::Pending => Settled::Pending,
        });
        drop(observation);
        if let Some(settled) = settled {
            self.record(&settled, Some(LinkReceiptOrigin::Lane));
        }
    }

    fn record_native_seek(
        &self,
        seq: Option<Seq>,
        native: Option<(Position, TrackSnapshot)>,
        origin: Option<LinkReceiptOrigin>,
    ) {
        if let Some(seq) = seq
            && let Some((position, before)) = native
            && let Some(curve) = self.inner.prepared_speed().cloned()
        {
            let mut observation = self.observation.lock();
            let host_input = observation
                .owner_inputs
                .iter()
                .rposition(|input| input.trajectory.is_some());
            observation.cue_curves.push(LinkCue {
                item: before.item,
                seq,
                position,
                curve,
                before,
                consumed: None,
                host_input,
                native: origin,
                segment: None,
            });
        }
    }

    fn record_renewal(
        ticked: &mut Option<usize>,
        observation: &mut LinkObservation,
        item: TrackId,
        at: When<SessionFrame>,
        landing: Option<(Position, SessionFrame)>,
    ) {
        if let (When::At(at), None) = (at, landing)
            && *ticked == Some(observation.owner_inputs.len())
        {
            observation.owner_inputs.push(LinkOwnerInput {
                item: Some(item),
                at: Some(at),
                trajectory: None,
                kind: LinkOwnerInputKind::Renewal,
            });
            *ticked = Some(observation.owner_inputs.len());
        }
    }

    fn seek_origin(&self, command: &TrackCommand) -> Option<LinkReceiptOrigin> {
        match (command, self.inner.snapshot().attached) {
            (TrackCommand::Seek { .. }, true) => Some(LinkReceiptOrigin::Deck),
            (TrackCommand::Seek { .. }, false) => Some(LinkReceiptOrigin::Lane),
            _ => None,
        }
    }

    fn trace(&self, event: &str, details: &serde_json::Value, out: &Outbox<'_>) {
        let entry = self.trace_entry(event, details, out);
        self.observation.lock().timeline.push(entry);
    }

    fn trace_command(&self, command: &TrackCommand, out: &Outbox<'_>) -> Option<serde_json::Value> {
        let details = match command {
            TrackCommand::Load { position, .. } => {
                Some(serde_json::json!({"Load": {"position_ns": position.as_nanos().to_string()}}))
            }
            TrackCommand::Seat { slot, at } => {
                Some(serde_json::json!({"Seat": {"slot": slot.get(), "at": format!("{at:?}")}}))
            }
            TrackCommand::Fade {
                at,
                envelope: settings,
                dir,
            } => Some(
                serde_json::json!({"Fade": {"at": format!("{at:?}"), "settings": format!("{settings:?}"), "dir": format!("{dir:?}")}}),
            ),
            TrackCommand::Play { at } => Some(serde_json::json!({"Play": format!("{at:?}")})),
            TrackCommand::Pause { at } => Some(serde_json::json!({"Pause": format!("{at:?}")})),
            TrackCommand::Seek { to } => {
                Some(serde_json::json!({"Seek": to.as_nanos().to_string()}))
            }
            TrackCommand::Jump { to, at } => Some(
                serde_json::json!({"Jump": {"to_ns": to.as_nanos().to_string(), "at": i64::from(*at)}}),
            ),
            TrackCommand::Align { to, at, .. } => Some(
                serde_json::json!({"Align": {"to_ns": to.as_nanos().to_string(), "speed": null, "at": i64::from(*at)}}),
            ),
            TrackCommand::ProposeSpeed { at, .. } => Some(
                serde_json::json!({"SetSpeed": {"speed": null, "at": format!("{:?}", When::At(*at))}}),
            ),
            TrackCommand::SetSpeed { at, .. } => {
                Some(serde_json::json!({"SetSpeed": {"speed": null, "at": format!("{at:?}")}}))
            }
            _ => None,
        };
        details.map(|details| self.trace_entry("command", &details, out))
    }

    fn trace_entry(
        &self,
        event: &str,
        details: &serde_json::Value,
        out: &Outbox<'_>,
    ) -> serde_json::Value {
        let snapshot = self.inner.snapshot();
        let pass = out.pass();
        let slot = pass.and_then(|pass| {
            snapshot
                .slot
                .and_then(|slot| pass.deck.slots.get(usize::from(slot.get())).copied())
        });
        serde_json::json!({
            "event": event,
            "details": details,
            "item": u64::from(snapshot.item),
            "pass": pass.map(|pass| serde_json::json!({"now": i64::from(pass.now), "delivery": pass.delivery.get(), "sample_rate": pass.deck.sample_rate})),
            "slot": slot.map(|slot| format!("{slot:?}")),
            "track": format!("{snapshot:?}"),
        })
    }
}

fn held_vote_seq() -> Seq {
    let (postbox, _mailbox) = kithara_command::mailbox::<(), ()>();
    postbox
        .post(())
        .expect("a held tempo vote still answers the linked owner")
        .seq()
}

impl ObservedTrack {
    /// Captures a shared tempo vote before the lane prepares it.
    ///
    /// A held vote keeps its real participant and is not applied.
    /// A watched vote is recorded and then applied normally.
    fn withhold_vote(&mut self, command: &mut TrackCommand) -> Option<Seq> {
        let (hold, watch) = {
            let observation = self.observation.lock();
            (observation.hold_tempo_vote, observation.watch_tempo_vote)
        };
        if !hold && !watch {
            return None;
        }
        let guard = {
            let TrackCommand::ProposeSpeed { participant, .. } = &*command else {
                return None;
            };
            if !hold {
                let guard = participant.guard();
                self.observation.lock().publication = Some(guard);
                return None;
            }
            participant.guard()
        };
        let taken = std::mem::replace(command, TrackCommand::Supersede);
        let TrackCommand::ProposeSpeed {
            speed,
            at,
            participant,
        } = taken
        else {
            *command = taken;
            return None;
        };
        let item = self.inner.snapshot().item;
        let seq = held_vote_seq();
        let mut observation = self.observation.lock();
        observation.publication = Some(guard);
        observation.held_votes.push(participant);
        observation.held_vote = Some((item, speed, at));
        drop(observation);
        Some(seq)
    }
}

impl Player for ObservedTrack {
    type Command = TrackCommand;
    type Snapshot = TrackSnapshot;

    fn apply(
        &mut self,
        mut command: Self::Command,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        if let Some(seq) = self.withhold_vote(&mut command) {
            return Ok(Some(seq));
        }
        let traced = self.trace_command(&command, out);
        let loading = matches!(command, TrackCommand::Load { .. });
        let native = self.native_seek(&command);
        let seek_origin = self.seek_origin(&command);
        let proposed = matches!(command, TrackCommand::ProposeSpeed { .. });
        let aligned = matches!(command, TrackCommand::Align { .. });
        let speed = match &command {
            TrackCommand::SetSpeed { speed, at } => Some((speed.clone(), *at, None)),
            TrackCommand::ProposeSpeed { speed, at, .. } => {
                Some((speed.clone(), When::At(*at), None))
            }
            TrackCommand::Align { to, speed, at } => Some((
                speed.clone(),
                When::At(*at - self.inner.snapshot().declick),
                Some((*to, *at)),
            )),
            _ => None,
        }
        .map(|(curve, at, landing)| {
            let before = self.inner.snapshot();
            let pass = out.pass();
            let consumed = pass.and_then(|pass| {
                before
                    .slot
                    .and_then(|slot| pass.deck.slots.get(usize::from(slot.get())).copied())
            });
            let sample_rate = pass.and_then(|pass| NonZeroU32::new(pass.deck.sample_rate));
            let planned = match (at, sample_rate) {
                (When::At(frame), Some(rate)) => Some(self.inner.planned(frame, rate)),
                _ => None,
            };
            (curve, at, landing, before, consumed, sample_rate, planned)
        });
        let placement = out.pass().and_then(|pass| {
            let before = self.inner.snapshot();
            let consumed = before
                .slot
                .and_then(|slot| pass.deck.slots.get(usize::from(slot.get())).copied())?;
            match &command {
                TrackCommand::Jump { to, at } | TrackCommand::Align { to, at, .. } => {
                    let rate = NonZeroU32::new(pass.deck.sample_rate)?;
                    let planned = self.inner.planned(*at, rate);
                    Some((
                        (*to, planned),
                        *at,
                        pass.now,
                        pass.delivery,
                        before,
                        consumed,
                    ))
                }
                _ => None,
            }
        });
        let play = match &command {
            TrackCommand::Play { at } => Some(*at),
            _ => None,
        };
        let result = self.inner.apply(command, out);
        if let Some(mut entry) = traced {
            let admission =
                self.trace_entry("admission", &serde_json::json!(format!("{result:?}")), out);
            let mut observation = self.observation.lock();
            if let Some((curve, ..)) = &speed {
                let operation = if aligned { "Align" } else { "SetSpeed" };
                entry["details"][operation]["speed"] =
                    speed_trace_evidence(&result, curve, observation.speeds.len());
            }
            if let (
                Ok(Some(seq)),
                Some((curve, at, landing, before, consumed, sample_rate, planned)),
            ) = (&result, speed)
            {
                Self::record_renewal(&mut self.ticked, &mut observation, before.item, at, landing);
                let input = observation
                    .owner_inputs
                    .iter()
                    .rposition(|input| input.item.is_none_or(|item| item == before.item));
                let host_input = observation.owner_inputs.iter().rposition(|input| {
                    input.trajectory.is_some()
                        || (proposed && matches!(input.kind, LinkOwnerInputKind::Retime))
                });
                observation.speeds.push(LinkSpeed {
                    item: before.item,
                    seq: *seq,
                    curve,
                    at,
                    landing,
                    before,
                    consumed,
                    sample_rate,
                    input,
                    host_input,
                    planned,
                });
            }
            observation.timeline.push(entry);
            observation.timeline.push(admission);
        }
        let seq = result?;
        if let Some(at) = play {
            self.observation
                .lock()
                .play_requests
                .push((self.inner.snapshot().item, at));
        }
        self.record_native_seek(seq, native, seek_origin);
        if let Some(seq) = seq
            && let Some(origin) = seek_origin
        {
            self.observation
                .lock()
                .seeks
                .push((self.inner.snapshot().item, origin, seq));
        }
        if let Some(seq) = seq
            && let Some(((to, planned), at, now, delivery, before, consumed)) = placement
        {
            let item = before.item;
            let input = self
                .observation
                .lock()
                .owner_inputs
                .iter()
                .rposition(|input| input.item.is_none_or(|owner| owner == item));
            let placement = LinkPlacement {
                item,
                seq,
                aligned,
                to,
                at,
                now,
                delivery,
                before,
                consumed,
                planned,
                input,
            };
            self.observation.lock().placements.push(placement);
        }
        if loading && let Some(seq) = seq {
            self.observation
                .lock()
                .loads
                .push((self.inner.snapshot().item, seq));
        }
        Ok(seq)
    }

    fn entry(&self, bound: Bound) -> Option<SessionFrame> {
        let result = self.inner.entry(bound);
        let snapshot = self.inner.snapshot();
        self.observation.lock().timeline.push(serde_json::json!({
            "event": "entry",
            "item": u64::from(snapshot.item),
            "bound": format!("{bound:?}"),
            "frame": result.map(i64::from),
            "track": format!("{snapshot:?}"),
        }));
        result
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, out: &mut Outbox<'_>) -> Settled {
        if let TrackReceipt::Event(event) = &receipt {
            let diagnostic = match event {
                DeckEvent::UnderrunStarted { slot, item, at, .. } => Some(serde_json::json!({
                    "UnderrunStarted": {"slot": slot.get(), "item": item.as_u64(), "at": i64::from(*at)},
                })),
                DeckEvent::UnderrunEnded {
                    slot,
                    item,
                    at,
                    frames,
                    recovered: true,
                    ..
                } => Some(serde_json::json!({
                    "Underrun": {"slot": slot.get(), "item": item.as_u64(), "at": i64::from(*at), "frames": frames},
                })),
                DeckEvent::UnderrunEnded {
                    slot,
                    item,
                    at,
                    frames,
                    recovered: false,
                    ..
                } => Some(serde_json::json!({
                    "UnderrunEnded": {"slot": slot.get(), "item": item.as_u64(), "at": i64::from(*at), "frames": frames},
                })),
                _ => None,
            };
            if let Some(diagnostic) = diagnostic {
                self.trace("deck event", &diagnostic, out);
            }
        }
        if let TrackReceipt::Loaded(receipt) = &receipt {
            self.trace(
                "load receipt",
                &serde_json::json!({"seq": receipt.seq().get(), "outcome": format!("{:?}", receipt.outcome())}),
                out,
            );
        }
        if let TrackReceipt::Loaded(receipt) = &receipt
            && let Outcome::Applied {
                data: kithara_render::Dispatched::Loaded(loaded),
                ..
            } = receipt.outcome()
            && let Some(clock) = loaded.opened.pcm.next_chunk_info()
        {
            self.observation
                .lock()
                .source_clocks
                .push((self.inner.snapshot().item, clock));
        }
        let origin =
            matches!(receipt, TrackReceipt::Deck { .. }).then_some(LinkReceiptOrigin::Deck);
        if let TrackReceipt::Deck {
            seq,
            outcome: Outcome::Applied { .. },
            batch,
        } = &receipt
        {
            let snapshot = self.inner.snapshot();
            let segment = batch.commands.iter().find_map(|part| match part {
                DeckPart::Adopt { slot, segment } if Some(*slot) == snapshot.slot => Some(*segment),
                _ => None,
            });
            if let Some(segment) = segment {
                let mut observation = self.observation.lock();
                if let Some(cue) = observation.cue_curves.iter_mut().find(|cue| {
                    cue.item == snapshot.item
                        && cue.seq == *seq
                        && cue.native == Some(LinkReceiptOrigin::Deck)
                }) {
                    cue.segment = Some(segment);
                }
            }
            if batch.commands.iter().any(
                |part| matches!(part, DeckPart::Start { slot, .. } if Some(*slot) == snapshot.slot),
            ) {
                let mut observation = self.observation.lock();
                let start = (snapshot.item, *seq);
                if !observation.starts.contains(&start) {
                    observation.starts.push(start);
                }
            }
        }
        if let TrackReceipt::Deck {
            seq,
            outcome,
            batch,
        } = &receipt
        {
            let parts = batch
                .commands
                .iter()
                .filter_map(|part| match part {
                    DeckPart::Attach {
                        slot,
                        item_id,
                        segment,
                        ..
                    } => Some(
                        serde_json::json!({"Attach": {"slot": slot.get(), "item": item_id.as_u64(), "segment": segment.get()}}),
                    ),
                    DeckPart::Replace {
                        slot,
                        item_id,
                        segment,
                        ..
                    } => Some(
                        serde_json::json!({"Replace": {"slot": slot.get(), "item": item_id.as_u64(), "segment": segment.get()}}),
                    ),
                    DeckPart::Adopt { slot, segment } => Some(
                        serde_json::json!({"Adopt": {"slot": slot.get(), "segment": segment.get()}}),
                    ),
                    DeckPart::Start { slot, fade } => Some(
                        serde_json::json!({"Start": {"slot": slot.get(), "fade": format!("{fade:?}")}}),
                    ),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let applied_frame = match outcome {
                Outcome::Applied { at, .. } => Some(i64::from(*at)),
                Outcome::Rejected(_) => None,
            };
            self.trace(
                "deck receipt",
                &serde_json::json!({"seq": seq.get(), "outcome": format!("{outcome:?}"), "applied_frame": applied_frame, "parts": parts}),
                out,
            );
        }
        let settled = self.inner.settle(receipt, out);
        self.record(&settled, origin);
        settled
    }

    fn tick(&mut self, now: SessionFrame, out: &mut Outbox<'_>) {
        self.inner.tick(now, out);
        self.ticked = Some(self.observation.lock().owner_inputs.len());
        let item = self.inner.snapshot().item;
        while let Some(receipt) = self.inner.lane_receipt() {
            self.record_lane(&receipt);
            self.receipts.push_back(receipt);
        }
        let mut observation = self.observation.lock();
        let ready: Vec<_> = observation
            .cue_curves
            .iter()
            .filter_map(|cue| {
                (cue.item == item && cue.native == Some(LinkReceiptOrigin::Deck)
                && observation.placement_receipts.iter().any(|(owner, origin, receipt)| {
                    *owner == item && *origin == LinkReceiptOrigin::Deck
                        && matches!(receipt, Settled::Applied { seq, .. } if *seq == cue.seq)
                })).then_some(cue.seq)
            })
            .collect();
        for seq in ready {
            if !observation.ready_cues.contains(&(item, seq)) {
                observation.ready_cues.push((item, seq));
            }
        }
        drop(observation);
        let snapshot = self.inner.snapshot();
        if let Some(mark) = snapshot.mark
            && let Some(pass) = out.pass()
            && let Some(slot) = snapshot
                .slot
                .and_then(|slot| pass.deck.slots.get(usize::from(slot.get())))
            && slot.mark == Some(mark)
            && slot.state == SlotState::Playing
        {
            let mut observation = self.observation.lock();
            if !observation.cue_curves.iter().any(|cue| {
                cue.item == item
                    && cue
                        .consumed
                        .and_then(|slot| slot.mark)
                        .is_some_and(|first| first.lane.segment == mark.lane.segment)
            }) && let Some(index) = observation.cue_curves.iter().rposition(|cue| {
                cue.item == item
                    && cue.consumed.is_none()
                    && observation.ready_cues.contains(&(item, cue.seq))
                    && cue
                        .before
                        .mark
                        .is_none_or(|before| before.lane.segment != mark.lane.segment)
                    && cue
                        .segment
                        .is_none_or(|segment| segment == mark.lane.segment)
                    && (cue.native != Some(LinkReceiptOrigin::Deck) || cue.segment.is_some())
            }) {
                observation.cue_curves[index].consumed = Some(*slot);
            }
        }
    }

    delegate::delegate! {
        to self.inner {
            fn snapshot(&self) -> Self::Snapshot;
        }
    }
}

impl Track for ObservedTrack {
    fn cue(
        &mut self,
        position: Position,
        speed: kithara::sync::SpeedCurve,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let before = self.inner.snapshot();
        let curve = speed.clone();
        self.trace(
            "cue",
            &serde_json::json!({"position_ns": position.as_nanos().to_string(), "speed": format!("{speed:?}")}),
            out,
        );
        let seq = self.inner.cue(position, speed, out)?;
        if let Some(seq) = seq {
            let item = self.inner.snapshot().item;
            let mut observation = self.observation.lock();
            observation.cues.push((item, seq));
            let host_input = observation
                .owner_inputs
                .iter()
                .rposition(|input| input.trajectory.is_some());
            observation.cue_curves.push(LinkCue {
                item,
                seq,
                position,
                curve,
                before,
                consumed: None,
                host_input,
                native: None,
                segment: None,
            });
        }
        Ok(seq)
    }

    fn lane_receipt(&mut self) -> Option<Settled<LaneFrame>> {
        if let Some(receipt) = self.receipts.pop_front() {
            return Some(receipt);
        }
        let receipt = self.inner.lane_receipt()?;
        self.record_lane(&receipt);
        Some(receipt)
    }

    fn planned(
        &self,
        at: SessionFrame,
        sample_rate: NonZeroU32,
    ) -> Result<(Position, f64), PlayError> {
        let result = self.inner.planned(at, sample_rate);
        self.observation.lock().timeline.push(serde_json::json!({
            "event": "planned",
            "item": u64::from(self.inner.snapshot().item),
            "at": i64::from(at),
            "sample_rate": sample_rate.get(),
            "result": format!("{result:?}"),
            "track": format!("{:?}", self.inner.snapshot()),
        }));
        result
    }

    fn seek(&mut self, to: Position, out: &mut Outbox<'_>) -> Result<Option<SeekBatch>, PlayError> {
        let command = TrackCommand::Seek { to };
        let traced = self.trace_command(&command, out);
        let native = self.native_seek(&command);
        let result = self.inner.seek(to, out);
        if let Some(entry) = traced {
            let admission =
                self.trace_entry("admission", &serde_json::json!(format!("{result:?}")), out);
            let mut observation = self.observation.lock();
            observation.timeline.push(entry);
            observation.timeline.push(admission);
        }
        let batch = result?;
        if let Some(batch) = batch {
            let origin = match batch {
                SeekBatch::Deck(_) => LinkReceiptOrigin::Deck,
                SeekBatch::Lane(_) => LinkReceiptOrigin::Lane,
            };
            self.record_native_seek(Some(batch.seq()), native, Some(origin));
            self.observation
                .lock()
                .seeks
                .push((self.inner.snapshot().item, origin, batch.seq()));
        }
        Ok(batch)
    }

    delegate::delegate! {
        to self.inner {
            fn wants_output(&self) -> bool;
            fn pending_outside_tempo(&self) -> bool;
            fn admit(&mut self, change: TrackSettingsChange, at: When<SessionFrame>, out: &Outbox<'_>) -> Result<Option<usize>, PlayError>;
            fn projected(&self) -> TrackSettings;
            fn source_request(&self) -> Option<Seq>;
            fn source_closed(&self) -> bool;
            fn prepared_speed(&self) -> Option<&kithara::sync::SpeedCurve>;
            fn prepare_entry(&mut self, at: SessionFrame, out: &mut Outbox<'_>) -> Result<bool, PlayError>;
            fn planned_law(&self, at: SessionFrame) -> Result<kithara::sync::SpeedCurve, PlayError>;
            fn planned_end(&self, sample_rate: NonZeroU32) -> Result<Option<SessionFrame>, PlayError>;
            fn seek_applied(&mut self, seq: Seq) -> Option<bool>;
            fn finish_group(&mut self, result: Result<Seq, &mut Vec<DeckPart>>);
        }
    }
}

pub struct LinkedQueueHandle<S>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    id: DeckId,
    control: QueueControl<S>,
    observation: Arc<Mutex<LinkObservation>>,
    commands: Arc<Mutex<LinkProbes<S>>>,
}

impl<S> Clone for LinkedQueueHandle<S>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            control: self.control.clone(),
            observation: Arc::clone(&self.observation),
            commands: Arc::clone(&self.commands),
        }
    }
}

impl<S> LinkedQueueHandle<S>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    pub fn observe<Value>(&self, read: impl FnOnce(&LinkObservation) -> Value) -> Value {
        read(&self.observation.lock())
    }

    /// Holds the next shared tempo vote in this deck instead of handing it to the lane.
    ///
    /// The linked participant still plans and takes the vote. The lane never
    /// prepares it, so the publication stays
    /// [`kithara_command::PublicationState::Preparing`] until the test releases
    /// or drops the vote.
    pub fn hold_tempo_vote(&self) {
        self.observation.lock().hold_tempo_vote = true;
    }

    /// Records the next shared tempo vote's decision and still delivers the vote.
    pub fn watch_tempo_vote(&self) {
        let mut observation = self.observation.lock();
        observation.watch_tempo_vote = true;
        observation.publication = None;
    }

    /// The publication decision captured while a vote is watched or held.
    #[must_use]
    pub fn publication_guard(&self) -> Option<PublicationGuard> {
        self.observation.lock().publication.clone()
    }

    /// Drops the held vote. Dropping the participant aborts the unpublished decision.
    pub fn refuse_tempo_vote(&self) {
        let mut observation = self.observation.lock();
        observation.hold_tempo_vote = false;
        observation.held_vote = None;
        observation.held_votes.clear();
    }

    /// Hands the held vote to the lane on the next owner drain.
    pub fn release_tempo_vote(&self) {
        let mut observation = self.observation.lock();
        observation.hold_tempo_vote = false;
        let Some((item, speed, at)) = observation.held_vote.take() else {
            return;
        };
        let Some(participant) = observation.held_votes.pop() else {
            return;
        };
        observation.release_vote = Some((
            item,
            TrackCommand::ProposeSpeed {
                speed,
                at,
                participant,
            },
        ));
    }

    /// The lane refusal recorded when a released vote arrived after its frame.
    #[must_use]
    pub fn tempo_vote_refusal(&self) -> Option<PlayError> {
        self.observation.lock().vote_refusal.clone()
    }

    pub fn probe(&self, command: LinkProbeCommand<S>) {
        let wake = {
            let mut probes = self.commands.lock();
            probes.commands.push(command);
            probes.wake.clone()
        };
        if let Some(wake) = wake {
            wake.wake();
        }
    }

    /// Queues a synchronized snapshot and outcome query for the next owner drain pass.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn queue_snapshot_with<R>(
        &self,
        read: impl FnOnce(&LinkObservation, Vec<(LinkedSnapshot<TrackSnapshot>, SlotSnapshot)>) -> R
        + Send
        + 'static,
    ) -> kithara::platform::sync::mpsc::Receiver<R>
    where
        R: Send + 'static,
    {
        let (answer, reply) = kithara::platform::sync::mpsc::channel();
        self.probe(LinkProbeCommand::ReadSnapshot {
            read: Box::new(move |observation, snapshot| {
                drop(answer.send(read(observation, snapshot)));
            }),
        });
        reply
    }

    pub async fn read_snapshot(&self) -> Vec<(LinkedSnapshot<TrackSnapshot>, SlotSnapshot)> {
        self.read_snapshot_with(|_, snapshot| snapshot).await
    }

    /// Read tracks and their recorded outcomes in the same owner pass.
    pub async fn read_snapshot_with<R>(
        &self,
        read: impl FnOnce(&LinkObservation, Vec<(LinkedSnapshot<TrackSnapshot>, SlotSnapshot)>) -> R
        + Send
        + 'static,
    ) -> R
    where
        R: Send + 'static,
    {
        let (answer, reply) = oneshot::channel();
        self.probe(LinkProbeCommand::ReadSnapshot {
            read: Box::new(move |observation, snapshot| {
                drop(answer.send(read(observation, snapshot)));
            }),
        });
        reply
            .await
            .expect("Linked snapshot query reaches its owner")
    }

    pub fn track_snapshot(&self, item: TrackId) -> Option<LinkedSnapshot<TrackSnapshot>> {
        self.observe(|observation| {
            observation
                .tracks
                .iter()
                .find(|track| track.track.item == item)
                .cloned()
        })
    }

    delegate::delegate! {
        to self {
            #[field(id)]
            pub const fn id(&self) -> DeckId;
            #[field(&control)]
            pub const fn control(&self) -> &QueueControl<S>;
        }
    }
}

impl<S> Deref for LinkedQueueHandle<S>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    type Target = QueueControl<S>;

    fn deref(&self) -> &Self::Target {
        &self.control
    }
}

struct ObservedQueue<S>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    inner: LinkedQueue<S>,
    preparing: Option<(usize, PublicationGuard)>,
    observation: Arc<Mutex<LinkObservation>>,
    commands: Arc<Mutex<LinkProbes<S>>>,
}

fn record_consumed_slot(
    capture: &mut LinkCapture,
    now: SessionFrame,
    item: TrackId,
    slot: kithara_render::bridge::Slot,
    snapshot: SlotSnapshot,
) {
    if let (Some(mark), Some(source)) = (snapshot.mark, snapshot.source) {
        assert_eq!(
            mark.lane.segment, source.segment,
            "consumed segment custody"
        );
    }
    let duplicate = capture
        .consumed
        .iter()
        .rev()
        .take_while(|(at, ..)| *at == now)
        .any(|(_, owner, seat, prior)| *owner == item && *seat == slot && *prior == snapshot);
    if !duplicate {
        assert!(
            capture.consumed.len() < 65_536,
            "bounded queue-crossfade capture"
        );
        capture.consumed.push((now, item, slot, snapshot));
    }
}

fn push_unique_slot<const N: usize>(
    slots: &mut [kithara_render::bridge::Slot; N],
    len: &mut usize,
    overflow: &mut Vec<kithara_render::bridge::Slot>,
    slot: kithara_render::bridge::Slot,
) {
    assert!(
        !slots[..*len].contains(&slot) && !overflow.contains(&slot),
        "a consumed slot must have one active Queue owner"
    );
    if *len < N {
        slots[*len] = slot;
        *len += 1;
    } else {
        overflow.push(slot);
    }
}

impl<S> ObservedQueue<S>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    fn capture_native(&self, receipt: &TrackReceipt<'_>) {
        if let TrackReceipt::Deck {
            seq,
            outcome: Outcome::Applied { at, .. },
            batch,
            ..
        } = receipt
        {
            let owners: Vec<_> = self
                .inner
                .tracks_active()
                .filter_map(|track| {
                    let track = track.snapshot().track;
                    track.slot.map(|slot| (slot, track.item))
                })
                .collect();
            if let Some(capture) = self.observation.lock().capture.as_mut() {
                for part in &batch.commands {
                    let slot = match part {
                        DeckPart::Adopt { slot, .. }
                        | DeckPart::Start { slot, .. }
                        | DeckPart::Fade { slot, .. } => *slot,
                        DeckPart::Replace { .. } => {
                            panic!("five-item automatic queue must not replace an occupied slot")
                        }
                        _ => continue,
                    };
                    let candidates: Vec<_> =
                        owners.iter().filter(|(seat, _)| *seat == slot).collect();
                    assert_eq!(candidates.len(), 1, "one native batch owner per slot");
                    let item = candidates[0].1;
                    match part {
                        DeckPart::Adopt { segment, .. } => {
                            let entry = (item, slot, *at, segment.get(), seq.get());
                            if !capture.segments.contains(&entry) {
                                assert!(
                                    capture.segments.len() < 16,
                                    "bounded native segment custody"
                                );
                                capture.segments.push(entry);
                            }
                        }
                        DeckPart::Start { fade, .. } => {
                            let entry = (item, slot, *at, *fade);
                            if !capture.starts.contains(&entry) {
                                assert!(capture.starts.len() < 5, "five automatic starts");
                                capture.starts.push(entry);
                            }
                        }
                        DeckPart::Fade {
                            envelope: settings,
                            dir,
                            ..
                        } => {
                            let entry = (item, slot, *at, settings.settings(), *dir);
                            if !capture.fades.contains(&entry) {
                                assert!(capture.fades.len() < 8, "four queue fade pairs");
                                capture.fades.push(entry);
                            }
                        }
                        _ => unreachable!("matched capture part"),
                    }
                }
            }
        }
    }

    fn capture_terminal(&self, receipt: &TrackReceipt<'_>) {
        if let TrackReceipt::Event(event) = receipt {
            let boundary = match event {
                DeckEvent::Faded { slot, at } => Some((*slot, *at, true)),
                DeckEvent::Ended { slot, at } => Some((*slot, *at, false)),
                _ => None,
            };
            if let Some((slot, at, faded)) = boundary {
                let owners: Vec<_> = self
                    .inner
                    .tracks_active()
                    .filter_map(|track| {
                        let snapshot = track.snapshot().track;
                        (snapshot.slot == Some(slot)).then_some(snapshot.item)
                    })
                    .collect();
                if let Some(capture) = self.observation.lock().capture.as_mut() {
                    assert_eq!(owners.len(), 1, "a terminal slot retains one native owner");
                    let entries = if faded {
                        &mut capture.faded
                    } else {
                        &mut capture.ended
                    };
                    let entry = (owners[0], slot, at);
                    if !entries.contains(&entry) {
                        assert!(entries.len() < 5, "five native track boundaries");
                        entries.push(entry);
                    }
                }
            } else if matches!(
                event,
                DeckEvent::Failed { .. }
                    | DeckEvent::UnderrunStarted { .. }
                    | DeckEvent::UnderrunEnded { .. }
            ) && let Some(capture) = self.observation.lock().capture.as_mut()
            {
                assert!(capture.faults.len() < 16, "bounded queue fault evidence");
                capture.faults.push(*event);
            }
        }
    }

    fn publish(&self) {
        self.observation.lock().tracks = self.inner.tracks_active().map(Player::snapshot).collect();
    }

    fn publish_consumed(&self, pass: DeckPass<'_>) {
        self.publish_observation(pass, false);
    }

    fn publish_observation(&self, pass: DeckPass<'_>, publish_tracks: bool) {
        let mut slots = [kithara_render::bridge::Slot::new(0); 8];
        let mut slot_len = 0usize;
        let mut slot_overflow = Vec::new();
        let mut observation = self.observation.lock();
        {
            let LinkObservation {
                mixer,
                consumed_rate,
                consumed,
                capture,
                tracks,
                ..
            } = &mut *observation;
            if let Some(mixer) = mixer.as_mut() {
                mixer.clone_from(pass.deck);
            }
            *consumed_rate = NonZeroU32::new(pass.deck.sample_rate);
            consumed.clear();
            if publish_tracks {
                tracks.clear();
            }
            for track in self.inner.tracks_active() {
                let snapshot = track.snapshot();
                if let Some(slot) = snapshot.track.slot {
                    if capture.is_some() {
                        push_unique_slot(&mut slots, &mut slot_len, &mut slot_overflow, slot);
                    }
                    if let Some(slot_snapshot) =
                        pass.deck.slots.get(usize::from(slot.get())).copied()
                    {
                        let item = snapshot.track.item;
                        consumed.push((item, slot_snapshot));
                        if let Some(capture) = capture.as_mut() {
                            record_consumed_slot(capture, pass.now, item, slot, slot_snapshot);
                        }
                    }
                }
                if publish_tracks {
                    tracks.push(snapshot);
                }
            }
        }
        drop(observation);
    }

    fn publish_pass(&self, pass: DeckPass<'_>) {
        self.publish_observation(pass, true);
    }

    fn deliver_released_vote(&mut self, out: &mut Outbox<'_>) {
        let release = self.observation.lock().release_vote.take();
        let Some((item, command)) = release else {
            return;
        };
        let Some(track) = self
            .inner
            .tracks_mut()
            .find(|track| track.snapshot().track.item == item)
        else {
            return;
        };
        if let Err(error) = track.apply(command, out) {
            self.observation.lock().vote_refusal = Some(error);
        }
    }
}

impl<S> DeckControl for ObservedQueue<S>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    type Control = QueueControl<S>;

    fn control(&self) -> Self::Control {
        self.inner.control()
    }
}

impl<S> HostedDeck<S> for ObservedQueue<S>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    fn accept_tempo(&mut self, trajectory: &TempoTrajectory) {
        let mut observation = self.observation.lock();
        if let Some((index, _)) = self.preparing.take().filter(|(_, decision)| {
            decision.state() == kithara_command::PublicationState::Published
        }) {
            observation.owner_inputs[index].trajectory = Some(trajectory.clone());
        } else {
            observation.owner_inputs.push(LinkOwnerInput {
                item: None,
                at: None,
                trajectory: Some(trajectory.clone()),
                kind: LinkOwnerInputKind::Retime,
            });
        }
        drop(observation);
        self.inner.accept_tempo(trajectory);
    }

    fn drain(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        self.publish_consumed(pass);
        self.inner.drain(pass, out);
        self.deliver_released_vote(out);
        let commands = std::mem::take(&mut self.commands.lock().commands);
        for command in commands {
            match command {
                LinkProbeCommand::ReadSnapshot { read } => {
                    let snapshot = self
                        .inner
                        .tracks_active()
                        .filter_map(|track| {
                            let snapshot = track.snapshot();
                            let slot = snapshot.track.slot?;
                            let consumed = pass.deck.slots.get(usize::from(slot.get())).copied()?;
                            Some((snapshot, consumed))
                        })
                        .collect();
                    read(&self.observation.lock(), snapshot);
                }
                LinkProbeCommand::Track { item, command } => {
                    let track = self
                        .inner
                        .tracks_mut()
                        .find(|track| track.snapshot().track.item == item)
                        .expect("probe targets an active track");
                    if let Some(seq) = track
                        .apply(command, out)
                        .expect("real track command admitted")
                    {
                        self.observation.lock().commands.push((item, seq));
                    }
                }
                LinkProbeCommand::Incoming { item, source, cue } => {
                    self.inner.factory_mut().set_synced(true);
                    self.inner
                        .apply(
                            QueueCommand::Append {
                                id: item,
                                source,
                                position: Position::ZERO,
                            },
                            out,
                        )
                        .expect("append incoming track");
                    self.inner
                        .apply(
                            QueueCommand::Select {
                                id: item,
                                transition: Transition::None,
                            },
                            out,
                        )
                        .expect("select incoming track");
                    if let Some(cue) = cue {
                        let track = self
                            .inner
                            .tracks_mut()
                            .find(|track| track.snapshot().track.item == item)
                            .expect("selected incoming track");
                        track
                            .apply(TrackCommand::Seek { to: cue }, out)
                            .expect("incoming cue waits for its grid");
                    }
                }
            }
        }
        self.publish();
    }

    fn hold(&mut self, waker: Waker) {
        self.commands.lock().wake = Some(waker.clone());
        self.inner.hold(waker);
    }

    fn prepare_tempo(
        &mut self,
        proposal: &mut kithara::play::TempoProposal<'_>,
        out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        if let Some(decision) = proposal.participants.last().map(Participant::guard) {
            let mut observation = self.observation.lock();
            let index = observation.owner_inputs.len();
            observation.owner_inputs.push(LinkOwnerInput {
                item: None,
                at: Some(proposal.at),
                trajectory: None,
                kind: LinkOwnerInputKind::Retime,
            });
            drop(observation);
            self.preparing = Some((index, decision));
        }
        self.inner.prepare_tempo(proposal, out)
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        if let TrackReceipt::Loaded(receipt) = &receipt {
            let verdict = match receipt.outcome() {
                Outcome::Applied { .. } => LinkVerdict::Applied,
                Outcome::Rejected(Rejection::Refused(LoadRefusal::Capacity { .. })) => {
                    LinkVerdict::Capacity
                }
                Outcome::Rejected(Rejection::Refused(LoadRefusal::Cancelled)) => {
                    LinkVerdict::Cancelled
                }
                Outcome::Rejected(_) => LinkVerdict::Refused,
            };
            self.observation
                .lock()
                .dispatcher
                .push((receipt.seq(), verdict));
        }
        if let TrackReceipt::Deck { seq, outcome, .. } = &receipt {
            let verdict = match outcome {
                Outcome::Applied { .. } => LinkVerdict::Applied,
                Outcome::Rejected(Rejection::Stale) => LinkVerdict::Stale,
                Outcome::Rejected(_) => LinkVerdict::Refused,
            };
            self.observation.lock().deck.push((*seq, verdict));
        }
        let capturing = self.observation.lock().capture.is_some();
        if capturing {
            self.capture_native(&receipt);
            self.publish_consumed(pass);
            self.capture_terminal(&receipt);
        }
        HostedDeck::settle(&mut self.inner, receipt, pass, out);
        self.publish_pass(pass);
    }

    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        HostedDeck::tick(&mut self.inner, pass, out);
        self.publish_pass(pass);
    }

    delegate::delegate! {
        to self.inner {
            fn tempo_bounds(&self, pass: DeckPass<'_>) -> kithara::play::TempoBounds;
            fn wants_output(&self) -> bool;
            fn worker(&self) -> Option<&PlayWorker<S>>;
            fn resource_prep(&self) -> Option<&ResourcePrep<S>>;
            fn mixer_config(&self) -> DeckMixerConfig;
            fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn release(&mut self);
        }
    }
}

impl<S> Player for ObservedQueue<S>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    type Command = QueueCommand<S>;
    type Snapshot = kithara::queue::QueueSnapshot<S>;

    fn apply(
        &mut self,
        command: Self::Command,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let seq = Player::apply(&mut self.inner, command, out)?;
        self.publish();
        Ok(seq)
    }

    fn entry(&self, bound: Bound) -> Option<SessionFrame> {
        Player::entry(&self.inner, bound)
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, out: &mut Outbox<'_>) -> Settled {
        let settled = Player::settle(&mut self.inner, receipt, out);
        self.publish();
        settled
    }

    fn snapshot(&self) -> Self::Snapshot {
        Player::snapshot(&self.inner)
    }

    fn tick(&mut self, now: SessionFrame, out: &mut Outbox<'_>) {
        Player::tick(&mut self.inner, now, out);
        self.publish();
    }
}

impl<S> LinkedPlayer for ObservedQueue<S>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    fn grid(&mut self, answer: GridAnswer, out: &mut Outbox<'_>) {
        self.observation.lock().owner_inputs.push(LinkOwnerInput {
            item: Some(answer.item),
            at: None,
            trajectory: None,
            kind: LinkOwnerInputKind::Grid {
                answer: Box::new(answer.clone()),
            },
        });
        LinkedPlayer::grid(&mut self.inner, answer, out);
        self.publish();
    }

    fn lane_room(&self) -> usize {
        LinkedPlayer::lane_room(&self.inner)
    }

    fn lead(&self, delivery: FrameCount) -> Option<FrameCount> {
        LinkedPlayer::lead(&self.inner, delivery)
    }

    fn realign(&mut self, trajectory: &TempoTrajectory, at: SessionFrame, out: &mut Outbox<'_>) {
        self.observation.lock().owner_inputs.push(LinkOwnerInput {
            item: None,
            at: Some(at),
            trajectory: Some(trajectory.clone()),
            kind: LinkOwnerInputKind::Realign,
        });
        LinkedPlayer::realign(&mut self.inner, trajectory, at, out);
        self.publish();
    }

    fn retime(
        &mut self,
        trajectory: &TempoTrajectory,
        frames: &[SessionFrame],
        out: &mut Outbox<'_>,
    ) {
        self.observation
            .lock()
            .owner_inputs
            .extend(frames.iter().map(|at| LinkOwnerInput {
                item: None,
                at: Some(*at),
                trajectory: Some(trajectory.clone()),
                kind: LinkOwnerInputKind::Retime,
            }));
        LinkedPlayer::retime(&mut self.inner, trajectory, frames, out);
        self.publish();
    }

    fn scope_parts(&self) -> usize {
        LinkedPlayer::scope_parts(&self.inner)
    }

    fn sync(&mut self, on: bool, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError> {
        let (input, start) = {
            let mut observation = self.observation.lock();
            let input = observation.owner_inputs.len();
            let start = observation.placements.len();
            observation.owner_inputs.push(LinkOwnerInput {
                item: None,
                at: out.pass().map(|pass| pass.now),
                trajectory: None,
                kind: LinkOwnerInputKind::Sync { on },
            });
            drop(observation);
            (input, start)
        };
        let seq = LinkedPlayer::sync(&mut self.inner, on, out)?;
        let tracks = self.inner.tracks_active().map(Player::snapshot).collect();
        {
            let mut observation = self.observation.lock();
            let end = observation.placements.len();
            observation.sync_requests.push(LinkSyncRequest {
                on,
                seq,
                input,
                tracks,
                placements: start..end,
            });
        }
        self.publish();
        Ok(seq)
    }

    fn synced(&self) -> bool {
        LinkedPlayer::synced(&self.inner)
    }
}

impl<S> OfflineHostHarness<S, LinkedOwner<S>>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    pub async fn insert_linked(
        &self,
        queue: LinkedQueue<S>,
        observation: Arc<Mutex<LinkObservation>>,
    ) -> Result<LinkedQueueHandle<S>, PlayError> {
        insert_linked_deck(self, queue, observation).await
    }
}

impl<S> OfflineHostHarness<S, PublicationOwner<LinkedOwner<S>>>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    pub async fn insert_linked(
        &self,
        queue: LinkedQueue<S>,
        observation: Arc<Mutex<LinkObservation>>,
    ) -> Result<LinkedQueueHandle<S>, PlayError> {
        insert_linked_deck(self, queue, observation).await
    }
}

async fn insert_linked_deck<S, O>(
    host: &OfflineHostHarness<S, O>,
    queue: LinkedQueue<S>,
    observation: Arc<Mutex<LinkObservation>>,
) -> Result<LinkedQueueHandle<S>, PlayError>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    O: HostOwner<S, Deck = LinkedHostDeck<S>>
        + HostRegistration<S, ObservedQueue<S>, dyn LinkedDeck<S>>,
{
    host.with(move |host| {
        let commands = Arc::new(Mutex::new(LinkProbes {
            commands: Vec::new(),
            wake: None,
        }));
        let deck = host.insert(ObservedQueue {
            inner: queue,
            preparing: None,
            observation: observation.clone(),
            commands: commands.clone(),
        })?;
        Ok(LinkedQueueHandle {
            id: deck.id(),
            control: deck.control().clone(),
            observation,
            commands,
        })
    })
    .await
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[kithara::test]
    fn speed_trace_preserves_admitted_and_rejected_inputs() {
        let (posts, _mailbox) = kithara_command::mailbox::<(), ()>();
        let seq = posts.post(()).expect("real command identity").seq();
        let curve = kithara::sync::SpeedCurve::ApproachSteps(
            vec![(
                0,
                kithara::signal::ExponentialApproach::new(0.9, 1.1, 240.0)
                    .expect("finite command curve"),
            )]
            .into(),
        );
        assert_eq!(
            speed_trace_evidence(&Ok(Some(seq)), &curve, 7),
            serde_json::json!({"input": 7})
        );
        for result in [Ok(None), Err(PlayError::Closed)] {
            assert_eq!(
                speed_trace_evidence(&result, &curve, 7),
                serde_json::json!(format!("{curve:?}"))
            );
        }
        let item = TrackId::allocate();
        let track: ObservedTrack =
            ObservedFactory::new(Arc::new(Mutex::new(LinkObservation::default())))
                .track(PlayerConfig {
                    item,
                    slot: None,
                    settings: TrackSettings::default(),
                })
                .expect("diagnostic owner track");
        let entry = serde_json::json!({
            "event": "command", "item": u64::from(item),
            "details": {"SetSpeed": {"speed": {"input": 0}}},
        });
        let observation = LinkObservation {
            timeline: vec![entry.clone()],
            speeds: vec![LinkSpeed {
                item,
                seq,
                curve: curve.clone(),
                at: When::Next,
                landing: None,
                before: track.snapshot(),
                consumed: None,
                sample_rate: None,
                input: None,
                host_input: None,
                planned: None,
            }],
            ..LinkObservation::default()
        };
        let standalone = observation.timeline_evidence().collect::<Vec<_>>();
        assert_eq!(
            standalone[0]["details"]["SetSpeed"]["speed"],
            serde_json::json!(format!("{curve:?}"))
        );
        assert_eq!(
            observation.timeline[0], entry,
            "diagnostic expansion does not mutate retained facts"
        );
    }
}
