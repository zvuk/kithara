#[derive(Debug, Clone, Copy, PartialEq, kithara_derive::Ranged)]
#[ranged(min = -50.0, max = 50.0, default = 0.0, clamp)]
pub(crate) struct TempoPercent(pub(crate) f32);

impl TempoPercent {
    /// The tempo of a track playing at `speed`.
    pub(crate) fn at_speed(speed: f32) -> Self {
        Self::from((speed - 1.0) * 100.0)
    }

    pub(crate) fn speed(self) -> f32 {
        1.0 + self.0 / 100.0
    }
}

#[cfg(test)]
mod tests {
    use super::TempoPercent;

    #[kithara::test]
    fn speed_is_one_percent_per_tempo_point() {
        let speed = |tempo| TempoPercent::from(tempo).speed();

        assert!((speed(0.0) - 1.0).abs() < f32::EPSILON);
        assert!((speed(TempoPercent::MAX.0) - 1.5).abs() < 1e-6);
        assert!((speed(TempoPercent::MIN.0) - 0.5).abs() < 1e-6);
    }

    #[kithara::test]
    fn a_played_speed_is_kept_as_its_tempo() {
        let played = 124.0 / 120.0;
        assert!((TempoPercent::at_speed(played).speed() - played).abs() < 1e-6);
    }

    #[kithara::test]
    fn tempo_percent_clamps_controls_and_rejects_non_finite_documents() {
        assert_eq!(TempoPercent::from(-80.0), TempoPercent::MIN);
        assert_eq!(TempoPercent::from(80.0), TempoPercent::MAX);
        assert_eq!(TempoPercent::from(f32::NAN), TempoPercent::DEFAULT);
        assert!(TempoPercent::checked(f32::INFINITY).is_none());
    }
}
