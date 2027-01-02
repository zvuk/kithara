use serde::{Deserialize, Serialize};

/// The face an icon is drawn with.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, kithara_derive::Variants)]
#[non_exhaustive]
pub enum IconName {
    Activity,
    Bell,
    Charts,
    ChevronDown,
    ChevronLeft,
    ChevronRight,
    ChevronUp,
    ChevronsLeft,
    ChevronsRight,
    Circle,
    Clock,
    Collection,
    Crown,
    Disc,
    Faders,
    FastForward,
    Folder,
    FolderPlus,
    Gear,
    Headphones,
    Heart,
    HeartFilled,
    Home,
    Instrument,
    Kithara,
    Lock,
    LockOpen,
    Maximize,
    Menu,
    Monitor,
    Music2,
    MusicNote,
    Orbit,
    Pause,
    Play,
    PlayReverse,
    Playlist,
    PlaylistAdd,
    Plus,
    Radio,
    RefreshCw,
    Repeat,
    RepeatOnce,
    Rewind,
    Save,
    Search,
    Shuffle,
    SkipBack,
    SkipForward,
    SlidersHorizontal,
    SpeakerHigh,
    SpeakerLow,
    SpeakerX,
    Usb,
    Waveform,
    X,
    ZoomIn,
    ZoomOut,
    Zvuk,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum TextAlign {
    #[default]
    Start,
    Center,
    End,
}

/// The geometry a popover surface opens from.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum PopoverAt {
    #[default]
    Anchor,
    Pointer,
}

/// What shuts a popover that stands open on a view flag.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum PopoverDismiss {
    /// A tap outside it or Escape.
    #[default]
    OnTapOutside,
    /// The same, and any press inside it that reaches the application.
    OnAnyAction,
}

/// Which edge of the popover surface lines up with that geometry.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum PopoverAlign {
    #[default]
    Start,
    End,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum GlyphStyle {
    #[default]
    Default,
    Vis,
    Menu,
    MenuBurger,
    MenuSmall,
    MenuCell,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum DeckSummaryStyle {
    #[default]
    Default,
    Micro,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum WindowControlsStyle {
    #[default]
    Standard,
    Compact,
    CloseWide,
    CloseMicro,
    CloseFramed,
}

/// The typographic roles a document can name, defined once and expanded as
/// needed. Covers the document word, the skin entry, and the lookup joining
/// both.
macro_rules! text_roles {
    ($expand:ident) => {
        $expand! {
            #[default]
            body => Body,
            brand => Brand,
            brand_small => BrandSmall,
            caption => Caption,
            cell => Cell,
            knob_caption => KnobCaption,
            micro_label => MicroLabel,
            module_title => ModuleTitle,
            mono => Mono,
            note => Note,
            picker => Picker,
            pivot_arrow => PivotArrow,
            pivot_duration => PivotDuration,
            pivot_footer => PivotFooter,
            pivot_label => PivotLabel,
            pivot_ratio => PivotRatio,
            pivot_small => PivotSmall,
            pivot_track_artist => PivotTrackArtist,
            pivot_track_title => PivotTrackTitle,
            pivot_title => PivotTitle,
            pivot_value => PivotValue,
            section => Section,
            state => State,
            telemetry => Telemetry,
            track_title => TrackTitle,
            vis_footer => VisFooter,
            vis_meta => VisMeta,
            vis_title => VisTitle,
            window_title => WindowTitle,
        }
    };
}

pub(crate) use text_roles;

macro_rules! define_text_styles {
    ($($(#[$attr:meta])* $field:ident => $role:ident),* $(,)?) => {
        #[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
        #[non_exhaustive]
        pub enum TextStyle {
            $($(#[$attr])* $role,)*
        }
    };
}

text_roles!(define_text_styles);

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum ButtonStyle {
    #[default]
    Default,
    Transport,
    TransportPrimary,
    MicroPrimary,
    VisNav,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum ScalarFormat {
    #[default]
    Default,
    Percent,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum FaderStyle {
    #[default]
    Default,
    Volume,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum ChipStyle {
    #[default]
    Deck,
    PivotFamily,
    PivotMultiplier,
    Routing,
}

/// The four decks a document spells by id (`a`, `b`, `c`, `d`).
///
/// A tag draws the upper-case letter.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Deck {
    A,
    B,
    C,
    D,
}

impl Deck {
    /// The palette role that carries the deck's hue.
    pub(crate) const fn hue(self) -> crate::skin::ColorRole {
        match self {
            Self::A => crate::skin::ColorRole::DeckA,
            Self::B => crate::skin::ColorRole::DeckB,
            Self::C => crate::skin::ColorRole::DeckC,
            Self::D => crate::skin::ColorRole::DeckD,
        }
    }

    /// The letter that names the deck.
    pub(crate) const fn letter(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::C => "C",
            Self::D => "D",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum WaveStyle {
    #[default]
    Default,
    Hero,
    Micro,
}

/// Which skin size a knob uses.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum KnobStyle {
    /// The face alone. It takes no label, so a document writes the caption
    /// beside it.
    Small,
    #[default]
    Default,
    Medium,
    Large,
}

/// What a press on the disc of a dual ring knob does.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum DualRingSelector {
    /// Selects the next mode, and the first after the last.
    #[default]
    Step,
    /// Opens the list of the modes.
    Menu,
}

/// Where the value arc of a knob starts.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum KnobOrigin {
    /// The middle of the travel, for a value with two directions.
    #[default]
    Center,
    /// The low end of the travel.
    Start,
}

/// Which side of its body a tab stands on.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum TabSide {
    #[default]
    Top,
    /// In a rail. The label reads from bottom to top and the mark of the open
    /// tab faces the body.
    Left,
}

/// Stereo meter face. Recorder is a read-only level display.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum VuStereoStyle {
    #[default]
    Main,
    Recorder,
}

/// Which skin size a vertical channel-fader meter uses.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum VuVerticalStyle {
    #[default]
    Standalone,
    Layout,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, fieldwork::Fieldwork)]
#[fieldwork(opt_in, with)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct TableColumn {
    id: String,
    label: String,
    style: TableColumnStyle,
    #[serde(default)]
    flexible: bool,
    width: f32,
    #[serde(default)]
    #[field(with, option_set_some, vis = "pub(crate)")]
    write: Option<super::BindingRef>,
}

impl TableColumn {
    pub fn new<I, L>(id: I, label: L, style: TableColumnStyle, width: f32, flexible: bool) -> Self
    where
        I: Into<String>,
        L: Into<String>,
    {
        Self {
            style,
            width,
            flexible,
            id: id.into(),
            label: label.into(),
            write: None,
        }
    }

    /// The slot, under the table's path, that a press on this column's
    /// cells writes through.
    pub(crate) fn action_slot(&self) -> String {
        format!("action/{}", self.id)
    }

    #[must_use]
    pub fn flexible(&self) -> bool {
        self.flexible
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    #[must_use]
    pub fn style(&self) -> TableColumnStyle {
        self.style
    }

    #[must_use]
    pub fn width(&self) -> f32 {
        self.width
    }

    #[must_use]
    pub(crate) fn write(&self) -> Option<&super::BindingRef> {
        self.write.as_ref()
    }
}

/// The space a table keeps beside its columns and whether it draws its
/// row-count footer.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct TableFrame {
    pub(crate) padding_left: f32,
    pub(crate) padding_right: f32,
    pub(crate) footer: bool,
}

impl TableFrame {
    #[must_use]
    /// Creates table framing with nonnegative side padding.
    pub fn new(padding_left: f32, padding_right: f32, footer: bool) -> Self {
        Self {
            footer,
            padding_left: padding_left.max(0.0),
            padding_right: padding_right.max(0.0),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum TableColumnStyle {
    Icon,
    Index,
    Badge,
    Primary,
    #[default]
    Secondary,
    Metric,
    Mono,
    Time,
    Meter,
    Transition,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum Tone {
    #[default]
    Neutral,
    Accent,
    Success,
    Danger,
}
