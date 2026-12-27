use std::num::NonZeroU32;

use kithara_bufpool::{
    HasPool, OverallBudget, Pool, PoolConfig, PoolRegion, PoolSlot, PooledVec, VecKey,
};
use kithara_platform::time::Duration;
use kithara_signal::{
    AudioChunkInfo, AudioSpec, Chunk, FrameCount, I24, Sample, SampleRepr, SourceSpan, U24,
};
use kithara_test_utils::kithara;

use crate::{
    Audio, AudioControl, AudioRead, AudioReader, ChunkOutcome, Fetch, ReadOutcome, SeekOutcome,
    TrackFailureKind, TrackStep, mock::scripted_chunks,
};

type Key<T> = VecKey<Sample<T>, 8>;

#[derive(Pool)]
struct TypedPools {
    f32: PoolSlot<Key<f32>>,
    f64: PoolSlot<Key<f64>>,
    i8: PoolSlot<Key<i8>>,
    i16: PoolSlot<Key<i16>>,
    i24: PoolSlot<Key<I24>>,
    i32: PoolSlot<Key<i32>>,
    i64: PoolSlot<Key<i64>>,
    u8: PoolSlot<Key<u8>>,
    u16: PoolSlot<Key<u16>>,
    u24: PoolSlot<Key<U24>>,
    u32: PoolSlot<Key<u32>>,
    u64: PoolSlot<Key<u64>>,
}

fn pool_config() -> PoolConfig {
    PoolConfig::builder().max_buffers(64).build()
}

fn pools() -> PoolRegion<TypedPools> {
    TypedPools::builder(OverallBudget(8 * 1024 * 1024))
        .f32(pool_config())
        .f64(pool_config())
        .i8(pool_config())
        .i16(pool_config())
        .i24(pool_config())
        .i32(pool_config())
        .i64(pool_config())
        .u8(pool_config())
        .u16(pool_config())
        .u24(pool_config())
        .u32(pool_config())
        .u64(pool_config())
        .build()
        .expect("typed pools")
}

fn spec() -> AudioSpec {
    AudioSpec::stereo(NonZeroU32::new(48_000).expect("rate"))
}

fn meta(spec: AudioSpec, frames: u32, offset: u64, epoch: u64, variant: usize) -> AudioChunkInfo {
    AudioChunkInfo {
        spec,
        frames,
        frame_offset: offset,
        timestamp: spec.duration_for(offset).expect("start"),
        end_timestamp: spec
            .duration_for(offset + u64::from(frames))
            .expect("end"),
        source_revision: epoch,
        variant_index: Some(variant),
        ..AudioChunkInfo::default()
    }
}

fn mapped_meta(spec: AudioSpec, frames: u32, offset: u64) -> AudioChunkInfo {
    let span = SourceSpan::new(
        offset,
        offset + u64::from(frames),
        spec.sample_rate,
        u64::from(frames),
    )
    .expect("mapped span");
    AudioChunkInfo {
        spec,
        frames,
        frame_offset: offset,
        timestamp: span.position_at(0).expect("mapped start"),
        end_timestamp: span.position_at(u64::from(frames)).expect("mapped end"),
        source_span: Some(span),
        ..AudioChunkInfo::default()
    }
}

fn chunk<T: SampleRepr>(
    mut samples: PooledVec<Sample<T>, 8>,
    info: AudioChunkInfo,
    raws: &[T::Raw],
) -> Chunk<T> {
    samples
        .try_extend(raws.iter().map(|&raw| Sample::<T>::new(raw).expect("sample")))
        .expect("typed samples");
    Chunk::new(info, samples).expect("typed chunk")
}

fn fill<T: SampleRepr>(len: usize) -> Vec<Sample<T>> {
    vec![Sample::<T>::silence().expect("silence"); len]
}

fn codes_i16() -> [i16; 8] {
    [1000, -1000, 2000, -2000, 3000, -3000, 4000, -4000]
}

fn produced<T>(chunk: T) -> TrackStep<T> {
    TrackStep::Produced(Fetch::data(chunk))
}

fn reader_i16(chunks: Vec<Chunk<i16>>) -> Audio<(), Chunk<i16>> {
    scripted_chunks(spec(), chunks.into_iter().map(produced))
}

#[kithara::test]
fn partial_interleaved_then_planar_then_remaining_chunk() {
    let pools = pools();
    let spec = spec();
    let chunk = chunk(
        pools.get::<Key<i16>>(),
        meta(spec, 4, 0, 0, 0),
        &codes_i16(),
    );
    let mut reader = reader_i16(vec![chunk]);
    let mut interleaved = fill::<i16>(2);
    let first = reader.read(&mut interleaved).expect("partial interleaved");
    assert!(matches!(first, ReadOutcome::Frames { count, .. } if count.get() == 2));
    assert_eq!(
        interleaved.iter().map(|sample| sample.get()).collect::<Vec<_>>(),
        vec![1000, -1000]
    );

    let mut left = fill::<i16>(1);
    let mut right = fill::<i16>(1);
    let second = reader
        .read_planar(&mut [&mut left, &mut right])
        .expect("partial planar");
    assert!(matches!(second, ReadOutcome::Frames { count, .. } if count.get() == 1));
    assert_eq!(left[0].get(), 2000);
    assert_eq!(right[0].get(), -2000);

    let ChunkOutcome::Chunk(remaining) = reader.next_chunk().expect("remaining tail") else {
        panic!("expected remaining mapped chunk");
    };
    assert_eq!(remaining.frames(), FrameCount::new(2));
    assert_eq!(remaining.meta().frame_offset, 2);
    let samples = remaining.samples().expect("remaining samples");
    assert_eq!(
        samples.iter().map(|sample| sample.get()).collect::<Vec<_>>(),
        vec![3000, -3000, 4000, -4000]
    );
}

#[kithara::test]
fn remaining_mapped_tail_keeps_source_span() {
    let pools = pools();
    let spec = spec();
    let info = mapped_meta(spec, 4, 10);
    let span = info.source_span.expect("span");
    let chunk = chunk(
        pools.get::<Key<i16>>(),
        info,
        &codes_i16(),
    );
    let mut reader = reader_i16(vec![chunk]);
    let mut interleaved = fill::<i16>(4);
    let first = reader.read(&mut interleaved).expect("mapped prefix");
    let ReadOutcome::Frames { source_span, .. } = first else {
        panic!("expected mapped frames");
    };
    assert_eq!(source_span, span.for_output_range(0..2));
    let ChunkOutcome::Chunk(remaining) = reader.next_chunk().expect("mapped tail") else {
        panic!("expected mapped remainder");
    };
    assert_eq!(remaining.meta().source_span, span.for_output_range(2..4));
    assert_eq!(remaining.meta().timestamp, span.position_at(2).expect("tail start"));
}

#[kithara::test]
fn seek_discards_partial_and_in_flight_chunks() {
    let pools = pools();
    let old = || chunk(pools.get::<Key<i16>>(), meta(spec(), 4, 0, 0, 0), &codes_i16());
    let post = chunk(pools.get::<Key<i16>>(), meta(spec(), 2, 0, 1, 1), &[11, -11, 22, -22]);
    let mut audio = reader_i16(vec![old(), old(), post]);
    let reader: &mut dyn AudioReader<Chunk<i16>> = &mut audio;
    let mut output = fill::<i16>(4);
    reader.read(&mut output).expect("prefix");
    assert_eq!(reader.decoded_frontier(), spec().duration_for(4).expect("end"));
    assert!(matches!(reader.seek(Duration::ZERO), Ok(SeekOutcome::Landed { .. })));
    assert_eq!(reader.decoded_frontier(), Duration::ZERO);
    assert!(matches!(reader.read(&mut output), Ok(ReadOutcome::Pending { .. })));
    assert_eq!(reader.position(), Duration::ZERO);
    let outcome = reader.read(&mut output).expect("post-seek read");
    assert!(matches!(outcome, ReadOutcome::Frames { count, .. } if count.get() == 4));
    assert_eq!(
        output.iter().copied().map(Sample::get).collect::<Vec<_>>(),
        [11, -11, 22, -22]
    );
}

#[kithara::test]
fn variant_change_discards_old_packets_and_keeps_terminal_failure() {
    let pools = pools();
    let old = chunk(pools.get::<Key<i16>>(), meta(spec(), 1, 0, 0, 0), &[1, -1]);
    let new = chunk(pools.get::<Key<i16>>(), meta(spec(), 1, 0, 1, 1), &[7, -7]);
    let mut reader = scripted_chunks(spec(), [
        TrackStep::StateChanged,
        produced(old),
        produced(new),
        TrackStep::Failed(TrackFailureKind::Render),
    ]);
    let mut output = fill::<i16>(4);
    for _ in 0..2 {
        assert!(matches!(reader.read(&mut output), Ok(ReadOutcome::Pending { .. })));
        assert_eq!(reader.position(), Duration::ZERO);
    }
    assert!(matches!(
        reader.read(&mut output),
        Ok(ReadOutcome::Frames { count, .. }) if count.get() == 2
    ));
    assert_eq!(output[0].get(), 7);
    assert_eq!(output[1].get(), -7);
    assert!(reader.next_chunk().is_err());
    assert!(reader.read(&mut output).is_err());
    assert!(AudioControl::seek(&mut reader, Duration::ZERO).is_err());
}

fn replay<T>(first: T::Raw, second: T::Raw)
where
    T: SampleRepr,
    T::Raw: PartialEq,
    Sample<T>: Send,
    Chunk<T>: Send,
    TypedPools: HasPool<Key<T>>,
{
    let pools = pools();
    let raws = [first, second, first, second, second, first, second, first];
    let input = chunk::<T>(pools.get::<Key<T>>(), meta(spec(), 4, 0, 0, 0), &raws);
    let mut audio = scripted_chunks(spec(), [produced(input)]);
    let reader: &mut dyn AudioRead<Chunk<T>> = &mut audio;
    let mut interleaved = fill::<T>(4);
    reader.read(&mut interleaved).expect("typed interleaved");
    assert_eq!(interleaved[0].get(), first);
    assert_eq!(interleaved[1].get(), second);
    let mut left = fill::<T>(1);
    let mut right = fill::<T>(1);
    reader
        .read_planar(&mut [&mut left, &mut right])
        .expect("typed planar");
    assert_eq!(left[0].get(), second);
    assert_eq!(right[0].get(), first);
    let ChunkOutcome::Chunk(remaining) = reader.next_chunk().expect("typed remainder") else {
        panic!("expected typed remainder");
    };
    assert_eq!(remaining.frames(), FrameCount::new(1));
    assert_eq!(remaining.samples().expect("samples")[0].get(), second);
    assert_eq!(reader.position(), spec().duration_for(4).expect("end"));
    assert!(matches!(reader.next_chunk(), Ok(ChunkOutcome::Eof { .. })));
}

macro_rules! replay_case {
    ($name:ident, $ty:ty, $a:expr, $b:expr) => {
        #[kithara::test]
        fn $name() {
            replay::<$ty>($a, $b);
        }
    };
}

replay_case!(replay_f32, f32, 0.25, -0.5);
replay_case!(replay_f64, f64, 0.25, -0.5);
replay_case!(replay_i8, i8, 12, -12);
replay_case!(replay_i16, i16, 1_000, -1_000);
replay_case!(replay_i24, I24, 0x0012_3456, -0x0012_3456);
replay_case!(replay_i32, i32, 0x0012_3456, -0x0012_3456);
replay_case!(replay_i64, i64, 0x0000_0001_2345_6789, -0x0000_0001_2345_6789);
replay_case!(replay_u8, u8, 200, 20);
replay_case!(replay_u16, u16, 40_000, 1_000);
replay_case!(replay_u24, U24, 0x00ab_cdef, 0x0001_0203);
replay_case!(replay_u32, u32, 0x8000_0001, 0x0000_00ff);
replay_case!(replay_u64, u64, 0x8000_0000_0000_0001, 0x0000_0000_0000_00ff);

#[cfg(feature = "symphonia")]
mod packets {
    use kithara_decode::{
        Admission, TypedDecoder,
        mock::{
            AudioCodecParameters, ChannelLabel, Channels, Position, layouts,
            well_known::{CODEC_ID_PCM_F32LE, CODEC_ID_PCM_F64LE, CODEC_ID_PCM_S32LE},
        },
    };

    use super::*;

    #[kithara::test]
    fn permuted_high_codes_survive_mixed_reads() {
        let pools = pools();
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_PCM_S32LE)
            .with_sample_rate(48_000)
            .with_channels(Channels::Custom(
                vec![
                    ChannelLabel::Positioned(Position::FRONT_RIGHT),
                    ChannelLabel::Positioned(Position::FRONT_LEFT),
                ]
                .into_boxed_slice(),
            ));
        let mut decoder = TypedDecoder::<i32>::new(&params, Admission::Exact).expect("PCM32");
        let high = i32::MAX;
        let bytes = [high, high - 1, high - 2, high - 3, high - 4, high - 5]
            .map(i32::to_le_bytes)
            .concat();
        let packet = decoder
            .decode(&bytes, meta(spec(), 3, 0, 0, 0), pools.get::<Key<i32>>())
            .expect("decoded PCM32");
        let mut reader = scripted_chunks(spec(), [produced(packet.chunk)]);
        let mut first = fill::<i32>(2);
        reader.read(&mut first).expect("interleaved");
        assert_eq!((first[0].get(), first[1].get()), (high - 1, high));
        let mut left = fill::<i32>(1);
        let mut right = fill::<i32>(1);
        reader.read_planar(&mut [&mut left, &mut right]).expect("planar");
        assert_eq!((left[0].get(), right[0].get()), (high - 3, high - 2));
        let ChunkOutcome::Chunk(tail) = reader.next_chunk().expect("tail") else {
            panic!("expected native tail");
        };
        assert_eq!(tail.meta().frame_offset, 2);
        assert_eq!(tail.samples().expect("tail")[0].get(), high - 5);
        assert_eq!(tail.samples().expect("tail")[1].get(), high - 4);
    }

    #[kithara::test]
    fn exact_reader_rejects_a_narrower_variant_after_seek() {
        let pools = pools();
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_PCM_F64LE)
            .with_sample_rate(48_000)
            .with_channels(layouts::CHANNEL_LAYOUT_STEREO);
        let mut decoder = TypedDecoder::<f64>::new(&params, Admission::Exact).expect("PCM64");
        let code = 0.5 + f64::EPSILON;
        let bytes = [code, -code, 1.0, -1.0].map(f64::to_le_bytes).concat();
        let packet = decoder
            .decode(&bytes, meta(spec(), 2, 0, 0, 0), pools.get::<Key<f64>>())
            .expect("decoded PCM64");
        params.for_codec(CODEC_ID_PCM_F32LE);
        let Err(error) = TypedDecoder::<f64>::new(&params, Admission::Exact) else {
            panic!("float32 cannot supply native float64");
        };
        let mut reader = scripted_chunks(spec(), [
            produced(packet.chunk),
            TrackStep::Failed(TrackFailureKind::Decode {
                kind: crate::map_decode_error_kind(&error),
            }),
        ]);
        let mut output = fill::<f64>(2);
        reader.read(&mut output).expect("float64 samples");
        assert_eq!(output[0].get().to_bits(), code.to_bits());
        assert_eq!(output[1].get().to_bits(), (-code).to_bits());
        reader.seek(Duration::ZERO).expect("seek");
        assert!(reader.read(&mut output).is_err());
        assert!(reader.next_chunk().is_err());
        assert_eq!(reader.position(), Duration::ZERO);
        assert_eq!(output[0].get().to_bits(), code.to_bits());
    }
}
