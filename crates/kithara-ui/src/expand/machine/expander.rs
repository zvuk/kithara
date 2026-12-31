use std::collections::BTreeMap;

use serde::de::DeserializeOwned;

use super::{
    super::{
        BlockSpec, Budget, ButtonSpec, ControlSite, ControlSpec, ControlVisitor, ExpandedInclude,
        ExpandedModule, ExpandedNode, MagnetSpec, MeasureSpec, SlotWrites,
        binding_subst::{
            intern_binding, intern_module_text, intern_module_text_opt, intern_optional_binding,
            intern_text, resolve_optional_param, resolve_param, substitute_binding,
        },
        site::{ControlFields, ExtraBindingRefs, ExtraBindings, substituted},
        spec::{control_spec, intern_hint},
        structural::{expand_include, walk_child, walk_children},
    },
    container::{expand_column, expand_row},
    slot::expand_slot,
};
use crate::{
    error::UiDocError,
    ids::{Interner, NodeId, SourceUri, control_route},
    module::{
        AdaptiveStep, Behavior, BindingRef, ControlNode, HitRegion, Interaction, Magnet, Measure,
        Motion, PopoverAlign, PopoverAt, PopoverDismiss, Pose, TableColumn,
    },
    param::Param,
    registry::EndpointRegistry,
    resolve::ModuleSet,
    shader::ShaderCache,
    size::SizeSpec,
    skin::ColorRole,
    text::TextDoc,
    validate,
};
#[cfg(feature = "render")]
use crate::{expand::art::presentation, ids::InternId};

pub(in crate::expand) struct Context<'a> {
    pub(in crate::expand) set: &'a ModuleSet,
    pub(in crate::expand) text: &'a TextDoc,
    pub(in crate::expand) args: BTreeMap<String, String>,
    pub(in crate::expand) origin: SourceUri,
    /// The module instance this expansion belongs to, which every include
    /// under it shares. State a document keeps is named under it, so a close
    /// button an included surface carries turns the flag its includer reads.
    pub(in crate::expand) instance: String,
    pub(in crate::expand) prefix: String,
    /// Fill mounted in the template `content` slot.
    pub(in crate::expand) content: Option<&'a SourceUri>,
}

/// Expansion arguments: `named` must be declared; undeclared `passed` values are discarded.
pub(in crate::expand) struct Frame<'a> {
    pub(in crate::expand) named: BTreeMap<String, String>,
    pub(in crate::expand) passed: BTreeMap<String, String>,
    pub(in crate::expand) prefix: String,
    pub(in crate::expand) content: Option<&'a SourceUri>,
}

impl Context<'_> {
    pub(in crate::expand) fn module(&self) -> Result<&str, UiDocError> {
        self.set.def(&self.origin).map(|doc| doc.id.0.as_str())
    }

    pub(in crate::expand) fn optional_param<T: Clone + DeserializeOwned>(
        &self,
        param: Option<&Param<T>>,
        path: &str,
    ) -> Result<Option<T>, UiDocError> {
        resolve_optional_param(&self.args, &self.origin, param, path)
    }

    pub(in crate::expand) fn param<T: Clone + DeserializeOwned>(
        &self,
        param: &Param<T>,
        path: &str,
    ) -> Result<T, UiDocError> {
        resolve_param(&self.args, &self.origin, param, path)
    }

    pub(in crate::expand) fn substitute(
        &self,
        binding: &BindingRef,
        path: &str,
    ) -> Result<BindingRef, UiDocError> {
        substitute_binding(&self.args, &self.origin, binding, path, &self.instance)
    }
}

/// Cross-cutting expansion state threaded through recursion, including the
/// structural address used to preserve expanded include roots.
pub(crate) struct Expander<'m, 'v> {
    pub(in crate::expand) interner: &'m mut Interner,
    pub(in crate::expand) shaders: &'m mut ShaderCache,
    pub(in crate::expand) endpoints: &'m dyn EndpointRegistry,
    pub(in crate::expand) address: Vec<usize>,
    pub(in crate::expand) includes: Vec<ExpandedInclude>,
    pub(super) budget: &'m mut Budget,
    pub(super) visitor: &'m mut ControlVisitor<'v>,
    declarations: BTreeMap<String, Option<Interaction>>,
    pub(crate) interactions: BTreeMap<String, Behavior>,
    text: &'m TextDoc,
    /// The surface whose content expands.
    surface: Option<Surface>,
    max_depth: usize,
}

/// A surface whose content expands: a popover with its open and close controls,
/// or a modal.
enum Surface {
    Popover(BindingRef, PopoverDismiss),
    Modal,
}

impl<'m, 'v> Expander<'m, 'v> {
    pub(crate) fn new(
        max_depth: usize,
        budget: &'m mut Budget,
        interner: &'m mut Interner,
        endpoints: &'m dyn EndpointRegistry,
        shaders: &'m mut ShaderCache,
        text: &'m TextDoc,
        visitor: &'m mut ControlVisitor<'v>,
    ) -> Self {
        Self {
            max_depth,
            budget,
            endpoints,
            shaders,
            interner,
            text,
            visitor,
            declarations: BTreeMap::new(),
            interactions: BTreeMap::new(),
            surface: None,
            address: Vec::new(),
            includes: Vec::new(),
        }
    }

    pub(crate) fn expand_module(
        &mut self,
        set: &ModuleSet,
        entry: &SourceUri,
        args: &BTreeMap<String, String>,
        prefix: &str,
    ) -> Result<ExpandedModule, UiDocError> {
        let doc = set.def(entry)?;
        self.address.clear();
        self.includes.clear();
        let frame = Frame {
            named: args.clone(),
            passed: BTreeMap::new(),
            prefix: prefix.to_owned(),
            content: None,
        };
        let root = expand_at(set, entry, frame, prefix.to_owned(), 0, self)?;
        let context = Context {
            set,
            text: self.text,
            origin: entry.clone(),
            args: args.clone(),
            instance: prefix.to_owned(),
            prefix: prefix.to_owned(),
            content: None,
        };
        let footer = doc
            .footer
            .as_ref()
            .map(|binding| {
                let path = format!("{prefix}/footer");
                let binding = context.substitute(binding, &path)?;
                intern_binding(self.interner, &binding, entry)
            })
            .transpose()?;
        let module = self.interner.intern(&doc.id.0, entry)?;
        let (interner, text) = (&mut *self.interner, self.text);
        let title =
            intern_module_text_opt(interner, text, doc.title.as_deref(), prefix, "title", entry)?;
        let chip =
            intern_module_text_opt(interner, text, doc.chip.as_deref(), prefix, "chip", entry)?;
        let assign = doc
            .assign
            .iter()
            .enumerate()
            .map(|(i, label)| {
                intern_module_text(interner, text, label, prefix, &format!("assign/{i}"), entry)
            })
            .collect::<Result<Vec<_>, UiDocError>>()?;
        let collapsed = self
            .interner
            .intern(&format!("ui.module.{}.collapsed", doc.id.0), entry)?;
        Ok(ExpandedModule {
            module,
            title,
            chip,
            assign,
            footer,
            drop: doc.drop.is_some(),
            collapsed,
            root,
            chrome: doc.chrome,
            includes: std::mem::take(&mut self.includes),
        })
    }

    /// Hands one site to the visitor, naming the popover a write from it shuts.
    pub(super) fn visit(
        &mut self,
        site: ControlSite<'_>,
        origin: &SourceUri,
    ) -> Result<(Option<usize>, Option<usize>), UiDocError> {
        let shuts = match &self.surface {
            Some(Surface::Popover(open, PopoverDismiss::OnAnyAction)) => Some(open),
            _ => None,
        };
        let occurrence = (self.visitor)(ControlSite { shuts, ..site }, origin)?;
        if let Some(declaration) = self.declarations.get_mut(site.path) {
            let invalid = || UiDocError::interaction_target(origin, site.path.to_owned());
            let interaction = declaration.take().ok_or_else(invalid)?;
            let behavior = interaction.bind(site.control, origin, site.path)?;
            let route = control_route(site.path, occurrence.unwrap_or_default());
            if self.interactions.insert(route, behavior).is_some() {
                return Err(invalid());
            }
        }
        Ok((occurrence, site.art_index(occurrence)))
    }
}

pub(in crate::expand) fn expand_at<'a>(
    set: &'a ModuleSet,
    uri: &SourceUri,
    Frame {
        named,
        mut passed,
        prefix,
        content,
    }: Frame<'a>,
    instance: String,
    depth: usize,
    machine: &mut Expander<'_, '_>,
) -> Result<ExpandedNode, UiDocError> {
    if depth > machine.max_depth {
        return Err(UiDocError::DepthExceeded {
            depth,
            origin: uri.clone(),
            max: machine.max_depth,
        });
    }
    let doc = set.def(uri)?;
    if let Some(name) = named.keys().find(|name| !doc.parameters.contains(*name)) {
        return Err(UiDocError::UnknownParam {
            origin: uri.clone(),
            name: name.clone(),
            path: prefix,
        });
    }
    passed.retain(|name, _| doc.parameters.contains(name));
    passed.extend(named);
    let context = Context {
        set,
        args: passed,
        instance,
        prefix,
        content,
        text: machine.text,
        origin: uri.clone(),
    };
    let mut declarations = BTreeMap::new();
    for (key, value) in &doc.interactions {
        let path = child_path(&context.prefix, &NodeId(key.clone()));
        declarations.insert(path, Some(value.clone()));
    }
    let outer = std::mem::replace(&mut machine.declarations, declarations);
    let root = walk(&context, &doc.root, depth, machine)?;
    let checked = std::mem::replace(&mut machine.declarations, outer);
    if let Some((path, _)) = checked.into_iter().find(|(_, value)| value.is_some()) {
        return Err(UiDocError::interaction_target(uri, path));
    }
    Ok(root)
}

pub(in crate::expand) fn child_path(prefix: &str, id: &NodeId) -> String {
    if prefix.is_empty() {
        id.0.clone()
    } else {
        format!("{prefix}/{id}")
    }
}

fn begin_control(
    context: &Context<'_>,
    id: &NodeId,
    machine: &mut Expander<'_, '_>,
) -> Result<String, UiDocError> {
    machine.budget.charge(&context.origin)?;
    Ok(child_path(&context.prefix, id))
}

fn boxed_child(
    context: &Context<'_>,
    child: &ControlNode,
    depth: usize,
    machine: &mut Expander<'_, '_>,
) -> Result<Box<ExpandedNode>, UiDocError> {
    Ok(Box::new(walk_child(context, child, 0, depth, machine)?))
}

fn finish_control(
    context: &Context<'_>,
    control: &ControlNode,
    fields: ControlFields<'_>,
    path: &str,
    extra: ExtraBindingRefs<'_>,
    spec: ControlSpec,
    machine: &mut Expander<'_, '_>,
) -> Result<ExpandedNode, UiDocError> {
    let read = substituted(fields.read, context, path)?;
    let write = substituted(fields.write, context, path)?;
    #[cfg(feature = "render")]
    let art = presentation(
        context,
        control,
        path,
        (read.as_ref(), extra.disabled),
        machine.interner,
    )?;
    let columns: &[TableColumn] = match &spec {
        ControlSpec::Table { columns, .. } => columns,
        _ => &[],
    };
    #[cfg(feature = "render")]
    let artworks = match &spec {
        ControlSpec::Lottie {
            artwork,
            active_artwork,
            ..
        } => [
            Some(machine.interner.resolve(*artwork).to_owned()),
            active_artwork.map(|name| machine.interner.resolve(name).to_owned()),
        ],
        _ => [None, None],
    };
    let (occurrence, art) = machine.visit(
        ControlSite {
            columns,
            #[cfg(feature = "render")]
            art: art.as_ref(),
            #[cfg(feature = "render")]
            artworks: artworks.each_ref().map(|name| name.as_deref()),
            read: read.as_ref(),
            write: write.as_ref(),
            columns_state: extra.columns_state,
            disabled: extra.disabled,
            hint: extra.hint,
            status: extra.status,
            query: extra.query,
            scope: extra.scope,
            mode: extra.mode,
            zoom: extra.zoom,
            active: extra.active,
            master: extra.master,
            color_read: extra.color_read,
            writes: extra.writes,
            sides: extra.sides,
            ..ControlSite::new(control, path)
        },
        &context.origin,
    )?;
    Ok(ExpandedNode::Control {
        art,
        spec,
        path: machine
            .interner
            .control_path(path, occurrence, &context.origin)?,
        id: machine.interner.intern(&fields.id.0, &context.origin)?,
        size: fields.size,
        read: intern_optional_binding(machine.interner, read.as_ref(), &context.origin)?,
        write: intern_optional_binding(machine.interner, write.as_ref(), &context.origin)?,
    })
}

fn expand_control(
    context: &Context<'_>,
    control: &ControlNode,
    id: &NodeId,
    depth: usize,
    machine: &mut Expander<'_, '_>,
) -> Result<ExpandedNode, UiDocError> {
    let (read, write) = control.bindings();
    let fields = ControlFields::new(id, control.size().copied(), read, write);
    let path = begin_control(context, fields.id, machine)?;
    if matches!(machine.surface, Some(Surface::Modal))
        && match control {
            ControlNode::WindowDrag { .. }
            | ControlNode::TitleBar { .. }
            | ControlNode::WindowControls { .. } => true,
            ControlNode::ContextBar { scope_items, .. } => !scope_items.is_empty(),
            _ => false,
        }
    {
        return Err(UiDocError::InvalidId {
            origin: context.origin.clone(),
            id: path,
            reason: "a modal hosts in-flow content only".to_owned(),
        });
    }
    let extra = ExtraBindings::substitute(context, control, &path)?;
    let Some(spec) = control_spec(context, control, &extra, &path, machine)? else {
        return walk(context, control, depth, machine);
    };
    finish_control(
        context,
        control,
        fields,
        &path,
        extra.as_refs(),
        spec,
        machine,
    )
}

fn expand_adaptive(
    context: &Context<'_>,
    node: &ControlNode,
    id: &NodeId,
    declared: (&Measure, Option<SizeSpec>),
    branches: (&ControlNode, &[AdaptiveStep]),
    depth: usize,
    machine: &mut Expander<'_, '_>,
) -> Result<ExpandedNode, UiDocError> {
    let ((measure, size), (base, steps)) = (declared, branches);
    let path = begin_control(context, id, machine)?;
    let read = match measure {
        Measure::Read(binding) => Some(context.substitute(binding, &path)?),
        Measure::Width | Measure::Height => None,
    };
    machine.visit(
        ControlSite {
            read: read.as_ref(),
            ..ControlSite::new(node, &path)
        },
        &context.origin,
    )?;
    let measure = match (measure, read) {
        (Measure::Width, _) => MeasureSpec::Width,
        (Measure::Height, _) => MeasureSpec::Height,
        (Measure::Read(_), Some(binding)) => {
            MeasureSpec::Read(intern_binding(machine.interner, &binding, &context.origin)?)
        }
        (Measure::Read(_), None) => unreachable!("a read measure substitutes its binding"),
    };
    Ok(ExpandedNode::Adaptive {
        measure,
        size,
        base: Box::new(walk(context, base, depth, machine)?),
        steps: steps
            .iter()
            .map(|step| Ok((step.from, walk(context, &step.node, depth, machine)?)))
            .collect::<Result<_, UiDocError>>()?,
    })
}

fn expand_optional(
    context: &Context<'_>,
    node: &ControlNode,
    id: &NodeId,
    hidden: &BindingRef,
    child: &ControlNode,
    depth: usize,
    machine: &mut Expander<'_, '_>,
) -> Result<ExpandedNode, UiDocError> {
    let path = begin_control(context, id, machine)?;
    validate::check_block_path(&path, &context.origin)?;
    let hidden = context.substitute(hidden, &path)?;
    machine.visit(
        ControlSite {
            read: Some(&hidden),
            ..ControlSite::new(node, &path)
        },
        &context.origin,
    )?;
    Ok(ExpandedNode::Optional {
        block: BlockSpec {
            path: machine.interner.intern(&path, &context.origin)?,
            hidden: intern_binding(machine.interner, &hidden, &context.origin)?,
        },
        child: boxed_child(context, child, depth, machine)?,
    })
}

fn expand_reveal(
    context: &Context<'_>,
    from: f32,
    until: Option<f32>,
    child: &ControlNode,
    depth: usize,
    machine: &mut Expander<'_, '_>,
) -> Result<ExpandedNode, UiDocError> {
    machine.budget.charge(&context.origin)?;
    Ok(ExpandedNode::Reveal {
        from,
        until,
        child: Box::new(walk(context, child, depth, machine)?),
    })
}

/// Refuses a surface of kind `inner` opening inside the surface being expanded.
fn refuse_nested(
    context: &Context<'_>,
    path: &str,
    inner: &str,
    machine: &Expander<'_, '_>,
) -> Result<(), UiDocError> {
    let outer = match machine.surface {
        None => return Ok(()),
        Some(Surface::Popover(..)) => "popover",
        Some(Surface::Modal) => "modal",
    };
    let article = if outer == inner { "another" } else { "a" };
    Err(UiDocError::InvalidId {
        origin: context.origin.clone(),
        id: path.to_owned(),
        reason: format!("a {inner} must not open inside {article} {outer}"),
    })
}

fn expand_popover(
    context: &Context<'_>,
    node: &ControlNode,
    id: &NodeId,
    declared: (&BindingRef, PopoverAt, PopoverAlign, PopoverDismiss),
    subtrees: (&ControlNode, &ControlNode),
    depth: usize,
    machine: &mut Expander<'_, '_>,
) -> Result<ExpandedNode, UiDocError> {
    let ((open, at, align, dismiss), (anchor, content)) = (declared, subtrees);
    let path = begin_control(context, id, machine)?;
    refuse_nested(context, &path, "popover", machine)?;
    let open = context.substitute(open, &path)?;
    if dismiss == PopoverDismiss::OnAnyAction && !matches!(open, BindingRef::View { .. }) {
        return Err(UiDocError::InvalidId {
            origin: context.origin.clone(),
            id: path,
            reason: "a popover any action shuts must open on a view flag".to_owned(),
        });
    }
    let (occurrence, _) = machine.visit(
        ControlSite {
            read: Some(&open),
            ..ControlSite::new(node, &path)
        },
        &context.origin,
    )?;
    let anchor = walk_child(context, anchor, 0, depth, machine)?;
    machine.surface = Some(Surface::Popover(open.clone(), dismiss));
    let content = walk_child(context, content, 1, depth, machine);
    machine.surface = None;
    let content = content?;
    #[cfg(feature = "render")]
    if dismiss == PopoverDismiss::OnAnyAction {
        let mut rows: Vec<InternId> = Vec::new();
        let count = content.choice_rows(|path, _| {
            rows.push(path);
            true
        });
        if count.is_some() {
            for path in rows {
                let behavior = machine.interactions.get_mut(machine.interner.route(path));
                if let Some(Behavior::Press { choice, .. }) = behavior {
                    *choice = true;
                }
            }
        }
    }
    Ok(ExpandedNode::Popover {
        at,
        align,
        path: machine
            .interner
            .control_path(&path, occurrence, &context.origin)?,
        open: intern_binding(machine.interner, &open, &context.origin)?,
        anchor: Box::new(anchor),
        content: Box::new(content),
    })
}

fn expand_modal(
    context: &Context<'_>,
    node: &ControlNode,
    id: &NodeId,
    declared: (&BindingRef, &BindingRef),
    content: &ControlNode,
    depth: usize,
    machine: &mut Expander<'_, '_>,
) -> Result<ExpandedNode, UiDocError> {
    let (open, close) = declared;
    let path = begin_control(context, id, machine)?;
    refuse_nested(context, &path, "modal", machine)?;
    let open = context.substitute(open, &path)?;
    let close = context.substitute(close, &path)?;
    let (occurrence, _) = machine.visit(
        ControlSite {
            read: Some(&open),
            write: Some(&close),
            ..ControlSite::new(node, &path)
        },
        &context.origin,
    )?;
    machine.surface = Some(Surface::Modal);
    let content = walk_child(context, content, 0, depth, machine);
    machine.surface = None;
    Ok(ExpandedNode::Modal {
        path: machine
            .interner
            .control_path(&path, occurrence, &context.origin)?,
        open: intern_binding(machine.interner, &open, &context.origin)?,
        content: Box::new(content?),
    })
}

struct Presses<'a> {
    read: Option<&'a BindingRef>,
    press: &'a BindingRef,
    secondary: Option<&'a BindingRef>,
    double: Option<&'a BindingRef>,
    name: Option<&'a str>,
    hover_background: Option<ColorRole>,
}

impl Presses<'_> {
    fn alternates(
        &self,
        context: &Context<'_>,
        path: &str,
    ) -> Result<[Option<BindingRef>; 2], UiDocError> {
        Ok([
            substituted(self.secondary, context, path)?,
            substituted(self.double, context, path)?,
        ])
    }
}

fn expand_pressable(
    context: &Context<'_>,
    node: &ControlNode,
    id: &NodeId,
    declared: &Presses<'_>,
    child: &ControlNode,
    depth: usize,
    machine: &mut Expander<'_, '_>,
) -> Result<ExpandedNode, UiDocError> {
    let path = begin_control(context, id, machine)?;
    let press = context.substitute(declared.press, &path)?;
    let [secondary, double] = declared.alternates(context, &path)?;
    let extra = ExtraBindings::substitute(context, node, &path)?;
    let ExtraBindingRefs {
        active,
        hint,
        disabled,
        ..
    } = extra.as_refs();
    let read = substituted(declared.read, context, &path)?;
    #[cfg(feature = "render")]
    let art = presentation(
        context,
        node,
        &path,
        (read.as_ref(), disabled),
        machine.interner,
    )?;
    let (occurrence, art) = machine.visit(
        ControlSite {
            active,
            hint,
            read: read.as_ref(),
            #[cfg(feature = "render")]
            art: art.as_ref(),
            disabled,
            write: Some(&press),
            writes: SlotWrites {
                secondary: secondary.as_ref(),
                double: double.as_ref(),
                ..SlotWrites::default()
            },
            ..ControlSite::new(node, &path)
        },
        &context.origin,
    )?;
    Ok(ExpandedNode::Pressable {
        art,
        path: machine
            .interner
            .control_path(&path, occurrence, &context.origin)?,
        press: intern_binding(machine.interner, &press, &context.origin)?,
        secondary: intern_optional_binding(machine.interner, secondary.as_ref(), &context.origin)?,
        double: intern_optional_binding(machine.interner, double.as_ref(), &context.origin)?,
        button: intern_button(context, machine, declared.name, active, &path)?,
        hint: intern_hint(context, machine, extra.hint.as_ref(), &path)?,
        hover_background: declared.hover_background,
        child: boxed_child(context, child, depth, machine)?,
    })
}

fn intern_button(
    context: &Context<'_>,
    machine: &mut Expander<'_, '_>,
    name: Option<&str>,
    active: Option<&BindingRef>,
    path: &str,
) -> Result<Option<ButtonSpec>, UiDocError> {
    name.map(|name| {
        Ok(ButtonSpec {
            active: intern_optional_binding(machine.interner, active, &context.origin)?,
            name: intern_text(context, machine.interner, name, path, &context.origin)?,
        })
    })
    .transpose()
}

/// Where an object starts, where it ends, and what carries it between them.
#[derive(Clone, Copy)]
struct Track<'a> {
    layer: Option<&'a str>,
    layer_clip: Option<crate::module::LayerClip>,
    layer_opacity: Option<f32>,
    hit_region: Option<&'a HitRegion>,
    decorative: bool,
    pose: &'a Pose,
    motion: Option<&'a Motion<BindingRef>>,
    phase: Option<&'a BindingRef>,
    to: Option<&'a Pose>,
}

/// The pose survives expansion rather than being folded into the control, so
/// the render pass can move it between frames from whatever drives it.
fn expand_object(
    context: &Context<'_>,
    node: &ControlNode,
    id: &NodeId,
    track: Track<'_>,
    child: &ControlNode,
    depth: usize,
    machine: &mut Expander<'_, '_>,
) -> Result<ExpandedNode, UiDocError> {
    let path = begin_control(context, id, machine)?;
    let driver = match (track.phase, track.motion) {
        (Some(phase), None) => Some(phase),
        (None, Some(motion)) => Some(&motion.clock),
        (None, None) | (Some(_), Some(_)) => None,
    };
    let driver = substituted(driver, context, &path)?;
    machine.visit(
        ControlSite {
            read: driver.as_ref(),
            ..ControlSite::new(node, &path)
        },
        &context.origin,
    )?;
    let driver = intern_optional_binding(machine.interner, driver.as_ref(), &context.origin)?;
    let (phase, motion) = match track.motion {
        Some(motion) => (None, driver.map(|clock| motion.with_clock(clock))),
        None => (driver, None),
    };
    Ok(ExpandedNode::Object {
        layer: track
            .layer
            .map(|key| machine.interner.intern(key, &context.origin))
            .transpose()?,
        layer_clip: track.layer_clip.map(Into::into),
        layer_opacity: track.layer_opacity,
        path: machine.interner.intern(&path, &context.origin)?,
        hit_region: track.hit_region.cloned().map(Box::new),
        decorative: track.decorative,
        phase,
        motion,
        pose: *track.pose,
        to: track.to.copied(),
        child: boxed_child(context, child, depth, machine)?,
    })
}

/// A placement keeps its point, endpoints, and magnet through expansion.
/// Position resolves per frame, and the owning stage resolves which placements
/// accept it.
fn expand_placed(
    context: &Context<'_>,
    node: &ControlNode,
    depth: usize,
    machine: &mut Expander<'_, '_>,
) -> Result<ExpandedNode, UiDocError> {
    let ControlNode::Placed {
        id,
        at,
        read,
        write,
        magnet,
        child,
    } = node
    else {
        unreachable!("expand_placed is called only for a placement")
    };
    let path = begin_control(context, id, machine)?;
    let read = substituted(read.as_ref(), context, &path)?;
    let write = substituted(write.as_ref(), context, &path)?;
    let (occurrence, _) = machine.visit(
        ControlSite {
            read: read.as_ref(),
            write: write.as_ref(),
            ..ControlSite::new(node, &path)
        },
        &context.origin,
    )?;
    let magnet = magnet
        .as_ref()
        .map(|magnet| intern_magnet(machine, magnet, &context.origin))
        .transpose()?;
    Ok(ExpandedNode::Placed {
        magnet,
        path: machine
            .interner
            .control_path(&path, occurrence, &context.origin)?,
        id: machine.interner.intern(&id.0, &context.origin)?,
        at: *at,
        read: intern_optional_binding(machine.interner, read.as_ref(), &context.origin)?,
        write: intern_optional_binding(machine.interner, write.as_ref(), &context.origin)?,
        child: Box::new(walk_child(context, child, 0, depth, machine)?),
    })
}

fn intern_magnet(
    machine: &mut Expander<'_, '_>,
    magnet: &Magnet,
    origin: &SourceUri,
) -> Result<MagnetSpec, UiDocError> {
    let to = magnet
        .to
        .iter()
        .map(|target| machine.interner.intern(&target.0, origin))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(MagnetSpec {
        to,
        within: magnet.within,
    })
}

fn expand_scroll(
    context: &Context<'_>,
    id: &NodeId,
    size: Option<SizeSpec>,
    child: &ControlNode,
    depth: usize,
    machine: &mut Expander<'_, '_>,
) -> Result<ExpandedNode, UiDocError> {
    machine.budget.charge(&context.origin)?;
    Ok(ExpandedNode::Scroll {
        id: machine
            .interner
            .intern(&child_path(&context.prefix, id), &context.origin)?,
        size,
        child: Box::new(walk(context, child, depth, machine)?),
    })
}

fn expand_stage(
    context: &Context<'_>,
    id: &NodeId,
    size: Option<SizeSpec>,
    children: &[ControlNode],
    depth: usize,
    machine: &mut Expander<'_, '_>,
) -> Result<ExpandedNode, UiDocError> {
    machine.budget.charge(&context.origin)?;
    Ok(ExpandedNode::Stage {
        size,
        id: machine
            .interner
            .intern(&child_path(&context.prefix, id), &context.origin)?,
        children: walk_children(context, children, depth, machine)?,
    })
}

pub(in crate::expand) fn walk(
    context: &Context<'_>,
    node: &ControlNode,
    depth: usize,
    machine: &mut Expander<'_, '_>,
) -> Result<ExpandedNode, UiDocError> {
    match node {
        row @ ControlNode::Row { .. } => expand_row(context, row, depth, machine),
        column @ ControlNode::Column { .. } => expand_column(context, column, depth, machine),
        ControlNode::Scroll { id, size, child } => {
            expand_scroll(context, id, *size, child, depth, machine)
        }
        ControlNode::Stage { id, size, children } => {
            expand_stage(context, id, *size, children, depth, machine)
        }
        placed @ ControlNode::Placed { .. } => expand_placed(context, placed, depth, machine),
        ControlNode::Slot {
            id,
            size,
            default,
            from,
            each,
            select,
        } => {
            let shows = (from, each, select);
            expand_slot(context, node, (id, *size, default), shows, depth, machine)
        }
        ControlNode::Adaptive {
            id,
            measure,
            size,
            base,
            steps,
        } => {
            let (declared, branches) = ((measure, *size), (base.as_ref(), steps.as_slice()));
            expand_adaptive(context, node, id, declared, branches, depth, machine)
        }
        ControlNode::Optional { id, hidden, child } => {
            expand_optional(context, node, id, hidden, child, depth, machine)
        }
        ControlNode::Reveal { from, until, child } => {
            expand_reveal(context, *from, *until, child, depth, machine)
        }
        ControlNode::Popover {
            id,
            open,
            at,
            align,
            dismiss,
            anchor,
            content,
        } => {
            let subtrees = (anchor.as_ref(), content.as_ref());
            expand_popover(
                context,
                node,
                id,
                (open, *at, *align, *dismiss),
                subtrees,
                depth,
                machine,
            )
        }
        ControlNode::Modal {
            id,
            open,
            close,
            content,
        } => expand_modal(context, node, id, (open, close), content, depth, machine),
        ControlNode::Pressable {
            id,
            read,
            press,
            secondary,
            double,
            button,
            hover_background,
            child,
            ..
        } => {
            let declared = Presses {
                read: read.as_ref(),
                press,
                secondary: secondary.as_ref(),
                double: double.as_ref(),
                name: button.as_ref().map(|button| button.name.as_str()),
                hover_background: *hover_background,
            };
            expand_pressable(context, node, id, &declared, child, depth, machine)
        }
        ControlNode::Object {
            id,
            layer,
            layer_clip,
            layer_opacity,
            hit_region,
            decorative,
            transform,
            to,
            phase,
            motion,
            child,
        } => expand_object(
            context,
            node,
            id,
            Track {
                layer: layer.as_deref(),
                layer_clip: *layer_clip,
                layer_opacity: *layer_opacity,
                hit_region: hit_region.as_deref(),
                decorative: *decorative,
                pose: transform,
                to: to.as_ref(),
                phase: phase.as_ref(),
                motion: motion.as_ref(),
            },
            child,
            depth,
            machine,
        ),
        ControlNode::Include { id, source, with } => {
            expand_include(context, id, source, with, depth, machine)
        }
        control => {
            let Some(id) = control.leaf_id() else {
                unreachable!("structural ControlNode variants are matched above");
            };
            expand_control(context, control, id, depth, machine)
        }
    }
}
