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
    max_batch_size: usize,
}

enum PredictorModel {
    Cpu(Box<RtenModel>),
    #[cfg(feature = "cuda")]
    Cuda(CudaModel),
}

impl BeatPredictor {
    pub(crate) fn new(
        bytes: &[u8],
        config: &BeatConfig,
        #[cfg(feature = "cuda")] environment: Option<&Environment>,
    ) -> Result<Self, BeatError> {
        let (model, max_batch_size) = match config.backend() {
            BeatBackend::Cpu => (
                PredictorModel::Cpu(Box::new(RtenModel::with_threads(
                    "beat",
                    bytes,
                    config.rten_threads(),
                )?)),
                consts::CPU_MAX_BATCH_SIZE,
            ),
            #[cfg(feature = "cuda")]
            BeatBackend::Cuda { device_id } => (
                PredictorModel::Cuda(CudaModel::new(
                    bytes,
                    device_id,
                    config.tf32(),
                    environment.ok_or(BeatError::CudaEnvironmentMissing)?,
                )?),
                config.cuda_batch_size().get(),
            ),
        };
        Ok(Self {
            model,
            max_batch_size,
        })
    }

    pub(crate) fn predict_batch<S>(
        &self,
        chunks: &[&[f32]],
        pools: &PoolRegion<S>,
    ) -> Result<Vec<(SampleBuffer, SampleBuffer)>, BeatError>
    where
        S: HasPool<f32>,
    {
        if chunks.is_empty() {
            return Ok(Vec::new());
        }

        let mut results: Vec<Option<(SampleBuffer, SampleBuffer)>> =
            (0..chunks.len()).map(|_| None).collect();
        let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            let time = chunk_time(chunk)?;
            if let Some((_, indices)) = groups
                .iter_mut()
                .find(|(group_time, _)| *group_time == time)
            {
                indices.push(index);
            } else {
                groups.push((time, vec![index]));
            }
        }

        for (time_frames, indices) in groups {
            for batch_indices in indices.chunks(self.max_batch_size) {
                let batch_chunks: Vec<&[f32]> =
                    batch_indices.iter().map(|&index| chunks[index]).collect();
                let batch_logits = self.run_homogeneous_batch(&batch_chunks, time_frames, pools)?;
                if batch_logits.len() != batch_indices.len() {
                    return Err(BeatError::Inference {
                        reason: format!(
                            "batch produced {} logit pairs, expected {}",
                            batch_logits.len(),
                            batch_indices.len()
                        ),
                    });
                }
                for (index, logits) in batch_indices.iter().copied().zip(batch_logits) {
                    results[index] = Some(logits);
                }
            }
        }

        results
            .into_iter()
            .map(|slot| {
                slot.ok_or_else(|| BeatError::Inference {
                    reason: "batch prediction missed a chunk".to_string(),
                })
            })
            .collect()
    }

    fn run_homogeneous_batch<S>(
        &self,
        chunks: &[&[f32]],
        time_frames: usize,
        pools: &PoolRegion<S>,
    ) -> Result<Vec<(SampleBuffer, SampleBuffer)>, BeatError>
    where
        S: HasPool<f32>,
    {
        match &self.model {
            PredictorModel::Cpu(model) => run_cpu_batch(model, chunks, time_frames, pools),
            #[cfg(feature = "cuda")]
            PredictorModel::Cuda(model) => model.run_batch(chunks, time_frames, pools),
        }
    }
}

fn chunk_time(chunk: &[f32]) -> Result<usize, BeatError> {
    if chunk.is_empty() || !chunk.len().is_multiple_of(consts::MEL_BINS) {
        return Err(BeatError::Inference {
            reason: format!(
                "chunk length {} is not a positive multiple of {}",
                chunk.len(),
                consts::MEL_BINS
            ),
        });
    }
    Ok(chunk.len() / consts::MEL_BINS)
}

fn run_cpu_batch<S>(
    model: &RtenModel,
    chunks: &[&[f32]],
    time_frames: usize,
    pools: &PoolRegion<S>,
) -> Result<Vec<(SampleBuffer, SampleBuffer)>, BeatError>
where
    S: HasPool<f32>,
{
    let batch = chunks.len();
    let chunk_len =
        time_frames
            .checked_mul(consts::MEL_BINS)
            .ok_or_else(|| BeatError::Inference {
                reason: "mel chunk size overflow".to_string(),
            })?;
    let data_len = batch
        .checked_mul(chunk_len)
        .ok_or_else(|| BeatError::Inference {
            reason: "mel batch size overflow".to_string(),
        })?;
    let mut data = pools.get_with_len::<f32>(data_len)?;
    for (index, chunk) in chunks.iter().enumerate() {
        if chunk.len() != chunk_len {
            return Err(BeatError::Inference {
                reason: format!("expected chunk length {chunk_len}, got {}", chunk.len()),
            });
        }
        let start = index * chunk_len;
        data[start..start + chunk_len].copy_from_slice(chunk);
    }
    let input = Tensor {
        data,
        shape: smallvec![batch, time_frames, consts::MEL_BINS],
    };
    let mut outputs = model.run(&[("spectrogram", &input)], pools)?;
    let beat = extract_output(&mut outputs, "beat", "beat_logits")?;
    let downbeat = extract_output(&mut outputs, "downbeat", "downbeat_logits")?;
    split_batch_logits(&beat, &downbeat, batch, time_frames, pools)
}

fn split_batch_logits<S>(
    beat: &Tensor,
    downbeat: &Tensor,
    batch: usize,
    time_frames: usize,
    pools: &PoolRegion<S>,
) -> Result<Vec<(SampleBuffer, SampleBuffer)>, BeatError>
where
    S: HasPool<f32>,
{
    let expected = batch
        .checked_mul(time_frames)
        .ok_or_else(|| BeatError::Inference {
            reason: "logit batch size overflow".to_string(),
        })?;
    if beat.data.len() != expected || downbeat.data.len() != expected {
        return Err(BeatError::Inference {
            reason: format!(
                "expected {expected} beat/downbeat logits, got {}/{}",
                beat.data.len(),
                downbeat.data.len()
            ),
        });
    }
    beat.data
        .chunks_exact(time_frames)
        .zip(downbeat.data.chunks_exact(time_frames))
        .map(|(beat_row, downbeat_row)| {
            let mut beat_buf = pools.get_with_len::<f32>(time_frames)?;
            beat_buf.copy_from_slice(beat_row);
            let mut downbeat_buf = pools.get_with_len::<f32>(time_frames)?;
            downbeat_buf.copy_from_slice(downbeat_row);
            Ok((beat_buf, downbeat_buf))
        })
        .collect()
}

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
pub(crate) fn generate_starts(full_time: usize) -> impl DoubleEndedIterator<Item = i64> {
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
pub(crate) fn extract_chunk<S>(
    mel: &Tensor,
    start: i64,
    pools: &PoolRegion<S>,
) -> Result<Tensor, BeatError>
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

fn expected_chunk_time(full_time: usize, start: i64) -> usize {
    let full_time_i = as_i64(full_time);
    let actual_start = as_usize(start.max(0));
    let actual_end = as_usize((start + consts::CHUNK_SIZE).min(full_time_i));
    let pad_left = as_usize((-start).max(0));
    let n_frames = actual_end - actual_start;
    let pad_right =
        as_usize(0.max((start + consts::CHUNK_SIZE - full_time_i).min(consts::BORDER_SIZE)));
    pad_left + n_frames + pad_right
}

pub(crate) fn write_chunk_logits(
    start: i64,
    beat: &[f32],
    downbeat: &[f32],
    full_time: usize,
    logits: &mut (SampleBuffer, SampleBuffer),
) -> Result<(), BeatError> {
    let border = as_usize(consts::BORDER_SIZE);
    let expected_time = expected_chunk_time(full_time, start);
    let chunk_time = beat.len();
    if chunk_time != expected_time
        || downbeat.len() != expected_time
        || chunk_time < border.saturating_mul(2)
    {
        return Err(BeatError::Inference {
            reason: format!(
                "expected {expected_time} beat/downbeat logits, got {}/{}",
                beat.len(),
                downbeat.len()
            ),
        });
    }

    let valid_beat = &beat[border..chunk_time - border];
    let valid_downbeat = &downbeat[border..chunk_time - border];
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

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::test_pools::{pools, sample_buffer};

    #[kithara::test(native)]
    fn generate_starts_short() {
        let starts = generate_starts(100).collect::<Vec<_>>();
        assert_eq!(starts, vec![-6]);
    }

    #[kithara::test(native)]
    fn generate_starts_exact_chunk() {
        let starts = generate_starts(1500).collect::<Vec<_>>();
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[0], -6);
        assert_eq!(starts[1], 6);
    }

    #[kithara::test(native)]
    fn generate_starts_two_chunks() {
        let starts = generate_starts(2000).collect::<Vec<_>>();
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[0], -6);
        assert_eq!(starts[1], 506);
    }

    #[kithara::test(native)]
    fn generate_starts_long() {
        let starts = generate_starts(5000).collect::<Vec<_>>();
        assert_eq!(starts[0], -6);
        assert_eq!(starts.len(), 4);
        assert_eq!(starts[1], 1482);
        assert_eq!(starts[2], 2970);
        assert_eq!(starts[3], 3506);
    }

    #[kithara::test(native)]
    fn generate_starts_coverage() {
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

    #[kithara::test(native)]
    fn extract_chunk_short_audio() {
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

    #[kithara::test(native)]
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

    #[kithara::test(native)]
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

    #[cfg(feature = "embed-small-model")]
    fn filled_chunk(time_frames: usize, seed: f32) -> Vec<f32> {
        (0..time_frames * consts::MEL_BINS)
            .map(|index| {
                let sample = index.to_f32().expect("chunk index fits in f32");
                (sample * 0.001 + seed).sin()
            })
            .collect()
    }

    #[cfg(feature = "embed-small-model")]
    fn max_abs_diff(left: &[f32], right: &[f32]) -> f32 {
        left.iter()
            .zip(right.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f32::max)
    }

    #[cfg(feature = "embed-small-model")]
    fn cpu_predictor() -> BeatPredictor {
        BeatPredictor::new(
            crate::BEAT_MODEL_BYTES,
            &BeatConfig::default(),
            #[cfg(feature = "cuda")]
            None,
        )
        .unwrap_or_else(|error| panic!("BeatPredictor: {error}"))
    }

    #[cfg(feature = "embed-small-model")]
    fn assert_batch_matches_unbatched(chunks: &[Vec<f32>]) {
        let predictor = cpu_predictor();
        let pools = pools();
        let refs: Vec<&[f32]> = chunks.iter().map(Vec::as_slice).collect();
        let batched = predictor
            .predict_batch(&refs, &pools)
            .unwrap_or_else(|error| panic!("predict_batch: {error}"));
        assert_eq!(batched.len(), chunks.len());
        for (index, chunk) in chunks.iter().enumerate() {
            let unbatched = predictor
                .predict_batch(&[chunk.as_slice()], &pools)
                .unwrap_or_else(|error| panic!("unbatched predict_batch: {error}"));
            assert_eq!(unbatched.len(), 1);
            assert!(
                max_abs_diff(&batched[index].0, &unbatched[0].0) <= 1e-3,
                "beat logits differ at chunk {index}"
            );
            assert!(
                max_abs_diff(&batched[index].1, &unbatched[0].1) <= 1e-3,
                "downbeat logits differ at chunk {index}"
            );
        }
    }

    #[kithara::test(native, timeout(Long), cfg(feature = "embed-small-model"))]
    fn predict_batch_matches_unbatched_homogeneous_chunks() {
        let chunks = vec![
            filled_chunk(128, 0.1),
            filled_chunk(128, 0.2),
            filled_chunk(128, 0.3),
        ];
        assert_batch_matches_unbatched(&chunks);
    }

    #[kithara::test(native, timeout(Long), cfg(feature = "embed-small-model"))]
    fn predict_batch_matches_unbatched_mixed_chunk_lengths() {
        let chunks = vec![
            filled_chunk(128, 0.1),
            filled_chunk(64, 0.2),
            filled_chunk(128, 0.3),
            filled_chunk(96, 0.4),
        ];
        assert_batch_matches_unbatched(&chunks);
    }
}
