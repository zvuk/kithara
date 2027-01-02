use std::num::{NonZeroU32, NonZeroU128};

use kithara_bufpool::{HasPool, OverallBudget, Pool, PoolConfig, PoolRegion, PoolSlot, VecKey};
use kithara_dsp::StatefulSample;
use kithara_resampler::glide::GlideSample;
use kithara_signal::{AudioChunkInfo, AudioSpec, ChannelLayout, Chunk, I24, Sample, U24};
use kithara_stretch::{
    ElasticConfig, ElasticError, ElasticPrecisionPolicy, ElasticRequest, ElasticSample,
    SampleFormat, StretchKind,
};
use kithara_test_utils::kithara;

use crate::{Pitch, TypedWarpRenderer, WarpConfig, WarpControls, build_varispeed_engine_for};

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

fn stereo_spec() -> AudioSpec {
    let rate = NonZeroU32::new(48_000).expect("rate");
    AudioSpec::new(ChannelLayout::unspecified(2), rate)
}
fn chunk<T: kithara_signal::SampleRepr>(
    pools: &PoolRegion<TypedWarpPools>,
    spec: AudioSpec,
    offset: u64,
    samples: &[Sample<T>],
) -> Chunk<T>
where
    Sample<T>: Send + 'static,
    TypedWarpPools: HasPool<VecKey<Sample<T>, 8>>,
{
    let frames = u32::try_from(samples.len() / usize::from(spec.channels().max(1))).expect("f");
    let mut vec = pools.get::<VecKey<Sample<T>, 8>>();
    vec.try_reserve(samples.len()).expect("res");
    vec.try_extend(samples.iter().copied()).expect("ext");
    let meta = AudioChunkInfo {
        spec,
        frames,
        frame_offset: offset,
        timestamp: spec.duration_for(offset).expect("ts"),
        end_timestamp: spec.duration_for(offset + u64::from(frames)).expect("end"),
        ..AudioChunkInfo::default()
    };
    Chunk::new(meta, vec).expect("chunk")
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
    let (pools, spec, mid) = (typed_pools(), stereo_spec(), frames.len() / 2);
    let cfg = WarpConfig::builder().build();
    let pack = |s: &[[T::Raw; 2]]| -> Vec<Sample<T>> {
        s.iter()
            .flat_map(|p| p.map(|v| Sample::<T>::new(v).expect("s")))
            .collect()
    };
    let mut r =
        TypedWarpRenderer::try_new(&cfg, spec, pools.clone(), ElasticPrecisionPolicy::Exact)
            .expect("r");
    let mid_u64 = u64::try_from(mid).expect("m");
    r.push_page(chunk(&pools, spec, 0, &pack(&frames[..mid])))
        .expect("p0");
    r.push_page(chunk(&pools, spec, mid_u64, &pack(&frames[mid..])))
        .expect("p1");
    assert_eq!(r.window().page_count(), 2);
    let fwd = r.render_frames(frames.len()).expect("identity");
    let expected_range = 0..u64::try_from(frames.len()).expect("len");
    assert_eq!(
        (&*fwd.samples().expect("fwd"), fwd.meta().frame_range()),
        (pack(frames).as_slice(), expected_range.clone())
    );
    let last = u64::try_from(frames.len() - 1).expect("last");
    r.seek(last).expect("seek");
    r.set_speed(-1.0).expect("rev");
    let rev = r.render_frames(frames.len()).expect("rev");
    let rev_frames: Vec<[T::Raw; 2]> = frames.iter().copied().rev().collect();
    let expected_rev = pack(&rev_frames);
    assert_eq!(
        (&*rev.samples().expect("rev"), rev.meta().frame_range()),
        (expected_rev.as_slice(), expected_range)
    );
    assert!(matches!(
        r.render_frames(1),
        Err(ElasticError::SourceHistoryLost { .. })
    ));
    r.seek(last).expect("re-seek");
    let mut combined = Vec::new();
    for n in [mid - 1, frames.len() - (mid - 1)] {
        combined.extend_from_slice(&r.render_frames(n).expect("part").samples().expect("s"));
    }
    assert_eq!(combined, expected_rev);
}

#[kithara::test]
fn typed_identity_and_reverse_across_pages_cover_all_12_builtins() {
    let (e32, e64) = (f32::EPSILON, f64::EPSILON);
    assert_reverse_across_pages::<f32>(&[
        [0.125, -0.125],
        [0.125 + e32, -0.125 - e32],
        [0.25, -0.25],
        [0.25 + e32, -0.25 - e32],
    ]);
    assert_reverse_across_pages::<f64>(&[
        [1.0, -1.0],
        [1.0 + e64, -1.0 - e64],
        [1.0 + 2.0 * e64, -1.0 - 2.0 * e64],
        [1.0 + 3.0 * e64, -1.0 - 3.0 * e64],
    ]);
    macro_rules! ints {
        ($($t:ty => $hi:expr, $lo:expr);+ $(;)?) => {
            $(assert_reverse_across_pages::<$t>(&[
                [$hi - 3, $lo + 3], [$hi - 2, $lo + 2], [$hi - 1, $lo + 1], [$hi, $lo],
            ]);)+
        };
    }
    ints!(i8 => i8::MAX, i8::MIN; u8 => u8::MAX, 1; i16 => i16::MAX, i16::MIN; u16 => u16::MAX, 1;
        I24 => I24::MAX, I24::MIN; U24 => U24::MAX, 1; i32 => i32::MAX, i32::MIN; u32 => u32::MAX, 1;
        i64 => i64::MAX, i64::MIN; u64 => u64::MAX, 1;);
}

#[kithara::test]
fn typed_varispeed_crosses_page_boundary_maps_span_and_rejects_missing_pages() {
    let (pools, spec, base) = (typed_pools(), stereo_spec(), i64::MAX - 1_000);
    let cfg = WarpConfig::builder().build();
    let all: Vec<Sample<i64>> = (0..64)
        .flat_map(|i| {
            let v = base + i * 2;
            [Sample::new(v).expect("l"), Sample::new(-v).expect("r")]
        })
        .collect();
    let mut cont = TypedWarpRenderer::<_, i64>::try_new(
        &cfg,
        spec,
        pools.clone(),
        ElasticPrecisionPolicy::Exact,
    )
    .expect("c");
    cont.push_page(chunk(&pools, spec, 0, &all[..64]))
        .expect("p");
    cont.set_speed(0.5).expect("half");
    assert!(cont.render_frames(80).is_err());
    cont.seek(0).expect("seek 0");
    cont.push_page(chunk(&pools, spec, 32, &all[64..]))
        .expect("p");
    let full = cont.render_frames(80).expect("full");
    let full_slice = full.samples().expect("slice");
    let span = full.meta().source_span.expect("span");
    assert_eq!(
        (
            full_slice[2].get(),
            full_slice[3].get(),
            span.output_frames(),
            span.source_ratio_at(80)
        ),
        (base + 1, -(base + 1), 80, Some((40, NonZeroU128::MIN)))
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
    cont.seek(64).expect("seek eof");
    cont.set_speed(1.0).expect("1.0x");
    assert_eq!(cont.render_frames(1).err(), Some(ElasticError::EmptySource));
    cont.seek(10).expect("seek 10");
    cont.set_speed(-0.5).expect("-0.5x");
    let rev_span = cont
        .render_frames(4)
        .expect("rev")
        .meta()
        .source_span
        .expect("span");
    let two = NonZeroU128::new(2).expect("2");
    assert_eq!(
        (rev_span.source_ratio_at(0), rev_span.source_ratio_at(4)),
        (Some((17, two)), Some((21, two)))
    );
    cont.retire_before(32);
    cont.seek(0).expect("seek 0");
    cont.set_speed(0.5).expect("0.5x");
    assert_eq!(cont.window().page_count(), 1);
    assert!(matches!(
        cont.render_frames(4),
        Err(ElasticError::SourceHistoryLost { .. })
    ));
    let glide_held = WarpConfig::builder()
        .backend(StretchKind::Glide)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .build();
    assert!(matches!(
        TypedWarpRenderer::<_, i64>::try_new(
            &glide_held,
            spec,
            pools.clone(),
            ElasticPrecisionPolicy::Exact
        ),
        Err(ElasticError::EnginePreparation(_))
    ));
    let ecfg = ElasticConfig::builder()
        .backend(StretchKind::default())
        .pools(pools)
        .sample_rate(48_000)
        .channels(2)
        .max_source_frames(64)
        .max_output_frames(64)
        .build()
        .expect("config");
    let mut engine = build_varispeed_engine_for::<Sample<i64>, _>(ecfg).expect("engine");
    let b = engine.capabilities().boundary();
    assert_eq!(
        (b.requested(), b.native_audio(), b.requires_conversion()),
        (SampleFormat::of::<i64>(), SampleFormat::of::<i64>(), false)
    );
    let mut out = vec![Sample::<i64>::silence().expect("s"); 64];
    engine
        .process(
            ElasticRequest::new(32, 32).expect("req"),
            &all[..64],
            &mut out,
        )
        .expect("proc");
    assert_eq!(out, all[..64]);
}

#[cfg(any(
    all(feature = "stretch-signalsmith", not(target_arch = "wasm32")),
    all(feature = "stretch-bungee", not(target_arch = "wasm32"))
))]
#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith; cfg(all(feature = "stretch-signalsmith", not(target_arch = "wasm32"))))]
#[case::bungee(StretchKind::Bungee; cfg(all(feature = "stretch-bungee", not(target_arch = "wasm32"))))]
fn typed_keylock_enforces_boundary_and_seek_latency(#[case] backend: StretchKind) {
    let (pools, spec, block) = (
        typed_pools(),
        stereo_spec(),
        std::num::NonZeroUsize::new(512).expect("block"),
    );
    let held_cfg = WarpConfig::builder()
        .backend(backend)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .source_block_frames(block)
        .build();
    let err = Some(ElasticError::UnsupportedSampleFormat {
        requested: SampleFormat::F64,
        native: SampleFormat::F32,
    });
    let make = |c: &WarpConfig, p| TypedWarpRenderer::<_, f64>::try_new(c, spec, pools.clone(), p);
    assert_eq!(make(&held_cfg, ElasticPrecisionPolicy::Exact).err(), err);

    let vinyl_cfg = WarpConfig::builder()
        .backend(backend)
        .source_block_frames(block)
        .build();
    let mut vinyl = make(&vinyl_cfg, ElasticPrecisionPolicy::Exact).expect("v");
    vinyl.seek(12).expect("seek");
    let before = vinyl.cursor();
    assert_eq!(
        (vinyl.set_pitch(Pitch::HELD).err(), vinyl.cursor()),
        (err, before)
    );
    let mut adapted = make(&held_cfg, ElasticPrecisionPolicy::Adapt).expect("a");
    let caps = adapted.capabilities().expect("caps");
    let b = caps.boundary();
    assert!(
        b.requested() == SampleFormat::F64
            && b.native_audio() == SampleFormat::F32
            && b.is_narrowing()
            && b.conversion_count() == 2
    );
    let (li, lo) = (caps.latency().first(), caps.latency().second());
    let total = (li + lo * 2 + 2048).max(4096);
    let mid = total / 2;
    let sine = |start: usize, count: usize| -> Vec<Sample<f64>> {
        (start..start + count)
            .flat_map(|i| {
                let s = (f64::from(u32::try_from(i).expect("i")) * 0.04).sin() * 0.5;
                [Sample::new(s).expect("l"), Sample::new(-s).expect("r")]
            })
            .collect()
    };
    let put = |r: &mut TypedWarpRenderer<_, f64>, o: usize, s: &[Sample<f64>]| {
        r.push_page(chunk(&pools, spec, u64::try_from(o).expect("o"), s))
            .expect("p");
    };
    put(&mut adapted, 0, &sine(0, mid));
    put(&mut adapted, mid, &sine(mid, total - mid));
    adapted.set_speed(0.5).expect("half");
    adapted.seek(128).expect("seek a");
    let seek_a = adapted.render_frames(128).expect("a");
    assert_eq!(
        seek_a.meta().source_span.expect("s").source_ratio_at(128),
        Some((192, NonZeroU128::MIN))
    );
    adapted.seek(128).expect("seek b");
    assert_eq!(
        &*seek_a.samples().expect("a"),
        &*adapted.render_frames(128).expect("b").samples().expect("b")
    );
    adapted.seek(128).expect("frag");
    let (mut frag, mut last_span) = (Vec::new(), None);
    for n in [1, 3, 17, 107] {
        let c = adapted.render_frames(n).expect("frag");
        frag.extend_from_slice(&c.samples().expect("fs"));
        last_span = c.meta().source_span;
    }
    assert_eq!(frag.as_slice(), &*seek_a.samples().expect("a"));
    assert_eq!(
        last_span.expect("fs").source_ratio_at(107),
        seek_a.meta().source_span.expect("cs").source_ratio_at(128)
    );
    let mut imp = make(&held_cfg, ElasticPrecisionPolicy::Adapt).expect("imp");
    let mut pcm = vec![Sample::<f64>::silence().expect("s"); total * 2];
    (pcm[512], pcm[513]) = (Sample::new(0.9).expect("l"), Sample::new(0.9).expect("r"));
    put(&mut imp, 0, &pcm);
    let out = imp.render_frames(512).expect("out");
    let (max_idx, max_val) = out
        .samples()
        .expect("s")
        .iter()
        .step_by(2)
        .enumerate()
        .max_by(|a, b| a.1.get().abs().total_cmp(&b.1.get().abs()))
        .map(|(i, s)| (i, s.get().abs()))
        .expect("peak");
    assert!(max_val > 0.05 && max_idx.abs_diff(256) <= 128);
    adapted.set_speed(2.0).expect("2x");
    adapted.seek(128).expect("seek 2x");
    let fast_ref = adapted.render_frames(300).expect("2x ref");
    let mut retry = make(&held_cfg, ElasticPrecisionPolicy::Adapt).expect("retry");
    retry.set_speed(2.0).expect("2x");
    let cut = (128 + li + lo * 2 + 600).min(total - 512);
    put(&mut retry, 0, &sine(0, cut));
    retry.seek(128).expect("seek retry");
    assert!(retry.render_frames(300).is_err());
    put(&mut retry, cut, &sine(cut, total - cut));
    let fast_retry = retry.render_frames(300).expect("2x retry");
    assert_eq!(
        (
            &*fast_retry.samples().expect("r"),
            fast_retry.meta().source_span
        ),
        (
            &*fast_ref.samples().expect("f"),
            fast_ref.meta().source_span
        )
    );
    adapted.set_pitch(Pitch::default()).expect("disable");
    let mut tail = vec![Sample::<f64>::silence().expect("s"); 1024];
    let inactive = adapted.flush(&mut tail).expect("inactive");
    assert_eq!((inactive.frames(), inactive.complete()), (0, true));
    adapted.set_pitch(Pitch::HELD).expect("enable");
    adapted.render_frames(128).expect("render");
    assert!((0..32).any(|_| adapted.flush(&mut tail).expect("flush").complete()));
}
