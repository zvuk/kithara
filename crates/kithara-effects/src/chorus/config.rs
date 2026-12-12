use bon::bon;
use kithara_config::Config;

use super::{BaseDelay, Depth, Rate, StereoPhase};

/// Base delay, LFO rate, excursion depth and stereo phase of a wet chorus.
#[derive(Clone, Copy, Debug, Default, PartialEq, Config)]
#[config(builder(existing), fields(value, get(copy)))]
#[non_exhaustive]
pub struct ChorusConfig {
    base_delay: BaseDelay,
    rate: Rate,
    depth: Depth,
    stereo_phase: StereoPhase,
}

#[bon]
impl ChorusConfig {
    #[builder(builder_type(vis = "pub"), start_fn(name = builder, vis = "pub"), finish_fn(vis = "pub"))]
    const fn new(
        #[builder(default)] base_delay: BaseDelay,
        #[builder(default)] rate: Rate,
        #[builder(default)] depth: Depth,
        #[builder(default)] stereo_phase: StereoPhase,
    ) -> Self {
        Self {
            base_delay,
            rate,
            depth,
            stereo_phase,
        }
    }
}
