use std::num::NonZeroUsize;
#[cfg(feature = "cuda")]
use std::{
    env::consts::{DLL_PREFIX, DLL_SUFFIX},
    path::PathBuf,
};

use kithara_config::Config;
#[cfg(feature = "cuda")]
use kithara_config::path_from_env;
use kithara_derive::Patch;

use crate::nn::backend::BeatBackend;

/// Model runtime and policy for turning raw logits into beat events.
#[derive(Clone, Debug, Config, PartialEq, Patch)]
#[config(default, fields(value))]
#[non_exhaustive]
pub struct BeatConfig {
    /// Beat predictor runtime; mel extraction remains on CPU.
    #[config(builder(default), get(copy))]
    backend: BeatBackend,
    /// Per-worker `RTen` thread cap. `None` uses the runtime default pool.
    #[config(get(copy))]
    rten_threads: Option<NonZeroUsize>,
    /// Resolved native GPU ONNX Runtime library used by the CUDA backend.
    ///
    /// Defaults to `ORT_DYLIB_PATH`, then the platform's native library filename.
    /// The runtime loads one library per process; configure this before any other
    /// runtime use and use the same library for every detector.
    #[cfg(feature = "cuda")]
    #[config(builder(default = default_library_path()), get(ref))]
    ort_library_path: PathBuf,
    /// Homogeneous CUDA batch size for beat chunks.
    #[cfg(feature = "cuda")]
    #[config(builder(default = default_cuda_batch_size()), get(copy))]
    cuda_batch_size: NonZeroUsize,
    /// Enable TF32 tensor-core math on CUDA. Default is `false`.
    #[cfg(feature = "cuda")]
    #[config(builder(default = false), get(copy))]
    tf32: bool,
    /// Logit a frame must exceed to be a peak candidate; `0.0` is an even chance.
    #[config(builder(default = 0.0))]
    pub peak_threshold: f32,
    /// Frames within which consecutive peaks collapse to their mean position.
    #[config(builder(default = 1))]
    pub dedup_width: usize,
    /// Half-width, in model frames, of the max-pool window a frame must win.
    /// The default keeps beats at least 120 ms apart at 50 fps.
    #[config(builder(default = 3))]
    pub peak_half_width: usize,
}

impl BeatConfig {
    /// Copy with CUDA TF32 enabled or disabled.
    #[cfg(feature = "cuda")]
    #[must_use]
    pub const fn with_tf32(mut self, enabled: bool) -> Self {
        self.tf32 = enabled;
        self
    }
}

#[cfg(feature = "cuda")]
fn default_library_path() -> PathBuf {
    path_from_env("ORT_DYLIB_PATH")
        .unwrap_or_else(|| PathBuf::from(format!("{DLL_PREFIX}onnxruntime{DLL_SUFFIX}")))
}

#[cfg(feature = "cuda")]
fn default_cuda_batch_size() -> NonZeroUsize {
    NonZeroUsize::new(8).unwrap_or(NonZeroUsize::MIN)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::num::NonZeroUsize;
    #[cfg(feature = "cuda")]
    use std::path::PathBuf;

    use kithara_test_utils::kithara;

    use super::{BeatBackend, BeatConfig, BeatConfigPatch};

    #[kithara::test(native)]
    fn a_patch_writes_only_the_field_it_names() {
        let mut config = BeatConfig::builder().dedup_width(4).build();

        let patch: BeatConfigPatch =
            serde_yaml_ng::from_str("peak_half_width: 5\n").expect("valid patch document");
        config.apply(patch);

        assert_eq!(config.peak_half_width, 5);
        assert_eq!(
            config.dedup_width, 4,
            "an unnamed field keeps its seeded value"
        );
        assert_eq!(config.backend(), BeatBackend::Cpu);
    }

    #[kithara::test(native)]
    fn default_rten_threads_is_none() {
        assert_eq!(BeatConfig::default().rten_threads(), None);
    }

    #[kithara::test(native)]
    fn builder_sets_rten_threads() {
        let threads = NonZeroUsize::new(2).expect("non-zero thread count");
        let config = BeatConfig::builder().rten_threads(threads).build();
        assert_eq!(config.rten_threads(), Some(threads));
    }

    #[kithara::test(native, cfg(feature = "cuda"))]
    fn a_document_patch_configures_the_model_runtime() {
        let mut config = BeatConfig::default();
        let patch: BeatConfigPatch = serde_json::from_str(
            r#"{"backend":{"cuda":{"device_id":2}},"ort_library_path":"configured-runtime"}"#,
        )
        .expect("runtime configuration document");
        config.apply(patch);

        assert_eq!(config.backend(), BeatBackend::Cuda { device_id: 2 });
        assert_eq!(
            config.ort_library_path(),
            &PathBuf::from("configured-runtime")
        );
        assert_eq!(config.peak_threshold, 0.0);
        assert_eq!(config.dedup_width, 1);
        assert_eq!(config.peak_half_width, 3);
    }

    #[kithara::test(native, cfg(feature = "cuda"))]
    fn default_cuda_batch_size_is_eight() {
        assert_eq!(
            BeatConfig::default().cuda_batch_size(),
            NonZeroUsize::new(8).expect("non-zero batch size")
        );
    }

    #[kithara::test(native, cfg(feature = "cuda"))]
    fn builder_sets_cuda_batch_size() {
        let batch = NonZeroUsize::new(4).expect("non-zero batch size");
        let config = BeatConfig::builder().cuda_batch_size(batch).build();
        assert_eq!(config.cuda_batch_size(), batch);
    }

    #[kithara::test(native, cfg(feature = "cuda"))]
    fn default_tf32_is_false() {
        assert!(!BeatConfig::default().tf32());
    }

    #[kithara::test(native, cfg(feature = "cuda"))]
    fn with_tf32_sets_the_flag() {
        let config = BeatConfig::default().with_tf32(true);
        assert!(config.tf32());
        assert!(!config.with_tf32(false).tf32());
    }
}
