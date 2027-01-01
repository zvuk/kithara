use std::{collections::BTreeMap, path::PathBuf};

use super::{ScrollPhase, ScrollPosition};
use crate::{draw::Pt, validate::Gesture};

/// Action emitted by an interactive control.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ControlAction {
    Activate,
    SecondaryActivate,
    /// A double click, emitted after its second press.
    DoubleActivate,
    SetScalar(f64),
    /// Where a placement the pointer carried has come to rest, in the box of
    /// the stage that holds it.
    Place(Pt),
    StepScalar(f32),
    SelectIndex(usize),
    Text(String),
    Record(BTreeMap<String, String>),
}

impl ControlAction {
    pub(crate) const fn gesture(&self) -> Gesture {
        match self {
            Self::Activate => Gesture::Press,
            Self::SecondaryActivate => Gesture::Secondary,
            Self::DoubleActivate => Gesture::Double,
            Self::SetScalar(_) => Gesture::Scalar,
            Self::StepScalar(_) => Gesture::Step,
            Self::SelectIndex(_) => Gesture::Index,
            Self::Text(_) => Gesture::Text,
            Self::Record(_) => Gesture::Record,
            Self::Place(_) => Gesture::Place,
        }
    }
}

/// The value one declared write carries, typed by the endpoint it addresses.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum WriteValue {
    Trigger,
    Scalar(f64),
    Step(f32),
    Index(usize),
    Text(String),
    Record(BTreeMap<String, String>),
    Point(Pt),
    Range(f64, f64),
}

/// One step of a row carried from the table it was picked up in to the drop
/// zone it is let go over. The toolkit follows that carry for itself.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Carry {
    /// The row at this index is now being carried out of the table.
    Start(usize),
    /// The pointer crossed into (`true`) or out of (`false`) a drop zone.
    Over(bool),
    /// The pointer was released and the carry ended.
    Drop,
}

/// Command emitted by portable window-chrome controls and run by the host.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum WindowCommand {
    Drag,
    Resize(WindowEdge),
    Minimize,
    ToggleMaximize,
    ToggleFullScreen,
    Close,
}

impl WindowCommand {
    /// Whether the window system follows the pointer from here on. The
    /// document can then miss the lift.
    pub(crate) const fn takes_pointer(self) -> bool {
        matches!(self, Self::Drag | Self::Resize(_))
    }
}

/// Which side or corner of the window a resize drag pulls.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum WindowEdge {
    North,
    South,
    East,
    West,
    NorthEast,
    NorthWest,
    SouthEast,
    SouthWest,
}

/// What a document publishes, for its host to settle through the compiled
/// screen it was drawn from.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Published {
    /// Iced accepted or refused the staged document.
    Presented(bool),
    /// A hand operated the control at `path`.
    Gesture { path: String, action: ControlAction },
    /// A tap that expired before its document was replaced.
    #[cfg(feature = "iced")]
    Expired(crate::view::BoundActivation),
    /// The toolkit follows a carried row on its own.
    Carry { path: String, step: Carry },
    /// An event that needs no settling: window chrome, or what a widget the
    /// host registered maps its own action to.
    Host(UiEvent),
}

impl Published {
    /// What a piece of window chrome asks of the window.
    #[must_use]
    pub const fn window(command: WindowCommand) -> Self {
        Self::Host(UiEvent::Window(command))
    }
}

/// Operating system file drag-and-drop notification forwarded by a GUI host.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum OsFileEvent {
    /// An external file or folder is hovering over the window at logical pointer `at`.
    Hovered { path: PathBuf, at: Option<Pt> },
    /// The external file drag left the window without dropping.
    HoverLeft,
    /// An external file or folder was dropped onto the window at logical pointer `at`.
    Dropped { path: PathBuf, at: Option<Pt> },
}

/// One context gesture a host answered with a request.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ContextRequest {
    /// Which gesture this is, so a late answer can be told from the live one.
    pub token: u64,
    /// Keyed scroll slots that own the initiating zone.
    pub identity: Vec<(String, u64)>,
    /// The menu id the zone declared.
    pub menu: String,
    /// The scope the zone resolved to.
    pub scope: BTreeMap<String, String>,
    /// The document path of the zone that answered.
    pub key: String,
    /// Where the gesture landed, in window points.
    pub at: Pt,
}

/// The menu a host is showing right now, and the request that asked for it.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct OpenContext {
    pub request: ContextRequest,
    pub menu: kithara_ui_menu::Menu,
}

impl OpenContext {
    /// The answer to `request`.
    #[must_use]
    pub const fn new(request: ContextRequest, menu: kithara_ui_menu::Menu) -> Self {
        Self { request, menu }
    }
}

/// What a host is handed once a document's publication settled.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum UiEvent {
    Press {
        key: String,
        event: crate::interact::PressEvent,
    },
    /// A keyed viewport moved or settled.
    Scroll {
        path: String,
        phase: ScrollPhase,
        position: ScrollPosition,
    },
    /// A write the document declares: the scoped endpoint key and its value.
    Write {
        key: String,
        value: WriteValue,
    },
    Window(WindowCommand),
    /// An external file drag the operating system reported for this window.
    OsFile(OsFileEvent),
    /// A context gesture asked for the menu of the zone under it.
    Context(ContextRequest),
    /// The open context menu closed without a write.
    ContextClosed,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use kithara_test_utils::kithara;

    use super::{OsFileEvent, UiEvent};
    use crate::draw::Pt;

    #[kithara::test]
    fn os_file_events_keep_their_path_and_point() {
        let path = PathBuf::from("/library/track.wav");
        let at = Some(Pt { x: 12.0, y: 8.0 });
        let hovered = OsFileEvent::Hovered {
            path: path.clone(),
            at,
        };
        let dropped = OsFileEvent::Dropped {
            path: path.clone(),
            at,
        };

        assert_eq!(
            hovered,
            OsFileEvent::Hovered {
                path: path.clone(),
                at,
            }
        );
        assert_eq!(dropped, OsFileEvent::Dropped { path, at });
        assert_ne!(hovered, dropped);
        assert_ne!(hovered, OsFileEvent::HoverLeft);
        assert_eq!(
            UiEvent::OsFile(hovered.clone()),
            UiEvent::OsFile(OsFileEvent::Hovered {
                path: PathBuf::from("/library/track.wav"),
                at,
            })
        );
        assert_ne!(UiEvent::OsFile(dropped), UiEvent::OsFile(hovered));
    }
}
