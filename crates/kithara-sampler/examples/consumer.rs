use std::num::{NonZeroU32, NonZeroUsize};

use kithara_audio::{AudioConfig, NoResamplerBackend, mock::TestPcmReader};
use kithara_command::{Batch, Outcome, When};
use kithara_dsp::filter::{Response, Type};
use kithara_file::File;
use kithara_platform::{sync::Arc, time::Duration};
use kithara_render::{PcmReceiver, PlayWorker, TrackConfig};
use kithara_sampler::{
    AdmitError, Adsr, Clip, Command, Control, DfdDispatcher, DfdError, DfdLoad, DfdOpen, DfdSlice,
    DfdTail, Direction, FilterKind, Lfo, LfoWave, Load, LoadError, LoadedTail, Loader, ModRoute,
    ModSource, ModTarget, Progress, Refusal, RenderError, RenderReport, SampleBacking, Sampler,
    SamplerConfig, Slice, SliceError, SlotId, Start, SubmitError, VoiceFilter, VoiceId, Voices,
    ZeroRateMode, sampler,
};
use kithara_signal::{
    AudioSpec, FrameCount, OutputContext, PlanarBuffer, SessionEpoch, SessionFrame,
};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    cancel_token,
};

const RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("invariant: rate");
type Disp = DfdDispatcher<TestPools, File<TestPools>>;
type Req = (
    AudioConfig<File<TestPools>, NoResamplerBackend>,
    TrackConfig,
);

fn output(start: i64, end: i64) -> OutputContext {
    let span = SessionFrame::new(start)..SessionFrame::new(end);
    OutputContext::new(span, RATE, SessionEpoch::new(0), None).expect("invariant: ctx")
}

fn cover_api(
    ctx: Option<(Disp, DfdOpen<TestPools, File<TestPools>>, LoadedTail)>,
    io: Option<(PcmReceiver, PlayWorker<TestPools>, Req, LoadError)>,
    err: Option<(AdmitError, DfdError, SliceError, RenderError)>,
    ctl: Option<(Control, Sampler, Slice, DfdSlice)>,
) {
    if let Some((mut disp, open, mut loaded)) = ctx {
        let _ = (&open, loaded.seq(), loaded.take_tail(), disp.poll().next());
        disp.release(loaded.lane());
        if let Some((rx, w, (a, t), le)) = io {
            let tail = DfdTail::new(rx, 0);
            let _ = (tail.start_frame(), tail.lane(), Disp::try_new(w), le);
            let _ = disp.request(a, t, Duration::ZERO, 0);
        }
    }
    if let Some((ae, de, se, re)) = err {
        let _ = (ae, de, se.start(), se.end(), se.frames(), re);
    }
    let Some((mut c, mut e, slice, dfd)) = ctl else {
        return;
    };
    let mut rd = TestPcmReader::with_samples(AudioSpec::mono(RATE), vec![1.0; 4]);
    let load = Load::new(NonZeroUsize::MIN).with_start(Duration::ZERO);
    let load = load.with_frames(NonZeroUsize::MIN);
    let _ = (load.start(), load.frames(), load.budget());
    if let Ok(loader) = load.open(&mut rd, &pools(), cancel_token()) {
        let step = Loader::step(loader, &mut rd);
        let _ = matches!(step, Ok(Progress::Pending(_) | Progress::Ready(_)));
    }
    let req = DfdLoad::new(NonZeroUsize::MIN).with_start(Duration::ZERO);
    let req = req.with_frames(NonZeroUsize::MIN).with_loop_span(0..1);
    let _ = req.materialize(&mut rd, &pools(), cancel_token());
    let adsr = Adsr::builder().sustain(1.0).release(Duration::ZERO).build();
    let filter = VoiceFilter::svf(Response::LowPass, 800.0, 0.707);
    let lfo = Lfo::new(LfoWave::Sine, 1.0).with_phase(0.0);
    let route = ModRoute::new(ModSource::Lfo, ModTarget::Gain, 0.0);
    let voice: VoiceId = c.voice();
    let slot = SlotId(0);
    let s = Start::new(voice, slot).with_direction(Direction::Forward);
    let s = s.with_zero_rate(ZeroRateMode::Refuse).with_rate(1.0);
    let s = s.with_gain(1.0).with_span(0..1).with_adsr(adsr);
    let s = s.with_filter(filter).with_lfo(lfo).with_routes(vec![route]);
    let _ = (s.voice(), s.slot(), s.direction(), s.zero_rate());
    let _ = (s.rate(), s.gain(), s.span(), s.adsr(), s.filter());
    let _ = (s.lfo(), s.routes(), c.available(), c.reclaim_dfd());
    let _ = (route.source(), route.target(), route.amount());
    let _ = (lfo.wave(), lfo.rate_hz(), lfo.initial_phase());
    let _ = (filter.kind(), filter.cutoff_hz(), filter.q());
    let _ = VoiceFilter::biquad(Type::HighPass, 1000.0, 0.7);
    let _ = (VoiceFilter::bypass(), FilterKind::Bypass);
    let _ = (Direction::Reverse, ZeroRateMode::DronePad);
    let _ = (LfoWave::Triangle, LfoWave::Saw, LfoWave::Square);
    let _ = (ModSource::Envelope, ModTarget::PitchOctaves);
    let _ = (ModTarget::FilterCutoffOctaves, ModTarget::FilterResonance);
    let _ = (SampleBacking::Resident(slice.clone()), slice.region());
    let _ = (dfd.attack_head(), dfd.loop_head(), dfd.source_start());
    let _ = (dfd.total_frames(), dfd.is_fully_resident());
    let _ = (SampleBacking::Dfd(dfd), slice.clip().pcm());
    let (gain, rate, position, span) = (1.0, 1.0, 0.0, None);
    let (routes, tail, backing, n) = (vec![], None, None, output(0, 0));
    if let Ok(seq) = c.submit(&n, When::Next, vec![Command::Start(s)]) {
        let cmds = vec![
            Command::Release(voice),
            Command::Stop(voice),
            Command::Gain { voice, gain },
            Command::Rate { voice, rate },
            Command::Scrub { voice, position },
            Command::Loop { voice, span },
            Command::Envelope { voice, adsr },
            Command::Filter { voice, filter },
            Command::Lfo { voice, lfo },
            Command::Modulate { voice, routes },
            Command::AttachTail { voice, tail },
            Command::Bind { slot, backing },
            Command::Cancel(seq),
        ];
        let _ = matches!(c.submit(&n, When::Next, cmds), Err(SubmitError::Full(_)));
    }
    let mut out = [0.0; 1];
    if let Ok(rep) = e.render(&output(0, 1), &mut [out.as_mut_slice()]) {
        let rep: RenderReport = rep;
        let _ = (rep.active_voices(), rep.tail_underruns());
        let _ = rep.tail_failures();
    }
    for r in c.receipts() {
        let pair: (Outcome<Voices>, Batch<Voices>) = r.into();
        let _ = (pair.0, Refusal::Voices);
    }
}

fn main() {
    let spec = AudioSpec::mono(RATE);
    let mut buf = PlanarBuffer::new(&pools(), spec, FrameCount::new(4)).expect("invariant: pcm");
    buf.channel_mut(0)
        .expect("invariant: mono")
        .copy_from_slice(&[1.0, 2.0, 3.0, 4.0]);
    let clip = Clip::try_new(Arc::new(buf)).expect("invariant: clip");
    let slice = clip.slice(0..4).expect("invariant: slice");
    let cfg = SamplerConfig::builder().voices(NonZeroUsize::MIN).build();
    let (mut c, mut e) = sampler(cfg);
    let (slot, backing) = (SlotId(0), Some(slice.into()));
    let cmds = vec![
        Command::Bind { slot, backing },
        Command::Start(Start::new(c.voice(), slot)),
    ];
    c.submit(&output(0, 0), When::Next, cmds)
        .expect("invariant: submit");
    let mut out = [0.0; 4];
    e.render(&output(0, 4), &mut [out.as_mut_slice()])
        .expect("invariant: render");
    assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);
    cover_api(None, None, None, None);
}
