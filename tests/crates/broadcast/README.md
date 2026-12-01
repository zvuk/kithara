# kithara-broadcast-tests

Integration tests for the public `kithara::broadcast` facade live in
[`tests`](tests). Live packaging and origin contracts compile only when the
broadcast lane selects this package feature.

## Usage

```rust
use kithara_integration_tests::packed_audio::PackedSegment;

#[kithara::test(native)]
fn readme_broadcast_example() {
    assert!(PackedSegment::parse(&[]).is_err());

    let mut packet = Vec::new();
    packet.extend_from_slice(b"ID3");
    packet.extend_from_slice(&[4, 0, 0, 0, 0, 0, 63]);
    packet.extend_from_slice(b"PRIV");
    packet.extend_from_slice(&[0, 0, 0, 53, 0, 0]);
    packet.extend_from_slice(b"com.apple.streaming.transportStreamTimestamp\0");
    packet.extend_from_slice(&90_000_u64.to_be_bytes());
    packet.extend_from_slice(&[0xff, 0xf1, 0x4c, 0x80, 0x00, 0xe0, 0xfc]);

    let segment = PackedSegment::parse(&packet).expect("valid packed audio segment");
    assert_eq!(segment.timestamp, 90_000);
    assert_eq!(segment.frames.len(), 1);
    assert_eq!(segment.frames[0].sample_rate, 48_000);
    assert_eq!(segment.frames[0].channels, 2);
}
```
