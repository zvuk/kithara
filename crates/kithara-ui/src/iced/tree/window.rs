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

/// Draws one frame using the host's document context, including its viewport.
#[must_use]
pub fn render<'a>(node: &CompiledNode, ctx: Ctx<'a, '_>, skin: &'a Skin) -> Element<'a, Published> {
    try_render(node, ctx, skin).unwrap_or_else(|error| {
        tracing::error!(%error, "Iced refused the document");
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
    if let Some(reason) = ctx.ui.art.assets.iced_refusal {
        return Err(reason);
    }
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
