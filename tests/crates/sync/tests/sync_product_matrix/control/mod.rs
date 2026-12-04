mod reference;
mod sampling;
#[cfg(test)]
mod tests;

pub(super) use reference::{
    CONTROL_GAIN, DecodedCapture, DecodedRecorder, MixDeckInput, SourceSpeeds, capture,
    check_physical_mix, compare_pcm, physical_source_speed,
};
