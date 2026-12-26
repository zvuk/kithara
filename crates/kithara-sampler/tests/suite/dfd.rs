use kithara_assets::{AssetStore, StorageBackend};
use kithara_audio::{AudioConfig, AudioRead, NoResamplerBackend, mock::TestPcmReader};
use kithara_dsp::filter::Response;
use kithara_file::{File, FileConfig, FileSrc};
use kithara_platform::{CancelToken, time::Duration};
use kithara_render::{PlayWorker, PlayWorkerConfig, TrackConfig};
use kithara_sampler::{
    Adsr, Command, DfdDispatcher, DfdLoad, DfdTail, Direction, Lfo, LfoWave, LoadError, ModRoute,
    ModSource, ModTarget, Refusal, SampleBacking, SamplerConfig, SlotId, Start, VoiceFilter,
};
use kithara_signal::AudioSpec;
use kithara_test_utils::{
    TestTempDir,
    bufpool::{TestPools, pools},
    cancel_token, cancel_token_cancelled, kithara, temp_dir,
};

use super::{
    support::{RATE, Rig, applied_at, bits, count, hz, mono_clip},
    voices::{play, refused},
};

const FRAMES: usize = 256;
const HEAD: usize = 64;

#[kithara::test(tokio, native, flash(false))]
async fn dfd_admission_tail_continuity_underrun_and_retirement(
    cancel_token: CancelToken,
    cancel_token_cancelled: CancelToken,
    temp_dir: TestTempDir,
) {
    let pcm: Vec<f32> = (0..FRAMES)
        .map(|i| f32::from(u16::try_from(i + 1).expect("fixture frame")) / 256.0)
        .collect();
    let reader = || TestPcmReader::with_samples(AudioSpec::mono(hz(RATE)), pcm.clone());
    let t80 = reader().spec().duration_for(80).expect("invariant: t");
    let mut wav = Vec::with_capacity(68 + FRAMES * 4);
    wav.extend_from_slice(b"RIFF<\x04\x00\x00WAVEfmt \x28\x00\x00\x00\xfe\xff\x01\x00");
    wav.extend_from_slice(b"\x80\xbb\x00\x00\x00\xee\x02\x00\x04\x00\x20\x00");
    wav.extend_from_slice(b"\x16\x00\x20\x00\x04\x00\x00\x00\x03\x00\x00\x00\x00\x00\x10\x00");
    wav.extend_from_slice(b"\x80\x00\x00\xaa\x00\x38\x9b\x71data\x00\x04\x00\x00");
    wav.extend(pcm.iter().copied().flat_map(f32::to_le_bytes));
    let load = DfdLoad::new(count(HEAD)).with_loop_span(96..160);
    let slice = load.materialize(&mut reader(), &pools(), &cancel_token);
    let slice = slice.expect("invariant: head");
    assert_eq!(slice.attack_head().pcm().frames().get(), HEAD);
    assert_eq!(slice.total_frames(), FRAMES);
    assert!(!slice.is_fully_resident());
    let head = slice.attack_head().pcm();
    assert_eq!(head.channel(0).expect("invariant: mono"), &pcm[..HEAD]);
    let (at, loop_head) = slice.loop_head().expect("invariant: loop");
    assert_eq!((*at, loop_head.pcm().frames().get()), (96, HEAD));
    let mut source = reader();
    let first_load = DfdLoad::new(count(16)).with_frames(count(40));
    let second_load = DfdLoad::new(count(16))
        .with_frames(count(32))
        .with_start(t80);
    let mut load_slice = |req: DfdLoad| {
        req.materialize(&mut source, &pools(), &cancel_token)
            .expect("slice")
    };
    let (first, second) = (load_slice(first_load), load_slice(second_load));
    assert_eq!((first.source_start(), first.total_frames()), (0, 40));
    assert_eq!((second.source_start(), second.total_frames()), (80, 32));
    let cancelled = DfdLoad::new(count(8));
    let cancelled = cancelled.materialize(&mut reader(), &pools(), &cancel_token_cancelled);
    assert!(matches!(cancelled, Err(LoadError::Cancelled)));
    let bind = |slot, backing| Command::Bind {
        slot: SlotId(slot),
        backing: Some(backing),
    };
    let mut rig = Rig::new(SamplerConfig::builder().dfd_streams(1).build());
    rig.next(vec![bind(0, slice.clone().into()), bind(1, slice.into())]);
    let (reverse, seq) = play(&mut rig, 0, 0, |s| s.with_direction(Direction::Reverse));
    rig.render(4);
    assert_eq!(
        rig.outcomes().pop(),
        Some((seq, refused(Refusal::ReverseDfd(reverse))))
    );
    let (voice, _) = play(&mut rig, 4, 0, |s| s);
    let (_, busy) = play(&mut rig, 8, 1, |s| s);
    assert_eq!(rig.render(HEAD), pcm[..HEAD]);
    assert_eq!(
        rig.outcomes().pop(),
        Some((busy, refused(Refusal::DfdStreams)))
    );
    for cmd in [
        Command::Loop {
            voice,
            span: Some(0..HEAD + 1),
        },
        Command::Scrub {
            voice,
            position: 0.0,
        },
    ] {
        let seq = rig.next(vec![cmd]);
        assert_eq!(rig.render(8), [0.0; 8]);
        assert_eq!(rig.last_report.tail_underruns(), 8);
        assert_eq!(rig.outcomes(), [(seq, refused(Refusal::Unbuffered(voice)))]);
    }
    let path = temp_dir.write("tone.wav", &wav);
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let store = AssetStore::builder(worker.pools().clone());
    let store = store.backend(StorageBackend::Memory).build();
    let disp = DfdDispatcher::<TestPools, File<TestPools>>::try_new(worker.clone());
    let mut disp = disp.expect("invariant: dispatcher");
    let file = |path: &std::path::Path| {
        let src = FileSrc::Local(path.to_path_buf());
        let cfg = FileConfig::for_src(src).store(store.clone()).build();
        AudioConfig::<File<TestPools>, NoResamplerBackend>::for_stream(cfg).build()
    };
    for _ in 0..2 {
        disp.request(file(&path), TrackConfig::default(), Duration::ZERO, 0)
            .expect("open tail");
    }
    let mut tails = Vec::new();
    while tails.len() < 2 {
        tails.extend(disp.poll().map(|item| item.expect("invariant: tail")));
        kithara_platform::time::sleep(Duration::from_millis(5)).await;
    }
    let dfd = DfdLoad::new(count(HEAD)).materialize(&mut reader(), &pools(), &cancel_token);
    let dfd = dfd.expect("invariant: dfd");
    let clip = mono_clip(&pcm, hz(RATE));
    let resident = clip.slice(0..FRAMES).expect("invariant: whole");
    let run = |backing: SampleBacking, tail: Option<DfdTail>, blocks: &[usize]| {
        let mut rig = Rig::new(SamplerConfig::builder().build());
        let voice = rig.control.voice().expect("generation");
        let bound = rig.next(vec![bind(0, backing)]);
        let adsr = Adsr::builder().sustain(0.8).build();
        let start = Start::new(voice, SlotId(0)).with_rate(1.25).with_adsr(adsr);
        let start = start.with_filter(VoiceFilter::svf(Response::LowPass, 8_000.0, 0.7));
        let start = start.with_lfo(Lfo::new(LfoWave::Sine, 5.0));
        let start = start.with_routes(vec![ModRoute::new(ModSource::Lfo, ModTarget::Gain, 0.2)]);
        let mut cmds = vec![Command::Start(start)];
        if tail.is_some() {
            cmds.push(Command::AttachTail { voice, tail });
        }
        let began = rig.at(8, cmds);
        assert_eq!(rig.render(8), [0.0; 8]);
        let mut out = Vec::new();
        for &frames in blocks {
            out.extend(rig.render(frames));
            assert_eq!(rig.last_report.tail_underruns(), 0);
            assert_eq!(rig.last_report.tail_failures(), 0);
        }
        let stopped = rig.next(vec![Command::Stop(voice)]);
        assert_eq!(rig.render(4), [0.0; 4]);
        let expected =
            [(bound, 0), (began, 8), (stopped, 168)].map(|(seq, frame)| (seq, applied_at(frame)));
        assert_eq!(rig.outcomes(), expected);
        (bits(&out), rig.control.reclaim_dfd())
    };
    let (oracle, _) = run(resident.into(), None, &[160]);
    assert!(oracle.iter().any(|&v| v != 0));
    let (_, one_tail) = tails.remove(0);
    let (_, two_tail) = tails.remove(0);
    let (one, lanes_a) = run(dfd.clone().into(), Some(one_tail.opened), &[160]);
    let (many, lanes_b) = run(dfd.into(), Some(two_tail.opened), &[5, 11, 64, 80]);
    assert_eq!(lanes_a, [one_tail.lane]);
    assert_eq!(lanes_b, [two_tail.lane]);
    assert_eq!(one, oracle);
    assert_eq!(many, one);
    for lane in lanes_a.into_iter().chain(lanes_b) {
        disp.release(lane).expect("release");
    }
    drop(disp);
    let stopped = kithara_platform::tokio::task::spawn_blocking(move || worker.shutdown_and_join());
    stopped.await.expect("join task").expect("worker shutdown");
}
