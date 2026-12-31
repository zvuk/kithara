#![forbid(unsafe_code)]

use std::{
    cell::RefCell,
    f64::consts::{PI, TAU},
    num::NonZeroU32,
};

use criterion::{BatchSize, BenchmarkGroup, Criterion, Throughput, measurement::WallTime};
use kithara_assets::{AssetStore, StorageBackend};
use kithara_audio_cache::{
    AudioCache, AudioCacheConfig, AudioCacheWriter, AudioDisk, CacheError, CacheWritePolicy,
    ConversionPolicy, DiskCodec, DiskRetentionPolicy, MaterializationKey, MaterializedAudio,
    PageMiss, ReadOutcome, SpillStatus, TrackScope, WriteStatus,
};
use kithara_bufpool::{
    OverallBudget, Pool, PoolConfig, PoolKey, PoolRegion, PoolSlot, SampleBuffer, VecKey,
};
use kithara_platform::CancelScope;
use kithara_sample::{RoundNearest, Sample, pcm16_to_f32};
use kithara_signal::{AudioSpec, ChannelLayout};
use kithara_test_utils::{
    bufpool::{self, TestPools},
    kithara_platform::time::Duration,
};
use tempfile::TempDir;

#[path = "support/disk_prefetch.rs"]
mod disk_prefetch;

mod consts {
    pub(super) const RATE_HZ: u32 = 48_000;
    pub(super) const PAGE: usize = 4_096;
    pub(super) const PAGE_COUNT: usize = 16;
    pub(super) const FRAMES: usize = PAGE * PAGE_COUNT;
    pub(super) const READ_RAM: usize = 4_194_304;
    pub(super) const CHURN_RAM: usize = 15_000_000;
    pub(super) const CHURN_POOL: usize = 64_000_000;
    pub(super) const CHURN_BUFFERS: usize = 2_048;
    pub(super) const WINDOW: usize = 2;
    pub(super) const DISK_RAM: usize = 131_072;
    pub(super) const DISK_BYTES: u64 = 256 * 1_024 * 1_024;
    pub(super) const DISK_ASSETS: usize = 4_096;
    pub(super) const DISK_RING: usize = 32;
    pub(super) const DISK_BATCH: usize = 2_048;
    pub(super) const TYPED_RAM: usize = 1_048_576;
    pub(super) const GROUP: &str = "audio_cache";
    pub(super) const CLICK_BLOCK: usize = 512;
    pub(super) const CLICK_LEVEL: f32 = 1.0;
    pub(super) const CLICK_ATTACK_SECONDS: f64 = 0.002;
    pub(super) const CLICK_DECAY_SECONDS: f64 = 0.035;
    pub(super) const CLICK_HOLD_SECONDS: f64 = 0.020;
    pub(super) const CLICK_RELEASE_SECONDS: f64 = 0.080;
    pub(super) const CLICK_BEAT_HZ: f64 = 1_760.0;
    pub(super) const CLICK_DOWNBEAT_HZ: f64 = 2_200.0;
    pub(super) const CLICK_BEAT_RATIO: f64 = 0.625;
    pub(super) const CLICK_DEPTH: f64 = 1.0;
}

type I16Key = VecKey<Sample<i16>, 8>;
type I16Buf = <I16Key as PoolKey>::Buffer;
type GraphCache = AudioCache<TestPools>;
type TypedCache = AudioCache<TypedPools, I16Buf>;

#[derive(Pool)]
struct TypedPools {
    graph: PoolSlot<f32>,
    i16s: PoolSlot<I16Key>,
}

struct Resident {
    audio: MaterializedAudio,
    cursor: usize,
}

struct CopyCase {
    audio: MaterializedAudio,
    output: Vec<f32>,
    expected: Vec<f32>,
}

struct GuardCase {
    audio: MaterializedAudio,
    forward: Vec<f32>,
    reverse: Vec<f32>,
    expected: Vec<f32>,
    expected_rev: Vec<f32>,
    sample: Option<f32>,
    read: Option<ReadOutcome>,
    reverse_ok: bool,
    miss: Option<PageMiss>,
}

struct EvictCase {
    hot: MaterializedAudio,
    window: Vec<MaterializedAudio>,
    writer: AudioCacheWriter,
    cache: GraphCache,
    key: MaterializationKey,
    next: usize,
}

struct KeyCase {
    stale: MaterializedAudio,
    cache: GraphCache,
    keys: [MaterializationKey; 3],
}

struct UndoCase {
    cache: GraphCache,
    key: MaterializationKey,
    expected: Vec<f32>,
}

struct TypedCase {
    native: MaterializedAudio<I16Buf>,
    cache: TypedCache,
    key: MaterializationKey,
}

struct ConvertCase {
    cache: TypedCache,
    key: MaterializationKey,
}

struct SecondCase {
    first: MaterializedAudio<SampleBuffer>,
    cache: TypedCache,
    key: MaterializationKey,
    resident: usize,
}

struct DiskCase {
    writer: AudioCacheWriter,
    cache: GraphCache,
    key: MaterializationKey,
    next: usize,
    _root: TempDir,
}

fn spec() -> AudioSpec {
    AudioSpec::mono(NonZeroU32::new(consts::RATE_HZ).expect("nonzero 48 kHz"))
}

fn sample_at(frame: usize) -> f32 {
    let sample = u16::try_from(frame % 65_536).expect("ramp fits u16");
    f32::from(sample)
}

fn ramp(bias: usize) -> impl FnMut(usize, usize) -> Result<f32, CacheError> {
    move |frame, _| Ok(sample_at(frame + bias))
}

fn i16_ramp(frame: usize) -> Sample<i16> {
    let code = i16::try_from(frame % 16_384).expect("ramp fits i16");
    Sample::<i16>::new(code).expect("full-scale i16")
}

fn refuse_f32(_: usize, _: usize) -> Result<f32, CacheError> {
    panic!("undo hit must reuse resident PCM");
}

fn expected_ramp(frames: usize) -> Vec<f32> {
    (0..frames).map(sample_at).collect()
}

fn graph_cache(ram_bytes: usize, pools: bufpool::Pools) -> GraphCache {
    let scope = CancelScope::new(None);
    AudioCache::try_new::<f32>(
        AudioCacheConfig::new(ram_bytes, consts::PAGE),
        pools,
        &scope.token(),
    )
    .expect("graph cache")
}

fn graph_key(cache: &GraphCache, source_id: u64) -> MaterializationKey {
    cache
        .key(TrackScope::new(source_id), spec())
        .expect("graph key")
}

fn fill_ramp(cache: &mut GraphCache, key: &MaterializationKey, frames: usize) -> MaterializedAudio {
    cache
        .materialize(key, frames, &mut ramp(0))
        .expect("resident ramp")
}

fn channel0(audio: &MaterializedAudio, index: usize) -> &[f32] {
    audio
        .view(index)
        .expect("resident page")
        .channel(0)
        .expect("mono channel")
}

fn lookup_sample(audio: &MaterializedAudio, index: usize) -> f32 {
    let page = audio.reader().page(index).expect("resident lookup");
    page.channel(0).expect("mono lookup")[0]
}

fn copy_reverse(audio: &MaterializedAudio, output: &mut [f32]) -> bool {
    let reader = audio.reader();
    let pages = output.len().div_ceil(consts::PAGE);
    let mut written = 0;
    for index in (0..pages).rev() {
        let Ok(page) = reader.page(index) else {
            return false;
        };
        let Ok(channel) = page.channel(0) else {
            return false;
        };
        let valid = page.valid_frames();
        for sample in channel[..valid].iter().rev() {
            if written == output.len() {
                return false;
            }
            output[written] = *sample;
            written += 1;
        }
    }
    written == output.len()
}

fn prepare_resident() -> Resident {
    let mut cache = graph_cache(consts::READ_RAM, bufpool::pools());
    let key = graph_key(&cache, 1);
    let audio = fill_ramp(&mut cache, &key, consts::FRAMES);
    for index in 0..consts::PAGE_COUNT {
        assert_eq!(
            lookup_sample(&audio, index),
            sample_at(index * consts::PAGE)
        );
    }
    drop(cache);
    Resident { audio, cursor: 0 }
}

fn prepare_copy() -> CopyCase {
    let mut cache = graph_cache(consts::READ_RAM, bufpool::pools());
    let key = graph_key(&cache, 1);
    let audio = fill_ramp(&mut cache, &key, consts::FRAMES);
    let expected = expected_ramp(consts::FRAMES);
    let mut output = vec![0.0; consts::FRAMES];
    let read = audio
        .reader()
        .read_rt(0, 0, &mut output)
        .expect("forward copy");
    assert_eq!(read.frames, consts::FRAMES);
    assert_eq!(read.miss, None);
    assert_eq!(output, expected);
    drop(cache);
    CopyCase {
        audio,
        output: vec![0.0; consts::FRAMES],
        expected,
    }
}

fn prepare_reverse() -> CopyCase {
    let mut prepared = prepare_copy();
    let mut reversed = vec![0.0; consts::FRAMES];
    assert!(copy_reverse(&prepared.audio, &mut reversed));
    let mut expected_rev = prepared.expected.clone();
    expected_rev.reverse();
    assert_eq!(reversed, expected_rev);
    prepared.output = reversed;
    prepared.expected = expected_rev;
    prepared
}

fn prepare_guard() -> GuardCase {
    let copy = prepare_copy();
    let mut expected_rev = copy.expected.clone();
    expected_rev.reverse();
    GuardCase {
        audio: copy.audio,
        forward: vec![0.0; consts::FRAMES],
        reverse: vec![0.0; consts::FRAMES],
        expected: copy.expected,
        expected_rev,
        sample: None,
        read: None,
        reverse_ok: false,
        miss: None,
    }
}

fn inspect_guard(case: &GuardCase) {
    assert_eq!(case.sample, Some(sample_at(0)));
    let read = case.read.expect("guarded forward read");
    assert_eq!(read.frames, consts::FRAMES);
    assert_eq!(read.miss, None);
    assert_eq!(case.forward, case.expected);
    assert!(case.reverse_ok);
    assert_eq!(case.reverse, case.expected_rev);
    assert_eq!(
        case.miss.map(|miss| miss.page_index),
        Some(consts::PAGE_COUNT)
    );
}

fn run_guard(case: &mut GuardCase) {
    let GuardCase {
        audio,
        forward,
        reverse,
        sample,
        read,
        reverse_ok,
        miss,
        ..
    } = case;
    assert_no_alloc::assert_no_alloc(|| {
        *sample = audio
            .reader()
            .page(0)
            .ok()
            .and_then(|page| page.channel(0).ok())
            .map(|channel| channel[0]);
        *read = audio.reader().read_rt(0, 0, forward).ok();
        *reverse_ok = copy_reverse(audio, reverse);
        *miss = audio.reader().page(consts::PAGE_COUNT).err();
    });
}

fn churn_pools() -> bufpool::Pools {
    let bytes = PoolConfig::builder().max_buffers(32).build();
    let samples = PoolConfig::builder()
        .max_buffers(consts::CHURN_BUFFERS)
        .build();
    bufpool::pools_with(consts::CHURN_POOL, bytes, samples)
}

fn publish_page(case: &mut EvictCase) {
    let index = case.next;
    case.writer
        .write(&mut case.cache, index, consts::PAGE, None, &mut ramp(0))
        .expect("churn write");
    case.window
        .push(case.cache.pin(&case.key, index..index + 1).expect("window"));
    if case.window.len() > consts::WINDOW {
        drop(case.window.remove(0));
    }
    case.next += 1;
}

fn prepare_evict() -> EvictCase {
    let mut cache = graph_cache(consts::CHURN_RAM, churn_pools());
    let key = graph_key(&cache, 1);
    let writer = cache
        .writer(&key, CacheWritePolicy::Playback)
        .expect("churn writer");
    writer
        .write(&mut cache, 0, consts::PAGE, None, &mut ramp(0))
        .expect("hot page");
    let hot = cache.pin(&key, 0..1).expect("hot pin");
    writer
        .write(&mut cache, 1, consts::PAGE, None, &mut ramp(0))
        .expect("probe page");
    let mut case = EvictCase {
        hot,
        window: Vec::new(),
        writer,
        cache,
        key,
        next: 2,
    };
    assert!(case.cache.contains_page(&case.key, 1));
    while case.cache.contains_page(&case.key, 1) {
        publish_page(&mut case);
        assert!(case.next < 4_096, "eviction pressure");
    }
    assert_eq!(lookup_sample(&case.hot, 0), sample_at(0));
    assert!(!case.cache.contains_page(&case.key, 1));
    case
}

fn finish_evict(mut case: EvictCase) {
    assert_eq!(lookup_sample(&case.hot, 0), sample_at(0));
    case.window.clear();
    drop(case.hot);
    case.cache.collect();
    assert!(case.cache.resident_bytes() <= consts::CHURN_RAM);
    let peak = case.cache.pools().stats().peak_allocated_bytes;
    assert!(peak >= case.cache.resident_bytes());
    assert!(peak <= consts::CHURN_POOL);
    eprintln!(
        "pin_evict_15mb peak_allocated_bytes={peak} resident_bytes={}",
        case.cache.resident_bytes()
    );
}

fn prepare_keys() -> KeyCase {
    let mut cache = graph_cache(consts::READ_RAM, bufpool::pools());
    let keys = [
        cache.key(TrackScope::new(17), spec()).expect("base key"),
        cache
            .key(TrackScope::new(17).with_revision(1), spec())
            .expect("revision key"),
        cache
            .key(TrackScope::new(17).with_params_hash(9), spec())
            .expect("params key"),
    ];
    assert_ne!(keys[0], keys[1]);
    assert_ne!(keys[0], keys[2]);
    assert_ne!(keys[1], keys[2]);
    let stale = cache
        .materialize(&keys[0], consts::PAGE, &mut ramp(0))
        .expect("base content");
    assert_eq!(channel0(&stale, 0)[0], sample_at(0));
    KeyCase { stale, cache, keys }
}

fn admit_changed_keys(case: &mut KeyCase) -> [MaterializedAudio; 2] {
    [
        case.cache
            .materialize(
                std::hint::black_box(&case.keys[1]),
                consts::PAGE,
                &mut ramp(1_000),
            )
            .expect("revision content"),
        case.cache
            .materialize(
                std::hint::black_box(&case.keys[2]),
                consts::PAGE,
                &mut ramp(2_000),
            )
            .expect("params content"),
    ]
}

fn prepare_undo() -> UndoCase {
    let mut cache = graph_cache(consts::READ_RAM, bufpool::pools());
    let key = graph_key(&cache, 1);
    let first = fill_ramp(&mut cache, &key, consts::PAGE);
    let expected = channel0(&first, 0).to_vec();
    drop(first);
    let other = graph_key(&cache, 18);
    drop(fill_ramp(&mut cache, &other, consts::PAGE));
    let undo = cache
        .materialize(&key, consts::PAGE, &mut refuse_f32)
        .expect("undo hit");
    assert_eq!(channel0(&undo, 0), expected.as_slice());
    drop(undo);
    UndoCase {
        cache,
        key,
        expected,
    }
}

fn typed_pools() -> PoolRegion<TypedPools> {
    let cfg = PoolConfig::builder().max_buffers(8).build();
    TypedPools::builder(OverallBudget(consts::TYPED_RAM))
        .graph(cfg)
        .i16s(cfg)
        .build()
        .expect("typed pools")
}

fn typed_cache() -> TypedCache {
    let scope = CancelScope::new(None);
    AudioCache::try_new::<I16Key>(
        AudioCacheConfig::<Sample<i16>>::new(consts::TYPED_RAM, consts::PAGE),
        typed_pools(),
        &scope.token(),
    )
    .expect("typed cache")
}

fn typed_key(cache: &TypedCache) -> MaterializationKey {
    cache.key(TrackScope::new(1), spec()).expect("typed key")
}

fn prepare_typed() -> TypedCase {
    let mut cache = typed_cache();
    let key = typed_key(&cache);
    let native = cache
        .materialize(&key, consts::PAGE, &mut |frame, _| Ok(i16_ramp(frame)))
        .expect("typed native");
    let reused = cache
        .prepare::<I16Key>(&key, 0..1, ConversionPolicy::Exact)
        .expect("typed identity");
    let native_ptr = native
        .view(0)
        .expect("native page")
        .channel(0)
        .expect("native channel")
        .as_ptr();
    let reused_ptr = reused
        .view(0)
        .expect("reused page")
        .channel(0)
        .expect("reused channel")
        .as_ptr();
    assert_eq!(native_ptr, reused_ptr);
    drop(reused);
    TypedCase { native, cache, key }
}

fn prepare_convert() -> ConvertCase {
    let mut cache = typed_cache();
    let key = typed_key(&cache);
    drop(
        cache
            .materialize(&key, consts::PAGE, &mut |frame, _| Ok(i16_ramp(frame)))
            .expect("unconverted typed page"),
    );
    ConvertCase { cache, key }
}

fn prepare_second() -> SecondCase {
    let mut convert = prepare_convert();
    let first = convert
        .cache
        .prepare::<f32>(&convert.key, 0..1, ConversionPolicy::Exact)
        .expect("first conversion");
    let resident = convert.cache.resident_bytes();
    SecondCase {
        first,
        cache: convert.cache,
        key: convert.key,
        resident,
    }
}

fn disk_cache(root: &TempDir) -> GraphCache {
    let scope = CancelScope::new(None);
    let pools = bufpool::pools();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Disk {
            root: root.path().into(),
        })
        .max_bytes(consts::DISK_BYTES)
        .max_assets(consts::DISK_ASSETS)
        .cancel(scope.token())
        .into_config();
    let disk = AudioDisk::open(store, DiskRetentionPolicy::QuotaLru).expect("audio disk");
    let config = AudioCacheConfig::new(consts::DISK_RAM, consts::PAGE)
        .with_codec(DiskCodec::graph_f32())
        .with_disk(disk);
    AudioCache::try_new::<f32>(config, pools, &scope.token()).expect("disk cache")
}

fn prepare_disk() -> DiskCase {
    let root = tempfile::tempdir().expect("disk root");
    let mut cache = disk_cache(&root);
    let key = graph_key(&cache, 1);
    let writer = cache
        .writer(&key, CacheWritePolicy::BackgroundScan)
        .expect("scan writer");
    DiskCase {
        writer,
        cache,
        key,
        next: 0,
        _root: root,
    }
}

fn spill_page(case: &mut DiskCase) {
    let index = case.next;
    let status = case
        .writer
        .write(&mut case.cache, index, consts::PAGE, None, &mut ramp(0))
        .expect("disk spill");
    assert_eq!(status, WriteStatus::Disk(SpillStatus::Stored));
    case.next += 1;
}

fn evict_resident(case: &mut DiskCase) {
    case.cache.collect();
    let ram = case.cache.ram_bytes();
    case.cache
        .reserve_staging(ram.saturating_sub(1), CacheWritePolicy::Playback)
        .expect("staging pressure");
    case.cache
        .reserve_staging(0, CacheWritePolicy::Playback)
        .expect("staging release");
}

fn seed_disk_ring(case: &mut DiskCase) {
    for _ in 0..consts::DISK_RING {
        spill_page(case);
    }
    evict_resident(case);
}

fn prefetch_index(case: &DiskCase) -> usize {
    case.next % consts::DISK_RING
}

#[metabench::benchmark(
    AUDIO_CACHE_LOOKUP,
    "audio_cache",
    "resident_lookup",
    gungraun_setup = prepare_lookup
)]
#[bench::mono_48k(())]
fn lookup_case(mut prepared: Resident) -> Resident {
    let index = prepared.cursor % consts::PAGE_COUNT;
    prepared.cursor = prepared.cursor.wrapping_add(1);
    let sample = lookup_sample(
        std::hint::black_box(&prepared.audio),
        std::hint::black_box(index),
    );
    let _ = std::hint::black_box(sample);
    prepared
}

fn prepare_lookup(_: ()) -> Resident {
    prepare_resident()
}

#[metabench::benchmark(
    AUDIO_CACHE_SEQUENTIAL,
    "audio_cache",
    "sequential",
    gungraun_setup = prepare_sequential
)]
#[bench::mono_48k(())]
fn sequential_case(mut prepared: CopyCase) -> CopyCase {
    let read = prepared
        .audio
        .reader()
        .read_rt(0, 0, std::hint::black_box(&mut prepared.output))
        .expect("sequential copy");
    assert_eq!(
        read.frames,
        consts::FRAMES,
        "sequential copy fills the window"
    );
    assert!(read.miss.is_none(), "sequential copy stays miss-free");
    let _ = std::hint::black_box(read);
    prepared
}

fn prepare_sequential(_: ()) -> CopyCase {
    prepare_copy()
}

#[metabench::benchmark(
    AUDIO_CACHE_REVERSE,
    "audio_cache",
    "reverse",
    gungraun_setup = prepare_reverse_case
)]
#[bench::mono_48k(())]
fn reverse_case(mut prepared: CopyCase) -> CopyCase {
    assert!(copy_reverse(
        std::hint::black_box(&prepared.audio),
        std::hint::black_box(&mut prepared.output)
    ));
    prepared
}

fn prepare_reverse_case(_: ()) -> CopyCase {
    prepare_reverse()
}

#[metabench::benchmark(
    AUDIO_CACHE_RT_GUARD,
    "audio_cache",
    "rt_guard",
    gungraun_setup = prepare_guard_case,
    gungraun_teardown = inspect_guard_case
)]
#[bench::mono_48k(())]
fn guard_case(mut prepared: GuardCase) -> GuardCase {
    run_guard(&mut prepared);
    prepared
}

fn prepare_guard_case(_: ()) -> GuardCase {
    prepare_guard()
}

fn inspect_guard_case(case: GuardCase) {
    inspect_guard(&case);
    drop(case);
}

fn copy_bytes() -> Throughput {
    Throughput::Bytes(u64::try_from(consts::FRAMES * size_of::<f32>()).expect("copy bytes"))
}

fn bench_resident_reads(group: &mut BenchmarkGroup<'_, WallTime>) {
    let mut lookup = prepare_resident();
    group.throughput(Throughput::Elements(1));
    group.bench_function("resident_lookup/mono_48k", |b| {
        b.iter(|| {
            let index = lookup.cursor % consts::PAGE_COUNT;
            lookup.cursor = lookup.cursor.wrapping_add(1);
            std::hint::black_box(lookup_sample(
                std::hint::black_box(&lookup.audio),
                std::hint::black_box(index),
            ))
        });
    });

    let mut sequential = prepare_copy();
    group.throughput(copy_bytes());
    group.bench_function("sequential/mono_48k", |b| {
        b.iter(|| {
            let read = sequential
                .audio
                .reader()
                .read_rt(0, 0, std::hint::black_box(&mut sequential.output))
                .expect("sequential copy");
            assert_eq!(
                read.frames,
                consts::FRAMES,
                "sequential copy fills the window"
            );
            assert!(read.miss.is_none(), "sequential copy stays miss-free");
            std::hint::black_box(read)
        });
    });
    let read = sequential
        .audio
        .reader()
        .read_rt(0, 0, &mut sequential.output)
        .expect("sequential check");
    assert_eq!(read.frames, consts::FRAMES);
    assert_eq!(read.miss, None);
    assert_eq!(sequential.output, sequential.expected);

    let mut reverse = prepare_reverse();
    group.bench_function("reverse/mono_48k", |b| {
        b.iter(|| {
            assert!(
                copy_reverse(
                    std::hint::black_box(&reverse.audio),
                    std::hint::black_box(&mut reverse.output)
                ),
                "reverse copy fills the window"
            );
        });
    });
    assert!(copy_reverse(&reverse.audio, &mut reverse.output));
    assert_eq!(reverse.output, reverse.expected);

    let mut guard = prepare_guard();
    run_guard(&mut guard);
    group.throughput(Throughput::Elements(1));
    group.bench_function("rt_guard/mono_48k", |b| {
        b.iter(|| run_guard(&mut guard));
    });
    inspect_guard(&guard);
}

fn bench_eviction(group: &mut BenchmarkGroup<'_, WallTime>) {
    let mut evict = prepare_evict();
    group.throughput(Throughput::Elements(1));
    group.bench_function("pin_evict_15mb", |b| {
        b.iter(|| publish_page(&mut evict));
    });
    finish_evict(evict);
}

fn bench_admission(group: &mut BenchmarkGroup<'_, WallTime>) {
    let mut keys = prepare_keys();
    let admitted = admit_changed_keys(&mut keys);
    assert_eq!(channel0(&keys.stale, 0)[0], sample_at(0));
    assert_eq!(channel0(&admitted[0], 0)[0], sample_at(1_000));
    assert_eq!(channel0(&admitted[1], 0)[0], sample_at(2_000));
    assert_ne!(channel0(&admitted[0], 0)[0], channel0(&keys.stale, 0)[0]);
    assert_ne!(channel0(&admitted[1], 0)[0], channel0(&keys.stale, 0)[0]);
    assert_ne!(keys.keys[0], keys.keys[1]);
    drop(keys.cache);
    group.bench_function("content_invalidation", |b| {
        b.iter_batched_ref(
            prepare_keys,
            |case| std::hint::black_box(admit_changed_keys(case)),
            BatchSize::PerIteration,
        );
    });
}

fn bench_lru_undo(group: &mut BenchmarkGroup<'_, WallTime>) {
    let mut undo = prepare_undo();
    group.bench_function("lru_undo_hit", |b| {
        b.iter_with_large_drop(|| {
            undo.cache
                .materialize(
                    std::hint::black_box(&undo.key),
                    consts::PAGE,
                    &mut refuse_f32,
                )
                .expect("undo hit")
        });
    });
    let undo_audio = undo
        .cache
        .materialize(&undo.key, consts::PAGE, &mut refuse_f32)
        .expect("undo check");
    assert_eq!(channel0(&undo_audio, 0), undo.expected.as_slice());
}

fn bench_typed_conversion(group: &mut BenchmarkGroup<'_, WallTime>) {
    let mut typed = prepare_typed();
    group.bench_function("typed_identity", |b| {
        b.iter_with_large_drop(|| {
            typed
                .cache
                .prepare::<I16Key>(
                    std::hint::black_box(&typed.key),
                    0..1,
                    ConversionPolicy::Exact,
                )
                .expect("typed identity")
        });
    });
    let reused = typed
        .cache
        .prepare::<I16Key>(&typed.key, 0..1, ConversionPolicy::Exact)
        .expect("typed identity check");
    assert_eq!(
        typed
            .native
            .view(0)
            .expect("native page")
            .channel(0)
            .expect("native channel")
            .as_ptr(),
        reused
            .view(0)
            .expect("reused page")
            .channel(0)
            .expect("reused channel")
            .as_ptr()
    );
    eprintln!(
        "typed_identity peak_allocated_bytes={} resident_bytes={}",
        typed.cache.pools().stats().peak_allocated_bytes,
        typed.cache.resident_bytes()
    );

    let mut convert = prepare_convert();
    let converted = convert
        .cache
        .prepare::<f32>(&convert.key, 0..1, ConversionPolicy::Exact)
        .expect("first conversion check");
    {
        let page = converted.view(0).expect("converted page");
        assert_eq!(
            page.valid_frames(),
            consts::PAGE,
            "converted page is complete"
        );
        let expected: Vec<f32> = (0..consts::PAGE)
            .map(|frame| pcm16_to_f32(i16::try_from(frame % 16_384).expect("ramp fits i16")))
            .collect();
        assert_eq!(
            page.channel(0).expect("converted channel"),
            expected.as_slice(),
            "converted samples match the scalar reference"
        );
    }
    drop(converted);
    eprintln!(
        "typed_first_conversion peak_allocated_bytes={} resident_bytes={}",
        convert.cache.pools().stats().peak_allocated_bytes,
        convert.cache.resident_bytes()
    );

    group.bench_function("typed_first_conversion", |b| {
        b.iter_batched_ref(
            prepare_convert,
            |case| {
                case.cache
                    .prepare::<f32>(
                        std::hint::black_box(&case.key),
                        0..1,
                        ConversionPolicy::Exact,
                    )
                    .expect("first conversion")
            },
            BatchSize::PerIteration,
        );
    });

    let mut second = prepare_second();
    let again = second
        .cache
        .prepare::<f32>(&second.key, 0..1, ConversionPolicy::Exact)
        .expect("second check");
    assert_eq!(
        second
            .first
            .view(0)
            .expect("first page")
            .channel(0)
            .expect("first channel")
            .as_ptr(),
        again
            .view(0)
            .expect("second page")
            .channel(0)
            .expect("second channel")
            .as_ptr(),
        "second reader reuses the converted page"
    );
    assert_eq!(
        second.cache.resident_bytes(),
        second.resident,
        "second reader adds no resident bytes"
    );
    drop(again);
    group.bench_function("typed_second_reader", |b| {
        b.iter_with_large_drop(|| {
            second
                .cache
                .prepare::<f32>(
                    std::hint::black_box(&second.key),
                    0..1,
                    ConversionPolicy::Exact,
                )
                .expect("second conversion")
        });
    });
    eprintln!(
        "typed_second_reader peak_allocated_bytes={} resident_bytes={}",
        second.cache.pools().stats().peak_allocated_bytes,
        second.cache.resident_bytes()
    );
}

fn bench_disk(group: &mut BenchmarkGroup<'_, WallTime>) {
    let spill = RefCell::new(prepare_disk());
    group.bench_function("disk_spill", |b| {
        b.iter_batched_ref(
            || {
                let mut case = spill.borrow_mut();
                let case = &mut *case;
                if case.next >= consts::DISK_BATCH {
                    *case = prepare_disk();
                }
            },
            |()| {
                let mut case = spill.borrow_mut();
                let case = &mut *case;
                spill_page(case);
            },
            BatchSize::PerIteration,
        );
    });
    drop(spill);

    let prefetch = RefCell::new(prepare_disk());
    seed_disk_ring(&mut prefetch.borrow_mut());
    disk_prefetch::admit_disk_prefetch(&prefetch);
    group.bench_function("disk_prefetch", |b| {
        b.iter_batched_ref(
            || {
                let mut case = prefetch.borrow_mut();
                let case = &mut *case;
                evict_resident(case);
                let index = prefetch_index(case);
                assert!(!case.cache.contains_page(&case.key, index));
                case.next += 1;
                index
            },
            |index| {
                let mut case = prefetch.borrow_mut();
                let case = &mut *case;
                let loaded = case
                    .cache
                    .prefetch(
                        std::hint::black_box(&case.key),
                        [std::hint::black_box(*index)],
                    )
                    .expect("disk prefetch");
                assert_eq!(loaded, 1);
                loaded
            },
            BatchSize::PerIteration,
        );
    });
    drop(prefetch);
    disk_prefetch::bench_directional_prefetch(group);
}

/// A checked `f64 -> f32` narrowing with the production rounding law.
fn narrow(value: f64) -> f32 {
    Sample::<f64>::new(value)
        .and_then(|sample| sample.try_convert::<Sample<f32>, _>(RoundNearest))
        .expect("a finite click operand fits f32")
        .get()
}

fn split(value: f64) -> [f32; 3] {
    let head = narrow(value);
    let rest = value - f64::from(head);
    let middle = narrow(rest);
    let tail = rest - f64::from(middle);
    [head, middle, narrow(tail)]
}

fn join(planes: &[&[f32]; 3], index: usize) -> f64 {
    let part = |plane: usize| planes[plane].get(index).copied().unwrap_or_default();
    f64::from(part(0)) + f64::from(part(1)) + f64::from(part(2))
}

fn elapsed_of(frame: usize) -> f64 {
    f64::from(u32::try_from(frame).unwrap_or(u32::MAX))
}

/// The envelope of one click in frames, and the tone and duck it holds at
/// each elapsed frame.
struct ClickFrames {
    attack: f64,
    decay: f64,
    hold: f64,
    release: f64,
}

impl ClickFrames {
    fn new(rate: f64) -> Self {
        Self {
            attack: (consts::CLICK_ATTACK_SECONDS * rate).round().max(1.0),
            decay: (consts::CLICK_DECAY_SECONDS * rate).round().max(1.0),
            hold: (consts::CLICK_HOLD_SECONDS * rate).round(),
            release: (consts::CLICK_RELEASE_SECONDS * rate).round().max(1.0),
        }
    }

    fn total(&self) -> f64 {
        self.attack + self.decay + self.hold + self.release
    }

    fn frame_count(&self) -> usize {
        let mut count = 0;
        while elapsed_of(count) < self.total() {
            count += 1;
        }
        count
    }

    fn at(&self, elapsed: f64, from: f64) -> (f64, f64) {
        let fallen = elapsed - self.attack;
        let released = fallen - self.decay - self.hold;
        if elapsed < self.attack {
            let rise = 0.5 * (1.0 - (PI * elapsed / self.attack).cos());
            (rise, from.mul_add(1.0 - rise, rise))
        } else if fallen < self.decay {
            (0.5 * (1.0 + (PI * fallen / self.decay).cos()), 1.0)
        } else if released < 0.0 {
            (0.0, 1.0)
        } else if released < self.release {
            (0.0, 0.5 * (1.0 + (PI * released / self.release).cos()))
        } else {
            (0.0, 0.0)
        }
    }
}

/// The duck the callback derives from the pinned tone and duck operands.
fn duck_branch(frames: &ClickFrames, elapsed: f64, tone: f64, duck: f64, from: f64) -> f64 {
    let fallen = elapsed - frames.attack;
    let released = fallen - frames.decay - frames.hold;
    if elapsed < frames.attack {
        from.mul_add(1.0 - tone, tone)
    } else if fallen < frames.decay || released < 0.0 {
        1.0
    } else if released < frames.release {
        duck
    } else {
        0.0
    }
}

fn click_peak(downbeat: bool, level: f32) -> f64 {
    let peak = f64::from(level);
    if downbeat {
        peak
    } else {
        peak * consts::CLICK_BEAT_RATIO
    }
}

/// The click and the gain of one frame, synthesized per frame.
fn click_frame(
    downbeat: bool,
    elapsed: f64,
    rate: f64,
    frames: &ClickFrames,
    level: f32,
    from: f64,
) -> (f32, f32) {
    let hz = if downbeat {
        consts::CLICK_DOWNBEAT_HZ
    } else {
        consts::CLICK_BEAT_HZ
    };
    let sine = (TAU * (elapsed * (hz / rate)).fract()).sin();
    let (tone, duck) = frames.at(elapsed, from);
    (
        narrow(click_peak(downbeat, level) * sine * tone),
        narrow(1.0 - consts::CLICK_DEPTH * duck),
    )
}

struct MaterializedClick {
    audio: MaterializedAudio,
    base: Vec<f32>,
    out: Vec<f32>,
    downbeat: bool,
    total: usize,
}

struct SynthesizedClick {
    base: Vec<f32>,
    out: Vec<f32>,
    downbeat: bool,
}

fn click_cache(frames: usize) -> GraphCache {
    let scope = CancelScope::new(None);
    AudioCache::try_new::<f32>(
        AudioCacheConfig::new(consts::READ_RAM, frames),
        bufpool::pools(),
        &scope.token(),
    )
    .expect("click cache")
}

fn prepare_materialized_click(
    downbeat: bool,
    rate: f64,
    frames: &ClickFrames,
) -> MaterializedClick {
    let total = frames.frame_count();
    let mut cache = click_cache(total);
    let spec = AudioSpec::new(
        ChannelLayout::unspecified(12),
        NonZeroU32::new(consts::RATE_HZ).expect("nonzero 48 kHz"),
    );
    let key = cache
        .key(TrackScope::new(if downbeat { 2 } else { 1 }), spec)
        .expect("click key");
    let audio = cache
        .materialize(&key, total, &mut |frame, channel| {
            let elapsed = elapsed_of(frame);
            let operand = match channel / 3 {
                0 => (TAU * (elapsed * (consts::CLICK_BEAT_HZ / rate)).fract()).sin(),
                1 => (TAU * (elapsed * (consts::CLICK_DOWNBEAT_HZ / rate)).fract()).sin(),
                2 => frames.at(elapsed, 0.0).0,
                _ => frames.at(elapsed, 0.0).1,
            };
            Ok(split(operand)[channel % 3])
        })
        .expect("materialized click");
    drop(cache);
    MaterializedClick {
        audio,
        base: vec![0.25; consts::CLICK_BLOCK],
        out: vec![0.0; consts::CLICK_BLOCK],
        downbeat,
        total,
    }
}

fn prepare_synthesized_click(downbeat: bool) -> SynthesizedClick {
    SynthesizedClick {
        base: vec![0.25; consts::CLICK_BLOCK],
        out: vec![0.0; consts::CLICK_BLOCK],
        downbeat,
    }
}

fn render_materialized_click(
    case: &mut MaterializedClick,
    start: usize,
    frames: &ClickFrames,
    level: f32,
) {
    let reader = case.audio.reader();
    let page = reader.page(0).expect("pinned click page");
    let head = if case.downbeat { 3 } else { 0 };
    let sine = [
        page.channel(head).expect("sine head"),
        page.channel(head + 1).expect("sine middle"),
        page.channel(head + 2).expect("sine tail"),
    ];
    let tone = [
        page.channel(6).expect("tone head"),
        page.channel(7).expect("tone middle"),
        page.channel(8).expect("tone tail"),
    ];
    let duck_planes = [
        page.channel(9).expect("duck head"),
        page.channel(10).expect("duck middle"),
        page.channel(11).expect("duck tail"),
    ];
    let peak = click_peak(case.downbeat, level);
    for (index, slot) in case.out.iter_mut().enumerate() {
        let frame = (start + index) % case.total;
        let sine = join(&sine, frame);
        let tone = join(&tone, frame);
        let duck = duck_branch(
            frames,
            elapsed_of(frame),
            tone,
            join(&duck_planes, frame),
            0.0,
        );
        *slot = case.base[index].mul_add(
            narrow(1.0 - consts::CLICK_DEPTH * duck),
            narrow(peak * sine * tone),
        );
    }
}

fn render_synthesized_click(
    case: &mut SynthesizedClick,
    start: usize,
    total: usize,
    rate: f64,
    frames: &ClickFrames,
    level: f32,
) {
    for (index, slot) in case.out.iter_mut().enumerate() {
        let (click, gain) = click_frame(
            case.downbeat,
            elapsed_of((start + index) % total),
            rate,
            frames,
            level,
            0.0,
        );
        *slot = case.base[index].mul_add(gain, click);
    }
}

fn bench_materialized_click(group: &mut BenchmarkGroup<'_, WallTime>) {
    let rate = f64::from(consts::RATE_HZ);
    let frames = ClickFrames::new(rate);
    let total = frames.frame_count();
    group.throughput(Throughput::Elements(
        u64::try_from(consts::CLICK_BLOCK).expect("block frames"),
    ));
    for (label, downbeat) in [("beat", false), ("downbeat", true)] {
        for level in [consts::CLICK_LEVEL, 0.5] {
            let mut materialized = prepare_materialized_click(downbeat, rate, &frames);
            let mut synthesized = prepare_synthesized_click(downbeat);
            let mut start = 0;
            while start < total {
                let span = consts::CLICK_BLOCK.min(total - start);
                let mut pinned = vec![0.0; span];
                let mut per_frame = vec![0.0; span];
                materialized.out.clear();
                materialized.out.resize(span, 0.0);
                synthesized.out.clear();
                synthesized.out.resize(span, 0.0);
                materialized.base.clear();
                materialized.base.resize(span, 0.25);
                synthesized.base.clear();
                synthesized.base.resize(span, 0.25);
                assert_no_alloc::assert_no_alloc(|| {
                    render_materialized_click(&mut materialized, start, &frames, level);
                    render_synthesized_click(&mut synthesized, start, total, rate, &frames, level);
                });
                pinned.copy_from_slice(&materialized.out);
                per_frame.copy_from_slice(&synthesized.out);
                assert!(
                    pinned
                        .iter()
                        .zip(&per_frame)
                        .all(|(a, b)| a.to_bits() == b.to_bits()),
                    "a materialized {label} click at {level} matches per-frame synthesis"
                );
                start += span;
            }
            materialized.base.clear();
            materialized.base.resize(consts::CLICK_BLOCK, 0.25);
            materialized.out.clear();
            materialized.out.resize(consts::CLICK_BLOCK, 0.0);
            synthesized.base.clear();
            synthesized.base.resize(consts::CLICK_BLOCK, 0.25);
            synthesized.out.clear();
            synthesized.out.resize(consts::CLICK_BLOCK, 0.0);
            let mut pinned_start = 0;
            group.bench_function(
                format!("materialized_click/{label}/{level}/materialized"),
                |b| {
                    b.iter(|| {
                        assert_no_alloc::assert_no_alloc(|| {
                            render_materialized_click(
                                std::hint::black_box(&mut materialized),
                                pinned_start,
                                &frames,
                                level,
                            );
                        });
                        pinned_start = (pinned_start + 1) % total;
                        std::hint::black_box(&materialized.out);
                    });
                },
            );
            let mut per_frame_start = 0;
            group.bench_function(
                format!("materialized_click/{label}/{level}/per_frame"),
                |b| {
                    b.iter(|| {
                        assert_no_alloc::assert_no_alloc(|| {
                            render_synthesized_click(
                                std::hint::black_box(&mut synthesized),
                                per_frame_start,
                                total,
                                rate,
                                &frames,
                                level,
                            );
                        });
                        per_frame_start = (per_frame_start + 1) % total;
                        std::hint::black_box(&synthesized.out);
                    });
                },
            );
        }
    }
}

fn criterion_benchmarks(c: &mut Criterion) {
    let mut group = c.benchmark_group(consts::GROUP);
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(1));
    bench_resident_reads(&mut group);
    bench_eviction(&mut group);
    bench_admission(&mut group);
    bench_lru_undo(&mut group);
    bench_typed_conversion(&mut group);
    bench_disk(&mut group);
    bench_materialized_click(&mut group);
    group.finish();
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [
        AUDIO_CACHE_LOOKUP,
        AUDIO_CACHE_SEQUENTIAL,
        AUDIO_CACHE_REVERSE,
        AUDIO_CACHE_RT_GUARD
    ],
    allocator = assert_no_alloc::AllocDisabler,
);
