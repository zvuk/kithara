use super::session::Anchor;
#[cfg(feature = "iced")]
use crate::render::{OpenContext, document::Ctx};
use crate::{
    draw::{Pt, Rect},
    render::{Clock, ContextRequest, ContextZoneHit},
};

#[derive(Clone, Debug, Default)]
pub(crate) struct Snapshot {
    pub(crate) clock: Clock,
    #[cfg(feature = "iced")]
    pub(crate) open: Option<OpenContext>,
    pub(crate) zones: Vec<ContextZoneHit>,
    pub(crate) viewport: Rect,
}

impl Snapshot {
    #[cfg(feature = "iced")]
    pub(crate) fn capture(ctx: Ctx<'_, '_>, viewport: Rect) -> Self {
        Self {
            clock: ctx.clock,
            open: ctx.context.cloned(),
            zones: crate::render::context::collect(ctx, viewport, &mut |_| 0.0, false),
            viewport,
        }
    }

    #[cfg(feature = "iced")]
    pub(crate) fn apply_scrolls(
        &mut self,
        viewport: Rect,
        offsets: &std::collections::BTreeMap<String, f32>,
    ) {
        self.viewport = viewport;
        self.zones.retain_mut(|zone| {
            let mut clip = viewport;
            let mut shift = Pt { x: 0.0, y: 0.0 };
            for (path, rect, axis) in &zone.scrolls {
                let rect = Rect {
                    x: rect.x - shift.x,
                    y: rect.y - shift.y,
                    ..*rect
                };
                let Some(next) = clip.intersect(rect) else {
                    return false;
                };
                clip = next;
                let offset = offsets.get(path).copied().unwrap_or_default();
                match axis {
                    crate::interact::ScrollAxis::Horizontal => shift.x += offset,
                    crate::interact::ScrollAxis::Vertical => shift.y += offset,
                }
            }
            let Some(bounds) = (Rect {
                x: zone.bounds.x - shift.x,
                y: zone.bounds.y - shift.y,
                ..zone.bounds
            })
            .intersect(clip) else {
                return false;
            };
            zone.geometry.1 = zone.geometry.1.then(crate::draw::Transform::translate(Pt {
                x: -shift.x,
                y: -shift.y,
            }));
            zone.bounds = bounds;
            zone.scrolls.clear();
            true
        });
    }

    pub(crate) fn at(&self, at: Pt) -> Option<&ContextZoneHit> {
        self.zones
            .iter()
            .rev()
            .find(|zone| crate::render::context::hit_at(zone, at))
    }

    pub(crate) fn of(&self, key: &str) -> Option<&ContextZoneHit> {
        self.zones.iter().find(|zone| zone.key == key)
    }

    pub(crate) fn accepts(&self, request: &ContextRequest) -> bool {
        self.of(&request.key).is_some_and(|zone| {
            zone.menu == request.menu
                && zone.scope == request.scope
                && zone.identity == request.identity
        })
    }
}

pub(crate) fn surviving_key(
    anchor: &Anchor,
    snapshot: &Snapshot,
    mut eligible: impl FnMut(&str) -> bool,
) -> Option<String> {
    let request = &anchor.request;
    if snapshot.accepts(request) && eligible(&request.key) {
        return Some(request.key.clone());
    }
    anchor
        .ancestors
        .iter()
        .rev()
        .find(|key| eligible(key))
        .cloned()
}
