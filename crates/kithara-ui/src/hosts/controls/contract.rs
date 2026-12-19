use super::{Grip, IndexEvent};
use crate::{
    atoms::painter::ControlPainter,
    render::{ReadValue, Skin, document::Ctx},
};

/// A control that draws itself: one painter, and the value it paints.
///
/// Declared once, in the control's own file, so what a control looks like
/// cannot differ between the two hosts by construction. Each host mounts it
/// through its own adapter and adds nothing to the picture.
pub(crate) trait Draws {
    type Painter: ControlPainter;

    /// What it draws this frame, or nothing when its endpoint has no value. An
    /// unbound switch is an empty box, not an idle switch.
    fn data(&self, read: Reading<'_>) -> Option<<Self::Painter as ControlPainter>::Data>;

    /// What the pointer means to it where the document says the leaf owns input.
    fn grip(&self, _skin: &Skin, _data: &<Self::Painter as ControlPainter>::Data) -> Grip {
        Grip::None
    }

    fn index_event(&self) -> Option<IndexEvent<<Self::Painter as ControlPainter>::Data>> {
        None
    }

    /// The painter, with the skin already resolved into it.
    fn painter(&self, skin: &Skin) -> Self::Painter;
}

/// What a control is handed when it decides what to draw.
///
/// Values come only through [`Ctx`]. This stops a control from missing
/// host-supplied values such as the frame clock.
///
/// The skin is here and on [`Draws::painter`] because it can supply drawn
/// content, not only styling. Documents name pictures; skins carry them.
#[derive(Clone, Copy)]
pub(crate) struct Reading<'a> {
    pub(crate) skin: &'a Skin,
    pub(crate) scope: &'a str,
    pub(crate) ctx: Ctx<'a, 'a>,
    pub(crate) value: Option<&'a ReadValue<'a>>,
}
