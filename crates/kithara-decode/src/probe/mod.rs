mod sniff;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;

#[cfg(feature = "symphonia")]
pub(crate) use sniff::sniff_container_from_source;
#[cfg(any(android_backend, feature = "symphonia"))]
pub(crate) use sniff::sniff_wav_format;
pub(crate) use sniff::{ProbeHint, probe_source_hint, resolve_codec_container};
#[cfg(any(
    apple_backend,
    android_backend,
    feature = "symphonia",
    all(test, feature = "android", feature = "symphonia")
))]
pub(crate) use sniff::{audio_specific_config, skip_id3_tags, wav_data_range};
#[cfg(apple_backend)]
pub(crate) use sniff::{classic_wav_layout, wav_container_end};
