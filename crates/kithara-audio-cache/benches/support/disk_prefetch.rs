use std::{cell::RefCell, hint::black_box};

use criterion::{BatchSize, BenchmarkGroup, Throughput, measurement::WallTime};
use kithara_audio_cache::{AudioCacheWriter, CacheWritePolicy, MaterializationKey, WriteStatus};
use kithara_test_utils::bufpool;

use super::{
    DiskCase, GraphCache, consts, evict_resident, graph_cache, graph_key, prefetch_index,
    prepare_disk, ramp, sample_at, seed_disk_ring,
};

const WINDOW: usize = 3;

struct RamCase {
    writer: AudioCacheWriter,
    cache: GraphCache,
    key: MaterializationKey,
    next: usize,
}

fn window_indices(base: usize, reverse: bool) -> [usize; WINDOW] {
    let forward = [
        base % consts::DISK_RING,
        (base + 1) % consts::DISK_RING,
        (base + 2) % consts::DISK_RING,
    ];
    if reverse {
        [forward[2], forward[1], forward[0]]
    } else {
        forward
    }
}

fn ram_only_case() -> RamCase {
    let mut cache = graph_cache(consts::DISK_RAM, bufpool::pools());
    let key = graph_key(&cache, 1);
    let writer = cache
        .writer(&key, CacheWritePolicy::Playback)
        .expect("playback writer");
    RamCase {
        writer,
        cache,
        key,
        next: 0,
    }
}

fn publish_ram_page(case: &mut RamCase) {
    let index = case.next;
    let status = case
        .writer
        .write(&mut case.cache, index, consts::PAGE, None, &mut ramp(0))
        .expect("ram publish");
    assert_eq!(status, WriteStatus::Resident, "playback admits to RAM");
    case.next += 1;
}

fn evict_ram_resident(case: &mut RamCase) {
    case.cache.collect();
    let ram = case.cache.ram_bytes();
    case.cache
        .reserve_staging(ram.saturating_sub(1), CacheWritePolicy::Playback)
        .expect("staging pressure");
    case.cache
        .reserve_staging(0, CacheWritePolicy::Playback)
        .expect("staging release");
}

fn seed_ram_ring(case: &mut RamCase) {
    for _ in 0..consts::DISK_RING {
        publish_ram_page(case);
    }
    evict_ram_resident(case);
}

fn window_throughput() -> Throughput {
    Throughput::Elements(u64::try_from(WINDOW).expect("window pages"))
}

fn bench_disk_direction(
    group: &mut BenchmarkGroup<'_, WallTime>,
    name: &str,
    reverse: bool,
    fixture: &RefCell<DiskCase>,
) {
    group.throughput(window_throughput());
    group.bench_function(name, |b| {
        b.iter_batched_ref(
            || {
                let mut case = fixture.borrow_mut();
                let case = &mut *case;
                evict_resident(case);
                let indices = window_indices(prefetch_index(case), reverse);
                for index in indices {
                    assert!(
                        !case.cache.contains_page(&case.key, index),
                        "directional prefetch starts cold"
                    );
                }
                case.next += 1;
                indices
            },
            |indices| {
                let mut case = fixture.borrow_mut();
                let case = &mut *case;
                let loaded = case
                    .cache
                    .prefetch(black_box(&case.key), black_box(*indices))
                    .expect("directional prefetch");
                assert_eq!(loaded, WINDOW, "directional prefetch loads the window");
                loaded
            },
            BatchSize::PerIteration,
        );
    });
}

fn bench_ram_only(group: &mut BenchmarkGroup<'_, WallTime>, fixture: &RefCell<RamCase>) {
    group.throughput(window_throughput());
    group.bench_function("ram_only_prefetch", |b| {
        b.iter_batched_ref(
            || {
                let mut case = fixture.borrow_mut();
                let case = &mut *case;
                let indices = window_indices(case.next, false);
                for index in indices {
                    let status = case
                        .writer
                        .write(&mut case.cache, index, consts::PAGE, None, &mut ramp(0))
                        .expect("ram window publish");
                    assert_eq!(status, WriteStatus::Resident, "playback admits to RAM");
                }
                for index in indices {
                    assert!(
                        case.cache.contains_page(&case.key, index),
                        "ram-only window is resident"
                    );
                }
                case.next += 1;
                indices
            },
            |indices| {
                let mut case = fixture.borrow_mut();
                let case = &mut *case;
                let loaded = case
                    .cache
                    .prefetch(black_box(&case.key), black_box(*indices))
                    .expect("ram-only prefetch");
                assert_eq!(loaded, 0, "resident hits load nothing");
                loaded
            },
            BatchSize::PerIteration,
        );
    });
}

pub(super) fn admit_disk_prefetch(fixture: &RefCell<DiskCase>) {
    let mut case = fixture.borrow_mut();
    let case = &mut *case;
    evict_resident(case);
    let index = prefetch_index(case);
    assert!(
        !case.cache.contains_page(&case.key, index),
        "prefetch starts cold"
    );
    assert_eq!(
        case.cache
            .prefetch(&case.key, [index])
            .expect("prefetch check"),
        1
    );
    let loaded = case
        .cache
        .pin(&case.key, index..index + 1)
        .expect("prefetched pin");
    let page = loaded.reader().page(index).expect("prefetched page");
    assert_eq!(
        page.valid_frames(),
        consts::PAGE,
        "prefetched page is complete"
    );
    let expected: Vec<f32> = (0..consts::PAGE)
        .map(|offset| sample_at(index * consts::PAGE + offset))
        .collect();
    assert_eq!(
        page.channel(0).expect("prefetched channel"),
        expected.as_slice(),
        "prefetched page matches the ramp"
    );
    drop(loaded);
}

pub(super) fn bench_directional_prefetch(group: &mut BenchmarkGroup<'_, WallTime>) {
    let disk = RefCell::new(prepare_disk());
    seed_disk_ring(&mut disk.borrow_mut());
    bench_disk_direction(group, "disk_prefetch_forward", false, &disk);
    bench_disk_direction(group, "disk_prefetch_reverse", true, &disk);

    let ram = RefCell::new(ram_only_case());
    seed_ram_ring(&mut ram.borrow_mut());
    bench_ram_only(group, &ram);
}
