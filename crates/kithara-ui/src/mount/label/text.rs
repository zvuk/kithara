use crate::{
    module::TextStyle,
    mount::Control,
    size::{Dim, SizeSpec},
    skin::SkinDoc,
};

/// A run of text the document supplies or reads.
pub(crate) struct Text {
    pub(crate) style: TextStyle,
}

impl Control for Text {
    fn size(&self, skin: &SkinDoc) -> SizeSpec {
        match self.style {
            TextStyle::VisFooter => SizeSpec::new(Dim::Fill, Dim::Fixed(skin.vis.footer_height)),
            TextStyle::VisMeta | TextStyle::VisTitle => {
                SizeSpec::new(Dim::Fill, Dim::Fixed(skin.vis.header_height))
            }
            TextStyle::BrandSmall
            | TextStyle::Caption
            | TextStyle::KnobCaption
            | TextStyle::Mono
            | TextStyle::Picker
            | TextStyle::PivotArrow
            | TextStyle::PivotDuration
            | TextStyle::PivotFooter
            | TextStyle::PivotLabel
            | TextStyle::PivotRatio
            | TextStyle::PivotSmall
            | TextStyle::PivotTitle
            | TextStyle::PivotTrackArtist
            | TextStyle::PivotTrackTitle
            | TextStyle::PivotValue
            | TextStyle::State => SizeSpec::new(Dim::Shrink, Dim::Shrink),
            TextStyle::Body
            | TextStyle::Brand
            | TextStyle::Cell
            | TextStyle::ModuleTitle
            | TextStyle::TrackTitle
            | TextStyle::Telemetry
            | TextStyle::MicroLabel
            | TextStyle::Note
            | TextStyle::Section
            | TextStyle::WindowTitle => skin.text.size,
        }
    }
}

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use bon::Builder;
    use kithara_ui_shaping::Elision;

    use crate::{
        draw::Rect,
        expand::{Binding, ColorSpec},
        ids::InternId,
        module::{TextAlign, TextStyle},
        skin::{ColorRole, FontFamily, FontWeight},
    };

    /// The run as a host draws it: what it says, and how it is dressed.
    #[derive(Builder)]
    pub(crate) struct Text<'a> {
        pub(crate) elide: Option<Elision>,
        pub(crate) active: Option<&'a Binding>,
        pub(crate) hide_when_active: bool,
        pub(crate) active_color: Option<ColorRole>,
        pub(crate) color: Option<&'a ColorSpec>,
        pub(crate) font: Option<FontFamily>,
        pub(crate) label: Option<InternId>,
        pub(crate) weight: Option<FontWeight>,
        pub(crate) align: TextAlign,
        pub(crate) style: TextStyle,
    }

    pub(crate) fn text_x(align: TextAlign, bounds: Rect, width: f32, padding_x: f32) -> f32 {
        let free = (bounds.w - padding_x * 2.0 - width).max(0.0);
        bounds.x
            + padding_x
            + match align {
                TextAlign::Start => 0.0,
                TextAlign::Center => free / 2.0,
                TextAlign::End => free,
            }
    }
}
