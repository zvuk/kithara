use bon::bon;
use kithara_config::Config;

use super::Drive;

/// Drive of a stereo saturator.
#[derive(Clone, Copy, Debug, Default, PartialEq, Config)]
#[config(builder(existing), fields(value, get(copy)))]
#[non_exhaustive]
pub struct SaturatorConfig {
    drive: Drive,
}

#[bon]
impl SaturatorConfig {
    #[builder(builder_type(vis = "pub"), start_fn(name = builder, vis = "pub"), finish_fn(vis = "pub"))]
    const fn new(#[builder(default)] drive: Drive) -> Self {
        Self { drive }
    }
}
