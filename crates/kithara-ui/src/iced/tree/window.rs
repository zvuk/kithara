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
/// Returns the first unsupported image.
pub fn admit(ui: &CompiledUi) -> Result<(), Unsupported> {
    ui.art.assets.iced_refusal.map_or(Ok(()), Err)
}

/// Draws the installed document or reports an initial mount failure.
/// Hosts must call [`admit`] before replacing a live revision.
#[must_use]
pub fn render<'a>(node: &CompiledNode, ctx: Ctx<'a, '_>, skin: &'a Skin) -> Element<'a, Published> {
    try_render(node, ctx, skin).unwrap_or_else(|error| {
        tracing::error!(%error, "Iced refused the initial document");
        let child = widget::text(error.to_string()).into();
        if ctx.presentation.is_none() {
            return child;
        }
        Element::new(DragRoot {
            child,
            skin,
            presentation: None,
            ticket: None,
            automatic: true,
        })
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
) -> Result<Element<'a, Published>, AdmissionError> {
    if let Some(p) = ctx.presentation {
        if ctx.ui.has_layers || !p.matches("") {
            return try_present(node, ctx, skin, p, None).map_err(|e| e.cause);
        }
    } else if ctx.ui.has_layers {
        return Err(Unsupported::Group.into());
    }
    admit(ctx.ui)?;
    Ok(drag_root(
        document::render(node, ctx, IcedHost::new(ctx, skin)),
        skin,
    ))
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

    fn text(&mut self, id: Option<&Id>, _: Rectangle, text: &str) {
        if let Some(id) = id.or(self.current.as_ref())
            && let Some(control) = self.controls.get_mut(id)
        {
            control.value = Some(text.to_owned());
        }
    }
}

/// Prepares a destination. Set [`Ctx::with_viewport`] for measured stages.
/// Call [`Presentation::try_complete_frame`] after drawing to commit it.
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
    presentation.reject_backend();
    presentation.advance(ctx.clock.elapsed);
    if let Some(error) = ctx.ui.art.assets.iced_refusal {
        return Err(Rejected::new(transition, error));
    }
    presentation.admit(node, ctx, crate::render::ArtBackend::Iced, transition)?;
    presentation.sync_input();
    let automatic = ctx.presentation.is_some();
    let ctx = ctx.with_presentation(presentation);
    let child = document::render(node, ctx, IcedHost::new(ctx, skin));
    if presentation.matches("") && !automatic {
        return Ok(drag_root(child, skin));
    }
    Ok(Element::new(DragRoot {
        child,
        skin,
        presentation: Some(presentation.clone()),
        ticket: Some(presentation.ready()),
        automatic,
    }))
}
