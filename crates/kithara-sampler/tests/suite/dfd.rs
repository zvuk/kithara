use kithara_assets::{AssetStore, StorageBackend};
use kithara_audio::{AudioConfig, AudioRead, NoResamplerBackend, mock::TestPcmReader};
use kithara_command::{Batch, Outcome, Rejection, When};
use kithara_dsp::filter::Response;
use kithara_file::{File, FileConfig, FileSrc};
use kithara_platform::{CancelToken, time::Duration};
use kithara_render::{PlayWorker, PlayWorkerConfig, TrackConfig};
use kithara_sampler::{
    Adsr, Command, Control, DfdDispatcher, DfdLoad, DfdTail, Direction, Lfo, LfoWave, LoadError,
    ModRoute, ModSource, ModTarget, Refusal, SampleBacking, Sampler, SamplerConfig, SlotId, Start,
    VoiceFilter, Voices, sampler,
};
use kithara_signal::{AudioSpec, SessionFrame};
use kithara_test_utils::{
    TestTempDir,
    bufpool::{TestPools, pools},
    cancel_token, cancel_token_cancelled, kithara, temp_dir,
};

use super::support::{RATE, bits, count, hz, mono_clip, output};

const FRAMES: usize = 256;
const HEAD: usize = 64;

#[kithara::test(tokio, native, flash(false))]
async fn dfd_admission_tail_continuity_underrun_and_retirement(
    cancel_token: CancelToken,
    cancel_token_cancelled: CancelToken,
    temp_dir: TestTempDir,
) {
    let pcm: Vec<f32> = (0..FRAMES)
        .map(|i| f32::from(u16::try_from(i).expect("invariant: n")) + 1.0)
        .collect();
    let reader = || TestPcmReader::with_samples(AudioSpec::mono(hz(RATE)), pcm.clone());
    let t80 = reader().spec().duration_for(80).expect("invariant: t");
    let mut wav = Vec::with_capacity(44 + FRAMES * 4);
    wav.extend_from_slice(b"RIFF$\x04\x00\x00WAVEfmt \x10\x00\x00\x00\x03\x00\x01\x00");
    wav.extend_from_slice(b"\x80\xbb\x00\x00\x00\xee\x02\x00\x04\x00\x20\x00data\x00\x04\x00\x00");
    wav.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
    let load = DfdLoad::new(count(HEAD)).with_loop_span(96..160);
    let slice = load.materialize(&mut reader(), &pools(), cancel_token.clone());
    let slice = slice.expect("invariant: head");
    assert_eq!(slice.attack_head().pcm().frames().get(), HEAD);
    assert_eq!(slice.total_frames(), FRAMES);
    assert!(!slice.is_fully_resident());
    let head = slice.attack_head().pcm();
    assert_eq!(head.channel(0).expect("invariant: mono"), &pcm[..HEAD]);
    let (at, loop_head) = slice.loop_head().expect("invariant: loop");
    assert_eq!((*at, loop_head.pcm().frames().get()), (96, HEAD));
    let mut source = reader();
    let a = DfdLoad::new(count(16)).with_frames(count(40));
    let first = a.materialize(&mut source, &pools(), cancel_token.clone());
    let first = first.expect("invariant: a");
    let b = DfdLoad::new(count(16)).with_frames(count(32));
    let b = b.with_start(t80);
    let second = b.materialize(&mut source, &pools(), cancel_token.clone());
    let second = second.expect("invariant: b");
    assert_eq!((first.source_start(), first.total_frames()), (0, 40));
    assert_eq!((second.source_start(), second.total_frames()), (80, 32));
    let cancelled = DfdLoad::new(count(8));
    let cancelled = cancelled.materialize(&mut reader(), &pools(), cancel_token_cancelled);
    assert!(matches!(cancelled, Err(LoadError::Cancelled)));
    let cfg = |n| SamplerConfig::builder().dfd_streams(n).build();
    let (mut ctl, mut engine) = sampler(cfg(1));
    let bind = |slot, backing| Command::Bind {
        slot: SlotId(slot),
        backing: Some(backing),
    };
    let send = |ctl: &mut Control, at, when, cmds| {
        ctl.submit(&output(0, at, 0), when, cmds)
            .expect("invariant: submit");
    };
    let render = |engine: &mut Sampler, start, frames| {
        let mut out = vec![f32::NAN; frames];
        let report = engine.render(&output(0, start, frames), &mut [out.as_mut_slice()]);
        (out, report.expect("invariant: render").tail_underruns())
    };
    let last = |ctl: &mut Control| {
        let (outcome, _): (Outcome<Voices>, Batch<Voices>) =
            ctl.receipts().last().expect("invariant: receipt").into();
        outcome
    };
    let binds = vec![bind(0, slice.clone().into()), bind(1, slice.into())];
    send(&mut ctl, 0, When::Next, binds);
    let reverse = ctl.voice();
    let rev = Start::new(reverse, SlotId(0)).with_direction(Direction::Reverse);
    send(&mut ctl, 0, When::Next, vec![Command::Start(rev)]);
    render(&mut engine, 0, 4);
    let refused = Outcome::Rejected(Rejection::Refused(Refusal::ReverseDfd(reverse)));
    assert_eq!(last(&mut ctl), refused);
    let v0 = ctl.voice();
    let start0 = vec![Command::Start(Start::new(v0, SlotId(0)))];
    send(&mut ctl, 4, When::Next, start0);
    render(&mut engine, 4, 4);
    let v1 = ctl.voice();
    let start1 = vec![Command::Start(Start::new(v1, SlotId(1)))];
    send(&mut ctl, 8, When::Next, start1);
    render(&mut engine, 8, 4);
    let busy = Outcome::Rejected(Rejection::Refused(Refusal::DfdStreams));
    assert_eq!(last(&mut ctl), busy);
    let path = temp_dir.write("tone.wav", &wav);
    let region = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(region.clone()).build());
    let store = AssetStore::builder(region).backend(StorageBackend::Memory);
    let store = store.build();
    let disp = DfdDispatcher::<TestPools, File<TestPools>>::try_new(worker.clone());
    let mut disp = disp.expect("invariant: dispatcher");
    let file = |path: &std::path::Path| {
        let src = FileSrc::Local(path.to_path_buf());
        let cfg = FileConfig::for_src(src).store(store.clone()).build();
        AudioConfig::<File<TestPools>, NoResamplerBackend>::for_stream(cfg).build()
    };
    disp.request(file(&path), TrackConfig::default(), Duration::ZERO, 0)
        .expect("invariant: a");
    disp.request(file(&path), TrackConfig::default(), Duration::ZERO, 0)
        .expect("invariant: b");
    let mut tails = Vec::new();
    while tails.len() < 2 {
        tails.extend(disp.poll().map(|item| item.expect("invariant: tail")));
        kithara_platform::time::sleep(Duration::from_millis(5)).await;
    }
    let dfd = DfdLoad::new(count(HEAD)).materialize(&mut reader(), &pools(), cancel_token);
    let dfd = dfd.expect("invariant: dfd");
    let clip = mono_clip(&pcm, hz(RATE));
    let resident = clip.slice(0..FRAMES).expect("invariant: whole");
    let play = |backing: SampleBacking, tail: Option<DfdTail>, blocks: &[usize]| {
        let (mut ctl, mut engine) = sampler(cfg(2));
        let voice = ctl.voice();
        send(&mut ctl, 0, When::Next, vec![bind(0, backing)]);
        let adsr = Adsr::builder().sustain(0.8).build();
        let filter = VoiceFilter::svf(Response::LowPass, 8_000.0, 0.7);
        let start = Start::new(voice, SlotId(0)).with_rate(1.25).with_adsr(adsr);
        let start = start.with_filter(filter);
        let start = start.with_lfo(Lfo::new(LfoWave::Sine, 5.0));
        let start = start.with_routes(vec![ModRoute::new(ModSource::Lfo, ModTarget::Gain, 0.2)]);
        let mut cmds = vec![Command::Start(start)];
        if tail.is_some() {
            cmds.push(Command::AttachTail { voice, tail });
        }
        send(&mut ctl, 0, When::At(SessionFrame::new(8)), cmds);
        let (onset, _) = render(&mut engine, 0, 8);
        assert!(onset.iter().all(|s| *s == 0.0));
        let (mut miss, mut cursor, mut out) = (0, 8, onset);
        for &frames in blocks {
            let (buf, n) = render(&mut engine, cursor, frames);
            miss += n;
            out.extend(buf);
            cursor += i64::try_from(frames).expect("invariant: block");
        }
        send(&mut ctl, cursor, When::Next, vec![Command::Stop(voice)]);
        render(&mut engine, cursor, 4);
        (out, miss, ctl.reclaim_dfd())
    };
    let (oracle, _, _) = play(resident.into(), None, &[160]);
    let mut one_tail = tails.remove(0);
    let mut two_tail = tails.remove(0);
    let (one, miss, lanes_a) = play(dfd.clone().into(), one_tail.take_tail(), &[160]);
    let (uneven_pcm, miss_b, lanes_b) =
        play(dfd.clone().into(), two_tail.take_tail(), &[5, 11, 64, 80]);
    assert_eq!((miss, miss_b), (0, 0));
    assert_eq!(bits(&one), bits(&oracle));
    assert_eq!(bits(&uneven_pcm), bits(&one));
    let (mut dry_ctl, mut dry) = sampler(cfg(1));
    let voice = dry_ctl.voice();
    let start_dry = Command::Start(Start::new(voice, SlotId(0)));
    let dry_cmds = vec![bind(0, dfd.into()), start_dry];
    send(&mut dry_ctl, 0, When::Next, dry_cmds);
    assert_eq!(render(&mut dry, 0, HEAD).1, 0);
    let (silent, tail_miss) = render(&mut dry, 64, 16);
    assert!(silent.iter().all(|s| *s == 0.0) && tail_miss > 0);
    for lane in lanes_a.into_iter().chain(lanes_b) {
        disp.release(lane);
    }
    drop((dry_ctl, dry, disp));
    worker.shutdown_and_join().expect("invariant: stop worker");
}
