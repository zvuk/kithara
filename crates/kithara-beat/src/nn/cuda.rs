#[cfg(test)]
use std::collections::HashMap;

use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use kithara_platform::sync::Mutex;
use num_traits::cast::ToPrimitive;
use ort::{
    Error,
    environment::Environment,
    ep::CUDA,
    memory::{AllocationDevice, Allocator, AllocatorType, MemoryInfo, MemoryType},
    session::{
        IoBinding, Session,
        builder::{GraphOptimizationLevel, SessionBuilder},
    },
    value::Tensor as OrtTensor,
};
use smallvec::SmallVec;

#[cfg(test)]
use crate::nn::runtime::Tensor;
use crate::nn::{api::BeatError, consts};

struct CudaSessionState {
    session: Session,
    binding: IoBinding,
    input_allocator: Allocator,
    output_allocator: Allocator,
    cached_shape: Option<(usize, usize)>,
    input_tensor: Option<OrtTensor<f32>>,
}

/// Owns the mutable native session; concurrent analysis serializes model runs.
pub(crate) struct CudaModel {
    state: Mutex<CudaSessionState>,
    beat_output: String,
    downbeat_output: String,
}

impl CudaModel {
    pub(crate) fn new(
        bytes: &[u8],
        device_id: i32,
        tf32: bool,
        environment: &Environment,
    ) -> Result<Self, BeatError> {
        let session = Self::builder(device_id, tf32, environment)?.commit_from_memory(bytes)?;
        Self::try_from((session, device_id))
    }

    pub(crate) fn builder(
        device_id: i32,
        tf32: bool,
        environment: &Environment,
    ) -> Result<SessionBuilder, BeatError> {
        Ok(Session::builder(environment)?
            .with_execution_providers([CUDA::default()
                .with_device_id(device_id)
                .with_tf32(tf32)
                .build()
                .error_on_failure()])
            .map_err(Error::from)?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(Error::from)?
            .with_intra_threads(1)
            .map_err(Error::from)?)
    }

    fn build_with_session(session: Session, device_id: i32) -> Result<Self, BeatError> {
        let beat_output = resolve_output_name(&session, "beat", "beat_logits")?;
        let downbeat_output = resolve_output_name(&session, "downbeat", "downbeat_logits")?;
        let binding = session.create_binding()?;
        let input_allocator = Allocator::new(
            &session,
            MemoryInfo::new(
                AllocationDevice::CUDA_PINNED,
                device_id,
                AllocatorType::Device,
                MemoryType::CPUInput,
            )?,
        )?;
        let output_allocator = Allocator::new(
            &session,
            MemoryInfo::new(
                AllocationDevice::CUDA_PINNED,
                device_id,
                AllocatorType::Device,
                MemoryType::CPUOutput,
            )?,
        )?;
        Ok(Self {
            state: Mutex::new(CudaSessionState {
                session,
                binding,
                input_allocator,
                output_allocator,
                cached_shape: None,
                input_tensor: None,
            }),
            beat_output,
            downbeat_output,
        })
    }

    #[cfg(test)]
    pub(crate) fn run<S>(
        &self,
        input: &Tensor,
        pools: &PoolRegion<S>,
    ) -> Result<HashMap<String, Tensor>, BeatError>
    where
        S: HasPool<f32>,
    {
        if input.shape.len() != 3 || input.shape[0] != 1 || input.shape[2] != consts::MEL_BINS {
            return Err(BeatError::Inference {
                reason: format!(
                    "expected CUDA input shape [1, T, 128], got {:?}",
                    input.shape
                ),
            });
        }
        let time_frames = input.shape[1];
        let mut pairs = self.run_batch(&[&input.data[..]], time_frames, pools)?;
        let (beat, downbeat) = pairs.pop().ok_or_else(|| BeatError::Inference {
            reason: "CUDA run produced no chunk logits".to_string(),
        })?;
        let mut outputs = HashMap::with_capacity(2);
        outputs.insert(
            self.beat_output.clone(),
            Tensor {
                data: beat,
                shape: SmallVec::from_slice(&[time_frames]),
            },
        );
        outputs.insert(
            self.downbeat_output.clone(),
            Tensor {
                data: downbeat,
                shape: SmallVec::from_slice(&[time_frames]),
            },
        );
        Ok(outputs)
    }

    pub(crate) fn run_batch<S>(
        &self,
        chunks: &[&[f32]],
        time_frames: usize,
        pools: &PoolRegion<S>,
    ) -> Result<Vec<(SampleBuffer, SampleBuffer)>, BeatError>
    where
        S: HasPool<f32>,
    {
        let batch = chunks.len();
        if batch == 0 || time_frames == 0 {
            return Err(BeatError::Inference {
                reason: "CUDA batch is empty".to_string(),
            });
        }
        let chunk_len =
            time_frames
                .checked_mul(consts::MEL_BINS)
                .ok_or_else(|| BeatError::Inference {
                    reason: "CUDA chunk size overflow".to_string(),
                })?;
        if chunks.iter().any(|chunk| chunk.len() != chunk_len) {
            return Err(BeatError::Inference {
                reason: format!(
                    "CUDA batch chunks must each have length {chunk_len} ({time_frames} * 128)"
                ),
            });
        }

        let mut guard = self.state.lock();
        let state = &mut *guard;
        if state.cached_shape != Some((batch, time_frames)) {
            bind_batch_shape(
                state,
                batch,
                time_frames,
                &self.beat_output,
                &self.downbeat_output,
            )?;
        }

        {
            let input_tensor = state
                .input_tensor
                .as_mut()
                .ok_or_else(|| BeatError::Inference {
                    reason: "CUDA input tensor is missing".to_string(),
                })?;
            let dest = input_tensor.extract_tensor_mut().1;
            let expected = batch
                .checked_mul(chunk_len)
                .ok_or_else(|| BeatError::Inference {
                    reason: "CUDA batch size overflow".to_string(),
                })?;
            if dest.len() != expected {
                return Err(BeatError::Inference {
                    reason: format!(
                        "CUDA input tensor length {}, expected {expected}",
                        dest.len()
                    ),
                });
            }
            for (index, chunk) in chunks.iter().enumerate() {
                let start = index * chunk_len;
                dest[start..start + chunk_len].copy_from_slice(chunk);
            }
        }

        let input_tensor = state
            .input_tensor
            .as_ref()
            .ok_or_else(|| BeatError::Inference {
                reason: "CUDA input tensor is missing".to_string(),
            })?;
        state.binding.bind_input("spectrogram", input_tensor)?;
        let outputs = state.session.run_binding(&state.binding)?;
        copy_batch_logits(
            &outputs,
            &self.beat_output,
            &self.downbeat_output,
            batch,
            time_frames,
            pools,
        )
    }
}

impl TryFrom<(Session, i32)> for CudaModel {
    type Error = BeatError;

    fn try_from((session, device_id): (Session, i32)) -> Result<Self, Self::Error> {
        Self::build_with_session(session, device_id)
    }
}

fn resolve_output_name(
    session: &Session,
    primary: &str,
    fallback: &str,
) -> Result<String, BeatError> {
    let mut names: Vec<&str> = Vec::with_capacity(session.outputs().len());
    for output in session.outputs() {
        names.push(output.name());
    }
    if names.contains(&primary) {
        return Ok(primary.to_owned());
    }
    if names.contains(&fallback) {
        return Ok(fallback.to_owned());
    }
    Err(BeatError::Inference {
        reason: format!(
            "CUDA model missing output '{primary}' (also tried '{fallback}'); available: {names:?}"
        ),
    })
}

fn bind_batch_shape(
    state: &mut CudaSessionState,
    batch: usize,
    time_frames: usize,
    beat_output: &str,
    downbeat_output: &str,
) -> Result<(), BeatError> {
    let input_tensor = OrtTensor::<f32>::new(
        &state.input_allocator,
        [batch, time_frames, consts::MEL_BINS],
    )?;
    let beat_tensor = OrtTensor::<f32>::new(&state.output_allocator, [batch, time_frames])?;
    let downbeat_tensor = OrtTensor::<f32>::new(&state.output_allocator, [batch, time_frames])?;
    state.cached_shape = None;
    state.input_tensor = None;
    state.binding.clear();
    state.binding.bind_output(beat_output, beat_tensor)?;
    state
        .binding
        .bind_output(downbeat_output, downbeat_tensor)?;
    state.input_tensor = Some(input_tensor);
    state.cached_shape = Some((batch, time_frames));
    Ok(())
}

fn copy_batch_logits<S>(
    outputs: &ort::session::SessionOutputs<'_>,
    beat_output: &str,
    downbeat_output: &str,
    batch: usize,
    time_frames: usize,
    pools: &PoolRegion<S>,
) -> Result<Vec<(SampleBuffer, SampleBuffer)>, BeatError>
where
    S: HasPool<f32>,
{
    let beat_values = extract_batch_output(outputs, beat_output, batch, time_frames)?;
    let downbeat_values = extract_batch_output(outputs, downbeat_output, batch, time_frames)?;
    beat_values
        .chunks_exact(time_frames)
        .zip(downbeat_values.chunks_exact(time_frames))
        .map(|(beat_row, downbeat_row)| {
            let mut beat = pools.get_with_len::<f32>(time_frames)?;
            beat.copy_from_slice(beat_row);
            let mut downbeat = pools.get_with_len::<f32>(time_frames)?;
            downbeat.copy_from_slice(downbeat_row);
            Ok((beat, downbeat))
        })
        .collect()
}

fn extract_batch_output<'a>(
    outputs: &'a ort::session::SessionOutputs<'_>,
    name: &str,
    batch: usize,
    time_frames: usize,
) -> Result<&'a [f32], BeatError> {
    let value = outputs.get(name).ok_or_else(|| BeatError::Inference {
        reason: format!("CUDA output '{name}' is missing"),
    })?;
    let (dimensions, values) = value.try_extract_tensor::<f32>()?;
    let shape: SmallVec<[usize; 4]> = dimensions
        .iter()
        .copied()
        .map(|dim| {
            dim.to_usize().ok_or_else(|| BeatError::Inference {
                reason: format!("CUDA output '{name}' has invalid dimensions"),
            })
        })
        .collect::<Result<_, _>>()?;
    if shape.as_slice() != [batch, time_frames] {
        return Err(BeatError::Inference {
            reason: format!(
                "CUDA output '{name}' shape {:?}, expected [{batch}, {time_frames}]",
                shape
            ),
        });
    }
    let expected = batch
        .checked_mul(time_frames)
        .ok_or_else(|| BeatError::Inference {
            reason: "CUDA output size overflow".to_string(),
        })?;
    if values.len() != expected {
        return Err(BeatError::Inference {
            reason: format!(
                "CUDA output '{name}' length {}, expected {expected}",
                values.len()
            ),
        });
    }
    Ok(values)
}

#[cfg(all(test, feature = "embed-small-model"))]
mod tests {
    use std::fs;

    use kithara_config::path_from_env;
    use kithara_test_utils::kithara;
    use serde_json::Value;
    use smallvec::smallvec;

    use super::CudaModel;
    use crate::{
        BEAT_MODEL_BYTES,
        nn::{config::BeatConfig, runtime::Tensor},
        test_pools::pools,
    };

    fn filled_chunk(time_frames: usize, seed: f32) -> Vec<f32> {
        (0..time_frames * 128)
            .map(|index| {
                let sample =
                    num_traits::cast::ToPrimitive::to_f32(&index).expect("chunk index fits in f32");
                (sample * 0.001 + seed).sin()
            })
            .collect()
    }

    fn max_abs_diff(left: &[f32], right: &[f32]) -> f32 {
        left.iter()
            .zip(right.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f32::max)
    }

    #[kithara::test(native, flash(false))]
    #[ignore = "run: just test run --flash=off --net-backend=none --features embed-small-model,cuda --run-ignored=only '--narrow=binary_id(=kithara-beat) & test(~native_cuda_model_profile_contains_compute_kernels)'"]
    fn native_cuda_model_profile_contains_compute_kernels() {
        let directory = path_from_env("KITHARA_BEAT_CUDA_PROFILE_DIR")
            .expect("explicit profile artifact directory");
        assert!(
            directory.is_absolute(),
            "profile artifacts need an absolute path"
        );
        fs::create_dir_all(&directory).expect("profile directory");
        let config = BeatConfig::default();
        let environment = ort::init_from(config.ort_library_path())
            .expect("configured native library")
            .build()
            .expect("caller-owned runtime environment");
        let session = CudaModel::builder(0, config.tf32(), &environment)
            .expect("CUDA session builder")
            .with_profiling(directory.join(format!("beat-this-cuda-{}", std::process::id())))
            .expect("profile enabled")
            .commit_from_memory(BEAT_MODEL_BYTES)
            .expect("same embedded CUDA predictor");
        let model = CudaModel::try_from((session, 0)).expect("CUDA model from profiled session");
        let pools = pools();
        let mut data = pools
            .get_with_len::<f32>(1500 * 128)
            .expect("pooled model input");
        data.fill(1.0);
        let input = Tensor {
            data,
            shape: smallvec![1, 1500, 128],
        };
        for _ in 0..2 {
            let output = model.run(&input, &pools).expect("native CudaModel run");
            assert_eq!(output.len(), 2);
            for tensor in output.values() {
                assert_eq!(tensor.data.len(), 1500);
                assert!(tensor.data.iter().all(|value| value.is_finite()));
            }
        }
        let profile = model
            .state
            .lock()
            .session
            .end_profiling()
            .expect("native profile");
        let events: Vec<Value> =
            serde_json::from_slice(&fs::read(&profile).expect("profile bytes"))
                .expect("profile events");
        let kernels: Vec<_> = events
            .iter()
            .filter(|event| {
                let args = &event["args"];
                event["cat"] == "Node"
                    && args["provider"] == "CUDAExecutionProvider"
                    && event["dur"].as_f64().is_some_and(|duration| duration > 0.0)
                    && args["op_name"].as_str().is_some_and(|name| {
                        matches!(
                            name,
                            "MatMul"
                                | "Gemm"
                                | "Conv"
                                | "FusedMatMul"
                                | "Attention"
                                | "LayerNormalization"
                                | "FusedConv"
                                | "SkipLayerNormalization"
                        )
                    })
            })
            .collect();
        assert!(
            !kernels.is_empty(),
            "native predictor must execute CUDA compute kernels, not only copies/provider registration"
        );
        eprintln!(
            "native CUDA compute events={} profile={profile}",
            kernels.len()
        );
    }

    #[kithara::test(native, flash(false))]
    #[ignore = "run: just test run --flash=off --net-backend=none --features embed-small-model,cuda --run-ignored=only '--narrow=binary_id(=kithara-beat) & test(~native_cuda_batch_matches_unbatched)'"]
    fn native_cuda_batch_matches_unbatched() {
        let config = BeatConfig::default();
        let environment = ort::init_from(config.ort_library_path())
            .expect("configured native library")
            .build()
            .expect("caller-owned runtime environment");
        let model =
            CudaModel::new(BEAT_MODEL_BYTES, 0, config.tf32(), &environment).expect("CUDA model");
        let pools = pools();
        let homogeneous = [
            filled_chunk(1500, 0.1),
            filled_chunk(1500, 0.2),
            filled_chunk(1500, 0.3),
        ];
        let homogeneous_refs: Vec<&[f32]> = homogeneous.iter().map(Vec::as_slice).collect();
        let batched = model
            .run_batch(&homogeneous_refs, 1500, &pools)
            .expect("homogeneous CUDA batch");
        assert_eq!(batched.len(), 3);
        for (index, chunk) in homogeneous.iter().enumerate() {
            let unbatched = model
                .run_batch(&[chunk.as_slice()], 1500, &pools)
                .expect("unbatched CUDA chunk");
            assert!(
                max_abs_diff(&batched[index].0, &unbatched[0].0) <= 1e-3,
                "beat logits differ for homogeneous chunk {index}"
            );
            assert!(
                max_abs_diff(&batched[index].1, &unbatched[0].1) <= 1e-3,
                "downbeat logits differ for homogeneous chunk {index}"
            );
        }

        let tails = [filled_chunk(742, 0.4), filled_chunk(742, 0.5)];
        let tail_refs: Vec<&[f32]> = tails.iter().map(Vec::as_slice).collect();
        let batched_tail = model
            .run_batch(&tail_refs, 742, &pools)
            .expect("tail CUDA batch");
        assert_eq!(batched_tail.len(), 2);
        for (index, chunk) in tails.iter().enumerate() {
            let unbatched = model
                .run_batch(&[chunk.as_slice()], 742, &pools)
                .expect("unbatched tail chunk");
            assert!(
                max_abs_diff(&batched_tail[index].0, &unbatched[0].0) <= 1e-3,
                "beat logits differ for tail chunk {index}"
            );
            assert!(
                max_abs_diff(&batched_tail[index].1, &unbatched[0].1) <= 1e-3,
                "downbeat logits differ for tail chunk {index}"
            );
        }

        let cpu = crate::BeatThis::builder()
            .mel_model(crate::MEL_MODEL_BYTES)
            .beat_model(BEAT_MODEL_BYTES)
            .pools(pools.clone())
            .config(BeatConfig::default())
            .build()
            .expect("CPU BeatThis");
        let cuda_b1 = crate::BeatThis::builder()
            .mel_model(crate::MEL_MODEL_BYTES)
            .beat_model(BEAT_MODEL_BYTES)
            .pools(pools.clone())
            .config(
                BeatConfig::builder()
                    .backend(crate::BeatBackend::Cuda { device_id: 0 })
                    .cuda_batch_size(std::num::NonZeroUsize::MIN)
                    .build(),
            )
            .environment(&environment)
            .build()
            .expect("CUDA batch=1 BeatThis");
        let cuda_b4 = crate::BeatThis::builder()
            .mel_model(crate::MEL_MODEL_BYTES)
            .beat_model(BEAT_MODEL_BYTES)
            .pools(pools)
            .config(
                BeatConfig::builder()
                    .backend(crate::BeatBackend::Cuda { device_id: 0 })
                    .cuda_batch_size(std::num::NonZeroUsize::new(4).expect("non-zero batch"))
                    .build(),
            )
            .environment(&environment)
            .build()
            .expect("CUDA batch=4 BeatThis");
        let multi_window_pcm: Vec<f32> = (0..(22_050 * 45))
            .map(|i| {
                let t =
                    num_traits::cast::ToPrimitive::to_f32(&i).expect("index fits f32") / 22_050.0;
                let beat_phase = t * 2.0;
                let beat_index =
                    num_traits::cast::ToPrimitive::to_u32(&beat_phase.floor()).unwrap_or(0);
                let bar_accent = if beat_index.is_multiple_of(4) {
                    1.0
                } else {
                    0.45
                };
                let env = (-(beat_phase.fract()) * 25.0).exp();
                bar_accent * env * (t * 2.0 * std::f32::consts::PI * 90.0).sin()
            })
            .collect();
        let cpu_marks = cpu.analyze(&multi_window_pcm).expect("CPU multi-window");
        let cuda_b1_marks = cuda_b1
            .analyze(&multi_window_pcm)
            .expect("CUDA batch=1 multi-window");
        let cuda_b4_marks = cuda_b4
            .analyze(&multi_window_pcm)
            .expect("CUDA batch=4 multi-window");
        assert!(!cpu_marks.beats.is_empty());
        assert!(!cpu_marks.downbeats.is_empty());
        for (label, other) in [("cpu", &cpu_marks), ("cuda_b1", &cuda_b1_marks)] {
            assert_eq!(
                other.beats.len(),
                cuda_b4_marks.beats.len(),
                "beat count mismatch vs {label}"
            );
            assert_eq!(
                other.downbeats.len(),
                cuda_b4_marks.downbeats.len(),
                "downbeat count mismatch vs {label}"
            );
            for (a, b) in other.beats.iter().zip(&cuda_b4_marks.beats) {
                assert!((a.at - b.at).abs() <= 0.02, "beat drift vs {label}");
            }
            for (a, b) in other.downbeats.iter().zip(&cuda_b4_marks.downbeats) {
                assert!((a.at - b.at).abs() <= 0.02, "downbeat drift vs {label}");
            }
        }
    }
}
