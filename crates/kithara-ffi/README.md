<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-ffi

Cross-platform FFI adapter for the kithara audio player. Not published — consumed by Apple (Swift via UniFFI), Android (Kotlin via UniFFI / JNI), and browser (wasm-bindgen) build flows.

## Usage

See the workspace tooling for end-to-end builds:

- `just platform apple xcframework` — builds the Apple XCFramework (release).
- `just platform android aar` — builds Android AARs (release).
- `just platform wasm build` — builds the browser demo via Trunk (output in `dist/`).
- `just tooling xtask wasm postbuild` — post-build patches for the wasm output.

Apple and Android builds use the `standard` feature set unless
`KITHARA_FFI_FEATURES` supplies a comma-separated replacement. Apple and Android
always include their required Signalsmith time-stretch backend; an empty value
removes only optional capabilities. WASM keeps its required `wasm` feature and
adds the selected features. For example:

```sh
KITHARA_FFI_FEATURES= just platform apple xcframework
KITHARA_FFI_FEATURES=standard,analysis just platform android aar
KITHARA_FFI_FEATURES=ui-iced just platform wasm build
```

The crate features are the source of truth for available capabilities. Platform
features select only their platform backend and do not implicitly enable
analysis or UI. UI backends keep their own target support constraints.

### Player setup

The Rust example below is marked `no_run` because `AudioPlayer::new` boots the
native player runtime and opens a live audio output session.

```rust,no_run
use std::sync::Arc;

use kithara_ffi::{
    asset::{FfiAssetLayoutRegistry, FfiAssetStore},
    config::FfiPlayerConfig,
    item::AudioPlayerItem,
    player::AudioPlayer,
    types::{
        FfiActionAtItemEnd, FfiCrossfadeCurve, FfiCrossfadeLength, FfiCrossfadeSettings, FfiError,
        FfiItemConfig, FfiKeyOptions, FfiPlaybackOrder,
    },
};

fn start_player(path_or_url: &str) -> Result<Arc<AudioPlayer>, FfiError> {
    let store = FfiAssetStore::new(None, FfiAssetLayoutRegistry::new());
    let crossfade_settings = FfiCrossfadeSettings { duration: FfiCrossfadeLength::Seconds(1.0), curve: FfiCrossfadeCurve::EqualPower, depth: 1.0, position: 0.5 };
    let player = AudioPlayer::new(FfiPlayerConfig {
        store, key_options: FfiKeyOptions::default(), eq_band_count: 10, auth_token: String::new(),
        playing_rate: 1.0, playback_order: FfiPlaybackOrder::Sequential,
        action_at_item_end: FfiActionAtItemEnd::Advance, crossfade_settings,
    })?;
    let item = AudioPlayerItem::new(FfiItemConfig {
        beat_grid: None,
        abr_mode: None, audio_id: None, headers: None, uuid_i64: None, url: path_or_url.to_owned(),
        is_live_stream: false, preferred_peak_bitrate: 0.0, preferred_peak_bitrate_expensive: 0.0,
    });
    player.append(item)?;
    player.play();
    Ok(player)
}
```

### Radio endurance

`live_radio_endurance` runs the client sequence `prepare metadata -> insert -> ready -> seek(0) -> play -> pause -> resume -> remove current -> insert next`.
Its cases cover MPEG-TS/AAC, ADTS/AAC, fMP4/AAC and continuous HTTP MP3. The
default is six seconds per case, using local encoded live fixtures. The fixture
advances the playlist through a 70-second pause while the short case waits only
one second. Output windows, media time and the paused rate are checked; separate
stereo channels identify the two fixture stations after switching.

Nextest bounds each short CI case to 26 seconds including setup and teardown.
Nondefault durations (6 through 1800 seconds) require the explicit manual
`radio-soak` profile, which bounds each case to 1890 seconds.
Long fixtures use 0.96-second segments to keep playlist generation bounded;
the short cases retain 0.25-second segments and the same accelerated expiry.
Run all formats for 30 minutes:

```sh
KITHARA_RADIO_TEST_SECONDS=1800 \
KITHARA_RADIO_EVIDENCE_DIR=/absolute/path/radio-evidence \
just test run -p kithara -p kithara-ffi --lib --features apple \
  --profile radio-soak --retries=0 -E 'test(live_radio_endurance)'
```

Select formats with a case filter such as `test(live_radio_endurance_mpeg_ts)`.
For real stations, also supply `KITHARA_RADIO_URL` and
`KITHARA_RADIO_NEXT_URL`, and select the corresponding format case. External
stations require the manual profile. Each case writes its own TSV heartbeat
every 30 seconds; phase changes and completion are recorded immediately.

## Integration

- Exposes a stable, language-agnostic surface over `kithara-play` so platform shims (`kithara/apple`, `kithara/android`, and the browser demo) can talk to the engine without depending on internal Rust types.
- Owns the UniFFI definitions used by `just platform apple xcframework` and `just platform android aar`.
- Exposes native Rust-owned `FfiAssetLayoutRegistry` and `FfiAssetStore` objects. The store snapshots protocol layouts, owns the cache root and runtime resources, and is injected through the single `FfiPlayerConfig.store` field.
- Owns the wasm-bindgen / Web Worker glue under [`src/web/`](src/web/) and the Trunk-driven demo (`index.html` + `Trunk.toml`).

Do not depend on this crate directly from application code — use the platform-specific shims (`kithara/apple`, `kithara/android`).

### Layout

- `src/` — UniFFI bindings + error mapping (native targets).
- `src/native/asset/` — Rust-owned native layout registry and shareable asset-store lifetime.
- `src/web/` — wasm-bindgen / Web Worker bindings (compiled only for `target_arch = "wasm32"`).
- `uniffi.toml` — UniFFI configuration consumed by the xtask build flows.
- `Trunk.toml` / `index.html` / `_headers` / `coi-serviceworker.js` - wasm demo app shell (used by `just platform wasm build` and selenium tests); the `kithara-app` web shell copies the same `_headers` and `coi-serviceworker.js`.

The browser surface is the cross-platform [`AudioPlayer`](src/player/facade.rs) facade with a `#[wasm_bindgen] impl` in [`src/web/surface.rs`](src/web/surface.rs).

Native callers create a registry, register file and HLS layout callbacks, then
create one `FfiAssetStore` from the outer cache root and a registry snapshot.
The same store object can be supplied to multiple player configurations. The
browser worker instead owns its in-memory `AssetStore`; the native UniFFI store
and registry are not part of the wasm API.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-ffi) for detailed contracts, invariants, and internals.
