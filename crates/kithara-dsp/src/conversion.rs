use crate::backend::route::{route, table};

/// Decode signed little-endian PCM16 pairs using exact division by 32768.
/// Returns `min(bytes.len()/2, output.len())`; an odd final byte and the output
/// suffix are untouched. Arbitrary byte alignment is supported without allocation.
pub fn pcm16le_to_f32(bytes: &[u8], output: &mut [f32]) -> usize {
    route!(table::pcm16le_to_f32 => (bytes, output))
}

/// Convert the common prefix using the streaming encoder's PCM16 law:
/// multiply by 32768, round ties away from zero, then saturate to i16.
/// `NaN` becomes zero; infinities saturate. Returns the written sample count,
/// preserving the output suffix without allocation or dithering.
pub fn f32_to_pcm16(input: &[f32], output: &mut [i16]) -> usize {
    route!(table::f32_to_pcm16 => (input, output))
}

/// Apply caller-owned TPDF only to the common written prefix.
/// Each written sample consumes two draws. The output suffix and unused state stay unchanged.
/// This entry allocates no memory and keeps interleaved sample order across calls.
pub fn f32_to_pcm16_dithered(
    input: &[f32],
    output: &mut [i16],
    state: &mut kithara_sample::TpdfDither,
) -> usize {
    for (slot, &sample) in output.iter_mut().zip(input) {
        *slot = state.quantize(sample);
    }
    input.len().min(output.len())
}
