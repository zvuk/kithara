use crate::backend::route::{route, table};

/// Decode signed little-endian PCM16 pairs using exact division by 32768.
/// Returns `min(bytes.len()/2, output.len())`; an odd final byte and the output
/// suffix are untouched. Arbitrary byte alignment is supported without allocation.
pub fn pcm16le_to_f32(bytes: &[u8], output: &mut [f32]) -> usize {
    route!(table::pcm16le_to_f32 => (bytes, output))
}

/// Convert the common prefix using the streaming encoder's PCM16 law:
/// multiply by 32768, round ties away from zero, then saturate to i16.
/// NaN becomes zero; infinities saturate. Returns the written sample count,
/// preserving the output suffix without allocation or dithering.
pub fn f32_to_pcm16(input: &[f32], output: &mut [i16]) -> usize {
    route!(table::f32_to_pcm16 => (input, output))
}

#[cfg(test)]
mod tests;
