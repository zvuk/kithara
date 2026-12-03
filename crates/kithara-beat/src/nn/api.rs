use bon::bon;
use kithara_bufpool::{HasPool, PoolError, PoolRegion};
use kithara_config::ConfigOwner;
#[cfg(feature = "cuda")]
use ort::environment::Environment;
use thiserror::Error;

use crate::{
    detector::{BeatDetectError, BeatDetector},
    mark::RawBeats,
    nn::{config::BeatConfig, inference::BeatPredictor, mel::MelExtractor, postprocess},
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
            mel: MelExtractor::try_from(mel_model)?,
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
        let mel = self.mel.extract(mono_22050, &self.pools)?;
        let (beat_logits, downbeat_logits) = self.predictor.predict(&mel, &self.pools)?;
        let (beats, downbeats) = postprocess::decode(&beat_logits, &downbeat_logits, &self.config)?;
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
