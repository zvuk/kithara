use std::num::NonZeroU16;

use serde::{Deserialize, Serialize};

/// The bar the grid claims, stated only where its phase is provable.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Meter {
    pub beats_per_bar: NonZeroU16,
    pub origin_beat_ordinal: i64,
}

impl Meter {
    /// Whether an ordinal names a bar line at this meter's stated phase.
    /// Remainder comparison avoids overflowing ordinal subtraction.
    #[inline]
    #[must_use]
    pub fn is_downbeat(self, ordinal: i64) -> bool {
        let bar = i64::from(self.beats_per_bar.get());
        ordinal.rem_euclid(bar) == self.origin_beat_ordinal.rem_euclid(bar)
    }
}
