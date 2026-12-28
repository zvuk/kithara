use kithara_config::Config;

use crate::{Band, consts};

/// How many bands the power measurement splits the spectrum into.
/// Display columns always stay four-band.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BandLayout {
    /// Low, low-mid, high-mid and high, split at the three band edges.
    Four,
    /// The four-band layout with its high band split again at `split_hz`.
    Five { split_hz: f64 },
}

impl BandLayout {
    /// Number of bands the layout measures.
    #[must_use]
    pub const fn bands(self) -> usize {
        match self {
            Self::Four => 4,
            Self::Five { .. } => 5,
        }
    }
}

/// Four-band peak scale and crossover boundaries, and the band layout of power.
#[derive(Config, Clone, Copy, Debug, PartialEq)]
#[config(default, builder(state_mod(vis = "pub")), fields(value, get(copy)))]
#[non_exhaustive]
pub struct AnalysisParams {
    #[config(builder(default = consts::BAND_GAIN))]
    band_gain: [f32; Band::COUNT],
    /// Geometric means of the adjacent four-band EQ centres, in Hz.
    #[config(builder(default = consts::BAND_EDGES_HZ))]
    band_edges_hz: [f64; 3],
    #[config(builder(default = consts::BAND_LAYOUT))]
    layout: BandLayout,
    #[config(builder(default = false))]
    spectrogram: bool,
}

impl AnalysisParams {
    /// Identity of the crossover boundaries and band layout, for cache tags.
    #[must_use]
    pub fn layout_tag(&self) -> String {
        let split = match self.layout {
            BandLayout::Four => None,
            BandLayout::Five { split_hz } => Some(split_hz),
        };
        let mut tag = String::new();
        for edge in self.band_edges_hz.into_iter().chain(split) {
            if !tag.is_empty() {
                tag.push('/');
            }
            tag.push_str(&edge.to_string());
        }
        tag
    }
}
