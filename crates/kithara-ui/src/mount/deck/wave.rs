use crate::{module::WaveStyle, mount::Control, size::SizeSpec, skin::SkinDoc};

/// The track's waveform, zoomed and scrubbed.
pub(crate) struct Wave {
    pub(crate) style: WaveStyle,
}

impl Control for Wave {
    /// Each style is a height the rows it stands in are built to, so a fourth
    /// one names its own number before it renders.
    fn size(&self, skin: &SkinDoc) -> SizeSpec {
        match self.style {
            WaveStyle::Default => skin.wave.default_size,
            WaveStyle::Hero => skin.wave.size,
            WaveStyle::Micro => skin.wave.micro_size,
        }
    }
}

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use bon::Builder;
    use num_traits::cast::AsPrimitive;

    use crate::{
        atoms::wave::{
            face::{Drawn, Wave as Face, cached_extent},
            snapshot::{OverlayData, WaveformData},
        },
        expand::Binding,
        hosts::{
            controls::{Draws, Reading},
            model::derived,
        },
        module::WaveStyle,
        render::{ReadValue, Reads, Skin, Zoom},
    };

    /// The wave as a host draws it, following the endpoint its zoom reads.
    #[derive(Builder)]
    pub(crate) struct Wave<'a> {
        pub(crate) zoom: Option<&'a Binding>,
        pub(crate) style: WaveStyle,
    }

    impl Draws for Wave<'_> {
        type Painter = Face;

        /// A deck with no track loaded still draws its wave: an empty shape in
        /// the frame, and - on the hero wave - the panel saying so.
        fn data(&self, read: Reading<'_>) -> Option<Drawn> {
            Some(Drawn::read(
                self.style,
                read.ctx.wave_zoom(self.zoom),
                read.value,
                &read.ctx,
                read.scope,
            ))
        }

        fn painter(&self, skin: &Skin) -> Face {
            Face::new(self.style, skin)
        }
    }

    impl Drawn {
        /// What a reading shows when there is nothing to show.
        pub(crate) const EM_DASH: &str = "\u{2014}";

        /// Reads deck wave state: shape from its endpoint, playhead, and on hero
        /// waves, adjacent words from scope siblings.
        pub(crate) fn read(
            style: WaveStyle,
            zoom: impl Into<Zoom>,
            value: Option<&ReadValue<'_>>,
            reads: &dyn Reads,
            scope: &str,
        ) -> Self {
            let waveform = match value {
                Some(ReadValue::Waveform(waveform)) => Some(*waveform),
                _ => None,
            };
            let progress = match reads.get(&derived("deck.playback.position_normalized", scope)) {
                Some(ReadValue::Scalar(value)) => {
                    let value: f32 = value.as_();
                    if value.is_finite() { value } else { 0.0 }
                }
                _ => 0.0,
            };
            Self {
                cached: cached_extent(reads, scope, progress),
                overlay: (style == WaveStyle::Hero).then(|| {
                    let bpm = waveform
                        .and_then(|view| view.bpm)
                        .map_or_else(|| Self::EM_DASH.to_owned(), |value| format!("{value:.2}"));
                    OverlayData::read(reads, scope, bpm)
                }),
                progress,
                waveform: waveform.map(WaveformData::from),
                zoom: zoom.into(),
            }
        }
    }
}
