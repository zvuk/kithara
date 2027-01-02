use kithara_bufpool::{HasPool, PoolRegion};
use kithara_platform::sync::Arc;

use crate::BeatAnalysisConfig;

pub(crate) fn detector<B, S>(
    _config: &BeatAnalysisConfig<B>,
    _pools: &PoolRegion<S>,
) -> Result<Option<Arc<dyn crate::beat::BeatDetector>>, kithara_beat::BeatDetectError>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    Ok(None)
}
