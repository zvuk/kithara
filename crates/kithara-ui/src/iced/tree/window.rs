use iced::{Element, widget};

use super::{drag::drag_root, node::IcedHost};
use crate::{
    compile::{CompiledNode, CompiledUi},
    draw::Unsupported,
    iced::{
        tree::Widget,
        window::{TitleBar, WindowControls},
    },
    ids::InternId,
    module::WindowControlsStyle,
    render::{
        Published, Skin,
        document::{self, Ctx},
    },
};

/// Checks a candidate before the host replaces its live document.
///
/// # Errors
/// Returns the first image operation that Iced cannot draw.
pub fn admit(ui: &CompiledUi) -> Result<(), Unsupported> {
    match ui.art.assets.iced_refusal {
        Some(reason) => Err(reason),
        None => Ok(()),
    }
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
