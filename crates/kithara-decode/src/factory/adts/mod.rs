mod framing;
mod open;

pub(crate) use framing::AdtsFraming;
pub(super) use open::build_adts_decoder;
pub(crate) use open::source_start;
#[cfg(any(apple_backend, feature = "symphonia"))]
pub(super) use open::track_with_profile;
