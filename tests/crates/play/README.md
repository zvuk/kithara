# kithara-play-tests

Playback, seeking, buffering, and player lifecycle tests that need real media
or the offline harness live in [`tests`](tests). Regular, heavy, stress,
device, and network contracts use separate binaries so each execution surface
keeps an independent cached artifact.

Player, resource, engine, and RT processor contracts that drive
`kithara-play` alone are crate tests in `kithara-play`. Host mixing contracts
live in `kithara-host-tests`, and warp tempo/pitch and rate-response contracts
in `kithara-warp-tests`. Functional assertions determine ownership; the test
driver does not.

## Usage

```rust
use kithara::play::ResourceSrc;

#[kithara::test(native)]
fn readme_play_example() {
    let src = ResourceSrc::parse("https://example.test/track.m3u8").expect("valid URL");
    assert!(matches!(src, ResourceSrc::Url(_)));
}
```
