# kithara-hls-tests

Tests for HLS streaming and playback through the public facade.

Run this package's tests with `just test run --lane=hls --narrow='package(kithara-hls-tests)'`.

[HLS contracts](https://github.com/zvuk/kithara/wiki/kithara-hls).

## Usage

```rust
use kithara::hls::parse_master_playlist;

#[kithara::test(native)]
fn readme_hls_example() {
    let playlist = b"#EXTM3U\n\
#EXT-X-STREAM-INF:BANDWIDTH=128000\n\
low.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=256000\n\
high.m3u8\n";

    let master = parse_master_playlist(playlist).expect("valid master playlist");
    assert_eq!(master.variants.len(), 2);
    assert_eq!(master.variants[0].bandwidth, Some(128_000));
    assert_eq!(master.variants[1].uri, "high.m3u8");
}
```
