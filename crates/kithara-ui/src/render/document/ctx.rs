use kithara_platform::{sync::Arc, time::Duration};
use num_traits::cast::AsPrimitive;

use super::Band;
use crate::{
    compile::{CompiledNode, CompiledUi},
    draw::{Pt, Rect},
    expand::{Binding, BindingKind, BlockSpec, ColorSpec, HintSpec},
    module::MeasureAxis,
    registry::SECONDS,
    render::{
        ArtFrame, ControlArt, DEFAULT_ZOOM, ReadValue, Reads, ScrollSnap, custom::CustomKinds,
    },
    size::{Snapshot, compiled_node_size_with_hidden, is_hidden},
    skin::{ColorRole, SkinDoc},
    solve::{self, Alignment, Input, Item, Length, Limits, Measure, Padding, Size},
    view::ViewState,
};
#[cfg(any(feature = "iced", feature = "masonry"))]
use crate::{
    expand::ExpandedNode,
    layout::FrameCorners,
    size::{compute_size, floats},
};

/// The host's reading of time for one frame.
///
/// Held by the host rather than read from a wall clock wherever it is
/// wanted. A frame is then reproduced by driving the clock. The host does
/// not wait for real time to come round to the same value.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
pub struct Clock {
    /// How long the host has been running.
    pub elapsed: Duration,
    /// How many frames this host has drawn.
    pub frame: u64,
}

impl Clock {
    #[must_use]
    pub const fn new(frame: u64, elapsed: Duration) -> Self {
        Self { elapsed, frame }
    }

    /// The next frame, `step` later.
    #[must_use]
    pub fn advance(self, step: Duration) -> Self {
        Self {
            frame: self.frame.saturating_add(1),
            elapsed: self.elapsed.saturating_add(step),
        }
    }

    /// The reading a document sees when it binds to [`SECONDS`].
    #[must_use]
    pub fn seconds(self) -> f64 {
        self.elapsed.as_secs_f64()
    }
}

/// Everything that is the same for every node of one frame, carried as one
/// structure. A new thing to hand down then does not widen every signature
/// on the way.
///
/// The application's values are reached only through this, which is what stops a
/// widget being written that quietly misses the host's own endpoints.
///
/// The document and the reader are held apart because they do not live the
/// same length of time. A host compiles once and answers afresh every
/// frame. What it draws must not be tied to the reader that frame borrowed.
#[derive(Clone, Copy, fieldwork::Fieldwork)]
#[fieldwork(opt_in, with)]
pub struct Ctx<'a: 'r, 'r> {
    /// The compiled document being walked.
    pub ui: &'a CompiledUi,
    /// The skin the layout pass consults.
    pub skin: &'a SkinDoc,
    /// This host's reading of time for the frame being drawn.
    pub clock: Clock,
    /// The extensions the application registered, which is what a `Custom`
    /// control resolves its kind against. Nothing registered is the ordinary
    /// case: a document that names a kind is refused while it compiles unless
    /// the same set was declared to `UiConfig`.
    #[field(with, option_set_some, vis = "pub")]
    pub kinds: Option<&'a CustomKinds>,
    #[cfg(any(feature = "iced", feature = "masonry"))]
    #[field(with, option_set_some, vis = "pub")]
    pub(crate) presentation: Option<&'r crate::render::presentation::Presentation>,
    pub(crate) view: &'r ViewState,
    reads: &'r dyn Reads,
    #[field(with, vis = "pub")]
    viewport: Option<Rect>,
    #[field(with, option_set_some, vis = "pub")]
    pub context: Option<&'r crate::render::OpenContext>,
    #[field(with, vis = "pub")]
    os_drop_zone: Option<&'a str>,
}

impl<'a, 'r> Ctx<'a, 'r> {
    pub(crate) fn art_at(self, path: &str, occurrence: usize) -> Option<ArtFrame> {
        let controls = self.ui.art.controls.get(path)?;
        let control = controls.get(occurrence)?.as_ref()?;
        Some(self.art_frame(control, (controls.len() > 1).then_some(occurrence)))
    }

    fn art_frame(self, control: &Arc<ControlArt>, occurrence: Option<usize>) -> ArtFrame {
        let value = control.read.as_ref().and_then(|binding| self.read(binding));
        let active = match value {
            Some(ReadValue::Bool(true)) if !control.keyed => Some(0),
            Some(ReadValue::Text(key)) => control.index_of(key),
            _ => None,
        };
        ArtFrame {
            library: Arc::clone(&self.ui.art),
            occurrence,
            control: Arc::clone(control),
            active,
            disabled: self.flag(control.disabled.as_ref()),
            seconds: if self.ui.art.animates() {
                self.clock.seconds()
            } else {
                0.0
            },
        }
    }

    /// Reads one illustrated control if its path is unambiguous.
    #[must_use]
    pub fn control_art(self, path: &str) -> Option<ArtFrame> {
        Some(self.art_frame(self.ui.control_art(path)?, None))
    }

    #[must_use]
    pub const fn new(
        ui: &'a CompiledUi,
        reads: &'r dyn Reads,
        view: &'r ViewState,
        skin: &'a SkinDoc,
        clock: Clock,
    ) -> Self {
        Self {
            ui,
            skin,
            clock,
            view,
            reads,
            #[cfg(any(feature = "iced", feature = "masonry"))]
            presentation: None,
            kinds: None,
            viewport: None,
            os_drop_zone: None,
            context: None,
        }
    }

    /// Resolves a colour source for this frame.
    #[must_use]
    pub fn color_role(self, color: Option<&ColorSpec>) -> Option<ColorRole> {
        match color? {
            ColorSpec::Role(role) => Some(*role),
            ColorSpec::FromRead { read, base } => Some(match self.read(read) {
                Some(ReadValue::Color(role)) => role,
                _ => *base,
            }),
        }
    }

    /// Every declaring context zone in this viewport, unscrolled.
    #[cfg(any(feature = "iced", feature = "masonry"))]
    #[must_use]
    pub fn context_zones(self, viewport: Rect) -> Vec<crate::render::ContextZoneHit> {
        self.context_zones_scrolled(viewport, |_| 0.0)
    }

    /// Every declaring context zone after `offset` moves each scroll path.
    #[cfg(any(feature = "iced", feature = "masonry"))]
    #[must_use]
    pub(crate) fn context_zones_scrolled(
        self,
        viewport: Rect,
        mut offset: impl FnMut(&str) -> f32,
    ) -> Vec<crate::render::ContextZoneHit> {
        crate::render::context::collect(self, viewport, &mut offset, true)
    }

    /// The deepest declaring zone under `at`. A nested child wins on equal area.
    #[cfg(any(feature = "iced", feature = "masonry"))]
    #[must_use]
    pub fn context_zone_at(self, viewport: Rect, at: Pt) -> Option<crate::render::ContextZoneHit> {
        self.context_zones(viewport)
            .into_iter()
            .rfind(|hit| crate::render::context::hit_at(hit, at))
    }

    /// The zone an expansion key names, when it still stands in this viewport.
    #[cfg(any(feature = "iced", feature = "masonry"))]
    #[must_use]
    pub fn context_zone_of(
        self,
        viewport: Rect,
        key: &str,
    ) -> Option<crate::render::ContextZoneHit> {
        self.context_zones(viewport)
            .into_iter()
            .rfind(|hit| hit.key == key)
    }

    /// The instance of the module that takes drops and contains `at`.
    ///
    /// A module that is laid out here but does not take drops is skipped, so a
    /// point over ordinary content names nothing. The near and far edges of the
    /// box both count.
    #[must_use]
    pub fn drop_zone_at(self, viewport: Rect, at: Pt) -> Option<&'a str> {
        self.modules_at(viewport)
            .into_iter()
            .find(|(name, rect)| {
                rect.x <= at.x
                    && at.x <= rect.x + rect.w
                    && rect.y <= at.y
                    && at.y <= rect.y + rect.h
                    && takes_drops(&self.ui.root, self.ui, name)
            })
            .map(|(name, _)| name)
    }

    /// The endpoint a binding reads from, or nothing when it only writes.
    ///
    /// A name outlives the frame that found it. A value does not. This is what
    /// a control keeps when it means to ask the same question again on a later
    /// frame without holding on to this one.
    #[must_use]
    pub fn endpoint(self, read: Option<&Binding>) -> Option<&'a str> {
        read.filter(|binding| {
            !matches!(
                binding.kind,
                BindingKind::Command | BindingKind::View { .. } | BindingKind::Page { .. }
            )
        })
        .map(|binding| self.ui.resolve(binding.key))
    }

    /// Whether a binding reads true. An absent binding, or one that reads
    /// anything but a true flag, is false.
    #[must_use]
    pub fn flag(self, binding: Option<&Binding>) -> bool {
        matches!(
            binding.and_then(|binding| self.read(binding)),
            Some(ReadValue::Bool(true))
        )
    }

    #[cfg(any(feature = "iced", feature = "masonry"))]
    pub(crate) fn flow_rooms(
        self,
        node: &ExpandedNode,
        room: Rect,
    ) -> Option<Vec<(&ExpandedNode, Rect)>> {
        let (group, children) = super::facade::flow(node, FrameCorners::EMPTY, self);
        let measured = group.measure.map(|a| extent(a, room));
        let (axis, x, y) = (group.axis, group.padding_x, group.padding_y);
        if measured.is_some_and(|n| n <= 0.0) {
            return None;
        }
        let (mut output, mut cells) = (Vec::new(), Vec::new());
        let (mut sizes, mut items) = (Vec::new(), Vec::new());
        for child in children {
            if is_hidden(child, &self)
                || measured.is_some_and(|n| !super::facade::band_of(child).stands(n))
            {
                continue;
            }
            if floats(child) {
                output.push((child, room));
            } else {
                let size = compute_size(child, self.skin, &self);
                let (min, max) = super::facade::main_bounds(child, axis, self.skin, &self);
                items.push(Item::new(solve::declared(size), min, max));
                sizes.push(size);
                cells.push(child);
            }
        }
        let layout = solve::resolve(
            Input {
                limits: &Limits::new(Size::ZERO, Size::new(room.w, room.h)),
                axis,
                align_items: Alignment::Start,
                width: Length::Fill,
                height: Length::Fill,
                items,
                padding: Padding {
                    left: x,
                    right: x,
                    top: y,
                    bottom: y,
                },
                spacing: group.gap,
            },
            &mut Boxes(&sizes),
        );
        for (node, item) in cells.into_iter().zip(layout.items) {
            output.push((
                node,
                Rect {
                    x: room.x + item.offset.x,
                    y: room.y + item.offset.y,
                    w: item.size.width,
                    h: item.size.height,
                },
            ));
        }
        Some(output)
    }

    /// The value at one endpoint, with the host's own answered before the
    /// application is asked.
    #[must_use]
    pub fn get(self, endpoint: &str) -> Option<ReadValue<'r>> {
        if endpoint == SECONDS {
            return Some(ReadValue::Scalar(self.clock.seconds()));
        }
        let (id, scope) = crate::render::Scope::split(endpoint);
        if id == crate::registry::consts::MODULE_PLACED {
            return Some(ReadValue::Bool(scope.get("instance").is_some_and(
                |instance| {
                    self.viewport.is_some_and(|viewport| {
                        self.modules_at(viewport)
                            .iter()
                            .any(|(name, _)| *name == instance)
                    })
                },
            )));
        }
        self.reads.get(endpoint)
    }

    /// The words of a hover title for this frame. An empty read shows none.
    #[must_use]
    pub fn hint(self, hint: Option<&HintSpec>) -> Option<&'r str>
    where
        'a: 'r,
    {
        match hint? {
            HintSpec::Text(text) => Some(self.ui.resolve(*text)),
            HintSpec::Read(binding) => match self.read(binding) {
                Some(ReadValue::Text(text)) => Some(text).filter(|text| !text.is_empty()),
                _ => None,
            },
        }
    }

    /// Solves the layout's module boxes using the same weighted solver as the hosts.
    /// User-hidden modules and branches outside their size band are absent.
    /// This is a read of this frame, never a second visibility state.
    #[must_use]
    pub fn modules_at(self, viewport: Rect) -> Vec<(&'a str, Rect)> {
        let mut modules = Vec::new();
        if viewport.w > 0.0 && viewport.h > 0.0 && viewport.w.is_finite() && viewport.h.is_finite()
        {
            modules = self
                .visible_modules(&self.ui.root, viewport)
                .unwrap_or_default();
        }
        modules
            .into_iter()
            .filter_map(|(node, rect)| match node {
                CompiledNode::Module { instance, .. } => Some((self.ui.resolve(*instance), rect)),
                _ => None,
            })
            .collect()
    }

    /// Module instance highlighted by an active OS file drag, if any.
    #[must_use]
    pub const fn os_drop_zone(self) -> Option<&'a str> {
        self.os_drop_zone
    }

    /// The point one binding answers with, or nothing when there is no
    /// binding, no answer, or an answer that is not a point.
    #[must_use]
    pub fn point(self, binding: Option<&Binding>) -> Option<Pt> {
        match self.read(binding?)? {
            ReadValue::Point(at) if at.x.is_finite() && at.y.is_finite() => Some(at),
            _ => None,
        }
    }

    /// What one binding reads to. A command binding writes and never reads, so
    /// it has no value on this side.
    #[must_use]
    pub fn read(self, binding: &Binding) -> Option<ReadValue<'r>> {
        match binding.kind {
            BindingKind::Command => None,
            BindingKind::Selects {
                ref keys,
                invert,
                ref read,
            } => {
                let named = match self.read(read) {
                    Some(ReadValue::Text(read)) => {
                        keys.iter().any(|key| self.ui.resolve(*key) == read)
                    }
                    _ => false,
                };
                Some(ReadValue::Bool(named != invert))
            }
            BindingKind::View { invert, .. } => Some(ReadValue::Bool(
                self.view.flag(self.ui.resolve(binding.key)) != invert,
            )),
            BindingKind::Page { name: Some(name) } => Some(ReadValue::Bool(
                self.ui
                    .views()
                    .standing(self.view, self.ui.resolve(binding.key))
                    == Some(self.ui.resolve(name)),
            )),
            BindingKind::Page { name: None } => self
                .ui
                .views()
                .standing(self.view, self.ui.resolve(binding.key))
                .map(ReadValue::Text),
            _ => self.get(self.ui.resolve(binding.key)),
        }
    }

    /// The scope argument a binding carries after its endpoint id.
    #[must_use]
    pub fn scope(self, read: Option<&Binding>) -> &'a str {
        read.map_or("", |binding| {
            let key = self.ui.resolve(binding.key);
            let id_len = self.ui.resolve(binding.id).len();
            key.get(id_len..).unwrap_or("")
        })
    }

    #[cfg(any(feature = "iced", feature = "masonry"))]
    pub(crate) fn stage_room(self) -> Rect {
        let (w, h) = self.ui.viewport.map_or((0.0, 0.0), |v| v.design_size);
        self.viewport.unwrap_or(Rect {
            w,
            h,
            x: 0.0,
            y: 0.0,
        })
    }

    pub(crate) fn visible_modules(
        self,
        node: &CompiledNode,
        room: Rect,
    ) -> Option<Vec<(&CompiledNode, Rect)>> {
        let mut modules = Vec::new();
        walk(node, room, self.with_viewport(None), &mut modules)?;
        Some(modules)
    }

    /// The zoom a waveform is drawn at, or the default when nothing answers.
    #[must_use]
    pub fn wave_zoom(self, zoom: Option<&Binding>) -> crate::render::Zoom {
        zoom.and_then(|binding| self.read(binding))
            .and_then(|value| match value {
                ReadValue::Scalar(value) => Some(AsPrimitive::<f32>::as_(value)),
                _ => None,
            })
            .map_or_else(
                || crate::render::Zoom::from(DEFAULT_ZOOM),
                crate::render::Zoom::from,
            )
    }
}

impl Snapshot for Ctx<'_, '_> {
    fn hidden(&self, block: &BlockSpec) -> bool {
        self.flag(Some(&block.hidden))
    }

    fn measure(&self, measure: &Binding) -> Option<f32> {
        let Some(ReadValue::Scalar(value)) = self.read(measure) else {
            return None;
        };
        let value: f32 = value.as_();
        value.is_finite().then_some(value)
    }
}

impl Reads for Ctx<'_, '_> {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        Self::get(*self, endpoint)
    }

    fn scroll(&self, path: &str) -> Option<&ScrollSnap> {
        self.reads.scroll(path)
    }
}

fn takes_drops(node: &CompiledNode, ui: &CompiledUi, name: &str) -> bool {
    match node {
        CompiledNode::Module {
            instance,
            drop: takes,
            ..
        } => *takes && ui.resolve(*instance) == name,
        CompiledNode::Optional { child, .. } => takes_drops(child, ui, name),
        CompiledNode::Adaptive { base, steps, .. } => {
            takes_drops(base, ui, name) || steps.iter().any(|(_, step)| takes_drops(step, ui, name))
        }
        CompiledNode::Split { children, .. } => children
            .iter()
            .any(|cell| takes_drops(&cell.node, ui, name)),
    }
}

pub(crate) fn extent(axis: MeasureAxis, rect: Rect) -> f32 {
    match axis {
        MeasureAxis::Width => rect.w,
        MeasureAxis::Height => rect.h,
    }
}

fn walk<'n>(
    node: &'n CompiledNode,
    rect: Rect,
    ctx: Ctx<'_, '_>,
    out: &mut Vec<(&'n CompiledNode, Rect)>,
) -> Option<()> {
    if is_hidden(node, &ctx) {
        return Some(());
    }
    match node {
        CompiledNode::Optional { child, .. } => walk(child, rect, ctx, out)?,
        CompiledNode::Module { .. } => out.push((node, rect)),
        CompiledNode::Adaptive {
            axis, base, steps, ..
        } => {
            if extent(*axis, rect) <= 0.0 {
                return None;
            }
            out.push((node, rect));
            let branch = steps
                .iter()
                .rev()
                .find(|(from, _)| extent(*axis, rect) >= *from)
                .map_or_else(|| base.as_ref(), |(_, node)| node);
            walk(branch, rect, ctx, out)?;
        }
        CompiledNode::Split {
            axis,
            measure,
            children,
            ..
        } => {
            let cells: Vec<_> = children
                .iter()
                .filter(|cell| {
                    !is_hidden(&cell.node, &ctx)
                        && measure.is_none_or(|axis| {
                            Band::new(cell.from, cell.until).stands(extent(axis, rect))
                        })
                })
                .collect();
            if rect.w <= 0.0 || rect.h <= 0.0 {
                if measure.is_some() {
                    return None;
                }
                for cell in cells {
                    walk(&cell.node, rect, ctx, out)?;
                }
                return Some(());
            }
            let sizes: Vec<_> = cells
                .iter()
                .map(|cell| compiled_node_size_with_hidden(&cell.node, ctx.skin, &ctx))
                .collect();
            let limits = Limits::new(Size::ZERO, Size::new(rect.w, rect.h));
            let distribution = solve::resolve(
                Input {
                    limits: &limits,
                    align_items: Alignment::Start,
                    axis: *axis,
                    height: Length::Fill,
                    width: Length::Fill,
                    padding: Padding::default(),
                    items: cells
                        .iter()
                        .zip(&sizes)
                        .map(|(cell, size)| Item::weighted(solve::cell(*axis, *size), cell.weight))
                        .collect(),
                    spacing: 0.0,
                },
                &mut Boxes(&sizes),
            );
            for (cell, item) in cells.iter().zip(distribution.items) {
                let bounds = Rect {
                    x: rect.x + item.offset.x,
                    y: rect.y + item.offset.y,
                    w: item.size.width,
                    h: item.size.height,
                };
                if bounds.w > 0.0 && bounds.h > 0.0 {
                    walk(&cell.node, bounds, ctx, out)?;
                }
            }
        }
    }
    Some(())
}

struct Boxes<'a>(&'a [crate::size::SizeSpec]);

impl Measure for Boxes<'_> {
    fn measure(&mut self, index: usize, limits: &Limits) -> Size {
        let size = self.0[index];
        let declared = solve::declared(size);
        limits.resolve(
            declared.width,
            declared.height,
            Size::new(size.w.min(), size.h.min()),
        )
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{Clock, Ctx};
    use crate::{
        builtin,
        compile::compile,
        draw::{Pt, Rect},
        registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
        render::Reads,
        source::{MemResolver, UiConfig},
        view,
    };

    struct Silent;

    impl Reads for Silent {
        fn get(&self, _endpoint: &str) -> Option<crate::render::ReadValue<'_>> {
            None
        }
    }

    fn zones() -> crate::compile::CompiledUi {
        let mut registry = MapEndpoints::default();
        registry.insert(
            EndpointCategory::Command,
            "demo.load",
            EndpointDesc::new(ValueKind::Record),
        );
        let mut resolver = MemResolver::default();
        resolver.insert(
            "fixture.klayout.ron",
            r#"(schema: "kithara.layout", version: 1, id: "fixture",
                root: Split(axis: Horizontal, children: [
                    (node: Module(instance: "library", source: "library.kmodule.ron",
                        size: (w: Fixed(200.0), h: Fill))),
                    (node: Module(instance: "deck", source: "deck.kmodule.ron",
                        size: (w: Fill, h: Fill))),
                ]))"#,
        );
        resolver.insert(
            "library.kmodule.ron",
            r#"(schema: "kithara.module", version: 1, id: "library", chrome: Plain,
                root: Column(gap: 0.0, pad: 0.0, size: (w: Fill, h: Fill), children: [
                    Text(id: "name", style: MicroLabel, label: "LIBRARY", size: (w: Fill, h: Fill)),
                ]))"#,
        );
        resolver.insert(
            "deck.kmodule.ron",
            r#"(schema: "kithara.module", version: 1, id: "deck", chrome: Plain,
                drop: Some((write: Command(id: "demo.load"))),
                root: Column(gap: 0.0, pad: 0.0, size: (w: Fill, h: Fill), children: [
                    Text(id: "name", style: MicroLabel, label: "DECK", size: (w: Fill, h: Fill)),
                ]))"#,
        );
        compile(
            "fixture.klayout.ron",
            &resolver,
            &registry,
            builtin::skin_doc(),
            builtin::text_doc(),
            &UiConfig::default(),
            &view::EMPTY,
        )
        .unwrap_or_else(|error| panic!("the drop zones must compile: {error}"))
    }

    fn center(rect: Rect) -> Pt {
        Pt {
            x: rect.x + rect.w * 0.5,
            y: rect.y + rect.h * 0.5,
        }
    }

    #[kithara::test]
    fn drop_zone_at_names_only_the_module_that_takes_drops() {
        let ui = zones();
        let ctx = Ctx::new(
            &ui,
            &Silent,
            &view::EMPTY,
            builtin::skin_doc(),
            Clock::default(),
        );
        let viewport = Rect {
            x: 0.0,
            y: 0.0,
            w: 640.0,
            h: 480.0,
        };
        let placed = ctx.modules_at(viewport);
        let library = placed
            .iter()
            .find(|(name, _)| *name == "library")
            .map(|(_, rect)| *rect)
            .expect("library must be laid out");
        let deck = placed
            .iter()
            .find(|(name, _)| *name == "deck")
            .map(|(_, rect)| *rect)
            .expect("deck must be laid out");
        assert!(library.w > 0.0 && deck.w > 0.0);

        assert_eq!(ctx.drop_zone_at(viewport, center(deck)), Some("deck"));
        assert_eq!(ctx.drop_zone_at(viewport, center(library)), None);
        assert_eq!(
            ctx.drop_zone_at(
                viewport,
                Pt {
                    x: deck.x,
                    y: deck.y,
                }
            ),
            Some("deck")
        );
        assert_eq!(
            ctx.drop_zone_at(
                viewport,
                Pt {
                    x: deck.x + deck.w,
                    y: deck.y + deck.h,
                }
            ),
            Some("deck")
        );
        assert_eq!(ctx.drop_zone_at(viewport, Pt { x: -1.0, y: -1.0 }), None);
        assert_eq!(
            ctx.drop_zone_at(
                Rect {
                    x: 0.0,
                    y: 0.0,
                    w: 0.0,
                    h: 0.0,
                },
                center(deck)
            ),
            None
        );
    }
}
