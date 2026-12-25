use std::num::{NonZeroU32, NonZeroUsize};

#[cfg(feature = "stream")]
use kithara_audio::mock::TestPcmReader;
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_command::{Outcome, Rejection, Seq, When};
use kithara_dsp::filter::Response;
#[cfg(feature = "stream")]
use kithara_platform::CancelScope;
use kithara_platform::{sync::Arc, time::Duration};
use kithara_sampler::{
    Adsr, Clip, Command, Control, DfdSlice, Direction, Lfo, LfoWave, ModRoute, ModSource,
    ModTarget, Refusal, SamplerConfig, SlotId, Start, SubmitError, VoiceFilter, ZeroRateMode,
    sampler,
};
#[cfg(feature = "stream")]
use kithara_sampler::{DfdLoad, Load, Progress};
use kithara_signal::{
    AudioSpec, FrameCount, OutputContext, PlanarBuffer, SessionEpoch, SessionFrame,
};

#[derive(Pool)]
struct Pools {
    samples: PoolSlot<f32>,
}

const fn rate() -> NonZeroU32 {
    NonZeroU32::new(48_000).expect("invariant: 48 kHz")
}

fn region() -> kithara_bufpool::PoolRegion<Pools> {
    let cfg = PoolConfig::builder().max_buffers(8).build();
    Pools::builder(OverallBudget(1 << 23))
        .samples(cfg)
        .build()
        .expect("invariant: pool")
}

fn pcm(samples: &[f32]) -> Arc<PlanarBuffer> {
    let (spec, len) = (AudioSpec::mono(rate()), FrameCount::new(samples.len()));
    let mut b = PlanarBuffer::new(&region(), spec, len).expect("invariant: pcm");
    b.channel_mut(0)
        .expect("invariant: mono")
        .copy_from_slice(samples);
    Arc::new(b)
}

fn ctx(start: i64, end: i64) -> OutputContext {
    let span = SessionFrame::new(start)..SessionFrame::new(end);
    OutputContext::new(span, rate(), SessionEpoch::new(0), None).expect("invariant: ctx")
}

fn send(c: &mut Control, n: &OutputContext, w: When, xs: Vec<Command>) -> Seq {
    c.submit(n, w, xs).expect("invariant: send")
}

fn main() {
    let nz = |v| NonZeroUsize::new(v).expect("invariant: nz");
    let bind = |s, backing| Command::Bind {
        slot: SlotId(s),
        backing,
    };
    let at = |f| When::At(SessionFrame::new(f));
    let data = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
    let clip = Clip::try_new(pcm(&data)).expect("invariant: clip");
    let w = clip.slice(0..8).expect("invariant: w");
    let m = clip.slice(2..6).expect("invariant: m");
    let t = clip.slice(4..8).expect("invariant: t");
    let (wp, mp, tp) = (w.clip().pcm(), m.clip().pcm(), t.clip().pcm());
    assert!(Arc::ptr_eq(clip.pcm(), wp) && Arc::ptr_eq(wp, mp) && Arc::ptr_eq(mp, tp));
    let head = Clip::try_new(pcm(&data[..2])).expect("invariant: head");
    let dfd = DfdSlice::try_new(head, 0, 8, None).expect("invariant: dfd");
    let cfg = SamplerConfig::builder().voices(nz(2)).slots(nz(4));
    let cfg = cfg.commands(nz(12)).horizon(nz(16));
    let (mut c, mut s) = sampler(cfg.max_drone_voices(1).build());
    let n0 = ctx(0, 0);
    assert!(matches!(
        c.submit(&n0, at(16), vec![]),
        Err(SubmitError::Horizon { .. })
    ));
    let (b0, b1) = (bind(0, Some(w.into())), bind(1, Some(m.into())));
    let (b2, b3) = (bind(2, Some(t.into())), bind(3, Some(dfd.into())));
    send(&mut c, &n0, When::Next, vec![b0, b1, b2, b3]);
    let (v1, v2, vr, vo) = (c.voice(), c.voice(), c.voice(), c.voice());
    let s1 = Command::Start(Start::new(v1, SlotId(1)));
    let s2 = Command::Start(Start::new(v2, SlotId(2)));
    let sr = Command::Start(Start::new(vr, SlotId(0)));
    send(&mut c, &n0, at(1), vec![s1]);
    send(&mut c, &n0, at(2), vec![s2]);
    let cap = send(&mut c, &n0, at(3), vec![sr]);
    let mut out = [0.0; 4];
    s.render(&ctx(0, 3), &mut [&mut out[..3]])
        .expect("invariant: r0");
    assert_eq!(&out[..3], &[0.0, 3.0, 9.0]);
    let n3 = ctx(0, 3);
    assert!(matches!(
        c.submit(&n3, at(2), vec![]),
        Err(SubmitError::Late { .. })
    ));
    let orig = send(
        &mut c,
        &n3,
        at(11),
        vec![Command::Start(Start::new(vo, SlotId(0)))],
    );
    let unbind = send(
        &mut c,
        &n3,
        When::Next,
        vec![Command::Cancel(orig), bind(1, None)],
    );
    send(
        &mut c,
        &n3,
        When::Next,
        vec![Command::Stop(v2), Command::Release(v1)],
    );
    let adsr = Adsr::builder()
        .sustain(1.0)
        .release(Duration::from_millis(1))
        .build();
    let f = VoiceFilter::svf(Response::LowPass, 800.0, 0.707);
    let lfo = Lfo::new(LfoWave::Sine, 4.0).with_phase(0.0);
    let routes = vec![ModRoute::new(ModSource::Lfo, ModTarget::Gain, 0.0)];
    let (dv, voice, position) = (c.voice(), c.voice(), 3.0);
    let sp = Start::new(dv, SlotId(0)).with_adsr(adsr).with_filter(f);
    let sp = sp.with_lfo(lfo).with_routes(routes);
    let pd = Start::new(voice, SlotId(0)).with_rate(0.0);
    let pd = pd.with_zero_rate(ZeroRateMode::DronePad);
    let scrub = Command::Scrub { voice, position };
    send(
        &mut c,
        &n3,
        When::Next,
        vec![Command::Start(sp), Command::Start(pd), scrub],
    );
    s.render(&ctx(3, 7), &mut [out.as_mut_slice()])
        .expect("invariant: r1");
    let (n7, vd, rv) = (ctx(3, 7), c.voice(), c.voice());
    send(
        &mut c,
        &n7,
        When::Next,
        vec![Command::Stop(dv), Command::Stop(voice)],
    );
    send(
        &mut c,
        &n7,
        When::Next,
        vec![Command::Start(Start::new(vd, SlotId(3)))],
    );
    let rev = Start::new(rv, SlotId(3)).with_direction(Direction::Reverse);
    let rev_seq = send(&mut c, &n7, When::Next, vec![Command::Start(rev)]);
    let rep = s
        .render(&ctx(7, 11), &mut [out.as_mut_slice()])
        .expect("invariant: r2");
    assert!(rep.tail_underruns() > 0 && (out[0] != 0.0 || out[1] != 0.0));
    let ret = vec![bind(0, None), bind(2, None), bind(3, None)];
    let retired = send(&mut c, &ctx(7, 11), When::Next, ret);
    s.render(&ctx(11, 13), &mut [&mut out[..2]])
        .expect("invariant: r3");
    let (mut s_cap, mut s_stale, mut s_rev, mut s_un) = (false, false, false, false);
    for r in c.receipts() {
        let (sq, o) = (r.seq(), r.outcome());
        let cap_r = matches!(o, Outcome::Rejected(Rejection::Refused(Refusal::Voices)));
        let rev_r =
            matches!(o, Outcome::Rejected(Rejection::Refused(Refusal::ReverseDfd(x))) if *x == rv);
        s_cap |= sq == cap && cap_r;
        s_stale |= sq == orig && matches!(o, Outcome::Rejected(Rejection::Stale));
        s_rev |= sq == rev_seq && rev_r;
        s_un |= sq == retired || sq == unbind;
    }
    assert!(s_cap && s_stale && s_rev && s_un);
    stream_load(&data);
}

#[cfg(not(feature = "stream"))]
fn stream_load(_: &[f32]) {}

#[cfg(feature = "stream")]
fn stream_load(data: &[f32]) {
    let nz = |v| NonZeroUsize::new(v).expect("invariant: nz");
    let (p, tk) = (region(), CancelScope::new(None).token());
    let sp = AudioSpec::mono(rate());
    let mut rd = TestPcmReader::with_samples(sp, data.to_vec());
    let req = Load::new(nz(8))
        .with_frames(nz(8))
        .with_start(Duration::ZERO);
    let mut ld = req.open(&mut rd, &p, tk.clone()).expect("invariant: open");
    let clip = loop {
        match ld.step(&mut rd).expect("invariant: step") {
            Progress::Pending(next) => ld = next,
            Progress::Ready(c) => break c,
        }
    };
    assert_eq!(clip.slice(0..8).expect("invariant: slice").region(), 0..8);
    let mut rd = TestPcmReader::with_samples(sp, data.to_vec());
    let dfd = DfdLoad::new(nz(2)).with_frames(nz(8)).with_loop_span(4..8);
    let s = dfd.materialize(&mut rd, &p, tk).expect("invariant: dfd");
    assert_eq!(s.total_frames(), 8);
}
