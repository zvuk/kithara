use std::num::NonZeroU32;

use kithara_audio_cache::{AudioCache, AudioCacheConfig, CacheWritePolicy, TrackScope};
use kithara_bufpool::{HasPool, PooledVec};
use kithara_decode::mock::{Key, TypedPools, typed_pools as pools};
use kithara_platform::{CancelScope, time::Duration};
use kithara_signal::{
    AudioChunkInfo, AudioSpec, Chunk, FrameCount, I24, Sample, SampleRepr, SourceSpan, U24,
};
use kithara_test_utils::kithara;

use crate::{
    AudioCacheExt, AudioControl, AudioRead, AudioReader, AudioSession, ChunkOutcome, Fetch,
    ReadBuffer, ReadOutcome, TrackFailureKind, TrackStep, WaitingReason, mock::scripted_chunks,
};

const fn spec() -> AudioSpec {
    AudioSpec::stereo(NonZeroU32::new(48_000).expect("rate"))
}

fn meta(spec: AudioSpec, frames: u32) -> AudioChunkInfo {
    AudioChunkInfo {
        spec,
        frames,
        end_timestamp: spec.duration_for(u64::from(frames)).unwrap(),
        ..AudioChunkInfo::default()
    }
}

fn chunk<T: SampleRepr>(info: AudioChunkInfo, raws: &[T::Raw]) -> Chunk<T>
where
    Sample<T>: Send,
    TypedPools: HasPool<Key<T>>,
{
    let mut samples = pools().get::<Key<T>>();
    samples
        .try_extend(raws.iter().map(|&raw| Sample::<T>::new(raw).unwrap()))
        .unwrap();
    Chunk::new(info, samples).unwrap()
}

fn fill<T: SampleRepr>(len: usize) -> Vec<Sample<T>> {
    vec![Sample::<T>::silence().unwrap(); len]
}

fn produced<T>(chunk: T) -> TrackStep<T> {
    TrackStep::Produced(Fetch::data(chunk))
}

#[kithara::test]
fn adjacent_variants_end_the_current_read_before_the_new_packet() {
    let scope = CancelScope::new(None);
    let span = SourceSpan::new(0, 4, spec().sample_rate, 4).expect("span");
    let packets = [0_u64, 2].map(|start| {
        let info = AudioChunkInfo {
            variant_index: Some(usize::try_from(start).expect("variant")),
            timestamp: span.position_at(start).expect("start"),
            end_timestamp: span.position_at(start + 2).expect("end"),
            frame_offset: start,
            source_span: span.for_output_range(start..start + 2),
            ..meta(spec(), 2)
        };
        produced(chunk::<i64>(info, &[1, -1, 2, -2]))
    });
    let mut audio = scripted_chunks(&scope.token(), spec(), packets);
    let mut out = fill::<i64>(8);
    for variant in [0, 2] {
        let (read, packet) = audio
            .read_with_source(ReadBuffer::Interleaved(&mut out))
            .expect("variant");
        assert!(matches!(read, ReadOutcome::Frames { count, .. } if count.get() == 4));
        let (packet, skip) = packet.expect("packet");
        assert_eq!(
            (packet.source_revision, packet.variant_index, skip),
            (0, Some(variant), 0)
        );
    }
}

#[kithara::test]
#[case::before_wrap(true, false, false)]
#[case::after_wrap(false, true, false)]
#[case::no_preload(false, false, false)]
#[case::pending(false, true, true)]
fn playback_identifies_its_packet_before_reusing_a_scan(
    #[case] before_wrap: bool,
    #[case] after_wrap: bool,
    #[case] pending: bool,
) {
    let scope = CancelScope::new(None);
    let cache: AudioCache<_, PooledVec<Sample<i64>, 8>> =
        AudioCache::try_new::<Key<i64>>(AudioCacheConfig::new(16_384, 2), pools(), &scope.token())
            .expect("cache");
    let track = TrackScope::new(7);
    let packet = |variant, sample: i64, wait: bool| {
        let info = AudioChunkInfo {
            variant_index: variant,
            ..meta(spec(), 2)
        };
        let data = chunk::<i64>(info, &[sample, -sample, sample, -sample]);
        let blocked = wait.then_some(TrackStep::Blocked(WaitingReason::OperationPending));
        scripted_chunks(
            &scope.token(),
            spec(),
            blocked.into_iter().chain([produced(data)]),
        )
    };
    let mut scan = cache
        .wrap_reader(
            packet(None, 1, false),
            track.with_policy(CacheWritePolicy::BackgroundScan),
        )
        .expect("scan");
    assert!(matches!(scan.next_chunk(), Ok(ChunkOutcome::Chunk(_))));
    assert!(scan.cache().contains_page(scan.key(), 0));
    let (_, cache): (_, AudioCache<_, PooledVec<Sample<i64>, 8>>) = scan.into();
    let mut audio = packet(Some(1), 9, pending);
    if before_wrap {
        audio.preload().expect("preload");
    }
    let mut play = cache.wrap_reader(audio, track).expect("play");
    if after_wrap {
        play.preload().expect("preload");
    }
    assert!(play.pin_window(0..1).expect("window").view(0).is_none());
    assert_eq!(
        play.read_reverse_planar(2, &mut [&mut fill::<i64>(2)])
            .expect("reverse"),
        0
    );
    let ChunkOutcome::Chunk(chunk) = play.next_chunk().expect("packet") else {
        panic!("missing preloaded packet");
    };
    assert_eq!(chunk.meta().variant_index, Some(1));
    assert_eq!(chunk.samples().expect("samples")[0].get(), 9);
}

#[kithara::test]
fn a_prior_session_cannot_supply_the_next_variant() {
    let scope = CancelScope::new(None);
    let mut cache: AudioCache<_, PooledVec<Sample<i64>, 8>> =
        AudioCache::try_new::<Key<i64>>(AudioCacheConfig::new(16_384, 2), pools(), &scope.token())
            .expect("cache");
    let span = SourceSpan::new(0, 4, spec().sample_rate, 4).expect("span");
    for (second, value) in [(0, 2_i64), (1, 9)] {
        let packets = [(0_u64, 0, 1), (2, second, value)].map(|(start, variant, sample)| {
            let info = AudioChunkInfo {
                frame_offset: start,
                lane_frame: start,
                variant_index: Some(variant),
                timestamp: span.position_at(start).expect("start"),
                end_timestamp: span.position_at(start + 2).expect("end"),
                source_span: span.for_output_range(start..start + 2),
                ..meta(spec(), 2)
            };
            produced(chunk::<i64>(info, &[sample, -sample, sample, -sample]))
        });
        let audio = scripted_chunks(&scope.token(), spec(), packets);
        let mut reader = cache
            .wrap_reader(audio, TrackScope::new(7))
            .expect("reader");
        let mut out = fill::<i64>(8);
        let n = if second == 0 { 4 } else { 8 };
        assert!(
            matches!(reader.read(&mut out[..n]), Ok(ReadOutcome::Frames { count, .. }) if count.get() == 4)
        );
        let key = reader.key().clone();
        if second == 1 {
            assert!(reader.cache().contains_page(&key, 1));
            assert!(reader.pin_window(0..2).expect("pin").view(1).is_none());
            assert_eq!(
                reader
                    .read_reverse_planar(4, &mut [&mut out])
                    .expect("reverse"),
                0
            );
            assert!(reader.open_rt_reader().page(1).is_err());
        }
        assert!(
            matches!(reader.read(&mut out), Ok(ReadOutcome::Frames { count, .. }) if count.get() == 4)
        );
        assert_eq!(out[0].get(), value);
        assert_eq!(reader.key() == &key, second == 0);
        assert!(reader.open_rt_reader().page(1).is_ok());
        (_, cache) = reader.into();
    }
}

#[kithara::test]
fn a_cached_page_keeps_packet_boundaries_when_the_lane_restarts() {
    let scope = CancelScope::new(None);
    let cache: AudioCache<_, PooledVec<Sample<i64>, 8>> =
        AudioCache::try_new::<Key<i64>>(AudioCacheConfig::new(16_384, 4), pools(), &scope.token())
            .expect("cache");
    let span = SourceSpan::new(0, 256, spec().sample_rate, 256).expect("span");
    let packets = (0_u64..256).step_by(2).map(|start| {
        let sample = i64::try_from(start + 1).expect("sample");
        let info = AudioChunkInfo {
            frame_offset: 100 + start,
            timestamp: span.position_at(start).expect("start"),
            end_timestamp: span.position_at(start + 2).expect("end"),
            source_span: span.for_output_range(start..start + 2),
            ..meta(spec(), 2)
        };
        produced(chunk::<i64>(
            info,
            &[sample, -sample, sample + 1, -sample - 1],
        ))
    });
    let audio = scripted_chunks(&scope.token(), spec(), packets);
    let mut reader = cache
        .wrap_reader(audio, TrackScope::new(7))
        .expect("reader");
    let mut out = fill::<i64>(8);
    for sample in (1..=255).step_by(2) {
        assert!(
            matches!(reader.read(&mut out), Ok(ReadOutcome::Frames { count, .. }) if count.get() == 4)
        );
        assert_eq!(out[0].get(), sample);
    }
    assert_eq!(
        reader
            .open_rt_reader()
            .page(0)
            .expect("page")
            .valid_frames(),
        4
    );
    reader.seek(Duration::ZERO).expect("resident seek");
    for start in (0_u64..256).step_by(2) {
        let ChunkOutcome::Chunk(chunk) = reader.next_chunk().expect("chunk") else {
            panic!("missing packet");
        };
        let meta = chunk.meta();
        assert_eq!(
            (meta.frame_offset, meta.lane_frame, meta.frames),
            (100 + start, 0, 2)
        );
        assert_eq!(
            chunk.samples().expect("samples")[0].get(),
            i64::try_from(start + 1).expect("sample")
        );
    }
}

#[kithara::test]
fn mapped_replay_preserves_both_offsets_and_the_unread_packet_tail() {
    let scope = CancelScope::new(None);
    let cache: AudioCache<_, PooledVec<Sample<i64>, 8>> =
        AudioCache::try_new::<Key<i64>>(AudioCacheConfig::new(16_384, 2), pools(), &scope.token())
            .expect("cache");
    let span = SourceSpan::new(0, 4, spec().sample_rate, 4).expect("span");
    let info = AudioChunkInfo {
        frame_offset: 100,
        lane_frame: 500,
        segment_index: Some(7),
        source_span: Some(span),
        ..meta(spec(), 4)
    };
    let packet = chunk::<i64>(info, &[1, -1, 2, -2, 3, -3, 4, -4]);
    let audio = scripted_chunks(&scope.token(), spec(), [produced(packet)]);
    let mut reader = cache
        .wrap_reader(audio, TrackScope::new(1))
        .expect("reader");
    for _ in 0..2 {
        assert!(
            matches!(reader.read(&mut fill::<i64>(2)), Ok(ReadOutcome::Frames { count, .. }) if count.get() == 2)
        );
    }
    reader
        .seek(spec().duration_for(1).expect("target"))
        .expect("seek");
    for (start, end, sample) in [(1, 2, 2_i64), (2, 4, 3)] {
        let ChunkOutcome::Chunk(chunk) = reader.next_chunk().expect("chunk") else {
            panic!("missing packet");
        };
        let meta = chunk.meta();
        assert_eq!(
            (meta.frame_offset, meta.lane_frame),
            (100 + start, 500 + start)
        );
        assert_eq!(meta.segment_index, Some(7));
        assert_eq!(meta.source_span, span.for_output_range(start..end));
        assert_eq!(chunk.samples().expect("samples")[0].get(), sample);
    }
    assert_eq!(reader.position(), info.end_timestamp);
    assert_eq!(reader.source_discontinuity().expect("source").revision(), 0);
}

#[kithara::test]
fn ordinary_reads_isolate_packet_variants_without_an_abr_handle() {
    let scope = CancelScope::new(None);
    let mut cache: AudioCache<_, PooledVec<Sample<i64>, 8>> =
        AudioCache::try_new::<Key<i64>>(AudioCacheConfig::new(16_384, 2), pools(), &scope.token())
            .expect("cache");
    let mut prior = None;
    for (variant, value) in [(None, 7_i64), (Some(1), 13), (Some(2), 19)] {
        let info = AudioChunkInfo {
            variant_index: variant,
            ..meta(spec(), 2)
        };
        let packet = chunk::<i64>(info, &[value, -value, 3, -3]);
        let audio = scripted_chunks(&scope.token(), spec(), [produced(packet)]);
        let mut reader = cache
            .wrap_reader(audio, TrackScope::new(7))
            .expect("reader");
        let mut out = fill::<i64>(4);
        let read = reader.read(&mut out).expect("decode");
        assert!(matches!(read, ReadOutcome::Frames { count, .. } if count.get() == 4));
        assert_eq!(out[0].get(), value);
        if let Some(key) = prior.replace(reader.key().clone()) {
            assert_ne!(reader.key(), &key);
        }
        reader.seek(Duration::ZERO).expect("cached seek");
        let ChunkOutcome::Chunk(replay) = reader.next_chunk().expect("replay") else {
            panic!("missing cached packet");
        };
        assert_eq!(replay.meta().variant_index, variant);
        assert_eq!(replay.meta().source_geometry(), info.source_geometry());
        assert_eq!(replay.samples().expect("samples")[0].get(), value);
        assert_eq!(reader.source_discontinuity().expect("source").revision(), 0);
        (_, cache) = reader.into();
    }
}

#[kithara::test]
fn cached_typed_reads_share_exact_samples_and_observe_source_cancellation() {
    let source = CancelScope::new(None);
    let pool = CancelScope::new(None);
    let wide = 0x0123_4567_89ab_cdef_i64;
    let packet = chunk::<i64>(meta(spec(), 4), &[wide, -wide, 2, -2, 3, -3, 4, -4]);
    let audio = scripted_chunks(&source.token(), spec(), [produced(packet)]);
    let cache: AudioCache<_, PooledVec<Sample<i64>, 8>> =
        AudioCache::try_new::<Key<i64>>(AudioCacheConfig::new(16_384, 2), pools(), &pool.token())
            .expect("typed cache");
    let mut reader = cache
        .wrap_reader(audio, TrackScope::new(1))
        .expect("reader");
    let mut out = fill::<i64>(4);
    let read = reader.read(&mut out).expect("prefix");
    assert!(matches!(read, ReadOutcome::Frames { count, .. } if count.get() == 4));
    assert_eq!(out[0].get(), wide);
    let ChunkOutcome::Chunk(tail) = reader.next_chunk().expect("tail") else {
        panic!("missing typed tail")
    };
    assert_eq!(tail.meta().frame_offset, 2);
    let pinned = reader.pin_window(0..2).expect("pin");
    let view = reader.open_rt_reader().page(1).expect("second page");
    assert_eq!(
        view.channel(0).expect("left").as_ptr(),
        pinned
            .view(1)
            .expect("pinned")
            .channel(0)
            .expect("left")
            .as_ptr()
    );
    let mut reverse = fill::<i64>(4);
    assert_eq!(
        reader
            .read_reverse_planar(4, &mut [&mut reverse])
            .expect("reverse"),
        4
    );
    assert_eq!(
        reverse.iter().map(|s| s.get()).collect::<Vec<_>>(),
        [4, 3, 2, wide]
    );
    reader.seek(Duration::ZERO).expect("cached seek");
    assert_eq!(
        reader
            .source_discontinuity()
            .expect("generation")
            .revision(),
        0
    );
    let mut left = fill::<i64>(2);
    reader.read_planar(&mut [&mut left]).expect("cached plane");
    assert_eq!(left[0].get(), wide);
    let target = spec().duration_for(1).expect("target");
    reader.seek(target).expect("partial page");
    let ChunkOutcome::Chunk(partial) = reader.next_chunk().expect("chunk") else {
        panic!("missing partial page");
    };
    assert_eq!(partial.meta().timestamp, target);
    assert_eq!((partial.meta().frame_offset, partial.meta().frames), (1, 1));
    assert_eq!(partial.samples().expect("samples")[1].get(), -2);
    assert_eq!(reader.position(), spec().duration_for(2).expect("end"));
    source.cancel();
    assert!(reader.read(&mut out).is_err());
    assert!(reader.pin_window(0..2).is_err());
    assert_eq!(
        pinned.view(0).expect("held").channel(0).expect("left")[0].get(),
        wide
    );
}

#[kithara::test]
fn read_ahead_publishes_the_format_of_the_returned_samples() {
    use kithara_signal::AudioChunk;

    let pools = crate::test_pools::pools();
    let mono = AudioSpec::mono(spec().sample_rate);
    let pcm = |spec, data: &[f32]| {
        produced(AudioChunk::new(
            meta(spec, 1),
            crate::test_pools::sample_buffer(&pools, data),
        ))
    };
    let steps = [pcm(spec(), &[0.5, -0.5]), pcm(mono, &[0.25])];
    let mut reader = scripted_chunks(&CancelScope::new(None).token(), spec(), steps);
    let mut out = [0.0; 4];
    assert!(
        matches!(reader.read(&mut out), Ok(ReadOutcome::Frames { count, .. }) if count.get() == 2)
    );
    assert_eq!(reader.spec(), spec());
    assert_eq!(out, [0.5, -0.5, 0.0, 0.0]);
    reader.read_planar(&mut [&mut out]).unwrap();
    assert_eq!(reader.spec(), mono);
    assert_eq!(out[0], 0.25);
    let invalid = AudioSpec::new(
        kithara_signal::ChannelLayout::unspecified(0),
        spec().sample_rate,
    );
    let mut bad = scripted_chunks(
        &CancelScope::new(None).token(),
        spec(),
        [pcm(invalid, &[1.0])],
    );
    assert!(bad.read(&mut out).is_err());
    assert!(bad.next_chunk().is_err());
    assert_eq!(bad.position(), Duration::ZERO);
}

#[kithara::test]
fn malformed_float_storage_is_terminal_before_any_frame_is_returned() {
    let pools = crate::test_pools::pools();
    for len in [2, 3, 5, 6] {
        let samples = crate::test_pools::sample_buffer(&pools, &[1.0; 6][..len]);
        let chunk = kithara_signal::AudioChunk::new(meta(spec(), 2), samples);
        let mut reader =
            scripted_chunks(&CancelScope::new(None).token(), spec(), [produced(chunk)]);
        let mut out = [0.0; 2];
        assert!(reader.read(&mut out).is_err());
        assert_eq!(out, [0.0; 2]);
        assert!(reader.next_chunk().is_err());
        assert!(matches!(
            crate::AudioSource::step_track(&mut reader),
            TrackStep::Failed(_)
        ));
        assert_eq!(reader.position(), Duration::ZERO);
    }
}

#[kithara::test]
fn wrong_format_in_the_live_revision_is_terminal_across_interfaces() {
    let mono = AudioSpec::mono(spec().sample_rate);
    let bad = chunk::<i16>(meta(mono, 1), &[7]);
    let mut reader = scripted_chunks(&CancelScope::new(None).token(), spec(), [produced(bad)]);
    assert!(matches!(
        crate::AudioSource::step_track(&mut reader),
        TrackStep::Failed(_)
    ));
    assert!(reader.next_chunk().is_err());
    assert_eq!(reader.position(), Duration::ZERO);
}

#[kithara::test]
fn direct_cancellation_retires_the_unread_tail() {
    let scope = CancelScope::new(None);
    let packet = chunk::<i64>(meta(spec(), 2), &[1, -1, 2, -2]);
    let mut reader = scripted_chunks(&scope.token(), spec(), [produced(packet)]);
    reader.read(&mut fill::<i64>(2)).unwrap();
    assert!(reader.decoded_frontier() > reader.position());
    scope.cancel();
    assert_eq!(reader.decoded_frontier(), reader.position());
    assert!(reader.next_chunk().is_err());
}

#[kithara::test]
fn seek_and_variant_discard_partial_and_in_flight_pcm() {
    let span = SourceSpan::new(10, 14, spec().sample_rate, 4).unwrap();
    let mapped = AudioChunkInfo {
        source_span: Some(span),
        frame_offset: 10,
        timestamp: span.position_at(0).unwrap(),
        end_timestamp: span.position_at(4).unwrap(),
        ..meta(spec(), 4)
    };
    let old = || produced(chunk::<i16>(mapped, &[1, -1, 2, -2, 3, -3, 4, -4]));
    let live = AudioChunkInfo {
        source_revision: 2,
        variant_index: Some(1),
        ..meta(spec(), 1)
    };
    let mut audio = scripted_chunks(
        &CancelScope::new(None).token(),
        spec(),
        [
            old(),
            old(),
            old(),
            TrackStep::StateChanged,
            old(),
            produced(chunk::<i16>(live, &[7, -7])),
            TrackStep::Failed(TrackFailureKind::Render),
        ],
    );
    let reader: &mut dyn AudioReader<Chunk<i16>> = &mut audio;
    let mut out = fill::<i16>(4);
    let ReadOutcome::Frames { source_span, .. } = reader.read(&mut out).unwrap() else {
        panic!()
    };
    assert_eq!(source_span, span.for_output_range(0..2));
    let ChunkOutcome::Chunk(tail) = reader.next_chunk().unwrap() else {
        panic!()
    };
    assert_eq!(tail.meta().source_span, span.for_output_range(2..4));
    assert_eq!(tail.meta().timestamp, span.position_at(2).unwrap());
    reader.read(&mut out).unwrap();
    assert_eq!(reader.decoded_frontier(), mapped.end_timestamp);
    reader.seek(Duration::ZERO).unwrap();
    crate::AudioSource::commit_source_end(
        &mut audio,
        crate::SourceEnd::new(14, spec().sample_rate),
        mapped,
    );
    let reader: &mut dyn AudioReader<Chunk<i16>> = &mut audio;
    assert_eq!(reader.decoded_frontier(), Duration::ZERO);
    for _ in 0..3 {
        assert!(matches!(
            reader.read(&mut out),
            Ok(ReadOutcome::Pending { .. })
        ));
        assert_eq!(reader.position(), Duration::ZERO);
    }
    assert!(
        matches!(reader.read(&mut out), Ok(ReadOutcome::Frames { count, .. }) if count.get() == 2)
    );
    assert_eq!((out[0].get(), out[1].get()), (7, -7));
    assert!(reader.next_chunk().is_err());
    assert!(reader.read(&mut out).is_err());
    assert!(reader.seek(Duration::ZERO).is_err());
}

fn mixed<T: SampleRepr>(input: Chunk<T>, [a, b, c, d, e, f]: [T::Raw; 6])
where
    T::Raw: PartialEq,
    Chunk<T>: Send,
{
    let mut audio = scripted_chunks(&CancelScope::new(None).token(), spec(), [produced(input)]);
    let reader: &mut dyn AudioRead<Chunk<T>> = &mut audio;
    let mut interleaved = fill::<T>(2);
    reader.read(&mut interleaved).unwrap();
    assert_eq!((interleaved[0].get(), interleaved[1].get()), (a, b));
    let (mut left, mut right) = (fill::<T>(1), fill::<T>(1));
    reader.read_planar(&mut [&mut left, &mut right]).unwrap();
    assert_eq!((left[0].get(), right[0].get()), (c, d));
    let ChunkOutcome::Chunk(tail) = reader.next_chunk().unwrap() else {
        panic!()
    };
    assert_eq!(tail.meta().frame_offset, 2);
    assert_eq!(tail.frames(), FrameCount::new(1));
    let samples = tail.samples().unwrap();
    assert_eq!((samples[0].get(), samples[1].get()), (e, f));
    assert_eq!(reader.position(), spec().duration_for(3).unwrap());
    assert!(matches!(reader.next_chunk(), Ok(ChunkOutcome::Eof { .. })));
}

#[kithara::test]
fn replay_builtin_codes() {
    fn replay<T: SampleRepr>(a: T::Raw, b: T::Raw)
    where
        T::Raw: PartialEq,
        Sample<T>: Send,
        Chunk<T>: Send,
        TypedPools: HasPool<Key<T>>,
    {
        let raws = [a, b, b, a, a, b];
        mixed(chunk::<T>(meta(spec(), 3), &raws), raws);
    }
    replay::<f32>(0.25, -0.5);
    replay::<f64>(0.25, -0.5);
    replay::<i8>(12, -12);
    replay::<i16>(1_000, -1_000);
    replay::<I24>(0x0012_3456, -0x0012_3456);
    replay::<i32>(0x0012_3456, -0x0012_3456);
    replay::<i64>(0x0000_0001_2345_6789, -0x0000_0001_2345_6789);
    replay::<u8>(200, 20);
    replay::<u16>(40_000, 1_000);
    replay::<U24>(0x00ab_cdef, 0x0001_0203);
    replay::<u32>(0x8000_0001, 0x0000_00ff);
    replay::<u64>(0x8000_0000_0000_0001, 0x0000_0000_0000_00ff);
}

#[cfg(all(feature = "symphonia", not(target_arch = "wasm32")))]
mod packets {
    use std::io::Cursor;

    use kithara_abr::{Abr, AbrController, AbrHandle, AbrMode, AbrSettings, AbrState};
    use kithara_decode::{Admission, reversed_stereo};
    use kithara_platform::{CancelToken, sync::Arc, thread::yield_runnable};
    use kithara_signal::SampleDomain;

    use super::*;
    use crate::{Audio, SeekOutcome};

    struct SeekAbr {
        state: Arc<AbrState>,
        cancel: CancelToken,
    }

    impl Abr for SeekAbr {
        fn cancel(&self) -> CancelToken {
            self.cancel.clone()
        }

        fn state(&self) -> Option<Arc<AbrState>> {
            Some(self.state.clone())
        }
    }

    fn seek_abr(cancel: CancelToken) -> (AbrHandle, Arc<AbrState>) {
        let state = Arc::new(AbrState::new(AbrMode::Auto(None)));
        let peer: Arc<dyn Abr> = Arc::new(SeekAbr {
            state: Arc::clone(&state),
            cancel: cancel.clone(),
        });
        let controller = AbrController::new(AbrSettings::builder().cancel(cancel).build());
        (controller.register(&peer), state)
    }

    #[kithara::test]
    fn permuted_high_codes_survive_mixed_reads() {
        let [a, b, c, d, e, f] = [0, 1, 2, 3, 4, 5].map(|n| i32::MAX - n);
        let packet = reversed_stereo(meta(spec(), 3), [a, b, c, d, e, f]).unwrap();
        mixed(packet, [b, a, d, c, f, e]);
    }

    fn wave(bits: u16, channels: u16, samples: &[u8]) -> Cursor<Vec<u8>> {
        let size = u32::try_from(samples.len()).unwrap();
        let align = bits / 8 * channels;
        let mut data = b"RIFF".to_vec();
        data.extend((36 + size).to_le_bytes());
        data.extend(b"WAVEfmt \x10\0\0\0\x03\0");
        data.extend(channels.to_le_bytes());
        data.extend(48_000u32.to_le_bytes());
        data.extend((48_000 * u32::from(align)).to_le_bytes());
        data.extend(align.to_le_bytes());
        data.extend(bits.to_le_bytes());
        data.extend(b"data");
        data.extend(size.to_le_bytes());
        data.extend(samples);
        Cursor::new(data)
    }

    #[kithara::test(native, cfg(feature = "fdk-aac"))]
    #[kithara::hang_watchdog]
    fn mp4_edit_trims_the_tail_once() {
        let mut bytes = kithara_test_fixtures::assets::signal_profile_m4a_aac_44100_2ch()
            .bytes()
            .to_vec();
        let edit = bytes.windows(4).position(|b| b == b"elst").unwrap();
        let start = edit + 12 + 4 * usize::from(bytes[edit + 4]);
        let ticks = u32::from_be_bytes(bytes[start..start + 4].try_into().unwrap());
        bytes[start..start + 4].copy_from_slice(&(ticks / 2).to_be_bytes());
        let mut reader = Audio::<(), Chunk<i16>>::open(
            |_| Cursor::new(bytes),
            pools(),
            Admission::Exact,
            None,
            &CancelScope::new(None).token(),
        )
        .unwrap();
        assert_eq!(reader.duration(), Some(Duration::from_secs(3)));
        let mut frames = 0u64;
        loop {
            hang_tick!();
            match reader.next_chunk().unwrap() {
                ChunkOutcome::Chunk(chunk) => {
                    hang_reset!();
                    frames += u64::from(chunk.meta().frames);
                }
                ChunkOutcome::Pending { .. } => yield_runnable(),
                ChunkOutcome::Eof { .. } => break,
            }
        }
        assert_eq!(frames, 3 * u64::from(reader.spec().sample_rate.get()));
        assert!(!matches!(
            reader.seek(Duration::from_millis(2990)).unwrap(),
            SeekOutcome::PastEof { .. }
        ));
    }

    #[kithara::test(native)]
    fn cancelled_cached_seek_releases_the_abr_lock_before_drop() {
        let scope = CancelScope::new(None);
        let (abr, _state) = seek_abr(scope.token());
        let data = [0.5_f32, -0.5, 0.25, -0.25].map(f32::to_le_bytes).concat();
        let mut control = None;
        let audio = Audio::<(), Chunk<f32>>::open(
            |c| {
                control = Some(c);
                wave(32, 2, &data)
            },
            pools(),
            Admission::Exact,
            Some(abr.clone()),
            &scope.token(),
        )
        .expect("open");
        let cache: AudioCache<_, PooledVec<Sample<f32>, 8>> = AudioCache::try_new::<Key<f32>>(
            AudioCacheConfig::new(16_384, 2),
            pools(),
            &scope.token(),
        )
        .expect("cache");
        let mut reader = cache
            .wrap_reader(audio, TrackScope::new(1))
            .expect("reader");
        reader.seek(Duration::ZERO).expect("seek");
        assert!(abr.is_locked());
        control.expect("control").cancel();
        assert!(reader.next_chunk().is_err());
        assert!(!abr.is_locked());
        assert!(reader.read(&mut fill::<f32>(2)).is_err());
    }

    #[kithara::test(native)]
    #[kithara::hang_watchdog]
    fn reader_control_cancellation_retires_unread_tail_across_generations() {
        let data = [0.5_f32, -0.5, 0.25, -0.25].map(f32::to_le_bytes).concat();
        for mode in [0u8, 1, 2] {
            let scope = CancelScope::new(None);
            let (abr, _state) = seek_abr(scope.token());
            let mut control1 = None;
            let mut reader = Audio::<(), Chunk<f32>>::open(
                |c| {
                    control1 = Some(c);
                    wave(32, 2, &data)
                },
                pools(),
                Admission::Exact,
                Some(abr.clone()),
                &scope.token(),
            )
            .unwrap();
            let control1 = control1.unwrap();
            let mut out = fill::<f32>(2);
            match mode {
                0 => {
                    reader.seek(Duration::ZERO).unwrap();
                    assert!(abr.is_locked());
                    while matches!(reader.read(&mut out).unwrap(), ReadOutcome::Pending { .. }) {
                        hang_tick!();
                        yield_runnable();
                    }
                    assert!(reader.decoded_frontier() > reader.position());
                    control1.cancel();
                }
                1 => {
                    let mut control2 = None;
                    reader
                        .replace(
                            |c| {
                                control2 = Some(c);
                                wave(32, 2, &data)
                            },
                            pools(),
                            1,
                            Duration::ZERO,
                        )
                        .unwrap();
                    let control2 = control2.unwrap();
                    while matches!(reader.read(&mut out).unwrap(), ReadOutcome::Pending { .. }) {
                        hang_tick!();
                        yield_runnable();
                    }
                    assert!(reader.decoded_frontier() > reader.position());
                    control1.cancel();
                    assert!(reader.decoded_frontier() > reader.position());
                    control2.cancel();
                }
                _ => {
                    reader.seek(Duration::ZERO).unwrap();
                    assert!(abr.is_locked());
                    control1.cancel();
                }
            }
            assert_eq!(reader.decoded_frontier(), reader.position());
            assert!(!scope.token().is_cancelled());
            assert!(reader.next_chunk().is_err());
            assert!(!abr.is_locked());
            assert!(reader.read(&mut out).is_err());
            assert!(matches!(
                crate::AudioSource::step_track(&mut reader),
                TrackStep::Failed(TrackFailureKind::SourceCancelled)
            ));
        }
    }

    #[kithara::test(native)]
    #[kithara::hang_watchdog]
    fn cancellation_and_seek_supersession_retire_partial_pcm() {
        let data = [0.5_f32, -0.5, 0.25, -0.25].map(f32::to_le_bytes).concat();
        for partial in [false, true] {
            let scope = CancelScope::new(None);
            let (abr, _state) = seek_abr(scope.token());
            let mut control = None;
            let mut reader = Audio::<(), Chunk<f32>>::open(
                |c| {
                    control = Some(c);
                    wave(32, 2, &data)
                },
                pools(),
                Admission::Exact,
                Some(abr.clone()),
                &scope.token(),
            )
            .unwrap();
            let control = control.unwrap();
            assert!(control.is_blocking());
            let mut out = fill::<f32>(2);
            if partial {
                let end = reader.duration().unwrap();
                assert!(
                    matches!(reader.seek(Duration::from_secs(1)), Ok(SeekOutcome::PastEof { duration, .. }) if duration == end)
                );
                assert!(!abr.is_locked());
                assert!(matches!(reader.next_chunk(), Ok(ChunkOutcome::Eof { .. })));
                reader.seek(spec().duration_for(1).unwrap()).unwrap();
                reader.seek(Duration::ZERO).unwrap();
                assert!(abr.is_locked());
                while matches!(reader.read(&mut out).unwrap(), ReadOutcome::Pending { .. }) {
                    hang_tick!();
                    yield_runnable();
                }
                assert_eq!(out[0].get(), 0.5);
                assert!(!abr.is_locked());
                reader.seek(Duration::ZERO).unwrap();
                assert!(abr.is_locked());
                scope.cancel();
                assert!(control.is_cancelled());
            } else {
                reader.seek(Duration::ZERO).unwrap();
                assert!(abr.is_locked());
                crate::AudioSource::cancel_source(&mut reader);
                assert!(control.is_cancelled());
                assert!(!scope.token().is_cancelled());
                assert!(!abr.is_locked());
            }
            assert!(reader.read(&mut out).is_err());
            assert!(!abr.is_locked());
            assert!(reader.next_chunk().is_err());
            assert!(matches!(
                crate::AudioSource::step_track(&mut reader),
                TrackStep::Failed(TrackFailureKind::SourceCancelled)
            ));
        }
    }

    #[kithara::test(native)]
    #[kithara::hang_watchdog]
    fn seek_admits_the_next_variant_before_delivery() {
        let pools = pools();
        let code = 0.5 + f64::EPSILON;
        let original = [code, -code, 1.0, -1.0].map(f64::to_le_bytes).concat();
        let next = [0.25_f32, -0.25].map(f32::to_le_bytes).concat();
        for policy in [Admission::Exact, Admission::WidenFloat] {
            let cancel = CancelScope::new(None).token();
            let (abr, _state) = seek_abr(cancel.clone());
            let mut reader = Audio::<(), Chunk<f64>>::open(
                |_| wave(64, 2, &original),
                pools.clone(),
                policy,
                Some(abr.clone()),
                &cancel,
            )
            .unwrap();
            let mut out = fill::<f64>(2);
            while matches!(reader.read(&mut out).unwrap(), ReadOutcome::Pending { .. }) {
                hang_tick!();
                yield_runnable();
            }
            assert_eq!(out[0].get().to_bits(), code.to_bits());
            assert_eq!(out[1].get().to_bits(), (-code).to_bits());
            assert_eq!(reader.pcm_format().unwrap().native_bits, 64);
            reader.seek(Duration::ZERO).unwrap();
            assert!(abr.is_locked());
            let position = reader.position();
            assert_eq!(reader.decoded_frontier(), position);
            let switch = reader.replace(|_| wave(32, 1, &next), pools.clone(), 3, Duration::ZERO);
            if policy == Admission::Exact {
                let Err(crate::AudioReadError::Decode(error)) = switch else {
                    panic!()
                };
                assert!(matches!(error, crate::DecodeError::InvalidData { .. }));
                assert!(!abr.is_locked());
                assert!(reader.read(&mut out).is_err());
                assert!(reader.next_chunk().is_err());
                assert_eq!(reader.position(), position);
                assert!(matches!(
                    crate::AudioSource::step_track(&mut reader),
                    TrackStep::Failed(TrackFailureKind::Decode {
                        kind: crate::DecodeErrorKind::InvalidData
                    })
                ));
                assert!(matches!(
                    reader.replace(|_| wave(32, 1, &next), pools.clone(), 3, Duration::ZERO),
                    Err(crate::AudioReadError::Stream {
                        source: crate::FailureSource::ProducerAfterSeek {
                            failure: TrackFailureKind::Decode {
                                kind: crate::DecodeErrorKind::InvalidData
                            }
                        },
                        ..
                    })
                ));
                continue;
            }
            switch.unwrap();
            assert_eq!(reader.spec().channels(), 1);
            let chunk = loop {
                hang_tick!();
                match reader.next_chunk().unwrap() {
                    ChunkOutcome::Pending { .. } => yield_runnable(),
                    ChunkOutcome::Chunk(chunk) => break chunk,
                    ChunkOutcome::Eof { .. } => panic!("missing replacement PCM"),
                }
            };
            assert!(!abr.is_locked());
            let format = reader.pcm_format().unwrap();
            assert_eq!(
                (
                    format.native_domain,
                    format.native_bits,
                    format.significant_bits,
                    format.output_bits
                ),
                (SampleDomain::Float, 32, Some(32), 64)
            );
            assert_eq!(chunk.meta().source_revision, 2);
            assert_eq!(chunk.meta().variant_index, Some(3));
            assert_eq!(
                chunk.samples().unwrap()[0].get().to_bits(),
                0.25_f64.to_bits()
            );
        }
    }
}
