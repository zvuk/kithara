use std::{
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
    sync::atomic::{AtomicU32, AtomicUsize, Ordering},
};

use kithara::{
    bufpool::PoolRegion,
    effects::{Ceiling, LimiterConfig, LookaheadMs},
    host::{
        Host, HostConfig, HostSettings, HostedSampler, RealtimeOutput, SamplerError,
        SamplerOutputs, SamplerSnapshot, Tap,
    },
    output::{
        LiveOutput, OfflineRenderRequest, OfflineRenderer, OutputGroup, RenderSink, RenderSinkError,
    },
    platform::{
        CancelScope,
        sync::Arc,
        time::{Duration, Instant},
    },
    sampler::{
        Adsr, BusId, Clip, Command, Outcome, Refusal, Rejection, Sampler, SamplerConfig, SlotId,
        Start, VoiceId,
    },
    signal::{AudioSpec, FrameCount, PlanarBuffer, SessionFrame},
};
use kithara_test_utils::{
    bufpool::{Pools, TestPools, pools},
    wait_until_blocking,
};
use num_traits::AsPrimitive;

const TAP_FRAMES: usize = 196_608;
const CLIP_LEFT: [f32; 8] = [0.5, 0.25, 0.5, 0.25, 0.5, 0.25, 0.5, 0.25];
const CLIP_RIGHT: [f32; 8] = [-0.25, -0.125, -0.25, -0.125, -0.25, -0.125, -0.25, -0.125];

#[derive(Default)]
pub(super) struct Capture(pub(super) Vec<f32>);

impl RenderSink for Capture {
    fn write(&mut self, pcm: &[f32]) -> Result<(), RenderSinkError> {
        self.0.extend_from_slice(pcm);
        Ok(())
    }
}

#[kithara::test(native)]
fn resident_commands_cross_the_real_session_callback() {
    let rate = NonZeroU32::new(48_000).expect("sample rate");
    let pools = pools();
    let mut pcm =
        PlanarBuffer::new(&pools, AudioSpec::mono(rate), FrameCount::new(64)).expect("PCM");
    pcm.channel_mut(0).expect("mono").fill(0.25);
    let clip = Clip::try_new(Arc::new(pcm)).expect("bank");
    let sampler = Sampler::new(
        SamplerConfig::builder()
            .initial_slots(vec![Some(clip.into())])
            .build(),
    )
    .expect("sampler");
    let mut host = Host::new(
        HostConfig::offline(pools)
            .settings(HostSettings::builder().sample_rate(rate).build())
            .max_block_frames(NonZeroU32::new(64).expect("block"))
            .build(),
    )
    .expect("session");
    let mut control = host.insert_sampler(sampler).expect("attach");
    let mut capture = Capture::default();
    let request = |frames| {
        OfflineRenderRequest::builder()
            .spec(AudioSpec::stereo(rate))
            .frames(frames)
            .build()
    };
    let scope = CancelScope::new(None);
    host.render(&request(0..64), &scope.token(), &mut capture)
        .expect("prime");
    let plan = control.snapshot().expect("clock");
    let mut start = control.batch();
    let voice = start.start(Start::new(SlotId(0))).expect("voice");
    let target = start
        .submit_at(&plan, SessionFrame::new(129))
        .expect("attack");
    let mut stop = control.batch();
    stop.push(Command::Stop(voice)).expect("stop voice");
    stop.submit_at(&plan, SessionFrame::new(137)).expect("stop");
    host.render(&request(64..192), &scope.token(), &mut capture)
        .expect("render");
    let mut expected = [0.0; 384];
    expected[258..274].fill(0.25);
    assert_eq!(capture.0, expected);
    let applied = control.receipts().next().expect("attack receipt");
    assert_eq!(applied.seq(), target.seq());
    assert!(
        matches!(applied.outcome(), Outcome::Applied { at, .. } if *at == SessionFrame::new(129))
    );
    let closing = host.remove_sampler(&control).expect("release");
    assert!(matches!(
        closing.wait_until(Instant::now() + Duration::from_secs(2)),
        Ok(Ok(None))
    ));
    assert!(matches!(control.resume(), Err(SamplerError::Retired)));
}

#[derive(Clone)]
struct LockFreeStereoTap {
    published: Arc<AtomicUsize>,
    reconfigured_hz: Arc<AtomicU32>,
    samples: Arc<[AtomicU32]>,
}

impl LockFreeStereoTap {
    fn frames(&self) -> usize {
        self.published
            .load(Ordering::Acquire)
            .min(self.samples.len())
            / 2
    }

    fn hz(&self) -> u32 {
        self.reconfigured_hz.load(Ordering::Acquire)
    }

    fn pcm(&self) -> Vec<f32> {
        let n = self
            .published
            .load(Ordering::Acquire)
            .min(self.samples.len());
        (0..n)
            .map(|index| f32::from_bits(self.samples[index].load(Ordering::Relaxed)))
            .collect()
    }

    fn with_frames(frames: usize) -> Self {
        Self {
            published: Arc::new(AtomicUsize::new(0)),
            reconfigured_hz: Arc::new(AtomicU32::new(0)),
            samples: (0..frames.saturating_mul(2))
                .map(|_| AtomicU32::new(0.0_f32.to_bits()))
                .collect::<Vec<_>>()
                .into(),
        }
    }
}

impl LiveOutput for LockFreeStereoTap {
    fn reconfigure(&mut self, spec: AudioSpec) {
        self.reconfigured_hz
            .store(spec.sample_rate.get(), Ordering::Release);
    }

    fn write_stereo(&mut self, frames: usize, left: &[f32], right: &[f32]) {
        let base = self.published.load(Ordering::Relaxed);
        let available = self.samples.len().saturating_sub(base) / 2;
        let count = frames.min(available).min(left.len()).min(right.len());
        for (index, (&l, &r)) in left.iter().zip(right).take(count).enumerate() {
            self.samples[base + index * 2].store(l.to_bits(), Ordering::Relaxed);
            self.samples[base + index * 2 + 1].store(r.to_bits(), Ordering::Relaxed);
        }
        self.published.store(base + count * 2, Ordering::Release);
    }
}

pub(super) struct ClipPcm {
    pub(super) clip: Clip,
    pub(super) left: Vec<f32>,
    pub(super) right: Vec<f32>,
}

pub(super) struct Note {
    pub(super) release_at: Option<i64>,
    pub(super) gain: f32,
    pub(super) start: i64,
    pub(super) release_frames: u64,
    pub(super) bus: usize,
}

pub(super) fn hz(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).expect("sample rate")
}

pub(super) fn nz(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).expect("capacity")
}

pub(super) fn unity_limiter() -> LimiterConfig {
    LimiterConfig::builder()
        .ceiling(Ceiling::try_from(1.0).expect("ceiling"))
        .lookahead_ms(LookaheadMs::try_from(0.0).expect("lookahead"))
        .build()
}

pub(super) fn frame_of(frame: SessionFrame) -> i64 {
    frame.into()
}

pub(super) fn stereo_clip(pools: &Pools, rate: NonZeroU32, frames: usize) -> ClipPcm {
    let mut pcm =
        PlanarBuffer::new(pools, AudioSpec::stereo(rate), FrameCount::new(frames)).expect("PCM");
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    {
        let plane = pcm.channel_mut(0).expect("left");
        for (index, sample) in plane.iter_mut().enumerate() {
            *sample = CLIP_LEFT[index % CLIP_LEFT.len()];
            left.push(*sample);
        }
    }
    {
        let plane = pcm.channel_mut(1).expect("right");
        for (index, sample) in plane.iter_mut().enumerate() {
            *sample = CLIP_RIGHT[index % CLIP_RIGHT.len()];
            right.push(*sample);
        }
    }
    ClipPcm {
        left,
        right,
        clip: Clip::try_new(Arc::new(pcm)).expect("clip"),
    }
}

fn attach_group(tap: &LockFreeStereoTap) -> OutputGroup {
    let mut group = OutputGroup::new();
    group.push(tap.clone());
    group
}

fn bus_ids(sampler: &mut Sampler, count: usize) -> Vec<BusId> {
    (0..count)
        .map(|index| sampler.control_mut().bus(index).expect("bus"))
        .collect()
}

fn attach_buses(ids: &[BusId], taps: &[LockFreeStereoTap]) -> SamplerOutputs {
    let mut outputs = SamplerOutputs::new();
    for (bus, tap) in ids.iter().copied().zip(taps) {
        outputs.attach(bus, attach_group(tap)).expect("bus tap");
    }
    outputs
}

pub(super) fn make_sampler(clip: Clip, buses: usize, voices: usize) -> Sampler {
    Sampler::new(
        SamplerConfig::builder()
            .buses(nz(buses))
            .voices(nz(voices))
            .horizon(nz(4096))
            .commands(nz(64))
            .initial_slots(vec![Some(clip.into())])
            .build(),
    )
    .expect("sampler")
}

pub(super) fn offline_host(
    pools: PoolRegion<TestPools>,
    rate: NonZeroU32,
    block: u32,
) -> Host<TestPools> {
    Host::new(
        HostConfig::offline(pools)
            .settings(HostSettings::builder().sample_rate(rate).build())
            .max_block_frames(NonZeroU32::new(block).expect("block"))
            .deck_capacity(nz(64))
            .limiter(unity_limiter())
            .build(),
    )
    .expect("offline")
}

pub(super) fn live_host(pools: PoolRegion<TestPools>, rate: NonZeroU32) -> Host<TestPools> {
    Host::new(
        HostConfig::builder(pools)
            .output(RealtimeOutput::Null)
            .output_block_frames(NonZeroU32::new(64).expect("block"))
            .settings(HostSettings::builder().sample_rate(rate).build())
            .deck_capacity(nz(64))
            .limiter(unity_limiter())
            .build(),
    )
    .expect("live")
}

pub(super) fn render_span(
    host: &mut Host<TestPools>,
    rate: NonZeroU32,
    frames: Range<u64>,
    capture: &mut Capture,
) {
    let request = OfflineRenderRequest::builder()
        .spec(AudioSpec::stereo(rate))
        .frames(frames)
        .build();
    host.render(&request, &CancelScope::new(None).token(), capture)
        .expect("render");
}

pub(super) fn release_frames(rate: NonZeroU32) -> u64 {
    AudioSpec::mono(rate)
        .frame_at(Duration::from_millis(1))
        .expect("release")
}

pub(super) fn held_release() -> Adsr {
    Adsr::builder().release(Duration::from_millis(1)).build()
}

fn linear_release(step: u64, len: u64, from: f64) -> f32 {
    let step_f: f64 = step.saturating_add(1).as_();
    let len_f: f64 = len.max(1).as_();
    let pos = (step_f / len_f).clamp(0.0, 1.0);
    if pos >= 1.0 {
        0.0
    } else {
        (from + (0.0 - from) * pos).as_()
    }
}

pub(super) fn mix_buses(
    notes: &[Note],
    clip: &ClipPcm,
    frames: usize,
    buses: usize,
) -> Vec<Vec<f32>> {
    let mut out = vec![vec![0.0; frames * 2]; buses];
    for note in notes {
        for frame in 0..frames {
            let at = i64::try_from(frame).expect("frame");
            if at < note.start {
                continue;
            }
            let local = usize::try_from(at - note.start).expect("local");
            if local >= clip.left.len() {
                continue;
            }
            let env = match note.release_at {
                Some(release_at) if at >= release_at => {
                    let step = u64::try_from(at - release_at).expect("step");
                    if note.release_frames == 0 || step >= note.release_frames {
                        continue;
                    }
                    linear_release(step, note.release_frames, 1.0)
                }
                _ => 1.0,
            };
            let amp = note.gain * env;
            out[note.bus][frame * 2] += clip.left[local] * amp;
            out[note.bus][frame * 2 + 1] += clip.right[local] * amp;
        }
    }
    out
}

pub(super) fn master_sum(buses: &[Vec<f32>]) -> Vec<f32> {
    let mut master = vec![0.0; buses.first().map_or(0, Vec::len)];
    for bus in buses {
        for (dst, src) in master.iter_mut().zip(bus) {
            *dst += *src;
        }
    }
    master
}

fn first_nonzero_frame(pcm: &[f32]) -> usize {
    pcm.as_chunks::<2>()
        .0
        .iter()
        .position(|pair| pair[0] != 0.0 || pair[1] != 0.0)
        .expect("nonzero onset frame")
}

fn slice_pcm(pcm: &[f32], start: i64, frames: usize) -> &[f32] {
    let origin = usize::try_from(start).expect("origin") * 2;
    &pcm[origin..origin + frames * 2]
}

fn assert_taps(
    taps: &[LockFreeStereoTap],
    master: &LockFreeStereoTap,
    expected: &[Vec<f32>],
    start: i64,
    frames: usize,
    rate: NonZeroU32,
) {
    for (tap, bus) in taps.iter().zip(expected) {
        assert_eq!(tap.hz(), rate.get());
        assert_eq!(
            slice_pcm(&tap.pcm(), start, frames),
            slice_pcm(bus, start, frames)
        );
    }
    assert_eq!(master.hz(), rate.get());
    assert_eq!(
        slice_pcm(&master.pcm(), start, frames),
        slice_pcm(&master_sum(expected), start, frames)
    );
}

pub(super) fn start_voice(
    control: &mut HostedSampler,
    plan: &SamplerSnapshot,
    bus: BusId,
    gain: f32,
    adsr: Option<Adsr>,
    at: SessionFrame,
) -> VoiceId {
    let mut batch = control.batch();
    let mut start = Start::new(SlotId(0)).with_bus(bus).with_gain(gain);
    if let Some(adsr) = adsr {
        start = start.with_adsr(adsr);
    }
    let voice = batch.start(start).expect("voice");
    batch.submit_at(plan, at).expect("timed");
    voice
}

fn drain_applied(control: &mut HostedSampler, count: usize) {
    let receipts: Vec<_> = control.receipts().collect();
    assert_eq!(receipts.len(), count);
    assert!(
        receipts
            .iter()
            .all(|receipt| matches!(receipt.outcome(), Outcome::Applied { .. }))
    );
}

pub(super) fn retire(host: &mut Host<TestPools>, control: &HostedSampler) {
    let closing = host.remove_sampler(control).expect("release");
    assert!(matches!(
        closing.wait_until(Instant::now() + Duration::from_secs(2)),
        Ok(Ok(None))
    ));
}

fn five_bus_notes(base: i64, release: u64) -> Vec<Note> {
    vec![
        Note {
            release_at: None,
            gain: 0.125,
            start: base,
            release_frames: 0,
            bus: 0,
        },
        Note {
            release_at: None,
            gain: 0.0625,
            start: base + 5,
            release_frames: 0,
            bus: 1,
        },
        Note {
            release_at: None,
            gain: 0.125,
            start: base + 11,
            release_frames: 0,
            bus: 2,
        },
        Note {
            release_at: None,
            gain: 0.0625,
            start: base + 17,
            release_frames: 0,
            bus: 3,
        },
        Note {
            release_at: None,
            gain: 0.125,
            start: base + 3,
            release_frames: 0,
            bus: 4,
        },
        Note {
            release_at: None,
            gain: 0.0625,
            start: base + 40,
            release_frames: 0,
            bus: 0,
        },
        Note {
            release_at: Some(base + 48),
            gain: 0.0625,
            start: base + 40,
            release_frames: release,
            bus: 4,
        },
    ]
}

fn schedule_five(control: &mut HostedSampler, plan: &SamplerSnapshot, buses: &[BusId], base: i64) {
    let adsr = held_release();
    start_voice(
        control,
        plan,
        buses[0],
        0.125,
        None,
        SessionFrame::new(base),
    );
    start_voice(
        control,
        plan,
        buses[1],
        0.0625,
        None,
        SessionFrame::new(base + 5),
    );
    start_voice(
        control,
        plan,
        buses[2],
        0.125,
        None,
        SessionFrame::new(base + 11),
    );
    start_voice(
        control,
        plan,
        buses[3],
        0.0625,
        None,
        SessionFrame::new(base + 17),
    );
    start_voice(
        control,
        plan,
        buses[4],
        0.125,
        None,
        SessionFrame::new(base + 3),
    );
    start_voice(
        control,
        plan,
        buses[0],
        0.0625,
        Some(adsr),
        SessionFrame::new(base + 40),
    );
    let direct = start_voice(
        control,
        plan,
        buses[4],
        0.0625,
        Some(adsr),
        SessionFrame::new(base + 40),
    );
    let mut release = control.batch();
    release.push(Command::Release(direct)).expect("release");
    release
        .submit_at(plan, SessionFrame::new(base + 48))
        .expect("release at");
}

fn block_count(spans: &[(u64, u64)], block: u64) -> u64 {
    spans
        .iter()
        .map(|(start, end)| end.saturating_sub(*start).div_ceil(block))
        .sum()
}

fn run_offline_five(rate: NonZeroU32, uneven: bool) -> (Vec<Vec<f32>>, Vec<f32>) {
    let pools = pools();
    let clip = stereo_clip(&pools, rate, 96);
    let mut sampler = make_sampler(clip.clip.clone(), 5, 34);
    let ids = bus_ids(&mut sampler, 5);
    let taps: Vec<_> = (0..5)
        .map(|_| LockFreeStereoTap::with_frames(TAP_FRAMES))
        .collect();
    let master = LockFreeStereoTap::with_frames(TAP_FRAMES);
    let outputs = attach_buses(&ids, &taps);
    let mut host = offline_host(pools, rate, 64);
    host.attach_outputs(Tap::Master, attach_group(&master))
        .expect("master");
    let mut control = host
        .insert_sampler_with_outputs(sampler, outputs)
        .expect("attach");
    assert_eq!(control.buses().len(), 5);
    let mut capture = Capture::default();
    render_span(&mut host, rate, 0..64, &mut capture);
    let plan = control.snapshot().expect("clock");
    assert_eq!(plan.graph_delay().get(), 0);
    let base = frame_of(plan.interval().start);
    let buses = control.buses().to_vec();
    schedule_five(&mut control, &plan, &buses, base);
    let end = u64::try_from(base + 96 + 16).expect("end");
    let mut spans = vec![(0, 64)];
    if uneven {
        let parts = [19_u64, 37, 8, 53, 29, 46];
        let mut cursor = 64;
        let mut index = 0;
        while cursor < end {
            let width = parts[index % parts.len()].min(end - cursor);
            spans.push((cursor, cursor + width));
            render_span(&mut host, rate, cursor..cursor + width, &mut capture);
            cursor += width;
            index += 1;
        }
    } else {
        spans.push((64, end));
        render_span(&mut host, rate, 64..end, &mut capture);
    }
    drain_applied(&mut control, 8);
    let frames = usize::try_from(end).expect("frames");
    let expected = mix_buses(
        &five_bus_notes(base, release_frames(rate)),
        &clip,
        frames,
        5,
    );
    assert_taps(&taps, &master, &expected, 0, frames, rate);
    assert!(
        slice_pcm(&taps[0].pcm(), base + 48, 8)
            .iter()
            .any(|sample| *sample != 0.0)
    );
    assert!(
        slice_pcm(&taps[4].pcm(), base + 40, 8)
            .iter()
            .any(|sample| *sample != 0.0)
    );
    let blocks = control.snapshot().expect("clock").processed_blocks();
    assert_eq!(blocks, block_count(&spans, 64));
    let bus_pcm = taps.iter().map(LockFreeStereoTap::pcm).collect();
    let master_pcm = master.pcm();
    retire(&mut host, &control);
    (bus_pcm, master_pcm)
}

fn run_live_five(rate: NonZeroU32) {
    let pools = pools();
    let clip = stereo_clip(&pools, rate, 96);
    let mut sampler = make_sampler(clip.clip.clone(), 5, 34);
    let ids = bus_ids(&mut sampler, 5);
    let taps: Vec<_> = (0..5)
        .map(|_| LockFreeStereoTap::with_frames(TAP_FRAMES))
        .collect();
    let master = LockFreeStereoTap::with_frames(TAP_FRAMES);
    let outputs = attach_buses(&ids, &taps);
    let mut host = live_host(pools, rate);
    host.attach_outputs(Tap::Master, attach_group(&master))
        .expect("master");
    let mut control = host
        .insert_sampler_with_outputs(sampler, outputs)
        .expect("attach");
    wait_until_blocking(Duration::from_secs(2), "clock", || {
        control.snapshot().is_ok()
    })
    .expect("clock");
    let plan = control.snapshot().expect("clock");
    assert_eq!(plan.graph_delay().get(), 0);
    let bus_origin = frame_of(plan.applied().output_frames().end)
        - i64::try_from(plan.processed_blocks()).expect("blocks") * 64;
    assert!(bus_origin >= 0);
    let base_frame = plan.interval().start + FrameCount::new(128);
    let base = frame_of(base_frame);
    let buses = control.buses().to_vec();
    schedule_five(&mut control, &plan, &buses, base);
    let frames = 112_usize;
    let done_i64 = base + i64::try_from(frames).expect("frames");
    let done = SessionFrame::new(done_i64);
    let needed_bus_frames = usize::try_from(done_i64 - bus_origin).expect("needed");
    let mut receipts = 0;
    wait_until_blocking(Duration::from_secs(2), "live buses", || {
        receipts += control
            .receipts()
            .filter(|receipt| matches!(receipt.outcome(), Outcome::Applied { .. }))
            .count();
        control.snapshot().is_ok_and(|snapshot| {
            snapshot.applied().output_frames().end >= done && snapshot.processed_blocks() > 0
        }) && receipts >= 8
            && taps.iter().all(|tap| tap.frames() >= needed_bus_frames)
            && master.frames() >= needed_bus_frames
    })
    .expect("live");
    retire(&mut host, &control);
    drop(host);

    let bus_total_frames = taps[0].frames();
    assert!(bus_total_frames >= needed_bus_frames);
    for tap in &taps {
        assert_eq!(tap.hz(), rate.get());
        assert_eq!(tap.frames(), bus_total_frames);
    }
    let end_frame = bus_origin + i64::try_from(bus_total_frames).expect("bus total");
    let master_pcm = master.pcm();
    let master_onset = i64::try_from(first_nonzero_frame(&master_pcm)).expect("master onset");
    let master_origin = base - master_onset;
    assert!(master_origin >= 0 && master_origin <= bus_origin);
    let active_master_frames = usize::try_from(end_frame - master_origin).expect("active master");
    let master_total_frames = master_pcm.len() / 2;
    assert!(master_total_frames >= active_master_frames);

    let total = usize::try_from(end_frame).expect("end");
    let expected = mix_buses(&five_bus_notes(base, release_frames(rate)), &clip, total, 5);
    let expected_master = master_sum(&expected);
    for (tap, bus_expected) in taps.iter().zip(&expected) {
        assert_eq!(
            tap.pcm().as_slice(),
            slice_pcm(bus_expected, bus_origin, bus_total_frames)
        );
    }
    assert_eq!(master.hz(), rate.get());
    assert_eq!(
        &master_pcm[..active_master_frames * 2],
        slice_pcm(&expected_master, master_origin, active_master_frames)
    );
    assert!(
        master_pcm[active_master_frames * 2..]
            .iter()
            .all(|&sample| sample == 0.0)
    );
}

#[kithara::test(native)]
fn five_bus_offline_and_live_match_the_oracle_at_both_rates() {
    for value in [44_100, 48_000] {
        let rate = hz(value);
        let (single, single_master) = run_offline_five(rate, false);
        let (uneven, uneven_master) = run_offline_five(rate, true);
        assert_eq!(single, uneven);
        assert_eq!(single_master, uneven_master);
        run_live_five(rate);
    }
}

fn start_many(
    control: &mut HostedSampler,
    plan: &SamplerSnapshot,
    buses: &[BusId],
    count: usize,
    at: SessionFrame,
    gain: f32,
) -> Vec<VoiceId> {
    (0..count)
        .map(|index| start_voice(control, plan, buses[index % buses.len()], gain, None, at))
        .collect()
}

fn refuse_voices(control: &mut HostedSampler) {
    let receipt = control.receipts().next().expect("refusal");
    assert!(matches!(
        receipt.outcome(),
        Outcome::Rejected(Rejection::Refused(Refusal::Voices))
    ));
}

fn run_pool_case(rate: NonZeroU32, buses: usize, voices: usize, check_storage: bool) {
    let clip_pools = pools();
    let clip = stereo_clip(&clip_pools, rate, 128);
    let session_pools = pools();
    let mut host = offline_host(session_pools.clone(), rate, 64);
    let mut capture = Capture::default();
    let master = LockFreeStereoTap::with_frames(TAP_FRAMES);
    host.attach_outputs(Tap::Master, attach_group(&master))
        .expect("master");
    let anchor = host
        .insert_sampler(make_sampler(clip.clip.clone(), 1, 1))
        .expect("anchor");
    let mut sampler = make_sampler(clip.clip.clone(), buses, voices);
    let ids = bus_ids(&mut sampler, buses);
    let taps: Vec<_> = (0..buses)
        .map(|_| LockFreeStereoTap::with_frames(TAP_FRAMES))
        .collect();
    let before_insert = session_pools.stats().allocated_bytes;
    let outputs = attach_buses(&ids, &taps);
    let mut control = host
        .insert_sampler_with_outputs(sampler, outputs)
        .expect("attach");
    let after_insert = session_pools.stats().allocated_bytes;
    if check_storage {
        assert!(after_insert > before_insert);
    }
    render_span(&mut host, rate, 0..64, &mut capture);
    let steady_allocated = session_pools.stats().allocated_bytes;
    let steady_peak = session_pools.stats().peak_allocated_bytes;
    let plan = control.snapshot().expect("clock");
    let t0 = plan.interval().start;
    let hosted_buses = control.buses().to_vec();
    let voice_ids = start_many(&mut control, &plan, &hosted_buses, voices, t0, 0.015_625);
    let t0_u = u64::try_from(frame_of(t0)).expect("t0");
    render_span(&mut host, rate, 64..t0_u + 8, &mut capture);
    drain_applied(&mut control, voices);
    render_span(&mut host, rate, t0_u + 8..t0_u + 16, &mut capture);
    if check_storage {
        assert_eq!(session_pools.stats().allocated_bytes, steady_allocated);
        assert_eq!(session_pools.stats().peak_allocated_bytes, steady_peak);
    }
    let before_refuse: Vec<_> = taps.iter().map(LockFreeStereoTap::pcm).collect();
    let master_before = master.pcm();
    let mut extra = control.batch();
    extra
        .start(Start::new(SlotId(0)).with_bus(*hosted_buses.last().expect("direct")))
        .expect("mint");
    extra.submit_next().expect("start next");
    render_span(&mut host, rate, t0_u + 16..t0_u + 24, &mut capture);
    refuse_voices(&mut control);
    let mut mixed = control.batch();
    mixed.push(Command::Release(voice_ids[0])).expect("release");
    mixed
        .start(Start::new(SlotId(0)).with_bus(hosted_buses[3.min(buses - 1)]))
        .expect("mint");
    mixed.submit_next().expect("mixed");
    render_span(&mut host, rate, t0_u + 24..t0_u + 32, &mut capture);
    refuse_voices(&mut control);
    let end = t0_u + 128;
    render_span(&mut host, rate, t0_u + 32..end, &mut capture);
    let frames = usize::try_from(end).expect("frames");
    let notes: Vec<_> = (0..voices)
        .map(|index| Note {
            release_at: None,
            gain: 0.015_625,
            start: frame_of(t0),
            release_frames: 0,
            bus: index % buses,
        })
        .collect();
    let expected = mix_buses(&notes, &clip, frames, buses);
    assert_taps(&taps, &master, &expected, 0, frames, rate);
    for (tap, before) in taps.iter().zip(&before_refuse) {
        let now = tap.pcm();
        assert_eq!(&now[..before.len()], before.as_slice());
    }
    let master_now = master.pcm();
    assert_eq!(&master_now[..master_before.len()], master_before.as_slice());
    let blocks = control.snapshot().expect("clock").processed_blocks();
    assert_eq!(
        blocks,
        block_count(
            &[
                (0, 64),
                (64, t0_u + 8),
                (t0_u + 8, t0_u + 16),
                (t0_u + 16, t0_u + 24),
                (t0_u + 24, t0_u + 32),
                (t0_u + 32, end),
            ],
            64
        )
    );
    retire(&mut host, &control);
    render_span(&mut host, rate, end..end + 64, &mut capture);
    if check_storage {
        assert_eq!(session_pools.stats().allocated_bytes, steady_allocated);
        let mut replacement = make_sampler(clip.clip, buses, voices);
        let replacement_ids = bus_ids(&mut replacement, buses);
        let replacement_outputs = attach_buses(&replacement_ids, &taps);
        let again = host
            .insert_sampler_with_outputs(replacement, replacement_outputs)
            .expect("reuse reclaimed storage");
        render_span(&mut host, rate, end + 64..end + 128, &mut capture);
        assert_eq!(session_pools.stats().allocated_bytes, steady_allocated);
        assert_eq!(session_pools.stats().peak_allocated_bytes, steady_peak);
        retire(&mut host, &again);
    }
    retire(&mut host, &anchor);
}

fn run_live_pool_case(rate: NonZeroU32) {
    const BUSES: usize = 5;
    const VOICES: usize = 34;
    let clip_pools = pools();
    let clip = stereo_clip(&clip_pools, rate, 128);
    let session_pools = pools();
    let mut host = live_host(session_pools.clone(), rate);
    let master = LockFreeStereoTap::with_frames(TAP_FRAMES);
    host.attach_outputs(Tap::Master, attach_group(&master))
        .expect("master");
    let anchor = host
        .insert_sampler(make_sampler(clip.clip.clone(), 1, 1))
        .expect("anchor");
    let mut sampler = make_sampler(clip.clip.clone(), BUSES, VOICES);
    let ids = bus_ids(&mut sampler, BUSES);
    let taps: Vec<_> = (0..BUSES)
        .map(|_| LockFreeStereoTap::with_frames(TAP_FRAMES))
        .collect();
    let before_insert = session_pools.stats().allocated_bytes;
    let outputs = attach_buses(&ids, &taps);
    let mut control = host
        .insert_sampler_with_outputs(sampler, outputs)
        .expect("attach");
    assert!(session_pools.stats().allocated_bytes > before_insert);
    wait_until_blocking(Duration::from_secs(2), "clock", || {
        control.snapshot().is_ok()
    })
    .expect("clock");
    let steady_allocated = session_pools.stats().allocated_bytes;
    let steady_peak = session_pools.stats().peak_allocated_bytes;
    let plan = control.snapshot().expect("clock");
    let bus_origin = frame_of(plan.applied().output_frames().end)
        - i64::try_from(plan.processed_blocks()).expect("blocks") * 64;
    assert!(bus_origin >= 0);
    let t0 = plan.interval().start + FrameCount::new(128);
    let base = frame_of(t0);
    let hosted_buses = control.buses().to_vec();
    let voice_ids = start_many(&mut control, &plan, &hosted_buses, VOICES, t0, 0.015_625);
    let mut extra = control.batch();
    extra
        .start(Start::new(SlotId(0)).with_bus(hosted_buses[4]))
        .expect("extra");
    let extra_seq = extra
        .submit_at(&plan, SessionFrame::new(base + 16))
        .expect("extra at")
        .seq();
    let mut mixed = control.batch();
    mixed.push(Command::Release(voice_ids[0])).expect("release");
    mixed
        .start(Start::new(SlotId(0)).with_bus(hosted_buses[3]))
        .expect("mixed start");
    let mixed_seq = mixed
        .submit_at(&plan, SessionFrame::new(base + 24))
        .expect("mixed at")
        .seq();

    let done_i64 = base + 144;
    let done = SessionFrame::new(done_i64);
    let needed_bus_frames = usize::try_from(done_i64 - bus_origin).expect("needed");
    let mut applied = 0_usize;
    let mut refused = Vec::new();
    wait_until_blocking(Duration::from_secs(2), "live pool", || {
        for receipt in control.receipts() {
            match receipt.outcome() {
                Outcome::Applied { .. } => applied += 1,
                Outcome::Rejected(Rejection::Refused(Refusal::Voices)) => {
                    refused.push(receipt.seq());
                }
                other @ Outcome::Rejected(_) => panic!("unexpected receipt: {other:?}"),
            }
        }
        control.snapshot().is_ok_and(|snapshot| {
            snapshot.applied().output_frames().end >= done && snapshot.processed_blocks() > 0
        }) && applied == VOICES
            && refused.len() == 2
            && taps.iter().all(|tap| tap.frames() >= needed_bus_frames)
            && master.frames() >= needed_bus_frames
    })
    .expect("live pool");
    assert_eq!(refused, vec![extra_seq, mixed_seq]);
    assert_eq!(session_pools.stats().allocated_bytes, steady_allocated);
    assert_eq!(session_pools.stats().peak_allocated_bytes, steady_peak);
    retire(&mut host, &control);
    wait_until_blocking(Duration::from_secs(2), "retire live bus taps", || {
        taps.iter().all(|tap| Arc::strong_count(&tap.samples) == 1)
    })
    .expect("retire live bus taps");

    let bus_total_frames = taps[0].frames();
    assert!(bus_total_frames >= needed_bus_frames);
    for tap in &taps {
        assert_eq!(tap.hz(), rate.get());
        assert_eq!(tap.frames(), bus_total_frames);
    }
    let end_frame = bus_origin + i64::try_from(bus_total_frames).expect("bus total");
    let master_pcm = master.pcm();
    let master_onset = i64::try_from(first_nonzero_frame(&master_pcm)).expect("master onset");
    let master_origin = base - master_onset;
    assert!(master_origin >= 0 && master_origin <= bus_origin);
    let active_master_frames = usize::try_from(end_frame - master_origin).expect("active master");
    let master_total_frames = master_pcm.len() / 2;
    assert!(master_total_frames >= active_master_frames);
    let total = usize::try_from(end_frame).expect("end");
    let notes: Vec<_> = (0..VOICES)
        .map(|index| Note {
            release_at: None,
            gain: 0.015_625,
            start: base,
            release_frames: 0,
            bus: index % BUSES,
        })
        .collect();
    let expected = mix_buses(&notes, &clip, total, BUSES);
    let expected_master = master_sum(&expected);
    for (tap, bus_expected) in taps.iter().zip(&expected) {
        assert_eq!(
            tap.pcm().as_slice(),
            slice_pcm(bus_expected, bus_origin, bus_total_frames)
        );
    }
    assert_eq!(master.hz(), rate.get());
    assert_eq!(
        &master_pcm[..active_master_frames * 2],
        slice_pcm(&expected_master, master_origin, active_master_frames)
    );
    assert!(
        master_pcm[active_master_frames * 2..]
            .iter()
            .all(|&sample| sample == 0.0)
    );

    let reuse_taps: Vec<_> = (0..BUSES)
        .map(|_| LockFreeStereoTap::with_frames(1_024))
        .collect();
    let mut replacement = make_sampler(clip.clip, BUSES, VOICES);
    let replacement_ids = bus_ids(&mut replacement, BUSES);
    let replacement_outputs = attach_buses(&replacement_ids, &reuse_taps);
    let mut again = host
        .insert_sampler_with_outputs(replacement, replacement_outputs)
        .expect("reuse reclaimed live storage");
    wait_until_blocking(Duration::from_secs(2), "replacement callback", || {
        again
            .snapshot()
            .is_ok_and(|snapshot| snapshot.processed_blocks() > 0)
    })
    .expect("replacement callback");
    assert_eq!(session_pools.stats().allocated_bytes, steady_allocated);
    assert_eq!(session_pools.stats().peak_allocated_bytes, steady_peak);
    retire(&mut host, &again);
    retire(&mut host, &anchor);
    drop(host);
}

fn run_offline_pool_partition(
    rate: NonZeroU32,
    uneven: bool,
) -> (Vec<Vec<f32>>, Vec<f32>, Vec<bool>) {
    const BUSES: usize = 5;
    const VOICES: usize = 34;
    let clip_pools = pools();
    let clip = stereo_clip(&clip_pools, rate, 128);
    let session_pools = pools();
    let mut host = offline_host(session_pools, rate, 64);
    let mut capture = Capture::default();
    let mut sampler = make_sampler(clip.clip.clone(), BUSES, VOICES);
    let ids = bus_ids(&mut sampler, BUSES);
    let taps: Vec<_> = (0..BUSES)
        .map(|_| LockFreeStereoTap::with_frames(TAP_FRAMES))
        .collect();
    let master = LockFreeStereoTap::with_frames(TAP_FRAMES);
    host.attach_outputs(Tap::Master, attach_group(&master))
        .expect("master");
    let outputs = attach_buses(&ids, &taps);
    let mut control = host
        .insert_sampler_with_outputs(sampler, outputs)
        .expect("attach");
    render_span(&mut host, rate, 0..64, &mut capture);
    let plan = control.snapshot().expect("clock");
    let t0 = plan.interval().start;
    let base = frame_of(t0);
    let t0_u = u64::try_from(base).expect("t0");
    let hosted_buses = control.buses().to_vec();
    let voice_ids = start_many(&mut control, &plan, &hosted_buses, VOICES, t0, 0.015_625);
    let mut extra = control.batch();
    extra
        .start(Start::new(SlotId(0)).with_bus(hosted_buses[4]))
        .expect("extra");
    let extra_seq = extra
        .submit_at(&plan, SessionFrame::new(base + 16))
        .expect("extra at")
        .seq();
    let mut mixed = control.batch();
    mixed.push(Command::Release(voice_ids[0])).expect("release");
    mixed
        .start(Start::new(SlotId(0)).with_bus(hosted_buses[3]))
        .expect("mixed start");
    let mixed_seq = mixed
        .submit_at(&plan, SessionFrame::new(base + 24))
        .expect("mixed at")
        .seq();
    let end = t0_u + 128;
    let mut spans = vec![(0, 64)];
    if uneven {
        let parts = [19_u64, 37, 8, 53, 29, 46];
        let mut cursor = 64;
        let mut step = 0;
        while cursor < end {
            let width = parts[step % parts.len()].min(end - cursor);
            spans.push((cursor, cursor + width));
            render_span(&mut host, rate, cursor..cursor + width, &mut capture);
            cursor += width;
            step += 1;
        }
    } else {
        spans.push((64, end));
        render_span(&mut host, rate, 64..end, &mut capture);
    }
    let mut applied = 0_usize;
    let mut refused = Vec::new();
    let mut flags = Vec::new();
    for receipt in control.receipts() {
        match receipt.outcome() {
            Outcome::Applied { .. } => {
                applied += 1;
                flags.push(true);
            }
            Outcome::Rejected(Rejection::Refused(Refusal::Voices)) => {
                refused.push(receipt.seq());
                flags.push(false);
            }
            other @ Outcome::Rejected(_) => panic!("unexpected receipt: {other:?}"),
        }
    }
    assert_eq!(applied, VOICES);
    assert_eq!(refused, vec![extra_seq, mixed_seq]);
    assert_eq!(
        control.snapshot().expect("clock").processed_blocks(),
        block_count(&spans, 64)
    );
    let frames = usize::try_from(end).expect("frames");
    let notes: Vec<_> = (0..VOICES)
        .map(|index| Note {
            release_at: None,
            gain: 0.015_625,
            start: base,
            release_frames: 0,
            bus: index % BUSES,
        })
        .collect();
    let expected = mix_buses(&notes, &clip, frames, BUSES);
    assert_taps(&taps, &master, &expected, 0, frames, rate);
    let bus_pcm = taps.iter().map(LockFreeStereoTap::pcm).collect();
    let master_pcm = master.pcm();
    retire(&mut host, &control);
    (bus_pcm, master_pcm, flags)
}

#[kithara::test(native)]
fn shared_pool_refuses_start_thirty_five_and_reclaims_bus_storage() {
    for raw in [44_100, 48_000] {
        let rate = hz(raw);
        let (single_buses, single_master, single_flags) = run_offline_pool_partition(rate, false);
        let (uneven_buses, uneven_master, uneven_flags) = run_offline_pool_partition(rate, true);
        assert_eq!(single_buses, uneven_buses);
        assert_eq!(single_master, uneven_master);
        assert_eq!(single_flags, uneven_flags);
        run_pool_case(rate, 5, 34, true);
        run_live_pool_case(rate);
    }
    run_pool_case(hz(48_000), 7, 11, false);
}
