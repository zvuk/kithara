# Kithara FFI web analysis tests

Browser integration tests for analysis events exposed by `kithara-ffi`.

The package keeps this focused WASM target out of the native workspace test
lane and separate from the heavier FFI stress and Selenium dependencies.

## Usage

```rust
use kithara_ffi::types::FfiItemConfig;
use wasm_bindgen_test::wasm_bindgen_test;

#[wasm_bindgen_test]
fn readme_ffi_web_analysis_example() {
    let config = FfiItemConfig {
        abr_mode: None,
        audio_id: None,
        headers: None,
        uuid_i64: None,
        url: "https://example.test/track.mp3".to_owned(),
        is_live_stream: false,
        preferred_peak_bitrate: 0.0,
        preferred_peak_bitrate_expensive: 0.0,
    };
    assert_eq!(config.url, "https://example.test/track.mp3");
}
```
