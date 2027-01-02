use std::collections::BTreeMap;

use kithara_ui_shaping::Elision;

use crate::{
    error::UiDocError,
    ids::{InternId, SourceUri},
    layout::FrameSides,
    module::{
        BindingRef, ButtonStyle, ChipStyle, ChromeStyle, ColorSource, ControlNode, Deck,
        DeckSummaryStyle, DualRingSelector, FaderStyle, GlyphStyle, HitRegion, IconName,
        KnobOrigin, KnobStyle, MeasureAxis, Motion, PopoverAlign, PopoverAt, Pose, ScalarFormat,
        TabSide, TableColumn, TableFrame, TextAlign, TextStyle, Tone, ViewSet, VuStereoStyle,
        VuVerticalStyle, WaveStyle, WindowControlsStyle,
    },
    resolve::Filled,
    shader::ShaderSpec,
    size::{BlockNode, SizeSpec},
    skin::{ColorRole, FontFamily, FontWeight},
};

/// A compiled colour source: either a fixed palette role or an Open Key read.
pub type ColorSpec = ColorSource<Binding>;

/// One compiled context zone: the menu it names, the scope it resolved to,
/// the expansion path that identifies it, and the hold that opens it.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ContextZone {
    pub menu: String,
    pub with: BTreeMap<String, String>,
    pub key: String,
    pub hold_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ExpandedNode {
    Row {
        id: Option<InternId>,
        context: Option<ContextZone>,
        size: Option<SizeSpec>,
        measure: Option<MeasureAxis>,
        gap: Option<f32>,
        align: TextAlign,
        pad: Option<f32>,
        pad_x: Option<f32>,
        pad_y: Option<f32>,
        frame: Option<FrameSides>,
        background: Option<ColorRole>,
        background_alpha: Option<f32>,
        active: Option<Binding>,
        active_background: Option<ColorSpec>,
        frame_color: Option<ColorRole>,
        active_frame_color: Option<ColorRole>,
        surface: Option<SurfaceSpec>,
        children: Vec<Self>,
    },
    Column {
        id: Option<InternId>,
        context: Option<ContextZone>,
        size: Option<SizeSpec>,
        measure: Option<MeasureAxis>,
        gap: Option<f32>,
        align: TextAlign,
        pad: Option<f32>,
        pad_x: Option<f32>,
        pad_y: Option<f32>,
        frame: Option<FrameSides>,
        frame_color: Option<ColorRole>,
        background: Option<ColorRole>,
        background_alpha: Option<f32>,
        surface: Option<SurfaceSpec>,
        children: Vec<Self>,
    },
    Scroll {
        /// The child is a column of leading content, a header and rows.
        pinned: bool,
        /// The viewport's document path, which its skin override names.
        id: InternId,
        size: Option<SizeSpec>,
        child: Box<Self>,
    },
    /// A local pose and input policy for the subtree.
    Object {
        layer: Option<InternId>,
        layer_clip: Option<crate::geom::Rect>,
        layer_opacity: Option<f32>,
        path: InternId,
        hit_region: Option<Box<HitRegion>>,
        decorative: bool,
        pose: Pose,
        to: Option<Pose>,
        phase: Option<Binding>,
        motion: Option<Motion<Binding>>,
        child: Box<Self>,
    },
    /// Draws one branch: the last step whose threshold the measure reaches,
    /// and `base` below the first of them.
    Adaptive {
        measure: MeasureSpec,
        size: Option<SizeSpec>,
        base: Box<Self>,
        steps: Vec<(f32, Self)>,
    },
    /// Laid out while the enclosing container measures a number in `[from,
    /// until)` on the axis it declares.
    Reveal {
        from: f32,
        until: Option<f32>,
        child: Box<Self>,
    },
    Optional {
        block: BlockSpec,
        child: Box<Self>,
    },
    /// `content` is laid out only inside the overlay, so the node's intrinsic
    /// size is the anchor's alone.
    Popover {
        path: InternId,
        open: Binding,
        at: PopoverAt,
        align: PopoverAlign,
        anchor: Box<Self>,
        content: Box<Self>,
    },
    /// `content` is laid out only inside the overlay, so the node takes no
    /// room in flow.
    Modal {
        path: InternId,
        open: Binding,
        content: Box<Self>,
    },
    Pressable {
        art: Option<usize>,
        path: InternId,
        context: Option<ContextZone>,
        press: Binding,
        secondary: Option<Binding>,
        double: Option<Binding>,
        button: Option<ButtonSpec>,
        hint: Option<HintSpec>,
        hover_background: Option<ColorRole>,
        child: Box<Self>,
    },
    /// Puts its child at a point in the stage that holds it.
    ///
    /// The point moves the child's box, not only what it draws, so the region
    /// that answers the pointer travels with the picture. `write` is where a
    /// drag publishes the point it ends on. `magnet` names the placements of
    /// the same stage that take it while it is carried.
    Placed {
        path: InternId,
        id: InternId,
        at: (f32, f32),
        read: Option<Binding>,
        write: Option<Binding>,
        magnet: Option<MagnetSpec>,
        child: Box<Self>,
    },
    /// Offers every child the same box, in document order.
    Stage {
        id: InternId,
        size: Option<SizeSpec>,
        children: Vec<Self>,
    },
    /// Selection reserves the largest child size; a list stacks children vertically.
    Slot {
        id: InternId,
        size: Option<SizeSpec>,
        select: bool,
        children: Vec<Self>,
    },
    Control {
        art: Option<usize>,
        path: InternId,
        id: InternId,
        context: Option<ContextZone>,
        spec: ControlSpec,
        size: Option<SizeSpec>,
        read: Option<Binding>,
        write: Option<Binding>,
    },
}

#[derive(Clone, Debug, PartialEq, kithara_derive::EnumStr)]
#[enum_str(all = KINDS, method = kind)]
#[non_exhaustive]
pub enum ControlSpec {
    DeckSummary {
        style: DeckSummaryStyle,
    },
    Brand,
    Spacer,
    Divider,
    PresetSelector,
    SettingsButton,
    WindowDrag,
    TitleBar {
        label: InternId,
    },
    WindowControls {
        style: WindowControlsStyle,
    },
    Text {
        elide: Option<Elision>,
        style: TextStyle,
        label: Option<InternId>,
        color: Option<ColorSpec>,
        active_color: Option<ColorRole>,
        hide_when_active: bool,
        active: Option<Binding>,
        align: TextAlign,
        font: Option<FontFamily>,
        weight: Option<FontWeight>,
        hint: Option<HintSpec>,
    },
    Glyph {
        icon: IconName,
        active_icon: Option<IconName>,
        style: GlyphStyle,
        color: Option<ColorSpec>,
        active_color: Option<ColorRole>,
        active: Option<Binding>,
    },
    NavItem {
        label: InternId,
        hint: Option<InternId>,
        icon: IconName,
        style: Option<TextStyle>,
    },
    TabLarge {
        label: InternId,
        side: TabSide,
    },
    Button {
        label: InternId,
        icon: Option<IconName>,
        active_label: Option<InternId>,
        style: ButtonStyle,
        frame: Option<FrameSides>,
    },
    Bpm {
        placeholder: Option<InternId>,
    },
    Time,
    Scalar {
        format: ScalarFormat,
        framed: bool,
    },
    Crossfader {
        ticks: bool,
        left: Option<CrossfaderSide>,
        right: Option<CrossfaderSide>,
    },
    Fader {
        style: FaderStyle,
        label: Option<InternId>,
    },
    Wave {
        style: WaveStyle,
        zoom: Option<Binding>,
    },
    Vis,
    /// One frame of a named artwork, chosen by how far its reading has run and
    /// how long `seconds` says one pass through the artwork takes.
    Lottie {
        artwork: InternId,
        /// The artwork shown instead while `active` reads true.
        active_artwork: Option<InternId>,
        active: Option<Binding>,
        seconds: f32,
    },
    /// One frame of a named sheet, chosen by how far its reading has run and
    /// how long `seconds` says one pass through the sheet takes.
    Sprite {
        sheet: InternId,
        seconds: f32,
    },
    Shader(ShaderSpec),
    /// Content the toolkit does not own. The kind is the document's word,
    /// resolved against what the application registered by the host that
    /// mounts it.
    Custom {
        kind: InternId,
    },
    PortalMap,
    Range,
    Table {
        columns: Vec<TableColumn>,
        columns_state: Option<Binding>,
        status: Option<Binding>,
        frame: TableFrame,
        width: Option<Binding>,
    },
    Search,
    Tree {
        query: Option<Binding>,
        /// Whether the tree draws a search field: it reads or writes a query.
        search: bool,
        /// Whether a pressed chevron writes apart from its row.
        toggle: bool,
    },
    ContextBar {
        scope_items: Vec<InternId>,
        scope: Option<Binding>,
    },
    Toggle,
    Checkbox,
    Segmented {
        items: Vec<InternId>,
    },
    Select {
        label: InternId,
        options: Vec<InternId>,
    },
    StatusDot {
        label: InternId,
        dot_size: Option<f32>,
        tone: Tone,
        active_tone: Option<Tone>,
        active: Option<Binding>,
    },
    Swatch {
        role: ColorRole,
        label: InternId,
    },
    Cell {
        label: Option<InternId>,
        highlighted: bool,
    },
    Readout {
        label: Option<InternId>,
        tone: Tone,
        framed: bool,
    },
    Chip {
        label: InternId,
        style: ChipStyle,
    },
    DeckTag {
        deck: Deck,
        master: Option<Binding>,
        active: Option<Binding>,
    },
    Knob {
        label: Option<InternId>,
        style: KnobStyle,
        origin: KnobOrigin,
        /// Whether a reset is a command to the owner of the value.
        resets: bool,
        disabled: Option<Binding>,
        hint: Option<HintSpec>,
    },
    BipolarKnob {
        label: Option<InternId>,
        dot: bool,
        codes: Option<[InternId; 3]>,
        /// Whether a press is a command of its own.
        presses: bool,
        disabled: Option<Binding>,
        hint: Option<HintSpec>,
    },
    DualRingKnob {
        selector: DualRingSelector,
        title: Option<InternId>,
        mode: Binding,
        items: Vec<InternId>,
        off: Option<usize>,
        disabled: Option<Binding>,
        hint: Option<HintSpec>,
    },
    RouteBar {
        mode: Binding,
        items: Vec<InternId>,
        off: Option<usize>,
        disabled: Option<Binding>,
        hint: Option<HintSpec>,
    },
    Meter,
    VuStereo {
        style: VuStereoStyle,
    },
    VuVertical {
        ticks: bool,
        style: VuVerticalStyle,
    },
}

/// The accessible name of a pressable that is a button, and the flag that says
/// it is pressed in.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ButtonSpec {
    pub active: Option<Binding>,
    pub name: InternId,
}

/// The words of a hover title: fixed, or read as text.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum HintSpec {
    Text(InternId),
    Read(Binding),
}

/// One side of a crossfader, with its bindings interned.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct CrossfaderSide {
    /// The deck this side names.
    pub deck: Deck,
    /// Binds the flag that names the tempo master.
    pub master: Option<Binding>,
    /// Binds the flag that says the deck sounds; a false flag dims the tag.
    pub active: Option<Binding>,
}

/// Which side of the host contract a [`Binding`] addresses.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BindingKind {
    Command,
    Parameter,
    Telemetry,
    Model,
    /// Host-owned view state; `set` defines what a write does.
    View {
        set: ViewSet,
        /// The read answers the flag's opposite.
        invert: bool,
    },
    /// Page of a `Tabs` state. Reads a match flag (or page name if `name` is
    /// `None`); a named page write switches to `name`.
    Page {
        name: Option<InternId>,
    },
    /// Tests whether the text `read` answers matches `keys`; `invert` negates
    /// the result.
    Selects {
        keys: Box<[InternId]>,
        invert: bool,
        read: Box<Binding>,
    },
}

/// Compiled endpoint reference. `id` is the bare endpoint; `key` is the
/// canonical scope-qualified form `<id>@<scope>=<value>[,...]` (equal to `id`
/// when the binding has no scope). Renderers and hosts address reads by `key`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Binding {
    pub with: BTreeMap<InternId, InternId>,
    pub kind: BindingKind,
    pub id: InternId,
    pub key: InternId,
}

#[derive(Debug)]
pub(crate) struct ExpandedModule {
    pub(crate) chrome: ChromeStyle,
    pub(crate) root: ExpandedNode,
    pub(crate) collapsed: InternId,
    pub(crate) module: InternId,
    pub(crate) chip: Option<InternId>,
    pub(crate) drop: bool,
    pub(crate) footer: Option<Binding>,
    pub(crate) title: Option<InternId>,
    pub(crate) assign: Vec<InternId>,
    pub(crate) includes: Vec<ExpandedInclude>,
}

pub(crate) fn header_path(instance: &str) -> String {
    format!("{instance}/header")
}

pub(crate) fn drop_path(instance: &str) -> String {
    format!("{instance}/drop")
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExpandedInclude {
    pub(crate) address: Box<[usize]>,
    pub(crate) module: InternId,
}

/// What a placement snaps onto while a drag carries it.
/// Targets are the named placements in its own stage.
/// `within` states how close their centres must come before a target takes it.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct MagnetSpec {
    pub to: Vec<InternId>,
    pub within: f32,
}

/// A block the host can hide: the path that addresses it, and the Bool it
/// reads. While that read is true the block is not laid out.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct BlockSpec {
    pub hidden: Binding,
    pub path: InternId,
}

/// Where the number that picks a branch comes from: the box the node is given,
/// or a scalar the host answers.
#[derive(Clone, Debug, PartialEq, kithara_derive::Mirror)]
#[mirror(from = MeasureAxis)]
#[non_exhaustive]
pub enum MeasureSpec {
    Width,
    Height,
    #[mirror(skip)]
    Read(Binding),
}

impl MeasureSpec {
    pub(crate) const fn axis(&self) -> Option<MeasureAxis> {
        match self {
            Self::Width => Some(MeasureAxis::Width),
            Self::Height => Some(MeasureAxis::Height),
            Self::Read(_) => None,
        }
    }

    pub(crate) const fn binding(&self) -> Option<&Binding> {
        match self {
            Self::Read(binding) => Some(binding),
            Self::Width | Self::Height => None,
        }
    }
}

pub(crate) fn adaptive_branch<'a>(
    base: &'a ExpandedNode,
    steps: &'a [(f32, ExpandedNode)],
    value: Option<f32>,
) -> &'a ExpandedNode {
    let Some(value) = value else {
        return base;
    };
    steps
        .iter()
        .rev()
        .find(|(from, _)| *from <= value)
        .map_or(base, |(_, node)| node)
}

impl BlockNode for ExpandedNode {
    fn block(&self) -> Option<&BlockSpec> {
        match self {
            Self::Optional { block, .. } => Some(block),
            _ => None,
        }
    }
}

impl ControlSpec {
    /// The hover title the document gives the control.
    #[cfg(feature = "render")]
    pub(crate) fn hint(&self) -> Option<HintSpec> {
        match self {
            Self::NavItem { hint, .. } => hint.map(HintSpec::Text),
            Self::Knob { hint, .. }
            | Self::BipolarKnob { hint, .. }
            | Self::DualRingKnob { hint, .. }
            | Self::RouteBar { hint, .. }
            | Self::Text { hint, .. } => hint.clone(),
            _ => None,
        }
    }

    #[cfg(feature = "render")]
    pub(crate) const fn owns_gesture(&self) -> bool {
        matches!(
            self,
            Self::PresetSelector | Self::Range | Self::Custom { .. }
        )
    }

    /// Whether the control needs a new frame without endpoint changes or input.
    /// Visualisation retains temporal decay, so stopping frames stops it. Other
    /// controls redraw when their reads change. Shader uniforms are endpoints:
    /// a clock uniform is found as a clock reader, and stationary uniforms stay still.
    /// The exhaustive match makes each new control choose its frame policy.
    pub(crate) const fn paints_every_frame(&self) -> bool {
        match self {
            Self::Vis => true,
            Self::Shader(_)
            | Self::Custom { .. }
            | Self::Bpm { .. }
            | Self::Brand
            | Self::Button { .. }
            | Self::Cell { .. }
            | Self::Checkbox
            | Self::Chip { .. }
            | Self::ContextBar { .. }
            | Self::Crossfader { .. }
            | Self::DeckSummary { .. }
            | Self::DeckTag { .. }
            | Self::Divider
            | Self::Fader { .. }
            | Self::Glyph { .. }
            | Self::Knob { .. }
            | Self::BipolarKnob { .. }
            | Self::DualRingKnob { .. }
            | Self::RouteBar { .. }
            | Self::Lottie { .. }
            | Self::Meter
            | Self::NavItem { .. }
            | Self::PortalMap
            | Self::PresetSelector
            | Self::Range
            | Self::Readout { .. }
            | Self::Scalar { .. }
            | Self::Segmented { .. }
            | Self::Select { .. }
            | Self::SettingsButton
            | Self::Spacer
            | Self::Sprite { .. }
            | Self::StatusDot { .. }
            | Self::Swatch { .. }
            | Self::TabLarge { .. }
            | Self::Table { .. }
            | Self::Text { .. }
            | Self::Time
            | Self::TitleBar { .. }
            | Self::Toggle
            | Self::Search
            | Self::Tree { .. }
            | Self::VuStereo { .. }
            | Self::VuVertical { .. }
            | Self::Wave { .. }
            | Self::WindowControls { .. }
            | Self::WindowDrag => false,
        }
    }

    /// Whether a press gives the control the focus, so that keys drive it.
    #[cfg(any(feature = "iced", feature = "masonry"))]
    pub(crate) const fn takes_focus(&self) -> bool {
        matches!(
            self,
            Self::Knob { .. }
                | Self::BipolarKnob { .. }
                | Self::DualRingKnob { .. }
                | Self::RouteBar { .. }
                | Self::TabLarge {
                    side: TabSide::Left,
                    ..
                }
        )
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Unprompted {
    pub(crate) keyed: bool,
    pub(crate) continuous: bool,
    /// Something here is placed by an endpoint rather than by the document
    /// alone, so re-reading the endpoints can move a tree already mounted.
    ///
    /// An object needs both ends of a track and something driving it to move.
    /// A far pose nobody travels towards leaves it where the document wrote it.
    /// A phase with nowhere to carry the object does the same. A host asks this
    /// to do no pose work on a page that cannot move.
    pub(crate) driven: bool,
}

impl Unprompted {
    const DRIVEN: Self = Self {
        keyed: false,
        driven: true,
        continuous: false,
    };

    fn of(nodes: &[ExpandedNode]) -> Self {
        nodes.iter().map(motion_of).fold(Self::default(), Self::or)
    }

    pub(crate) fn or(self, other: Self) -> Self {
        Self {
            keyed: self.keyed || other.keyed,
            driven: self.driven || other.driven,
            continuous: self.continuous || other.continuous,
        }
    }
}

pub(crate) fn motion_of(node: &ExpandedNode) -> Unprompted {
    match node {
        ExpandedNode::Object {
            layer,
            to,
            phase,
            motion,
            child,
            ..
        } => {
            let mut own = if to.is_some() && (phase.is_some() || motion.is_some()) {
                Unprompted::DRIVEN
            } else {
                Unprompted::default()
            };
            own.keyed = layer.is_some();
            own.or(motion_of(child))
        }
        ExpandedNode::Row { children, .. }
        | ExpandedNode::Column { children, .. }
        | ExpandedNode::Stage { children, .. }
        | ExpandedNode::Slot { children, .. } => Unprompted::of(children),
        ExpandedNode::Popover {
            anchor, content, ..
        } => motion_of(anchor).or(motion_of(content)),
        ExpandedNode::Modal { content, .. } => motion_of(content),
        ExpandedNode::Optional { child, .. }
        | ExpandedNode::Placed { child, .. }
        | ExpandedNode::Pressable { child, .. }
        | ExpandedNode::Reveal { child, .. }
        | ExpandedNode::Scroll { child, .. } => motion_of(child),
        ExpandedNode::Adaptive { base, steps, .. } => steps
            .iter()
            .map(|(_, branch)| motion_of(branch))
            .fold(motion_of(base), Unprompted::or),
        ExpandedNode::Control { spec, .. } => Unprompted {
            keyed: false,
            driven: false,
            continuous: spec.paints_every_frame(),
        },
    }
}

/// Control path a wheel detent publishes on, the scalar it steps, and what a
/// double-click opens the number field holding where the document declares one.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct SurfaceSpec {
    pub write: Binding,
    pub entry: Option<Binding>,
    pub path: InternId,
}

#[derive(Clone, Copy)]
pub(crate) struct ControlSite<'a> {
    pub(crate) control: &'a ControlNode,
    #[cfg(feature = "render")]
    pub(crate) art: Option<&'a crate::render::ControlArt>,
    #[cfg(feature = "render")]
    pub(crate) artworks: [Option<&'a str>; 2],
    pub(crate) columns: &'a [TableColumn],
    pub(crate) path: &'a str,
    pub(crate) active: Option<&'a BindingRef>,
    pub(crate) master: Option<&'a BindingRef>,
    pub(crate) color_read: Option<&'a BindingRef>,
    pub(crate) columns_state: Option<&'a BindingRef>,
    pub(crate) disabled: Option<&'a BindingRef>,
    pub(crate) hint: Option<&'a BindingRef>,
    pub(crate) status: Option<&'a BindingRef>,
    pub(crate) query: Option<&'a BindingRef>,
    pub(crate) read: Option<&'a BindingRef>,
    pub(crate) scope: Option<&'a BindingRef>,
    pub(crate) mode: Option<&'a BindingRef>,
    pub(crate) write: Option<&'a BindingRef>,
    pub(crate) zoom: Option<&'a BindingRef>,
    pub(crate) writes: SlotWrites<'a>,
    pub(crate) sides: [Option<&'a crate::module::CrossfaderSide>; 2],
    pub(crate) shuts: Option<&'a BindingRef>,
    pub(crate) fills: &'a [Filled],
}

impl<'a> ControlSite<'a> {
    pub(crate) fn new(control: &'a ControlNode, path: &'a str) -> Self {
        Self {
            control,
            #[cfg(feature = "render")]
            art: None,
            #[cfg(feature = "render")]
            artworks: [None, None],
            path,
            columns: &[],
            active: None,
            master: None,
            color_read: None,
            columns_state: None,
            disabled: None,
            hint: None,
            status: None,
            query: None,
            read: None,
            scope: None,
            mode: None,
            write: None,
            zoom: None,
            writes: SlotWrites::default(),
            sides: [None, None],
            shuts: None,
            fills: &[],
        }
    }

    pub(crate) fn art_index(self, occurrence: Option<usize>) -> Option<usize> {
        #[cfg(feature = "render")]
        if self.art.is_some() {
            return occurrence;
        }
        let _ = occurrence;
        None
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct SlotWrites<'a> {
    pub(crate) secondary: Option<&'a BindingRef>,
    pub(crate) double: Option<&'a BindingRef>,
    pub(crate) mode: Option<&'a BindingRef>,
    pub(crate) press: Option<&'a BindingRef>,
    pub(crate) reset: Option<&'a BindingRef>,
    pub(crate) zoom: Option<&'a BindingRef>,
    pub(crate) loop_start: Option<&'a BindingRef>,
    pub(crate) loop_end: Option<&'a BindingRef>,
    pub(crate) query: Option<&'a BindingRef>,
    pub(crate) width: Option<&'a BindingRef>,
    pub(crate) toggle: Option<&'a BindingRef>,
}

pub(crate) type ControlVisitor<'v> =
    dyn for<'a> FnMut(ControlSite<'a>, &SourceUri) -> Result<Option<usize>, UiDocError> + 'v;

pub(crate) struct Budget {
    max: usize,
    nodes: usize,
}

impl Budget {
    pub(crate) const fn new(max: usize) -> Self {
        Self { max, nodes: 0 }
    }

    pub(crate) fn charge(&mut self, origin: &SourceUri) -> Result<(), UiDocError> {
        self.nodes += 1;
        if self.nodes > self.max {
            return Err(UiDocError::NodesExceeded {
                origin: origin.clone(),
                count: self.nodes,
                max: self.max,
            });
        }
        Ok(())
    }
}
