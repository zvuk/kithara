use bon::bon;
use kithara_config::Config;

use super::{Center, Depth, PhaserFeedback, Rate};

/// LFO rate, sweep depth, center cutoff and feedback of a wet phaser.
#[derive(Clone, Copy, Debug, Default, PartialEq, Config)]
#[config(builder(existing), fields(value, get(copy)))]
#[non_exhaustive]
pub struct PhaserConfig {
    rate: Rate,
    depth: Depth,
    center: Center,
    feedback: PhaserFeedback,
}

#[bon]
impl PhaserConfig {
    #[builder(builder_type(vis = "pub"), start_fn(name = builder, vis = "pub"), finish_fn(vis = "pub"))]
    const fn new(
        #[builder(default)] rate: Rate,
        #[builder(default)] depth: Depth,
        #[builder(default)] center: Center,
        #[builder(default)] feedback: PhaserFeedback,
    ) -> Self {
        Self {
            rate,
            depth,
            center,
            feedback,
        }
    }
}
