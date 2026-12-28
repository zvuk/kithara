mod support;

use std::{
    array,
    num::{NonZeroU32, NonZeroU64},
};

use kithara_bufpool::{PoolRegion, PooledVec, VecKey};
use kithara_platform::time::Duration;
use kithara_sample::{
    Bounded, I24, RatioBound, RawLayoutRepr, Sample, SampleRepr, SampleSlice, SampleSliceMut, U24,
};
use kithara_signal::{
    AudioChunkInfo, AudioSpec, ChannelLayout, Chunk, FrameCount, Interleaved, Planar, SignalError,
    SourceSpan,
};
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;
use support::pools::{TypedPools, typed_pools};

const RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("nonzero sample rate");
const BUDGET: usize = 64 * 1024;

fn stereo() -> AudioSpec {
    AudioSpec::stereo(RATE)
}

fn admitted<T: SampleRepr>(raw: T::Raw) -> Sample<T> {
    Sample::new(raw).expect("admitted sample")
}

fn raws<T: SampleRepr>(samples: &[Sample<T>]) -> Vec<T::Raw> {
    samples.iter().copied().map(Sample::get).collect()
}

fn pooled<T: RawLayoutRepr>(
    pools: &PoolRegion<TypedPools<T, T::DefaultPolicy, 8>>,
    values: &[T::Raw],
) -> PooledVec<Sample<T>, 8>
where
    Sample<T>: Send,
{
    let mut samples = pools.get::<VecKey<Sample<T>, 8>>();
    for &raw in values {
        samples.try_push(admitted::<T>(raw)).expect("push sample");
    }
    samples
}

fn info(spec: AudioSpec, frames: u32, offset: u64) -> AudioChunkInfo {
    AudioChunkInfo {
        spec,
        frames,
        frame_offset: offset,
        timestamp: spec.duration_for(offset).expect("timestamp"),
        end_timestamp: spec
            .duration_for(offset + u64::from(frames))
            .expect("end timestamp"),
        ..AudioChunkInfo::default()
    }
}

fn write_planar<T: SampleRepr>(planar: &mut Planar<T>, values: &[T::Raw])
where
    Sample<T>: Send,
{
    let channels = usize::from(planar.spec().channels());
    for channel in 0..channels {
        let dst = planar.channel_mut(channel).expect("channel");
        for (frame, slot) in dst.iter_mut().enumerate() {
            *slot = admitted::<T>(values[frame * channels + channel]);
        }
    }
}

fn silence_raw<T: SampleRepr>() -> T::Raw {
    Sample::<T>::silence().expect("silence").get()
}

fn keep_codes<T>(values: &[T::Raw; 8], equilibrium: T::Raw)
where
    T: RawLayoutRepr,
    T::Raw: PartialEq,
    Sample<T>: Send,
{
    let spec = stereo();
    let pools = typed_pools::<T, T::DefaultPolicy, 8>(BUDGET);
    let mut chunk = Chunk::<T>::new(info(spec, 4, 10), pooled(&pools, values)).expect("chunk");
    assert_eq!(raws(&chunk.samples().expect("samples")), values);
    assert_eq!((chunk.frames(), chunk.spec()), (FrameCount::new(4), spec));
    let view = chunk.view().expect("view").range(1..3).expect("range");
    assert_eq!(raws(&view.samples()), &values[2..6]);
    assert!(matches!(
        chunk.view().expect("view").range(1..5),
        Err(SignalError::FrameRange { .. })
    ));
    let (start, end) = (3, 1);
    assert!(matches!(
        chunk.view().expect("view").range(start..end),
        Err(SignalError::FrameRange { .. })
    ));
    let ptr = chunk.samples().expect("samples").as_ptr();
    chunk.trim_start(FrameCount::new(1)).expect("trim");
    assert_eq!(chunk.samples().expect("tail").as_ptr(), ptr.wrapping_add(2));
    assert_eq!(raws(&chunk.samples().expect("tail")), &values[2..]);
    assert_eq!((chunk.meta().frame_offset, chunk.meta().frames), (11, 3));
    let raw_view = Interleaved::<T>::try_from_raw(values, spec, FrameCount::new(4)).expect("raw");
    assert_eq!(
        raws(&raw_view.range(1..3).expect("raw range").samples()),
        &values[2..6]
    );
    assert!(matches!(
        raw_view.range(0..5),
        Err(SignalError::FrameRange { .. })
    ));
    let meta = chunk.meta();
    let data = raws(&chunk.samples().expect("samples"));
    assert!(matches!(
        chunk.trim_start(FrameCount::new(usize::MAX)),
        Err(SignalError::FrameRange {
            start: 0,
            end: usize::MAX,
            frames: 3,
        })
    ));
    assert_eq!(chunk.meta(), meta);
    assert_eq!(raws(&chunk.samples().expect("samples")), data);
    assert!(matches!(
        chunk.view().expect("view").range(0..4),
        Err(SignalError::FrameRange { .. })
    ));
    assert!(Interleaved::<T>::try_from_raw(values, spec, FrameCount::new(5)).is_err());
    check_frame_alignment::<T>(&pools, values);
    check_planar::<T>(&pools, values, equilibrium);
    check_mapping::<T>(&pools, values);
}

fn check_frame_alignment<T: RawLayoutRepr>(
    pools: &PoolRegion<TypedPools<T, T::DefaultPolicy, 8>>,
    values: &[T::Raw; 8],
) where
    Sample<T>: Send,
    T::Raw: PartialEq,
{
    let spec = AudioSpec::new(ChannelLayout::unspecified(3), RATE);
    let frames = FrameCount::new(2);
    let raw = &values[1..7];
    let view = Interleaved::<T>::try_from_raw(raw, spec, frames).expect("two frames");
    let first = view.samples().as_ptr();
    assert_eq!(first.cast::<T::Raw>(), raw.as_ptr());
    let last = view.range(1..2).expect("last frame");
    assert_eq!(last.samples().as_ptr(), first.wrapping_add(3));
    assert_eq!(last.samples().as_raw().as_ptr(), values[4..].as_ptr());
    assert_eq!(last.samples().as_raw(), &values[4..7]);
    assert!(last.range(1..1).expect("empty end").samples().is_empty());
    assert!(matches!(
        last.range(0..2),
        Err(SignalError::FrameRange { frames: 1, .. })
    ));

    let meta = info(spec, 2, 9);
    for partial in [&values[1..6], &values[1..8]] {
        for error in [
            Interleaved::<T>::try_from_raw(partial, spec, frames).err(),
            Chunk::<T>::new(meta, pooled(pools, partial)).err(),
        ] {
            assert!(matches!(
                error,
                Some(SignalError::Shape {
                    expected_samples: 6,
                    actual_samples,
                }) if actual_samples == partial.len()
            ));
        }
    }

    let mut chunk = Chunk::<T>::new(meta, pooled(pools, raw)).expect("three channels");
    let base = chunk.samples().expect("samples").as_ptr();
    chunk.trim_start(FrameCount::new(0)).expect("zero trim");
    assert_eq!(chunk.meta(), meta);
    assert_eq!(chunk.samples().expect("unchanged").as_ptr(), base);
    chunk.trim_start(FrameCount::new(1)).expect("one frame");
    let tail = chunk.view().expect("tail");
    assert_eq!(tail.samples().as_ptr(), base.wrapping_add(3));
    assert_eq!(tail.samples().as_raw(), last.samples().as_raw());
    assert_eq!(chunk.meta().frame_range(), 10..11);
}

fn check_planar<T: RawLayoutRepr>(
    pools: &PoolRegion<TypedPools<T, T::DefaultPolicy, 8>>,
    values: &[T::Raw; 8],
    equilibrium: T::Raw,
) where
    Sample<T>: Send,
    T::Raw: PartialEq,
{
    let mut planar = Planar::<T>::new(pools, stereo(), FrameCount::new(4)).expect("planar");
    write_planar(&mut planar, values);
    assert_eq!(planar.as_samples().len(), planar.stride().get() * 2);
    let ranged = planar.view().range(1..3).expect("planar range");
    assert_eq!(
        raws(ranged.channel(0).expect("left")),
        [values[2], values[4]]
    );
    assert_eq!(
        raws(ranged.channel(1).expect("right")),
        [values[3], values[5]]
    );
    assert!(matches!(
        planar.view().range(0..5),
        Err(SignalError::FrameRange { .. })
    ));
    planar
        .resize_frames(FrameCount::new(6))
        .expect("stride growth");
    for channel in 0..2 {
        let data = raws(planar.channel(channel).expect("channel"));
        assert_eq!(
            &data[..4],
            &[
                values[channel],
                values[2 + channel],
                values[4 + channel],
                values[6 + channel],
            ]
        );
        assert_eq!(&data[4..], &[equilibrium, equilibrium]);
    }
    let ptr = planar.channel(0).expect("left").as_ptr();
    planar
        .truncate_front(FrameCount::new(1))
        .expect("front range");
    assert_eq!(
        planar.channel(0).expect("left").as_ptr(),
        ptr.wrapping_add(1)
    );
    planar
        .extend_frames(FrameCount::new(1))
        .expect("append silence");
    assert_eq!(planar.channel(0).expect("left")[0].get(), values[2]);
    assert_eq!(planar.channel(1).expect("right")[5].get(), equilibrium);
    let stride = planar.stride();
    planar.clear();
    planar
        .extend_frames(FrameCount::new(6))
        .expect("reuse stride");
    assert_eq!(planar.stride(), stride);
    for channel in 0..2 {
        assert_eq!(
            raws(planar.channel(channel).expect("channel")),
            [equilibrium; 6]
        );
    }
    let before = (
        planar.spec(),
        planar.frames(),
        planar.stride(),
        pools.stats(),
    );
    let data = raws(planar.as_samples());
    assert!(matches!(
        planar.resize_frames(FrameCount::new(BUDGET + 1)),
        Err(SignalError::PoolCapacity { .. })
    ));
    assert_eq!(raws(planar.as_samples()), data);
    assert_eq!(
        (
            planar.spec(),
            planar.frames(),
            planar.stride(),
            pools.stats()
        ),
        before
    );
    assert!(matches!(
        planar.view().range(0..7),
        Err(SignalError::FrameRange { .. })
    ));
    let (start, end) = (6, 1);
    assert!(matches!(
        planar.view().range(start..end),
        Err(SignalError::FrameRange { .. })
    ));
}

fn check_mapping<T: RawLayoutRepr>(
    pools: &PoolRegion<TypedPools<T, T::DefaultPolicy, 8>>,
    values: &[T::Raw; 8],
) where
    Sample<T>: Send,
    T::Raw: PartialEq,
{
    let spec = stereo();
    let span = SourceSpan::new(13, 20, spec.sample_rate, 4)
        .expect("nonidentity mapping")
        .with_mapping_revision(NonZeroU64::new(13));
    let mapped_meta = AudioChunkInfo {
        spec,
        frames: 4,
        frame_offset: 10,
        lane_frame: 99,
        timestamp: span.position_at(0).expect("start"),
        end_timestamp: span.position_at(4).expect("end"),
        source_span: Some(span),
        mapping_revision: span.mapping_revision(),
        ..AudioChunkInfo::default()
    };
    let mut mapped = Chunk::<T>::new(mapped_meta, pooled(pools, values)).expect("mapped PCM");
    mapped.trim_start(FrameCount::new(1)).expect("first trim");
    mapped.trim_start(FrameCount::new(1)).expect("second trim");
    assert_eq!(
        raws(&mapped.samples().expect("mapped samples")),
        &values[4..]
    );
    assert_eq!(
        (mapped.meta().frame_offset, mapped.meta().lane_frame),
        (12, 101)
    );
    assert_eq!(
        mapped.meta().timestamp,
        span.position_at(2).expect("trimmed start")
    );
    assert_eq!(mapped.meta().end_timestamp, mapped_meta.end_timestamp);
    assert_eq!(mapped.meta().source_span, span.for_output_range(2..4));
    mapped.trim_start(FrameCount::new(2)).expect("trim to end");
    assert!(mapped.samples().expect("empty tail").is_empty());
    assert_eq!(mapped.meta().timestamp, mapped_meta.end_timestamp);
    assert_eq!(mapped.meta().source_span, span.for_output_range(4..4));
    assert_eq!(mapped.meta().mapping_revision, span.mapping_revision());
    let orphan = AudioChunkInfo {
        mapping_revision: span.mapping_revision(),
        ..info(spec, 4, 10)
    };
    assert!(matches!(
        Chunk::<T>::new(orphan, pooled(pools, values)),
        Err(SignalError::ChunkMetadata)
    ));
}

#[kithara::test]
fn twelve_formats_keep_exact_codes_across_trim_and_views() {
    keep_codes::<f32>(&[0.25, -0.5, 0.75, -1.0, 1.25, -1.5, 0.125, -0.0625], 0.0);
    keep_codes::<f64>(
        &array::from_fn(|i| {
            f64::from_bits(1.0_f64.to_bits() + u64::try_from(i).expect("fixture index"))
        }),
        0.0,
    );
    keep_codes::<i8>(&[1, -2, 3, -4, 5, -6, 7, -8], 0);
    keep_codes::<u8>(&[1, 2, 3, 4, 200, 201, 202, 203], 128);
    keep_codes::<i16>(&[100, -200, 300, -400, 500, -600, 700, -800], 0);
    keep_codes::<u16>(&[1, 2, 3, 4, 40_000, 40_001, 40_002, 40_003], 32_768);
    keep_codes::<I24>(&[100, -200, 300, -400, 500, -600, 700, -800], 0);
    keep_codes::<U24>(
        &[8_388_000, 8_389_000, 8_387_000, 8_390_000, 1, 2, 3, 4],
        8_388_608,
    );
    keep_codes::<i32>(
        &[1_000, -2_000, 3_000, -4_000, 5_000, -6_000, 7_000, -8_000],
        0,
    );
    keep_codes::<u32>(
        &[
            1,
            2,
            3,
            4,
            3_000_000_000,
            3_000_000_001,
            3_000_000_002,
            3_000_000_003,
        ],
        1 << 31,
    );
    keep_codes::<i64>(
        &array::from_fn(|i| i64::MAX - i64::try_from(i).expect("fixture index")),
        0,
    );
    keep_codes::<u64>(
        &[
            1,
            2,
            3,
            4,
            1 << 63,
            (1 << 63) + 1,
            (1 << 63) + 2,
            (1 << 63) + 3,
        ],
        1 << 63,
    );
}

#[kithara::test]
fn low_bits_survive_nonzero_offset_range_and_trim() {
    let spec = stereo();
    let i_pools = typed_pools::<i64, <i64 as SampleRepr>::DefaultPolicy, 8>(BUDGET);
    let (a, b) = ((1_i64 << 40) + 1, (1_i64 << 40) + 3);
    assert_eq!(
        a.to_f32().expect("f32 range"),
        b.to_f32().expect("f32 range")
    );
    let codes = [a, b, a + 1, b + 1, a + 2, b + 2, a + 3, b + 3];
    let mut chunk = Chunk::<i64>::new(info(spec, 4, 7), pooled(&i_pools, &codes)).expect("i64");
    assert_eq!(
        raws(
            &chunk
                .view()
                .expect("view")
                .range(1..3)
                .expect("range")
                .samples()
        ),
        &codes[2..6]
    );
    chunk.trim_start(FrameCount::new(1)).expect("trim");
    assert_eq!(raws(&chunk.samples().expect("tail")), &codes[2..]);
    assert_eq!(chunk.meta().frame_offset, 8);
    let f_pools = typed_pools::<f64, <f64 as SampleRepr>::DefaultPolicy, 8>(BUDGET);
    let (x, y) = (1.0_f64, 1.0_f64 + 1e-12);
    assert_eq!(
        x.to_f32().expect("f32 range"),
        y.to_f32().expect("f32 range")
    );
    let floats = [
        x,
        y,
        x + 1e-12,
        y + 1e-12,
        x + 2e-12,
        y + 2e-12,
        x + 3e-12,
        y + 3e-12,
    ];
    let mut fchunk = Chunk::<f64>::new(info(spec, 4, 7), pooled(&f_pools, &floats)).expect("f64");
    let bits = |samples: &[f64]| {
        samples
            .iter()
            .copied()
            .map(f64::to_bits)
            .collect::<Vec<_>>()
    };
    let kept = fchunk
        .view()
        .expect("view")
        .range(1..3)
        .expect("range")
        .samples()
        .as_raw();
    assert_eq!(bits(kept), bits(&floats[2..6]));
    fchunk.trim_start(FrameCount::new(1)).expect("trim");
    assert_eq!(
        bits(fchunk.samples().expect("tail").as_raw()),
        bits(&floats[2..])
    );
}

#[kithara::test]
fn trim_preserves_signed_zero_and_subnormal_bits() {
    let pools = typed_pools::<f32, <f32 as SampleRepr>::DefaultPolicy, 8>(BUDGET);
    let raw = [
        1.0_f32,
        -1.0,
        -0.0,
        0.0,
        f32::from_bits(1),
        f32::from_bits(0x8000_0001),
    ];
    let mut chunk = Chunk::<f32>::new(info(stereo(), 3, 0), pooled(&pools, &raw)).expect("chunk");
    chunk.trim_start(FrameCount::new(1)).expect("trim");
    let tail = chunk.samples().expect("tail");
    let bits: Vec<_> = tail.as_raw().iter().copied().map(f32::to_bits).collect();
    assert_eq!(bits, &raw.map(f32::to_bits)[2..]);
}

#[kithara::test]
fn mapped_repeated_trim_advances_span_once() {
    let spec = stereo();
    let pools = typed_pools::<i16, <i16 as SampleRepr>::DefaultPolicy, 8>(BUDGET);
    let values = [10_i16, 11, 20, 21, 30, 31, 40, 41];
    let span = SourceSpan::new(0, 4, spec.sample_rate, 4).expect("span");
    let mut chunk = Chunk::<i16>::new(
        AudioChunkInfo {
            spec,
            frames: 4,
            frame_offset: 3,
            timestamp: span.position_at(0).expect("start"),
            end_timestamp: span.position_at(4).expect("end"),
            source_span: Some(span),
            ..AudioChunkInfo::default()
        },
        pooled(&pools, &values),
    )
    .expect("mapped chunk");
    chunk.trim_start(FrameCount::new(1)).expect("first trim");
    chunk.trim_start(FrameCount::new(1)).expect("second trim");
    assert_eq!(raws(&chunk.samples().expect("tail")), &values[4..]);
    assert_eq!(chunk.meta().frame_offset, 5);
    assert_eq!(chunk.meta().frames, 2);
    assert_eq!(chunk.meta().source_span, span.for_output_range(2..4));
    assert_eq!(
        chunk.meta().timestamp,
        span.position_at(2).expect("trimmed")
    );
    assert_eq!(
        chunk.meta().end_timestamp,
        span.position_at(4).expect("end")
    );
}

#[kithara::test]
fn lane_limit_accepts_the_last_frame_and_keeps_an_empty_tail_stable() {
    let pools = typed_pools::<i16, <i16 as SampleRepr>::DefaultPolicy, 8>(BUDGET);
    let values = [1_i16, 2, 3, 4];
    let meta = AudioChunkInfo {
        lane_frame: u64::MAX - 2,
        end_of_track: true,
        ..info(stereo(), 2, 7)
    };
    let overflow = AudioChunkInfo {
        lane_frame: u64::MAX - 1,
        ..meta
    };
    assert!(matches!(
        Chunk::<i16>::new(overflow, pooled(&pools, &values)),
        Err(SignalError::ChunkMetadata)
    ));
    let mut chunk = Chunk::<i16>::new(meta, pooled(&pools, &values)).expect("exact lane end");
    chunk.trim_start(FrameCount::new(2)).expect("trim to end");
    let end = AudioChunkInfo {
        timestamp: meta.end_timestamp,
        frames: 0,
        lane_frame: u64::MAX,
        frame_offset: 9,
        ..meta
    };
    assert_eq!(chunk.meta(), end);
    chunk.trim_start(FrameCount::new(0)).expect("empty trim");
    assert!(matches!(
        chunk.trim_start(FrameCount::new(1)),
        Err(SignalError::FrameRange {
            start: 0,
            end: 1,
            frames: 0,
        })
    ));
    assert_eq!(chunk.meta(), end);
    assert!(chunk.view().expect("empty view").samples().is_empty());
}

#[kithara::test]
fn planar_growth_after_front_trim_preserves_each_channel_and_fills_only_new_frames() {
    let spec = AudioSpec::new(ChannelLayout::unspecified(3), RATE);
    let pools = typed_pools::<U24, <U24 as SampleRepr>::DefaultPolicy, 8>(BUDGET);
    let mut planar = Planar::<U24>::new(&pools, spec, FrameCount::new(5)).expect("planes");
    write_planar(
        &mut planar,
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    );
    planar.truncate_front(FrameCount::new(2)).expect("front");
    let middle = planar.view().range(1..3).expect("relative range");
    assert_eq!(raws(middle.channel(1).expect("middle channel")), [11, 14]);
    let before = planar.as_samples().to_vec();
    let stride = planar.stride();
    let stats = pools.stats();
    let first = planar.channel(0).expect("first").as_ptr();
    assert!(matches!(
        planar.extend_frames(FrameCount::new(usize::MAX)),
        Err(SignalError::SampleCountOverflow { channels: 3, .. })
    ));
    assert!(matches!(
        planar.resize_frames(FrameCount::new(usize::MAX)),
        Err(SignalError::SampleCountOverflow { channels: 3, .. })
    ));
    assert!(matches!(
        planar.truncate_front(FrameCount::new(4)),
        Err(SignalError::FrameRange { frames: 3, .. })
    ));
    assert_eq!(planar.as_samples(), before.as_slice());
    assert_eq!(planar.channel(0).expect("retained").as_ptr(), first);
    assert_eq!(planar.frames(), FrameCount::new(3));
    assert_eq!(planar.stride(), stride);
    assert_eq!(pools.stats(), stats);

    assert_eq!(
        planar.extend_frames(FrameCount::new(3)).expect("grow"),
        3..6
    );
    assert!(planar.stride() > stride);
    let retained = [[7, 10, 13], [8, 11, 14], [9, 12, 15]];
    let channels = planar.view().channels();
    assert_eq!(channels.len(), retained.len());
    for (channel, expected) in channels.zip(retained) {
        assert_eq!(raws(&channel[..3]), expected);
        assert_eq!(raws(&channel[3..]), [8_388_608; 3]);
    }
    planar.truncate_front(FrameCount::new(6)).expect("empty");
    let mut channels = planar.view().channels();
    assert_eq!(channels.len(), 3);
    assert!(channels.all(<[_]>::is_empty));
}

#[kithara::test]
fn planar_reuse_exposes_silence_on_the_same_stride() {
    let spec = stereo();
    let pools = typed_pools::<i16, <i16 as SampleRepr>::DefaultPolicy, 8>(BUDGET);
    let values = [1_i16, 2, 3, 4, 5, 6, 7, 8];
    let mut planar = Planar::<i16>::new(&pools, spec, FrameCount::new(4)).expect("planar");
    write_planar(&mut planar, &values);
    let stride = planar.stride();
    planar.resize_frames(FrameCount::new(2)).expect("shrink");
    assert_eq!(planar.stride(), stride);
    planar.resize_frames(FrameCount::new(4)).expect("regrow");
    assert_eq!(planar.stride(), stride);
    assert_eq!(raws(planar.channel(0).expect("left")), [1, 3, 0, 0]);
    assert_eq!(raws(planar.channel(1).expect("right")), [2, 4, 0, 0]);
    planar.truncate_front(FrameCount::new(1)).expect("front");
    planar.extend_frames(FrameCount::new(1)).expect("extend");
    assert_eq!(raws(planar.channel(0).expect("left")), [3, 0, 0, 0]);
    planar.clear();
    assert_eq!(planar.frames(), FrameCount::new(0));
    planar.extend_frames(FrameCount::new(4)).expect("reuse");
    assert_eq!(planar.stride(), stride);
    assert_eq!(raws(planar.channel(0).expect("left")), [0, 0, 0, 0]);
    assert_eq!(raws(planar.channel(1).expect("right")), [0, 0, 0, 0]);
    planar
        .resize_frames(FrameCount::new(stride.get() + 2))
        .expect("grow stride");
    assert!(planar.stride() >= FrameCount::new(stride.get() + 2));
    assert!(
        planar
            .channel(0)
            .expect("left")
            .iter()
            .all(|s| s.get() == 0)
    );
}

#[kithara::test]
fn unsigned_u24_reuse_writes_equilibrium() {
    let spec = stereo();
    let pools = typed_pools::<U24, <U24 as SampleRepr>::DefaultPolicy, 8>(BUDGET);
    let mut planar = Planar::<U24>::new(&pools, spec, FrameCount::new(2)).expect("u24");
    write_planar(&mut planar, &[1, 2, 3, 4]);
    let stride = planar.stride();
    planar.clear();
    planar.extend_frames(FrameCount::new(2)).expect("reuse");
    assert_eq!(planar.stride(), stride);
    assert_eq!(silence_raw::<U24>(), 8_388_608);
    assert_eq!(
        raws(planar.channel(0).expect("left")),
        [8_388_608, 8_388_608]
    );
    assert_eq!(
        raws(planar.channel(1).expect("right")),
        [8_388_608, 8_388_608]
    );
    let charged_u8 = {
        let p = typed_pools::<u8, <u8 as SampleRepr>::DefaultPolicy, 8>(BUDGET);
        let _planar = Planar::<u8>::new(&p, spec, FrameCount::new(8)).expect("u8");
        p.stats().allocated_bytes
    };
    let charged_i64 = {
        let p = typed_pools::<i64, <i64 as SampleRepr>::DefaultPolicy, 8>(BUDGET);
        let _planar = Planar::<i64>::new(&p, spec, FrameCount::new(8)).expect("i64");
        p.stats().allocated_bytes
    };
    assert!(charged_i64 > charged_u8);
    assert!(charged_u8 >= 16 * size_of::<Sample<u8>>());
    assert!(charged_i64 >= 16 * size_of::<Sample<i64>>());
}

#[kithara::test]
fn failed_growth_and_invalid_trim_leave_state_unchanged() {
    let spec = stereo();
    let pools = typed_pools::<i32, <i32 as SampleRepr>::DefaultPolicy, 8>(1_024);
    let mut planar = Planar::<i32>::new(&pools, spec, FrameCount::new(2)).expect("planar");
    write_planar(&mut planar, &[9, 8, 7, 6]);
    let before_samples = planar.as_samples().to_vec();
    let before = (
        planar.frames(),
        planar.stride(),
        pools.stats().allocated_bytes,
    );
    assert!(matches!(
        planar.resize_frames(FrameCount::new(4_096)),
        Err(SignalError::PoolCapacity { .. })
    ));
    assert_eq!(planar.as_samples(), before_samples.as_slice());
    assert_eq!(
        (
            planar.frames(),
            planar.stride(),
            pools.stats().allocated_bytes
        ),
        before
    );
    let values = [1_i32, 2, 3, 4, 5, 6];
    let mut chunk = Chunk::<i32>::new(info(spec, 3, 4), pooled(&pools, &values)).expect("chunk");
    let meta = chunk.meta();
    let kept = raws(&chunk.samples().expect("samples"));
    assert!(chunk.trim_start(FrameCount::new(4)).is_err());
    assert_eq!(chunk.meta(), meta);
    assert_eq!(raws(&chunk.samples().expect("samples")), kept);
}

#[kithara::test]
fn invalid_shape_meta_range_and_policy_are_rejected() {
    let spec = stereo();
    let pools = typed_pools::<f32, <f32 as SampleRepr>::DefaultPolicy, 8>(BUDGET);
    let values = [0.25_f32, -0.5, 0.75, -1.0];
    assert!(matches!(
        Chunk::<f32>::new(info(spec, 3, 0), pooled(&pools, &values)),
        Err(SignalError::Shape { .. })
    ));
    let mut bad_time = info(spec, 2, 0);
    bad_time.timestamp = spec.duration_for(4).expect("later");
    assert!(Chunk::<f32>::new(bad_time, pooled(&pools, &values)).is_err());
    let mut overflow = info(spec, 2, 0);
    overflow.frame_offset = u64::MAX;
    assert!(Chunk::<f32>::new(overflow, pooled(&pools, &values)).is_err());
    let span = SourceSpan::new(0, 4, spec.sample_rate, 4).expect("span");
    let mut mapped = info(spec, 2, 0);
    mapped.source_span = Some(span);
    mapped.timestamp = span.position_at(0).expect("start");
    mapped.end_timestamp = span.position_at(4).expect("end");
    assert!(Chunk::<f32>::new(mapped, pooled(&pools, &values)).is_err());
    let span2 = SourceSpan::new(0, 2, spec.sample_rate, 2).expect("span2");
    let mut mapped_ts = info(spec, 2, 0);
    mapped_ts.source_span = Some(span2);
    mapped_ts.timestamp = Duration::from_nanos(1);
    mapped_ts.end_timestamp = span2.position_at(2).expect("end");
    assert!(Chunk::<f32>::new(mapped_ts, pooled(&pools, &values)).is_err());
    let admitted = SampleSlice::<f32>::try_from_raw(&values).expect("slice");
    assert!(matches!(
        Interleaved::<f32>::new(admitted, spec, FrameCount::new(3)),
        Err(SignalError::Shape { .. })
    ));
    assert!(Interleaved::<f32>::try_from_raw(&[0.25, f32::NAN], spec, FrameCount::new(1)).is_err());
    assert!(
        Interleaved::<I24>::try_from_raw(&[0, I24::MAX + 1], spec, FrameCount::new(1)).is_err()
    );
    let view = Interleaved::<f32>::try_from_raw(&values, spec, FrameCount::new(2)).expect("view");
    assert!(matches!(
        view.range(1..3),
        Err(SignalError::FrameRange {
            start: 1,
            end: 3,
            frames: 2,
        })
    ));
    assert!(matches!(
        Planar::<f32>::new(
            &pools,
            AudioSpec::new(ChannelLayout::unspecified(0), RATE),
            FrameCount::new(1)
        ),
        Err(SignalError::ChannelCountZero)
    ));
    let planar = Planar::<f32>::new(&pools, spec, FrameCount::new(2)).expect("planar");
    assert!(matches!(
        planar.channel(2),
        Err(SignalError::ChannelRange {
            channel: 2,
            channels: 2,
        })
    ));
    assert!(matches!(
        planar.view().range(2..3),
        Err(SignalError::FrameRange {
            start: 2,
            end: 3,
            frames: 2,
        })
    ));
    let bad_pools = typed_pools::<f32, Bounded<RatioBound<1, 0>>, 8>(BUDGET);
    assert!(
        Planar::<f32, Bounded<RatioBound<1, 0>>>::new(&bad_pools, spec, FrameCount::new(1))
            .is_err()
    );
}

#[kithara::test]
fn disjoint_sample_mutation_keeps_validated_storage() {
    let spec = stereo();
    let pools = typed_pools::<i16, <i16 as SampleRepr>::DefaultPolicy, 8>(BUDGET);
    let mut raw = [
        admitted::<i16>(1),
        admitted::<i16>(2),
        admitted::<i16>(3),
        admitted::<i16>(4),
    ];
    {
        let mut samples = SampleSliceMut::try_from_samples_mut(&mut raw).expect("mut");
        let (mut left, mut right) = samples.split_at_mut(2).expect("split");
        left.fill(admitted::<i16>(9));
        right.fill_silence().expect("silence");
        let src_raw = [5_i16, 6];
        let src = SampleSlice::<i16>::try_from_raw(&src_raw).expect("src");
        right.copy_from(src).expect("copy");
    }
    assert_eq!(raws(&raw), [9, 9, 5, 6]);
    let mut planar = Planar::<i16>::new(&pools, spec, FrameCount::new(2)).expect("planar");
    SampleSliceMut::try_from_samples_mut(planar.channel_mut(0).expect("left"))
        .expect("left")
        .fill(admitted::<i16>(4));
    SampleSliceMut::try_from_samples_mut(planar.channel_mut(1).expect("right"))
        .expect("right")
        .fill_silence()
        .expect("silence");
    assert_eq!(raws(planar.channel(0).expect("left")), [4, 4]);
    assert_eq!(raws(planar.channel(1).expect("right")), [0, 0]);
}

#[kithara::test]
#[case::render_revision(8, NonZeroU64::new(13))]
#[case::mapping_revision(7, NonZeroU64::new(14))]
#[case::missing_mapping_revision(7, None)]
fn mapped_chunks_reject_revision_mismatches(
    #[case] render_revision: u64,
    #[case] mapping_revision: Option<NonZeroU64>,
) {
    let spec = stereo();
    let pools = typed_pools::<i16, <i16 as SampleRepr>::DefaultPolicy, 8>(BUDGET);
    let values = [1_i16, 2, 3, 4];
    let span = SourceSpan::new(0, 2, spec.sample_rate, 2)
        .expect("span")
        .with_render_revision(7)
        .with_mapping_revision(NonZeroU64::new(13));
    let meta = AudioChunkInfo {
        source_span: Some(span),
        render_revision: span.render_revision(),
        mapping_revision: span.mapping_revision(),
        ..info(spec, 2, 0)
    };
    assert!(Chunk::<i16>::new(meta, pooled(&pools, &values)).is_ok());
    assert!(matches!(
        Chunk::<i16>::new(
            AudioChunkInfo {
                render_revision,
                mapping_revision,
                ..meta
            },
            pooled(&pools, &values)
        ),
        Err(SignalError::ChunkMetadata)
    ));
}

#[kithara::test]
fn unmapped_chunks_require_the_exact_phase_aware_end_timestamp() {
    let pools = typed_pools::<i16, <i16 as SampleRepr>::DefaultPolicy, 8>(BUDGET);
    let values = [1_i16, 2, 3, 4];
    let spec = stereo();
    let mut invalid = info(spec, 2, 0);
    invalid.end_timestamp = Duration::ZERO;
    assert!(matches!(
        Chunk::<i16>::new(invalid, pooled(&pools, &values)),
        Err(SignalError::ChunkMetadata)
    ));

    for rate in [48_000, 44_100] {
        let spec = AudioSpec::stereo(NonZeroU32::new(rate).expect("nonzero rate"));
        let meta = info(spec, 2, 1);
        assert_ne!(
            meta.end_timestamp - meta.timestamp,
            spec.duration_for(2).expect("two frames")
        );
        for end_timestamp in [
            meta.end_timestamp - Duration::from_nanos(1),
            meta.end_timestamp + Duration::from_nanos(1),
        ] {
            assert!(matches!(
                Chunk::<i16>::new(
                    AudioChunkInfo {
                        end_timestamp,
                        ..meta
                    },
                    pooled(&pools, &values)
                ),
                Err(SignalError::ChunkMetadata)
            ));
        }
        let mut chunk = Chunk::<i16>::new(meta, pooled(&pools, &values)).expect("exact timeline");
        chunk.trim_start(FrameCount::new(1)).expect("first trim");
        assert_eq!(
            chunk.meta().timestamp,
            spec.duration_for(2).expect("next frame")
        );
        chunk.trim_start(FrameCount::new(1)).expect("last trim");
        assert_eq!(chunk.meta().timestamp, meta.end_timestamp);
        assert_eq!(chunk.meta().end_timestamp, meta.end_timestamp);
        assert_eq!(chunk.frames(), FrameCount::new(0));
    }
}
