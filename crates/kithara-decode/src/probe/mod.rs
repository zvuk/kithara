mod sniff;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;

pub(crate) use sniff::{
    ProbeHint, audio_specific_config, classic_wav_layout, probe_source_hint,
    resolve_codec_container, skip_id3_tags, sniff_container_from_source, sniff_wav_format,
    wav_container_end, wav_data_range,
};
