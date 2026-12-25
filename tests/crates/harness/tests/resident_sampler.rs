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
    file::{File, FileConfig, FileSrc},
    platform::{
        sync::Arc,
        time::{Duration, sleep},
    },
    render::{self, Loaded, PcmPacket, PlayWorker, PlayWorkerConfig, TrackConfig},
    signal::{self, OutputContext, SessionFrame},
};
use kithara_command::{Outcome, When};
use kithara_dsp::filter::Type;
use kithara_sampler::{
    Clip, Command, Control, DfdDispatcher, DfdSlice, DfdTail, Direction, Sampler, SamplerConfig,
    SlotId, Start, VoiceFilter, ZeroRateMode, sampler,
};
use kithara_test_fixtures::signal::wav_from_fn;
use kithara_test_utils::bufpool::{TestPools, pools};
use voices::{FRAMES, HEAD, modulated, output, pcm, receiver};

#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

fn clip(frames: usize) -> Clip {
    let mut pcm = pcm(frames);
    pcm.as_samples_mut().fill(0.25);
    Clip::try_new(Arc::new(pcm)).expect("finite clip")
}

#[kithara::rtsan_forbid_blocking]
fn realtime<T>(f: impl FnOnce() -> T) -> T {
    f()
}

struct Probe {
    control: Control,
    applied: OutputContext,
    sampler: Sampler,
}

impl Probe {
    fn new() -> Self {
        let cfg = SamplerConfig::builder()
            .max_drone_voices(1)
            .dfd_streams(1)
            .build();
        let (control, sampler) = sampler(cfg);
        Self {
            control,
            applied: output(SessionFrame::new(0), 0),
            sampler,
        }
    }

    fn step(&mut self, commands: Vec<Command>, active: usize, underruns: usize) -> [f32; 128] {
        let block = output(self.applied.output_frames().end, 128);
        let unbind = matches!(commands.first(), Some(Command::Bind { backing: None, .. }));
        let seq = (!commands.is_empty()).then(|| {
            self.control
                .submit(&self.applied, When::Next, commands)
                .expect("submit")
        });
        let (mut left, mut right) = ([0.0; 128], [0.0; 128]);
        let render = || {
            self.sampler
                .render(&block, &mut [left.as_mut_slice(), right.as_mut_slice()])
        };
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
            assert!(matches!(receipt.outcome(), Outcome::Applied { .. }));
            if unbind {
                for cmd in &receipt.batch().commands {
                    assert!(matches!(
                        cmd,
                        Command::Bind {
                            backing: Some(_),
                            ..
                        }
                    ));
                }
            }
        }
        left
    }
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
    let mut next = |slot| Start::new(p.control.voice().expect("generation"), SlotId(slot));
    let (dry, env, drone) = (next(0), next(0), next(0));
    let (voice, release, pad) = (dry.voice(), env.voice(), drone.voice());
    let hp = VoiceFilter::biquad(Type::HighPass, 600.0, 0.707);
    let starts = [
        dry,
        modulated(env),
        drone.with_zero_rate(ZeroRateMode::DronePad).with_rate(0.0),
        next(0).with_direction(Direction::Reverse),
        next(0).with_span(0..64),
        next(0).with_rate(1.5),
        next(1),
        next(0).with_filter(hp),
    ];
    let starts = starts.into_iter().map(Command::Start).collect();
    assert_ne!(p.step(starts, 7, 0), [0.0; 128]);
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

type Dispatcher = DfdDispatcher<TestPools, File<TestPools>>;

async fn ready(
    dispatcher: &mut Dispatcher,
    worker: &PlayWorker<TestPools>,
    value: i16,
) -> Loaded<DfdTail> {
    let dir = tempfile::tempdir().expect("WAV directory");
    let path = dir.path().join("tail.wav");
    std::fs::write(&path, wav_from_fn(48_000, 2, FRAMES, |_| value)).expect("write WAV");
    let store = AssetStore::builder(worker.pools().clone());
    let store = store.backend(StorageBackend::Memory).build();
    let file = FileConfig::for_src(FileSrc::Local(path))
        .store(store)
        .build();
    let audio = AudioConfig::<File<TestPools>, NoResamplerBackend>::for_stream(file).build();
    let request = dispatcher.request(audio, TrackConfig::default(), Duration::ZERO, 0);
    let seq = request.expect("open");
    loop {
        if let Some(result) = dispatcher.poll().next() {
            let (received, loaded) = result.expect("preloaded receiver");
            assert_eq!(received, seq);
            return loaded;
        }
        sleep(Duration::from_millis(1)).await;
    }
}

#[kithara::test(tokio, native, flash(false))]
async fn resident_sampler_recycles_starves_replaces_and_retires_tails() {
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let mut dispatcher = Dispatcher::try_new(worker.clone()).expect("dispatcher");
    let first = ready(&mut dispatcher, &worker, 16384).await;
    let second = ready(&mut dispatcher, &worker, -16384).await;
    assert_ne!(first.lane, second.lane);
    let (mut ring, tail) = receiver(&[0.75; HEAD * 2]);
    let mut p = Probe::new();
    let voice = p.control.voice().expect("generation");
    let attach = |tail| Command::AttachTail { voice, tail };
    let slot = SlotId(0);
    let dfd = DfdSlice::try_new(clip(HEAD), 0, FRAMES, None).expect("head");
    let bind = Command::Bind {
        slot,
        backing: Some(dfd.into()),
    };
    let start = Command::Start(Start::new(voice, slot));
    let pcm = p.step(vec![bind, start, attach(Some(tail))], 1, 0);
    assert_eq!(pcm[..HEAD], [0.25; HEAD]);
    assert_eq!(pcm[HEAD..], [0.75; HEAD]);
    assert_eq!(p.step(Vec::new(), 1, 128), [0.0; 128]);
    assert!(matches!(ring.returned(), Some(PcmPacket::Chunk(c)) if c.meta.frame_offset == 64));
    assert_eq!(p.step(vec![attach(Some(first.opened))], 1, 0), [0.5; 128]);
    assert!(p.control.reclaim_dfd().is_empty());
    assert_eq!(p.step(vec![attach(Some(second.opened))], 1, 0), [-0.5; 128]);
    assert_eq!(p.control.reclaim_dfd(), [first.lane]);
    dispatcher
        .release(first.lane)
        .expect("release replaced lane");
    assert_eq!(p.step(vec![Command::Stop(voice)], 0, 0), [0.0; 128]);
    assert_eq!(p.control.reclaim_dfd(), [second.lane]);
    dispatcher
        .release(second.lane)
        .expect("release stopped lane");
    drop(dispatcher);
    worker.shutdown_and_join().expect("worker shutdown");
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
    for (case, reason) in [
        ("allocate", "memory allocation of 257 bytes failed"),
        ("destroy", "memory allocation of 259 bytes failed"),
        #[cfg(rtsan)]
        ("block", "unsafe function `read` in real-time context"),
    ] {
        let out = process::Command::new(&exe)
            .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
            .env(KEY, case)
            .output()
            .expect("control");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains(reason),
            "{case}: {err}"
        );
    }
}
