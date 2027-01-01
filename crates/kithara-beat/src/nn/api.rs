use bon::bon;
use kithara_bufpool::{HasPool, PoolError, PoolRegion, SampleBuffer};
use kithara_config::ConfigOwner;
#[cfg(feature = "cuda")]
use ort::environment::Environment;
use thiserror::Error;

use crate::{
    detector::{BeatDetectError, BeatDetector},
    mark::RawBeats,
    nn::{
        config::BeatConfig,
        consts,
        inference::{BeatPredictor, extract_chunk, generate_starts, write_chunk_logits},
        mel::MelExtractor,
        postprocess,
    },
};

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum BeatError {
    #[error("model load failed ({model}): {reason}")]
    ModelLoad { model: &'static str, reason: String },
    #[error("inference failed: {reason}")]
    Inference { reason: String },
    #[error("buffer allocation failed: {0}")]
    Buffer(#[from] PoolError),
    #[cfg(feature = "cuda")]
    #[error("CUDA runtime library failed: {0}")]
    CudaLibrary(#[from] ort::LoadDynamicError),
    #[cfg(feature = "cuda")]
    #[error("CUDA runtime failed: {0}")]
    Cuda(#[from] ort::Error),
    #[cfg(feature = "cuda")]
    #[error("CUDA requires a caller-owned ONNX Runtime environment")]
    CudaEnvironmentMissing,
}

/// Spectrogram length for one prepared mel window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PreparedMelLayout {
    full_time: usize,
}

/// Mel chunks extracted from one mono window, in reverse start order.
#[derive(Debug)]
#[non_exhaustive]
pub struct PreparedMelWindow {
    layout: PreparedMelLayout,
    chunks: Vec<SampleBuffer>,
}

impl PreparedMelWindow {
    /// Prepared chunk buffers in reverse start order.
    #[must_use]
    pub fn chunks(&self) -> &[SampleBuffer] {
        &self.chunks
    }

    /// Layout and chunk buffers for later decode.
    #[must_use]
    pub fn split(self) -> (PreparedMelLayout, Vec<SampleBuffer>) {
        (self.layout, self.chunks)
    }
}

/// `beat_this` NN detector: mel, chunked inference, then peak picking.
#[derive(ConfigOwner)]
#[config_owner(config)]
pub struct BeatThis<S>
where
    S: HasPool<f32>,
{
    predictor: BeatPredictor,
    mel: MelExtractor,
    config: BeatConfig,
    pools: PoolRegion<S>,
}

#[bon]
impl<S> BeatThis<S>
where
    S: HasPool<f32>,
{
    /// Models from ONNX bytes, decoded with `config` using the selected backend.
    ///
    /// # Errors
    /// [`BeatError::ModelLoad`] when either model fails to parse.
    /// With `cuda`, a missing environment is `BeatError::CudaEnvironmentMissing`
    /// and runtime/provider errors are `BeatError::Cuda`.
    #[builder]
    pub fn new(
        mel_model: &[u8],
        beat_model: &[u8],
        pools: PoolRegion<S>,
        #[builder(default)] config: BeatConfig,
        #[cfg(feature = "cuda")] environment: Option<&Environment>,
    ) -> Result<Self, BeatError> {
        Ok(Self {
            pools,
            mel: MelExtractor::with_threads(mel_model, config.rten_threads())?,
            predictor: BeatPredictor::new(
                beat_model,
                &config,
                #[cfg(feature = "cuda")]
                environment,
            )?,
            config,
        })
    }

    /// Input: whole-track mono f32 at `22_050` Hz. Output: seconds.
    ///
    /// # Errors
    /// [`BeatError::Inference`] when a model run fails or emits an
    /// unexpected output shape.
    pub fn analyze(&self, mono_22050: &[f32]) -> Result<RawBeats, BeatError> {
        let prepared = self.prepare_mel_chunks(mono_22050)?;
        let logits = {
            let refs: Vec<&[f32]> = prepared.chunks().iter().map(|chunk| &chunk[..]).collect();
            self.predict_chunk_batch(&refs)?
        };
        let (layout, _) = prepared.split();
        self.decode_chunk_logits(&layout, &logits)
    }

    /// Extract CPU mel and split it into overlapping chunks.
    ///
    /// Chunks follow reverse chunk-start order.
    ///
    /// # Errors
    /// [`BeatError::Inference`] when mel extraction or chunking fails.
    pub fn prepare_mel_chunks(&self, mono_22050: &[f32]) -> Result<PreparedMelWindow, BeatError> {
        let mel = self.mel.extract(mono_22050, &self.pools)?;
        if mel.shape.len() != 3 || mel.shape[0] != 1 || mel.shape[2] != consts::MEL_BINS {
            return Err(BeatError::Inference {
                reason: format!("expected mel shape [1, T, 128], got {:?}", mel.shape),
            });
        }
        let full_time = mel.shape[1];
        let mut chunks: Vec<SampleBuffer> = Vec::new();
        for start in generate_starts(full_time).rev() {
            chunks.push(extract_chunk(&mel, start, &self.pools)?.data);
        }
        Ok(PreparedMelWindow {
            layout: PreparedMelLayout { full_time },
            chunks,
        })
    }

    /// Predict beat and downbeat logits for each chunk, preserving input order.
    ///
    /// # Errors
    /// [`BeatError::Inference`] when a chunk length is invalid or a model run fails.
    pub fn predict_chunk_batch(
        &self,
        chunks: &[&[f32]],
    ) -> Result<Vec<(SampleBuffer, SampleBuffer)>, BeatError> {
        self.predictor.predict_batch(chunks, &self.pools)
    }

    /// Aggregate chunk logits and decode beat marks.
    ///
    /// Writes each chunk in reverse start order into sentinel `-1000.0` buffers.
    ///
    /// # Errors
    /// [`BeatError::Inference`] when logit counts or lengths do not match the layout.
    pub fn decode_chunk_logits(
        &self,
        layout: &PreparedMelLayout,
        chunk_logits: &[(SampleBuffer, SampleBuffer)],
    ) -> Result<RawBeats, BeatError> {
        let expected_chunks = generate_starts(layout.full_time).count();
        if chunk_logits.len() != expected_chunks {
            return Err(BeatError::Inference {
                reason: format!(
                    "expected {expected_chunks} chunk logit pairs, got {}",
                    chunk_logits.len()
                ),
            });
        }
        let mut beat_logits = self.pools.get_with_len::<f32>(layout.full_time)?;
        beat_logits.fill(-1000.0);
        let mut downbeat_logits = self.pools.get_with_len::<f32>(layout.full_time)?;
        downbeat_logits.fill(-1000.0);
        let mut logits = (beat_logits, downbeat_logits);
        for (start, (beat, downbeat)) in generate_starts(layout.full_time).rev().zip(chunk_logits) {
            write_chunk_logits(start, beat, downbeat, layout.full_time, &mut logits)?;
        }
        let (beats, downbeats) = postprocess::decode(&logits.0, &logits.1, &self.config)?;
        Ok(RawBeats { beats, downbeats })
    }
}

impl<S> BeatDetector for BeatThis<S>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    fn detect(&self, mono_window: &[f32]) -> Result<RawBeats, BeatDetectError> {
        self.analyze(mono_window)
            .map_err(|error| BeatDetectError::Detect {
                reason: error.to_string(),
            })
    }
}
