mod core;
mod exact;
mod integer;

pub use core::{ConvertFrom, RoundNearest, Truncate};

pub use integer::{pcm16_to_f32, quantize_pcm16, round_pcm16_scaled};
