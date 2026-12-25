<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-test-fixtures

Audio fixtures are built in a persistent store before tests.
Tests read bytes; synthesis and encoding stay outside test deadlines.
Cold Zvuk catalogue track and HLS ladder builds need production credentials and CDN access. Builds unwrap FLAC, resample to 48 kHz, decrypt HLS, and
generate tones. Warm caches need no credentials or network.
Missing optional remote assets fail on byte requests.

Independent FFprobe and FFmpeg build a `reference_<accessor>` record for each whole audio asset. `reference::audio(&asset)` reads its native
rate, channels, full decoded PCM, and optional exact declared presentation extent.
Reference reads launch no media tools; missing or invalid records fail.
Tests must independently decode recorded product output bytes.

Source, dependency, and commit changes keep cached assets valid.
`kithara-fixture-media/cache-version` selects the shared cache revision.
Change it only to replace the set; rename a case for one replacement.
Rebuilds reuse entries; see `kithara-fixture-gen` for selective rebuilds.

For formats owned by another crate, declare `#[kithara::asset(format = sample_fn)]`.
Sample digests join case ids; format edits rebuild re-addressed cases
without format-version or `cache-version` changes.
Each `.analysis` asset uses `analysis_format`, a sample from the current `kithara-analysis`.

With `rhythm`, whole audio tracks (`content_type = "audio/*"`) get build-time
`analysis_{accessor}` records from the production beat pass.
The `analysed_format` cache tag re-analyses tracks after detector or grid changes.
Partial audio bytes (segments, init headers, malformed data) declare `fragment`
and have no analysis. Tracks assembled from fragments declare their own analysis.
Generated rhythm tracks retain generator-truth analyses for grid comparisons and analyser drift tests.

## Usage

Before builds, set `KITHARA_FIXTURE_CACHE` to an absolute persistent directory.
No temporary default exists. For local worktrees, use `~/.cargo/config.toml`:

```toml
[env]
KITHARA_FIXTURE_CACHE = "/absolute/persistent/path/kithara-fixtures"
```

Environment values override it. CI shares a persistent directory across
branches and platforms within each trust boundary.
Copy the version directory when changing roots to keep prepared assets.

At first access, native binaries read `KITHARA_FIXTURE_CACHE` to select one root
for `Asset::bytes()` and `Asset::path()`. Without a runtime override, they use the build-time root.
Overrides must be absolute; missing entries fail without reading the build store.

With `KITHARA_FIXTURE_ORIGIN=http://127.0.0.1:<port>`, HTTP is the record source
and `KITHARA_FIXTURE_CACHE` is the local replica. Source selection is fixed;
there is no disk-then-network retry. ART uses the host fixture server through
`adb reverse` and keeps the replica in the session directory across processes.
Host and wasm lanes leave the origin unset.
Without an origin, stage the version directory under the runtime root on other hosts or devices.
Native `embed` assets read this store.

`kithara-fixture-export --manifest output.json` records root, revision, and each
namespace file's root-relative path, SHA-256, and byte length, including nested HLS resources.
It skips producer locks and temporary writes and rejects symlinks or store escapes.
Use `kithara-fixture-export <accessor-name> <output-path>` to export one asset.

```rust
use std::io::Cursor;

use kithara_decode::{DecoderConfig, DecoderFactory};
use kithara_resampler::NoResamplerBackend;
use kithara_test_fixtures::fixtures::tone_mp3;
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};

#[kithara::test]
fn prepared_mp3_opens(tone_mp3: &'static [u8]) {
    let config = DecoderConfig::<NoResamplerBackend, TestPools>::builder()
        .pools(pools())
        .build();
    let decoder = DecoderFactory::create_with_probe(Cursor::new(tone_mp3), Some("mp3"), config)
        .expect("valid mp3");
    assert!(decoder.duration().is_some());
}
```

Providers read assets. Signal generation, even tiny PCM inputs,
belongs in `kithara-fixture-gen` and runs through the build script.
Async providers can own servers and return them with prepared input;
`#[future(awt)]` test parameters receive these resources after preparation.

## Key Types

- `store::STORE_ENV`: required `KITHARA_FIXTURE_CACHE` root; persisted for warm CI jobs.
- `store::ORIGIN_ENV`: optional `KITHARA_FIXTURE_ORIGIN` HTTP source, replicated into `STORE_ENV`.
- `store::file`: local store-relative record path; fetches from the configured origin.
- `signal::Wave`: waveform vocabulary.
- `signal::Pcm`: interleaved 16-bit PCM.
- `signal::wav` / `signal::header`: RIFF writer.
- `seeds::SEEDS` / `seeds::directory`: immutable encoded-media fuzz seeds with provenance, SHA-256, and decoder admission truth.

### Layout

- `kithara-fixture-gen`: build-only definitions and generator; resolves cases,
  builds missing assets and writes accessors.
- `kithara-fixture-media`: waveforms, PCM buffers, RIFF writer, fMP4 mux, and store;
  shared by generator and library, re-exported as `signal`, `fmp4`, and `store`.
- `seeds/encoded-media/`: committed valid, truncated, and mutated WAV, ADTS, MP3, FLAC, and MP4 seeds.
- `build/main.rs`: prepares portable inputs and calls the native generator with `native-fixtures`.
- `src/store/`: ART's optional HTTP source over the shared store.

`#[kithara::asset(..., embed)]` assets use `include_bytes!` on wasm, which has no fixture filesystem.
Native targets read that store entry at runtime.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-test-fixtures)
for layout, invalidation, and preparation.
