use std::num::NonZeroU32;

use ::kithara::{
    assets::{AssetStore, StorageBackend},
    platform::{CancelScope, sync::mpsc::channel},
    signal::AudioSpec,
};
use kithara_audio_cache::{
    AudioCache, AudioCacheConfig, AudioDisk, CacheError, CacheWritePolicy, DiskCodec,
    DiskRetentionPolicy, MaterializationKey, MaterializedAudio, ReadOutcome, TrackScope,
    WriteStatus,
};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    cancel_token, kithara,
};

#[kithara::rtsan_forbid_blocking]
fn callback(audio: &MaterializedAudio, output: &mut [f32]) -> Result<ReadOutcome, CacheError> {
    audio.reader().read_rt(0, 4, output)
}

fn check(audio: &MaterializedAudio, first: f32, frames: usize) {
    let mut output = [-1.; 16];
    let read = callback(audio, &mut output).expect("valid read");
    assert_eq!(read.frames, frames);
    assert_eq!(
        read.miss.expect("missing page").page_index,
        (4 + frames) / 8
    );
    for (index, sample) in (0_u8..).zip(&output[..frames]) {
        assert_eq!(*sample, first + f32::from(index));
    }
    assert!(output[frames..].iter().all(|sample| *sample == -1.));
}

#[kithara::test(native)]
fn audio_cache_concurrent_generation_handoff_and_retirement() {
    let cfg = AudioCacheConfig::new(1024, 8);
    let mut cache = AudioCache::try_new::<f32>(cfg, pools(), &cancel_token()).expect("cache");
    let spec = AudioSpec::mono(NonZeroU32::new(48_000).expect("rate"));
    let [old, new] = [0_u8, 1].map(|revision| {
        let scope = TrackScope::new(1).with_revision(u64::from(revision));
        let key = cache.key(scope, spec).expect("key");
        let mut ramp = |f, _| Ok(f32::from(revision * 100 + u8::try_from(f).expect("frame")));
        cache.materialize(&key, 16, &mut ramp).expect("PCM")
    });
    let key = cache.key(TrackScope::new(1), spec).expect("old");
    let partial = cache.pin(&key, 0..1).expect("first page");
    check(&partial, 4., 4);
    std::thread::scope(|s| {
        let ((seen, ready), (send, receive)) = (channel(), channel());
        let previous = &old;
        s.spawn(move || {
            check(previous, 4., 12);
            seen.send(()).expect("read old");
            let current = receive.recv().expect("handoff");
            check(previous, 4., 12);
            check(current, 104., 12);
        });
        ready.recv().expect("reader ready");
        cache.evict_source(1);
        cache.collect();
        assert_eq!(cache.resident_bytes(), 32 * size_of::<f32>());
        send.send(&new).expect("publish");
    });
    drop((old, new));
    cache.collect();
    assert_eq!(cache.resident_bytes(), 8 * size_of::<f32>());
    check(&partial, 4., 4);
    drop(partial);
    cache.collect();
    assert_eq!(cache.resident_bytes(), 0);
}

#[kithara::rtsan_forbid_blocking]
fn callback_at(
    audio: &MaterializedAudio,
    start: usize,
    output: &mut [f32],
) -> Result<ReadOutcome, CacheError> {
    audio.reader().read_rt(0, start, output)
}

fn disk_fixture(
    root: &tempfile::TempDir,
    scope: &CancelScope,
) -> (AudioCache<TestPools>, MaterializationKey) {
    let pools = pools();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Disk {
            root: root.path().into(),
        })
        .max_bytes(1 << 20)
        .max_assets(16)
        .cancel(scope.token())
        .into_config();
    let disk = AudioDisk::open(store, DiskRetentionPolicy::QuotaLru).expect("audio disk");
    let cfg = AudioCacheConfig::new(1_024, 8)
        .with_codec(DiskCodec::graph_f32())
        .with_disk(disk);
    let cache = AudioCache::try_new::<f32>(cfg, pools, &scope.token()).expect("disk cache");
    let spec = AudioSpec::mono(NonZeroU32::new(48_000).expect("rate"));
    let key = cache.key(TrackScope::new(1), spec).expect("key");
    (cache, key)
}

fn publish_disk_pages(cache: &mut AudioCache<TestPools>, key: &MaterializationKey) {
    let playback = cache
        .writer(key, CacheWritePolicy::Playback)
        .expect("playback writer");
    let mut ramp = |frame, _| Ok(f32::from(u8::try_from(frame % 256).expect("frame")));
    for index in 0..2 {
        assert_eq!(
            playback
                .write(cache, index, 8, None, &mut ramp)
                .expect("resident page"),
            WriteStatus::Resident,
            "playback admits the page to RAM"
        );
    }
    assert!(cache.contains_page(key, 0), "page zero starts resident");
    assert!(cache.contains_page(key, 1), "page one starts resident");
}

fn evict_all_resident(cache: &mut AudioCache<TestPools>) {
    cache.collect();
    let ram = cache.ram_bytes();
    cache
        .reserve_staging(ram.saturating_sub(1), CacheWritePolicy::Playback)
        .expect("staging pressure");
    cache
        .reserve_staging(0, CacheWritePolicy::Playback)
        .expect("staging release");
}

fn assert_disk_evicted_miss(cache: &mut AudioCache<TestPools>, key: &MaterializationKey) {
    assert_eq!(cache.prefetch(key, [0]).expect("resident restore"), 1);
    assert!(cache.contains_page(key, 0));
    assert!(!cache.contains_page(key, 1));
    let pinned = cache.pin(key, 0..2).expect("partially resident window");
    assert!(pinned.view(1).is_none());
    let mut output = [-1.; 8];
    let resident = callback_at(&pinned, 0, &mut output).expect("resident read");
    assert_eq!(resident.frames, 8);
    assert!(resident.miss.is_none());
    for (index, sample) in (0_u8..).zip(&output[..8]) {
        assert_eq!(*sample, f32::from(index));
    }
    let mut evicted_output = [-1.; 8];
    let evicted = callback_at(&pinned, 8, &mut evicted_output).expect("evicted read");
    assert_eq!(evicted.frames, 0);
    assert_eq!(evicted.miss.expect("disk page miss").page_index, 1);
    assert!(evicted_output.iter().all(|sample| *sample == -1.));
}

fn assert_restored_read(cache: &mut AudioCache<TestPools>, key: &MaterializationKey) {
    assert_eq!(cache.prefetch(key, [1]).expect("disk restore"), 1);
    assert!(cache.contains_page(key, 1));
    let restored = cache.pin(key, 0..2).expect("restored pin");
    let mut output = [-1.; 8];
    let full = callback_at(&restored, 8, &mut output).expect("restored read");
    assert_eq!(full.frames, 8);
    assert!(full.miss.is_none());
    for (index, sample) in (0_u8..).zip(&output[..8]) {
        assert_eq!(*sample, f32::from(index) + 8.0);
    }
}

#[kithara::test(native)]
fn audio_cache_disk_evicted_page_misses_without_blocking() {
    let root = tempfile::tempdir().expect("disk root");
    let scope = CancelScope::new(None);
    let (mut cache, key) = disk_fixture(&root, &scope);
    publish_disk_pages(&mut cache, &key);
    evict_all_resident(&mut cache);
    assert!(!cache.contains_page(&key, 0));
    assert!(!cache.contains_page(&key, 1));
    assert_disk_evicted_miss(&mut cache, &key);
    assert_restored_read(&mut cache, &key);
}

#[cfg(rtsan)]
mod controls {
    use std::{env, fs::File, hint::black_box, io::Read};

    use ::kithara::platform::time::WallInstant;
    use kithara_test_utils::kithara;

    use crate::negative_control;

    #[kithara::rtsan_forbid_blocking]
    fn negative(mode: &str, value: &mut Option<Box<u64>>, file: &mut File) {
        match mode {
            "allocation" => *value = Some(Box::new(1)),
            "blocking" => file.read_exact(&mut [0]).expect("read"),
            _ => drop(value.take()),
        }
    }

    #[kithara::test(native, flash(false))]
    fn audio_cache_negative_controls() {
        const TEST: &str = "audio_cache::controls::audio_cache_negative_controls";
        const VAR: &str = "KITHARA_AUDIO_CACHE_NEGATIVE_CONTROL";
        let exe = env::current_exe().expect("exe");
        if let Ok(mode) = env::var(VAR) {
            let mut file = File::open(exe).expect("test binary");
            let mut slot = (mode == "drop").then(|| Box::new(1));
            return negative(&mode, black_box(&mut slot), &mut file);
        }
        let started = WallInstant::now();
        for mode in ["allocation", "blocking", "drop"] {
            let out = negative_control::run(&exe, TEST, VAR, mode, started);
            let report = String::from_utf8_lossy(&out.stderr);
            let operation = match mode {
                "allocation" => [
                    "malloc",
                    "calloc",
                    "realloc",
                    "aligned_alloc",
                    "posix_memalign",
                    "operator new",
                    "operator new[]",
                    "__rust_alloc",
                    "__rust_realloc",
                ]
                .iter()
                .any(|name| {
                    let call = format!(
                        "Intercepted call to real-time unsafe function `{name}` in real-time \
                         context!"
                    );
                    report.contains(&call)
                }),
                "blocking" => report.contains(
                    "Intercepted call to real-time unsafe function `read` in real-time context!",
                ),
                "drop" => report.contains(
                    "Intercepted call to real-time unsafe function `free` in real-time context!",
                ),
                _ => false,
            };
            let caught = !out.status.success()
                && report.contains("ERROR: RealtimeSanitizer: unsafe-library-call")
                && operation
                && !report.contains("SEGV on unknown address")
                && !report.contains("RealtimeSanitizer: ABRT");
            assert!(caught, "{mode}: {report}");
        }
    }
}
