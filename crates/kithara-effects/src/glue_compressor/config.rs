use bon::bon;
use kithara_config::Config;

use super::Amount;

/// The single user control of a stereo glue compressor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Config)]
#[config(builder(existing), fields(value, get(copy)))]
#[non_exhaustive]
pub struct GlueCompressorConfig {
    amount: Amount,
}

#[bon]
impl GlueCompressorConfig {
    #[builder(builder_type(vis = "pub"), start_fn(name = builder, vis = "pub"), finish_fn(vis = "pub"))]
    const fn new(#[builder(default)] amount: Amount) -> Self {
        Self { amount }
    }
}
