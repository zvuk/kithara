use std::{
    error::Error,
    num::{NonZeroU32, NonZeroUsize},
};

use consts::DATA;
#[cfg(feature = "stream")]
use kithara_audio::mock::TestPcmReader;
use kithara_bufpool::{HasPool, OverallBudget, Pool, PoolConfig, PoolRegion, PoolSlot};
use kithara_command::{Outcome, Rejection, When};
use kithara_dsp::{
    filter::Response,
    spectrum::{Fft, FftLen, HopFraction, SpectralSustain},
};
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
use kithara_signal::{
    AudioSpec, FrameCount, OutputContext, PlanarBuffer, SessionEpoch, SessionFrame,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
type Tail<'ctl> = (&'ctl mut Control, &'ctl mut Sampler, VoiceId, OutputContext);

mod consts {
    use super::Duration;

    pub(super) const DATA: [f32; 8] = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
    pub(super) const LONG: [f32; 16] = [
        1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0, 16.0,
    ];
    pub(super) const ONES: [f32; 16] = [1.0; 16];
    pub(super) const SQUARE: [f32; 8] = [1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0];
    pub(super) const STAGE: Duration = Duration::from_nanos(83_333);
}

#[derive(Pool)]
struct Pools {
    samples: PoolSlot<f32>,
}

const fn rate() -> NonZeroU32 {
    NonZeroU32::new(48_000).expect("invariant: 48 kHz")
}

fn region() -> PoolRegion<Pools> {
    let cfg = PoolConfig::builder().max_buffers(128).build();
    Pools::builder(OverallBudget(1 << 23))
        .samples(cfg)
        .build()
        .expect("invariant: pool")
}

fn pcm<S: HasPool<f32>>(samples: &[f32], pools: &PoolRegion<S>) -> Arc<PlanarBuffer> {
    let spec = AudioSpec::mono(rate());
    let len = FrameCount::new(samples.len());
    let mut b = PlanarBuffer::new(pools, spec, len).expect("invariant: pcm");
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

fn open(cfg: SamplerConfig, pools: &PoolRegion<Pools>) -> Result<(Control, Sampler)> {
    Ok(sampler(cfg, pools)?)
}

fn scenario(clip: &Clip, dfd: DfdSlice, pools: &PoolRegion<Pools>) -> Result<()> {
    let nz = |v| NonZeroUsize::new(v).expect("invariant: nz");
    let bind = |slot, backing| Command::Bind { slot, backing };
    let at = |f| When::At(SessionFrame::new(f));
    let (w, m, t) = (clip.slice(0..8)?, clip.slice(2..6)?, clip.slice(4..8)?);
    let (wp, mp, tp) = (w.clip().pcm(), m.clip().pcm(), t.clip().pcm());
    assert!(Arc::ptr_eq(clip.pcm(), wp) && Arc::ptr_eq(wp, mp) && Arc::ptr_eq(mp, tp));
    let cfg = SamplerConfig::builder().voices(nz(2)).slots(nz(4));
    let cfg = cfg.commands(nz(4)).horizon(nz(16)).dfd_streams(1);
    let (mut c, mut s) = open(cfg.max_drone_voices(1).build(), pools)?;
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
    exercise(&mut c, &mut s, (one, two))?;
    caller_trace(clip, pools)?;
    dsp_oracle(pools)?;
    tail::long_ready(pools)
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

fn caller_trace(clip: &Clip, pools: &PoolRegion<Pools>) -> Result<()> {
    let nz = |v| NonZeroUsize::new(v).expect("invariant: nz");
    let cfg = SamplerConfig::builder()
        .voices(nz(2))
        .slots(nz(2))
        .commands(nz(8))
        .horizon(nz(16));
    let (mut c, mut s) = open(cfg.build(), pools)?;
    let n0 = ctx(0, 0);
    let whole = clip.slice(0..8)?;
    let slice = clip.slice(2..6)?;
    c.submit(
        &n0,
        When::Next,
        vec![
            Command::Bind {
                slot: SlotId(0),
                backing: Some(whole.into()),
            },
            Command::Bind {
                slot: SlotId(1),
                backing: Some(slice.into()),
            },
        ],
    )?;
    let first = mint(&mut c);
    c.submit(
        &n0,
        When::At(SessionFrame::new(0)),
        vec![Command::Start(Start::new(first, SlotId(0)))],
    )?;
    let overlap = mint(&mut c);
    c.submit(
        &n0,
        When::At(SessionFrame::new(2)),
        vec![Command::Start(Start::new(overlap, SlotId(1)))],
    )?;
    c.submit(
        &n0,
        When::At(SessionFrame::new(4)),
        vec![Command::Stop(first)],
    )?;
    let again = mint(&mut c);
    c.submit(
        &n0,
        When::At(SessionFrame::new(5)),
        vec![Command::Start(Start::new(again, SlotId(0)))],
    )?;
    let mut out = [0.0; 8];
    s.render(&ctx(0, 8), &mut [out.as_mut_slice()])?;
    assert_eq!(out, [1.0, 2.0, 6.0, 8.0, 5.0, 7.0, 2.0, 3.0]);
    Ok(())
}

fn play_one<F: FnOnce(Start) -> Start>(
    pools: &PoolRegion<Pools>,
    samples: &[f32],
    start: F,
    frames: usize,
) -> Result<Vec<f32>> {
    let nz = |v| NonZeroUsize::new(v).expect("invariant: nz");
    let clip = Clip::try_new(pcm(samples, pools))?;
    let cfg = SamplerConfig::builder()
        .voices(nz(1))
        .slots(nz(1))
        .commands(nz(4))
        .horizon(nz(32))
        .max_drone_voices(1);
    let (mut c, mut s) = open(cfg.build(), pools)?;
    let n0 = ctx(0, 0);
    c.submit(
        &n0,
        When::Next,
        vec![Command::Bind {
            slot: SlotId(0),
            backing: Some(clip.slice(0..samples.len())?.into()),
        }],
    )?;
    let voice = mint(&mut c);
    c.submit(
        &n0,
        When::Next,
        vec![Command::Start(start(Start::new(voice, SlotId(0))))],
    )?;
    let mut out = vec![0.0; frames];
    s.render(&ctx(0, i64::try_from(frames)?), &mut [out.as_mut_slice()])?;
    Ok(out)
}

fn dsp_oracle(pools: &PoolRegion<Pools>) -> Result<()> {
    let attack = Adsr::builder().attack(consts::STAGE).build();
    let got = play_one(pools, &consts::ONES, |s| s.with_adsr(attack), 4)?;
    assert_eq!(got, [0.25, 0.5, 0.75, 1.0]);
    let lfo = Lfo::new(LfoWave::Square, 0.0).with_phase(0.5);
    let routes = vec![ModRoute::new(ModSource::Lfo, ModTarget::Gain, 0.5)];
    let got = play_one(
        pools,
        &consts::ONES,
        |s| s.with_lfo(lfo).with_routes(routes),
        8,
    )?;
    assert_eq!(got, vec![0.5; 8]);
    let dry = play_one(pools, &consts::SQUARE, |s| s, 8)?;
    let bypass = play_one(
        pools,
        &consts::SQUARE,
        |s| s.with_filter(VoiceFilter::bypass()),
        8,
    )?;
    let filtered = play_one(
        pools,
        &consts::SQUARE,
        |s| s.with_filter(VoiceFilter::svf(Response::LowPass, 800.0, 0.707)),
        8,
    )?;
    assert_eq!(dry, consts::SQUARE);
    assert_eq!(bypass, dry);
    assert_ne!(filtered, dry);
    assert!(filtered.iter().copied().all(f32::is_finite));
    release_complete(pools)?;
    drone_oracle(pools)
}

fn release_complete(pools: &PoolRegion<Pools>) -> Result<()> {
    let nz = |v| NonZeroUsize::new(v).expect("invariant: nz");
    let clip = Clip::try_new(pcm(&consts::ONES, pools))?;
    let cfg = SamplerConfig::builder()
        .voices(nz(1))
        .slots(nz(1))
        .commands(nz(4))
        .horizon(nz(16));
    let (mut c, mut s) = open(cfg.build(), pools)?;
    let n0 = ctx(0, 0);
    c.submit(
        &n0,
        When::Next,
        vec![Command::Bind {
            slot: SlotId(0),
            backing: Some(clip.slice(0..16)?.into()),
        }],
    )?;
    let voice = mint(&mut c);
    let adsr = Adsr::builder().release(consts::STAGE).build();
    c.submit(
        &n0,
        When::Next,
        vec![Command::Start(Start::new(voice, SlotId(0)).with_adsr(adsr))],
    )?;
    let mut hold = [0.0; 4];
    s.render(&ctx(0, 4), &mut [hold.as_mut_slice()])?;
    assert_eq!(hold, [1.0; 4]);
    c.submit(&ctx(0, 4), When::Next, vec![Command::Release(voice)])?;
    let mut fade = [0.0; 4];
    let report = s.render(&ctx(4, 8), &mut [fade.as_mut_slice()])?;
    assert_eq!(fade, [0.75, 0.5, 0.25, 0.0]);
    assert_eq!(report.active_voices(), 0);
    let mut rest = [0.0; 4];
    let done = s.render(&ctx(8, 12), &mut [rest.as_mut_slice()])?;
    assert_eq!(rest, [0.0; 4]);
    assert_eq!(done.active_voices(), 0);
    let again = mint(&mut c);
    c.submit(
        &ctx(8, 12),
        When::Next,
        vec![Command::Start(Start::new(again, SlotId(0)))],
    )?;
    let mut reuse = [0.0; 4];
    s.render(&ctx(12, 16), &mut [reuse.as_mut_slice()])?;
    assert_eq!(reuse, [1.0; 4]);
    Ok(())
}

fn drone_oracle(pools: &PoolRegion<Pools>) -> Result<()> {
    let samples: Vec<f32> = (0..512_u16)
        .map(|i| {
            let phase = f32::from(i);
            if i < 256 {
                (phase * 0.13).sin() * 0.4
            } else {
                (phase * 0.47).sin() * 0.2
            }
        })
        .collect();
    let pad = |s: Start| s.with_rate(0.0).with_zero_rate(ZeroRateMode::DronePad);
    let actual = play_one(pools, &samples, pad, 512)?;
    let fft = Fft::new(FftLen::new(256).expect("invariant: fft"))?;
    let mut kernel = SpectralSustain::new(fft, HopFraction::Half, 1, pools)?;
    let window: Vec<_> = (0..256_usize)
        .map(|i| samples[i.saturating_sub(128)])
        .collect();
    let mut expected = vec![0.0; 512];
    kernel.process(&window, &mut expected)?;
    assert_eq!(actual, expected);
    assert!(actual.windows(2).any(|pair| pair[0] != pair[1]));
    let silent = play_one(pools, &[0.4; 512], pad, 256)?;
    assert_eq!(silent, vec![0.0; 256]);
    Ok(())
}

#[cfg(not(feature = "dfd"))]
mod tail {
    use std::num::NonZeroUsize;

    use kithara_bufpool::PoolRegion;

    use super::{
        Clip, Command, Outcome, OutputContext, Pools, Result, SamplerConfig, SlotId, Start, Tail,
        When, ctx, open, pcm,
    };

    pub(super) fn finish_stream((c, s, voice, applied): Tail<'_>) -> Result<OutputContext> {
        c.submit(&applied, When::Next, vec![Command::Stop(voice)])?;
        let block = ctx(12, 16);
        let report = s.render(&block, &mut [&mut [0.0; 4]])?;
        assert_eq!(report.active_voices(), 0);
        let stop = c.receipts().next().expect("invariant: stop");
        assert!(matches!(stop.outcome(), Outcome::Applied { .. }));
        Ok(block)
    }

    pub(super) fn long_ready(pools: &PoolRegion<Pools>) -> Result<()> {
        let nz = |v| NonZeroUsize::new(v).expect("invariant: nz");
        let clip = Clip::try_new(pcm(&super::consts::LONG, pools))?;
        let cfg = SamplerConfig::builder()
            .voices(nz(1))
            .slots(nz(1))
            .commands(nz(4))
            .horizon(nz(32));
        let (mut c, mut s) = open(cfg.build(), pools)?;
        let n0 = ctx(0, 0);
        let voice = c.voice().expect("invariant: voice");
        c.submit(
            &n0,
            When::Next,
            vec![
                Command::Bind {
                    slot: SlotId(0),
                    backing: Some(clip.slice(0..16)?.into()),
                },
                Command::Start(Start::new(voice, SlotId(0))),
            ],
        )?;
        let mut out = [0.0; 16];
        s.render(&ctx(0, 16), &mut [out.as_mut_slice()])?;
        assert_eq!(out, super::consts::LONG);
        Ok(())
    }
}

#[cfg(feature = "dfd")]
mod tail {
    use std::num::NonZeroUsize;

    use kithara_bufpool::PoolRegion;
    use kithara_render::{
        PcmPacket,
        mock::{PacketRing, chunk},
    };
    use kithara_sampler::{DfdSlice, DfdTail};
    use kithara_signal::SegmentId;

    use super::{
        AudioSpec, Clip, Command, DATA, Duration, Outcome, OutputContext, Pools, Refusal, Result,
        SamplerConfig, SlotId, Start, Tail, When, ctx, open, pcm, rate, refused,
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

    pub(super) fn long_ready(pools: &PoolRegion<Pools>) -> Result<()> {
        let nz = |v| NonZeroUsize::new(v).expect("invariant: nz");
        let spec = AudioSpec::mono(rate());
        let head = Clip::try_new(pcm(&super::consts::LONG[..4], pools))?;
        let dfd = DfdSlice::try_new(head, 0, 16, None)?;
        let cfg = SamplerConfig::builder()
            .voices(nz(1))
            .slots(nz(1))
            .commands(nz(4))
            .horizon(nz(32))
            .dfd_streams(1);
        let (mut c, mut s) = open(cfg.build(), pools)?;
        let n0 = ctx(0, 0);
        let voice = c.voice().expect("invariant: voice");
        let mut ring = PacketRing::new(spec, Duration::from_secs(1), 4);
        ring.push(PcmPacket::Chunk(Box::new(chunk(
            spec,
            SegmentId::FIRST,
            0,
            4,
            &super::consts::LONG[4..10],
        ))));
        ring.push(PcmPacket::Chunk(Box::new(chunk(
            spec,
            SegmentId::FIRST,
            6,
            10,
            &super::consts::LONG[10..],
        ))));
        let tail = DfdTail::new(ring.receiver.take().expect("invariant: receiver"), 4);
        c.submit(
            &n0,
            When::Next,
            vec![
                Command::Bind {
                    slot: SlotId(0),
                    backing: Some(dfd.into()),
                },
                Command::Start(Start::new(voice, SlotId(0))),
                Command::AttachTail {
                    voice,
                    tail: Some(tail),
                },
            ],
        )?;
        let mut first = [0.0; 8];
        let mut second = [0.0; 8];
        let a = s.render(&ctx(0, 8), &mut [first.as_mut_slice()])?;
        let b = s.render(&ctx(8, 16), &mut [second.as_mut_slice()])?;
        assert_eq!(first, super::consts::LONG[..8]);
        assert_eq!(second, super::consts::LONG[8..]);
        assert_eq!(a.tail_underruns(), 0);
        assert_eq!(b.tail_underruns(), 0);
        assert_eq!(b.active_voices(), 0);
        let _keep = ring;
        Ok(())
    }
}

#[cfg(not(feature = "stream"))]
fn main() -> Result<()> {
    let pools = region();
    let head = Clip::try_new(pcm(&DATA[..2], &pools))?;
    scenario(
        &Clip::try_new(pcm(&DATA, &pools))?,
        DfdSlice::try_new(head, 0, 8, None)?,
        &pools,
    )
}

#[cfg(feature = "stream")]
fn main() -> Result<()> {
    let n = NonZeroUsize::new(DATA.len()).expect("invariant: fixture size");
    let (p, tk) = (region(), CancelScope::new(None).token());
    let spec = AudioSpec::mono(rate());
    let source = [&[0.0, 0.0][..], &DATA, &[9.0, 10.0][..]].concat();
    let mut rd = TestPcmReader::with_samples(spec, source);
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
    let slice = clip.slice(2..6)?;
    assert!(Arc::ptr_eq(clip.pcm(), slice.clip().pcm()));
    let nz = |v| NonZeroUsize::new(v).expect("invariant: nz");
    let cfg = SamplerConfig::builder()
        .voices(nz(1))
        .slots(nz(1))
        .commands(nz(4))
        .horizon(nz(16));
    let (mut c, mut s) = open(cfg.build(), &p)?;
    let n0 = ctx(0, 0);
    let voice = mint(&mut c);
    c.submit(
        &n0,
        When::Next,
        vec![
            Command::Bind {
                slot: SlotId(0),
                backing: Some(slice.into()),
            },
            Command::Start(Start::new(voice, SlotId(0))),
        ],
    )?;
    let mut played = [0.0; 4];
    s.render(&ctx(0, 4), &mut [played.as_mut_slice()])?;
    assert_eq!(played, DATA[2..6]);
    let load = DfdLoad::new(NonZeroUsize::new(2).expect("invariant: head"));
    let load = load.with_start(spec.duration_for(2)?).with_frames(n);
    let other = load.clone().with_start(spec.duration_for(3)?);
    let slots = DfdLoad::materialize_many(&[load, other], nz(3), &mut rd, &p, &tk)?;
    let [dfd, second]: [DfdSlice; 2] = slots.try_into().expect("two requests");
    assert!(Arc::ptr_eq(
        dfd.attack_head().clip().pcm(),
        second.attack_head().clip().pcm()
    ));
    assert_eq!(second.attack_head().region(), 1..3);
    assert_eq!(dfd.total_frames(), DATA.len());
    scenario(&clip, dfd, &p)
}
