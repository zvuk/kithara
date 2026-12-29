mod support;

use std::{any::type_name, cell::Cell, num::NonZeroU32};

use kithara_bufpool::VecKey;
use kithara_sample::{I24, RawLayoutRepr, SampleSliceMut, U24};
use kithara_signal::{
    AudioChunkInfo, AudioSpec, Chunk, FrameCount, Interleaved, Planar, Sample, SampleError,
    SamplePolicy,
};
use kithara_test_utils::{kithara, memory};
use support::pools::typed_pools;

#[global_allocator]
static ALLOCATOR: memory::Counting = memory::Counting;

thread_local! {
    static CHECKS: Cell<usize> = const { Cell::new(0) };
}

#[derive(Clone, Copy)]
struct Counted;

impl SamplePolicy<i64> for Counted {
    const IS_FULL_SCALE_COMPATIBLE: bool = false;

    fn check(_: i64) -> Result<(), SampleError> {
        CHECKS.with(|checks| checks.set(checks.get() + 1));
        Ok(())
    }

    fn clip(value: i64) -> Result<i64, SampleError> {
        Ok(value)
    }

    fn validate() -> Result<(), SampleError> {
        Ok(())
    }
}

fn check_storage<T: RawLayoutRepr>(value: T::Raw)
where
    Sample<T>: Send,
    T::Raw: PartialEq,
{
    let pools = typed_pools::<T, T::DefaultPolicy, 8>(4096);
    let spec = AudioSpec::stereo(NonZeroU32::new(48_000).expect("nonzero rate"));
    let count = FrameCount::new(64);
    let equilibrium = T::to_raw(T::EQUILIBRIUM);
    let mut raw = [value; 128];
    raw[..2].fill(equilibrium);
    let mut planar = Planar::<T>::new(&pools, spec, count).expect("planes");
    let mut samples = pools.get::<VecKey<Sample<T>, 8>>();
    samples.try_reserve(raw.len()).expect("chunk capacity");
    let admitted = Interleaved::<T>::try_from_raw(&raw, spec, count).expect("fixture");
    planar.as_samples_mut().copy_from_slice(&admitted.samples());
    samples
        .try_extend(admitted.samples().iter().copied())
        .expect("samples");
    let mut chunk = Chunk::new(
        AudioChunkInfo {
            spec,
            frames: 64,
            end_timestamp: spec.duration_for(64).expect("duration"),
            ..AudioChunkInfo::default()
        },
        samples,
    )
    .expect("chunk");
    let charged = pools.stats().allocated_bytes;
    let base = chunk.samples().expect("chunk samples").as_ptr();
    let (_, heap) = memory::measure(|| {
        let view = Interleaved::<T>::try_from_raw(&raw, spec, count).expect("admission");
        let range = view.range(1..64).expect("range");
        chunk.trim_start(FrameCount::new(1)).expect("trim");
        let tail = chunk.samples().expect("tail");
        assert_eq!(tail.as_ptr(), base.wrapping_add(2));
        assert_eq!(range.samples().as_raw().as_ptr(), raw[2..].as_ptr());
        assert_eq!(tail.as_raw(), range.samples().as_raw());
        planar.clear();
        planar.extend_frames(count).expect("reuse");
    });
    assert_eq!((heap.held, heap.peak), (0, 0), "{}", type_name::<T>());
    assert_eq!(pools.stats().allocated_bytes, charged);
    assert_eq!(planar.frames(), count);
    assert!(
        planar
            .view()
            .channels()
            .flatten()
            .all(|sample| sample.get() == equilibrium)
    );
}

#[kithara::test]
fn typed_reborrows_and_range_splits_neither_scan_nor_allocate() {
    check_storage::<f32>(f32::from_bits(1));
    check_storage::<f64>(f64::from_bits(1));
    check_storage::<i8>(i8::MIN);
    check_storage::<u8>(u8::MAX);
    check_storage::<i16>(i16::MIN);
    check_storage::<u16>(u16::MAX);
    check_storage::<I24>(-8_388_608);
    check_storage::<U24>(16_777_215);
    check_storage::<i32>(i32::MIN);
    check_storage::<u32>(u32::MAX);
    check_storage::<i64>(i64::MIN);
    check_storage::<u64>(u64::MAX);
    check_counted_policy();
}

fn check_counted_policy() {
    let pools = typed_pools::<i64, Counted, 8>(4096);
    let spec = AudioSpec::stereo(NonZeroU32::new(48_000).expect("nonzero rate"));
    let raw = [i64::MAX - 1, i64::MAX, 1, 2, 3, 4, 5, 6];
    CHECKS.with(|checks| checks.set(0));
    let admitted = Interleaved::<i64, Counted>::try_from_raw(&raw, spec, FrameCount::new(4))
        .expect("first admission");
    assert_eq!(CHECKS.with(Cell::get), raw.len());
    CHECKS.with(|checks| checks.set(0));
    let mut planar =
        Planar::<i64, Counted>::new(&pools, spec, FrameCount::new(4)).expect("planar capacity");
    assert_eq!(CHECKS.with(Cell::get), 1);
    planar.clear();
    planar.extend_frames(FrameCount::new(4)).expect("reuse");
    assert_eq!(CHECKS.with(Cell::get), 2);
    planar
        .channel_mut(0)
        .expect("left")
        .copy_from_slice(&admitted.samples()[..4]);
    let mut samples = pools.get::<VecKey<Sample<i64, Counted>, 8>>();
    samples.try_reserve(raw.len()).expect("chunk capacity");
    samples
        .try_extend(admitted.samples().iter().copied())
        .expect("typed producer");
    let mut chunk = Chunk::new(
        AudioChunkInfo {
            spec,
            frames: 4,
            end_timestamp: spec.duration_for(4).expect("duration"),
            ..AudioChunkInfo::default()
        },
        samples,
    )
    .expect("typed chunk");
    let replacement = Sample::<i64, Counted>::new(17).expect("replacement");
    let updated = Sample::<i64, Counted>::new(19).expect("updated");
    CHECKS.with(|checks| checks.set(0));
    let (_, heap) = memory::measure(|| {
        let ranged = admitted.range(1..4).expect("offset range");
        let (left, right) = ranged.samples().split_at(2).expect("frame split");
        assert_eq!(left.len() + right.len(), 6);
        let view = planar.view().range(1..3).expect("planar offset");
        assert_eq!(view.channel(0).expect("left")[0].get(), i64::MAX);
        planar.channel_mut(1).expect("right").fill(replacement);
        chunk.trim_start(FrameCount::new(1)).expect("active trim");
        assert_eq!(
            chunk
                .view()
                .expect("view")
                .range(1..2)
                .expect("range")
                .samples()[0]
                .get(),
            3
        );
        let mut samples =
            SampleSliceMut::try_from_samples_mut(planar.channel_mut(1).expect("right"))
                .expect("mutable borrow");
        let (mut first, second) = samples.split_at_mut(1).expect("disjoint split");
        first.fill(updated);
        assert_eq!(second[0].get(), 17);
    });
    assert_eq!(CHECKS.with(Cell::get), 0);
    assert_eq!((heap.held, heap.peak), (0, 0));
    assert_eq!(planar.channel(1).expect("right")[0].get(), 19);
}
