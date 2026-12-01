# kithara-audio-tests

Integration tests for the public `kithara::audio` facade live in [`tests`](tests).
The package owns regular and allocation-heavy audio binaries so edits in other
domains can reuse both compiled artifacts.

## Usage

```rust
use std::num::NonZeroU32;

use kithara::{
    decode::{DecoderChunkOutcome, DecoderTrackInfo, GaplessInfo},
    platform::time::Duration,
    signal::AudioSpec,
};
use kithara_integration_tests::decode_mock::{ScriptedOptions, scripted_decoder};

#[kithara::test(native)]
fn readme_audio_example() {
    let mut track_info = DecoderTrackInfo::default();
    track_info.gapless = Some(GaplessInfo::new(2_112, 960));

    let spec = AudioSpec::new(2, NonZeroU32::new(48_000).expect("non-zero rate"));
    let (mut decoder, logs) = scripted_decoder(
        spec,
        Vec::new(),
        Vec::new(),
        None,
        ScriptedOptions {
            track_info: track_info.clone(),
            verify_in_drop: false,
        },
    );

    assert_eq!(decoder.track_info(), track_info);
    assert!(matches!(decoder.next_chunk(), Ok(DecoderChunkOutcome::Eof)));
    assert!(decoder.seek(Duration::from_millis(250)).is_ok());
    assert_eq!(
        logs.seek_log().lock().as_slice(),
        &[Duration::from_millis(250)]
    );
}
```
