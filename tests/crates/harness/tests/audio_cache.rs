use std::num::NonZeroU32;

use ::kithara::{platform::sync::mpsc::channel, signal::AudioSpec};
use kithara_audio_cache::{
    AudioCache, AudioCacheConfig, CacheError, MaterializedAudio, ReadOutcome, TrackScope,
};
use kithara_test_utils::{bufpool::pools, cancel_token, kithara};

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

#[cfg(rtsan)]
mod controls {
    use std::{env, fs::File, hint::black_box, io::Read, process::Command};

    use kithara_test_utils::kithara;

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
        const VAR: &str = "KITHARA_AUDIO_CACHE_NEGATIVE_CONTROL";
        let exe = env::current_exe().expect("exe");
        if let Ok(mode) = env::var(VAR) {
            let mut file = File::open(exe).expect("test binary");
            let mut slot = (mode == "drop").then(|| Box::new(1));
            return negative(&mode, black_box(&mut slot), &mut file);
        }
        for mode in ["allocation", "blocking", "drop"] {
            let out = Command::new(&exe)
                .args(["audio_cache_negative_controls", "--nocapture"])
                .env(VAR, mode)
                .output()
                .expect("run");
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
