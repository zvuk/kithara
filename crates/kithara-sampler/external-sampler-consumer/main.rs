use std::{
    error::Error,
    num::{NonZeroU32, NonZeroUsize},
};

use consts::DATA;
#[cfg(feature = "stream")]
use kithara_audio::mock::TestPcmReader;
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolRegion, PoolSlot};
use kithara_command::{Outcome, Rejection, When};
use kithara_dsp::filter::Response;
#[cfg(feature = "stream")]
use kithara_platform::CancelScope;
use kithara_platform::{sync::Arc, time::Duration};
use kithara_sampler::{
    Adsr, Clip, Command, Control, DfdSlice, Direction, Lfo, LfoWave, ModRoute, ModSource,
    ModTarget, Refusal, Sampler, SamplerConfig, SlotId, Start, SubmitError, VoiceFilter, VoiceId,
    Voices, ZeroRateMode, sampler,
};
#[cfg(feature = "stream")]
use kithara_sampler::{DfdLoad, Load, Progress};
use kithara_signal::{AudioSpec, OutputContext, SessionEpoch, SessionFrame};
#[cfg(not(feature = "stream"))]
use kithara_signal::{FrameCount, PlanarBuffer};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
type Tail<'ctl> = (&'ctl mut Control, &'ctl mut Sampler, VoiceId, OutputContext);

mod consts {
    pub(super) const DATA: [f32; 8] = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
}

#[derive(Pool)]
struct Pools {
    samples: PoolSlot<f32>,
}

const fn rate() -> NonZeroU32 {
    NonZeroU32::new(48_000).expect("invariant: 48 kHz")
}

fn region() -> PoolRegion<Pools> {
    let cfg = PoolConfig::builder().max_buffers(8).build();
    Pools::builder(OverallBudget(1 << 23))
        .samples(cfg)
        .build()
        .expect("invariant: pool")
}

#[cfg(not(feature = "stream"))]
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

fn mint(c: &mut Control) -> VoiceId {
    c.voice().expect("invariant: finite scenario")
}

fn refused(reason: Refusal) -> Outcome<Voices> {
    Outcome::Rejected(Rejection::Refused(reason))
}

fn scenario(clip: &Clip, dfd: DfdSlice) -> Result<()> {
    let nz = |v| NonZeroUsize::new(v).expect("invariant: nz");
    let bind = |slot, backing| Command::Bind { slot, backing };
    let at = |f| When::At(SessionFrame::new(f));
    let (w, m, t) = (clip.slice(0..8)?, clip.slice(2..6)?, clip.slice(4..8)?);
    let (wp, mp, tp) = (w.clip().pcm(), m.clip().pcm(), t.clip().pcm());
    assert!(Arc::ptr_eq(clip.pcm(), wp) && Arc::ptr_eq(wp, mp) && Arc::ptr_eq(mp, tp));
    let cfg = SamplerConfig::builder().voices(nz(2)).slots(nz(4));
    let cfg = cfg.commands(nz(4)).horizon(nz(16)).dfd_streams(1);
    let (mut c, mut s) = sampler(cfg.max_drone_voices(1).build());
    let n0 = ctx(0, 0);
    let horizon = c.submit(&n0, at(16), vec![]);
    assert!(matches!(horizon, Err(SubmitError::Horizon { .. })));
    let binds = vec![
        bind(SlotId(0), Some(w.into())),
        bind(SlotId(1), Some(m.into())),
        bind(SlotId(2), Some(t.into())),
        bind(SlotId(3), Some(dfd.into())),
    ];
    c.submit(&n0, When::Next, binds)?;
    let (one, two, third) = (mint(&mut c), mint(&mut c), mint(&mut c));
    for (id, slot, frame) in [(one, 1, 1), (two, 2, 2), (third, 0, 3)] {
        let start = Command::Start(Start::new(id, SlotId(slot)));
        c.submit(&n0, at(frame), vec![start])?;
    }
    let mut out = [0.0; 4];
    let applied = ctx(0, 4);
    s.render(&applied, &mut [out.as_mut_slice()])?;
    assert_eq!(out, [0.0, 3.0, 9.0, 11.0]);
    let receipts: Vec<_> = c.receipts().collect();
    for r in &receipts[..3] {
        assert!(matches!(r.outcome(), Outcome::Applied { .. }));
    }
    assert_eq!(receipts[3].outcome(), &refused(Refusal::Voices));
    assert_eq!(c.available(), 4);
    let late = c.submit(&applied, at(3), vec![]);
    assert!(matches!(late, Err(SubmitError::Late { .. })));
    exercise(&mut c, &mut s, (one, two))
}

fn exercise(c: &mut Control, s: &mut Sampler, (one, two): (VoiceId, VoiceId)) -> Result<()> {
    let applied = ctx(0, 4);
    let mut out = [0.0; 4];
    let trigger = Command::Start(Start::new(mint(c), SlotId(0)));
    let pending = c.submit(&applied, When::At(SessionFrame::new(5)), vec![trigger])?;
    c.submit(&applied, When::Next, vec![Command::Cancel(pending)])?;
    let stop = vec![Command::Release(one), Command::Stop(two)];
    c.submit(&applied, When::Next, stop)?;
    let adsr = Adsr::builder().release(Duration::from_millis(1)).build();
    let f = VoiceFilter::svf(Response::LowPass, 800.0, 0.707);
    let lfo = Lfo::new(LfoWave::Sine, 4.0).with_phase(0.0);
    let routes = vec![ModRoute::new(ModSource::Lfo, ModTarget::Gain, 0.25)];
    let (dv, pad) = (mint(c), mint(c));
    let sp = Start::new(dv, SlotId(0)).with_adsr(adsr).with_filter(f);
    let sp = sp.with_lfo(lfo).with_routes(routes);
    let pd = Start::new(pad, SlotId(0))
        .with_rate(0.0)
        .with_zero_rate(ZeroRateMode::DronePad);
    let (voice, position) = (pad, 3.0);
    let scrub = Command::Scrub { voice, position };
    let cmds = vec![Command::Start(sp), Command::Start(pd), scrub];
    c.submit(&applied, When::Next, cmds)?;
    let applied = ctx(4, 8);
    let report = s.render(&applied, &mut [out.as_mut_slice()])?;
    assert_eq!(report.active_voices(), 2);
    assert!(out.iter().copied().all(f32::is_finite) && out.iter().any(|v| *v != 0.0));
    let receipts: Vec<_> = c.receipts().collect();
    assert_eq!(receipts[0].seq(), pending);
    assert_eq!(receipts[0].outcome(), &Outcome::Rejected(Rejection::Stale));
    assert_eq!(receipts.len(), 4);
    for r in &receipts[1..] {
        assert!(matches!(r.outcome(), Outcome::Applied { .. }));
    }
    let stream = mint(c);
    let tail = Command::Start(Start::new(stream, SlotId(3)));
    let cmds = vec![Command::Stop(dv), Command::Stop(pad), tail];
    c.submit(&applied, When::Next, cmds)?;
    let id = mint(c);
    let reverse = Start::new(id, SlotId(3)).with_direction(Direction::Reverse);
    c.submit(&applied, When::Next, vec![Command::Start(reverse)])?;
    let applied = ctx(8, 12);
    let report = s.render(&applied, &mut [out.as_mut_slice()])?;
    assert_eq!(out, [1.0, 2.0, 0.0, 0.0]);
    assert_eq!(report.tail_underruns(), 2);
    let receipts: Vec<_> = c.receipts().collect();
    assert!(matches!(receipts[0].outcome(), Outcome::Applied { .. }));
    assert_eq!(receipts[1].outcome(), &refused(Refusal::ReverseDfd(id)));
    let applied = tail::finish_stream((c, s, stream, applied))?;
    let bind = |slot, backing| Command::Bind { slot, backing };
    let retire = (0..4).map(|i| bind(SlotId(i), None)).collect();
    c.submit(&applied, When::Next, retire)?;
    s.render(&ctx(16, 20), &mut [out.as_mut_slice()])?;
    assert_eq!(out, [0.0; 4]);
    let retired = c.receipts().next().expect("invariant: retirement");
    assert!(matches!(retired.outcome(), Outcome::Applied { .. }));
    assert_eq!(retired.batch().commands.len(), 4);
    for cmd in &retired.batch().commands {
        assert!(matches!(cmd, Command::Bind { backing, .. } if backing.is_some()));
    }
    Ok(())
}

#[cfg(not(feature = "dfd"))]
mod tail {
    use super::{Command, Outcome, OutputContext, Result, Tail, When, ctx};

    pub(super) fn finish_stream((c, s, voice, applied): Tail<'_>) -> Result<OutputContext> {
        c.submit(&applied, When::Next, vec![Command::Stop(voice)])?;
        let block = ctx(12, 16);
        let report = s.render(&block, &mut [&mut [0.0; 4]])?;
        assert_eq!(report.active_voices(), 0);
        let stop = c.receipts().next().expect("invariant: stop");
        assert!(matches!(stop.outcome(), Outcome::Applied { .. }));
        Ok(block)
    }
}

#[cfg(feature = "dfd")]
mod tail {
    use kithara_render::{
        PcmPacket,
        mock::{PacketRing, chunk},
    };
    use kithara_sampler::DfdTail;
    use kithara_signal::SegmentId;

    use super::{
        AudioSpec, Command, DATA, Duration, Outcome, OutputContext, Refusal, Result, Tail, When,
        ctx, rate, refused,
    };

    pub(super) fn finish_stream((c, s, voice, applied): Tail<'_>) -> Result<OutputContext> {
        let spec = AudioSpec::mono(rate());
        let attach = || {
            let mut ring = PacketRing::new(spec, Duration::from_secs(1), 2);
            let chunk = chunk(spec, SegmentId::FIRST, 0, 4, &DATA[2..]);
            ring.push(PcmPacket::Chunk(Box::new(chunk)));
            let tail = DfdTail::new(ring.receiver.take().expect("invariant: receiver"), 2);
            let tail = Some(tail);
            Command::AttachTail { voice, tail }
        };
        c.submit(&applied, When::Next, (0..6).map(|_| attach()).collect())?;
        c.submit(&applied, When::Next, vec![attach()])?;
        let block = ctx(12, 16);
        let mut pcm = [0.0; 4];
        let report = s.render(&block, &mut [pcm.as_mut_slice()])?;
        assert_eq!(pcm, [5.0, 6.0, 7.0, 8.0]);
        assert_eq!(report.active_voices(), 0);
        let receipts: Vec<_> = c.receipts().collect();
        assert_eq!(receipts[0].outcome(), &refused(Refusal::DfdStreams));
        assert_eq!(receipts[0].batch().commands.len(), 6);
        let cmds = &receipts[0].batch().commands;
        assert!(
            cmds.iter()
                .all(|cmd| matches!(cmd, Command::AttachTail { tail, .. } if tail.is_some()))
        );
        assert!(matches!(receipts[1].outcome(), Outcome::Applied { .. }));
        assert!(c.reclaim_dfd().is_empty());
        Ok(block)
    }
}

#[cfg(not(feature = "stream"))]
fn main() -> Result<()> {
    let head = Clip::try_new(pcm(&DATA[..2]))?;
    scenario(
        &Clip::try_new(pcm(&DATA))?,
        DfdSlice::try_new(head, 0, 8, None)?,
    )
}

#[cfg(feature = "stream")]
fn main() -> Result<()> {
    let n = NonZeroUsize::new(DATA.len()).expect("invariant: fixture size");
    let (p, tk) = (region(), CancelScope::new(None).token());
    let spec = AudioSpec::mono(rate());
    let mut rd = TestPcmReader::with_samples(spec, [&[0.0, 0.0][..], &DATA].concat());
    let req = Load::new(n).with_frames(n);
    let req = req.with_start(spec.duration_for(2)?);
    let mut loader = req.open(&mut rd, &p, tk.clone())?;
    let clip = loop {
        match loader.step(&mut rd)? {
            Progress::Pending(next) => loader = next,
            Progress::Ready(clip) => break clip,
            _ => panic!("unexpected loader state"),
        }
    };
    assert_eq!(clip.pcm().channel(0)?, DATA);
    let load = DfdLoad::new(NonZeroUsize::new(2).expect("invariant: head"));
    let load = load.with_start(spec.duration_for(2)?).with_frames(n);
    let dfd = load.materialize(&mut rd, &p, &tk)?;
    assert_eq!(dfd.total_frames(), DATA.len());
    scenario(&clip, dfd)
}
