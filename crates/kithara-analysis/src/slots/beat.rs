use std::num::NonZeroU32;

use kithara_beat::BeatDetectError;
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_platform::sync::Arc;
use kithara_resampler::ResamplerBackend;
use rangemap::RangeSet;

use super::{BeatSlotOutput, Intake, Opens};
pub(crate) use crate::beat::{DetectOutput, DetectRequest};
use crate::{
    BlobError, PassError,
    beat::{BeatAnalyzer, BeatDetector, BeatPassConfig, BeatPassError, GridParams},
    config::BeatAnalysisConfig,
    model::detector as default_beat_detector,
    progress::BeatResume,
};

fn pass_error(error: BeatPassError) -> PassError {
    match error {
        BeatPassError::Detector(error) => PassError::Beat(error),
        BeatPassError::Resample { reason } => PassError::Beat(BeatDetectError::Detect { reason }),
    }
}

pub(crate) type Detector = Arc<dyn BeatDetector>;

#[derive(Clone)]
struct BeatConfig<B>
where
    B: ResamplerBackend,
{
    resampler: BeatAnalysisConfig<B>,
    params: GridParams,
    detector: Option<DetectorConfig>,
}

#[derive(Clone)]
enum DetectorConfig {
    Default,
    Ready(Detector),
}

#[derive(Clone)]
#[derive_where::derive_where(Default)]
pub(crate) struct Config<B>(Option<BeatConfig<B>>)
where
    B: ResamplerBackend;

impl<B> Config<B>
where
    B: ResamplerBackend,
{
    pub(crate) fn build<S>(&self, rate: NonZeroU32, pools: &PoolRegion<S>) -> Slot<B>
    where
        S: HasPool<f32>,
    {
        Slot(self.0.as_ref().map(|config| {
            let pass = BeatPassConfig::builder()
                .source_rate(rate.get())
                .params(config.params.clone())
                .resampler(config.resampler.clone())
                .pools(pools.clone())
                .build();
            BeatAnalyzer::new(pass)
        }))
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub(crate) fn set_resampler(&mut self, resampler: BeatAnalysisConfig<B>) {
        if let Some(config) = &mut self.0 {
            config.resampler = resampler;
        }
    }

    pub(crate) fn take_detector<S>(
        &mut self,
        pools: &PoolRegion<S>,
    ) -> Result<Option<Detector>, BeatDetectError>
    where
        S: HasPool<f32> + Send + Sync + 'static,
    {
        let Some(config) = self.0.as_ref() else {
            return Ok(None);
        };
        let Some(state) = config.detector.clone() else {
            return Ok(None);
        };
        let detector = match state {
            DetectorConfig::Default => default_beat_detector(&config.resampler, pools)?,
            DetectorConfig::Ready(detector) => Some(detector),
        };
        match &detector {
            Some(detector) => {
                if let Some(config) = self.0.as_mut() {
                    config.detector = Some(DetectorConfig::Ready(detector.clone()));
                }
            }
            None => self.0 = None,
        }
        Ok(detector)
    }

    pub(crate) fn with_default(&mut self, resampler: BeatAnalysisConfig<B>) {
        self.0 = Some(BeatConfig {
            resampler,
            detector: Some(DetectorConfig::Default),
            params: GridParams::default(),
        });
    }

    #[cfg(test)]
    pub(crate) fn with_detector(
        &mut self,
        detector: Box<dyn BeatDetector>,
        params: GridParams,
        resampler: BeatAnalysisConfig<B>,
    ) {
        self.0 = Some(BeatConfig {
            params,
            resampler,
            detector: Some(DetectorConfig::Ready(Arc::from(detector))),
        });
    }
}

#[derive_where::derive_where(Default)]
pub(crate) struct Slot<B>(Option<BeatAnalyzer<B>>)
where
    B: ResamplerBackend;

impl<B> Slot<B>
where
    B: ResamplerBackend,
{
    pub(crate) fn apply_detection(&mut self, output: DetectOutput) -> Result<(), PassError> {
        if let Some(analyzer) = &mut self.0 {
            analyzer.apply_detection(output);
        }
        self.check_failure()
    }

    fn check_failure(&mut self) -> Result<(), PassError> {
        if let Some(error) = self.0.as_mut().and_then(BeatAnalyzer::take_failure) {
            self.0 = None;
            return Err(pass_error(error));
        }
        Ok(())
    }

    pub(crate) fn coverage<'a>(&'a self, seen: &'a RangeSet<u64>) -> &'a RangeSet<u64> {
        self.0.as_ref().map_or(seen, BeatAnalyzer::coverage)
    }

    pub(crate) fn intake(&self) -> Intake {
        self.0
            .as_ref()
            .map_or(Intake::Anywhere, BeatAnalyzer::intake)
    }

    pub(crate) fn observe_origin(&mut self, origin: u64) -> bool {
        self.0
            .as_mut()
            .is_none_or(|analyzer| analyzer.observe_origin(origin))
    }

    pub(crate) fn prepare_detection<S>(
        &mut self,
        pools: &PoolRegion<S>,
        trailing: bool,
    ) -> Result<Option<DetectRequest>, PassError>
    where
        S: HasPool<f32>,
    {
        let request = self
            .0
            .as_mut()
            .and_then(|analyzer| analyzer.prepare_detection(pools, trailing));
        self.check_failure()?;
        Ok(request)
    }

    pub(crate) fn push<S>(
        &mut self,
        pools: &PoolRegion<S>,
        pcm: &[f32],
        channels: usize,
        at: u64,
        opens: Opens,
        detector: Option<&mut Detector>,
    ) -> Result<bool, PassError>
    where
        S: HasPool<f32>,
    {
        let Some(analyzer) = &mut self.0 else {
            return Ok(false);
        };
        let took = match detector {
            Some(detector) => {
                analyzer.push_interleaved(pools, pcm, channels, at, opens, detector.as_ref())
            }
            None => analyzer.push_interleaved_deferred(pools, pcm, channels, at, opens),
        };
        self.check_failure()?;
        Ok(took)
    }

    pub(crate) fn restore<S>(
        &mut self,
        pools: &PoolRegion<S>,
        resume: Option<BeatResume>,
    ) -> Result<(), BlobError>
    where
        S: HasPool<f32>,
    {
        super::restore(self.0.as_mut(), resume, |analyzer, resume| {
            analyzer.restore(pools, resume)
        })
    }

    pub(crate) fn snapshot<S>(
        &mut self,
        pools: &PoolRegion<S>,
        detector: Option<&mut Detector>,
        ending: bool,
        extent: Option<u64>,
    ) -> Result<Option<BeatSlotOutput>, PassError>
    where
        S: HasPool<f32>,
    {
        let Some(analyzer) = self.0.as_mut() else {
            return Ok(None);
        };
        let grid = match detector {
            Some(detector) => analyzer.snapshot(pools, detector.as_ref(), ending),
            None => analyzer.snapshot_deferred(ending),
        };
        match grid {
            Ok((artifact, observations)) => Ok(Some(BeatSlotOutput {
                artifact,
                observations,
                unanalysed: analyzer.unanalysed(extent),
            })),
            Err(error) => {
                self.0 = None;
                Err(pass_error(error))
            }
        }
    }

    pub(crate) fn write_resume(&mut self) -> Option<Vec<u8>> {
        self.0.as_mut().map(|analyzer| {
            let mut out = Vec::new();
            analyzer.write_resume(&mut out);
            out
        })
    }
}

pub(crate) fn detect(request: DetectRequest, detector: &Detector) -> DetectOutput {
    request.detect(detector.as_ref())
}
