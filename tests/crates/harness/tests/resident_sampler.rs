#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]
#![cfg_attr(all(rtsan, not(rtsan_standalone)), feature(sanitize))]

#[path = "../../../../crates/kithara-sampler/tests/fixtures/voices.rs"]
mod voices;

#[cfg(rtsan)]
use std::io::Read;
use std::{hint::black_box, process};

use assert_no_alloc::{AllocDisabler, assert_no_alloc};
use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{AudioConfig, NoResamplerBackend},
    command::{Outcome, When},
    dsp::{self, filter::Type},
    file::{File, FileConfig, FileSrc},
    hls::{AbrMode, Hls, HlsConfig},
    platform::{
        sync::Arc,
        time::{Duration, WallInstant, sleep},
    },
    render::{self, Loaded, PcmPacket, PlayWorker, PlayWorkerConfig, TrackConfig},
    signal::{self, OutputContext, SessionFrame},
    stream::{AudioCodec, ContainerFormat, MediaInfo},
};
use kithara_integration_tests::{
    HlsFixtureBuilder, TestServerHelper, hls_fixture::create_test_downloader,
};
use kithara_sampler::{
    Clip, Command, DfdDispatcher, DfdSlice, DfdTail, Direction, Lfo, LfoWave, ModRoute, ModSource,
    ModTarget, SampleBacking, Sampler, SamplerConfig, SamplerControl, SamplerRender, Seq, SlotId,
    Start, VoiceFilter, VoiceId, ZeroRateMode,
};
use kithara_test_fixtures::signal::wav_from_fn;
use kithara_test_utils::bufpool::{TestPools, pools};
use voices::{FRAMES, HEAD, modulated, output, pcm, receiver};

#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

const HOP: usize = 128;

fn clip(frames: usize) -> Clip {
    let mut pcm = pcm(frames);
    pcm.as_samples_mut().fill(0.25);
    Clip::try_new(Arc::new(pcm)).expect("finite clip")
}

fn tone(frame: usize) -> i16 {
    const TONE: [i16; 8] = [8192, -4096, 6144, -2048, 10240, -8192, 3072, -5120];

    TONE[frame % TONE.len()]
}

fn level(frame: usize) -> f32 {
    f32::from(tone(frame)) / 32768.0
}

fn wave(frames: usize) -> Clip {
    let mut buf = pcm(frames);
    for ch in 0..2 {
        let plane = buf.channel_mut(ch).expect("stereo");
        for (i, sample) in plane.iter_mut().enumerate() {
            let phase = f32::from(u16::try_from(i).expect("frame"));
            *sample = (phase * 0.13).sin() * 0.4;
        }
    }
    Clip::try_new(Arc::new(buf)).expect("finite clip")
}

fn tone_clip(frames: usize) -> Clip {
    let mut buf = pcm(frames);
    for ch in 0..2 {
        let plane = buf.channel_mut(ch).expect("stereo");
        for (i, sample) in plane.iter_mut().enumerate() {
            *sample = level(i);
        }
    }
    Clip::try_new(Arc::new(buf)).expect("finite clip")
}

fn pad(start: Start) -> Start {
    start.with_rate(0.0).with_zero_rate(ZeroRateMode::DronePad)
}

#[kithara::rtsan_forbid_blocking]
fn realtime<T, F: FnOnce() -> T>(f: F) -> T {
    f()
}

struct Probe {
    control: SamplerControl,
    applied: OutputContext,
    sampler: SamplerRender,
}

impl Probe {
    fn new() -> Self {
        let region = pools();
        let b = SamplerConfig::builder();
        let cfg = b.dfd_streams(1).build();
        let (control, sampler) = Sampler::with_drones(cfg, 1, &region)
            .expect("sampler setup")
            .split();
        Self {
            control,
            applied: output(SessionFrame::new(0), 0),
            sampler,
        }
    }

    fn block(
        &mut self,
        frames: usize,
        when: When<SessionFrame>,
        commands: Vec<Command>,
        active: usize,
        underruns: usize,
    ) -> Vec<f32> {
        let unbind = matches!(commands.first(), Some(Command::Bind { backing: None, .. }));
        let seq = (!commands.is_empty()).then(|| {
            match when {
                When::Next => self.control.submit_next(commands),
                When::At(at) => self.control.submit_at(&self.applied, at, commands),
                When::Deferred => panic!("unsupported fixture timing"),
            }
            .expect("submit")
        });
        self.process(frames, when, seq, unbind, active, underruns)
    }

    fn due(&mut self, at: i64, commands: Vec<Command>, active: usize) -> Vec<f32> {
        let end = self.end();
        assert!(at >= end && at < end + i64::try_from(HOP).expect("hop"));
        self.block(HOP, When::At(SessionFrame::new(at)), commands, active, 0)
    }

    fn end(&self) -> i64 {
        self.applied.output_frames().end.into()
    }

    fn process(
        &mut self,
        frames: usize,
        when: When<SessionFrame>,
        seq: Option<Seq>,
        unbind: bool,
        active: usize,
        underruns: usize,
    ) -> Vec<f32> {
        let block = output(self.applied.output_frames().end, frames);
        let mut left = vec![0.0; frames];
        let mut right = vec![0.0; frames];
        let out = &mut [left.as_mut_slice(), right.as_mut_slice()];
        let render = || self.sampler.render(&block, out);
        let report = assert_no_alloc(|| realtime(render)).expect("render");
        self.applied = block;
        assert_eq!(report.active_voices(), active);
        assert_eq!(
            (report.tail_underruns(), report.tail_failures()),
            (underruns, 0)
        );
        assert_eq!(left, right);
        if let Some(seq) = seq {
            let receipt = self.control.receipts().next().expect("next block receipt");
            assert_eq!(receipt.seq(), seq);
            match (when, receipt.outcome()) {
                (When::At(want), Outcome::Applied { at, .. }) => assert_eq!(*at, want),
                (_, Outcome::Applied { .. }) => {}
                other => panic!("receipt {other:?}"),
            }
            if unbind {
                for cmd in receipt.commands() {
                    assert!(matches!(cmd, Command::Bind { backing, .. } if backing.is_some()));
                }
            }
        }
        left
    }

    fn start_tail(
        &mut self,
        backing: SampleBacking,
        start: Start,
        tail: Option<DfdTail>,
    ) -> (VoiceId, Vec<f32>) {
        let mut batch = self.control.batch();
        batch
            .push(Command::Bind {
                slot: SlotId(0),
                backing: Some(backing.into()),
            })
            .expect("bind");
        let voice = batch.start(start).expect("start");
        if tail.is_some() {
            batch
                .push(Command::AttachTail { voice, tail })
                .expect("attach");
        }
        let seq = batch.submit_next().expect("submit");
        (voice, self.started(seq, 1))
    }

    fn started(&mut self, seq: Seq, active: usize) -> Vec<f32> {
        self.process(HOP, When::Next, Some(seq), false, active, 0)
    }

    fn step(&mut self, commands: Vec<Command>, active: usize, underruns: usize) -> [f32; HOP] {
        self.block(HOP, When::Next, commands, active, underruns)
            .try_into()
            .expect("hop block")
    }
}

#[kithara::test]
fn resident_sampler_reverses_a_pitched_slice_across_loop_boundaries() {
    let mut p = Probe::new();
    let slice = tone_clip(12).slice(2..10).expect("eight frames");
    let start = Start::new(SlotId(0))
        .with_direction(Direction::Reverse)
        .with_semitones(12.0)
        .with_loop(0..8);
    let (voice, block) = p.start_tail(slice.into(), start, None);
    assert_eq!(
        block,
        [level(9), level(7), level(5), level(3)].repeat(HOP / 4)
    );
    assert_eq!(p.step(vec![Command::Stop(voice)], 0, 0), [0.0; HOP]);
    let unbind = Command::Bind {
        slot: SlotId(0),
        backing: None,
    };
    assert_eq!(p.step(vec![unbind], 0, 0), [0.0; HOP]);
}

#[kithara::test]
fn resident_sampler_callback_starts_mixes_stops_ends_and_retires_without_allocation() {
    let mut p = Probe::new();
    let clip = clip(4096);
    let bind = |slot, backing| Command::Bind {
        slot: SlotId(slot),
        backing,
    };
    let whole = clip.slice(0..4096).expect("whole");
    let short = clip.slice(0..32).expect("short");
    drop(clip);
    let binds = vec![bind(0, Some(whole.into())), bind(1, Some(short.into()))];
    assert_eq!(p.step(binds, 0, 0), [0.0; 128]);
    let next = |slot| Start::new(SlotId(slot));
    let mut batch = p.control.batch();
    let voice = batch.start(next(0)).expect("dry");
    let release = batch.start(modulated(next(0))).expect("envelope");
    let pad = batch.start(pad(next(0))).expect("drone");
    for start in [
        next(0).with_direction(Direction::Reverse),
        next(0).with_loop(0..64),
        next(0).with_rate(1.5),
        next(1),
        next(0).with_filter(VoiceFilter::biquad(Type::HighPass, 600.0, 0.707)),
    ] {
        batch.start(start).expect("start");
    }
    let seq = batch.submit_next().expect("submit starts");
    assert_ne!(p.started(seq, 7), [0.0; 128]);
    let changes = vec![
        Command::Gain { voice, gain: 0.5 },
        Command::Stop(voice),
        Command::Release(release),
        Command::Scrub {
            voice: pad,
            position: 32.0,
        },
    ];
    assert_ne!(p.step(changes, 6, 0), [0.0; 128]);
    assert_ne!(p.step(Vec::new(), 5, 0), [0.0; 128]);
    assert_eq!(p.step(vec![bind(0, None), bind(1, None)], 0, 0), [0.0; 128]);
}

#[kithara::test]
fn resident_sampler_spectral_drone_commands_fade_and_reacquire_without_allocation() {
    let mut p = Probe::new();
    let clip = wave(FRAMES);
    let whole = clip.slice(0..FRAMES).expect("whole");
    drop(clip);
    let bind = Command::Bind {
        slot: SlotId(0),
        backing: Some(whole.into()),
    };
    assert_eq!(p.step(vec![bind], 0, 0), [0.0; HOP]);
    let start = modulated(pad(Start::new(SlotId(0))));
    let (voice, seq) = p.control.trigger_next(start).expect("pad");
    let mut held = p.started(seq, 1);
    for _ in 0..7 {
        held.extend(p.step(Vec::new(), 1, 0));
    }
    assert!(held.iter().copied().all(f32::is_finite));
    assert!(held.iter().any(|&s| s != 0.0));
    assert!(held.windows(2).any(|w| w[0] != w[1]));
    let scrub_at = p.end() + 1;
    let scrubbed = p.due(
        scrub_at,
        vec![Command::Scrub {
            voice,
            position: 400.0,
        }],
        1,
    );
    let filter_at = p.end() + 1;
    let filtered = p.due(
        filter_at,
        vec![Command::Filter {
            voice,
            filter: VoiceFilter::biquad(Type::LowPass, 900.0, 0.707),
        }],
        1,
    );
    let lfo_at = p.end() + 1;
    p.due(
        lfo_at,
        vec![Command::Lfo {
            voice,
            lfo: Lfo::new(LfoWave::Triangle, 4.0),
        }],
        1,
    );
    let mod_at = p.end() + 1;
    let modulated_out = p.due(
        mod_at,
        vec![Command::Modulate {
            voice,
            routes: vec![ModRoute::new(ModSource::Lfo, ModTarget::Gain, 0.35)],
        }],
        1,
    );
    assert_ne!(scrubbed, held[held.len() - HOP..]);
    assert_ne!(filtered, scrubbed);
    assert!(modulated_out.iter().any(|&s| s != 0.0));
    let fade_at = p.end();
    p.control
        .submit_at(
            &p.applied,
            SessionFrame::new(fade_at),
            vec![Command::Rate { voice, rate: 1.0 }],
        )
        .expect("fade");
    let faded = p.block(64, When::Next, Vec::new(), 1, 0);
    assert_eq!(faded.len(), 64);
    let fade_seq_receipt = p.control.receipts().next().expect("fade receipt");
    assert!(matches!(
        fade_seq_receipt.outcome(),
        Outcome::Applied { at, .. } if *at == SessionFrame::new(fade_at)
    ));
    let reacq_at = p.end();
    p.control
        .submit_at(
            &p.applied,
            SessionFrame::new(reacq_at),
            vec![
                Command::Rate { voice, rate: 0.0 },
                Command::Scrub {
                    voice,
                    position: 0.0,
                },
            ],
        )
        .expect("reacquire");
    let rising = p.block(64, When::Next, Vec::new(), 1, 0);
    assert_eq!(rising.len(), 64);
    let reacq_receipt = p.control.receipts().next().expect("reacquire receipt");
    assert!(matches!(
        reacq_receipt.outcome(),
        Outcome::Applied { at, .. } if *at == SessionFrame::new(reacq_at)
    ));
    let mut again = Vec::new();
    for _ in 0..4 {
        again.extend(p.step(Vec::new(), 1, 0));
    }
    assert!(again.iter().any(|&s| s != 0.0));
    p.due(p.end(), vec![Command::Release(voice)], 1);
    let tail = p.step(Vec::new(), 0, 0);
    assert!(tail[..63].iter().any(|&s| s != 0.0));
    assert_eq!(tail[64..], [0.0; HOP / 2]);
}

type Dispatcher = DfdDispatcher<TestPools>;

async fn ready(
    dispatcher: &mut Dispatcher,
    worker: &PlayWorker<TestPools>,
    sample: fn(usize) -> i16,
) -> Loaded<DfdTail> {
    let dir = tempfile::tempdir().expect("WAV directory");
    let path = dir.path().join("tail.wav");
    std::fs::write(&path, wav_from_fn(48_000, 2, FRAMES, sample)).expect("write WAV");
    let store = AssetStore::builder(worker.pools().clone());
    let store = store.backend(StorageBackend::Memory).build();
    let file = FileConfig::for_src(FileSrc::Local(path));
    let file = file.store(store).build();
    let audio = AudioConfig::<File<TestPools>, NoResamplerBackend>::for_stream(file).build();
    let slice = DfdSlice::try_new(clip(HEAD), 0, FRAMES, None).expect("head");
    let request = dispatcher.request(audio, TrackConfig::default(), &slice);
    wait_for_tail(dispatcher, request.expect("open")).await
}

async fn wait_for_tail(dispatcher: &mut Dispatcher, seq: Seq) -> Loaded<DfdTail> {
    loop {
        if let Some(result) = dispatcher.poll().next() {
            let (received, loaded) = result.expect("preloaded receiver");
            assert_eq!(received, seq);
            sleep(Duration::from_millis(5)).await;
            return loaded;
        }
        sleep(Duration::from_millis(1)).await;
    }
}

fn play_ready(backing: SampleBacking, tail: Option<DfdTail>, blocks: usize) -> (Probe, Vec<f32>) {
    let mut p = Probe::new();
    let start = modulated(Start::new(SlotId(0)));
    let (_, mut out) = p.start_tail(backing, start, tail);
    for _ in 1..blocks {
        out.extend(p.step(Vec::new(), 1, 0));
    }
    (p, out)
}

#[kithara::test(tokio, native, flash(false))]
async fn resident_sampler_recycles_starves_replaces_and_retires_tails() {
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let mut dispatcher = Dispatcher::try_new(worker.clone()).expect("dispatcher");
    let first = ready(&mut dispatcher, &worker, |_| 16384).await;
    let second = ready(&mut dispatcher, &worker, |_| -16384).await;
    assert_ne!(first.lane, second.lane);
    let (mut ring, tail) = receiver(&[0.75; HEAD * 2]);
    let mut p = Probe::new();
    let dfd = DfdSlice::try_new(clip(HEAD), 0, FRAMES, None).expect("head");
    let (voice, pcm) = p.start_tail(dfd.into(), Start::new(SlotId(0)), Some(tail));
    let attach = |tail| Command::AttachTail { voice, tail };
    assert_eq!(pcm[..HEAD], [0.25; HEAD]);
    assert_eq!(pcm[HEAD..], [0.75; HEAD]);
    assert_eq!(p.step(Vec::new(), 1, 128), [0.0; 128]);
    assert!(matches!(ring.returned(), Some(PcmPacket::Chunk(c)) if c.meta.frame_offset == 64));
    assert_eq!(p.step(vec![attach(Some(first.opened))], 1, 0), [0.5; 128]);
    assert!(p.control.reclaim_dfd().is_empty());
    assert_eq!(p.step(vec![attach(Some(second.opened))], 1, 0), [-0.5; 128]);
    assert_eq!(p.control.reclaim_dfd(), [first.lane]);
    let released = dispatcher.release(first.lane);
    released.expect("release replaced lane");
    assert_eq!(p.step(vec![Command::Stop(voice)], 0, 0), [0.0; 128]);
    assert_eq!(p.control.reclaim_dfd(), [second.lane]);
    let released = dispatcher.release(second.lane);
    released.expect("release stopped lane");
    drop(dispatcher);
    let stopped =
        kithara::platform::tokio::task::spawn_blocking(move || worker.shutdown_and_join());
    stopped.await.expect("join task").expect("worker shutdown");
}

#[kithara::test(tokio, native, flash(false))]
async fn resident_sampler_modulated_dfd_matches_resident_and_reclaims_once() {
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let mut dispatcher = Dispatcher::try_new(worker.clone()).expect("dispatcher");
    let resident = tone_clip(FRAMES);
    let whole = resident.slice(0..FRAMES).expect("whole");
    let (_, oracle) = play_ready(whole.into(), None, 4);
    assert!(oracle.iter().any(|&s| s != 0.0));
    let loaded = ready(&mut dispatcher, &worker, tone).await;
    let dfd = DfdSlice::try_new(tone_clip(HEAD), 0, FRAMES, None).expect("head");
    let (mut p, handoff) = play_ready(dfd.into(), Some(loaded.opened), 4);
    assert_eq!(handoff, oracle);
    p.step(
        vec![Command::Bind {
            slot: SlotId(0),
            backing: None,
        }],
        0,
        0,
    );
    assert_eq!(p.control.reclaim_dfd(), [loaded.lane]);
    assert!(p.control.reclaim_dfd().is_empty());
    dispatcher
        .release(loaded.lane)
        .expect("release compared lane");
    let natural = ready(&mut dispatcher, &worker, tone).await;
    let dfd = DfdSlice::try_new(tone_clip(HEAD), 0, FRAMES, None).expect("head");
    let mut p = Probe::new();
    p.start_tail(dfd.into(), Start::new(SlotId(0)), Some(natural.opened));
    for n in 1..FRAMES / HOP {
        p.step(Vec::new(), usize::from(n + 1 < FRAMES / HOP), 0);
    }
    assert_eq!(p.control.reclaim_dfd(), [natural.lane]);
    assert!(p.control.reclaim_dfd().is_empty());
    dispatcher
        .release(natural.lane)
        .expect("release natural lane");
    let released = ready(&mut dispatcher, &worker, tone).await;
    let dfd = DfdSlice::try_new(tone_clip(HEAD), 0, FRAMES, None).expect("head");
    let release = |backing, receiver| {
        let mut p = Probe::new();
        let start = modulated(Start::new(SlotId(0)));
        let (voice, _) = p.start_tail(backing, start, receiver);
        p.step(Vec::new(), 1, 0);
        let first = p.due(p.end(), vec![Command::Release(voice)], 1);
        let tail = p.step(Vec::new(), 0, 0);
        assert!(first.iter().any(|&s| s != 0.0));
        assert!(tail[..63].iter().any(|&s| s != 0.0));
        assert_eq!(tail[64..], [0.0; HOP / 2]);
        (p, first, tail)
    };
    let (_, first, tail) = release(resident.into(), None);
    let (mut voice_probe, streamed, end) = release(dfd.into(), Some(released.opened));
    assert_eq!(streamed, first);
    assert_eq!(end, tail);
    assert_eq!(voice_probe.control.reclaim_dfd(), [released.lane]);
    assert!(voice_probe.control.reclaim_dfd().is_empty());
    dispatcher
        .release(released.lane)
        .expect("release tail lane");
    drop(voice_probe);
    let rejected = ready(&mut dispatcher, &worker, tone).await;
    let mut p = Probe::new();
    let mut batch = p.control.batch();
    let voice = batch.start(Start::new(SlotId(0))).expect("mint");
    batch
        .push(Command::AttachTail {
            voice,
            tail: Some(rejected.opened),
        })
        .expect("attach");
    let seq = batch.submit_next().expect("submit unbound");
    p.step(Vec::new(), 0, 0);
    assert_eq!(p.control.reclaim_dfd(), [rejected.lane]);
    assert!(p.control.reclaim_dfd().is_empty());
    let receipt = p.control.receipts().next().expect("retained refusal");
    assert_eq!(receipt.seq(), seq);
    assert!(matches!(receipt.outcome(), Outcome::Rejected(_)));
    dispatcher
        .release(rejected.lane)
        .expect("release rejected lane");
    drop(dispatcher);
    let stopped =
        kithara::platform::tokio::task::spawn_blocking(move || worker.shutdown_and_join());
    stopped.await.expect("join task").expect("worker shutdown");
}

#[kithara::test(native, flash(false), timeout(Long))]
fn resident_sampler_negative_controls_abort() {
    const TEST: &str = "resident_sampler_negative_controls_abort";
    const KEY: &str = "KITHARA_RESIDENT_SAMPLER_CONTROL";
    let exe = std::env::current_exe().expect("test binary");
    match std::env::var(KEY).as_deref() {
        Ok("allocate") => {
            return drop(assert_no_alloc(|| black_box(Vec::<u8>::with_capacity(257))));
        }
        Ok("destroy") => {
            let owned = black_box(Vec::<u8>::with_capacity(259));
            return assert_no_alloc(|| drop(owned));
        }
        #[cfg(rtsan)]
        Ok("block") => {
            let mut file = std::fs::File::open(&exe).expect("open binary");
            return realtime(|| file.read_exact(&mut [0])).expect("read binary");
        }
        _ => {}
    }
    let mut cmd = process::Command::new(&exe);
    cmd.args(["--exact", TEST, "--nocapture", "--test-threads=1"]);
    if cfg!(rtsan) {
        let mut options = std::env::var_os("RTSAN_OPTIONS").unwrap_or_default();
        if !options.is_empty() {
            options.push(":");
        }
        options.push("symbolize=0");
        cmd.env("RTSAN_OPTIONS", options);
    }
    let started = WallInstant::now();
    for (case, reason) in [
        ("allocate", "memory allocation of 257 bytes failed"),
        ("destroy", "memory allocation of 259 bytes failed"),
        #[cfg(rtsan)]
        ("block", "unsafe function `read` in real-time context"),
    ] {
        let now = WallInstant::now();
        eprintln!("{TEST} mode={case} start={:?}", now.duration_since(started));
        let output = cmd.env(KEY, case).output();
        eprintln!("{TEST} mode={case} elapsed={:?}", now.elapsed());
        let out = output.expect("run negative control");
        let err = String::from_utf8_lossy(&out.stderr);
        let failed = !out.status.success() && err.contains(reason);
        assert!(failed, "{case}: {err}");
    }
}

#[kithara::test(tokio, native, flash(false))]
async fn file_and_hls_share_one_sampler_dispatcher() {
    let wav = wav_from_fn(48_000, 2, 48_000, tone);
    let server = TestServerHelper::new()
        .await
        .create_hls(
            HlsFixtureBuilder::new()
                .segments_per_variant(1)
                .segment_size(wav.len())
                .segment_duration_secs(1.0)
                .codecs("wav".to_owned())
                .custom_data(Arc::new(wav)),
        )
        .await
        .expect("HLS fixture");
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let mut dispatcher = Dispatcher::try_new(worker.clone()).expect("dispatcher");
    let file = ready(&mut dispatcher, &worker, tone).await;
    let store = AssetStore::builder(worker.pools().clone())
        .backend(StorageBackend::Memory)
        .build();
    let config = HlsConfig::for_url(server.master_url())
        .downloader(create_test_downloader())
        .store(store)
        .pools(worker.pools().clone())
        .initial_abr_mode(AbrMode::manual(0))
        .build();
    let info = MediaInfo::builder()
        .maybe_codec(Some(AudioCodec::Pcm))
        .maybe_container(Some(ContainerFormat::Wav))
        .build();
    let audio = AudioConfig::<Hls<TestPools>, NoResamplerBackend>::for_stream(config)
        .media_info(info)
        .build();
    let slice = DfdSlice::try_new(tone_clip(HEAD), 0, FRAMES, None).expect("head");
    let seq = dispatcher
        .request(audio, TrackConfig::default(), &slice)
        .expect("HLS request");
    let hls = wait_for_tail(&mut dispatcher, seq).await;
    assert_ne!(file.lane, hls.lane);
    for loaded in [file, hls] {
        let mut probe = Probe::new();
        let (voice, out) = probe.start_tail(
            slice.clone().into(),
            Start::new(SlotId(0)),
            Some(loaded.opened),
        );
        assert_eq!(out, (0..HOP).map(level).collect::<Vec<_>>());
        probe.step(vec![Command::Stop(voice)], 0, 0);
        assert_eq!(probe.control.reclaim_dfd(), [loaded.lane]);
        dispatcher.release(loaded.lane).expect("release");
    }
    drop(dispatcher);
    kithara::platform::tokio::task::spawn_blocking(move || worker.shutdown_and_join())
        .await
        .expect("join task")
        .expect("worker shutdown");
}
