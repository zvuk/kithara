mod framing;
mod open;

pub(super) use framing::AdtsFraming;
#[cfg(apple_backend)]
pub(super) use open::track_with_profile;
pub(super) use open::{build_adts_decoder, source_start};
