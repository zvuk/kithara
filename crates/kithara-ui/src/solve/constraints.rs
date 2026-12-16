use super::Size;
use crate::size::{Dim, SizeSpec};

#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "iced", derive(kithara_derive::Mirror))]
#[cfg_attr(feature = "iced", mirror(from = iced::Length, into = iced::Length))]
pub(crate) enum Length {
    Fill,
    #[cfg(any(feature = "iced", feature = "masonry", test))]
    FillPortion(u16),
    Shrink,
    Fixed(f32),
}

impl Length {
    pub(crate) const fn fill_factor(self) -> u16 {
        match self {
            Self::Fill => 1,
            #[cfg(any(feature = "iced", feature = "masonry", test))]
            Self::FillPortion(factor) => factor,
            Self::Shrink | Self::Fixed(_) => 0,
        }
    }
}

/// The document's word for an axis in the solver's own vocabulary.
///
/// A range is a fill with a floor: the solver has no word for the floor, so the
/// node that declares one keeps it and the solver is told to fill.
pub(crate) const fn length(dim: Dim) -> Length {
    match dim {
        Dim::Fixed(value) => Length::Fixed(value),
        Dim::Shrink => Length::Shrink,
        Dim::Range { .. } | Dim::Fill => Length::Fill,
    }
}

/// The box a `SizeSpec` composes to in the solver's own vocabulary.
pub(crate) const fn declared(size: SizeSpec) -> Size<Length> {
    Size::new(length(size.w), length(size.h))
}

/// The box one axis turns out to be once the document says how big it is.
///
/// A dimension the document states outright answers for the axis; one that only
/// bounds it keeps the share the control asked for, because a share is the one
/// length a document cannot state and dropping it would flatten every weighted
/// row the skin sized.
#[cfg(any(feature = "iced", feature = "masonry", test))]
pub(crate) const fn over(dim: Dim, intrinsic: Length) -> Length {
    match dim {
        Dim::Fixed(value) => Length::Fixed(value),
        Dim::Shrink => Length::Shrink,
        Dim::Range { .. } => match intrinsic {
            Length::FillPortion(portion) => Length::FillPortion(portion),
            Length::Fill | Length::Shrink | Length::Fixed(_) => Length::Fill,
        },
        Dim::Fill => Length::Fill,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Limits {
    compression: Size<bool>,
    max: Size,
    min: Size,
}

impl Limits {
    pub(crate) const fn new(min: Size, max: Size) -> Self {
        Self::with_compression(min, max, Size::new(false, false))
    }

    pub(crate) const fn compression(self) -> Size<bool> {
        self.compression
    }

    pub(crate) fn height(mut self, height: Length) -> Self {
        match height {
            Length::Shrink => self.compression.height = true,
            Length::Fixed(amount) => {
                let height = amount.min(self.max.height).max(self.min.height);
                self.min.height = height;
                self.max.height = height;
                self.compression.height = false;
            }
            #[cfg(any(feature = "iced", feature = "masonry", test))]
            Length::Fill | Length::FillPortion(_) => {}
            #[cfg(not(any(feature = "iced", feature = "masonry", test)))]
            Length::Fill => {}
        }
        self
    }

    #[cfg(any(feature = "iced", feature = "masonry", test))]
    pub(crate) const fn loose(self) -> Self {
        Self {
            min: Size::ZERO,
            max: self.max,
            compression: self.compression,
        }
    }

    pub(crate) const fn max(self) -> Size {
        self.max
    }

    #[cfg(any(feature = "iced", feature = "masonry", test))]
    pub(crate) const fn min(self) -> Size {
        self.min
    }

    pub(crate) fn resolve(self, width: Length, height: Length, intrinsic: Size) -> Size {
        let width = match width {
            #[cfg(any(feature = "iced", feature = "masonry", test))]
            Length::Fill | Length::FillPortion(_) if !self.compression.width => self.max.width,
            #[cfg(not(any(feature = "iced", feature = "masonry", test)))]
            Length::Fill if !self.compression.width => self.max.width,
            Length::Fixed(amount) => amount.min(self.max.width).max(self.min.width),
            _ => intrinsic.width.min(self.max.width).max(self.min.width),
        };
        let height = match height {
            #[cfg(any(feature = "iced", feature = "masonry", test))]
            Length::Fill | Length::FillPortion(_) if !self.compression.height => self.max.height,
            #[cfg(not(any(feature = "iced", feature = "masonry", test)))]
            Length::Fill if !self.compression.height => self.max.height,
            Length::Fixed(amount) => amount.min(self.max.height).max(self.min.height),
            _ => intrinsic.height.min(self.max.height).max(self.min.height),
        };
        Size::new(width, height)
    }

    pub(crate) fn shrink(self, size: impl Into<Size>) -> Self {
        let size = size.into();
        Self {
            min: Size::new(
                (self.min.width - size.width).max(0.0),
                (self.min.height - size.height).max(0.0),
            ),
            max: Size::new(
                (self.max.width - size.width).max(0.0),
                (self.max.height - size.height).max(0.0),
            ),
            compression: self.compression,
        }
    }

    pub(crate) fn width(mut self, width: Length) -> Self {
        match width {
            Length::Shrink => self.compression.width = true,
            Length::Fixed(amount) => {
                let width = amount.min(self.max.width).max(self.min.width);
                self.min.width = width;
                self.max.width = width;
                self.compression.width = false;
            }
            #[cfg(any(feature = "iced", feature = "masonry", test))]
            Length::Fill | Length::FillPortion(_) => {}
            #[cfg(not(any(feature = "iced", feature = "masonry", test)))]
            Length::Fill => {}
        }
        self
    }

    pub(crate) const fn with_compression(min: Size, max: Size, compression: Size<bool>) -> Self {
        Self {
            compression,
            max,
            min,
        }
    }
}
