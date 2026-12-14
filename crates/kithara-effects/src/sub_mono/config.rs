use bon::bon;
use kithara_config::Config;

use super::Frequency;

/// Crossover frequency of a stereo sub-mono processor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Config)]
#[config(builder(existing), fields(value, get(copy)))]
#[non_exhaustive]
pub struct SubMonoConfig {
    frequency: Frequency,
}

#[bon]
impl SubMonoConfig {
    #[builder(builder_type(vis = "pub"), start_fn(name = builder, vis = "pub"), finish_fn(vis = "pub"))]
    const fn new(#[builder(default)] frequency: Frequency) -> Self {
        Self { frequency }
    }
}
