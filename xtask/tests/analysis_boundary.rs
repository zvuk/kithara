use std::{fs, path::PathBuf, process::Command};

#[test]
fn reader_dependency_closure_excludes_playback_dsp_fft_nn_and_gpu() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask workspace root")
        .to_path_buf();
    let consumer = tempfile::tempdir().expect("standalone reader directory");
    fs::create_dir(consumer.path().join("src")).expect("consumer source directory");
    fs::write(consumer.path().join("src/lib.rs"), "").expect("consumer library");
    fs::write(
        consumer.path().join("Cargo.toml"),
        format!(
            "[package]\nname = \"analysis-reader-boundary\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\
             [workspace]\nresolver = \"2\"\n\
             [dependencies]\nkithara-analysis = {{ path = {:?}, default-features = false }}\n",
            root.join("crates/kithara-analysis")
        ),
    )
    .expect("standalone reader manifest");
    fs::copy(root.join("Cargo.lock"), consumer.path().join("Cargo.lock"))
        .expect("reuse locked dependency versions");
    let output = Command::new("cargo")
        .current_dir(&root)
        .args(["tree", "--offline", "--manifest-path"])
        .arg(consumer.path().join("Cargo.toml"))
        .args([
            "--target",
            "all",
            "--edges",
            "normal,build",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ])
        .output()
        .expect("resolve standalone reader normal/build closure");
    assert!(
        output.status.success(),
        "reader dependency graph: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let tree = String::from_utf8(output.stdout).expect("UTF-8 dependency tree");
    let packages: Vec<_> = tree
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert!(packages.contains(&"kithara-analysis"));
    assert!(packages.contains(&"kithara-workspace-hack"));
    for package in packages {
        assert!(
            ![
                "firewheel",
                "cpal",
                "fixed-resample",
                "kithara-audio",
                "kithara-dsp",
                "kithara-effects",
                "kithara-host",
                "kithara-output",
                "kithara-play",
                "kithara-render",
                "kithara-resampler",
                "kithara-stretch",
                "kithara-warp",
                "symphonia",
                "realfft",
                "rustfft",
                "rubato",
                "rten",
                "ort",
                "wgpu",
                "naga",
                "cudarc",
                "bungee",
                "signalsmith-stretch",
                "glide",
                "biquad",
                "fearless_simd",
                "audioadapter",
                "audio-codec-algorithms",
            ]
            .iter()
            .any(|&prefix| package.starts_with(prefix)),
            "reader must not inherit {package} in its normal/build closure:\n{tree}"
        );
    }
}
