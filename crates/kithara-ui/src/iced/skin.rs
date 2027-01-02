use iced::{Border, Color};

use crate::{
    render::skin::Skin,
    skin::{ColorRole, FrameSkin},
};

/// Convert a neutral frame token to an iced border with `skin`.
pub(crate) fn border(skin: &Skin, frame: FrameSkin) -> Border {
    Border {
        color: color(skin, frame.border),
        width: frame.border_width,
        radius: frame.radius.into(),
    }
}

/// Convert a neutral color role to an iced color with `skin`.
pub(crate) fn color(skin: &Skin, role: ColorRole) -> Color {
    skin.rgba(role).into()
}
