use std::collections::BTreeMap;

use crate::draw::Rect;
#[cfg(any(feature = "iced", feature = "masonry"))]
use crate::interact::ScrollAxis;

/// The zone that answers a context gesture, before a host numbers it.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ContextZoneHit {
    /// The menu id the zone declared.
    pub menu: String,
    /// The scope the zone resolved to.
    pub scope: BTreeMap<String, String>,
    /// The expansion path of the zone.
    pub key: String,
    /// The box the zone stands in, in window points.
    pub bounds: Rect,
    /// How long a hold opens the menu, in milliseconds.
    pub hold_ms: u64,
    /// Scroll path and slot key of each enclosing recycled row.
    pub identity: Vec<(String, u64)>,
    #[cfg(any(feature = "iced", feature = "masonry"))]
    pub(crate) geometry: (Rect, crate::draw::Transform),
    /// Each scroll ancestor: path, unscrolled viewport, and axis.
    #[cfg(any(feature = "iced", feature = "masonry"))]
    pub(crate) scrolls: Vec<(String, Rect, ScrollAxis)>,
}
