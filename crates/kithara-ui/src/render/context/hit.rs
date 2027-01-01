use std::collections::BTreeMap;

use crate::{draw::Rect, interact::ScrollAxis};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ContextZoneHit {
    pub(crate) menu: String,
    pub(crate) scope: BTreeMap<String, String>,
    pub(crate) key: String,
    /// The box the zone stands in, in window points.
    pub(crate) bounds: Rect,
    pub(crate) hold_ms: u64,
    /// Scroll path and slot key of each enclosing recycled row.
    pub(crate) identity: Vec<(String, u64)>,
    pub(crate) geometry: (Rect, crate::draw::Transform),
    pub(crate) ancestors: Vec<String>,
    /// Each scroll ancestor: path, unscrolled viewport, and axis.
    pub(crate) scrolls: Vec<(String, Rect, ScrollAxis)>,
}
