# kithara-ffi-web-tests

Browser and Selenium integration tests for the Kithara web FFI live in
[`tests`](tests). The package keeps browser-specific codegen outside the native
audio and playback test binaries.

## Usage

```rust
use kithara_integration_tests::hls_url::{HlsSpec, hls_master_path, hls_segment_path};

#[kithara::test(native)]
fn readme_ffi_web_example() {
    let spec = HlsSpec::default();
    let master = hls_master_path(&spec);
    let segment = hls_segment_path(&spec, 0, 2);
    assert!(master.starts_with("/stream/") && master.ends_with(".m3u8"));
    assert!(segment.ends_with("/seg/v0_2.m4s"));
}
```
