use std::collections::BTreeMap;

use kithara_ui_shaping::Elision;
use serde::{Deserialize, Serialize};

use super::{
    AdaptiveStep, BindingRef, ButtonStyle, ChipStyle, ColorSource, ContextMenu, CrossfaderSide,
    Deck, DeckSummaryStyle, DualRingSelector, FaderStyle, GlyphStyle, HintSource, HitRegion,
    IconName, Include, KnobOrigin, KnobStyle, LayerClip, Magnet, Measure, MeasureAxis, Motion,
    PopoverAlign, PopoverAt, PopoverDismiss, Pose, PressButton, RowSide, ScalarFormat, Segment,
    StateArt, TabSide, TableColumn, TextAlign, TextStyle, Tone, VuStereoStyle, VuVerticalStyle,
    WaveStyle, WindowControlsStyle, node_parts,
};
use crate::{
    ids::NodeId,
    layout::FrameSides,
    param::Param,
    size::SizeSpec,
    skin::{ColorRole, FontFamily, FontWeight},
};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub enum ControlNode {
    Row {
        #[serde(default)]
        id: Option<NodeId>,
        /// The context menu this node answers with.
        #[serde(default)]
        context: Option<ContextMenu>,
        #[serde(default)]
        side: Option<Param<RowSide>>,
        #[serde(default)]
        size: Option<SizeSpec>,
        /// Measures the declared box on this axis and reveals the children
        /// whose threshold it reaches.
        #[serde(default)]
        measure: Option<MeasureAxis>,
        #[serde(default)]
        gap: Option<f32>,
        /// Where a child shorter than the row sits across it. Centred unless
        /// the document says otherwise, which is what every row said before
        /// this field existed.
        #[serde(default = "node_parts::centred")]
        align: TextAlign,
        #[serde(default)]
        pad: Option<f32>,
        /// Per-axis override of `pad`.
        #[serde(default)]
        pad_x: Option<f32>,
        #[serde(default)]
        pad_y: Option<f32>,
        /// Hairlines on the requested sides; absent means no border.
        #[serde(default)]
        frame: Option<FrameSides>,
        /// Fill behind the children; absent means transparent.
        #[serde(default)]
        background: Option<ColorRole>,
        #[serde(default)]
        background_alpha: Option<f32>,
        #[serde(default)]
        active: Option<BindingRef>,
        #[serde(default)]
        active_background: Option<ColorSource>,
        #[serde(default)]
        frame_color: Option<ColorRole>,
        #[serde(default)]
        active_frame_color: Option<ColorRole>,
        #[serde(default)]
        write: Option<BindingRef>,
        /// Written by an activation of the surface its `write` steps.
        #[serde(default)]
        reset: Option<BindingRef>,
        /// Text a double-click opens a number field holding; Enter writes the
        /// number typed there to `write`.
        #[serde(default)]
        entry: Option<BindingRef>,
        children: Vec<Self>,
    },
    Column {
        #[serde(default)]
        id: Option<NodeId>,
        /// The context menu this node answers with.
        #[serde(default)]
        context: Option<ContextMenu>,
        #[serde(default)]
        size: Option<SizeSpec>,
        /// Measures the declared box on this axis and reveals the children
        /// whose threshold it reaches.
        #[serde(default)]
        measure: Option<MeasureAxis>,
        #[serde(default)]
        gap: Option<f32>,
        #[serde(default)]
        align: TextAlign,
        #[serde(default)]
        pad: Option<f32>,
        /// Per-axis override of `pad`.
        #[serde(default)]
        pad_x: Option<f32>,
        #[serde(default)]
        pad_y: Option<f32>,
        /// Hairlines on the requested sides; absent means no border.
        #[serde(default)]
        frame: Option<FrameSides>,
        #[serde(default)]
        frame_color: Option<ColorRole>,
        /// Fill behind the children; absent means transparent.
        #[serde(default)]
        background: Option<ColorRole>,
        #[serde(default)]
        background_alpha: Option<f32>,
        #[serde(default)]
        write: Option<BindingRef>,
        /// Written by an activation of the surface its `write` steps.
        #[serde(default)]
        reset: Option<BindingRef>,
        /// Text a double-click opens a number field holding; Enter writes the
        /// number typed there to `write`.
        #[serde(default)]
        entry: Option<BindingRef>,
        children: Vec<Self>,
    },
    Scroll {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        child: Box<Self>,
    },
    Include {
        id: NodeId,
        source: String,
        #[serde(default)]
        with: BTreeMap<String, String>,
    },
    /// Declares one place in several forms. `measure` picks the last step it
    /// reaches; `base` is the form below every step.
    Adaptive {
        id: NodeId,
        measure: Measure,
        /// Required by a self-measured node and refused by a read one: a box
        /// that came from the branch could not decide which branch to draw.
        #[serde(default)]
        size: Option<SizeSpec>,
        base: Box<Self>,
        steps: Vec<AdaptiveStep>,
    },
    /// Shows its child while the container measures a number in `[from,
    /// until)` on the axis it declares; `until: None` names no ceiling. Only a
    /// container declaring `measure` can hold one.
    Reveal {
        from: f32,
        #[serde(default)]
        until: Option<f32>,
        child: Box<Self>,
    },
    /// Marks its child as a block the host can hide. While `hidden` reads
    /// true the child is not laid out.
    Optional {
        id: NodeId,
        hidden: BindingRef,
        child: Box<Self>,
    },
    /// Floats `content` over the layout while `open` reads true. Only `anchor`
    /// is laid out in flow.
    Popover {
        id: NodeId,
        open: BindingRef,
        #[serde(default)]
        at: PopoverAt,
        #[serde(default)]
        align: PopoverAlign,
        /// `Write` needs `open` to be a view flag.
        #[serde(default)]
        dismiss: PopoverDismiss,
        anchor: Box<Self>,
        content: Box<Self>,
    },
    /// Covers the whole window with a scrim and centres `content` above it
    /// while `open` reads true, taking all input. Escape writes `close`; a
    /// press on the scrim writes nothing. It takes no room in flow.
    Modal {
        id: NodeId,
        open: BindingRef,
        close: BindingRef,
        content: Box<Self>,
    },
    /// Makes its child a click target that publishes on this node's path.
    Pressable {
        id: NodeId,
        /// The context menu this node answers with.
        #[serde(default)]
        context: Option<ContextMenu>,
        #[serde(default)]
        disabled: Option<BindingRef>,
        #[serde(default)]
        art: Option<Box<StateArt>>,
        #[serde(default)]
        label: String,
        #[serde(default)]
        read: Option<BindingRef>,
        press: BindingRef,
        /// Written by a secondary press.
        #[serde(default)]
        secondary: Option<BindingRef>,
        /// Written by a double click, after the two presses it is made of.
        #[serde(default)]
        double: Option<BindingRef>,
        /// Makes the target a button. A button takes the focus, and Enter and
        /// Space press it.
        #[serde(default)]
        button: Option<PressButton>,
        /// Shown while the pointer rests on the target.
        #[serde(default)]
        hint: Option<HintSource>,
        /// Fill behind the child while the pointer is over the target.
        #[serde(default)]
        hover_background: Option<ColorRole>,
        child: Box<Self>,
    },
    /// Poses its child in local space without changing its layout.
    /// A keyed stage child can set a parent clip and group opacity.
    Object {
        id: NodeId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layer: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layer_clip: Option<LayerClip>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layer_opacity: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hit_region: Option<Box<HitRegion>>,
        #[serde(default)]
        decorative: bool,
        #[serde(default)]
        transform: Pose,
        /// The pose at the far end of the track, if the object travels.
        #[serde(default)]
        to: Option<Pose>,
        /// One scalar drives the pose from `transform` at `0.0` to `to` at `1.0`.
        #[serde(default)]
        phase: Option<BindingRef>,
        /// The clock drives the duration, curve, and repeat. Omit `phase` when set.
        #[serde(default)]
        motion: Option<Motion<BindingRef>>,
        child: Box<Self>,
    },
    /// Puts its child at a point inside the stage that holds it.
    ///
    /// Where an `Object` offsets what is drawn and leaves the layout alone,
    /// this places the child. The box that answers the pointer travels with the
    /// picture. A placement the pointer can carry needs that. A placement with
    /// somewhere to write publishes the point a drag leaves it on. A magnet
    /// pulls that point onto the placements it names.
    Placed {
        id: NodeId,
        /// Where the child stands while nothing else says otherwise.
        #[serde(default)]
        at: (f32, f32),
        /// The point endpoint that says where the child stands, over `at`.
        #[serde(default)]
        read: Option<BindingRef>,
        /// Where a drag publishes the point it ends on. Without one the child
        /// stays wherever it was put.
        #[serde(default)]
        write: Option<BindingRef>,
        /// The placements this one snaps onto while it is carried.
        #[serde(default)]
        magnet: Option<Magnet>,
        child: Box<Self>,
    },
    /// Gives every child the whole box, in document order.
    /// An `Object` positions its child. Paint tracks in list order.
    /// `Stage(id:"deck", children:[Object(id:"card", layer:Some("art"), child:Text(id:"label"))])`.
    Stage {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        children: Vec<Self>,
    },
    /// Slot with defaults or external content; `from` requires exactly one of `each` or `select`.
    /// `each` renders a template per fill; `select` renders the matching key.
    /// Uses `default` when the collection is empty or the key has no match.
    Slot {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        default: Vec<Self>,
        #[serde(default)]
        from: Option<String>,
        #[serde(default)]
        each: Option<Include>,
        #[serde(default)]
        select: Option<BindingRef>,
    },
    DeckSummary {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        #[serde(default)]
        style: DeckSummaryStyle,
    },
    Brand {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
    },
    Spacer {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
    },
    /// Horizontal fill bar reporting one scalar.
    Meter {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
    },
    /// Hairline between adjacent bar cells.
    Divider {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
    },
    PresetSelector {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
    },
    SettingsButton {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
    },
    /// Bare drag surface for a window that draws its own chrome.
    WindowDrag {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
    },
    TitleBar {
        id: NodeId,
        label: String,
        #[serde(default)]
        size: Option<SizeSpec>,
    },
    WindowControls {
        id: NodeId,
        #[serde(default)]
        style: WindowControlsStyle,
        #[serde(default)]
        size: Option<SizeSpec>,
    },
    Text {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        #[serde(default)]
        style: TextStyle,
        #[serde(default)]
        label: Option<String>,
        /// Keeps one line and shortens overflow at this edge.
        #[serde(default)]
        elide: Option<Elision>,
        /// Where the glyphs sit inside the node's box.
        #[serde(default)]
        align: TextAlign,
        #[serde(default)]
        color: Option<ColorSource>,
        #[serde(default)]
        active_color: Option<ColorRole>,
        /// Suppress ink while active and keep the label's measured box.
        #[serde(default)]
        hide_when_active: bool,
        #[serde(default)]
        active: Option<BindingRef>,
        /// The face this run is set in, when it is not the one the style names.
        #[serde(default)]
        font: Option<Param<FontFamily>>,
        #[serde(default)]
        weight: Option<Param<FontWeight>>,
        /// Shown while the pointer rests on the run.
        #[serde(default)]
        hint: Option<HintSource>,
    },
    Glyph {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        icon: Param<IconName>,
        #[serde(default)]
        active_icon: Option<Param<IconName>>,
        #[serde(default)]
        style: GlyphStyle,
        #[serde(default)]
        color: Option<Param<ColorSource>>,
        #[serde(default)]
        active_color: Option<Param<ColorRole>>,
        #[serde(default)]
        active: Option<BindingRef>,
    },
    NavItem {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        label: String,
        #[serde(default)]
        hint: Option<String>,
        icon: Param<IconName>,
        #[serde(default)]
        style: Option<TextStyle>,
    },
    TabLarge {
        id: NodeId,
        #[serde(default)]
        disabled: Option<BindingRef>,
        #[serde(default)]
        art: Option<Box<StateArt>>,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        label: String,
        #[serde(default)]
        side: TabSide,
    },
    Button {
        id: NodeId,
        #[serde(default)]
        disabled: Option<BindingRef>,
        #[serde(default)]
        art: Option<Box<StateArt>>,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        label: String,
        #[serde(default)]
        icon: Option<Param<IconName>>,
        #[serde(default)]
        active_label: Option<String>,
        #[serde(default)]
        style: ButtonStyle,
        /// Hairlines on the requested sides of a transport cell; absent leaves
        /// the sides to the skin.
        #[serde(default)]
        frame: Option<FrameSides>,
    },
    Bpm {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        #[serde(default)]
        placeholder: Option<String>,
    },
    Time {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
    },
    Scalar {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        #[serde(default)]
        format: ScalarFormat,
        #[serde(default = "node_parts::default_framed")]
        framed: bool,
    },
    Crossfader {
        id: NodeId,
        #[serde(default)]
        context: Option<ContextMenu>,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        /// Draw the scale above the rail.
        #[serde(default)]
        ticks: bool,
        /// The deck whose tag names the left side; a side with none draws no tag.
        #[serde(default)]
        left: Option<CrossfaderSide>,
        /// The deck whose tag names the right side; a side with none draws no tag.
        #[serde(default)]
        right: Option<CrossfaderSide>,
    },
    Fader {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        #[serde(default)]
        style: FaderStyle,
        #[serde(default)]
        label: Option<String>,
    },
    Wave {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        #[serde(default)]
        style: WaveStyle,
        #[serde(default)]
        zoom: Option<BindingRef>,
        /// Written by the wheel's zoom.
        #[serde(default)]
        write_zoom: Option<BindingRef>,
        /// Where a drag across the wave starts and ends the loop it marks.
        #[serde(default)]
        write_loop_start: Option<BindingRef>,
        #[serde(default)]
        write_loop_end: Option<BindingRef>,
    },
    Vis {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
    },
    /// One frame of a named artwork, chosen by how far its own reading has run.
    ///
    /// The sheet contract with a drawing in place of a picture. `read` hands
    /// over seconds. Binding it to the host's own clock makes the artwork play.
    /// Binding it to anything else scrubs it by hand. `seconds` is how long one
    /// pass through the whole artwork takes.
    Lottie {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        artwork: String,
        /// The artwork shown instead while `active` reads true, for a control
        /// whose document answers a press with another drawing.
        #[serde(default)]
        active_artwork: Option<String>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        /// The flag that says which of the two artworks stands.
        #[serde(default)]
        active: Option<BindingRef>,
        seconds: f32,
    },
    /// One frame of a named sheet, chosen by how far its own reading has run.
    ///
    /// `read` hands over seconds. Binding it to the host's own clock makes the
    /// sheet play. Binding it to anything else scrubs the sheet by hand.
    /// `seconds` is how long one pass through every frame takes.
    Sprite {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        sheet: String,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        seconds: f32,
    },
    /// A WGSL fragment fed by named read-only endpoint uniforms.
    Shader {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        source: String,
        #[serde(default)]
        uniforms: BTreeMap<String, BindingRef>,
    },
    /// Content the toolkit does not own, named by the kind the application
    /// registered it under.
    ///
    /// Nothing here says what it draws: the document names a kind and the host
    /// resolves that kind to a registered widget. A kind nothing registered is
    /// refused while the document compiles. The refusal uses the set declared
    /// to `UiConfig`, so no host is handed a name it cannot mount. It binds no
    /// endpoint, because the widget behind it has no route to read one. What it
    /// recognises leaves as its own typed action, through the map given at
    /// registration.
    Custom {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        kind: String,
    },
    PortalMap {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
    },
    Range {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
    },
    Table {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        #[serde(default)]
        columns: Option<Param<Vec<TableColumn>>>,
        #[serde(default)]
        columns_state: Option<BindingRef>,
        #[serde(default)]
        status: Option<BindingRef>,
        #[serde(default = "node_parts::default_framed")]
        footer: bool,
        #[serde(default)]
        padding_left: f32,
        #[serde(default)]
        padding_right: f32,
        /// Written with a column's width when its divider is dragged, scoped
        /// by that column's id under `column`.
        #[serde(default)]
        write_width: Option<BindingRef>,
    },
    Search {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
    },
    Tree {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        #[serde(default)]
        query: Option<BindingRef>,
        /// Written with the text typed into the search field.
        #[serde(default)]
        write_query: Option<BindingRef>,
        /// Written with the row whose chevron is pressed.
        #[serde(default)]
        toggle: Option<BindingRef>,
    },
    ContextBar {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        #[serde(default)]
        scope_items: Vec<String>,
        #[serde(default)]
        scope: Option<BindingRef>,
    },
    Toggle {
        id: NodeId,
        #[serde(default)]
        disabled: Option<BindingRef>,
        #[serde(default)]
        art: Option<Box<StateArt>>,
        #[serde(default)]
        label: String,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
    },
    Checkbox {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
    },
    Segmented {
        id: NodeId,
        #[serde(default)]
        disabled: Option<BindingRef>,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        #[serde(default = "node_parts::empty_items")]
        items: Param<Vec<String>>,
        #[serde(default)]
        segments: Vec<Segment>,
    },
    Select {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        #[serde(default)]
        label: String,
        #[serde(default)]
        options: Vec<String>,
    },
    StatusDot {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        label: String,
        #[serde(default)]
        dot_size: Option<f32>,
        #[serde(default)]
        tone: Tone,
        #[serde(default)]
        active_tone: Option<Tone>,
        #[serde(default)]
        active: Option<BindingRef>,
    },
    Swatch {
        id: NodeId,
        role: ColorRole,
        label: String,
        #[serde(default)]
        size: Option<SizeSpec>,
    },
    /// The square in a deck's hue and the deck's letter: the one way a module names a deck.
    DeckTag {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        /// The deck this tag names; a template passes it as `"$deck"`.
        deck: Param<Deck>,
        /// Binds the flag that names the tempo master.
        #[serde(default)]
        master: Option<BindingRef>,
        /// Binds the flag that says the deck sounds; a false flag dims the tag.
        #[serde(default)]
        active: Option<BindingRef>,
    },
    Cell {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        highlighted: bool,
    },
    Readout {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        tone: Tone,
        #[serde(default)]
        framed: bool,
    },
    Chip {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        label: String,
        #[serde(default)]
        style: ChipStyle,
    },
    Knob {
        id: NodeId,
        /// The context menu this node answers with.
        #[serde(default)]
        context: Option<ContextMenu>,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        style: KnobStyle,
        #[serde(default)]
        origin: KnobOrigin,
        /// Written by a double click, Enter or Space, so the owner of the value
        /// resets it. A knob without one writes the middle of its travel.
        #[serde(default)]
        reset: Option<BindingRef>,
        /// Binds the flag that makes the knob inert.
        #[serde(default)]
        disabled: Option<BindingRef>,
        /// Shown while the pointer rests on the knob.
        #[serde(default)]
        hint: Option<HintSource>,
    },
    /// A dial of one position from -1 to 1. The two sides of its centre are two
    /// actions, and the centre is neither.
    BipolarKnob {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        /// Written when the hand goes down, before it moves.
        #[serde(default)]
        press: Option<BindingRef>,
        #[serde(default)]
        label: Option<String>,
        /// Draw a dot before the label, lit while the position is not zero.
        #[serde(default)]
        dot: bool,
        /// The names of the left side, the centre and the right side. `None`
        /// keeps the arc alone.
        #[serde(default = "node_parts::route_codes")]
        codes: Option<[String; 3]>,
        /// Binds the flag that makes the knob inert.
        #[serde(default)]
        disabled: Option<BindingRef>,
        /// Shown while the pointer rests on the knob.
        #[serde(default)]
        hint: Option<HintSource>,
    },
    /// A ring for an amount around a disc for a mode.
    DualRingKnob {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        /// The amount from 0 to 1.
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        /// The index of the mode in `items`.
        #[serde(default)]
        mode: Option<BindingRef>,
        #[serde(default)]
        write_mode: Option<BindingRef>,
        #[serde(default)]
        selector: DualRingSelector,
        /// Stands over the list of the menu.
        #[serde(default)]
        title: Option<String>,
        items: Vec<String>,
        /// The mode that keeps the amount as it stands.
        #[serde(default)]
        off_index: Option<usize>,
        /// Binds the flag that makes the control inert.
        #[serde(default)]
        disabled: Option<BindingRef>,
        /// Shown while the pointer rests on the control.
        #[serde(default)]
        hint: Option<HintSource>,
    },
    /// A bar for an amount beside one button for each mode.
    RouteBar {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        /// The amount from 0 to 1.
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        /// The index of the mode in `items`.
        #[serde(default)]
        mode: Option<BindingRef>,
        #[serde(default)]
        write_mode: Option<BindingRef>,
        items: Vec<String>,
        /// The mode that keeps the amount as it stands.
        #[serde(default)]
        off_index: Option<usize>,
        /// Binds the flag that makes the control inert.
        #[serde(default)]
        disabled: Option<BindingRef>,
        /// Shown while the pointer rests on the control.
        #[serde(default)]
        hint: Option<HintSource>,
    },
    VuStereo {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        #[serde(default)]
        style: VuStereoStyle,
    },
    VuVertical {
        id: NodeId,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        read: Option<BindingRef>,
        #[serde(default)]
        write: Option<BindingRef>,
        /// Draw the scale left of the fader.
        #[serde(default)]
        ticks: bool,
        #[serde(default)]
        style: VuVerticalStyle,
    },
}
