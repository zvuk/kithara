use std::f64::consts::PI;

use kithara_apple::accelerate::tangent_f64;

use crate::filter::SVF_CHUNK_FRAMES;

pub(crate) fn svf_gains(cutoffs: &[f64], rate: f64, gains: &mut [f64]) {
    let mut angles = [0.0; SVF_CHUNK_FRAMES];
    for (cutoffs, gains) in cutoffs
        .chunks(SVF_CHUNK_FRAMES)
        .zip(gains.chunks_mut(SVF_CHUNK_FRAMES))
    {
        let len = cutoffs.len().min(angles.len());
        for (angle, cutoff) in angles.iter_mut().take(len).zip(cutoffs) {
            *angle = (PI * cutoff) / rate;
        }
        if let Some(angles) = angles.get(..len) {
            let _ = tangent_f64(angles, gains);
        }
    }
}
