# kithara-decode-seek-tests

Integration tests for decoder seek accuracy, random-seek stress, and decoded timeline invariants through `kithara::decode`.

Run this package's tests with `just test run --lane=decode --narrow='package(kithara-decode-seek-tests)'`.

## Usage

```rust
use kithara::decode::LandingClock;

#[kithara::test(native)]
fn readme_decode_seek_example() {
    assert_ne!(LandingClock::Kept, LandingClock::Restarted);
}
```
