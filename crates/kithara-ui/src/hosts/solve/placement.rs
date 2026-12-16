use super::Size;
use crate::module::TextAlign;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "iced", derive(kithara_derive::Mirror))]
#[cfg_attr(feature = "iced", mirror(from = iced::Alignment))]
pub(crate) enum Alignment {
    Start,
    Center,
    End,
}

#[cfg(feature = "iced")]
impl From<Alignment> for iced::Alignment {
    fn from(value: Alignment) -> Self {
        match value {
            Alignment::Start => Self::Start,
            Alignment::Center => Self::Center,
            Alignment::End => Self::End,
        }
    }
}

pub(crate) const fn alignment(value: TextAlign) -> Alignment {
    match value {
        TextAlign::Start => Alignment::Start,
        TextAlign::Center => Alignment::Center,
        TextAlign::End => Alignment::End,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "iced", derive(kithara_derive::Mirror))]
#[cfg_attr(feature = "iced", mirror(from = iced::Padding))]
pub(crate) struct Padding {
    pub(crate) bottom: f32,
    pub(crate) left: f32,
    pub(crate) right: f32,
    pub(crate) top: f32,
}

impl From<Padding> for Size {
    fn from(padding: Padding) -> Self {
        Self::new(padding.left + padding.right, padding.top + padding.bottom)
    }
}
