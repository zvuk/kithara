use std::rc::Rc;

use iced::advanced::{layout::Layout, mouse};

use super::{
    geometry::{HostedLayout, Rendered, tree_input_layouts},
    host,
    mount::{Cx, ViewControl, painted},
    table::TableHost,
};
use crate::{
    atoms::{bar::context::Context, design::fader::rail_bounds, table::ColumnLayout},
    draw::{Rect, Transform},
    engine::{Descriptor, Engine, Target},
    expand::{Binding, ControlSpec},
    hosts::{
        controls::Draws,
        hosted::{HostedControlPlan, HostedState, Resolving, TablePlan, TreePlan},
        picker::Menu,
    },
    iced::paint::PainterLength,
    ids::InternId,
    interact::{Hit, iced as iced_interact},
    mount,
    mount::panel::{table::host::Table, tree::host::Tree},
    render::{InputOwner, ReadValue, Skin, document::Ctx},
};

/// How the document placed one control: who owns its pointer, and the offset
/// every enclosing object folded into its box.
#[derive(Clone, Copy)]
pub(super) struct Placed {
    pub(super) stretch: bool,
    pub(super) owner: InputOwner,
    pub(super) transform: Transform,
}

pub(super) fn render_control<'a>(
    path: InternId,
    spec: &ControlSpec,
    read: Option<&Binding>,
    ctx: Ctx<'a, '_>,
    skin: &'a Skin,
    placed: Placed,
) -> Rendered<'a> {
    let value = read.and_then(|binding| ctx.read(binding));
    let route = ctx.ui.route(path);
    let path = ctx.ui.resolve(path);
    let cx = Cx {
        stretch: placed.stretch
            && matches!(spec, ControlSpec::Text { .. } | ControlSpec::Scalar { .. }),
        owner: if ctx.ui.curve(route).is_some() {
            InputOwner::Leaf
        } else {
            placed.owner
        },
        takes_focus: spec.takes_focus(),
        transform: placed.transform,
        path: route,
        slot_path: path,
        ctx,
        scope: ctx.scope(read),
        skin: skin.at(path),
        value: value.as_ref(),
    };
    let rendered = mount::controls!(host: spec, Mount { cx: &cx });
    if placed.owner == InputOwner::Leaf && spec.takes_focus() {
        let control = HostedControl::new(
            cx.path,
            spec,
            value,
            read,
            cx.scope,
            Resolving { skin: cx.skin, ctx },
        );
        let layout = HostedLayout::SelfMeasuredControl(control);
        return rendered.map(|element| host::hosted(element, layout, skin));
    }
    rendered
}

/// Asks whichever control the document named to mount itself here.
struct Mount<'cx, 'a, 'ctx, 'value> {
    cx: &'cx Cx<'a, 'ctx, 'value>,
}

impl<'a> Mount<'_, 'a, '_, '_> {
    fn apply<C: ViewControl>(self, control: &C) -> Rendered<'a> {
        control.view(self.cx)
    }

    fn painted<C>(self, control: &C) -> Rendered<'a>
    where
        C: Draws,
        C::Painter: PainterLength + 'static,
    {
        painted(control, self.cx)
    }
}

pub(super) struct HostedControl {
    plan: HostedControlPlan<()>,
    table: Option<Box<TableHost>>,
}

impl HostedState for () {
    type Search = ();
    type Table = ();
    type Tree = ();

    fn bind_search(_state: &Self::Search, _read: Option<&Binding>, _cx: Resolving<'_>) {}

    fn bind_table(
        _state: &Self::Table,
        _table: &Table<'_>,
        _read: Option<&Binding>,
        _cx: Resolving<'_>,
    ) {
    }

    fn bind_tree(
        _state: &Self::Tree,
        _tree: &Tree<'_>,
        _read: Option<&Binding>,
        _cx: Resolving<'_>,
    ) {
    }
}

impl TablePlan<()> {
    pub(crate) fn columns(&self) -> Vec<ColumnLayout> {
        self.picture.borrow().columns().to_vec()
    }

    pub(crate) fn row_count(&self) -> usize {
        self.picture.borrow().rows().len()
    }
}

impl HostedControl {
    pub(super) fn new(
        path: &str,
        spec: &ControlSpec,
        value: Option<ReadValue<'_>>,
        read: Option<&Binding>,
        scope: &str,
        cx: Resolving<'_>,
    ) -> Option<Self> {
        HostedControlPlan::resolved(path, spec, value, read, scope, cx).map(Self::mounted)
    }

    /// Narrows a control's rectangle to the part a pointer drives. A
    /// fader is one canvas holding a caption and a rail; only the rail answers.
    fn input_bounds(&self, bounds: Rect) -> Rect {
        match &self.plan {
            HostedControlPlan::Fader {
                style,
                labelled,
                curve: None,
                metrics,
                ..
            } => rail_bounds(bounds, *style, *labelled, *metrics),
            HostedControlPlan::Picker { face, .. } => Context::placed(*face, bounds),
            HostedControlPlan::Search(plan) => {
                crate::atoms::search::input_bounds(bounds, plan.picture.borrow().skin())
            }
            _ => bounds,
        }
    }

    pub(super) fn mounted(plan: HostedControlPlan<()>) -> Self {
        let table = match &plan {
            HostedControlPlan::Table(plan) => Some(Box::new(TableHost::new(
                plan.columns(),
                plan.row_count(),
                plan.picture.borrow().metrics(),
                Rc::clone(&plan.viewport_width),
            ))),
            _ => None,
        };
        Self { plan, table }
    }

    delegate::delegate! {
        to self.plan {
            pub(super) fn menu(&self) -> Option<Menu<'_>>;
        }
    }

    /// The route of a plan that activates on a press, which is what a scroll
    /// slot binds. Every other plan keeps its own gesture.
    pub(super) fn activation_path(&self) -> Option<&str> {
        match &self.plan {
            HostedControlPlan::Activation { path, .. } => Some(path.as_str()),
            _ => None,
        }
    }
}

pub(super) fn append_control_targets<'a>(
    control: &'a HostedControl,
    layout: Layout<'_>,
    cursor: mouse::Cursor,
    engine: Option<&Engine>,
    targets: &mut Vec<Target<'a>>,
) {
    if let HostedControlPlan::Tree(plan) = &control.plan {
        let plan: &TreePlan<()> = plan;
        let (search, rows) = tree_input_layouts(layout, plan.search_path.is_some());
        if let Some((path, layout)) = plan.search_path.as_ref().zip(search) {
            let input =
                crate::atoms::search::input_bounds(layout.bounds().into(), plan.picture().skin());
            targets.push(Target::new(
                path,
                Hit::new(cursor.position().map(Into::into), input),
            ));
        }
        if let Some(layout) = rows {
            targets.push(Target::new(
                &plan.path,
                iced_interact::hit(layout.bounds(), cursor),
            ));
            if let Some(offset) = engine.and_then(|engine| engine.scroll_offset(&plan.path)) {
                plan.append_toggle_targets(
                    layout.bounds().into(),
                    cursor.position().map(Into::into),
                    offset,
                    targets,
                );
            }
        }
        return;
    }
    if let Some(table) = &control.table {
        let HostedControlPlan::Table(plan) = &control.plan else {
            return;
        };
        table.append_targets(layout, cursor, engine, plan, targets);
    } else if let HostedControlPlan::Knob(plan) = &control.plan {
        let point = cursor.position().map(Into::into);
        plan.append_targets(layout.bounds().into(), point, targets);
    } else {
        let bounds = control.input_bounds(layout.bounds().into());
        let hit = Hit::new(cursor.position().map(Into::into), bounds);
        targets.push(control.plan.target(hit));
    }
}

pub(super) fn append_control_descriptors(
    control: &HostedControl,
    descriptors: &mut Vec<Descriptor>,
) {
    control.plan.append_descriptors(descriptors);
}
