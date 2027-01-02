use std::num::{NonZeroU32, NonZeroU128, NonZeroUsize};

use kithara_bufpool::{HasPool, OverallBudget, Pool, PoolConfig, PoolRegion, PoolSlot, VecKey};
use kithara_dsp::StatefulSample;
use kithara_resampler::glide::GlideSample;
use kithara_signal::{
    AudioChunkInfo, AudioSpec, ChannelLayout, Chunk, I24, Sample, SampleRepr, U24,
};
use kithara_stretch::{
    ElasticConfig, ElasticError, ElasticPrecisionPolicy, ElasticRequest, ElasticSample,
    SampleFormat, StretchKind,
};
use kithara_test_utils::kithara;

#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
use crate::{Pitch, WarpControls};
use crate::{TypedWarpRenderer, WarpConfig, build_varispeed_engine_for};

macro_rules! define_typed_pools {
    ($($name:ident: $ty:ty),+ $(,)?) => {
        #[derive(Pool)]
        struct TypedWarpPools {
            raw: PoolSlot<f32>,
            integer: PoolSlot<VecKey<i128, 8>>,
            double: PoolSlot<VecKey<f64, 8>>,
            positions: PoolSlot<VecKey<(usize, f64), 8>>,
            $($name: PoolSlot<VecKey<Sample<$ty>, 8>>,)+
        }
        fn typed_pools() -> PoolRegion<TypedWarpPools> {
            let c = PoolConfig::builder().max_buffers(128).build();
            TypedWarpPools::builder(OverallBudget(32 * 1024 * 1024))
                .raw(c).integer(c).double(c).positions(c)$(.$name(c))+
                .build().expect("typed warp pool budget")
        }
    };
}

define_typed_pools!(
    f32s: f32, f64s: f64, i8s: i8, u8s: u8, i16s: i16, u16s: u16,
    i24s: I24, u24s: U24, i32s: i32, u32s: u32, i64s: i64, u64s: u64,
);

type Pools = PoolRegion<TypedWarpPools>;

fn stereo_spec() -> AudioSpec {
    AudioSpec::new(
        ChannelLayout::unspecified(2),
        NonZeroU32::new(48_000).expect("rate"),
    )
}

fn default_cfg() -> WarpConfig {
    WarpConfig::builder()
        .source_block_frames(NonZeroUsize::new(512).expect("block"))
        .build()
}

fn make_chunk<T: SampleRepr>(
    pools: &Pools,
    spec: AudioSpec,
    offset: u64,
    samples: &[Sample<T>],
) -> Chunk<T>
where
    Sample<T>: Send + 'static,
    TypedWarpPools: HasPool<VecKey<Sample<T>, 8>>,
{
    let frames =
        u32::try_from(samples.len() / usize::from(spec.channels().max(1))).expect("frames");
    let mut vec = pools.get::<VecKey<Sample<T>, 8>>();
    vec.try_reserve(samples.len()).expect("reserve");
    vec.try_extend(samples.iter().copied()).expect("extend");
    let meta = AudioChunkInfo {
        spec,
        frames,
        frame_offset: offset,
        timestamp: spec.duration_for(offset).expect("ts"),
        end_timestamp: spec.duration_for(offset + u64::from(frames)).expect("end"),
        ..AudioChunkInfo::default()
    };
    Chunk::new(meta, vec).expect("valid chunk")
}

fn new_renderer<T>(
    cfg: &WarpConfig,
    spec: AudioSpec,
    pools: &Pools,
    policy: ElasticPrecisionPolicy,
) -> Result<TypedWarpRenderer<TypedWarpPools, T>, ElasticError>
where
    T: StatefulSample + Send + Sync,
    T::History: Send + Default + 'static,
    T::Storage: Send + Sync,
    T::DefaultPolicy: Send + Sync,
    Sample<T>: GlideSample<Output = VecKey<Sample<T>, 8>> + ElasticSample,
    TypedWarpPools: HasPool<<Sample<T> as GlideSample>::Pool>
        + HasPool<<Sample<T> as GlideSample>::Positions>
        + HasPool<VecKey<Sample<T>, 8>>,
{
    TypedWarpRenderer::try_new(cfg, spec, pools.clone(), policy)
}

fn assert_reverse_across_pages<T>(frames: &[[T::Raw; 2]])
where
    T: StatefulSample + Send + Sync,
    T::History: Send + Default + 'static,
    T::Storage: Send + Sync,
    T::DefaultPolicy: Send + Sync,
    Sample<T>:
        GlideSample<Output = VecKey<Sample<T>, 8>> + ElasticSample + PartialEq + std::fmt::Debug,
    TypedWarpPools: HasPool<<Sample<T> as GlideSample>::Pool>
        + HasPool<<Sample<T> as GlideSample>::Positions>
        + HasPool<VecKey<Sample<T>, 8>>,
{
    let (pools, spec, cfg, mid) = (
        typed_pools(),
        stereo_spec(),
        default_cfg(),
        frames.len() / 2,
    );
    let pack = |s: &[[T::Raw; 2]]| -> Vec<Sample<T>> {
        s.iter()
            .flat_map(|p| p.map(|v| Sample::<T>::new(v).expect("s")))
            .collect()
    };
    let mut r = new_renderer::<T>(&cfg, spec, &pools, ElasticPrecisionPolicy::Exact).expect("r");
    r.push_page(make_chunk(&pools, spec, 0, &pack(&frames[..mid])))
        .expect("p0");
    r.push_page(make_chunk(
        &pools,
        spec,
        u64::try_from(mid).expect("m"),
        &pack(&frames[mid..]),
    ))
    .expect("p1");
    assert_eq!(r.window().page_count(), 2);

    let fwd = r.render_frames(frames.len()).expect("identity");
    assert_eq!(&*fwd.samples().expect("fwd"), &pack(frames));
    let expected_range = 0..u64::try_from(frames.len()).expect("len");
    assert_eq!(fwd.meta().frame_range(), expected_range);

    let last = u64::try_from(frames.len() - 1).expect("last");
    r.seek(last).expect("seek");
    r.set_speed(-1.0).expect("rev");
    let rev = r.render_frames(frames.len()).expect("rev");
    let expected_rev: Vec<Sample<T>> = frames
        .iter()
        .rev()
        .flat_map(|p| p.map(|v| Sample::<T>::new(v).expect("s")))
        .collect();
    assert_eq!(&*rev.samples().expect("rev"), &expected_rev);
    assert_eq!(rev.meta().frame_range(), expected_range);
    assert!(matches!(
        r.render_frames(1),
        Err(ElasticError::SourceHistoryLost { .. })
    ));

    r.seek(last).expect("re-seek");
    let a = r.render_frames(mid - 1).expect("a");
    let b = r.render_frames(frames.len() - (mid - 1)).expect("b");
    let mut combined = Vec::new();
    combined.extend_from_slice(&a.samples().expect("a"));
    combined.extend_from_slice(&b.samples().expect("b"));
    assert_eq!(combined, expected_rev);
}

#[kithara::test]
fn typed_identity_and_reverse_across_pages_cover_all_12_builtins() {
    assert_reverse_across_pages::<f32>(&[
        [0.125, -0.125],
        [0.125 + f32::EPSILON, -0.125 - f32::EPSILON],
        [0.25, -0.25],
        [0.25 + f32::EPSILON, -0.25 - f32::EPSILON],
    ]);
    assert_reverse_across_pages::<f64>(&[
        [1.0, -1.0],
        [1.0 + f64::EPSILON, -1.0 - f64::EPSILON],
        [1.0 + 2.0 * f64::EPSILON, -1.0 - 2.0 * f64::EPSILON],
        [1.0 + 3.0 * f64::EPSILON, -1.0 - 3.0 * f64::EPSILON],
    ]);
    macro_rules! check_ints {
        ($($ty:ty => $hi:expr, $lo:expr);+ $(;)?) => {
            $(assert_reverse_across_pages::<$ty>(&[
                [$hi - 3, $lo + 3], [$hi - 2, $lo + 2], [$hi - 1, $lo + 1], [$hi, $lo],
            ]);)+
        };
    }
    check_ints!(
        i8 => i8::MAX, i8::MIN; u8 => u8::MAX, 1_u8;
        i16 => i16::MAX, i16::MIN; u16 => u16::MAX, 1_u16;
        I24 => I24::MAX, I24::MIN; U24 => U24::MAX, 1_u32;
        i32 => i32::MAX, i32::MIN; u32 => u32::MAX, 1_u32;
        i64 => i64::MAX, i64::MIN; u64 => u64::MAX, 1_u64;
    );
}

fn i64_ramp(base: i64, count: usize) -> Vec<Sample<i64>> {
    (0..count)
        .flat_map(|i| {
            let v = base + i64::try_from(i).expect("i") * 2;
            [Sample::new(v).expect("l"), Sample::new(-v).expect("r")]
        })
        .collect()
}

#[kithara::test]
fn typed_varispeed_crosses_page_boundary_maps_span_and_rejects_missing_pages() {
    let (pools, spec, cfg) = (typed_pools(), stereo_spec(), default_cfg());
    let base = i64::MAX - 1_000;
    let all = i64_ramp(base, 64);
    let mut cont =
        new_renderer::<i64>(&cfg, spec, &pools, ElasticPrecisionPolicy::Exact).expect("c");
    cont.push_page(make_chunk(&pools, spec, 0, &all[..64]))
        .expect("p0");
    cont.set_speed(0.5).expect("half");
    assert!(cont.render_frames(80).is_err());

    cont.seek(0).expect("seek 0");
    cont.push_page(make_chunk(&pools, spec, 32, &all[64..]))
        .expect("p1");
    let full = cont.render_frames(80).expect("full");
    let full_slice = full.samples().expect("slice");
    assert_eq!(
        (full_slice[2].get(), full_slice[3].get()),
        (base + 1, -(base + 1))
    );
    let span = full.meta().source_span.expect("span");
    assert_eq!(
        (span.output_frames(), span.source_ratio_at(80)),
        (80, Some((40, NonZeroU128::MIN)))
    );

    cont.seek(0).expect("re-seek 0");
    let mut combined = Vec::new();
    for n in [25, 30, 25] {
        combined.extend_from_slice(&cont.render_frames(n).expect("part").samples().expect("s"));
    }
    assert_eq!(combined.as_slice(), &*full_slice);

    cont.seek(0).expect("seek 0");
    cont.set_speed(1.5).expect("1.5x");
    cont.set_terminal_source_end(Some(64));
    assert_eq!(cont.render_frames(20).expect("fast").frames().get(), 20);
}

#[kithara::test]
fn typed_varispeed_engine_processes_wide_samples_without_conversion() {
    let config = ElasticConfig::builder()
        .backend(StretchKind::default())
        .pools(typed_pools())
        .sample_rate(48_000)
        .channels(2)
        .max_source_frames(64)
        .max_output_frames(64)
        .build()
        .expect("config");
    let mut engine = build_varispeed_engine_for::<Sample<i64>, _>(config).expect("engine");
    let b = engine.capabilities().boundary();
    assert_eq!(
        (b.requested(), b.native_audio(), b.requires_conversion()),
        (SampleFormat::of::<i64>(), SampleFormat::of::<i64>(), false)
    );
    let src = i64_ramp(i64::MAX - 256, 32);
    let mut out = vec![Sample::<i64>::silence().expect("s"); 64];
    engine
        .process(ElasticRequest::new(32, 32).expect("req"), &src, &mut out)
        .expect("proc");
    assert_eq!(out, src);
}

#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
fn verify_typed_keylock_boundary(backend: StretchKind) {
    let (pools, spec) = (typed_pools(), stereo_spec());
    let held_cfg = WarpConfig::builder()
        .backend(backend)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .source_block_frames(NonZeroUsize::new(512).expect("block"))
        .build();
    let expected_err = Some(ElasticError::UnsupportedSampleFormat {
        requested: SampleFormat::F64,
        native: SampleFormat::F32,
    });
    assert_eq!(
        new_renderer::<f64>(&held_cfg, spec, &pools, ElasticPrecisionPolicy::Exact).err(),
        expected_err
    );

    let vinyl_cfg = WarpConfig::builder()
        .backend(backend)
        .source_block_frames(NonZeroUsize::new(512).expect("block"))
        .build();
    let mut vinyl =
        new_renderer::<f64>(&vinyl_cfg, spec, &pools, ElasticPrecisionPolicy::Exact).expect("v");
    vinyl.seek(12).expect("seek");
    let before = vinyl.cursor();
    assert_eq!(vinyl.set_pitch(Pitch::HELD).err(), expected_err);
    assert_eq!(vinyl.cursor(), before);

    let mut adapted =
        new_renderer::<f64>(&held_cfg, spec, &pools, ElasticPrecisionPolicy::Adapt).expect("a");
    let caps = adapted.capabilities().expect("caps");
    assert_eq!(
        (caps.boundary().requested(), caps.boundary().native_audio()),
        (SampleFormat::F64, SampleFormat::F32)
    );
    assert!(caps.boundary().is_narrowing() && caps.boundary().conversion_count() == 2);

    let total = (caps.latency().first() + caps.latency().second() + 2048).max(4096);
    let mid = total / 2;
    let sine = |start: usize, count: usize| -> Vec<Sample<f64>> {
        (start..start + count)
            .flat_map(|i| {
                let s = (f64::from(u32::try_from(i).expect("i")) * 0.04).sin() * 0.5;
                [
                    Sample::<f64>::new(s).expect("l"),
                    Sample::<f64>::new(-s).expect("r"),
                ]
            })
            .collect()
    };
    adapted
        .push_page(make_chunk(&pools, spec, 0, &sine(0, mid)))
        .expect("p0");
    adapted
        .push_page(make_chunk(
            &pools,
            spec,
            u64::try_from(mid).expect("mid"),
            &sine(mid, total - mid),
        ))
        .expect("p1");
    adapted.set_speed(0.5).expect("half");

    let first = adapted.render_frames(256).expect("first");
    assert_eq!(
        first.meta().source_span.expect("span").source_ratio_at(256),
        Some((128, NonZeroU128::MIN))
    );

    adapted.seek(128).expect("seek a");
    let seek_a = adapted.render_frames(128).expect("a");
    adapted.seek(128).expect("seek b");
    let seek_b = adapted.render_frames(128).expect("b");
    assert_eq!(
        &*seek_a.samples().expect("a"),
        &*seek_b.samples().expect("b")
    );
    adapted.seek(128).expect("frag");
    let (fa, fb) = (
        adapted.render_frames(64).expect("fa"),
        adapted.render_frames(64).expect("fb"),
    );
    assert_eq!(
        fb.meta().source_span.expect("fs").source_ratio_at(64),
        seek_a.meta().source_span.expect("cs").source_ratio_at(128)
    );
    assert_eq!(fa.frames().get() + fb.frames().get(), 128);

    let mut imp =
        new_renderer::<f64>(&held_cfg, spec, &pools, ElasticPrecisionPolicy::Adapt).expect("imp");
    let mut pcm = vec![Sample::<f64>::silence().expect("s"); total * 2];
    let peak = 256_usize;
    pcm[peak * 2] = Sample::new(0.9).expect("l");
    pcm[peak * 2 + 1] = Sample::new(0.9).expect("r");
    imp.push_page(make_chunk(&pools, spec, 0, &pcm))
        .expect("imp page");
    let out = imp.render_frames(512).expect("imp out");
    let (max_idx, max_val) = out
        .samples()
        .expect("s")
        .iter()
        .step_by(2)
        .enumerate()
        .fold((0, 0.0), |(bi, bv), (i, s)| {
            let v = s.get().abs();
            if v > bv { (i, v) } else { (bi, bv) }
        });
    assert!(max_val > 0.05 && max_idx.abs_diff(peak) <= 128);

    adapted.set_pitch(Pitch::default()).expect("disable");
    let mut tail = vec![Sample::<f64>::silence().expect("s"); 1024];
    let inactive = adapted.flush(&mut tail).expect("inactive");
    assert_eq!((inactive.frames(), inactive.complete()), (0, true));

    adapted.set_pitch(Pitch::HELD).expect("enable");
    adapted.render_frames(128).expect("render");
    assert!((0..32).any(|_| adapted.flush(&mut tail).expect("flush").complete()));
}

#[cfg(feature = "stretch-signalsmith")]
#[kithara::test]
fn typed_keylock_signalsmith_enforces_boundary_and_seek_latency() {
    verify_typed_keylock_boundary(StretchKind::Signalsmith);
}

#[cfg(feature = "stretch-bungee")]
#[kithara::test]
fn typed_keylock_bungee_enforces_boundary_and_seek_latency() {
    verify_typed_keylock_boundary(StretchKind::Bungee);
}
