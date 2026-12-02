# kithara-fuzz

`cargo-fuzz` harness for Kithara. Each fuzz target lives under `fuzz_targets/` and exercises one parser or state machine with arbitrary byte input.

## Run

Requires nightly toolchain (`cargo-fuzz` uses libfuzzer, nightly-only). `just test fuzz [SECONDS] [TARGETS...]` runs every target, or the named ones, for a fixed time; CI runs it nightly and weekly in the `deep-fuzz` lane.

```sh
cargo +nightly fuzz run --fuzz-dir tests/fuzz <target>
```

For example:

```sh,doctest
corpus=$(mktemp -d)
trap 'rm -rf "$corpus"' EXIT
cargo run --locked --profile test-release -p kithara-fuzz --bin hls_internal_parsing -- "$corpus" -runs=100 -seed=1 -artifact_prefix="$corpus/"
```

This bounded smoke check builds and executes the real target for 100 inputs,
with a fixed seed and temporary corpus and artifacts. The required binary-doc
lane runs this same block. For a sanitizer-instrumented campaign:

```sh
cargo +nightly fuzz run --fuzz-dir tests/fuzz hls_internal_parsing
cargo +nightly fuzz run --fuzz-dir tests/fuzz stream_read_seek
```

## Targets

- `aes_decrypt` — AES-128-CBC decryption invariants.
- `assets_key` — `AssetStore` key parsing.
- `file_config` — file-source config parsing.
- `hls_parsing` / `hls_internal_parsing` — HLS playlist and tag parsing.
- `play_resource_config` — playback resource configuration.
- `storage_mem_resource` / `storage_mmap_resource` — in-memory and mmap-backed resource stores.
- `stream_read_seek` — `kithara-stream` `Read + Seek` adapter.

## Crashes

When a target crashes, the input is saved in `artifacts/<target>/`. Reproduce with:

```sh
cargo +nightly fuzz run --fuzz-dir tests/fuzz <target> tests/fuzz/artifacts/<target>/<crash-id>
```

Avoid committing crash artifacts — investigate, fix, then add a regression test in the corresponding crate's `tests/`.
