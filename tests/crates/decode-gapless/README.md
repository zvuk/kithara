# kithara-decode-gapless-tests

Integration tests for gapless decoding, MP3 ID3/LAME gapless metadata, encoding parity, HLS gapless generation, and offline end-to-end gapless transitions.

Run this package's tests with `just test run --lane=decode --narrow='package(kithara-decode-gapless-tests)'`.

## Usage

```rust
use std::num::NonZeroU32;

use kithara::decode::{GaplessInfo, GaplessTailCompensation};

#[kithara::test(native)]
fn readme_decode_gapless_example() {
    let src_rate = NonZeroU32::new(44_100).expect("non-zero source rate");
    let dst_rate = NonZeroU32::new(48_000).expect("non-zero target rate");
    let rescaled = GaplessInfo::new(1_024, 512)
        .rescaled(src_rate, dst_rate)
        .expect("rescaled gapless info");
    assert_eq!(rescaled.leading_frames, 1_115);
    assert_eq!(rescaled.trailing_frames, 557);

    let compensation = GaplessTailCompensation::new(4_096);
    assert_eq!(compensation.deficit_frames(3_000), 1_096);
    assert_eq!(compensation.deficit_frames(5_000), 0);
}
```
