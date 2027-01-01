#![cfg(not(target_arch = "wasm32"))]

use std::{
    num::{NonZeroU16, NonZeroU32, NonZeroUsize},
    ops::Range,
    sync::atomic::{AtomicUsize, Ordering},
};

use firewheel::{FirewheelConfig, node::NodeID};
use kithara_bufpool::PoolRegion;
use kithara_command::{Outcome, Rejection, Seq, When};
use kithara_config::Configure;
use kithara_effects::{Ceiling, LimiterConfig, LookaheadMs};
use kithara_output::{
    LiveOutput, OfflineRenderRequest, OfflineRenderer, OutputGroup, RenderSink, RenderSinkError,
};
use kithara_platform::{
    CancelScope,
    sync::Arc,
    time::{Duration, Instant},
};
use kithara_render::rt::{DeckMixerConfig, MixerInputs};
use kithara_sampler::{
    Adsr, Clip, Command, Refusal, Sampler, SamplerConfig, SlotConfig, SlotId, Start, SubmitError,
    VoiceId,
};
use kithara_signal::{AudioSpec, FrameCount, PlanarBuffer, SessionFrame};
use kithara_test_utils::{
    bufpool::{TestPools, pools, pools_with_budget},
    kithara,
};
use num_traits::AsPrimitive;
use ringbuf::{
    HeapCons, HeapProd, HeapRb,
    traits::{Consumer, Producer, Split},
};

use super::{
    control::{HostedSampler, SamplerTarget},
    registration::{
        SamplerError, SamplerLink, SamplerOutputs, SamplerRegistration, SamplerSnapshot,
        SamplerState,
    },
};
use crate::{
    DeckId, Host, HostCommand, HostConfig, HostSettings, HostSettingsChange, InterruptionKind,
    PlayError,
    api::Tempo,
    session::{
        SessionError,
        context::GraphError,
        graph::{close_scope, install_deck, install_sampler, remove_deck},
        protocol::HostTicket,
        state::{OutputPhase, ensure_ctx},
        tests::{
            graph::GraphSession,
            ring::{MasterRing, RingBackend, RingBackendConfig, RingLayout, RingReader},
        },
        transport::observe_commits,
    },
};

fn rate() -> NonZeroU32 {
    NonZeroU32::new(48_000).expect("fixture rate")
}

fn bank(rate: NonZeroU32, data: &[f32], horizon: usize) -> Sampler {
    let mut buffer =
        PlanarBuffer::new(&pools(), AudioSpec::mono(rate), FrameCount::new(data.len()))
            .expect("bank");
    buffer.channel_mut(0).expect("mono").copy_from_slice(data);
    let clip = Clip::try_new(Arc::new(buffer)).expect("resident clip");
    Sampler::new(
        SamplerConfig::builder()
            .initial_slots(vec![Some(clip.into())])
            .horizon(NonZeroUsize::new(horizon).expect("nonzero horizon"))
            .build(),
    )
    .expect("sampler")
}

fn offline(block: u32, lookahead: f32) -> Host<TestPools> {
    Host::new(
        HostConfig::offline(pools())
            .max_block_frames(NonZeroU32::new(block).expect("block"))
            .settings(HostSettings::builder().sample_rate(rate()).build())
            .limiter(
                LimiterConfig::builder()
                    .lookahead_ms(LookaheadMs::try_from(lookahead).expect("delay"))
                    .build(),
            )
            .build(),
    )
    .expect("offline")
}

#[derive(Default)]
struct Capture(Vec<f32>);

impl RenderSink for Capture {
    fn write(&mut self, samples: &[f32]) -> Result<(), RenderSinkError> {
        self.0.extend_from_slice(samples);
        Ok(())
    }
}

fn render(host: &mut Host<TestPools>, frames: Range<u64>) -> Vec<f32> {
    let rate = NonZeroU32::new(host.output_sample_rate().output()).expect("rate");
    let request = OfflineRenderRequest::builder()
        .spec(AudioSpec::stereo(rate))
        .frames(frames)
        .build();
    let mut capture = Capture::default();
    host.render(&request, &CancelScope::new(None).token(), &mut capture)
        .expect("render");
    capture.0
}

fn start(
    control: &mut HostedSampler,
    plan: &SamplerSnapshot,
    at: i64,
) -> Result<(VoiceId, SamplerTarget), SamplerError> {
    let mut batch = control.batch();
    let voice = batch.start(Start::new(SlotId(0)))?;
    Ok((voice, batch.submit_at(plan, SessionFrame::new(at))?))
}

fn immediate(control: &mut HostedSampler) -> Result<Seq, SamplerError> {
    let mut batch = control.batch();
    batch.start(Start::new(SlotId(0)))?;
    batch.submit_next()
}

fn wait_for(ticket: HostTicket) {
    assert!(matches!(
        ticket.wait_until(Instant::now() + Duration::from_secs(2)),
        Ok(Ok(None))
    ));
}

fn remove(host: &mut Host<TestPools>, control: &HostedSampler) {
    wait_for(host.remove_sampler(control).expect("post release"));
}

fn fixture() -> (Host<TestPools>, HostedSampler) {
    let mut host = offline(64, 0.0);
    let mut control = host
        .insert_sampler(bank(rate(), &[0.25; 512], 448))
        .expect("attach");
    assert!(matches!(control.snapshot(), Err(SamplerError::Unavailable)));
    assert_eq!(render(&mut host, 0..64), [0.0; 128]);
    (host, control)
}

#[kithara::test(native)]
fn sampler_host_retirement_closes_the_producer_before_the_first_pull() {
    let mut host = offline(64, 0.0);
    let sampler = Sampler::new(SamplerConfig::builder().build()).expect("resident sampler");
    let (mut control, ticket) = host.post_sampler(sampler).expect("post sampler");
    wait_for(ticket);
    assert!(!host.is_empty());
    remove(&mut host, &control);
    assert!(host.is_empty());
    assert!(matches!(control.resume(), Err(SamplerError::Retired)));
}

#[kithara::test(native)]
fn rejected_banks_and_full_sessions_preserve_the_existing_registration() {
    let mut host = Host::new(
        HostConfig::offline(pools())
            .settings(HostSettings::builder().sample_rate(rate()).build())
            .max_decks(NonZeroU16::MIN)
            .build(),
    )
    .expect("offline");
    let wrong = bank(NonZeroU32::new(44_100).expect("other rate"), &[0.25], 448);
    let mut pending = bank(rate(), &[0.25], 448);
    pending.control_mut().unbind(SlotId(0)).expect("queued");
    let mut used = bank(rate(), &[0.25], 448);
    used.control_mut()
        .batch()
        .start(Start::new(SlotId(0)))
        .expect("mint");
    assert!(
        matches!(host.insert_sampler(wrong), Err(SamplerError::Geometry(required)) if required == rate())
    );
    let mut left = bank(rate(), &[0.25], 448);
    let mut right = bank(rate(), &[0.125], 448);
    std::mem::swap(left.control_mut(), right.control_mut());
    for rejected in [left, right, pending, used] {
        assert!(matches!(
            host.insert_sampler(rejected),
            Err(SamplerError::Incompatible)
        ));
        assert!(host.is_empty());
    }
    let mut first = host
        .insert_sampler(bank(rate(), &[0.25; 64], 448))
        .expect("attach");
    render(&mut host, 0..64);
    assert!(matches!(
        host.insert_sampler(bank(rate(), &[0.125], 448)),
        Err(SamplerError::Host(_))
    ));
    assert!(matches!(
        first.batch().push(Command::Bind {
            slot: SlotId(0),
            backing: None
        }),
        Err(SubmitError::Bank(_))
    ));
    immediate(&mut first).expect("still live");
    assert_eq!(render(&mut host, 64..68), [0.25; 8]);
    remove(&mut host, &first);
    let fresh = host
        .insert_sampler(bank(rate(), &[0.125], 448))
        .expect("reclaim scope");
    remove(&mut host, &fresh);
}

#[kithara::test(native)]
fn retired_voice_cannot_address_the_first_voice_in_a_new_registration() {
    let (mut host, mut old) = fixture();
    let mut batch = old.batch();
    let stale = batch.start(Start::new(SlotId(0))).expect("mint");
    batch.submit_next().expect("attack");
    render(&mut host, 64..68);
    remove(&mut host, &old);
    let mut fresh = host
        .insert_sampler(bank(rate(), &[0.125; 64], 448))
        .expect("fresh bank");
    render(&mut host, 68..72);
    let mut batch = fresh.batch();
    let live = batch.start(Start::new(SlotId(0))).expect("mint");
    assert_ne!(stale, live);
    batch.submit_next().expect("attack");
    for action in [
        Command::Stop(stale),
        Command::Release(stale),
        Command::Gain {
            voice: stale,
            gain: 0.0,
        },
    ] {
        assert!(matches!(
            fresh.batch().push(action),
            Err(SubmitError::Foreign(_))
        ));
    }
    assert_eq!(render(&mut host, 72..76), [0.125; 8]);
}

#[kithara::test(native)]
fn realtime_null_output_keeps_the_sampler_clock_after_queue_removal() {
    use kithara_play::{PlayWorker, PlayWorkerConfig, ResourcePrep};
    use kithara_queue::{Queue, QueueConfig};
    use kithara_test_utils::wait_until_blocking;

    use crate::RealtimeOutput;

    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let mut host = Host::new(
        HostConfig::builder(worker.pools().clone())
            .output(RealtimeOutput::Null)
            .settings(HostSettings::builder().sample_rate(rate()).build())
            .build(),
    )
    .expect("null output");
    let queue = || {
        let prep = ResourcePrep::builder().worker(worker.clone()).build();
        Queue::new(QueueConfig::builder().prep(prep).build())
    };
    let deck = host.insert(queue()).expect("queue");
    let mut control = host
        .insert_sampler(bank(rate(), &[0.25; 64], 448))
        .expect("sampler");
    host.remove(&deck).expect("remove player");
    wait_until_blocking(Duration::from_secs(2), "sampler clock", || {
        control.snapshot().is_ok()
    })
    .expect("clock");
    let seq = immediate(&mut control).expect("start");
    wait_until_blocking(Duration::from_secs(2), "sampler receipt", || {
        control.receipts().any(|receipt| {
            receipt.seq() == seq && matches!(receipt.outcome(), Outcome::Applied { .. })
        })
    })
    .expect("applied");
    let id = control.release_id().expect("registered");
    remove(&mut host, &control);
    assert!(host.is_empty());
    let deck = Box::new(queue());
    wait_for(
        host.send(HostCommand::Register { id, deck })
            .expect("reused ID"),
    );
    assert!(matches!(
        host.remove_sampler(&control),
        Err(PlayError::Closed)
    ));
    assert!(!host.is_empty());
}

#[kithara::test(native)]
fn interruption_between_two_callbacks_fences_the_previous_plan_and_voices() {
    let (mut host, mut control) = fixture();
    let old = control.snapshot().expect("clock");
    immediate(&mut control).expect("queued");
    wait_for(
        host.send(HostCommand::SamplerInterruption(InterruptionKind::Began))
            .expect("post begin"),
    );
    wait_for(
        host.send(HostCommand::SamplerInterruption(InterruptionKind::Ended {
            should_resume: true,
        }))
        .expect("post end"),
    );
    assert!(matches!(control.resume(), Err(SamplerError::Unavailable)));
    assert_eq!(render(&mut host, 64..68), [0.0; 8]);
    assert_eq!(
        control.snapshot().expect("recovery").state(),
        SamplerState::Interrupted
    );
    assert!(matches!(
        control.receipts().next().expect("refused").outcome(),
        Outcome::Rejected(Rejection::Refused(Refusal::Inactive))
    ));
    control.resume().expect("resume");
    assert_eq!(render(&mut host, 68..72), [0.0; 8]);
    assert!(matches!(
        start(&mut control, &old, 256),
        Err(SamplerError::Revision)
    ));
}

#[kithara::test(native)]
fn exact_interval_delayed_receipts_and_empty_interval() {
    let (mut host, mut control) = fixture();
    let plan = control.snapshot().expect("clock");
    assert_eq!(plan.applied().sample_rate(), rate());
    assert_eq!(plan.applied().output_frames().end, SessionFrame::new(64));
    assert_eq!(plan.delivery().get(), 64);
    assert_eq!(plan.horizon().get(), 448);
    assert_eq!(
        plan.interval(),
        &(SessionFrame::new(128)..SessionFrame::new(512))
    );
    assert!(matches!(
        start(&mut control, &plan, 127),
        Err(SamplerError::MissedDeadline { .. })
    ));
    let (_, first) = start(&mut control, &plan, 128).expect("inclusive");
    start(&mut control, &plan, 511).expect("last");
    assert!(matches!(
        start(&mut control, &plan, 512),
        Err(SamplerError::Submit(SubmitError::Horizon { .. }))
    ));
    let pcm = render(&mut host, 64..512);
    assert_eq!(&pcm[..128], &[0.0; 128]);
    assert_eq!(&pcm[128..894], &[0.25; 766]);
    assert_eq!(&pcm[894..], &[0.5; 2]);
    assert!(matches!(
        control.cancel(first),
        Err(SamplerError::Committed)
    ));
    let receipts: Vec<_> = control.receipts().collect();
    assert_eq!(receipts.len(), 2);
    assert_eq!(receipts[0].seq(), first.seq());
    assert!(
        matches!(receipts[0].outcome(), Outcome::Applied { at, .. } if *at == SessionFrame::new(128))
    );
    assert!(matches!(
        start(&mut control, &plan, 512),
        Err(SamplerError::MissedDeadline { .. })
    ));
    let mut short = host
        .insert_sampler(bank(rate(), &[0.25], 32))
        .expect("second");
    render(&mut host, 512..576);
    let empty = short.snapshot().expect("clock");
    assert!(empty.interval().is_empty());
    assert!(start(&mut short, &empty, 640).is_err());
    assert!(matches!(
        start(&mut short, &plan, 640),
        Err(SamplerError::Foreign)
    ));
}

#[kithara::test(native)]
fn pause_resume_stop_and_interruption_are_applied_on_the_graph() {
    let (mut host, mut control) = fixture();
    let first = immediate(&mut control).expect("next");
    assert_eq!(render(&mut host, 64..68), [0.25; 8]);
    let receipt = control.receipts().next().expect("applied");
    assert_eq!(receipt.seq(), first);
    assert!(
        matches!(receipt.outcome(), Outcome::Applied { at, .. } if *at == SessionFrame::new(64))
    );
    control.pause().expect("pause");
    assert!(control.snapshot().expect("clock").pending());
    assert!(matches!(control.resume(), Err(SamplerError::Pending)));
    assert_eq!(render(&mut host, 68..72), [0.0; 8]);
    let paused = control.snapshot().expect("clock");
    assert_eq!(paused.changed_at(), SessionFrame::new(68));
    assert_eq!(paused.state(), SamplerState::Paused);
    control.resume().expect("resume");
    assert_eq!(render(&mut host, 72..76), [0.25; 8]);
    let plan = control.snapshot().expect("clock");
    assert_eq!(plan.state(), SamplerState::Running);
    start(&mut control, &plan, 150).expect("future");
    immediate(&mut control).expect("queued");
    control.stop().expect("stop");
    assert_eq!(render(&mut host, 76..80), [0.0; 8]);
    assert_eq!(
        control.snapshot().expect("clock").state(),
        SamplerState::Stopped
    );
    assert_eq!(
        control
            .receipts()
            .filter(|receipt| matches!(
                receipt.outcome(),
                Outcome::Rejected(Rejection::Refused(Refusal::Inactive))
            ))
            .count(),
        2
    );
    control.resume().expect("resume empty");
    assert_eq!(render(&mut host, 80..160), [0.0; 160]);
    immediate(&mut control).expect("new work");
    assert_eq!(render(&mut host, 160..164), [0.25; 8]);
    wait_for(
        host.send(HostCommand::SamplerInterruption(InterruptionKind::Began))
            .expect("post interruption"),
    );
    assert!(matches!(control.resume(), Err(SamplerError::Interrupted)));
    assert_eq!(render(&mut host, 164..168), [0.0; 8]);
    let ended = InterruptionKind::Ended {
        should_resume: true,
    };
    wait_for(
        host.send(HostCommand::SamplerInterruption(ended))
            .expect("post recovery"),
    );
    assert_eq!(render(&mut host, 168..172), [0.0; 8]);
    let recovered = control.snapshot().expect("clock");
    assert_eq!(recovered.state(), SamplerState::Interrupted);
    assert_eq!(recovered.interruption(), Some(ended));
    control.resume().expect("application resume");
    assert_eq!(render(&mut host, 172..176), [0.0; 8]);
    immediate(&mut control).expect("new work");
    assert_eq!(render(&mut host, 176..180), [0.25; 8]);
    drop(host);
    assert!(matches!(
        immediate(&mut control),
        Err(SamplerError::Retired)
    ));
}

#[kithara::test(native)]
fn restart_fences_immediate_and_timed_work_and_requires_rate_preparation() {
    let (mut host, mut control) = fixture();
    let old = control.snapshot().expect("clock");
    immediate(&mut control).expect("queued");
    start(&mut control, &old, 256).expect("future");
    host.invalidate_audio_route("restart").expect("restart");
    assert!(matches!(control.resume(), Err(SamplerError::Unavailable)));
    assert_eq!(render(&mut host, 64..128), [0.0; 128]);
    let new = control.snapshot().expect("new axis");
    assert_ne!(new.applied().session_epoch(), old.applied().session_epoch());
    assert!(matches!(
        start(&mut control, &old, 256),
        Err(SamplerError::Epoch)
    ));
    assert_eq!(
        control
            .receipts()
            .filter(|r| matches!(
                r.outcome(),
                Outcome::Rejected(Rejection::Refused(Refusal::Epoch))
            ))
            .count(),
        2
    );
    control.resume().expect("resume on new axis");
    render(&mut host, 128..192);
    let plan = control.snapshot().expect("recovered");
    start(&mut control, &plan, i64::from(plan.interval().start)).expect("new attack");
    let pcm = render(&mut host, 192..260);
    assert_eq!(&pcm[..128], &[0.0; 128]);
    assert_eq!(&pcm[128..], &[0.25; 8]);
    let changed = NonZeroU32::new(44_100).expect("new rate");
    host.configure(HostSettingsChange::SampleRate(changed), When::Next)
        .expect("rate change");
    assert_eq!(render(&mut host, 260..324), [0.0; 128]);
    assert!(matches!(control.resume(), Err(SamplerError::Incompatible)));
    remove(&mut host, &control);
    assert!(matches!(control.snapshot(), Err(SamplerError::Retired)));
    let mut fresh = host
        .insert_sampler(bank(changed, &[0.125; 64], 448))
        .expect("prepared bank");
    render(&mut host, 324..388);
    immediate(&mut fresh).expect("attack");
    assert_eq!(render(&mut host, 388..392), [0.125; 8]);
}

#[kithara::test(native)]
fn cancellation_cannot_target_another_registrations_first_batch() {
    let (mut host, mut a) = fixture();
    let mut b = host
        .insert_sampler(bank(rate(), &[0.125; 64], 448))
        .expect("second bank");
    render(&mut host, 64..128);
    let left = a.snapshot().expect("left clock");
    let right = b.snapshot().expect("right clock");
    let (_, first) = start(&mut a, &left, 256).expect("left attack");
    let (_, second) = start(&mut b, &right, 256).expect("right attack");
    assert_eq!(first.seq(), second.seq());
    assert!(matches!(b.cancel(first), Err(SamplerError::Foreign)));
    a.cancel(first).expect("own batch");
    let pcm = render(&mut host, 128..260);
    assert_eq!(&pcm[..256], &[0.0; 256]);
    assert_eq!(&pcm[256..], &[0.125; 8]);
    let receipt = b.receipts().next().expect("right attack");
    assert_eq!(receipt.seq(), second.seq());
    assert!(matches!(receipt.outcome(), Outcome::Applied { .. }));
}

#[kithara::test(native)]
fn accepted_tempo_moves_projection_before_application_and_cancellation_prevents_duplicates() {
    let (mut host, mut control) = fixture();
    let old = control.snapshot().expect("clock");
    let frame = SessionFrame::new(352);
    let beat = old.trajectory().beat_at(frame);
    let (_, target) = start(&mut control, &old, 352).expect("planned");
    host.configure(
        HostSettingsChange::Tempo(Tempo::new(180.0).expect("tempo")),
        When::At(SessionFrame::new(160)),
    )
    .expect("accepted");
    let plan = control.snapshot().expect("accepted projection");
    assert_ne!(old.revision(), plan.revision());
    assert_eq!(old.applied(), plan.applied());
    assert_eq!(
        plan.revision().expect("revision").0,
        plan.applied().session_epoch()
    );
    let moved = plan.trajectory().try_frame_at(beat).expect("project beat");
    assert!(moved < frame);
    assert_eq!(
        plan.trajectory()
            .try_frame_at(plan.trajectory().beat_at(moved)),
        Some(moved)
    );
    assert!(matches!(
        start(&mut control, &old, 352),
        Err(SamplerError::Revision)
    ));
    control.resume().expect("already running");
    assert!(!control.snapshot().expect("unchanged").pending());
    control.cancel(target).expect("mutable");
    render(&mut host, 64..128);
    assert!(
        control
            .receipts()
            .any(|receipt| receipt.seq() == target.seq()
                && matches!(receipt.outcome(), Outcome::Rejected(Rejection::Stale)))
    );
    start(&mut control, &plan, i64::from(moved)).expect("replacement");
    let pcm = render(&mut host, 128..384);
    let attack = usize::try_from(i64::from(moved) - 128).expect("future") * 2;
    assert!(pcm[..attack].iter().all(|sample| *sample == 0.0));
    assert!(pcm[attack..].iter().all(|sample| *sample == 0.25));
}

#[kithara::test(native)]
fn master_impulse_accounts_for_limiter_once() {
    let mut host = offline(64, 10.0 / 48.0);
    let mut control = host
        .insert_sampler(bank(rate(), &[0.25], 448))
        .expect("attach");
    render(&mut host, 0..64);
    let plan = control.snapshot().expect("clock");
    assert_eq!(plan.graph_delay().get(), 10);
    start(&mut control, &plan, 128).expect("onset");
    let pcm = render(&mut host, 64..192);
    let mut expected = [0.0; 256];
    expected[148..150].fill(0.25);
    assert_eq!(pcm, expected);
}

fn schedule(control: &mut HostedSampler) {
    let plan = control.snapshot().expect("clock");
    let (a, _) = start(control, &plan, 128).expect("voice A");
    let (b, _) = start(control, &plan, 132).expect("voice B");
    for (at, command) in [
        (
            136,
            Command::Gain {
                voice: b,
                gain: 0.5,
            },
        ),
        (140, Command::Stop(a)),
        (144, Command::Stop(b)),
    ] {
        let mut batch = control.batch();
        batch.push(command).expect("voice command");
        batch
            .submit_at(&plan, SessionFrame::new(at))
            .expect("timed");
    }
}

fn device_graph(block: u32, requested: NonZeroU32) -> (GraphSession<RingBackend>, RingReader) {
    let (writer, reader) = MasterRing::open(block, 16);
    let mut config = Some(RingBackendConfig::new(rate(), RingLayout::Stereo, writer));
    let mut graph = GraphSession::with_sample_rate(requested, move |ctx, _, _| {
        let mut backend = RingBackend::start(ctx, config.take().expect("first start"))
            .map_err(|error| error.to_string())?;
        backend.arm();
        Ok(backend)
    });
    ensure_ctx(&mut graph).expect("session");
    (graph, reader)
}

fn device_bank(id: DeckId, hz: NonZeroU32) -> (SamplerRegistration, HostedSampler) {
    let deck = DeckId::allocate().expect("deck");
    SamplerRegistration::prepare(id, deck, bank(hz, &[0.25; 64], 448), SamplerOutputs::new())
        .expect("prepared")
}

fn device_block(graph: &mut GraphSession<RingBackend>, frame: u64) {
    let ring = graph.stream_mut().expect("ring");
    ring.render_block(frame).expect("callback");
}

#[kithara::test(native)]
fn registration_uses_the_negotiated_rate_after_opening_the_device() {
    let requested = NonZeroU32::new(44_100).expect("requested rate");
    let (mut graph, _reader) = device_graph(64, requested);
    let (wrong, mut rejected) = device_bank(graph.root.id(), requested);
    assert!(matches!(rejected.release_id(), Err(PlayError::NotReady)));
    assert!(install_sampler(&mut graph, wrong).is_err());
    assert!(matches!(rejected.release_id(), Err(PlayError::Closed)));
    assert!(
        matches!(rejected.snapshot(), Err(SamplerError::Geometry(required)) if required == rate())
    );
    let (fresh, mut control) = device_bank(graph.root.id(), rate());
    install_sampler(&mut graph, fresh).expect("reprepared");
    graph.tick().expect("owner pass");
    graph.begin_iteration();
    device_block(&mut graph, 0);
    observe_commits(&mut graph);
    graph.publish_root();
    assert!(matches!(control.snapshot(), Err(SamplerError::Unavailable)));
    assert!(matches!(control.resume(), Err(SamplerError::Unavailable)));
    graph.tick().expect("observed");
    graph.publish_root();
    let plan = control.snapshot().expect("clock");
    assert_eq!(plan.applied().sample_rate(), rate());
    assert_eq!(plan.trajectory().sample_rate(), rate());
}

#[kithara::test(native)]
fn rejected_tempo_invalidates_the_projection_in_the_same_epoch() {
    let (mut graph, _reader) = device_graph(64, rate());
    let (registration, mut control) = device_bank(graph.root.id(), rate());
    install_sampler(&mut graph, registration).expect("install");
    graph.tick().expect("owner pass");
    device_block(&mut graph, 0);
    graph.tick().expect("observed");
    graph
        .configure(
            HostSettingsChange::Tempo(Tempo::new(180.0).expect("tempo")),
            When::At(SessionFrame::new(160)),
        )
        .expect("accepted");
    let old = control.snapshot().expect("accepted projection");
    graph
        .timeline
        .settle(old.revision().expect("revision").1, false)
        .expect("withdraw");
    graph.publish_root();
    let current = control.snapshot().expect("replanned");
    assert_eq!(old.applied(), current.applied());
    assert_ne!(old.projection_revision(), current.projection_revision());
    assert!(matches!(
        start(&mut control, &old, 256),
        Err(SamplerError::Revision)
    ));
    start(&mut control, &current, 256).expect("current projection");
}

fn device_pcm(block: u32) -> Vec<f32> {
    let (mut graph, mut reader) = device_graph(block, rate());
    let (registration, mut control) = device_bank(graph.root.id(), rate());
    install_sampler(&mut graph, registration).expect("install");
    for frame in (0..192).step_by(block as usize) {
        graph.tick().expect("owner pass");
        graph.publish_root();
        if frame == 64 {
            graph.output_phase = OutputPhase::Suspended;
            graph.publish_root();
            assert!(matches!(control.snapshot(), Err(SamplerError::Unavailable)));
            assert!(matches!(control.resume(), Err(SamplerError::Unavailable)));
            graph.output_phase = OutputPhase::Running;
            graph.publish_root();
            schedule(&mut control);
        }
        device_block(&mut graph, frame);
    }
    assert_eq!(control.receipts().count(), 5);
    reader.drain(192)
}

#[kithara::test(native)]
fn sampler_host_matches_independent_stereo_oracle_across_partitions() {
    let mut expected = [0.0; 384];
    for (frames, gain) in [
        (128..132, 0.25),
        (132..136, 0.5),
        (136..140, 0.375),
        (140..144, 0.125),
    ] {
        expected[frames.start * 2..frames.end * 2].fill(gain);
    }
    for block in [16, 32, 64] {
        let mut host = offline(block, 0.0);
        let mut control = host
            .insert_sampler(bank(rate(), &[0.25; 64], 448))
            .expect("attach");
        let mut offline_pcm = render(&mut host, 0..64);
        schedule(&mut control);
        for span in [64..129, 129..135, 135..141, 141..192] {
            offline_pcm.extend(render(&mut host, span));
        }
        assert_eq!(offline_pcm, expected);
        assert_eq!(device_pcm(block), expected);
    }
}

#[kithara::test(native)]
fn removal_fences_old_work_without_stopping_other_decks() {
    let (mut host, mut control) = fixture();
    let mut second = host
        .insert_sampler(bank(rate(), &[0.125; 512], 448))
        .expect("second");
    let old = control.snapshot().expect("clock");
    immediate(&mut control).expect("next");
    start(&mut control, &old, 128).expect("pending");
    assert_eq!(render(&mut host, 64..68), [0.25; 8]);
    immediate(&mut second).expect("survivor");
    remove(&mut host, &control);
    assert!(!host.is_empty());
    assert!(matches!(
        immediate(&mut control),
        Err(SamplerError::Retired)
    ));
    assert!(matches!(
        start(&mut control, &old, 190),
        Err(SamplerError::Retired)
    ));
    assert_eq!(render(&mut host, 68..196), [0.125; 256]);
    remove(&mut host, &second);
    assert!(host.is_empty());
}

#[kithara::test(native)]
fn an_abandoned_producer_retires_its_registration_and_frees_its_slot() {
    use kithara_test_utils::wait_until_blocking;

    use crate::Tap;

    let mut host = Host::new(
        HostConfig::offline(pools())
            .settings(HostSettings::builder().sample_rate(rate()).build())
            .max_decks(NonZeroU16::MIN)
            .build(),
    )
    .expect("offline");
    let control = host
        .insert_sampler(bank(rate(), &[0.25; 64], 448))
        .expect("attach");
    assert!(!host.is_empty());
    drop(control);
    host.detach_outputs(Tap::Master).expect("owner pass");
    wait_until_blocking(Duration::from_secs(2), "abandoned retirement", || {
        host.is_empty()
    })
    .expect("retired");
    let fresh = host
        .insert_sampler(bank(rate(), &[0.125; 64], 448))
        .expect("reclaimed slot");
    assert!(!host.is_empty());
    remove(&mut host, &fresh);
    assert!(host.is_empty());
}

#[kithara::test(native)]
fn a_producer_dropped_during_registration_retires_at_the_next_pass() {
    use kithara_test_utils::wait_until_blocking;

    let mut host = offline(64, 0.0);
    let (control, ticket) = host
        .post_sampler(bank(rate(), &[0.25; 64], 448))
        .expect("post sampler");
    drop(control);
    wait_for(ticket);
    wait_until_blocking(Duration::from_secs(2), "abandoned registration", || {
        host.is_empty()
    })
    .expect("retired");
}

fn clip_value(value: f32) -> SlotConfig {
    let mut buffer =
        PlanarBuffer::new(&pools(), AudioSpec::mono(rate()), FrameCount::new(512)).expect("bank");
    buffer.channel_mut(0).expect("mono").fill(value);
    SlotConfig::from(Clip::try_new(Arc::new(buffer)).expect("resident clip"))
}

fn bus_bank(buses: usize, values: &[f32]) -> Sampler {
    Sampler::new(
        SamplerConfig::builder()
            .buses(NonZeroUsize::new(buses).expect("buses"))
            .slots(NonZeroUsize::new(values.len()).expect("slots"))
            .voices(NonZeroUsize::new(values.len().max(1)).expect("voices"))
            .initial_slots(values.iter().copied().map(clip_value).map(Some).collect())
            .horizon(NonZeroUsize::new(448).expect("horizon"))
            .build(),
    )
    .expect("sampler")
}

struct BusSink(HeapProd<f32>);

impl LiveOutput for BusSink {
    fn reconfigure(&mut self, _spec: AudioSpec) {}

    fn write_stereo(&mut self, frames: usize, left: &[f32], right: &[f32]) {
        for (left, right) in left.iter().zip(right).take(frames) {
            let _ = self.0.try_push(*left);
            let _ = self.0.try_push(*right);
        }
    }
}

fn bus_capture() -> (OutputGroup, HeapCons<f32>) {
    let (prod, cons) = HeapRb::<f32>::new(4_096).split();
    let mut group = OutputGroup::new();
    group.push(BusSink(prod));
    (group, cons)
}

fn drain_bus(cons: &mut HeapCons<f32>, frames: usize) -> Vec<f32> {
    let mut samples = vec![0.0; frames.saturating_mul(2)];
    let read = cons.pop_slice(&mut samples);
    samples.truncate(read);
    samples
}

fn attach_all(sampler: &Sampler) -> (SamplerOutputs, Vec<HeapCons<f32>>) {
    let mut outputs = SamplerOutputs::new();
    let mut readers = Vec::new();
    for bus in sampler.buses() {
        let (group, cons) = bus_capture();
        outputs.attach(*bus, group).expect("attach");
        readers.push(cons);
    }
    (outputs, readers)
}

fn start_buses(control: &mut HostedSampler) {
    let ids: Vec<_> = control.buses().to_vec();
    let mut batch = control.batch();
    for (slot, bus) in ids.into_iter().enumerate() {
        batch
            .start(Start::new(SlotId(slot)).with_bus(bus))
            .expect("start");
    }
    batch.submit_next().expect("submit");
}

fn assert_bus_pcm(readers: &mut [HeapCons<f32>], frames: usize, values: &[f32]) {
    for (reader, value) in readers.iter_mut().zip(values) {
        let pcm = drain_bus(reader, frames);
        assert_eq!(pcm.len(), frames.saturating_mul(2));
        assert!(pcm.iter().all(|sample| *sample == *value));
    }
}

fn assert_master_sum(pcm: &[f32], sum: f32) {
    assert!(pcm.iter().all(|sample| *sample == sum));
}

fn live_frames(graph: &mut GraphSession<RingBackend>, clock: u64, frames: u32) {
    graph.tick().expect("owner pass");
    graph.publish_root();
    graph
        .stream_mut()
        .expect("ring")
        .render_frames(clock, frames)
        .expect("callback");
    observe_commits(graph);
    graph.tick().expect("observed");
    graph.publish_root();
}

#[kithara::test(native)]
fn multi_bus_outputs_isolate_pcm_sum_on_master_and_count_callbacks() {
    for (buses, values) in [
        (5, &[0.125, 0.0625, 0.25, 0.03125, 0.015_625][..]),
        (3, &[0.125, 0.0625, 0.25][..]),
    ] {
        let sum: f32 = values.iter().sum();
        let sampler = bus_bank(buses, values);
        let (outputs, mut readers) = attach_all(&sampler);
        let mut host = offline(64, 0.0);
        let mut control = host
            .insert_sampler_with_outputs(sampler, outputs)
            .expect("attach");
        assert_eq!(render(&mut host, 0..64), [0.0; 128]);
        assert_bus_pcm(&mut readers, 64, &vec![0.0; buses]);
        assert_eq!(control.snapshot().expect("clock").processed_blocks(), 1);
        start_buses(&mut control);
        let pcm = render(&mut host, 64..128);
        assert_bus_pcm(&mut readers, 64, values);
        assert_master_sum(&pcm, sum);
        assert_eq!(control.snapshot().expect("clock").processed_blocks(), 2);
        let mut uneven = Vec::new();
        for span in [128..144, 144..177, 177..192] {
            let frames = usize::try_from(span.end - span.start).expect("frames");
            let before = control.snapshot().expect("clock").processed_blocks();
            uneven.extend(render(&mut host, span));
            assert_bus_pcm(&mut readers, frames, values);
            assert_eq!(
                control.snapshot().expect("clock").processed_blocks(),
                before + 1
            );
        }
        assert_master_sum(&uneven, sum);
        remove(&mut host, &control);

        let (mut graph, mut reader) = device_graph(64, rate());
        let sampler = bus_bank(buses, values);
        let (outputs, mut readers) = attach_all(&sampler);
        let (registration, mut control) = SamplerRegistration::prepare(
            graph.root.id(),
            DeckId::allocate().expect("deck"),
            sampler,
            outputs,
        )
        .expect("prepared");
        install_sampler(&mut graph, registration).expect("install");
        live_frames(&mut graph, 0, 64);
        let _ = reader.drain(64);
        for cons in &mut readers {
            let _ = drain_bus(cons, 64);
        }
        assert_eq!(control.snapshot().expect("clock").processed_blocks(), 1);
        start_buses(&mut control);
        live_frames(&mut graph, 64, 64);
        assert_bus_pcm(&mut readers, 64, values);
        assert_master_sum(&reader.drain(64), sum);
        assert_eq!(control.snapshot().expect("clock").processed_blocks(), 2);
        let mut clock = 128;
        for frames in [16_u32, 20, 28] {
            let before = control.snapshot().expect("clock").processed_blocks();
            live_frames(&mut graph, clock, frames);
            let frames_usize = usize::try_from(frames).expect("frames");
            assert_bus_pcm(&mut readers, frames_usize, values);
            assert_master_sum(&reader.drain(frames_usize), sum);
            assert_eq!(
                control.snapshot().expect("clock").processed_blocks(),
                before + 1
            );
            clock += u64::from(frames);
        }
    }
}

fn live_graph_with(
    block: u32,
    hz: NonZeroU32,
    limiter: LimiterConfig,
    region: PoolRegion<TestPools>,
    max_decks: NonZeroU16,
) -> (GraphSession<RingBackend>, RingReader) {
    let (writer, reader) = MasterRing::open(block, 16);
    let mut config = Some(RingBackendConfig::new(hz, RingLayout::Stereo, writer));
    let mut graph = GraphSession::with_options(hz, limiter, region, max_decks, move |ctx, _, _| {
        let mut backend = RingBackend::start(ctx, config.take().expect("first start"))
            .map_err(|error| error.to_string())?;
        backend.arm();
        Ok(backend)
    });
    ensure_ctx(&mut graph).expect("session");
    (graph, reader)
}

#[kithara::test(native)]
fn exhausted_bus_pool_refuses_without_leaking_or_leaving_a_node() {
    let zero_limiter = LimiterConfig::builder()
        .lookahead_ms(LookaheadMs::try_from(0.0).expect("delay"))
        .build();
    let live_measure = pools();
    let (mut live_probe, mut live_probe_reader) = live_graph_with(
        64,
        rate(),
        zero_limiter,
        live_measure.clone(),
        crate::consts::MAX_DECKS,
    );
    let (probe_reg, _) = SamplerRegistration::prepare(
        live_probe.root.id(),
        DeckId::allocate().expect("deck"),
        bus_bank(2, &[0.25, 0.125]),
        SamplerOutputs::new(),
    )
    .expect("prepared");
    install_sampler(&mut live_probe, probe_reg).expect("two live buses");
    live_frames(&mut live_probe, 0, 64);
    let _ = live_probe_reader.drain(64);
    let two_bus_live_budget = live_measure.stats().allocated_bytes;
    drop(live_probe);

    let constrained_live = pools_with_budget(two_bus_live_budget);
    let (mut live_graph, mut live_reader) = live_graph_with(
        64,
        rate(),
        zero_limiter,
        constrained_live,
        crate::consts::MAX_DECKS,
    );
    for _ in 0..2 {
        let sampler = bus_bank(3, &[0.25, 0.125, 0.0625]);
        let (outputs, _) = attach_all(&sampler);
        let (reg, mut handle) = SamplerRegistration::prepare(
            live_graph.root.id(),
            DeckId::allocate().expect("deck"),
            sampler,
            outputs,
        )
        .expect("prepared");
        assert!(install_sampler(&mut live_graph, reg).is_err());
        assert!(matches!(handle.snapshot(), Err(SamplerError::Pool)));
        assert!(live_graph.deck_nodes.is_empty());
    }
    let sampler = bus_bank(2, &[0.25, 0.125]);
    let (outputs, mut live_readers) = attach_all(&sampler);
    let (reg, mut live_control) = SamplerRegistration::prepare(
        live_graph.root.id(),
        DeckId::allocate().expect("deck"),
        sampler,
        outputs,
    )
    .expect("prepared");
    install_sampler(&mut live_graph, reg).expect("two-bus admission after three-bus refusal");
    live_frames(&mut live_graph, 0, 64);
    assert_eq!(live_reader.drain(64), [0.0; 128]);
    assert_bus_pcm(&mut live_readers, 64, &[0.0, 0.0]);
    start_buses(&mut live_control);
    live_frames(&mut live_graph, 64, 64);
    assert_bus_pcm(&mut live_readers, 64, &[0.25, 0.125]);
    assert_master_sum(&live_reader.drain(64), 0.375);

    let offline_measure = pools();
    let mut probe = Host::new(
        HostConfig::offline(offline_measure.clone())
            .max_block_frames(NonZeroU32::new(64).expect("block"))
            .settings(HostSettings::builder().sample_rate(rate()).build())
            .limiter(zero_limiter)
            .build(),
    )
    .expect("offline");
    let probe_warm = probe
        .insert_sampler(bank(rate(), &[0.25; 64], 448))
        .expect("probe warm");
    render(&mut probe, 0..64);
    remove(&mut probe, &probe_warm);
    let fitted = probe
        .insert_sampler(bus_bank(2, &[0.25, 0.125]))
        .expect("two buses");
    render(&mut probe, 64..128);
    let two_bus_render_budget = offline_measure.stats().allocated_bytes;
    remove(&mut probe, &fitted);
    drop(probe);

    let offline_pools = pools_with_budget(two_bus_render_budget);
    let mut host = Host::new(
        HostConfig::offline(offline_pools)
            .max_block_frames(NonZeroU32::new(64).expect("block"))
            .settings(HostSettings::builder().sample_rate(rate()).build())
            .limiter(zero_limiter)
            .build(),
    )
    .expect("offline");
    let warm = host
        .insert_sampler(bank(rate(), &[0.25; 64], 448))
        .expect("session");
    render(&mut host, 0..64);
    remove(&mut host, &warm);
    for _ in 0..2 {
        let sampler = bus_bank(4, &[0.25, 0.125, 0.0625, 0.03125]);
        let (outputs, _) = attach_all(&sampler);
        assert!(matches!(
            host.insert_sampler_with_outputs(sampler, outputs),
            Err(SamplerError::Pool)
        ));
        assert!(host.is_empty());
    }
    let sampler = bus_bank(2, &[0.25, 0.125]);
    let (outputs, mut readers) = attach_all(&sampler);
    let mut admitted = host
        .insert_sampler_with_outputs(sampler, outputs)
        .expect("two-bus admission with concurrent render budget");
    assert_eq!(render(&mut host, 64..128), [0.0; 128]);
    assert_bus_pcm(&mut readers, 64, &[0.0, 0.0]);
    start_buses(&mut admitted);
    assert_master_sum(&render(&mut host, 128..192), 0.375);
    assert_bus_pcm(&mut readers, 64, &[0.25, 0.125]);
    remove(&mut host, &admitted);
}

struct TapWitness {
    calls: Arc<AtomicUsize>,
    drops: Arc<AtomicUsize>,
}

impl Drop for TapWitness {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::Relaxed);
    }
}

impl LiveOutput for TapWitness {
    fn reconfigure(&mut self, _spec: AudioSpec) {
        self.calls.fetch_add(1, Ordering::Relaxed);
    }

    fn write_stereo(&mut self, _frames: usize, _left: &[f32], _right: &[f32]) {
        self.calls.fetch_add(1, Ordering::Relaxed);
    }
}

#[kithara::test(native)]
fn exhausted_scope_rejects_sampler_before_publishing_bus_taps() {
    let region = pools();
    let mut host = Host::new(
        HostConfig::offline(region.clone())
            .max_decks(NonZeroU16::MIN)
            .max_block_frames(NonZeroU32::new(64).expect("block"))
            .settings(HostSettings::builder().sample_rate(rate()).build())
            .limiter(
                LimiterConfig::builder()
                    .lookahead_ms(LookaheadMs::try_from(0.0).expect("delay"))
                    .build(),
            )
            .build(),
    )
    .expect("single-scope host");
    let first = host
        .insert_sampler(bank(rate(), &[0.25; 64], 448))
        .expect("first occupies sole scope");
    render(&mut host, 0..64);
    let calls = Arc::new(AtomicUsize::new(0));
    let drops = Arc::new(AtomicUsize::new(0));
    let mut baseline_bytes = None;
    for attempt in 0..8_usize {
        let second = bus_bank(2, &[0.125, 0.0625]);
        let bus0 = second.bus(0).expect("bus0");
        let mut group = OutputGroup::new();
        group.push(TapWitness {
            calls: Arc::clone(&calls),
            drops: Arc::clone(&drops),
        });
        let mut outputs = SamplerOutputs::new();
        outputs.attach(bus0, group).expect("attach");
        assert!(host.insert_sampler_with_outputs(second, outputs).is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(drops.load(Ordering::Relaxed), attempt + 1);
        let allocated = region.stats().allocated_bytes;
        let expected = *baseline_bytes.get_or_insert(allocated);
        assert_eq!(allocated, expected);
    }
    render(&mut host, 64..128);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    remove(&mut host, &first);
}

#[kithara::test(native)]
fn failed_publication_while_live_stream_runs_retires_uninstalled_scope() {
    let zero_limiter = LimiterConfig::builder()
        .lookahead_ms(LookaheadMs::try_from(0.0).expect("delay"))
        .build();
    let probe_region = pools();
    let (mut probe_graph, mut probe_reader) = live_graph_with(
        64,
        rate(),
        zero_limiter,
        probe_region.clone(),
        NonZeroU16::new(2).expect("two scopes"),
    );
    let (probe_one, _) = SamplerRegistration::prepare(
        probe_graph.root.id(),
        DeckId::allocate().expect("deck"),
        bus_bank(1, &[0.25]),
        SamplerOutputs::new(),
    )
    .expect("probe one");
    install_sampler(&mut probe_graph, probe_one).expect("probe one installed");
    let (probe_two, _) = SamplerRegistration::prepare(
        probe_graph.root.id(),
        DeckId::allocate().expect("deck"),
        bus_bank(2, &[0.125, 0.0625]),
        SamplerOutputs::new(),
    )
    .expect("probe two");
    install_sampler(&mut probe_graph, probe_two).expect("probe two installed");
    live_frames(&mut probe_graph, 0, 64);
    let _ = probe_reader.drain(64);
    let three_bus_live_budget = probe_region.stats().allocated_bytes;
    drop(probe_graph);

    let constrained = pools_with_budget(three_bus_live_budget);
    let (mut graph, mut reader) = live_graph_with(
        64,
        rate(),
        zero_limiter,
        constrained.clone(),
        NonZeroU16::new(2).expect("two scopes"),
    );
    let (first_reg, mut first) = SamplerRegistration::prepare(
        graph.root.id(),
        DeckId::allocate().expect("deck"),
        bus_bank(1, &[0.25]),
        SamplerOutputs::new(),
    )
    .expect("first prepared");
    install_sampler(&mut graph, first_reg).expect("first sampler");
    live_frames(&mut graph, 0, 64);
    let _ = reader.drain(64);
    start_buses(&mut first);
    live_frames(&mut graph, 64, 64);
    assert_master_sum(&reader.drain(64), 0.25);
    live_frames(&mut graph, 128, 64);
    assert_master_sum(&reader.drain(64), 0.25);
    assert!(graph.ctx_mut().expect("ctx").quiescent());

    let calls = Arc::new(AtomicUsize::new(0));
    let drops = Arc::new(AtomicUsize::new(0));
    let saved_master = graph.session_output_node_id;
    graph.session_output_node_id = Some(NodeID::DANGLING);
    for attempt in 0..16_usize {
        let candidate = bus_bank(2, &[0.125, 0.0625]);
        let mut outputs = SamplerOutputs::new();
        for bus in candidate.buses() {
            let mut group = OutputGroup::new();
            group.push(TapWitness {
                calls: Arc::clone(&calls),
                drops: Arc::clone(&drops),
            });
            outputs.attach(*bus, group).expect("attach");
        }
        let (failed_reg, mut failed_handle) = SamplerRegistration::prepare(
            graph.root.id(),
            DeckId::allocate().expect("deck"),
            candidate,
            outputs,
        )
        .expect("candidate prepared");
        assert!(install_sampler(&mut graph, failed_reg).is_err());
        graph.tick().expect("owner tick without callback");
        assert!(graph.ctx_mut().expect("ctx").quiescent());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(drops.load(Ordering::Relaxed), (attempt + 1) * 2);
        assert!(matches!(
            failed_handle.snapshot(),
            Err(SamplerError::Unavailable)
        ));
    }
    graph.session_output_node_id = saved_master;

    for attempt in 0..8_usize {
        let over = bus_bank(3, &[0.125, 0.0625, 0.031_25]);
        let mut outputs = SamplerOutputs::new();
        for bus in over.buses() {
            let mut group = OutputGroup::new();
            group.push(TapWitness {
                calls: Arc::clone(&calls),
                drops: Arc::clone(&drops),
            });
            outputs.attach(*bus, group).expect("attach");
        }
        let (failed_reg, mut failed_handle) = SamplerRegistration::prepare(
            graph.root.id(),
            DeckId::allocate().expect("deck"),
            over,
            outputs,
        )
        .expect("over prepared");
        assert!(install_sampler(&mut graph, failed_reg).is_err());
        graph.tick().expect("owner tick without callback");
        assert!(graph.ctx_mut().expect("ctx").quiescent());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(drops.load(Ordering::Relaxed), 32 + (attempt + 1) * 3);
        assert!(matches!(failed_handle.snapshot(), Err(SamplerError::Pool)));
    }
    assert!(graph.stream.is_some());

    let post_open_scope = graph
        .channel
        .as_mut()
        .expect("channel")
        .open(0)
        .expect("second scope");
    let state = &mut *graph;
    close_scope(
        &mut state.channel,
        &mut state.abandoned_scopes,
        post_open_scope,
    );
    assert!(graph.channel.as_mut().expect("channel").open(0).is_err());
    live_frames(&mut graph, 192, 64);
    assert_master_sum(&reader.drain(64), 0.25);

    let admitted = bus_bank(2, &[0.125, 0.0625]);
    let (outputs, mut bus_readers) = attach_all(&admitted);
    let (third_reg, mut third) = SamplerRegistration::prepare(
        graph.root.id(),
        DeckId::allocate().expect("deck"),
        admitted,
        outputs,
    )
    .expect("third prepared");
    install_sampler(&mut graph, third_reg).expect("reclaimed pool buffers and second scope");
    live_frames(&mut graph, 256, 64);
    assert_master_sum(&reader.drain(64), 0.25);
    assert_bus_pcm(&mut bus_readers, 64, &[0.0, 0.0]);
    start_buses(&mut third);
    live_frames(&mut graph, 320, 64);
    assert_bus_pcm(&mut bus_readers, 64, &[0.125, 0.0625]);
    assert_master_sum(&reader.drain(64), 0.4375);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert_eq!(constrained.stats().allocated_bytes, three_bus_live_budget);
}

#[kithara::test(native)]
fn bounded_graph_credits_preserve_rollback_reservation_without_callbacks() {
    let zero_limiter = LimiterConfig::builder()
        .lookahead_ms(LookaheadMs::try_from(0.0).expect("delay"))
        .build();
    let capacity = FirewheelConfig::default().channel_capacity;
    let max_decks = NonZeroU16::new(128).expect("scopes");
    let (mut graph, mut reader) = live_graph_with(64, rate(), zero_limiter, pools(), max_decks);
    live_frames(&mut graph, 0, 64);
    let _ = reader.drain(64);
    live_frames(&mut graph, 64, 64);
    let _ = reader.drain(64);
    assert!(graph.ctx_mut().expect("ctx").quiescent());

    for _ in 0..capacity - 1 {
        let (reg, _) = device_bank(graph.root.id(), rate());
        install_sampler(&mut graph, reg).expect("within bounded credit queue");
    }
    assert!(!graph.ctx_mut().expect("ctx").quiescent());

    let config = DeckMixerConfig::default();
    let scope = graph
        .channel
        .as_mut()
        .expect("channel")
        .open(config.slots().get())
        .expect("deck scope");
    let (_ends, inputs) = MixerInputs::new(scope, config, Vec::new());
    assert!(
        install_deck(
            &mut graph,
            DeckId::allocate().expect("deck"),
            inputs,
            pools_with_budget(0),
            None,
        )
        .is_err()
    );
    let mismatched_hz = NonZeroU32::new(44_100).expect("rate");
    let (bad_rate_reg, mut bad_rate_handle) = device_bank(graph.root.id(), mismatched_hz);
    assert!(install_sampler(&mut graph, bad_rate_reg).is_err());
    assert!(matches!(
        bad_rate_handle.snapshot(),
        Err(SamplerError::Geometry(hz)) if hz == rate()
    ));
    graph.tick().expect("publish rollback schedule");

    let expected_full = GraphError::Full.to_string();
    let (overflow_reg, _) = device_bank(graph.root.id(), rate());
    assert!(matches!(
        install_sampler(&mut graph, overflow_reg),
        Err(SessionError::Graph(message)) if message == expected_full
    ));

    live_frames(&mut graph, 128, 64);
    let _ = reader.drain(64);
    live_frames(&mut graph, 192, 64);
    let _ = reader.drain(64);
    assert!(graph.ctx_mut().expect("ctx").quiescent());

    let (admitted_reg, _) = device_bank(graph.root.id(), rate());
    install_sampler(&mut graph, admitted_reg).expect("admitted after callback replenishment");
}

fn live_graph_at(block: u32, hz: NonZeroU32) -> (GraphSession<RingBackend>, RingReader) {
    let delayed_limiter = LimiterConfig::builder()
        .ceiling(Ceiling::try_from(1.0).expect("ceiling"))
        .lookahead_ms(LookaheadMs::try_from(2.0).expect("lookahead"))
        .build();
    live_graph_with(
        block,
        hz,
        delayed_limiter,
        pools(),
        crate::consts::MAX_DECKS,
    )
}

fn run_controlled_five_bus_live(hz: NonZeroU32, partitions: &[u32]) -> (Vec<Vec<f32>>, Vec<f32>) {
    const TOTAL: usize = 480;
    let mut pcm =
        PlanarBuffer::new(&pools(), AudioSpec::stereo(hz), FrameCount::new(48)).expect("stereo");
    let mut left_src = Vec::with_capacity(48);
    let mut right_src = Vec::with_capacity(48);
    for idx in 0_u8..48 {
        let l = (f32::from(idx % 8) + 1.0) * 0.031_25;
        let r = -l * 0.5;
        left_src.push(l);
        right_src.push(r);
    }
    pcm.channel_mut(0).expect("left").copy_from_slice(&left_src);
    pcm.channel_mut(1)
        .expect("right")
        .copy_from_slice(&right_src);
    let clip = Clip::try_new(Arc::new(pcm)).expect("clip");
    let sampler = Sampler::new(
        SamplerConfig::builder()
            .buses(NonZeroUsize::new(5).expect("buses"))
            .voices(NonZeroUsize::new(34).expect("voices"))
            .horizon(NonZeroUsize::new(512).expect("horizon"))
            .initial_slots(vec![Some(clip.into())])
            .build(),
    )
    .expect("sampler");
    let (outputs, mut readers) = attach_all(&sampler);
    let (mut graph, mut master_reader) = live_graph_at(64, hz);
    let (registration, mut control) = SamplerRegistration::prepare(
        graph.root.id(),
        DeckId::allocate().expect("deck"),
        sampler,
        outputs,
    )
    .expect("prepared");
    install_sampler(&mut graph, registration).expect("install");
    live_frames(&mut graph, 0, 64);
    let mut bus_pcm: Vec<Vec<f32>> = readers.iter_mut().map(|r| drain_bus(r, 64)).collect();
    let mut master_pcm = master_reader.drain(64);
    let plan = control.snapshot().expect("clock");
    let buses = control.buses().to_vec();
    let adsr = Adsr::builder().release(Duration::from_millis(1)).build();
    let schedule_note =
        |ctrl: &mut HostedSampler, bus_idx: usize, gain: f32, env: Option<Adsr>, at: i64| {
            let mut batch = ctrl.batch();
            let mut st = Start::new(SlotId(0))
                .with_bus(buses[bus_idx])
                .with_gain(gain);
            if let Some(env) = env {
                st = st.with_adsr(env);
            }
            let voice = batch.start(st).expect("voice");
            batch
                .submit_at(&plan, SessionFrame::new(at))
                .expect("schedule");
            voice
        };
    schedule_note(&mut control, 0, 0.5, None, 128);
    schedule_note(&mut control, 1, 0.25, None, 131);
    schedule_note(&mut control, 2, 0.5, None, 135);
    schedule_note(&mut control, 3, 0.25, None, 139);
    schedule_note(&mut control, 4, 0.5, None, 130);
    schedule_note(&mut control, 0, 0.25, Some(adsr), 144);
    let direct = schedule_note(&mut control, 4, 0.25, Some(adsr), 144);
    let mut rel = control.batch();
    rel.push(Command::Release(direct)).expect("release");
    rel.submit_at(&plan, SessionFrame::new(150))
        .expect("release at");

    let total_u64 = u64::try_from(TOTAL).expect("total");
    let mut clock = 64_u64;
    let mut step = 0_usize;
    let mut callbacks = 1_u64;
    while clock < total_u64 {
        let rem = u32::try_from(total_u64 - clock).expect("rem");
        let frames = partitions[step % partitions.len()].min(rem);
        live_frames(&mut graph, clock, frames);
        callbacks += 1;
        assert_eq!(
            control.snapshot().expect("clock").processed_blocks(),
            callbacks
        );
        let count = usize::try_from(frames).expect("count");
        for (dst, cons) in bus_pcm.iter_mut().zip(&mut readers) {
            dst.extend(drain_bus(cons, count));
        }
        master_pcm.extend(master_reader.drain(count));
        clock += u64::from(frames);
        step += 1;
    }
    assert_eq!(control.receipts().count(), 8);

    let rel_len = AudioSpec::mono(hz)
        .frame_at(Duration::from_millis(1))
        .expect("rel");
    let specs: [(usize, f32, usize, Option<usize>); 7] = [
        (0, 0.5, 128, None),
        (1, 0.25, 131, None),
        (2, 0.5, 135, None),
        (3, 0.25, 139, None),
        (4, 0.5, 130, None),
        (0, 0.25, 144, None),
        (4, 0.25, 144, Some(150)),
    ];
    let mut oracle = vec![vec![0.0_f32; TOTAL * 2]; 5];
    for (bus, gain, onset, release_at) in specs {
        for frame in onset..TOTAL.min(onset + left_src.len()) {
            let env = match release_at {
                Some(r_at) if frame >= r_at => {
                    let s = u64::try_from(frame - r_at).expect("s");
                    if rel_len == 0 || s >= rel_len {
                        continue;
                    }
                    let step_f: f64 = s.saturating_add(1).as_();
                    let len_f: f64 = rel_len.as_();
                    let pos = (step_f / len_f).clamp(0.0, 1.0);
                    (1.0 - pos).as_()
                }
                _ => 1.0,
            };
            let local = frame - onset;
            oracle[bus][frame * 2] += left_src[local] * gain * env;
            oracle[bus][frame * 2 + 1] += right_src[local] * gain * env;
        }
    }
    assert_eq!(bus_pcm, oracle);
    let delay = plan.graph_delay().get();
    assert!(delay > 0);
    let mut expected_master = vec![0.0_f32; TOTAL * 2];
    for frame in 0..TOTAL.saturating_sub(delay) {
        for bus in &oracle {
            expected_master[(frame + delay) * 2] += bus[frame * 2];
            expected_master[(frame + delay) * 2 + 1] += bus[frame * 2 + 1];
        }
    }
    assert!(expected_master.iter().any(|&sample| sample != 0.0));
    for (got, want) in master_pcm.iter().zip(&expected_master) {
        assert!((got - want).abs() <= 1e-6);
    }
    (bus_pcm, master_pcm)
}

#[kithara::test(native)]
fn controlled_live_uneven_callbacks_match_two_rate_five_bus_stereo_oracle() {
    for hz in [44_100, 48_000] {
        let hz = NonZeroU32::new(hz).expect("rate");
        let (single_buses, single_master) = run_controlled_five_bus_live(hz, &[64]);
        let (uneven_buses, uneven_master) =
            run_controlled_five_bus_live(hz, &[19, 37, 8, 53, 29, 46]);
        assert_eq!(single_buses, uneven_buses);
        assert_eq!(single_master, uneven_master);
    }
}

#[kithara::test(native)]
fn controlled_live_thirty_four_voices_refuse_overflow_at_both_rates() {
    const TOTAL: usize = 320;
    const VOICES: usize = 34;
    const BUSES: usize = 5;
    let partitions = [19_u32, 37, 8, 53, 29, 46];
    for raw in [44_100, 48_000] {
        let hz = NonZeroU32::new(raw).expect("rate");
        let mut pcm = PlanarBuffer::new(&pools(), AudioSpec::stereo(hz), FrameCount::new(128))
            .expect("stereo");
        let left_src: Vec<f32> = (0..128)
            .map(|idx| if idx % 2 == 0 { 0.5 } else { 0.25 })
            .collect();
        let right_src: Vec<f32> = (0..128)
            .map(|idx| if idx % 2 == 0 { -0.25 } else { -0.125 })
            .collect();
        pcm.channel_mut(0).expect("left").copy_from_slice(&left_src);
        pcm.channel_mut(1)
            .expect("right")
            .copy_from_slice(&right_src);
        let clip = Clip::try_new(Arc::new(pcm)).expect("clip");
        let sampler = Sampler::new(
            SamplerConfig::builder()
                .buses(NonZeroUsize::new(BUSES).expect("buses"))
                .voices(NonZeroUsize::new(VOICES).expect("voices"))
                .commands(NonZeroUsize::new(64).expect("commands"))
                .horizon(NonZeroUsize::new(512).expect("horizon"))
                .initial_slots(vec![Some(clip.into())])
                .build(),
        )
        .expect("sampler");
        let (outputs, mut readers) = attach_all(&sampler);
        let (mut graph, mut master_reader) = live_graph_at(64, hz);
        let (registration, mut control) = SamplerRegistration::prepare(
            graph.root.id(),
            DeckId::allocate().expect("deck"),
            sampler,
            outputs,
        )
        .expect("prepared");
        install_sampler(&mut graph, registration).expect("install");
        live_frames(&mut graph, 0, 64);
        let mut bus_pcm: Vec<Vec<f32>> = readers.iter_mut().map(|r| drain_bus(r, 64)).collect();
        let mut master_pcm = master_reader.drain(64);

        let plan = control.snapshot().expect("clock");
        let bus_ids = control.buses().to_vec();
        let mut started = Vec::with_capacity(VOICES);
        for idx in 0..VOICES {
            let mut batch = control.batch();
            let id = batch
                .start(
                    Start::new(SlotId(0))
                        .with_bus(bus_ids[idx % BUSES])
                        .with_gain(0.015_625),
                )
                .expect("start");
            batch
                .submit_at(&plan, SessionFrame::new(128))
                .expect("schedule");
            started.push(id);
        }
        let mut extra = control.batch();
        extra
            .start(Start::new(SlotId(0)).with_bus(bus_ids[4]))
            .expect("extra");
        let extra_seq = extra
            .submit_at(&plan, SessionFrame::new(140))
            .expect("extra at")
            .seq();
        let mut mixed = control.batch();
        mixed.push(Command::Release(started[0])).expect("release");
        mixed
            .start(Start::new(SlotId(0)).with_bus(bus_ids[3]))
            .expect("mixed start");
        let mixed_seq = mixed
            .submit_at(&plan, SessionFrame::new(148))
            .expect("mixed at")
            .seq();

        let total_u64 = u64::try_from(TOTAL).expect("total");
        let mut clock = 64_u64;
        let mut step = 0_usize;
        let mut callbacks = 1_u64;
        while clock < total_u64 {
            let rem = u32::try_from(total_u64 - clock).expect("rem");
            let frames = partitions[step % partitions.len()].min(rem);
            live_frames(&mut graph, clock, frames);
            callbacks += 1;
            assert_eq!(
                control.snapshot().expect("clock").processed_blocks(),
                callbacks
            );
            let count = usize::try_from(frames).expect("count");
            for (dst, cons) in bus_pcm.iter_mut().zip(&mut readers) {
                dst.extend(drain_bus(cons, count));
            }
            master_pcm.extend(master_reader.drain(count));
            clock += u64::from(frames);
            step += 1;
        }

        let mut applied_count = 0_usize;
        let mut refused_seqs = Vec::new();
        for receipt in control.receipts() {
            match receipt.outcome() {
                Outcome::Applied { .. } => applied_count += 1,
                Outcome::Rejected(Rejection::Refused(Refusal::Voices)) => {
                    refused_seqs.push(receipt.seq());
                }
                other @ Outcome::Rejected(_) => panic!("unexpected receipt: {other:?}"),
            }
        }
        assert_eq!(applied_count, VOICES);
        assert_eq!(refused_seqs, vec![extra_seq, mixed_seq]);

        let mut oracle = vec![vec![0.0_f32; TOTAL * 2]; BUSES];
        for idx in 0..VOICES {
            let bus = idx % BUSES;
            for frame in 128..(128 + left_src.len()).min(TOTAL) {
                let local = frame - 128;
                oracle[bus][frame * 2] += left_src[local] * 0.015_625;
                oracle[bus][frame * 2 + 1] += right_src[local] * 0.015_625;
            }
        }
        assert_eq!(bus_pcm, oracle);
        let delay = plan.graph_delay().get();
        assert!(delay > 0);
        let mut expected_master = vec![0.0_f32; TOTAL * 2];
        for frame in 0..TOTAL.saturating_sub(delay) {
            for bus in &oracle {
                expected_master[(frame + delay) * 2] += bus[frame * 2];
                expected_master[(frame + delay) * 2 + 1] += bus[frame * 2 + 1];
            }
        }
        for (got, want) in master_pcm.iter().zip(&expected_master) {
            assert!((got - want).abs() <= 1e-6);
        }
    }
}

#[kithara::test(native)]
fn bus_registration_refuses_overflow_foreign_and_duplicate_ids() {
    let mut host = offline(64, 0.0);
    assert!(matches!(
        Sampler::new(
            SamplerConfig::builder()
                .buses(NonZeroUsize::new(33).expect("buses"))
                .build(),
        ),
        Err(kithara_sampler::SamplerError::Buses {
            requested: 33,
            max: 32
        })
    ));
    assert!(matches!(
        SamplerRegistration::check_bus_count(33),
        Err(SamplerError::Buses {
            requested: 33,
            max: 32
        })
    ));
    let max_wide = bus_bank(32, &[0.015_625; 32]);
    assert_eq!(max_wide.buses().len(), 32);
    let max_control = host.insert_sampler(max_wide).expect("thirty-two buses");
    assert_eq!(max_control.buses().len(), 32);
    render(&mut host, 0..64);
    remove(&mut host, &max_control);
    assert!(host.is_empty());
    let foreign = bus_bank(1, &[0.25]).bus(0).expect("foreign");
    let sampler = bus_bank(2, &[0.25, 0.125]);
    let mut outputs = SamplerOutputs::new();
    outputs
        .attach(foreign, OutputGroup::new())
        .expect("foreign attach");
    assert!(matches!(
        host.insert_sampler_with_outputs(sampler, outputs),
        Err(SamplerError::Bus(bus)) if bus == foreign
    ));
    let sampler = bus_bank(2, &[0.25, 0.125]);
    let bus = sampler.bus(0).expect("bus");
    let mut outputs = SamplerOutputs::new();
    outputs.attach(bus, OutputGroup::new()).expect("first");
    assert!(matches!(
        outputs.attach(bus, OutputGroup::new()),
        Err(SamplerError::Bus(id)) if id == bus
    ));
}

#[kithara::test(native)]
fn remove_sampler_reclaims_bus_pool_bytes_after_pending_work() {
    let pools = pools();
    let mut host = Host::new(
        HostConfig::offline(pools.clone())
            .max_block_frames(NonZeroU32::new(64).expect("block"))
            .settings(HostSettings::builder().sample_rate(rate()).build())
            .limiter(
                LimiterConfig::builder()
                    .lookahead_ms(LookaheadMs::try_from(0.0).expect("delay"))
                    .build(),
            )
            .build(),
    )
    .expect("offline");
    let values = [0.05, 0.10, 0.15];
    let sampler = bus_bank(3, &values);
    let (outputs, _) = attach_all(&sampler);
    let mut control = host
        .insert_sampler_with_outputs(sampler, outputs)
        .expect("attach");
    render(&mut host, 0..64);
    start_buses(&mut control);
    let plan = control.snapshot().expect("clock");
    start(&mut control, &plan, 256).expect("pending");
    render(&mut host, 64..80);
    let live = pools.stats().allocated_bytes;
    remove(&mut host, &control);
    assert!(host.is_empty());
    assert!(pools.stats().allocated_bytes <= live);
    let sampler = bus_bank(3, &values);
    let (outputs, _) = attach_all(&sampler);
    let again = host
        .insert_sampler_with_outputs(sampler, outputs)
        .expect("reuse");
    assert!(pools.stats().allocated_bytes <= live);
    remove(&mut host, &again);
}

#[kithara::test(native)]
fn replacement_refuses_a_retired_bus_id_without_emitting_pcm() {
    let mut host = offline(64, 0.0);
    let first = bus_bank(2, &[0.25, 0.125]);
    let stale = first.bus(1).expect("stale");
    let old = host.insert_sampler(first).expect("first");
    render(&mut host, 0..64);
    remove(&mut host, &old);
    let mut fresh = host
        .insert_sampler(bus_bank(2, &[0.05, 0.10]))
        .expect("fresh");
    render(&mut host, 64..128);
    let live = fresh.bus(0).expect("live");
    let mut batch = fresh.batch();
    batch
        .start(Start::new(SlotId(0)).with_bus(live))
        .expect("valid");
    batch
        .start(Start::new(SlotId(1)).with_bus(stale))
        .expect("stale id still minted");
    batch.submit_next().expect("submit");
    assert_eq!(render(&mut host, 128..132), [0.0; 8]);
    assert!(matches!(
        fresh.receipts().next().expect("refused").outcome(),
        Outcome::Rejected(Rejection::Refused(Refusal::Bus(_)))
    ));
    host.invalidate_audio_route("restart").expect("restart");
    assert_eq!(render(&mut host, 132..196), [0.0; 128]);
    fresh.resume().expect("resume");
    render(&mut host, 196..260);
    let current = fresh.bus(0).expect("current");
    let mut batch = fresh.batch();
    batch
        .start(Start::new(SlotId(0)).with_bus(current))
        .expect("current");
    batch.submit_next().expect("live bus");
    assert_eq!(render(&mut host, 260..324), [0.05; 128]);
}

#[kithara::test(native)]
fn unaccepted_registration_drops_bus_outputs_once() {
    let calls = Arc::new(AtomicUsize::new(0));
    let drops = Arc::new(AtomicUsize::new(0));
    let sampler = bus_bank(1, &[0.25]);
    let bus = sampler.bus(0).expect("first bus");
    let mut group = OutputGroup::new();
    group.push(TapWitness {
        calls: Arc::clone(&calls),
        drops: Arc::clone(&drops),
    });
    let mut outputs = SamplerOutputs::new();
    outputs.attach(bus, group).expect("bus output");
    let (registration, control) = SamplerRegistration::prepare(
        DeckId::allocate().expect("host"),
        DeckId::allocate().expect("deck"),
        sampler,
        outputs,
    )
    .expect("prepared registration");
    drop(registration);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert_eq!(drops.load(Ordering::Relaxed), 1);
    drop(control);
    assert_eq!(drops.load(Ordering::Relaxed), 1);
}

#[kithara::test(native)]
fn sampler_retirement_retries_after_graph_credits_return() {
    let limiter = LimiterConfig::builder()
        .lookahead_ms(LookaheadMs::try_from(0.0).expect("delay"))
        .build();
    let (mut graph, mut reader) = live_graph_with(
        64,
        rate(),
        limiter,
        pools(),
        NonZeroU16::new(128).expect("scopes"),
    );
    let (registration, mut control) = device_bank(graph.root.id(), rate());
    install_sampler(&mut graph, registration).expect("victim installed");
    let deck = graph.deck_nodes.last().expect("victim deck");
    let id = deck.id;
    let link = deck.sampler.as_ref().expect("sampler link");
    let scope = link.scope();
    link.retire();
    let state = &mut *graph;
    close_scope(&mut state.channel, &mut state.abandoned_scopes, scope);
    for clock in [0, 64] {
        live_frames(&mut graph, clock, 64);
        let _ = reader.drain(64);
    }
    assert!(graph.ctx_mut().expect("context").quiescent());
    let capacity = FirewheelConfig::default().channel_capacity;
    for _ in 0..capacity {
        let ctx = graph.ctx_mut().expect("context");
        ctx.reserve().expect("graph credit");
        ctx.update().expect("credit publication");
    }
    assert!(matches!(
        graph.ctx_mut().expect("context").reserve(),
        Err(GraphError::Full)
    ));
    remove_deck(&mut graph, id).expect("deferred retirement");
    let retired = graph
        .retired_decks
        .iter()
        .find(|retired| retired.deck.id == id)
        .expect("retained retirement");
    assert!(!retired.staged);
    assert!(
        retired
            .deck
            .sampler
            .as_ref()
            .is_some_and(SamplerLink::retired)
    );
    for clock in [128, 192, 256, 320] {
        live_frames(&mut graph, clock, 64);
        let _ = reader.drain(64);
    }
    assert!(
        !graph
            .retired_decks
            .iter()
            .any(|retired| retired.deck.id == id)
    );
    assert!(matches!(control.snapshot(), Err(SamplerError::Retired)));
}
