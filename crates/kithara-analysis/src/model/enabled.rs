use kithara_bufpool::{HasPool, PoolRegion};
use kithara_platform::sync::Arc;
use kithara_resampler::{ResamplerBackend, ResamplerQuality};
use sha2::{Digest, Sha256};

use crate::{
    BeatAnalysisConfig,
    beat::{
        BeatDetectorKind, DETECTOR_AUDIO_TAG, GRID_SEMANTICS_TAG, GridParams, SELECTED_DETECTOR,
        build_detector,
    },
};

pub(crate) fn detector<B, S>(
    config: &BeatAnalysisConfig<B>,
    pools: &PoolRegion<S>,
) -> Result<Option<Arc<dyn crate::beat::BeatDetector>>, kithara_beat::BeatDetectError>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    build_detector(SELECTED_DETECTOR, config, pools).map(|detector| Some(Arc::from(detector)))
}

pub(crate) fn tag<B>(config: &BeatAnalysisConfig<B>) -> String
where
    B: ResamplerBackend,
{
    tag_for(SELECTED_DETECTOR, config)
}

fn tag_for<B>(kind: BeatDetectorKind, config: &BeatAnalysisConfig<B>) -> String
where
    B: ResamplerBackend,
{
    let mut semantic = Sha256::new();
    semantic.update(DETECTOR_AUDIO_TAG);
    semantic.update(GRID_SEMANTICS_TAG);
    semantic.update(b"projection:phase-coherence:v2");
    let GridParams {
        max_bar_ratio,
        median_trust_ratio,
        merge_ratio_eps,
        min_bar_ratio,
        min_gap_ratio,
        outlier_ratio,
        residual_ms,
        align_bars,
        min_leaf_bars,
        outlier_window,
        stable_window_bars,
    } = GridParams::default();
    for value in [
        max_bar_ratio,
        median_trust_ratio,
        merge_ratio_eps,
        min_bar_ratio,
        min_gap_ratio,
        outlier_ratio,
        residual_ms,
    ] {
        semantic.update(value.to_le_bytes());
    }
    for value in [
        align_bars,
        min_leaf_bars,
        outlier_window,
        stable_window_bars,
    ] {
        semantic.update(u64::try_from(value).unwrap_or(u64::MAX).to_le_bytes());
    }
    for value in [
        config.target_rate,
        config.detector_min_window_seconds,
        config.detector_window_seconds,
        config.detector_overlap_seconds,
    ] {
        semantic.update(value.to_le_bytes());
    }
    semantic.update(
        u64::try_from(config.block_frames)
            .unwrap_or(u64::MAX)
            .to_le_bytes(),
    );
    semantic.update(config.resampler_backend().name());
    semantic.update([match config.resampler_quality {
        ResamplerQuality::Fast => 0,
        ResamplerQuality::Normal => 1,
        ResamplerQuality::Good => 2,
        ResamplerQuality::High => 3,
    }]);
    match kind {
        #[cfg(feature = "beat-nn")]
        BeatDetectorKind::NnBeatThis => {
            semantic.update(config.beat.peak_threshold.to_le_bytes());
            semantic.update(
                u64::try_from(config.beat.dedup_width)
                    .unwrap_or(u64::MAX)
                    .to_le_bytes(),
            );
            semantic.update(
                u64::try_from(config.beat.peak_half_width)
                    .unwrap_or(u64::MAX)
                    .to_le_bytes(),
            );
        }
        #[cfg(feature = "beat-dsp")]
        BeatDetectorKind::DspSpectral => semantic.update(format!("{:?}", config.tempo())),
    }
    let digest = semantic.finalize();
    let parameters = u64::from_le_bytes(std::array::from_fn(|index| digest[index]));
    format!(
        "{}:sr{}:p{parameters:016x}:v1",
        kind.model_tag(),
        config.target_rate
    )
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "beat-cuda")]
    use std::num::NonZeroUsize;

    use kithara_resampler::NoResamplerBackend;
    use kithara_test_utils::kithara;

    use super::*;

    fn config() -> BeatAnalysisConfig<NoResamplerBackend> {
        BeatAnalysisConfig::builder()
            .resampler_backend(NoResamplerBackend)
            .build()
    }

    #[cfg(feature = "beat-dsp")]
    fn alternate_tempo() -> BeatAnalysisConfig<NoResamplerBackend> {
        BeatAnalysisConfig::builder()
            .resampler_backend(NoResamplerBackend)
            .tempo(
                kithara_beat::Tempo::builder()
                    .tolerance(config().tempo().tolerance() * 2.0)
                    .build()
                    .unwrap(),
            )
            .build()
    }

    #[kithara::test(cfg(feature = "beat-dsp"))]
    fn the_dsp_tag_tracks_its_tempo_policy() {
        assert_ne!(
            tag_for(BeatDetectorKind::DspSpectral, &config()),
            tag_for(BeatDetectorKind::DspSpectral, &alternate_tempo())
        );
    }

    #[kithara::test(cfg(all(feature = "beat-nn", feature = "beat-dsp")))]
    fn the_nn_tag_ignores_the_dsp_tempo_policy() {
        assert_eq!(
            tag_for(BeatDetectorKind::NnBeatThis, &config()),
            tag_for(BeatDetectorKind::NnBeatThis, &alternate_tempo())
        );
    }

    #[kithara::test(cfg(all(feature = "beat-nn", feature = "beat-dsp")))]
    fn the_dsp_tag_ignores_nn_peak_picking() {
        let initial = config();
        let mut changed = initial.clone();
        changed.beat.dedup_width += 1;
        assert_eq!(
            tag_for(BeatDetectorKind::DspSpectral, &initial),
            tag_for(BeatDetectorKind::DspSpectral, &changed)
        );
    }

    #[kithara::test]
    fn compact_tag_tracks_semantics_without_debug_fields() {
        let initial = config();
        let tag = tag(&initial);
        assert!(tag.len() <= 64, "{tag}");
        for forbidden in ["backend", "ort_library_path", "BeatAnalysisConfig", "{"] {
            assert!(!tag.contains(forbidden), "{tag}");
        }
        let mut changed = initial.clone();
        changed.detector_window_seconds += 1;
        assert_ne!(tag, super::tag(&changed));
    }

    #[kithara::test(cfg(feature = "beat-cuda"))]
    fn cpu_and_cuda_have_the_same_semantic_tag() {
        let cpu = config();
        let mut cuda = config();
        cuda.beat = kithara_beat::BeatConfig::builder()
            .backend(kithara_beat::BeatBackend::Cuda { device_id: 7 })
            .ort_library_path(std::path::PathBuf::from("/custom/onnxruntime"))
            .cuda_batch_size(NonZeroUsize::new(16).expect("batch size is non-zero"))
            .maybe_rten_threads(Some(
                NonZeroUsize::new(4).expect("thread count is non-zero"),
            ))
            .build()
            .with_tf32(true);
        assert_eq!(tag(&cpu), tag(&cuda));
    }

    #[kithara::test(native, cfg(feature = "beat-cuda"))]
    fn a_detector_the_caller_cannot_run_is_refused_not_dropped() {
        let pools = kithara_test_utils::bufpool::pools();
        let mut cuda = config();
        cuda.beat = kithara_beat::BeatConfig::builder()
            .backend(kithara_beat::BeatBackend::Cuda { device_id: 0 })
            .build();
        assert!(
            matches!(
                detector(&cuda, &pools),
                Err(kithara_beat::BeatDetectError::Init { .. })
            ),
            "a CUDA detector without a caller environment must fail, not disable beat analysis"
        );
        assert!(
            matches!(
                crate::AnalysisWorker::try_new(
                    crate::AnalysisWorkerConfig::for_builder(
                        crate::AnalyzerBuilder::<NoResamplerBackend, _>::new(pools)
                            .with_beat_config(cuda)
                            .with_beat(),
                    )
                    .build(),
                ),
                Err(kithara_beat::BeatDetectError::Init { .. })
            ),
            "the worker must refuse a detector it cannot build before it starts a dispatcher"
        );
    }

    #[kithara::test(native)]
    fn the_tag_names_the_detector_that_was_built() {
        let pools = kithara_test_utils::bufpool::pools();
        assert!(
            build_detector(SELECTED_DETECTOR, &config(), &pools).is_ok(),
            "the selected detector is the one a build can construct"
        );
        let tag = tag(&config());
        assert!(
            tag.starts_with(SELECTED_DETECTOR.model_tag()),
            "the fingerprint names the detector that ran, not another: {tag}"
        );
    }

    #[kithara::test(native, cfg(all(feature = "beat-nn", feature = "beat-dsp")))]
    fn each_detector_fingerprints_differently() {
        let config = config();
        assert_ne!(
            tag_for(BeatDetectorKind::NnBeatThis, &config),
            tag_for(BeatDetectorKind::DspSpectral, &config),
            "two backends must not share a fingerprint, or a grid from one is served to the other"
        );
    }

    #[kithara::test(native, cfg(feature = "beat-nn"))]
    fn the_tag_names_the_model_the_network_carries() {
        let tag = tag_for(BeatDetectorKind::NnBeatThis, &config());
        assert!(
            tag.contains(kithara_beat::BEAT_MODEL_TAG),
            "the fingerprint must name the model that ran: {tag}"
        );
    }

    #[kithara::test(native, cfg(all(feature = "beat-nn", feature = "beat-dsp")))]
    fn a_build_carrying_both_uses_the_network() {
        assert_eq!(SELECTED_DETECTOR, BeatDetectorKind::NnBeatThis);
    }
}
