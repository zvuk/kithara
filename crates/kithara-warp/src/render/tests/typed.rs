use std::num::{NonZeroU32, NonZeroUsize};

use kithara_bufpool::{HasPool, OverallBudget, Pool, PoolConfig, PoolRegion, PoolSlot, VecKey};
use kithara_dsp::StatefulSample;
use kithara_resampler::glide::GlideSample;
use kithara_signal::{
    AudioChunkInfo, AudioSpec, ChannelLayout, Chunk, I24, Sample, SampleRepr, U24,
};
#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
use kithara_stretch::ElasticError;
use kithara_stretch::{
    ElasticConfig, ElasticPrecisionPolicy, ElasticRequest, ElasticSample, SampleFormat, StretchKind,
};
use kithara_test_utils::kithara;

#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
use crate::{Pitch, WarpControls};
use crate::{TypedWarpRenderer, WarpConfig, build_varispeed_engine_for};

#[derive(Pool)]
struct TypedWarpPools {
    raw: PoolSlot<f32>,
    integer: PoolSlot<VecKey<i128, 8>>,
    double: PoolSlot<VecKey<f64, 8>>,
    positions: PoolSlot<VecKey<(usize, f64), 8>>,
    f32s: PoolSlot<VecKey<Sample<f32>, 8>>,
    f64s: PoolSlot<VecKey<Sample<f64>, 8>>,
    i8s: PoolSlot<VecKey<Sample<i8>, 8>>,
    u8s: PoolSlot<VecKey<Sample<u8>, 8>>,
    i16s: PoolSlot<VecKey<Sample<i16>, 8>>,
    u16s: PoolSlot<VecKey<Sample<u16>, 8>>,
    i24s: PoolSlot<VecKey<Sample<I24>, 8>>,
    u24s: PoolSlot<VecKey<Sample<U24>, 8>>,
    i32s: PoolSlot<VecKey<Sample<i32>, 8>>,
    u32s: PoolSlot<VecKey<Sample<u32>, 8>>,
    i64s: PoolSlot<VecKey<Sample<i64>, 8>>,
    u64s: PoolSlot<VecKey<Sample<u64>, 8>>,
}

fn typed_pools() -> PoolRegion<TypedWarpPools> {
    let config = PoolConfig::builder().max_buffers(128).build();
    TypedWarpPools::builder(OverallBudget(32 * 1024 * 1024))
        .raw(config)
        .integer(config)
        .double(config)
        .positions(config)
        .f32s(config)
        .f64s(config)
        .i8s(config)
        .u8s(config)
        .i16s(config)
        .u16s(config)
        .i24s(config)
        .u24s(config)
        .i32s(config)
        .u32s(config)
        .i64s(config)
        .u64s(config)
        .build()
        .expect("typed warp pool budget")
}

fn stereo_spec() -> AudioSpec {
    AudioSpec::new(
        ChannelLayout::unspecified(2),
        NonZeroU32::new(48_000).expect("non-zero sample rate"),
    )
}

fn make_chunk<T: SampleRepr>(
    pools: &PoolRegion<TypedWarpPools>,
    spec: AudioSpec,
    frame_offset: u64,
    samples: &[Sample<T>],
) -> Chunk<T>
where
    TypedWarpPools: HasPool<VecKey<Sample<T>, 8>>,
{
    let channels = usize::from(spec.channels().max(1));
    let frames = u32::try_from(samples.len() / channels).expect("chunk frame count");
    let mut vec = pools.get::<VecKey<Sample<T>, 8>>();
    vec.try_reserve(samples.len()).expect("reserve chunk");
    vec.try_extend(samples.iter().copied())
        .expect("extend chunk");
    let timestamp = spec.duration_for(frame_offset).expect("timestamp");
    let end_timestamp = spec
        .duration_for(frame_offset + u64::from(frames))
        .expect("end timestamp");
    let meta = AudioChunkInfo {
        spec,
        frames,
        frame_offset,
        timestamp,
        end_timestamp,
        ..AudioChunkInfo::default()
    };
    Chunk::new(meta, vec).expect("valid typed chunk")
}

fn default_warp_config() -> WarpConfig {
    WarpConfig::builder()
        .source_block_frames(NonZeroUsize::new(512).expect("non-zero block"))
        .build()
}

fn assert_reverse_across_pages<T>(frames: &[[T::Raw; 2]])
where
    T: StatefulSample + Send + Sync,
    T::History: Send + Default + 'static,
    T::Storage: Send + Sync,
    Sample<T>:
        GlideSample<Output = VecKey<Sample<T>, 8>> + ElasticSample + PartialEq + std::fmt::Debug,
    TypedWarpPools: HasPool<<Sample<T> as GlideSample>::Pool>
        + HasPool<<Sample<T> as GlideSample>::Positions>
        + HasPool<VecKey<Sample<T>, 8>>,
{
    let pools = typed_pools();
    let spec = stereo_spec();
    let config = default_warp_config();
    let mid = frames.len() / 2;

    let page0_samples: Vec<Sample<T>> = frames[..mid]
        .iter()
        .flat_map(|pair| pair.map(|raw| Sample::<T>::new(raw).expect("valid sample")))
        .collect();
    let page1_samples: Vec<Sample<T>> = frames[mid..]
        .iter()
        .flat_map(|pair| pair.map(|raw| Sample::<T>::new(raw).expect("valid sample")))
        .collect();

    let mut renderer = TypedWarpRenderer::<TypedWarpPools, T>::try_new(
        &config,
        spec,
        pools.clone(),
        ElasticPrecisionPolicy::Exact,
    )
    .expect("typed renderer");
    renderer
        .push_page(make_chunk(&pools, spec, 0, &page0_samples))
        .expect("page 0");
    renderer
        .push_page(make_chunk(
            &pools,
            spec,
            u64::try_from(mid).expect("mid offset"),
            &page1_samples,
        ))
        .expect("page 1");
    assert_eq!(renderer.window().page_count(), 2);

    // Identity forward across the page boundary preserves exact sample codes and channel order.
    let forward = renderer
        .render_frames(frames.len())
        .expect("identity forward");
    let expected_forward: Vec<Sample<T>> = frames
        .iter()
        .flat_map(|pair| pair.map(|raw| Sample::<T>::new(raw).expect("valid sample")))
        .collect();
    assert_eq!(
        &*forward.samples().expect("forward slice"),
        &expected_forward
    );

    // Integral reverse across the page boundary preserves channel grouping [L, R] and low bits.
    let last_frame = u64::try_from(frames.len() - 1).expect("last frame");
    renderer.seek(last_frame).expect("seek to end");
    renderer.set_speed(-1.0).expect("reverse speed");
    let reversed_whole = renderer
        .render_frames(frames.len())
        .expect("reverse across pages");
    let expected_reverse: Vec<Sample<T>> = frames
        .iter()
        .rev()
        .flat_map(|pair| pair.map(|raw| Sample::<T>::new(raw).expect("valid sample")))
        .collect();
    assert_eq!(
        &*reversed_whole.samples().expect("reverse slice"),
        &expected_reverse
    );

    // Partitioned reverse across the page boundary matches contiguous reverse bit-for-bit.
    renderer.seek(last_frame).expect("re-seek to end");
    let part_a = renderer.render_frames(mid - 1).expect("reverse part a");
    let part_b = renderer
        .render_frames(frames.len() - (mid - 1))
        .expect("reverse part b");
    let mut combined = Vec::new();
    combined.extend_from_slice(&part_a.samples().expect("part a"));
    combined.extend_from_slice(&part_b.samples().expect("part b"));
    assert_eq!(combined, expected_reverse);
}

#[kithara::test]
fn typed_identity_and_reverse_across_pages_preserve_low_bits_and_channel_order() {
    assert_reverse_across_pages::<f64>(&[
        [1.0, -1.0],
        [1.0 + f64::EPSILON, -1.0 - f64::EPSILON],
        [1.0 + 2.0 * f64::EPSILON, -1.0 - 2.0 * f64::EPSILON],
        [1.0 + 3.0 * f64::EPSILON, -1.0 - 3.0 * f64::EPSILON],
        [1.0 + 4.0 * f64::EPSILON, -1.0 - 4.0 * f64::EPSILON],
        [1.0 + 5.0 * f64::EPSILON, -1.0 - 5.0 * f64::EPSILON],
    ]);
    assert_reverse_across_pages::<i64>(&[
        [i64::MAX - 5, i64::MIN + 5],
        [i64::MAX - 4, i64::MIN + 4],
        [i64::MAX - 3, i64::MIN + 3],
        [i64::MAX - 2, i64::MIN + 2],
        [i64::MAX - 1, i64::MIN + 1],
        [i64::MAX, i64::MIN],
    ]);
    assert_reverse_across_pages::<u64>(&[
        [u64::MAX - 5, 1],
        [u64::MAX - 4, 2],
        [u64::MAX - 3, 3],
        [u64::MAX - 2, 4],
        [u64::MAX - 1, 5],
        [u64::MAX, 6],
    ]);
    assert_reverse_across_pages::<i32>(&[
        [i32::MAX - 5, i32::MIN + 5],
        [i32::MAX - 4, i32::MIN + 4],
        [i32::MAX - 3, i32::MIN + 3],
        [i32::MAX - 2, i32::MIN + 2],
        [i32::MAX - 1, i32::MIN + 1],
        [i32::MAX, i32::MIN],
    ]);
    assert_reverse_across_pages::<I24>(&[
        [I24::MAX - 5, I24::MIN + 5],
        [I24::MAX - 4, I24::MIN + 4],
        [I24::MAX - 3, I24::MIN + 3],
        [I24::MAX - 2, I24::MIN + 2],
        [I24::MAX - 1, I24::MIN + 1],
        [I24::MAX, I24::MIN],
    ]);
    assert_reverse_across_pages::<U24>(&[
        [U24::MAX - 5, 1],
        [U24::MAX - 4, 2],
        [U24::MAX - 3, 3],
        [U24::MAX - 2, 4],
        [U24::MAX - 1, 5],
        [U24::MAX, 6],
    ]);
    assert_reverse_across_pages::<i16>(&[
        [32_760, -32_760],
        [32_761, -32_761],
        [32_762, -32_762],
        [32_763, -32_763],
        [32_764, -32_764],
        [32_765, -32_765],
    ]);
    assert_reverse_across_pages::<u8>(&[
        [200, 10],
        [201, 11],
        [202, 12],
        [203, 13],
        [204, 14],
        [205, 15],
    ]);
}

#[kithara::test]
fn typed_varispeed_working_interpolation_discriminates_low_bits_and_matches_partitioning() {
    let pools = typed_pools();
    let spec = stereo_spec();
    let config = default_warp_config();

    // Ramp in i64 with step +2 per frame near i64::MAX (impossible to distinguish in f32).
    let base = i64::MAX - 1_000;
    let total_frames = 64_usize;
    let all_samples: Vec<Sample<i64>> = (0..total_frames)
        .flat_map(|i| {
            let offset = i64::try_from(i).expect("index") * 2;
            [
                Sample::<i64>::new(base + offset).expect("left"),
                Sample::<i64>::new(-(base + offset)).expect("right"),
            ]
        })
        .collect();

    let mut contiguous = TypedWarpRenderer::<TypedWarpPools, i64>::try_new(
        &config,
        spec,
        pools.clone(),
        ElasticPrecisionPolicy::Exact,
    )
    .expect("contiguous renderer");
    contiguous
        .push_page(make_chunk(&pools, spec, 0, &all_samples[..32 * 2]))
        .expect("page 0");
    contiguous
        .push_page(make_chunk(&pools, spec, 32, &all_samples[32 * 2..]))
        .expect("page 1");
    contiguous.set_speed(0.5).expect("half speed");
    let full = contiguous.render_frames(40).expect("contiguous render");
    let full_slice = full.samples().expect("full slice");
    // Frame 1 is at source position 0.5 -> exact midpoint between base and base + 2 is base + 1.
    assert_eq!(full_slice[2].get(), base + 1);
    assert_eq!(full_slice[3].get(), -(base + 1));

    // Partitioned render across the page boundary produces identical samples.
    let mut partitioned = TypedWarpRenderer::<TypedWarpPools, i64>::try_new(
        &config,
        spec,
        pools.clone(),
        ElasticPrecisionPolicy::Exact,
    )
    .expect("partitioned renderer");
    partitioned
        .push_page(make_chunk(&pools, spec, 0, &all_samples[..32 * 2]))
        .expect("page 0");
    partitioned
        .push_page(make_chunk(&pools, spec, 32, &all_samples[32 * 2..]))
        .expect("page 1");
    partitioned.set_speed(0.5).expect("half speed");
    let mut combined = Vec::new();
    for part in [13, 14, 13] {
        let chunk = partitioned.render_frames(part).expect("part render");
        combined.extend_from_slice(&chunk.samples().expect("part slice"));
    }
    assert_eq!(combined.as_slice(), &*full_slice);

    // Downsampling (speed > 1.0) works across page boundaries without float staging.
    contiguous.seek(0).expect("seek 0");
    contiguous.set_speed(1.5).expect("1.5x speed");
    let fast = contiguous.render_frames(20).expect("downsampled render");
    assert_eq!(fast.frames().get(), 20);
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
        .expect("valid elastic config");
    let mut engine =
        build_varispeed_engine_for::<Sample<i64>, _>(config).expect("typed varispeed engine");
    let boundary = engine.capabilities().boundary();
    assert_eq!(boundary.requested(), SampleFormat::of::<i64>());
    assert_eq!(boundary.native_audio(), SampleFormat::of::<i64>());
    assert!(!boundary.requires_conversion());

    let base = i64::MAX - 256;
    let source: Vec<Sample<i64>> = (0..32)
        .flat_map(|i| {
            let v = base + i64::try_from(i).expect("idx") * 2;
            [
                Sample::<i64>::new(v).expect("l"),
                Sample::<i64>::new(-v).expect("r"),
            ]
        })
        .collect();
    let silence = Sample::<i64>::silence().expect("silence");
    let mut output = vec![silence; 32 * 2];
    engine
        .process(
            ElasticRequest::new(32, 32).expect("unity"),
            &source,
            &mut output,
        )
        .expect("unity varispeed");
    assert_eq!(output, source);
}

#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
fn verify_typed_keylock_boundary(backend: StretchKind) {
    let pools = typed_pools();
    let spec = stereo_spec();
    let held_config = WarpConfig::builder()
        .backend(backend)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .source_block_frames(NonZeroUsize::new(512).expect("block"))
        .build();

    // Exact mode rejects f64 on f32-only external engines before activation.
    let err = TypedWarpRenderer::<TypedWarpPools, f64>::try_new(
        &held_config,
        spec,
        pools.clone(),
        ElasticPrecisionPolicy::Exact,
    )
    .err();
    assert_eq!(
        err,
        Some(ElasticError::UnsupportedSampleFormat {
            requested: SampleFormat::F64,
            native: SampleFormat::F32,
        })
    );

    // Activating keylock mid-stream in exact mode rejects without advancing the cursor.
    let vinyl_config = WarpConfig::builder()
        .backend(backend)
        .source_block_frames(NonZeroUsize::new(512).expect("block"))
        .build();
    let mut vinyl = TypedWarpRenderer::<TypedWarpPools, f64>::try_new(
        &vinyl_config,
        spec,
        pools.clone(),
        ElasticPrecisionPolicy::Exact,
    )
    .expect("vinyl f64 renderer");
    vinyl.seek(12).expect("seek 12");
    let before_cursor = vinyl.cursor();
    assert_eq!(
        vinyl.set_pitch(Pitch::HELD),
        Err(ElasticError::UnsupportedSampleFormat {
            requested: SampleFormat::F64,
            native: SampleFormat::F32,
        })
    );
    assert_eq!(vinyl.cursor(), before_cursor);

    // Adapted mode reports narrowing, compensates latency once, supports seek and flush.
    let mut adapted = TypedWarpRenderer::<TypedWarpPools, f64>::try_new(
        &held_config,
        spec,
        pools.clone(),
        ElasticPrecisionPolicy::Adapt,
    )
    .expect("adapted f64 keylock renderer");
    let caps = adapted.capabilities().expect("active elastic capabilities");
    assert_eq!(caps.boundary().requested(), SampleFormat::F64);
    assert_eq!(caps.boundary().native_audio(), SampleFormat::F32);
    assert!(caps.boundary().is_narrowing());
    assert_eq!(caps.boundary().conversion_count(), 2);

    let total_frames = (caps.latency().first() + caps.latency().second() + 1024).max(2048);
    let page_frames = total_frames / 2;
    let make_sine = |start: usize, count: usize| -> Vec<Sample<f64>> {
        (start..start + count)
            .flat_map(|i| {
                let phase = f64::from(u32::try_from(i).expect("idx")) * 0.04;
                let s = phase.sin() * 0.5;
                [
                    Sample::<f64>::new(s).expect("l"),
                    Sample::<f64>::new(-s).expect("r"),
                ]
            })
            .collect()
    };
    adapted
        .push_page(make_chunk(&pools, spec, 0, &make_sine(0, page_frames)))
        .expect("page 0");
    adapted
        .push_page(make_chunk(
            &pools,
            spec,
            u64::try_from(page_frames).expect("offset"),
            &make_sine(page_frames, total_frames - page_frames),
        ))
        .expect("page 1");

    let first = adapted
        .render_frames(256)
        .expect("first adapted keylock block");
    assert_eq!(first.frames().get(), 256);

    // Seek resets priming and renders cleanly from the new cue.
    adapted.seek(128).expect("seek 128");
    let after_seek = adapted
        .render_frames(256)
        .expect("post-seek adapted keylock block");
    assert_eq!(after_seek.frames().get(), 256);

    let silence = Sample::<f64>::silence().expect("silence");
    let mut tail = vec![silence; 512 * 2];
    let mut complete = false;
    for _ in 0..32 {
        let step = adapted.flush(&mut tail).expect("adapted flush");
        if step.complete() {
            complete = true;
            break;
        }
    }
    assert!(complete);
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
