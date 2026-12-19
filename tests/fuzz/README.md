# kithara-fuzz

`cargo-fuzz` harness for Kithara. Each fuzz target lives under `fuzz_targets/` and exercises one parser, resource machine, or decoder boundary with arbitrary byte input.

## Run

Requires nightly toolchain (`cargo-fuzz` uses libFuzzer, nightly-only).
`tests/fuzz/Cargo.toml` owns each target policy (`timeout-secs`, `rss-limit-mb`,
`max-len`, and optional bounds). `just test fuzz` resolves that policy through
`xtask`. Relative `--input` and `--record` paths resolve from the working
directory (the repo root under `just test fuzz`).

It rejects unsupported libFuzzer flags or unmapped targets. Before running, it
seals one invocation record at
`tests/fuzz/artifacts/<target>/receipts/invocation-<stamp>.json`. Outcomes go to
`receipts/outcome-<stamp>.json` with the invocation checksum.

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

This bounded smoke check builds and runs the real target for 100 inputs,
with a fixed seed and temporary corpus and artifacts. The required binary-doc
lane runs this same block. For a sanitizer-instrumented campaign:

```sh
just test fuzz 120 hls_internal_parsing
just test fuzz 120 encoded_media_decode
```

## Targets

- `aes_decrypt` - AES-128-CBC decryption invariants.
- `assets_key` - `AssetStore` key parsing.
- `encoded_media_decode` - Bounded encoded-media open and decode with `kithara_decode::DecoderFactory` using `DecoderBackend::Symphonia` on the host architecture under `address` sanitizer instrumentation. Does not establish Apple AudioToolbox, Android MediaCodec, WebCodecs, RTSan, or Miri coverage.
- `file_config` - file-source config parsing.
- `hls_internal_parsing` - HLS playlist and tag parsing.
- `invocation_control` - Deliberate non-campaign fixture checking `-timeout` stalled-open watchdog, `-rss_limit_mb` growth failure, and `-max_len` delivery.
- `play_resource_config` - playback resource configuration.
- `storage_mem_resource` / `storage_mmap_resource` - in-memory and mmap-backed resource stores.
- `stream_read_seek` - `kithara-stream` `Read + Seek` adapter.

## Crashes

When a target crashes, times out, or exceeds RSS, libFuzzer saves the raw input under `tests/fuzz/artifacts/<target>/` alongside receipts in `tests/fuzz/artifacts/<target>/receipts/invocation-*.json` and `outcome-*.json`. Reproduce with the original sealed invocation:

```sh
just test fuzz --record tests/fuzz/artifacts/<target>/receipts/invocation-<stamp>.json --input tests/fuzz/artifacts/<target>/<crash-id>
```

Avoid committing crash artifacts: investigate, minimize without losing the original failure predicate, fix, and add a regression test in the owning crate's `tests/`.

## Custody

`just test fuzz` seals a custody envelope beside every invocation, on failure paths too: `tests/fuzz/artifacts/<target>/receipts/custody-<stamp>.json`. It relays the sealed record and checksum, the outcome, libFuzzer findings, the corpus snapshot, origin, and seal time. It carries no command: the replay description names a target, a record and findings as data. Collection status is separate from the target's own status, so a failed collection never turns a crash green.

The `deep-fuzz` lane declares `tests/fuzz/artifacts` as its artifact with `when = "always"`, and the GitLab job mirrors that with a 30-day expiry. A consumer that never saw the worker checks and replays through the canonical resolver:

```sh
just test fuzz-custody verify --manifest <envelope>/receipts/custody-<stamp>.json --retention-days 30
just test fuzz-custody replay --manifest <envelope>/receipts/custody-<stamp>.json --retention-days 30 --finding <crash-id>
```

`--retention-days` has no default. An expired, missing, corrupt, or version-mismatched envelope fails instead of passing empty. A replay whose settings or outcome differ from the record is rejected as a reproducer. The original finding stays retained either way.

A deliberate failing fixture needs no product hook:

```sh
input=$(mktemp)
printf 'kithara-fuzz-custody-failure' > "$input"
just test fuzz --input "$input" invocation_control
```

A single positional file cannot retain findings. libFuzzer runs it without the artifact loop, so custody has no input to keep. Retaining a finding needs a corpus directory, as in the `deep-fuzz` lane's second step:

```sh
just test fuzz-custody acceptance
```

That step seeds the fixture into a corpus directory under the target artifacts. It runs the bounded campaign loop so libFuzzer writes and names the input. Then a fresh consumer retrieves, checks, and replays the retained finding through the canonical resolver.

It rejects every invalid state: tampered or missing members, injected keys re-sealed into the manifest or record, and unknown manifest versions. It also rejects records of another version, records missing a bounded option, and drifted policies. It rejects expired envelopes after checking the retrieved one is valid, and envelopes missing a finding while crash status stays intact. A derived input that lost the predicate is rejected, and the original finding stays retained.

Route declaration. The affected routes for `tests/fuzz/**` and `xtask/src/fuzz/**` declare the custody inputs (`corpus`, `config`, `invocation`, `retrieval`) and the trust/key scope (`manifest_checksum`, `record_checksum`, `policy_checksum`, `origin.run`, `members`). Those keys bind input content, so cached builds can be reused. A fuzz pass keyed only on static source never satisfies a fresh campaign. The xtask probes `fuzz_custody_routes_declare_their_inputs_and_trust_scope` and `fuzz_custody_route_inputs_match_the_retained_envelope` check these declarations.

`invocation_control` stays out of the campaign, so an ordinary night never fails on that fixture; only the acceptance step runs it.

Custody writes only under `tests/fuzz/artifacts`, so a branch snapshot cannot overwrite the accepted corpus, which stays the prepared one the invocation record names. Size and retention follow the declared artifact policy; GitHub's own retention default and any expiry beyond the job's are outside what the lane's tests cover.
