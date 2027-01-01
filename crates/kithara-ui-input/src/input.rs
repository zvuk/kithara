use kithara_ui_draw::{Pt, Rect, Transform};

use super::{modifiers::Modifiers, pointer::PointerInput};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Input<'a> {
    KeyPressed {
        key: Key<'a>,
        modifiers: Modifiers,
        text: Option<&'a str>,
    },
    KeyReleased {
        key: Key<'a>,
        modifiers: Modifiers,
    },
    InputMethod(InputMethod<'a>),
    ModifiersChanged(Modifiers),
    /// `PointerInput::at` is where the host says the pointer went. It answers a
    /// different question from [`Hit::at`]; the two are not interchangeable.
    /// It is reported apart from hit testing and compares only against itself.
    /// A recognizer measuring travel reads it; one normalizing against an area
    /// must read the hit, expressed in that area's space.
    Pointer(PointerInput),
    Wheel(Scroll),
}

impl Input<'_> {
    /// Whether this is the platform's shortcut on the key lettered `letter`:
    /// that key pressed with the command modifier and without Alt.
    #[must_use]
    pub fn shortcut(&self, letter: char) -> bool {
        matches!(
            self,
            Self::KeyPressed {
                key: Key::Character {
                    latin: Some(latin), ..
                },
                modifiers,
                ..
            } if latin.eq_ignore_ascii_case(&letter) && modifiers.command() && !modifiers.alt()
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Key<'a> {
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    Backspace,
    Delete,
    End,
    Enter,
    Escape,
    Home,
    PageDown,
    PageUp,
    Space,
    /// The platform context-menu key.
    ContextMenu,
    /// The F10 function key.
    F10,
    /// A key that types `text` in the active layout. Shortcuts match on
    /// `latin`: the typed character when it is one Latin-script character,
    /// otherwise the letter on the physical key.
    Character {
        text: &'a str,
        latin: Option<char>,
    },
    Other,
}

impl<'a> Key<'a> {
    #[must_use]
    pub fn character(text: &'a str, physical: Option<char>) -> Self {
        let mut chars = text.chars();
        let latin = match (chars.next(), chars.next()) {
            (Some(single), None) if single < '\u{370}' => Some(single),
            _ => physical,
        };
        Self::Character { text, latin }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputMethod<'a> {
    Opened,
    Preedit {
        content: &'a str,
        selection: Option<(usize, usize)>,
    },
    Commit(&'a str),
    Closed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScrollAxis {
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scroll {
    Lines { x: f32, y: f32 },
    Pixels { x: f32, y: f32 },
}

impl Scroll {
    #[must_use]
    pub const fn delta(self, axis: ScrollAxis) -> f32 {
        let (x, y) = match self {
            Self::Lines { x, y } | Self::Pixels { x, y } => (x, y),
        };
        match axis {
            ScrollAxis::Horizontal => x,
            ScrollAxis::Vertical => y,
        }
    }

    #[must_use]
    pub const fn is_pixels(self) -> bool {
        matches!(self, Self::Pixels { .. })
    }

    #[must_use]
    pub const fn lines(y: f32) -> Self {
        Self::Lines { y, x: 0.0 }
    }

    #[must_use]
    pub const fn y(self) -> f32 {
        self.delta(ScrollAxis::Vertical)
    }
}

/// Pointer position paired with the component area used for hit testing.
///
/// The point and area always share one coordinate space. A retained engine can
/// use host space, while a custom leaf receives its own local space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    excluded: bool,
    at: Option<Pt>,
    area: Rect,
}

impl Hit {
    /// Input on a control but on no point: a key, or the loss of a hand.
    pub const NOWHERE: Self = Self::new(
        None,
        Rect {
            h: 0.0,
            w: 0.0,
            x: 0.0,
            y: 0.0,
        },
    );

    #[must_use]
    pub const fn new(at: Option<Pt>, area: Rect) -> Self {
        Self {
            at,
            area,
            excluded: false,
        }
    }

    #[must_use]
    pub const fn area(self) -> Rect {
        self.area
    }

    /// The pointer wherever it is, in or out of the area.
    ///
    /// A gesture already under way tracks it past the edge, which is why this
    /// is separate from [`Self::inside`].
    #[must_use]
    pub const fn at(self) -> Option<Pt> {
        self.at
    }

    /// Keep captured travel while excluding the point from initial picking.
    #[must_use]
    pub const fn exclude(mut self) -> Self {
        self.excluded = true;
        self
    }

    /// The pointer, only while it is within the area.
    ///
    /// A recognizer that starts a gesture needs the position and needs it to
    /// be inside, so one call answers both and leaves no unreachable arm.
    #[must_use]
    pub fn inside(self) -> Option<Pt> {
        self.at
            .filter(|point| !self.excluded && self.area.contains(*point))
    }

    #[must_use]
    pub fn over(self) -> bool {
        self.inside().is_some()
    }

    /// Maps the pointer through the inverse pose about the area origin.
    #[must_use]
    pub fn unapply(mut self, pose: Transform) -> Self {
        if !pose.is_identity() {
            let Rect { x, y, .. } = self.area;
            self.at = self
                .at
                .and_then(|p| {
                    pose.unapply(Pt {
                        x: p.x - x,
                        y: p.y - y,
                    })
                })
                .map(|p| Pt {
                    x: x + p.x,
                    y: y + p.y,
                });
        }
        self
    }

    #[must_use]
    pub fn uniform_horizontal_index(self, count: usize) -> Option<usize> {
        self.area.uniform_horizontal_index(self.inside()?, count)
    }
}

macro_rules! unhandled_input {
    () => {
        $crate::Input::InputMethod(_)
            | $crate::Input::KeyPressed { .. }
            | $crate::Input::KeyReleased { .. }
            | $crate::Input::ModifiersChanged(_)
            | $crate::Input::Pointer(_)
            | $crate::Input::Wheel(_)
    };
}

pub(crate) use unhandled_input;
