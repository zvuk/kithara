//! Convert a short f32 block to PCM16 with caller-owned TPDF.

use kithara_sample::TpdfDither;

fn main() {
    let input = [0.25 / 32768.0; 8];
    let mut output = [0_i16; 8];
    let mut state = TpdfDither::new(0);
    let written = kithara_dsp::f32_to_pcm16_dithered(&input, &mut output, &mut state);
    assert_eq!(written, 8);
    assert_eq!(output, [1, -1, 0, 0, 0, 0, 0, 0]);
}
