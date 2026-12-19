use std::rc::Rc;

use masonry::core::EventCtx;

use crate::{
    draw::Pt,
    hosts::event::control_event,
    interact::{CursorShape, Hit, Input, PointerOwnership, recognizers::Carry},
    masonry::retained::custom::HostAction,
    render::{ControlAction, Published, Snap},
};

/// One placement of a stage: where its child stands in the scene.
/// Includes the carry grip when the document supplies a write target.
///
/// The point moves the child's layout box, not just its drawing. So the
/// hit-test region travels with the picture.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct Spot {
    grip: Option<Grip>,
    #[field(get(copy), vis = "pub(crate)")]
    at: Pt,
}

/// Carries a placement with the shared gesture and publish path. Also
/// holds the magnet that adjusts the point before publishing.
pub(crate) struct Grip {
    carry: Carry,
    snap: Option<Snap>,
    map_event: Rc<dyn Fn(Published) -> HostAction>,
    path: String,
}

impl Grip {
    pub(crate) fn new(
        path: String,
        snap: Option<Snap>,
        map_event: Rc<dyn Fn(Published) -> HostAction>,
    ) -> Self {
        Self {
            path,
            snap,
            map_event,
            carry: Carry::default(),
        }
    }
}

impl Spot {
    pub(crate) const fn new(at: Pt, grip: Option<Grip>) -> Self {
        Self { grip, at }
    }

    /// Offers one input to the grip, answering whether the grip took it.
    ///
    /// Hits use the node's own box, so the gesture corner reports movement
    /// relative to it. The published point adds that offset in scene space.
    pub(crate) fn carry(&mut self, ctx: &mut EventCtx<'_>, input: Input<'_>, hit: &Hit) -> bool {
        let at = self.at;
        let Some(grip) = &mut self.grip else {
            return false;
        };
        let held = grip.carry.is_carried();
        let outcome = grip.carry.on_input(input, hit);
        match outcome.ownership() {
            PointerOwnership::Claim => ctx.capture_pointer(),
            PointerOwnership::Release if held => ctx.release_pointer(),
            PointerOwnership::Unchanged | PointerOwnership::Release => {}
        }
        if let Some(corner) = outcome.value() {
            let moved = Pt {
                x: at.x + corner.x,
                y: at.y + corner.y,
            };
            let moved = grip.snap.as_ref().map_or(moved, |snap| snap.take(moved));
            ctx.submit_action::<HostAction>((grip.map_event)(control_event(
                &grip.path,
                ControlAction::Place(moved),
            )));
        }
        let taken = outcome.is_captured() || held;
        if taken {
            ctx.set_handled();
        }
        taken
    }

    pub(crate) fn cursor(&self) -> CursorShape {
        self.grip
            .as_ref()
            .map_or(CursorShape::None, |grip| grip.carry.cursor())
    }

    /// Whether a pointer over this placement can carry it.
    pub(crate) const fn grips(&self) -> bool {
        self.grip.is_some()
    }

    /// Moves the placement to the point the document now answers, saying
    /// whether that is somewhere else than it stood.
    pub(crate) fn move_to(&mut self, at: Pt) -> bool {
        let moved = self.at != at;
        self.at = at;
        moved
    }
}
