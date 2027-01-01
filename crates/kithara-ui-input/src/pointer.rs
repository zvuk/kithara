use kithara_ui_draw::Pt;
use smallvec::SmallVec;

/// Stable identity of one pointer for the duration of its gesture.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PointerId(pub(crate) Kind);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Kind {
    Mouse,
    Finger(u64),
    Every,
}

impl PointerId {
    /// All pointers at once. See [`PointerInput::cancel_every`].
    const EVERY: Self = Self(Kind::Every);

    /// The identity of the finger that a host numbers from zero.
    ///
    /// Each host number names one finger. No finger is the [`MOUSE`], and
    /// none is the cancel identity.
    #[must_use]
    pub const fn finger(number: u64) -> Self {
        Self(Kind::Finger(number))
    }
}

/// Identity used by hosts that expose one mouse pointer.
pub const MOUSE: PointerId = PointerId(Kind::Mouse);

/// The one pointer that a document follows.
///
/// The first pointer to go down leads until it lifts its last button or is
/// lost. The document hears no other pointer in the meantime. A host asks this
/// once, where pointer events enter the document. No control below has to tell
/// two pointers apart.
#[derive(Debug, Default)]
pub struct LeadPointer {
    lead: Option<PointerId>,
    held: SmallVec<[PointerButton; 5]>,
}

impl LeadPointer {
    /// Whether the event belongs to the leading press.
    pub fn admits(&mut self, input: PointerInput) -> bool {
        if let (Some(id), Some(&button)) = (self.lead, self.held.first())
            && !PointerInput::new(id, Some(button), PointerPhase::Down, None, 1).owns(input)
        {
            return false;
        }
        self.routes(input)
    }

    /// The buttons that the lead holds down.
    #[must_use]
    pub fn held(&self) -> &[PointerButton] {
        &self.held
    }

    /// Check the pointer identity without taking or releasing a button.
    #[must_use]
    pub fn can_route(&self, id: PointerId) -> bool {
        self.lead
            .is_none_or(|lead| lead == id || id == PointerId::EVERY)
    }

    /// Route all buttons of the leading pointer until the last release.
    pub fn routes(&mut self, input: PointerInput) -> bool {
        if !self.can_route(input.id) {
            return false;
        }
        let button = input.button.unwrap_or(PointerButton::Primary);
        match input.phase {
            PointerPhase::Down if !self.held.contains(&button) => {
                self.lead = Some(input.id);
                self.held.push(button);
            }
            PointerPhase::Up | PointerPhase::DoubleClick => {
                self.held.retain(|held| *held != button);
                if self.held.is_empty() {
                    self.lead = None;
                }
            }
            PointerPhase::Cancel => {
                self.held.clear();
                self.lead = None;
            }
            _ => {}
        }
        true
    }
}

/// Toolkit-neutral pointer button.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerButton {
    /// Primary selection button.
    Primary,
    /// Secondary/context button.
    Secondary,
    /// Auxiliary button, commonly the wheel button.
    Auxiliary,
    /// Navigation back button.
    Back,
    /// Navigation forward button.
    Forward,
    /// A host-defined button number outside the portable set.
    Other(u32),
}

/// Raw and recognized stages of a pointer gesture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerPhase {
    /// A button began a gesture.
    Down,
    /// The pointer moved without a recognized long press.
    Move,
    /// A button ended a gesture.
    Up,
    /// The pointer left the host surface.
    Leave,
    /// The host cancelled the gesture. No component captures this event, because
    /// it also tells those that hold nothing that the window lost the focus.
    Cancel,
    /// A completed click was recognized as the second click of a pair. This is
    /// the terminal phase for that press; consumers release or reset retained
    /// gesture state here just as they do on [`Self::Up`].
    DoubleClick,
    /// A held press crossed the host's long-press threshold.
    LongPress,
    /// The pointer moved after a long press was recognized.
    MoveLongPress,
}

/// One toolkit-neutral pointer input packet.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointerInput {
    /// Host-space logical point, when the source event reports one.
    pub at: Option<Pt>,
    /// Button changed by this event. Motion and lifecycle events carry `None`.
    pub button: Option<PointerButton>,
    /// Stable identity of the pointer that produced this event.
    pub id: PointerId,
    /// Raw or recognized phase reported by the host.
    pub phase: PointerPhase,
    /// Recognized click count. Hosts without multi-click data report one.
    pub clicks: u8,
}

impl PointerInput {
    /// Builds one neutral pointer event without toolkit-specific types.
    #[must_use]
    pub const fn new(
        id: PointerId,
        button: Option<PointerButton>,
        phase: PointerPhase,
        at: Option<Pt>,
        clicks: u8,
    ) -> Self {
        Self {
            at,
            button,
            id,
            phase,
            clicks,
        }
    }

    /// Ends the gesture of whichever pointer has one. A host sends this when it
    /// loses its pointers, for example with the window focus or to a drag of the
    /// window.
    #[must_use]
    pub const fn cancel_every() -> Self {
        Self::new(PointerId::EVERY, None, PointerPhase::Cancel, None, 0)
    }

    /// Whether this event is about a button that is not the primary one.
    #[must_use]
    pub const fn is_other_button(&self) -> bool {
        !matches!(self.button, Some(PointerButton::Primary) | None)
    }

    /// Whether a press owns this event. Motion has no button.
    #[must_use]
    pub fn owns(self, event: Self) -> bool {
        event.id == PointerId::EVERY
            || (event.id == self.id
                && (!matches!(
                    event.phase,
                    PointerPhase::Down | PointerPhase::Up | PointerPhase::DoubleClick
                ) || PointerButton::matches(self.button, event.button)))
    }

    /// Whether this event presses the primary button. A host that reports no
    /// button presses the primary one.
    #[must_use]
    pub const fn presses_primary(&self) -> bool {
        matches!(self.phase, PointerPhase::Down)
            && matches!(self.button, Some(PointerButton::Primary) | None)
    }

    /// Whether this event ends the given press.
    #[must_use]
    pub fn releases(&self, button: Option<PointerButton>) -> bool {
        matches!(self.phase, PointerPhase::Up | PointerPhase::DoubleClick)
            && PointerButton::matches(self.button, button)
    }
}

impl PointerButton {
    /// Compare buttons from hosts that can omit the primary button.
    #[must_use]
    pub fn matches(left: Option<Self>, right: Option<Self>) -> bool {
        left.unwrap_or(Self::Primary) == right.unwrap_or(Self::Primary)
    }
}

#[must_use]
pub const fn mouse(phase: PointerPhase, at: Option<Pt>) -> PointerInput {
    let button = if matches!(
        phase,
        PointerPhase::Down | PointerPhase::Up | PointerPhase::DoubleClick
    ) {
        Some(PointerButton::Primary)
    } else {
        None
    };
    PointerInput::new(MOUSE, button, phase, at, 1)
}
