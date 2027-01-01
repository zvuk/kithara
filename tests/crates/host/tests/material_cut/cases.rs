use std::{
    num::{NonZeroU32, NonZeroUsize},
    task::Waker,
};

use kithara::{
    command::{Seq, Target},
    events::TrackId,
    platform::{
        sync::{Arc, Mutex},
        time::{Duration, Instant, sleep},
    },
    play::{
        Bound, DeckControl, DeckMixerConfig, DeckPass, HostedDeck, Outbox, PlayError, PlayWorker,
        Player, ResourcePrep, TempoBounds, TempoProposal, TempoTrajectory, Track, TrackReceipt,
        TrackStatus,
    },
    queue::{Queue, QueueCommand, QueueConfig, QueueControl, TrackSource, Transition},
    render::bridge::{DeckSnapshot, SlotState},
    signal::AudioSpec,
};
use kithara_integration_tests::{
    bufpool_ext::TestPools,
    memory_asset_store,
    mock::PcmDeck,
    offline::{LOCAL_LOAD_DEADLINE, OfflinePlayer, OfflinePlayerOptions, append_source_loaded},
};
use num_traits::AsPrimitive;

use super::waveform::{Cut, ENTRIES, Frame, HEADS, Law, OLD};

type Control = QueueControl<TestPools>;
type Source = TrackSource<TestPools>;
type Command = QueueCommand<TestPools>;

const CALLBACK: usize = 37;
const SEEKS_MS: [u64; 3] = [500, 750, 1_000];

#[derive(Default)]
struct Seen {
    deck: DeckSnapshot,
    busy: bool,
    ready: Vec<Duration>,
}

struct Probe {
    queue: Queue<TestPools>,
    seen: Arc<Mutex<Seen>>,
}

impl Probe {
    fn observe(&self, pass: DeckPass<'_>) {
        let mut seen = self.seen.lock();
        seen.deck.clone_from(pass.deck);
        seen.busy = false;
        for track in self.queue.tracks_active() {
            let snapshot = track.snapshot();
            let waiting = matches!(snapshot.status, TrackStatus::Loading | TrackStatus::Loaded);
            if !waiting && !matches!(snapshot.status, TrackStatus::Playing { .. }) {
                continue;
            }
            let busy = track.source_request().is_some()
                || snapshot.pending_lane
                || track.entry(Bound::AtOrAfter(pass.now)).is_none();
            let adopting = snapshot.attached
                && snapshot.pending_lane
                && snapshot.slot.is_some_and(|slot| {
                    let binding = pass.deck.slots.get(slot.index()).and_then(|s| s.binding);
                    binding.is_none_or(|bound| bound.segment() != snapshot.segment)
                });
            seen.busy |= busy && !adopting;
            if !busy && waiting && !seen.ready.contains(&snapshot.position) {
                seen.ready.push(snapshot.position);
            }
        }
    }
}

impl DeckControl for Probe {
    type Control = Control;

    fn control(&self) -> Control {
        self.queue.control()
    }
}

impl HostedDeck<TestPools> for Probe {
    fn drain(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        self.queue.drain(pass, out);
        self.observe(pass);
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        HostedDeck::settle(&mut self.queue, receipt, pass, out);
        self.observe(pass);
    }

    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        HostedDeck::tick(&mut self.queue, pass, out);
        self.observe(pass);
    }

    delegate::delegate! {
        to self.queue {
            fn accept_tempo(&mut self, trajectory: &TempoTrajectory);
            fn tempo_bounds(&self, pass: DeckPass<'_>) -> TempoBounds;
            fn prepare_tempo(&mut self, proposal: &mut TempoProposal<'_>, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn wants_output(&self) -> bool;
            fn worker(&self) -> Option<&PlayWorker<TestPools>>;
            fn resource_prep(&self) -> Option<&ResourcePrep<TestPools>>;
            fn mixer_config(&self) -> DeckMixerConfig;
            fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn hold(&mut self, waker: Waker);
            fn release(&mut self);
        }
    }
}

fn uri(source: &Source) -> String {
    source.uri().expect("fixture URI").to_owned()
}

fn deck(spec: AudioSpec, marker: Frame, head: Frame, seek_ms: u64) -> PcmDeck {
    let span = |ms| {
        let length = Duration::from_millis(ms);
        spec.frames_for(length).expect("fixture span").get()
    };
    let start = span(seek_ms);
    let mut frames = vec![head; span(1_400)];
    frames[start..start + span(200)].fill(marker);
    PcmDeck::from_interleaved(spec, frames.as_flattened())
}

struct Witness {
    attachment: Seq,
    entry: i64,
    media: u64,
}

struct Rig {
    harness: OfflinePlayer,
    queue: Control,
    seen: Arc<Mutex<Seen>>,
    decks: Vec<PcmDeck>,
    id: TrackId,
    law: Law,
    spec: AudioSpec,
    base: i64,
    pcm: Vec<f32>,
    witnesses: Vec<Witness>,
    published: Vec<(u64, String, usize)>,
}

impl Rig {
    async fn open(rate: u32, slots: usize, neighbor: bool) -> Self {
        let spec = AudioSpec::stereo(NonZeroU32::new(rate).expect("nonzero rate"));
        let options = OfflinePlayerOptions::builder()
            .crossfade_duration(0.0)
            .block_on_underrun(true)
            .output_block_frames(NonZeroU32::new(64).expect("callback size"))
            .build();
        let harness = OfflinePlayer::with_sample_rate(options, rate).await;
        let capacity = NonZeroUsize::new(slots).expect("nonzero slots");
        let mixer = DeckMixerConfig::builder().slots(capacity).build();
        let config = QueueConfig::builder()
            .action_at_item_end(kithara::queue::ActionAtItemEnd::None)
            .prep(harness.resource_prep().clone())
            .store(memory_asset_store())
            .mixer(mixer)
            .build();
        let queue = Queue::new(config);
        let seen = Arc::new(Mutex::new(Seen::default()));
        let probe = Probe {
            queue,
            seen: Arc::clone(&seen),
        };
        let queue = harness.insert_control(probe).await;
        let first = deck(spec, OLD, OLD, 0);
        let id = append_source_loaded(&harness, &queue, first.source()).await;
        let mut rig = Self {
            harness,
            queue,
            seen,
            decks: vec![first],
            id,
            law: Law::new(rate),
            spec,
            base: 0,
            pcm: Vec::new(),
            witnesses: Vec::new(),
            published: Vec::new(),
        };
        if neighbor {
            let (source, _) = rig.incoming(0);
            let _next = append_source_loaded(&rig.harness, &rig.queue, source).await;
        }
        let transition = Transition::None;
        rig.admit(vec![Command::Select { id, transition }]).await;
        for _ in 0..8 {
            rig.harness.render(512).await;
            rig.settle().await;
        }
        let warm = rig.seen.lock().deck.clone();
        assert_eq!(warm.slots.len(), slots);
        rig.base = i64::from(warm.at);
        rig.observe();
        assert_eq!(rig.witnesses.len(), 1, "the first material sounds");
        rig.capture(rig.law.context).await;
        rig
    }

    async fn settle(&self) {
        let tick = |queue: &Control| {
            queue.tick().expect("tick the probed queue");
            queue.tick().expect("publish the probed state");
        };
        let started = Instant::now();
        loop {
            self.harness.run(&self.queue, tick).await;
            if !self.seen.lock().busy {
                return;
            }
            let waited = started.elapsed();
            assert!(waited < LOCAL_LOAD_DEADLINE, "material is not ready");
            sleep(Duration::from_millis(1)).await;
        }
    }

    async fn capture(&mut self, frames: usize) {
        let block = self.harness.render(frames).await;
        assert_eq!(block.len(), frames * 2, "complete capture");
        self.pcm.extend(block);
        self.settle().await;
        self.observe();
    }

    async fn advance(&mut self, cuts: usize) {
        for _ in 0..(cuts * self.law.limit).div_ceil(CALLBACK) {
            self.capture(CALLBACK).await;
        }
        self.capture(self.law.ramp + self.law.context).await;
    }

    fn observe(&mut self) {
        let now = self.pcm.len() / 2;
        let slots = self.seen.lock().deck.slots.clone();
        let mut playing = slots.iter().filter(|s| s.state == SlotState::Playing);
        let slot = playing.next();
        assert!(playing.next().is_none(), "two materials sound together");
        let last = self.witnesses.last().map(|witness| witness.attachment);
        if let Some(slot) = slot
            && let Some(binding) = slot.binding
            && let (Some(mark), Some(source)) = (slot.mark, slot.source)
            && mark.lane.frame > 0
            && last != Some(binding.attachment())
        {
            assert_eq!(source.segment, binding.segment());
            assert_eq!(mark.lane.segment, binding.segment());
            let zero = source.media_origin.expect("media origin");
            let media = mark.position.saturating_sub(zero);
            let media = self.spec.frame_at(media).expect("media frame");
            let played: i64 = mark.lane.frame.as_();
            self.witnesses.push(Witness {
                attachment: binding.attachment(),
                entry: i64::from(mark.session) - played - self.base,
                media: media - mark.lane.frame,
            });
        }
        if let Some((id, origin)) = self.queue.current_signal_origin()
            && self.published.last().is_none_or(|last| last.0 != origin)
        {
            let source = self.queue.track_source(id).expect("accepted source");
            self.published.push((origin, uri(&source), now));
        }
    }

    async fn admit(&self, commands: Vec<Command>) {
        let admit = move |queue: &Control| {
            let post = |command| queue.post(command).expect("post command");
            let tickets: Vec<_> = commands.into_iter().map(post).collect();
            for ticket in tickets {
                let deadline = Instant::now() + Duration::from_secs(3);
                let answer = ticket.wait_until(deadline).ok();
                let result = answer.expect("admission answers before any render");
                result.expect("command admitted");
            }
        };
        self.harness.run(&self.queue, admit).await;
        self.settle().await;
    }

    fn incoming(&mut self, index: usize) -> (Source, Duration) {
        let next = deck(self.spec, ENTRIES[index], HEADS[index], SEEKS_MS[index]);
        let source = next.source();
        self.decks.push(next);
        (source, Duration::from_millis(SEEKS_MS[index]))
    }

    async fn replace(&mut self, count: usize, separate: bool, id: TrackId) -> Vec<Cut> {
        let before = self.queue.current_signal_origin();
        let mut commands = Vec::new();
        let mut expected = vec![uri(&self.decks[0].source())];
        for index in 0..count {
            let (source, to) = self.incoming(index);
            expected.push(uri(&source));
            commands.push(if index == 0 && id != self.id {
                QueueCommand::ReplaceAt { index, id, source }
            } else {
                QueueCommand::ReplaceSource { id, source }
            });
            commands.push(QueueCommand::Seek { to });
        }
        if separate {
            for command in commands {
                self.admit(vec![command]).await;
            }
        } else {
            self.admit(commands).await;
        }
        assert_eq!(self.queue.current_signal_origin(), before);
        self.observe();
        assert_eq!((self.witnesses.len(), self.published.len()), (1, 1));
        let source = self.queue.track_source(id).expect("accepted source");
        assert_eq!(uri(&source), expected[usize::from(id != self.id)]);

        self.advance(count).await;
        let cuts = self.law.accept(&self.pcm, &ENTRIES[..count]);
        let order = self.published.iter().map(|seen| &seen.1);
        assert!(order.eq(&expected), "sources publish in FIFO order");
        assert_eq!(self.witnesses.len(), count + 1, "one entry per load");
        let ready = self.seen.lock().ready.clone();
        for (index, cut) in cuts.iter().enumerate() {
            let to = Duration::from_millis(SEEKS_MS[index]);
            let witness = &self.witnesses[index + 1];
            let entry: i64 = cut.entry.as_();
            let media = self.spec.frame_at(to).expect("seek frame");
            let at = |&time| self.spec.frame_at(time).ok() == Some(media);
            assert!(ready.iter().any(at), "no ready incoming segment at {to:?}");
            assert!(witness.entry.abs_diff(entry) <= 2, "mark and PCM disagree");
            assert_eq!(witness.media, media);
            assert!(self.published[index + 1].2 >= cut.entry, "published early");
        }
        let snapshot = self.queue.snapshot();
        assert_eq!(snapshot.requested_position, None);
        let track = snapshot.track.as_ref().unwrap();
        assert!(track.consumed_epoch.is_some());
        assert_eq!(track.consumed_epoch, self.seen.lock().deck.epoch);
        assert!(track.mark.is_some_and(|mark| mark.lane.frame > 0));
        assert_eq!(self.queue.current().map(|track| track.id), Some(id));
        assert_eq!(self.queue.mixer_metrics().underruns(), 0);
        cuts
    }

    async fn close(self) {
        drop(self.queue);
        self.harness.close().await;
        drop(self.decks);
    }
}

#[kithara::test(tokio, platform = all, timeout(Long))]
#[case::cd_one_slot(44_100, 1, false, false)]
#[case::cd_two_slots(44_100, 2, false, false)]
#[case::studio_one_slot(48_000, 1, false, false)]
#[case::studio_two_slots(48_000, 2, false, false)]
#[case::studio_late_seek(48_000, 1, true, false)]
#[case::indexed_entry(48_000, 1, false, true)]
async fn material_seek_enters(
    #[case] rate: u32,
    #[case] slots: usize,
    #[case] separate: bool,
    #[case] new_id: bool,
) {
    let mut rig = Rig::open(rate, slots, false).await;
    let id = if new_id { TrackId::allocate() } else { rig.id };
    rig.replace(1, separate, id).await;
    rig.close().await;
}

#[kithara::test(tokio, platform = all, timeout(Long))]
#[case::cd_one_slot(44_100, 1)]
#[case::studio_four_slots(48_000, 4)]
async fn replacement_burst_preserves_order(#[case] rate: u32, #[case] slots: usize) {
    let mut rig = Rig::open(rate, slots, false).await;
    let cuts = rig.replace(ENTRIES.len(), false, rig.id).await;
    rig.law.reject_mutations(&rig.pcm, &cuts);
    rig.close().await;
}

#[kithara::test(tokio, platform = all, timeout(Long))]
#[case::remove_one_slot(44_100, 1, false, false)]
#[case::clear_two_slots(48_000, 2, true, false)]
#[case::neighbor_one_slot(44_100, 1, false, true)]
#[case::neighbor_two_slots(48_000, 2, false, true)]
async fn unloading_fades_out(
    #[case] rate: u32,
    #[case] slots: usize,
    #[case] clear: bool,
    #[case] neighbor: bool,
) {
    let mut rig = Rig::open(rate, slots, neighbor).await;
    let expected = rig.queue.tracks().get(1).map(|row| row.id);
    if !neighbor {
        rig.law.ramp = rig.queue.snapshot().track.as_ref().unwrap().declick.get();
    }
    let remove = Command::Remove(rig.id);
    let unload = if clear { Command::RemoveAll } else { remove };
    rig.admit(vec![unload]).await;
    rig.advance(1).await;
    rig.law
        .accept(&rig.pcm, if neighbor { &HEADS[..1] } else { &[] });
    assert_eq!(rig.queue.current().map(|row| row.id), expected);
    assert_eq!(rig.witnesses.len(), 1 + usize::from(neighbor));
    let slots = rig.seen.lock().deck.slots.clone();
    let playing = slots.iter().filter(|slot| slot.state == SlotState::Playing);
    assert_eq!(playing.count(), usize::from(neighbor));
    rig.close().await;
}
