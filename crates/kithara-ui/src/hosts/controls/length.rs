//! The box a control asks for, said once and read by both hosts.
//!
//! A painter states its own neutral length in [`PainterLength`]; a control
//! with its own mount keeps its box in the size its skin gives it. Both hosts
//! ask [`declared_box`] before they convert that answer to their own toolkit
//! or measure anything against it, so the same control can never be weighed
//! twice in two places.

use crate::{
    atoms::{
        bar::{brand::Brand, context::Context, fill::Fill, preset::Preset, settings::Settings},
        button::Button,
        chip::Chip,
        chrome::{chevron::ChromeChevron, label::ChromeLabel},
        deck::{clock::Clock, summary::Summary, tempo::Tempo},
        deck_tag::DeckTag,
        design::{
            cell::Cell, crossfader::Crossfader, fader::Fader, meter::Meter, segmented::Segmented,
            select::Select, status_dot::StatusDot, swatch::Swatch,
        },
        icon::glyph::Glyph,
        knob::Knob,
        label::Telemetry,
        nav_item::NavItem,
        painter::ControlPainter,
        picture::{lottie::Lottie, sprite::Sprite},
        pivot::{map::PortalMap, range::Range},
        readout::Readout,
        tab::TabLarge,
        toggle::Binary,
        vu::{StereoMeter, VerticalVu},
        wave::face::Wave,
    },
    expand::ControlSpec,
    hosts::{
        controls::Draws,
        solve::{self, Length, Size},
    },
    mount,
    render::Skin,
    size::{SizeSpec, control_size},
};

pub(crate) trait PainterLength: ControlPainter {
    /// The box it asks for when the skin, rather than the row it sits in,
    /// settles an axis.
    ///
    /// A share of the row is the one length a document cannot state — `Dim` has
    /// no portion, and the portions in this repository all come from the skin —
    /// so it is said once here rather than once per host.
    fn length(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }
}

impl PainterLength for Brand {}

impl PainterLength for Context {}

impl PainterLength for Fill {}

impl PainterLength for Settings {}

impl PainterLength for Chip {}

impl PainterLength for DeckTag {}

impl PainterLength for ChromeChevron {}

impl PainterLength for ChromeLabel {
    fn length(&self) -> Size<Length> {
        Size::new(Length::Shrink, Length::Fill)
    }
}

impl PainterLength for Clock {}

impl PainterLength for Tempo {}

impl PainterLength for Cell {}

impl PainterLength for Crossfader {}

impl PainterLength for Meter {}

impl PainterLength for Segmented {}

impl PainterLength for Select {}

impl PainterLength for Swatch {}

impl PainterLength for Glyph {}

impl PainterLength for Knob {}

impl PainterLength for NavItem {}

impl PainterLength for TabLarge {
    fn length(&self) -> Size<Length> {
        Self::declared_length(self.height())
    }
}

impl PainterLength for Fader {}

impl PainterLength for Button {
    fn length(&self) -> Size<Length> {
        self.declared()
    }
}

impl PainterLength for StatusDot {}

impl PainterLength for Preset {
    fn length(&self) -> Size<Length> {
        self.declared()
    }
}

impl PainterLength for Wave {}

impl PainterLength for Summary {
    fn length(&self) -> Size<Length> {
        let size = self.metrics.summary_size;
        Size::new(solve::length(size.w), solve::length(size.h))
    }
}

impl PainterLength for Telemetry {
    fn length(&self) -> Size<Length> {
        self.declared()
    }
}

impl PainterLength for Lottie {}

impl PainterLength for Sprite {}

impl PainterLength for PortalMap {}

impl PainterLength for Range {}

impl PainterLength for Readout {}

impl PainterLength for Binary {}

impl PainterLength for StereoMeter {}

impl PainterLength for VerticalVu {}

impl Preset {
    pub(crate) fn declared(&self) -> Size<Length> {
        Size::new(
            Length::Fixed(self.metrics.selector_width),
            Length::Fixed(self.metrics.height),
        )
    }
}

impl Button {
    /// The box it asks for. Only the width is its own: every button fills the
    /// height of the row it sits in.
    pub(crate) fn declared(&self) -> Size<Length> {
        Size::new(self.width.length(), Length::Fill)
    }
}

impl Telemetry {
    /// A framed reading fills its row; a bare one is as wide as its digits.
    pub(crate) const fn declared(&self) -> Size<Length> {
        if self.framed {
            Size::new(Length::Fill, Length::Fill)
        } else {
            Size::new(Length::Shrink, Length::Fill)
        }
    }
}

/// The box one mounted control asks for: the control owner's neutral length,
/// with any dimension the document states outright answering over it.
pub(crate) fn declared_box(
    spec: &ControlSpec,
    size: Option<SizeSpec>,
    skin: &Skin,
) -> Size<Length> {
    let intrinsic = mount::controls!(host: spec, Intrinsic { spec, skin });
    size.map_or(intrinsic, |size| {
        Size::new(
            solve::over(size.w, intrinsic.width),
            solve::over(size.h, intrinsic.height),
        )
    })
}

/// Whose answer a control's box is: the painter says it where a control draws
/// itself, and the size its skin gives it where a control has its own mount.
struct Intrinsic<'a> {
    spec: &'a ControlSpec,
    skin: &'a Skin,
}

impl Intrinsic<'_> {
    fn painted<C>(&self, control: &C) -> Size<Length>
    where
        C: Draws,
        C::Painter: PainterLength,
    {
        PainterLength::length(&control.painter(self.skin))
    }

    fn apply<C>(&self, _control: &C) -> Size<Length> {
        solve::declared(control_size(self.spec, self.skin.document()))
    }
}
