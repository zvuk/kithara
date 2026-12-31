use std::collections::BTreeMap;

#[cfg(feature = "render")]
use {
    crate::{
        doc::artwork::{ArtLibrary, ControlArt},
        draw::{DrawBuffers, PoolStats},
        ids::control_route,
        module::ControlNode,
    },
    kithara_platform::sync::Arc,
};

use crate::{
    doc::resources::Resources,
    error::UiDocError,
    expand::{
        Binding, BlockSpec, Budget, ControlSite, ExpandedInclude, ExpandedNode, Expander,
        Unprompted, drop_path, header_path, intern_binding, motion_of, scoped_state,
        substitute_binding, substitute_map,
    },
    ids::{InstanceId, InternId, Interner, SourceUri, StrArena},
    layout::{Axis, FrameCorners, FrameSides, LayoutNode, SplitChild, Viewport, parse_layout},
    module::{Behavior, ChromeStyle, MeasureAxis},
    registry::{BuiltinEndpoints, EndpointRegistry},
    resolve::load_module_graph,
    room,
    size::{
        BlockNode, Cell, Cells, SizeSpec, Snapshot, at_least, axis_min, combine_horizontal,
        combine_vertical, compute_size, consts::DEFAULTS, has_blocks, min_size, with_module_chrome,
    },
    skin::SkinDoc,
    source::{SourceResolver, UiConfig},
    text::TextDoc,
    validate::{self, Gesture, NodePath},
    view::{Census, Tabs as ViewTabs, ViewState, ViewWrites, WriteAt},
};

#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct CompiledUi {
    pub root: CompiledNode,
    pub viewport: Option<Viewport>,
    pub size: SizeSpec,
    /// The room the whole tree needs, which is the smallest window it draws in.
    pub min: SizeSpec,
    /// The layout asked to be framed by its own resize edges.
    pub resize_edges: bool,
    /// Somewhere in this document an object is placed by an endpoint, so
    /// re-reading the endpoints can move something a host already mounted.
    pub driven: bool,
    /// This document changes over time with no other input. An object is posed
    /// by an endpoint, or a binding reads the host clock.
    ///
    /// A host that stops redrawing animates this only on unrelated wakes, such
    /// as mouse movement, and freezes once input stops.
    pub animates: bool,
    /// Where each press of this screen writes the screen's own state.
    ///
    /// The host handles these itself. Documents turning their own state list it
    /// here, and applications need not declare anything for it.
    views: ViewWrites,
    pub(crate) interactions: BTreeMap<String, Behavior>,
    arena: StrArena,
    includes: Vec<IncludedModule>,
    #[cfg(feature = "render")]
    pub(crate) draw_buffers: DrawBuffers,
    #[cfg(feature = "render")]
    pub(crate) art: Arc<ArtLibrary>,
}

impl CompiledUi {
    #[cfg(feature = "render")]
    /// The admitted images and names if the path identifies one control.
    #[must_use]
    pub fn control_art(&self, path: &str) -> Option<&Arc<ControlArt>> {
        match self.art.controls.get(path)?.as_slice() {
            [Some(control)] => Some(control),
            _ => None,
        }
    }

    /// Plain choices share the popover engine for keyboard navigation.
    #[cfg(feature = "render")]
    pub(crate) fn delegates_input(&self, path: InternId) -> bool {
        matches!(
            self.interactions.get(self.route(path)),
            Some(Behavior::Curved(..) | Behavior::Press { choice: false, .. })
        )
    }

    /// Current allocation-reuse counters for this compiled document.
    #[cfg(feature = "render")]
    #[must_use]
    pub fn draw_pool_stats(&self) -> PoolStats {
        self.draw_buffers.stats()
    }

    #[cfg(feature = "render")]
    pub(crate) fn includes_module(
        &self,
        owner: InternId,
        address: &Address<'_>,
        module: &str,
    ) -> bool {
        self.includes
            .iter()
            .filter(|include| include.owner == owner && address.names(&include.address))
            .any(|include| self.resolve(include.module) == module)
    }

    /// Refuses a screen missing any of `required`, the writes every screen must declare.
    ///
    /// # Errors
    /// Returns [`UiDocError::MissingWrites`] listing every required write no
    /// control on the screen declares, in the order asked.
    pub fn require_writes(&self, required: &[&str], origin: &SourceUri) -> Result<(), UiDocError> {
        let missing: Vec<String> = required
            .iter()
            .filter(|key| !self.views.declares(key))
            .map(|key| (*key).to_owned())
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(UiDocError::MissingWrites {
            origin: origin.clone(),
            writes: missing,
        })
    }

    delegate::delegate! {
        to self.arena {
            #[must_use]
            pub fn resolve(&self, id: InternId) -> &str;
            #[cfg(feature = "render")]
            pub(crate) fn route(&self, id: InternId) -> &str;
        }
    }

    #[must_use]
    pub const fn views(&self) -> &ViewWrites {
        &self.views
    }
}

#[derive(Clone, Debug, PartialEq)]
struct IncludedModule {
    address: Box<[usize]>,
    module: InternId,
    owner: InternId,
}

/// Where one node sits under the document root.
///
/// Walks borrow their parent instead of owning a path. Only leaves checking for
/// an engine read this address, and nothing outlives the mount.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Address<'a> {
    Root,
    Child { parent: &'a Self, index: usize },
}

impl Address<'_> {
    pub(crate) const fn child(&self, index: usize) -> Address<'_> {
        Address::Child {
            index,
            parent: self,
        }
    }

    fn names(&self, path: &[usize]) -> bool {
        let mut node = self;
        let mut rest = path;
        while let Self::Child { parent, index } = node {
            let Some((last, head)) = rest.split_last() else {
                return false;
            };
            if last != index {
                return false;
            }
            node = parent;
            rest = head;
        }
        rest.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum CompiledNode {
    Split {
        axis: Axis,
        measure: Option<MeasureAxis>,
        children: Vec<SplitCell>,
        size: Option<SizeSpec>,
        /// What its cells compose to, which is the box it shows its parent
        /// while it declares none of its own.
        composed: SizeSpec,
        blocks: bool,
    },
    Optional {
        block: BlockSpec,
        child: Box<Self>,
    },
    /// Lays out the branch that fits the room it is given.
    Adaptive {
        axis: MeasureAxis,
        size: SizeSpec,
        base: Box<Self>,
        steps: Vec<(f32, Self)>,
    },
    Module {
        instance: InternId,
        module: InternId,
        title: Option<InternId>,
        chip: Option<InternId>,
        assign: Vec<InternId>,
        chrome: ChromeStyle,
        frame: FrameSides,
        corners: bool,
        /// The window corners this module stands at, filled in once the whole
        /// layout is built.
        round: FrameCorners,
        footer: Option<Binding>,
        drop: bool,
        collapsed: InternId,
        root: Box<ExpandedNode>,
        size: SizeSpec,
        blocks: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct SplitCell {
    pub node: CompiledNode,
    pub until: Option<f32>,
    pub from: f32,
    pub weight: f32,
}

impl CompiledNode {
    pub(crate) const fn blocks(&self) -> bool {
        match self {
            Self::Split { blocks, .. } | Self::Module { blocks, .. } => *blocks,
            Self::Optional { .. } => true,
            Self::Adaptive { .. } => false,
        }
    }
}

impl BlockNode for CompiledNode {
    fn block(&self) -> Option<&BlockSpec> {
        match self {
            Self::Optional { block, .. } => Some(block),
            _ => None,
        }
    }
}

/// Compiles a layout and its module graph, adding built-in endpoints to the host registry.
///
/// # Errors
/// Returns [`UiDocError`] when loading, parsing, expansion, or fill validation fails.
pub fn compile(
    entry: &str,
    resolver: &dyn SourceResolver,
    endpoints: &dyn EndpointRegistry,
    skin: &SkinDoc,
    text: &TextDoc,
    config: &UiConfig,
    view: &ViewState,
) -> Result<CompiledUi, UiDocError> {
    validate::check_fill_set(resolver)?;
    let endpoints = &BuiltinEndpoints::new(endpoints);
    let loaded = resolver.load(None, entry)?;
    let bytes = loaded.text.len();
    if bytes > config.limits.max_bytes {
        return Err(UiDocError::TooLarge {
            bytes,
            origin: loaded.uri,
            max: config.limits.max_bytes,
        });
    }
    let document = parse_layout(&loaded.text, &loaded.uri)?;
    validate::check_layout_instances(&document, &loaded.uri)?;
    let mut budget = Budget::new(config.limits.max_nodes);
    let mut interner = Interner::new(config.max_arena_bytes);
    let mut interactions = BTreeMap::new();
    let mut includes = Vec::new();
    let mut resources = Resources::default();
    let mut states = Census::default();
    let mut root = Compiler {
        resolver,
        endpoints,
        skin,
        text,
        config,
        view,
        budget: &mut budget,
        interner: &mut interner,
        interactions: &mut interactions,
        includes: &mut includes,
        resources: &mut resources,
        states: &mut states,
    }
    .build(&document.root, &loaded.uri)?;
    validate::check_placements(&root, &interner, &loaded.uri)?;
    round_corners(&mut root, FrameCorners::ALL);
    let size = compiled_node_size(&root);
    let min = compiled_min(&root, skin);
    let unprompted = motion_of_layout(&root);
    let driven = unprompted.driven;
    let animates = driven || unprompted.continuous || interner.reads_clock();
    let animates = resources.finish_art() || animates;
    let views = states.finish()?;
    let arena = interner.finish();
    Ok(CompiledUi {
        root,
        size,
        min,
        animates,
        driven,
        interactions,
        includes,
        arena,
        views,
        resize_edges: document.resize_edges,
        viewport: document.viewport,
        #[cfg(feature = "render")]
        draw_buffers: config.draw_buffers.clone(),
        #[cfg(feature = "render")]
        art: Arc::new(resources.art),
    })
}

/// Hands every module the window corners it stands at.
///
/// The layout root is the window and owns all four corners. Splits keep
/// cross-axis corners for every cell and give along-axis corners to end cells.
/// Full-box branches inherit their parent's corners. Module frame radii round
/// only these corners, rounding the window instead of inner boxes.
///
/// The end of a split is where the document puts it. A cell the host hides at
/// runtime does not move the corner to its neighbour.
fn round_corners(node: &mut CompiledNode, corners: FrameCorners) {
    match node {
        CompiledNode::Module { round, .. } => *round = corners,
        CompiledNode::Optional { child, .. } => round_corners(child, corners),
        CompiledNode::Adaptive { base, steps, .. } => {
            round_corners(base, corners);
            for (_, step) in steps {
                round_corners(step, corners);
            }
        }
        CompiledNode::Split { axis, children, .. } => {
            let axis = *axis;
            let last = children.len().saturating_sub(1);
            for (index, cell) in children.iter_mut().enumerate() {
                round_corners(&mut cell.node, cell_corners(axis, corners, index, last));
            }
        }
    }
}

const fn cell_corners(
    axis: Axis,
    corners: FrameCorners,
    index: usize,
    last: usize,
) -> FrameCorners {
    let (start, end) = match axis {
        Axis::Horizontal => (corners.left(), corners.right()),
        Axis::Vertical => (corners.top(), corners.bottom()),
    };
    match (index == 0, index == last) {
        (true, true) => corners,
        (true, false) => start,
        (false, true) => end,
        (false, false) => FrameCorners::EMPTY,
    }
}

#[derive(Clone, Copy)]
struct ModuleAt<'a> {
    with: &'a BTreeMap<String, String>,
    instance: &'a InstanceId,
    source: &'a str,
    frame: FrameSides,
    size: Option<SizeSpec>,
    corners: bool,
}

struct Compiler<'a> {
    budget: &'a mut Budget,
    states: &'a mut Census,
    interner: &'a mut Interner,
    resources: &'a mut Resources,
    skin: &'a SkinDoc,
    text: &'a TextDoc,
    config: &'a UiConfig,
    interactions: &'a mut BTreeMap<String, Behavior>,
    includes: &'a mut Vec<IncludedModule>,
    view: &'a ViewState,
    endpoints: &'a dyn EndpointRegistry,
    resolver: &'a dyn SourceResolver,
}

impl Compiler<'_> {
    /// Names each state at its declaration scope: document root if no module
    /// owns it, or screen scope if the layout owns all instances.
    /// Only the active screen page is compiled.
    fn build(
        &mut self,
        node: &LayoutNode,
        layout_uri: &SourceUri,
    ) -> Result<CompiledNode, UiDocError> {
        self.budget.charge(layout_uri)?;
        match node {
            LayoutNode::Split {
                axis,
                measure,
                size,
                children,
            } => self.build_split(*axis, *measure, *size, children, layout_uri),
            LayoutNode::Optional { id, hidden, node } => {
                let hidden = substitute_binding(&BTreeMap::new(), layout_uri, hidden, &id.0, "")?;
                validate::check_layout_block(&hidden, &id.0, layout_uri, self.endpoints)?;
                self.states.note_read(&id.0, &hidden, layout_uri);
                let child = self.build(node, layout_uri)?;
                Ok(CompiledNode::Optional {
                    block: BlockSpec {
                        path: self.interner.intern(&id.0, layout_uri)?,
                        hidden: intern_binding(self.interner, &hidden, layout_uri)?,
                    },
                    child: Box::new(child),
                })
            }
            LayoutNode::Adaptive {
                id,
                measure,
                size,
                base,
                steps,
            } => {
                validate::check_layout_measure(id, *measure, *size, layout_uri)?;
                let base = self.build(base, layout_uri)?;
                let steps: Vec<_> = steps
                    .iter()
                    .map(|step| Ok((step.from, self.build(&step.node, layout_uri)?)))
                    .collect::<Result<_, UiDocError>>()?;
                room::check_layout_steps(id, *measure, &steps, self.skin, layout_uri)?;
                room::check_box(
                    Some(*size),
                    compiled_min(&base, self.skin),
                    &NodePath::default().push(format!("Adaptive({id})")),
                    layout_uri,
                )?;
                Ok(CompiledNode::Adaptive {
                    steps,
                    axis: *measure,
                    size: *size,
                    base: Box::new(base),
                })
            }
            LayoutNode::Module {
                instance,
                source,
                with,
                size,
                frame,
                corners,
            } => self.build_module(
                ModuleAt {
                    instance,
                    source,
                    with,
                    size: *size,
                    frame: *frame,
                    corners: *corners,
                },
                layout_uri,
            ),
            LayoutNode::Tabs {
                state,
                initial,
                pages,
            } => {
                let path = NodePath::default().push(format!("Tabs({state})")).render();
                let state = scoped_state("", &state.0);
                let standing = self.view.page(&state).unwrap_or(initial);
                let node = pages.get(standing).ok_or_else(|| UiDocError::UnknownPage {
                    origin: layout_uri.clone(),
                    id: state.clone(),
                    page: standing.to_owned(),
                    path: path.clone(),
                })?;
                self.states.note_pages(ViewTabs {
                    initial,
                    origin: layout_uri,
                    pages: pages.keys().cloned().collect(),
                    path: &path,
                    shown: Some(standing),
                    state: &state,
                });
                self.build(node, layout_uri)
            }
        }
    }

    fn build_module(
        &mut self,
        at: ModuleAt<'_>,
        layout_uri: &SourceUri,
    ) -> Result<CompiledNode, UiDocError> {
        let instance = &at.instance.0;
        let args = substitute_map(&BTreeMap::new(), layout_uri, at.with, instance)?;
        let (module_uri, set) = load_module_graph(
            self.resolver,
            Some(layout_uri),
            at.source,
            &self.config.limits,
        )?;
        let endpoints = self.endpoints;
        let kinds = &self.config.custom_kinds;
        let states = &mut *self.states;
        let mut visitor = |site: ControlSite<'_>, origin: &SourceUri| {
            validate::check_controls(site, origin, endpoints, kinds)?;
            #[cfg(feature = "render")]
            {
                validate::check_artworks(site, origin, &self.skin.artworks)?;
                let occurrence = self.resources.art.check(
                    site,
                    origin,
                    self.skin,
                    self.resolver,
                    self.config,
                )?;
                if let Some(index) = occurrence
                    && !matches!(site.control, ControlNode::Knob { .. })
                {
                    states.note_site(site, instance, origin, &control_route(site.path, index))?;
                    return Ok(Some(index));
                }
            }
            states.note_site(site, instance, origin, site.path)?;
            Ok(None)
        };
        let document = set.def(&module_uri)?;
        validate::check_module_bindings(document, &module_uri, self.endpoints)?;
        let mut expander = Expander::new(
            self.config.limits.max_depth,
            self.budget,
            self.interner,
            self.endpoints,
            &mut self.resources.shaders,
            self.text,
            &mut visitor,
        );
        expander.interactions = std::mem::take(self.interactions);
        let mut expanded = expander.expand_module(&set, &module_uri, &args, instance)?;
        *self.interactions = expander.interactions;
        let header = document
            .collapse
            .as_ref()
            .map(|binding| (header_path(instance), binding, Gesture::Press));
        if expanded.chrome == ChromeStyle::Full && header.is_none() {
            self.states
                .note_unbound(header_path(instance), Gesture::Press, &module_uri);
        }
        let zone = document
            .drop
            .as_ref()
            .map(|drop| (drop_path(instance), &drop.write, Gesture::Record));
        for (path, binding, gesture) in [header, zone].into_iter().flatten() {
            let write = substitute_binding(&args, &module_uri, binding, &path, instance)?;
            self.states
                .note_write(path, &write, WriteAt::plain(gesture, &module_uri))?;
        }
        room::check_module(&expanded.root, self.skin, &module_uri)?;
        let declared = at.size;
        room::check_box(
            declared,
            with_module_chrome(
                min_size(&expanded.root, self.skin),
                expanded.chrome,
                self.skin,
            ),
            &NodePath::default().push(format!("Module({})", at.instance)),
            layout_uri,
        )?;
        let size = declared
            .unwrap_or_else(|| module_size(&expanded.root, expanded.chrome, self.skin, DEFAULTS));
        let blocks = declared.is_none() && has_blocks(&expanded.root);
        let instance = self.interner.intern(&at.instance.0, layout_uri)?;
        self.includes.extend(
            std::mem::take(&mut expanded.includes)
                .into_iter()
                .map(|include| included_module(instance, include)),
        );
        Ok(CompiledNode::Module {
            instance,
            size,
            blocks,
            module: expanded.module,
            title: expanded.title,
            chip: expanded.chip,
            assign: expanded.assign,
            chrome: expanded.chrome,
            frame: at.frame,
            corners: at.corners,
            round: FrameCorners::EMPTY,
            footer: expanded.footer,
            drop: expanded.drop,
            collapsed: expanded.collapsed,
            root: Box::new(expanded.root),
        })
    }

    fn build_split(
        &mut self,
        axis: Axis,
        measure: Option<MeasureAxis>,
        size: Option<SizeSpec>,
        children: &[SplitChild],
        layout_uri: &SourceUri,
    ) -> Result<CompiledNode, UiDocError> {
        let children: Vec<_> = children
            .iter()
            .map(|child| {
                Ok(SplitCell {
                    node: self.build(&child.node, layout_uri)?,
                    weight: child.weight,
                    from: child.from,
                    until: child.until,
                })
            })
            .collect::<Result<Vec<_>, UiDocError>>()?;
        let sizes = children.iter().map(|cell| compiled_node_size(&cell.node));
        let composed = match axis {
            Axis::Horizontal => combine_horizontal(sizes),
            Axis::Vertical => combine_vertical(sizes),
        };
        let path = NodePath::default().push("Split");
        let cells = split_cells(axis, &children, self.skin);
        let needed = cells.settled(measure);
        if let Some(measure) = measure {
            room::check_layout_cells(
                &cells,
                measure,
                axis_min(at_least(size, needed), measure),
                &path,
                layout_uri,
            )?;
        }
        room::check_box(size, needed, &path, layout_uri)?;
        let blocks = size.is_none() && children.iter().any(|cell| cell.node.blocks());
        Ok(CompiledNode::Split {
            axis,
            measure,
            children,
            size,
            composed,
            blocks,
        })
    }
}

/// What every module of this layout does with nothing touching it.
///
/// Which branch stands is settled by the room this walk cannot see, so the layout's motion folds
/// over every branch rather than just the base.
fn motion_of_layout(node: &CompiledNode) -> Unprompted {
    match node {
        CompiledNode::Split { children, .. } => children
            .iter()
            .map(|cell| motion_of_layout(&cell.node))
            .fold(Unprompted::default(), Unprompted::or),
        CompiledNode::Optional { child, .. } => motion_of_layout(child),
        CompiledNode::Adaptive { base, steps, .. } => steps
            .iter()
            .map(|(_, branch)| motion_of_layout(branch))
            .fold(motion_of_layout(base), Unprompted::or),
        CompiledNode::Module { root, .. } => motion_of(root),
    }
}

fn included_module(owner: InternId, include: ExpandedInclude) -> IncludedModule {
    IncludedModule {
        owner,
        address: include.address,
        module: include.module,
    }
}

pub(crate) fn compiled_node_size(node: &CompiledNode) -> SizeSpec {
    match node {
        CompiledNode::Optional { child, .. } => compiled_node_size(child),
        CompiledNode::Split { size, composed, .. } => size.map_or(*composed, |size| {
            SizeSpec::new(size.w.or_content(composed.w), size.h.or_content(composed.h))
        }),
        CompiledNode::Adaptive { size, .. } | CompiledNode::Module { size, .. } => *size,
    }
}

fn split_cells(axis: Axis, children: &[SplitCell], skin: &SkinDoc) -> Cells {
    Cells::new(
        axis,
        children
            .iter()
            .map(|cell| Cell::new(cell.from, cell.until, compiled_min(&cell.node, skin)))
            .collect(),
    )
}

/// The room one branch of a compiled tree needs, which is what a threshold
/// standing that branch has to promise.
#[must_use]
pub fn compiled_min(node: &CompiledNode, skin: &SkinDoc) -> SizeSpec {
    match node {
        CompiledNode::Optional { child, .. } => compiled_min(child, skin),
        CompiledNode::Adaptive { size, base, .. } => {
            at_least(Some(*size), compiled_min(base, skin))
        }
        CompiledNode::Split {
            axis,
            measure,
            children,
            size,
            ..
        } => at_least(*size, split_cells(*axis, children, skin).settled(*measure)),
        CompiledNode::Module {
            root, chrome, size, ..
        } => at_least(
            Some(*size),
            with_module_chrome(min_size(root, skin), *chrome, skin),
        ),
    }
}

pub(crate) fn module_size(
    root: &ExpandedNode,
    chrome: ChromeStyle,
    skin: &SkinDoc,
    snapshot: &dyn Snapshot,
) -> SizeSpec {
    with_module_chrome(compute_size(root, skin, snapshot), chrome, skin)
}
