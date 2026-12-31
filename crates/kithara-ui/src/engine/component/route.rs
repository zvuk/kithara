use kithara_platform::time::Instant;

use super::{
    activation::follow_selection,
    picker::{PickerComponent, PickerSnapshot},
    retained::Component,
    scalar::ScalarComponent,
};
use crate::{
    engine::model::{EngineEvent, Kind, KnobOwner, RouteInput},
    interact::{
        CursorShape, Hit, Input, Key, MOUSE, Outcome, PointerInput, PointerPhase,
        recognizers::{HeldKeys, click},
    },
    module::DualRingSelector,
    skin::DualRingKnobSkin,
};

/// A mouse press fixes the target. A vertical touch drag cancels the tap.
pub(crate) struct RouteComponent {
    /// The amount, unless the mode locks it.
    amount: Option<ScalarComponent>,
    finger: Option<Finger>,
    held: HeldKeys,
    menu: PickerComponent,
    owner: Option<KnobOwner>,
    selection: Option<PointerInput>,
    route: RouteInput,
    path: String,
}

struct Finger {
    from: f32,
    dragged: bool,
}

impl RouteComponent {
    pub(super) fn new(path: String, route: RouteInput, owner: Option<KnobOwner>) -> Self {
        Self {
            amount: route
                .amount
                .map(|amount| ScalarComponent::knob(path.clone(), amount, None)),
            owner,
            finger: None,
            selection: None,
            held: HeldKeys::default(),
            menu: PickerComponent::new(path.clone(), route.modes, route.mode),
            path,
            route,
        }
    }

    fn begin(&mut self, pointer: PointerInput, hit: &Hit, now: Instant) -> Outcome<EngineEvent> {
        if self.captures_pointer() {
            return Outcome::captured();
        }
        if !hit.over() {
            return Outcome::IGNORED;
        }
        if pointer.id != MOUSE {
            self.finger = Some(Finger {
                from: pointer.at.or_else(|| hit.at()).map_or(0.0, |at| at.y),
                dragged: false,
            });
            let _ = self.turn(Input::Pointer(pointer), hit, now);
            return Outcome::captured();
        }
        if self.on_disc(hit) {
            self.selection = Some(pointer);
            self.select()
        } else {
            self.turn(Input::Pointer(pointer), hit, now)
        }
    }

    fn follow(&mut self, pointer: PointerInput, hit: &Hit) -> Outcome<EngineEvent> {
        let Some(finger) = &mut self.finger else {
            return Outcome::IGNORED;
        };
        match pointer.phase {
            PointerPhase::Move => {
                if let Some(at) = pointer.at {
                    finger.dragged |= (at.y - finger.from).abs() > DualRingKnobSkin::TOUCH_SLOP;
                }
                Outcome::captured()
            }
            PointerPhase::Up | PointerPhase::DoubleClick => {
                let taps = !finger.dragged
                    && hit.over()
                    && pointer.at.is_some_and(|at| {
                        (at.y - finger.from).abs() <= DualRingKnobSkin::TOUCH_SLOP
                    });
                self.finger = None;
                if taps {
                    self.select()
                } else {
                    Outcome::captured()
                }
            }
            PointerPhase::Cancel => {
                self.finger = None;
                Outcome::IGNORED
            }
            PointerPhase::Down
            | PointerPhase::Leave
            | PointerPhase::LongPress
            | PointerPhase::MoveLongPress => Outcome::IGNORED,
        }
    }

    pub(super) const fn holds_selection(&self) -> bool {
        self.selection.is_some()
    }

    fn is_open(&self) -> bool {
        self.menu.snapshot().open
    }

    pub(super) fn menu_snapshot(&self) -> Option<PickerSnapshot> {
        (self.route.selector == DualRingSelector::Menu).then(|| self.menu.snapshot())
    }

    fn on_disc(&self, hit: &Hit) -> bool {
        hit.inside()
            .is_some_and(|at| self.route.disc.holds(at, hit.area()))
    }

    pub(super) fn reconcile(mut self, next: Self) -> Self {
        if self.route.selector != next.route.selector {
            return next;
        }
        self.amount = match (self.amount, next.amount) {
            (Some(amount), Some(next)) => Some(amount.reconcile(next)),
            (_, next) => next,
        };
        self.menu = self.menu.reconcile(next.menu);
        self.path = next.path;
        self.route = next.route;
        self
    }

    fn select(&mut self) -> Outcome<EngineEvent> {
        match self.route.selector {
            DualRingSelector::Menu => {
                self.menu.open_selected();
                Outcome::captured()
            }
            DualRingSelector::Step => {
                let next = self
                    .route
                    .mode
                    .map_or(0, |mode| (mode + 1) % self.route.modes);
                Outcome::set(EngineEvent::Index(next))
            }
        }
    }

    fn touch(&mut self, pointer: PointerInput, hit: &Hit, now: Instant) -> Outcome<EngineEvent> {
        let followed = self.follow(pointer, hit);
        if self.finger.as_ref().is_some_and(|finger| !finger.dragged) {
            return followed;
        }
        let turned = self.turn(Input::Pointer(pointer), hit, now);
        if followed.has_value() || !turned.has_value() {
            followed
        } else {
            turned
        }
    }

    fn turn(&mut self, input: Input<'_>, hit: &Hit, now: Instant) -> Outcome<EngineEvent> {
        self.amount.as_mut().map_or(Outcome::IGNORED, |amount| {
            amount.handle(input, hit, None, now).0
        })
    }

    pub(super) fn turns(&self, owner: Option<&KnobOwner>) -> bool {
        self.owner.as_ref() == owner
    }
}

impl Component for RouteComponent {
    fn blur(&mut self) {
        self.held = HeldKeys::default();
        self.menu.blur();
        if let Some(amount) = &mut self.amount {
            amount.blur();
        }
    }

    fn cancel_pointer(&mut self) {
        self.selection = None;
        self.finger = None;
        if let Some(amount) = &mut self.amount {
            amount.cancel_pointer();
        }
    }

    fn captures_pointer(&self) -> bool {
        self.holds_selection()
            || self.finger.is_some()
            || self
                .amount
                .as_ref()
                .is_some_and(ScalarComponent::captures_pointer)
    }

    fn cursor(&self, hit: &Hit) -> CursorShape {
        if self.holds_selection()
            || self.is_open()
            || (self.on_disc(hit) && !self.captures_pointer())
        {
            return self.menu.cursor(hit);
        }
        self.amount
            .as_ref()
            .map_or(CursorShape::None, |amount| amount.cursor(hit))
    }

    fn focusable(&self) -> bool {
        true
    }

    fn handle(
        &mut self,
        input: Input<'_>,
        hit: &Hit,
        index: Option<usize>,
        now: Instant,
    ) -> (Outcome<EngineEvent>, Option<&'static str>) {
        if let Input::Pointer(pointer) = input
            && follow_selection(&mut self.selection, pointer)
        {
            if self.is_open() && pointer.phase == PointerPhase::Down && pointer.is_other_button() {
                return self.menu.handle(input, hit, index, now);
            }
            return (Outcome::captured(), None);
        }
        if self.is_open() {
            let result = self.menu.handle(input, hit, index, now);
            if let Input::Pointer(pointer) = input
                && pointer.presses_primary()
                && result.0.is_captured()
            {
                self.selection = Some(pointer);
            }
            return result;
        }
        let outcome = match input {
            Input::Pointer(pointer) if pointer.is_other_button() => Outcome::IGNORED,
            Input::Pointer(pointer) if pointer.phase == PointerPhase::Down => {
                self.begin(pointer, hit, now)
            }
            Input::Pointer(pointer) if self.finger.is_some() => self.touch(pointer, hit, now),
            _ => self.turn(input, hit, now),
        };
        (outcome, None)
    }

    fn handle_key(&mut self, input: Input<'_>) -> (Outcome<EngineEvent>, Option<&'static str>) {
        if self.held.repeats(input) || (self.captures_pointer() && click::is_key(input)) {
            return (Outcome::captured(), None);
        }
        match input {
            Input::KeyPressed {
                modifiers, text, ..
            } if self.is_open() && click::is_key(input) => {
                self.menu.handle_key(Input::KeyPressed {
                    modifiers,
                    text,
                    key: Key::Enter,
                })
            }
            _ if self.is_open() => self.menu.handle_key(input),
            _ if click::is_key(input) => (self.select(), None),
            _ => self
                .amount
                .as_mut()
                .map_or((Outcome::IGNORED, None), |amount| amount.handle_key(input)),
        }
    }

    fn kind(&self) -> Kind {
        Kind::Route
    }

    fn path(&self) -> &str {
        &self.path
    }
}
