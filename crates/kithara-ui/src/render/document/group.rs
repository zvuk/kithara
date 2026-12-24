use crate::{
    expand::{Binding, ColorSpec, SurfaceSpec},
    layout::{Axis, FrameCorners, FrameSides},
    module::{MeasureAxis, TextAlign},
    size::SizeSpec,
    skin::ColorRole,
};

/// Resolved toolkit-neutral layout and surface description for a row or column.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Group<'a> {
    pub(super) axis: Axis,
    pub(super) frame_color: ColorRole,
    pub(super) round: FrameCorners,
    pub(super) background: Option<ColorRole>,
    pub(super) background_alpha: Option<f32>,
    pub(super) frame: Option<FrameSides>,
    pub(super) lit: Option<Lit<'a>>,
    pub(super) measure: Option<MeasureAxis>,
    pub(super) size: Option<SizeSpec>,
    pub(super) surface: Option<&'a SurfaceSpec>,
    pub(super) alignment: TextAlign,
    pub(super) frame_width: f32,
    pub(super) gap: f32,
    pub(super) padding_x: f32,
    pub(super) padding_y: f32,
}

impl Group<'_> {
    #[must_use]
    pub const fn alignment(&self) -> TextAlign {
        self.alignment
    }

    #[must_use]
    pub const fn axis(&self) -> Axis {
        self.axis
    }

    #[must_use]
    pub const fn background(&self) -> Option<ColorRole> {
        self.background
    }

    #[must_use]
    pub const fn background_alpha(&self) -> Option<f32> {
        self.background_alpha
    }

    #[must_use]
    pub const fn frame(&self) -> Option<FrameSides> {
        self.frame
    }

    #[must_use]
    pub const fn frame_color(&self) -> ColorRole {
        self.frame_color
    }

    #[must_use]
    pub const fn frame_width(&self) -> f32 {
        self.frame_width
    }

    #[must_use]
    pub const fn gap(&self) -> f32 {
        self.gap
    }

    /// The face this group shows while the flag it names reads true, and the
    /// flag. A group that names no flag has one face and answers `None`.
    #[must_use]
    pub const fn lit(&self) -> Option<Lit<'_>> {
        self.lit
    }

    /// The axis whose room decides which children stand, when they do.
    #[must_use]
    pub const fn measure(&self) -> Option<MeasureAxis> {
        self.measure
    }

    #[must_use]
    pub const fn padding_x(&self) -> f32 {
        self.padding_x
    }

    #[must_use]
    pub const fn padding_y(&self) -> f32 {
        self.padding_y
    }

    /// The window corners this group stands at.
    #[must_use]
    pub const fn round(&self) -> FrameCorners {
        self.round
    }

    #[must_use]
    pub const fn size(&self) -> Option<SizeSpec> {
        self.size
    }

    #[must_use]
    pub const fn surface(&self) -> Option<&SurfaceSpec> {
        self.surface
    }
}

/// The other face of a group, and the flag that decides which one stands.
///
/// Carries the flag, not its reading, because hosts read at different
/// times. Rebuilding hosts read every frame; retained hosts update in
/// place. Passing only a reading freezes the mount face.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Lit<'a> {
    pub(super) flag: &'a Binding,
    pub(super) frame_color: ColorRole,
    pub(super) background: Option<ColorRole>,
    pub(super) background_source: Option<&'a ColorSpec>,
}

impl<'a> Lit<'a> {
    #[must_use]
    pub const fn background(&self) -> Option<ColorRole> {
        self.background
    }

    #[must_use]
    pub const fn background_source(&self) -> Option<&'a ColorSpec> {
        self.background_source
    }

    #[must_use]
    pub const fn flag(&self) -> &'a Binding {
        self.flag
    }

    #[must_use]
    pub const fn frame_color(&self) -> ColorRole {
        self.frame_color
    }
}
