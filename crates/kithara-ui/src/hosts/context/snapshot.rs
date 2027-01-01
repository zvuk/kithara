use crate::{
    draw::{Pt, Rect},
    render::{Clock, ContextRequest, ContextZoneHit, OpenContext, document::Ctx},
};

#[derive(Clone, Debug, Default)]
pub(crate) struct Snapshot {
    pub(crate) clock: Clock,
    pub(crate) open: Option<OpenContext>,
    pub(crate) zones: Vec<ContextZoneHit>,
    pub(crate) viewport: Rect,
}

impl Snapshot {
    pub(crate) fn capture(ctx: Ctx<'_, '_>, viewport: Rect) -> Self {
        Self {
            clock: ctx.clock,
            open: ctx.context.cloned(),
            zones: crate::render::context::collect(ctx, viewport, &mut |_| 0.0, false),
            viewport,
        }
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
    request: &ContextRequest,
    snapshot: &Snapshot,
    mut eligible: impl FnMut(&str) -> bool,
) -> Option<String> {
    let mut at = request.key.as_str();
    if snapshot.accepts(request) && eligible(at) {
        return Some(at.to_owned());
    }
    while let Some((parent, _)) = at.rsplit_once('/') {
        if eligible(parent) {
            return Some(parent.to_owned());
        }
        at = parent;
    }
    None
}
