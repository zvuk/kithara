use std::collections::HashMap;

use iced::{
    Element, Rectangle,
    advanced::widget::{Id, Operation},
    widget,
};

use super::{
    drag::{DragRoot, drag_root},
    node::IcedHost,
};
use crate::{
    compile::{CompiledNode, CompiledUi},
    draw::{Rect, Unsupported},
    iced::{
        tree::Widget,
        window::{TitleBar, WindowControls},
    },
    ids::InternId,
    module::WindowControlsStyle,
    render::{
        Published, Skin,
        document::{self, Ctx},
        presentation::{AdmissionError, Presentation, Rejected, Transition},
    },
};

/// Checks a candidate before the host replaces its live document.
///
/// # Errors
/// Returns the first image operation that Iced cannot draw.
pub fn admit(ui: &CompiledUi) -> Result<(), Unsupported> {
    ui.art.assets.iced_refusal.map_or(Ok(()), Err)
}

/// Draws the installed document or reports an initial mount failure.
/// Hosts must call [`admit`] before replacing a live revision.
#[must_use]
pub fn render<'a>(node: &CompiledNode, ctx: Ctx<'a, '_>, skin: &'a Skin) -> Element<'a, Published> {
    try_render(node, ctx, skin).unwrap_or_else(|error| {
        tracing::error!(%error, "Iced refused the initial document");
        widget::text(error.to_string()).into()
    })
}

/// Mounts a document only if Iced can draw every admitted image.
///
/// # Errors
/// Returns the first unsupported operation before creating any widgets.
pub fn try_render<'a>(
    node: &CompiledNode,
    ctx: Ctx<'a, '_>,
    skin: &'a Skin,
) -> Result<Element<'a, Published>, Unsupported> {
    admit(ctx.ui)?;
    let mut presentation = Presentation::new();
    let child = try_present(node, ctx, skin, &presentation, None).map_err(|_| Unsupported::Clip)?;
    presentation.complete_frame();
    Ok(child)
}

pub(super) fn titlebar<'a>(
    label: InternId,
    ui: &'a CompiledUi,
    skin: &Skin,
) -> Element<'a, Published> {
    TitleBar::builder()
        .label(ui.resolve(label))
        .skin(skin)
        .build()
        .view()
}

pub(super) fn window_controls(
    style: WindowControlsStyle,
    skin: &Skin,
) -> Element<'static, Published> {
    WindowControls::builder()
        .style(style)
        .skin(skin)
        .build()
        .view()
}

/// Collects named control boxes and unabridged text through Iced widget operations.
/// Iced 0.14 exposes text through this protocol and has no widget `AccessKit` bridge.
#[derive(Default)]
pub struct Semantics {
    controls: HashMap<Id, Control>,
    parent: Option<Rect>,
    current: Option<Id>,
    next: Option<(Option<Id>, Rect)>,
}

struct Control {
    bounds: Rect,
    parent: Option<Rect>,
    value: Option<String>,
}

impl Semantics {
    /// The declared control box in window coordinates.
    #[must_use]
    pub fn bounds(&self, path: &str) -> Option<Rect> {
        self.controls
            .get(&Id::from(path.to_owned()))
            .map(|control| control.bounds)
    }

    /// The container directly enclosing the control.
    #[must_use]
    pub fn parent(&self, path: &str) -> Option<Rect> {
        self.controls.get(&Id::from(path.to_owned()))?.parent
    }

    /// The full value before paint elision.
    #[must_use]
    pub fn value(&self, path: &str) -> Option<&str> {
        self.controls
            .get(&Id::from(path.to_owned()))?
            .value
            .as_deref()
    }
}

impl Operation for Semantics {
    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        self.next = Some((id.cloned(), bounds.into()));
    }

    fn text(&mut self, id: Option<&Id>, _: Rectangle, text: &str) {
        if let Some(id) = id.or(self.current.as_ref())
            && let Some(control) = self.controls.get_mut(id)
        {
            control.value = Some(text.to_owned());
        }
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let Some((id, bounds)) = self.next.take() else {
            operate(self);
            return;
        };
        let current = self.current.clone();
        if let Some(id) = id {
            self.controls.insert(
                id.clone(),
                Control {
                    bounds,
                    parent: self.parent,
                    value: None,
                },
            );
            self.current = Some(id);
        }
        let parent = self.parent.replace(bounds);
        operate(self);
        self.parent = parent;
        self.current = current;
    }
}

/// Admits the visible stage before mounting its destination.
///
/// # Errors
/// Returns the rejected revision without replacing the active flight.
pub fn try_present<'a>(
    node: &CompiledNode,
    ctx: Ctx<'a, '_>,
    skin: &'a Skin,
    presentation: &Presentation,
    transition: Option<&Transition>,
) -> Result<Element<'a, Published>, Rejected> {
    admit(ctx.ui).map_err(|error| {
        Rejected::new(
            transition,
            AdmissionError::Mount {
                reason: error.to_string(),
            },
        )
    })?;
    if let Some(error) = presentation.handle().take_error() {
        return Err(error);
    }
    presentation.admit(node, ctx, transition)?;
    presentation.sync_input();
    let ctx = ctx.presenting(presentation);
    let child = document::render(node, ctx, IcedHost::new(ctx, skin));
    if presentation.matches("") {
        return Ok(drag_root(child, skin));
    }
    Ok(Element::new(DragRoot {
        child,
        skin,
        presentation: Some(presentation.handle()),
    }))
}
