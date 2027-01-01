use super::hit::ContextZoneHit;
use crate::{
    compile::CompiledNode,
    draw::{Pt, Rect, Transform},
    expand::{ContextZone, ExpandedNode},
    interact::ScrollAxis,
    render::{Reads, document::Ctx},
    size::{Snapshot, compute_size, is_hidden, min_size},
};

pub(crate) fn collect(
    ctx: Ctx<'_, '_>,
    viewport: Rect,
    offset: &mut dyn FnMut(&str) -> f32,
    clipped: bool,
) -> Vec<ContextZoneHit> {
    let mut hits = Vec::new();
    if viewport.w <= 0.0 || viewport.h <= 0.0 || !viewport.w.is_finite() || !viewport.h.is_finite()
    {
        return hits;
    }
    let Some(modules) = ctx.visible_modules(&ctx.ui.root, viewport) else {
        return hits;
    };
    for (node, room) in modules {
        let CompiledNode::Module { root, .. } = node else {
            continue;
        };
        Walk {
            ctx,
            offset,
            hits: &mut hits,
            clipped,
            ancestors: Vec::<String>::new(),
        }
        .visit(root, room, viewport, Transform::IDENTITY, &[]);
    }
    hits
}

struct Walk<'source, 'reads, 'output> {
    ctx: Ctx<'source, 'reads>,
    offset: &'output mut dyn FnMut(&str) -> f32,
    hits: &'output mut Vec<ContextZoneHit>,
    clipped: bool,
    ancestors: Vec<String>,
}

impl Walk<'_, '_, '_> {
    fn visit(
        &mut self,
        node: &ExpandedNode,
        room: Rect,
        clip: Rect,
        transform: Transform,
        scrolls: &[(String, Rect, ScrollAxis)],
    ) {
        let ctx = self.ctx;
        let snapshot: &dyn Snapshot = &ctx;
        if is_hidden(node, snapshot) {
            return;
        }
        if let Some(zone) = zone_of(node) {
            let Some(identity) = identity(ctx, &zone.key, scrolls) else {
                return;
            };
            let mut found = hit(zone, room, transform, scrolls, &identity);
            found.ancestors.clone_from(&self.ancestors);
            if !self.clipped || found.bounds.intersect(clip).is_some() {
                if self.clipped {
                    found.bounds = found.bounds.intersect(clip).unwrap_or_default();
                }
                self.hits.push(found);
            }
        }
        let mark = self.ancestors.len();
        let path = match node {
            ExpandedNode::Pressable { path, .. } => Some(*path),
            ExpandedNode::Row {
                surface: Some(surface),
                ..
            }
            | ExpandedNode::Column {
                surface: Some(surface),
                ..
            } => Some(surface.path),
            _ => None,
        };
        if let Some(path) = path {
            self.ancestors.push(ctx.ui.resolve(path).to_owned());
        }
        self.children(node, room, clip, transform, scrolls);
        self.ancestors.truncate(mark);
    }

    fn children(
        &mut self,
        node: &ExpandedNode,
        room: Rect,
        clip: Rect,
        transform: Transform,
        scrolls: &[(String, Rect, ScrollAxis)],
    ) {
        let ctx = self.ctx;
        let snapshot: &dyn Snapshot = &ctx;
        match node {
            ExpandedNode::Row { .. } | ExpandedNode::Column { .. } | ExpandedNode::Slot { .. } => {
                let Some(rooms) = ctx.flow_rooms(node, room) else {
                    return;
                };
                for (child, child_room) in rooms {
                    self.visit(child, child_room, clip, transform, scrolls);
                }
            }
            ExpandedNode::Scroll { id, child, .. } => {
                let path = ctx.ui.resolve(*id);
                let axis = ctx
                    .scroll(path)
                    .map_or(ScrollAxis::Vertical, |snap| snap.axis);
                let mut child_room = scroll_room(ctx, child, room, axis);
                let shift = (self.offset)(path);
                match axis {
                    ScrollAxis::Horizontal => child_room.x -= shift,
                    ScrollAxis::Vertical => child_room.y -= shift,
                }
                let mut next = scrolls.to_vec();
                next.push((path.to_owned(), room, axis));
                self.visit(
                    child,
                    child_room,
                    clip.intersect(room).unwrap_or_default(),
                    transform,
                    &next,
                );
            }
            ExpandedNode::Object { child, .. } => {
                let next = Transform::translate(Pt {
                    x: -room.x,
                    y: -room.y,
                })
                .then(crate::render::document::object_pose(node, ctx).matrix())
                .then(Transform::translate(Pt {
                    x: room.x,
                    y: room.y,
                }))
                .then(transform);
                self.visit(child, room, clip, next, scrolls);
            }
            ExpandedNode::Placed { child, .. } => self.visit(
                child,
                placed_room(ctx, node, room),
                clip,
                transform,
                scrolls,
            ),
            ExpandedNode::Optional { child, .. }
            | ExpandedNode::Reveal { child, .. }
            | ExpandedNode::Pressable { child, .. } => {
                self.visit(child, room, clip, transform, scrolls);
            }
            ExpandedNode::Popover { anchor, .. } => {
                self.visit(anchor, room, clip, transform, scrolls);
            }
            ExpandedNode::Stage { children, .. } => {
                for child in children {
                    self.visit(child, room, clip, transform, scrolls);
                }
            }
            ExpandedNode::Adaptive {
                measure,
                base,
                steps,
                ..
            } => self.visit(
                crate::size::branch(measure, base, steps, snapshot),
                room,
                clip,
                transform,
                scrolls,
            ),
            ExpandedNode::Modal { .. } | ExpandedNode::Control { .. } => {}
        }
    }
}

fn zone_of(node: &ExpandedNode) -> Option<&ContextZone> {
    match node {
        ExpandedNode::Row { context, .. }
        | ExpandedNode::Column { context, .. }
        | ExpandedNode::Pressable { context, .. }
        | ExpandedNode::Control { context, .. } => context.as_ref(),
        _ => None,
    }
}

fn hit(
    zone: &ContextZone,
    room: Rect,
    transform: Transform,
    scrolls: &[(String, Rect, ScrollAxis)],
    identity: &[(String, u64)],
) -> ContextZoneHit {
    ContextZoneHit {
        menu: zone.menu.clone(),
        scope: zone.with.clone(),
        key: zone.key.clone(),
        bounds: window_bounds(room, transform),
        geometry: (room, transform),
        hold_ms: zone.hold_ms,
        identity: identity.to_vec(),
        ancestors: Vec::<String>::new(),
        scrolls: scrolls.to_vec(),
    }
}

fn identity(
    ctx: Ctx<'_, '_>,
    key: &str,
    scrolls: &[(String, Rect, ScrollAxis)],
) -> Option<Vec<(String, u64)>> {
    let mut identity = Vec::<(String, u64)>::new();
    for (scroll, _, _) in scrolls {
        let Some(snap) = ctx.scroll(scroll) else {
            continue;
        };
        let slot = snap
            .slots
            .keys()
            .filter(|slot| {
                key == slot.as_str()
                    || key
                        .strip_prefix(slot.as_str())
                        .is_some_and(|tail| tail.starts_with('/'))
            })
            .max_by_key(|slot| slot.len());
        if let Some(slot) = slot {
            identity.push((scroll.clone(), snap.slot_key(slot)?));
        }
    }
    Some(identity)
}

fn scroll_room(ctx: Ctx<'_, '_>, child: &ExpandedNode, room: Rect, axis: ScrollAxis) -> Rect {
    let snapshot: &dyn Snapshot = &ctx;
    let mut child_room = content_box(ctx, child, room, snapshot);
    match axis {
        ScrollAxis::Horizontal => {
            child_room.h = room.h;
            child_room.w = child_room.w.max(room.w);
        }
        ScrollAxis::Vertical => {
            child_room.w = room.w;
            child_room.h = child_room.h.max(room.h);
        }
    }
    child_room
}

fn placed_room(ctx: Ctx<'_, '_>, node: &ExpandedNode, room: Rect) -> Rect {
    let ExpandedNode::Placed {
        at, read, child, ..
    } = node
    else {
        return room;
    };
    let snapshot: &dyn Snapshot = &ctx;
    let point = ctx.point(read.as_ref()).unwrap_or(Pt { x: at.0, y: at.1 });
    let mut child_room = content_box(ctx, child, room, snapshot);
    child_room.x = room.x + point.x;
    child_room.y = room.y + point.y;
    child_room
}

fn content_box(ctx: Ctx<'_, '_>, node: &ExpandedNode, room: Rect, snapshot: &dyn Snapshot) -> Rect {
    let size = compute_size(node, ctx.skin, snapshot);
    let least = min_size(node, ctx.skin);
    Rect {
        x: room.x,
        y: room.y,
        w: resolve_dim(size.w, least.w.min(), room.w),
        h: resolve_dim(size.h, least.h.min(), room.h),
    }
}

fn resolve_dim(dim: crate::size::Dim, least: f32, room: f32) -> f32 {
    match dim {
        crate::size::Dim::Fixed(value) => value,
        crate::size::Dim::Range { min, max } => {
            room.clamp(min, max.unwrap_or_else(|| room.max(min)))
        }
        crate::size::Dim::Shrink if least > 0.0 => least,
        crate::size::Dim::Fill | crate::size::Dim::Shrink => room,
    }
}

fn window_bounds(room: Rect, transform: Transform) -> Rect {
    if transform.is_identity() {
        return room;
    }
    let corners = [
        Pt {
            x: room.x,
            y: room.y,
        },
        Pt {
            x: room.x + room.w,
            y: room.y,
        },
        Pt {
            x: room.x,
            y: room.y + room.h,
        },
        Pt {
            x: room.x + room.w,
            y: room.y + room.h,
        },
    ];
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    for corner in corners {
        let mapped = transform.apply(corner);
        min_x = min_x.min(mapped.x);
        min_y = min_y.min(mapped.y);
        max_x = max_x.max(mapped.x);
        max_y = max_y.max(mapped.y);
    }
    Rect {
        x: min_x,
        y: min_y,
        w: (max_x - min_x).max(0.0),
        h: (max_y - min_y).max(0.0),
    }
}

pub(crate) fn contains(rect: Rect, at: Pt) -> bool {
    rect.x <= at.x && at.x <= rect.x + rect.w && rect.y <= at.y && at.y <= rect.y + rect.h
}

pub(crate) fn hit_at(hit: &ContextZoneHit, at: Pt) -> bool {
    contains(hit.bounds, at)
        && hit
            .geometry
            .1
            .unapply(at)
            .is_some_and(|local| hit.geometry.0.contains(local))
        && hit
            .scrolls
            .iter()
            .all(|(_, viewport, _)| contains(*viewport, at))
}
