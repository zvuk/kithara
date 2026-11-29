use std::num::NonZeroU32;

use kithara::signal::AudioSpec;

#[kithara::test(native)]
fn readme_audio_example() {
    let spec = AudioSpec::new(2, NonZeroU32::new(48_000).expect("non-zero rate"));
    assert_eq!(spec.channels, 2);
}
