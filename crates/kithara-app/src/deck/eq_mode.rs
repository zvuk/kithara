use kithara::effects::{
    GainDb,
    eq::{EqBandConfig, generate_log_spaced_bands},
};

/// EQ topology shared by every deck and its player graph.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum EqMode {
    #[default]
    ThreeBand,
    FourBand,
}

impl From<usize> for EqMode {
    fn from(count: usize) -> Self {
        if count == Self::FourBand.bands().len() {
            Self::FourBand
        } else {
            Self::ThreeBand
        }
    }
}

impl EqMode {
    const FOUR_BANDS: [&str; 4] = ["low", "low_mid", "high_mid", "high"];
    const THREE_BANDS: [&str; 3] = ["low", "mid", "high"];

    #[must_use]
    pub(crate) fn band(self, name: &str) -> Option<usize> {
        self.bands().iter().position(|band| *band == name)
    }

    #[must_use]
    pub(crate) const fn bands(self) -> &'static [&'static str] {
        match self {
            Self::ThreeBand => &Self::THREE_BANDS,
            Self::FourBand => &Self::FOUR_BANDS,
        }
    }

    #[must_use]
    pub(crate) fn layout(self, gains: &[GainDb]) -> Vec<EqBandConfig> {
        let mut layout = generate_log_spaced_bands(self.bands().len());

        for (band, gain) in layout.iter_mut().zip(gains) {
            band.set_gain_db(*gain);
        }

        layout
    }

    #[must_use]
    pub(crate) fn remap(self, next: Self, gains: &[GainDb]) -> Option<Vec<GainDb>> {
        match (self, next, gains) {
            (Self::ThreeBand, Self::FourBand, [low, mid, high]) => {
                Some(vec![*low, *mid, *mid, *high])
            }
            (Self::FourBand, Self::ThreeBand, [low, low_mid, high_mid, high]) => {
                Some(vec![*low, midpoint(*low_mid, *high_mid), *high])
            }
            _ => None,
        }
    }
}

/// The gain halfway between two bands, for the four-to-three fold where two
/// mids collapse into one.
fn midpoint(low: GainDb, high: GainDb) -> GainDb {
    GainDb::from(f32::from(low).midpoint(f32::from(high)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[kithara::test(native)]
    fn eq_mode_maps_the_middle_band_without_moving_the_outer_bands() {
        let four = EqMode::ThreeBand
            .remap(EqMode::FourBand, &[-6.0f32, 2.0, 5.0].map(GainDb::from))
            .unwrap();
        assert_eq!(four, [-6.0f32, 2.0, 2.0, 5.0].map(GainDb::from));

        let three = EqMode::FourBand
            .remap(
                EqMode::ThreeBand,
                &[-6.0f32, -2.0, 4.0, 5.0].map(GainDb::from),
            )
            .unwrap();
        assert_eq!(three, [-6.0f32, 1.0, 5.0].map(GainDb::from));
    }
}
