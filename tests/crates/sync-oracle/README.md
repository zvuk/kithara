# kithara-sync-oracle-tests

Tests static PCM synchronization-oracle decisions against authored rhythm fixtures.

The suite checks positive rhythm controls and timing or tempo errors without a playback engine.

Run with `just test run --lane=sync --narrow='package(kithara-sync-oracle-tests)'`.

## Usage

```rust
use kithara_integration_tests::kithara;
use kithara_test_fixtures::assets::by_name;

#[kithara::test(native)]
fn readme_sync_oracle_example() {
    assert!(by_name("rhythm_wav_deck_a_120bpm_48k").is_some());
    assert!(by_name("missing_fixture").is_none());
}
```
