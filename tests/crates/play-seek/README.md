# kithara-play-seek-tests

Tests player seeking, middle-of-stream seek recovery, and seek hang regressions.

Fixture seek regressions run by default; live public-network seek hang checks stay behind the `network` feature.

Run this package's tests with `just test run --lane=play --narrow='package(kithara-play-seek-tests)'`.

## Usage

```rust
use kithara::{
    platform::time::Duration,
    play::{MediaTime, TimeRange},
};

#[kithara::test(native)]
fn readme_play_seek_example() {
    let position = MediaTime::with_seconds(2.5, 600);
    assert!((position.seconds() - 2.5).abs() < 1e-6);

    let window = TimeRange::new(Duration::from_secs(1), Duration::from_secs(4));
    assert_eq!(window.end(), Duration::from_secs(5));
    assert!(window.contains(Duration::from_secs(1)));
    assert!(!window.contains(Duration::from_secs(5)));
}
```
