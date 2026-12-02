use std::collections::HashMap;

use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use num_traits::cast::ToPrimitive;
#[cfg(feature = "cuda")]
use ort::environment::Environment;
use smallvec::smallvec;

#[cfg(feature = "cuda")]
use crate::nn::cuda::CudaModel;
use crate::nn::{
    api::BeatError,
    backend::BeatBackend,
    config::BeatConfig,
    consts,
    runtime::{RtenModel, Tensor},
};

fn as_i64(x: usize) -> i64 {
    x.to_i64().unwrap_or(i64::MAX)
}

fn as_usize(x: i64) -> usize {
    x.to_usize().unwrap_or(0)
}

/// Runs chunked beat/downbeat prediction on a mel spectrogram.
///
/// The beat model was trained on 1500-frame segments; longer audio is split
/// into overlapping chunks aggregated `keep_first` (earlier chunks win).
pub(crate) struct BeatPredictor {
    model: PredictorModel,
}

enum PredictorModel {
    Cpu(Box<RtenModel>),
    #[cfg(feature = "cuda")]
    Cuda(CudaModel),
}

impl BeatPredictor {
    /// Load the beat model from ONNX bytes using the selected runtime.
    pub(crate) fn new(
        bytes: &[u8],
        config: &BeatConfig,
        #[cfg(feature = "cuda")] environment: Option<&Environment>,
    ) -> Result<Self, BeatError> {
        Ok(Self {
            model: match config.backend() {
                BeatBackend::Cpu => {
                    PredictorModel::Cpu(Box::new(RtenModel::try_from(("beat", bytes))?))
                }
                #[cfg(feature = "cuda")]
                BeatBackend::Cuda { device_id } => PredictorModel::Cuda(CudaModel::new(
                    bytes,
                    device_id,
                    environment.ok_or(BeatError::CudaEnvironmentMissing)?,
                )?),
            },
        })
    }

    /// Predict beats from a full mel spectrogram `[1, T, 128]`.
    ///
    /// Returns `(beat_logits, downbeat_logits)`, each of length T.
    ///
    /// Sentinel initialization lets every frame be overwritten by some chunk, and chunks are
    /// processed in reverse order so earlier ones are written last and win in overlapping regions.
    pub(crate) fn predict<S>(
        &self,
        mel: &Tensor,
        pools: &PoolRegion<S>,
    ) -> Result<(SampleBuffer, SampleBuffer), BeatError>
    where
        S: HasPool<f32>,
    {
        if mel.shape.len() != 3 || mel.shape[0] != 1 || mel.shape[2] != consts::MEL_BINS {
            return Err(BeatError::Inference {
                reason: format!("expected mel shape [1, T, 128], got {:?}", mel.shape),
            });
        }

        let full_time = mel.shape[1];
        let mut beat_logits = pools.get_with_len::<f32>(full_time)?;
        beat_logits.fill(-1000.0);
        let mut downbeat_logits = pools.get_with_len::<f32>(full_time)?;
        downbeat_logits.fill(-1000.0);

        let mut logits = (beat_logits, downbeat_logits);
        for start in generate_starts(full_time).rev() {
            self.predict_chunk(mel, start, pools, &mut logits)?;
        }

        Ok(logits)
    }

    fn predict_chunk<S>(
        &self,
        mel: &Tensor,
        start: i64,
        pools: &PoolRegion<S>,
        logits: &mut (SampleBuffer, SampleBuffer),
    ) -> Result<(), BeatError>
    where
        S: HasPool<f32>,
    {
        let full_time = mel.shape[1];
        let border = as_usize(consts::BORDER_SIZE);
        let chunk = extract_chunk(mel, start, pools)?;
        let chunk_time = chunk.shape[1];

        let mut outputs = match &self.model {
            PredictorModel::Cpu(model) => model.run(&[("spectrogram", &chunk)], pools)?,
            #[cfg(feature = "cuda")]
            PredictorModel::Cuda(model) => model.run(&chunk, pools)?,
        };

        let beat = extract_output(&mut outputs, "beat", "beat_logits")?;
        let downbeat = extract_output(&mut outputs, "downbeat", "downbeat_logits")?;
        if beat.data.len() != chunk_time || downbeat.data.len() != chunk_time {
            return Err(BeatError::Inference {
                reason: format!(
                    "expected {chunk_time} beat/downbeat logits, got {}/{}",
                    beat.data.len(),
                    downbeat.data.len()
                ),
            });
        }

        let valid_beat = &beat.data[border..chunk_time - border];
        let valid_downbeat = &downbeat.data[border..chunk_time - border];

        let write_start = as_usize(start + consts::BORDER_SIZE);
        for (i, (&b, &d)) in valid_beat.iter().zip(valid_downbeat.iter()).enumerate() {
            let dest = write_start + i;
            if dest < full_time {
                logits.0[dest] = b;
                logits.1[dest] = d;
            }
        }

        Ok(())
    }
}

/// Extract a named output tensor, trying a fallback ONNX export name.
fn extract_output(
    outputs: &mut HashMap<String, Tensor>,
    primary: &str,
    fallback: &str,
) -> Result<Tensor, BeatError> {
    if let Some(t) = outputs.remove(primary) {
        return Ok(t);
    }
    if let Some(t) = outputs.remove(fallback) {
        return Ok(t);
    }
    Err(BeatError::Inference {
        reason: format!(
            "model missing output '{primary}' (also tried '{fallback}'); available: {:?}",
            outputs.keys()
        ),
    })
}

/// Generate chunk start positions for a spectrogram of `full_time` frames.
///
/// Starts at `-BORDER_SIZE`, steps by `STRIDE`, and adjusts the last start
/// to align with the spectrogram end (`avoid_short_end`).
fn generate_starts(full_time: usize) -> impl DoubleEndedIterator<Item = i64> {
    let full_time_i = as_i64(full_time);
    let stride = as_usize(consts::STRIDE);
    let count = full_time.div_ceil(stride);
    (0..count).map(move |index| {
        if full_time_i > consts::STRIDE && index + 1 == count {
            full_time_i - (consts::CHUNK_SIZE - consts::BORDER_SIZE)
        } else {
            -consts::BORDER_SIZE + as_i64(index).saturating_mul(consts::STRIDE)
        }
    })
}

/// Extract a single chunk from the mel spectrogram, zero-padding as needed.
///
/// The right padding is capped at `BORDER_SIZE`:
/// `right = max(0, min(border_size, start + chunk_size - len(spect)))`.
fn extract_chunk<S>(mel: &Tensor, start: i64, pools: &PoolRegion<S>) -> Result<Tensor, BeatError>
where
    S: HasPool<f32>,
{
    let full_time = mel.shape[1];
    let n_mels = mel.shape[2];
    let full_time_i = as_i64(full_time);

    let actual_start = as_usize(start.max(0));
    let actual_end = as_usize((start + consts::CHUNK_SIZE).min(full_time_i));
    let pad_left = as_usize((-start).max(0));
    let n_frames = actual_end - actual_start;

    let pad_right =
        as_usize(0.max((start + consts::CHUNK_SIZE - full_time_i).min(consts::BORDER_SIZE)));

    let chunk_time = pad_left + n_frames + pad_right;
    let data_len = chunk_time
        .checked_mul(n_mels)
        .ok_or_else(|| BeatError::Inference {
            reason: "mel chunk size overflow".to_string(),
        })?;
    let mut data = pools.get_with_len::<f32>(data_len)?;

    for t in actual_start..actual_end {
        let src_offset = t * n_mels;
        let dst_t = pad_left + (t - actual_start);
        let dst_offset = dst_t * n_mels;
        data[dst_offset..dst_offset + n_mels]
            .copy_from_slice(&mel.data[src_offset..src_offset + n_mels]);
    }

    Ok(Tensor {
        data,
        shape: smallvec![1, chunk_time, n_mels],
    })
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::test_pools::{pools, sample_buffer};

    #[kithara::test(native, flash(false))]
    fn generate_starts_short() {
        // 100 frames — fits in a single chunk.
        let starts = generate_starts(100).collect::<Vec<_>>();
        assert_eq!(starts, vec![-6]);
    }

    #[kithara::test(native, flash(false))]
    fn generate_starts_exact_chunk() {
        // Exactly 1500 frames — needs 2 chunks: after border trimming the
        // first chunk only covers frames 0..1488.
        let starts = generate_starts(1500).collect::<Vec<_>>();
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[0], -6);
        assert_eq!(starts[1], 6);
    }

    #[kithara::test(native, flash(false))]
    fn generate_starts_two_chunks() {
        let starts = generate_starts(2000).collect::<Vec<_>>();
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[0], -6);
        // Last start adjusted: 2000 - (1500 - 6) = 506.
        assert_eq!(starts[1], 506);
    }

    #[kithara::test(native, flash(false))]
    fn generate_starts_long() {
        let starts = generate_starts(5000).collect::<Vec<_>>();
        assert_eq!(starts[0], -6);
        // Stride 1488: -6, 1482, 2970, last adjusted to 5000 - 1494 = 3506.
        assert_eq!(starts.len(), 4);
        assert_eq!(starts[1], 1482);
        assert_eq!(starts[2], 2970);
        assert_eq!(starts[3], 3506);
    }

    #[kithara::test(native, flash(false))]
    fn generate_starts_coverage() {
        // Every frame is covered by at least one chunk after border trimming.
        for full_time in [50usize, 100, 500, 1488, 1500, 2000, 3000, 5000, 7800] {
            let starts = generate_starts(full_time).collect::<Vec<_>>();
            let full_time_i = as_i64(full_time);
            let mut covered = vec![false; full_time];
            for &start in &starts {
                let pad_left = (-start).max(0);
                let actual_end = (start + consts::CHUNK_SIZE).min(full_time_i);
                let actual_start = start.max(0);
                let n_frames = actual_end - actual_start;
                let pad_right =
                    0.max((start + consts::CHUNK_SIZE - full_time_i).min(consts::BORDER_SIZE));
                let chunk_time = pad_left + n_frames + pad_right;
                let write_start = as_usize((start + consts::BORDER_SIZE).max(0));
                let write_end =
                    as_usize((start + chunk_time - consts::BORDER_SIZE).min(full_time_i));
                for c in &mut covered[write_start..write_end] {
                    *c = true;
                }
            }
            assert!(
                covered.iter().all(|&c| c),
                "not all frames covered for full_time={full_time}; first uncovered: {:?}",
                covered.iter().position(|&c| !c)
            );
        }
    }

    #[kithara::test(native, flash(false))]
    fn extract_chunk_short_audio() {
        // Short audio (100 frames < STRIDE): pad_left 6 + 100 + pad_right 6 = 112.
        let n_mels = 128;
        let full_time = 100;
        let pools = pools();
        let mel = Tensor {
            shape: smallvec![1, full_time, n_mels],
            data: sample_buffer(&pools, &vec![1.0; full_time * n_mels]),
        };

        let chunk = extract_chunk(&mel, -6, &pools)
            .unwrap_or_else(|error| panic!("extract chunk: {error}"));
        assert_eq!(chunk.shape.as_slice(), [1, 112, n_mels]);

        for t in 0..6 {
            assert_eq!(
                chunk.data[t * n_mels],
                0.0,
                "expected zero padding at t={t}"
            );
        }
        assert_eq!(chunk.data[6 * n_mels], 1.0);
        assert_eq!(chunk.data[105 * n_mels], 1.0);
        for t in 106..112 {
            assert_eq!(
                chunk.data[t * n_mels],
                0.0,
                "expected zero padding at t={t}"
            );
        }
    }

    #[kithara::test(native, flash(false))]
    fn extract_chunk_long_audio_first() {
        let n_mels = 128;
        let full_time = 5000;
        let pools = pools();
        let mel = Tensor {
            shape: smallvec![1, full_time, n_mels],
            data: sample_buffer(&pools, &vec![1.0; full_time * n_mels]),
        };

        let chunk = extract_chunk(&mel, -6, &pools)
            .unwrap_or_else(|error| panic!("extract chunk: {error}"));
        assert_eq!(
            chunk.shape.as_slice(),
            [1, as_usize(consts::CHUNK_SIZE), n_mels]
        );

        for t in 0..6 {
            assert_eq!(chunk.data[t * n_mels], 0.0);
        }
        assert_eq!(chunk.data[6 * n_mels], 1.0);
    }

    #[kithara::test(native, flash(false))]
    fn extract_chunk_long_audio_middle() {
        let n_mels = 128;
        let full_time = 5000;
        let pools = pools();
        let mel = Tensor {
            shape: smallvec![1, full_time, n_mels],
            data: sample_buffer(&pools, &vec![1.0; full_time * n_mels]),
        };

        let chunk = extract_chunk(&mel, 100, &pools)
            .unwrap_or_else(|error| panic!("extract chunk: {error}"));
        assert_eq!(
            chunk.shape.as_slice(),
            [1, as_usize(consts::CHUNK_SIZE), n_mels]
        );
        assert!(chunk.data.iter().all(|&v| v == 1.0));
    }
}
