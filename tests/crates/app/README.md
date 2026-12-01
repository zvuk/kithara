# kithara-app-tests

Integration tests for the non-UI `kithara-app` analysis services live in
[`tests`](tests). The package keeps beat and waveform analyzer contracts in one
test binary that unrelated domains can leave cached.

## Usage

```rust
use kithara_app_library::Playable;

#[kithara::test(native)]
fn readme_app_example() {
    let playable = Playable::new("https://example.test/track.mp3".to_owned());
    assert!(playable.validate().is_ok());

    let empty = Playable::new(String::new());
    assert!(empty.validate().is_err());
}
```
