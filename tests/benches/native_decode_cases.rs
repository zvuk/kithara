#[cfg(unix)]
#[path = "support/native_decode.rs"]
mod workload;
#[cfg(unix)]
use std::{io::Write as _, path::Path};

#[cfg(unix)]
use criterion::{BenchmarkId, Criterion};
#[cfg(unix)]
use tempfile::NamedTempFile;
#[cfg(unix)]
use workload::Workload;

#[cfg(unix)]
fn prepare(work: Workload) -> (Workload, NamedTempFile) {
    let mut input = NamedTempFile::new().expect("benchmark input file");
    input
        .write_all(kithara_test_fixtures::integration_fixtures::audio_wav_44100())
        .expect("prepared WAV");
    (work, input)
}
#[cfg(unix)]
fn action(work: Workload, path: &Path) -> serde_json::Value {
    workload::execute(work, path, None).expect("complete native decode")
}

#[cfg(unix)]
#[metabench::benchmark(NATIVE_DECODE,"native_decode","case",gungraun_setup=prepare)]
#[bench::factory_file(Workload::FactoryFile)]
#[bench::factory_memory(Workload::FactoryMemory)]
#[bench::direct_file(Workload::DirectFile)]
#[bench::direct_memory(Workload::DirectMemory)]
#[cfg(unix)]
fn native_decode((work, input): (Workload, NamedTempFile)) -> serde_json::Value {
    action(work, input.path())
}

#[cfg(unix)]
fn criterion_benchmarks(c: &mut Criterion) {
    let mut group = c.benchmark_group("native_decode");
    for work in Workload::ALL
        .into_iter()
        .filter(|w| !matches!(w, Workload::Apple | Workload::Yuby))
    {
        let (_, input) = prepare(work);
        let id = work
            .id()
            .strip_prefix("native_decode/case/")
            .expect("shared ID prefix");
        group.bench_function(BenchmarkId::new("case", id), |b| {
            b.iter(|| action(work, input.path()));
        });
    }
    group.finish();
}
#[cfg(unix)]
metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [NATIVE_DECODE],
    allocator = std::alloc::System
);

#[cfg(not(unix))]
fn main() {
    eprintln!("native decode observation unavailable on this platform");
    std::process::exit(2);
}
