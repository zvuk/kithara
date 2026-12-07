# kithara-fuzz

`cargo-fuzz` harness for Kithara. Each fuzz target lives under `fuzz_targets/` and exercises one parser, resource machine, or decoder boundary with arbitrary byte input.

## Run

Requires nightly toolchain (`cargo-fuzz` uses libFuzzer, nightly-only). `tests/fuzz/Cargo.toml` owns every target's explicit policy (`timeout-secs`, `rss-limit-mb`, `max-len`, and optional corpus/backend/target bounds); `just test fuzz` resolves that policy through `xtask` (relative `--input` and `--record` paths resolve from the current working directory, which is the repository root under `just test fuzz`), refuses unsupported libFuzzer options or unmapped targets, and seals one versioned invocation record under `tests/fuzz/artifacts/<target>/receipts/invocation-<stamp>.json` before starting the process. Outcomes are written separately to `receipts/outcome-<stamp>.json` referencing the invocation checksum.

```sh
just test fuzz [SECONDS] [TARGETS...]
just test fuzz --input FILE TARGET
just test fuzz --record INVOCATION_JSON --input FILE [TARGET]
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
just test fuzz 120 hls_internal_parsing
just test fuzz 120 encoded_media_decode
```

## Targets

- `aes_decrypt` — AES-128-CBC decryption invariants.
- `assets_key` — `AssetStore` key parsing.
- `encoded_media_decode` — Bounded encoded-media open and decode via `kithara_decode::DecoderFactory` using `DecoderBackend::Symphonia` on the host architecture under `address` sanitizer instrumentation. Does not establish Apple AudioToolbox, Android MediaCodec, WebCodecs, RTSan, or Miri coverage.
- `file_config` — file-source config parsing.
- `hls_internal_parsing` — HLS playlist and tag parsing.
- `invocation_control` — Deliberate non-campaign fixture verifying `-timeout` stalled-open watchdog, `-rss_limit_mb` growth failure, and `-max_len` delivery.
- `play_resource_config` — playback resource configuration.
- `storage_mem_resource` / `storage_mmap_resource` — in-memory and mmap-backed resource stores.
- `stream_read_seek` — `kithara-stream` `Read + Seek` adapter.

## Crashes

When a target crashes, times out, or exceeds RSS, libFuzzer saves the raw input under `tests/fuzz/artifacts/<target>/` alongside receipts in `tests/fuzz/artifacts/<target>/receipts/invocation-*.json` and `outcome-*.json`. Reproduce with the original sealed invocation:

```sh
just test fuzz --record tests/fuzz/artifacts/<target>/receipts/invocation-<stamp>.json --input tests/fuzz/artifacts/<target>/<crash-id>
```

Avoid committing crash artifacts — investigate, minimize without losing the original failure predicate, fix, and add a regression test in the owning crate's `tests/`.
