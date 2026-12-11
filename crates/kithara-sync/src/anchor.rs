use std::num::NonZeroU32;

use kithara_signal::{ExponentialApproach, SessionFrame};
use num_traits::cast::ToPrimitive;

/// An invalid session coordinate or coordinate rate.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum CoordinateError {
    /// The supplied coordinate is `NaN` or infinite.
    #[error("coordinate must be finite")]
    NonFinite,
    /// A coordinate rate cannot define an invertible frame relation.
    #[error("coordinate rate must advance by a finite, positive amount per frame")]
    NonInvertibleRate,
}

/// A continuous beat coordinate on the session transport.
#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd, derive_more::Into)]
pub struct SessionBeat(f64);

impl SessionBeat {
    /// Creates a finite session-beat coordinate. Negative beats are valid.
    ///
    /// # Errors
    ///
    /// Returns [`CoordinateError`] when `value` is not finite.
    pub const fn new(value: f64) -> Result<Self, CoordinateError> {
        if value.is_finite() {
            Ok(Self(value))
        } else {
            Err(CoordinateError::NonFinite)
        }
    }
}

impl TryFrom<f64> for SessionBeat {
    type Error = CoordinateError;

    fn try_from(value: f64) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

/// The canonical session-beat <-> session-frame relation, valid from one
/// committed render frame. The transport replaces it on every tempo commit.
#[derive(Clone, Copy, Debug, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(get)]
#[non_exhaustive]
pub struct SessionAnchor {
    /// Returns the session sample rate this anchor counts frames in.
    #[field(get, copy)]
    sample_rate: NonZeroU32,
    /// Returns the session beat playing at [`Self::frame`].
    #[field(get, copy)]
    beat: SessionBeat,
    /// Returns the frame this anchor was established on.
    #[field(get, copy)]
    frame: SessionFrame,
    /// Returns the committed scalar tempo approach.
    #[field(get, copy)]
    approach: ExponentialApproach,
}

impl SessionAnchor {
    const INVERSION_EPSILON: f64 = 1e-15;
    const INVERSION_STEPS: usize = 64;
    /// Beat arithmetic noise, in frames, that still lands on a midpoint tie.
    const MIDPOINT_NOISE_FRAMES: f64 = 1e-6;

    /// Pins `beat` to `frame` at `beats_per_second`.
    ///
    /// # Errors
    ///
    /// Returns [`CoordinateError::NonInvertibleRate`] unless the tempo advances
    /// by a finite, positive amount per output frame.
    pub fn new(
        frame: SessionFrame,
        beat: SessionBeat,
        beats_per_second: f64,
        sample_rate: NonZeroU32,
    ) -> Result<Self, CoordinateError> {
        let beats_per_frame = beats_per_second / f64::from(sample_rate.get());
        if !beats_per_second.is_finite()
            || beats_per_second <= 0.0
            || !beats_per_frame.is_finite()
            || beats_per_frame <= 0.0
        {
            return Err(CoordinateError::NonInvertibleRate);
        }
        Ok(Self {
            sample_rate,
            beat,
            frame,
            approach: ExponentialApproach::new(beats_per_second, beats_per_second, 0.0)
                .ok_or(CoordinateError::NonInvertibleRate)?,
        })
    }

    fn advanced_beats(self, elapsed: f64) -> Result<f64, CoordinateError> {
        self.approach
            .advance(elapsed)
            .ok_or(CoordinateError::NonFinite)
    }

    fn approaching(self) -> bool {
        self.smooth_seconds() > 0.0 && self.target_beats_per_second() != self.beats_per_second()
    }

    /// The session beat playing at `frame`.
    ///
    /// # Errors
    ///
    /// Returns [`CoordinateError`] when the frame is so far from the anchor
    /// that the beat is not representable.
    pub fn beat_at(self, frame: SessionFrame) -> Result<SessionBeat, CoordinateError> {
        if let Some(elapsed) = self.elapsed_seconds(frame) {
            return SessionBeat::new(f64::from(self.beat) + self.advanced_beats(elapsed)?);
        }
        let frames = i64::from(frame)
            .checked_sub(i64::from(self.frame))
            .and_then(|value| value.to_f64())
            .ok_or(CoordinateError::NonFinite)?;
        SessionBeat::new(f64::mul_add(
            frames,
            self.beats_per_frame(),
            f64::from(self.beat),
        ))
    }

    /// Session beats one output frame advances at this tempo.
    #[must_use]
    pub fn beats_per_frame(self) -> f64 {
        self.beats_per_second() / f64::from(self.sample_rate.get())
    }

    /// Seconds from this anchor to a later `frame` while a target is still
    /// approached; frames before the anchor play its starting tempo.
    fn elapsed_seconds(self, frame: SessionFrame) -> Option<f64> {
        if !self.approaching() {
            return None;
        }
        let frames = i64::from(frame)
            .checked_sub(i64::from(self.frame))
            .filter(|value| *value > 0)
            .and_then(|value| value.to_f64())?;
        Some(frames / f64::from(self.sample_rate.get()))
    }

    /// Inverse of [`Self::beat_at`], rounded to the nearest frame.
    ///
    /// # Errors
    ///
    /// Returns [`CoordinateError`] when the frame is not representable.
    pub fn frame_at(self, beat: SessionBeat) -> Result<SessionFrame, CoordinateError> {
        let beats = f64::from(beat) - f64::from(self.beat);
        if self.approaching() && beats > 0.0 {
            return self.ramped_frame_at(beats);
        }
        let frames = (beats / self.beats_per_frame())
            .round()
            .to_i64()
            .ok_or(CoordinateError::NonFinite)?;
        i64::from(self.frame)
            .checked_add(frames)
            .map(SessionFrame::new)
            .ok_or(CoordinateError::NonFinite)
    }

    /// Inverts the monotonic beat integral with bracketed Newton steps.
    /// The endpoint tempos bound the solution; bisection keeps a falling
    /// trajectory's Newton step inside the positive elapsed-time interval.
    fn ramped_frame_at(self, beats: f64) -> Result<SessionFrame, CoordinateError> {
        if !beats.is_finite() {
            return Err(CoordinateError::NonFinite);
        }
        let rate = f64::from(self.sample_rate.get());
        let mut lower = beats / self.beats_per_second().max(self.target_beats_per_second());
        let mut upper = (beats / self.beats_per_second().min(self.target_beats_per_second()))
            .min(i64::MAX.to_f64().ok_or(CoordinateError::NonFinite)? / rate);
        if lower > upper || self.advanced_beats(upper)? < beats {
            return Err(CoordinateError::NonFinite);
        }
        let mut elapsed = lower;
        for _ in 0..Self::INVERSION_STEPS {
            let tempo = self
                .approach
                .rate_at(elapsed)
                .ok_or(CoordinateError::NonFinite)?;
            let residual = self.advanced_beats(elapsed)? - beats;
            let step = residual / tempo;
            if step.abs() < Self::INVERSION_EPSILON {
                break;
            }
            if residual > 0.0 {
                upper = elapsed;
            } else {
                lower = elapsed;
            }
            let next = elapsed - step;
            elapsed = if next > lower && next < upper {
                next
            } else {
                (upper - lower).mul_add(0.5, lower)
            };
        }
        self.round_ramped_frame(beats, elapsed, rate)
    }

    /// Approaches `beats_per_second` from the tempo playing at `frame`, over a
    /// time constant of `smooth_seconds`.
    ///
    /// The beat and the tempo at `frame` are the ones this anchor already
    /// plays, so a target that arrives while an earlier one is still being
    /// approached neither steps the music nor is refused.
    ///
    /// # Errors
    ///
    /// Returns [`CoordinateError`] when the target is not an invertible rate or
    /// the beat at `frame` is not representable.
    pub fn retarget(
        self,
        frame: SessionFrame,
        beats_per_second: f64,
        smooth_seconds: f64,
    ) -> Result<Self, CoordinateError> {
        Self::new(frame, self.beat, beats_per_second, self.sample_rate)?;
        let reached = self.tempo_at(frame);
        let mut next = Self::new(frame, self.beat_at(frame)?, reached, self.sample_rate)?;
        if !beats_per_second.is_finite()
            || beats_per_second <= 0.0
            || !smooth_seconds.is_finite()
            || smooth_seconds < 0.0
        {
            return Err(CoordinateError::NonInvertibleRate);
        }
        next.approach = ExponentialApproach::new(
            if smooth_seconds > 0.0 {
                reached
            } else {
                beats_per_second
            },
            beats_per_second,
            smooth_seconds,
        )
        .ok_or(CoordinateError::NonInvertibleRate)?;
        Ok(next)
    }

    /// Changes the session tempo with its canonical transport approach.
    ///
    /// # Errors
    /// Returns the same coordinate errors as [`Self::retarget`].
    pub fn retarget_tempo(
        self,
        frame: SessionFrame,
        beats_per_second: f64,
    ) -> Result<Self, CoordinateError> {
        self.retarget(frame, beats_per_second, crate::consts::SMOOTH_SECONDS)
    }

    /// Rounds to the nearest frame; a sample-clock midpoint tie within beat
    /// arithmetic noise selects the preceding frame.
    fn round_ramped_frame(
        self,
        beats: f64,
        elapsed: f64,
        rate: f64,
    ) -> Result<SessionFrame, CoordinateError> {
        let tempo = self
            .approach
            .rate_at(elapsed)
            .ok_or(CoordinateError::NonFinite)?;
        let error_frames = ((self.advanced_beats(elapsed)? - beats) / tempo).abs() * rate;
        if !error_frames.is_finite() || error_frames > 0.5 {
            return Err(CoordinateError::NonFinite);
        }
        let mut frames = (elapsed * rate)
            .round()
            .to_i64()
            .ok_or(CoordinateError::NonFinite)?;
        let nearest = frames.to_f64().ok_or(CoordinateError::NonFinite)?;
        let noise = Self::MIDPOINT_NOISE_FRAMES * tempo / rate;
        if frames > 0 && beats <= self.advanced_beats((nearest - 0.5) / rate)? + noise {
            frames -= 1;
        } else if beats > self.advanced_beats((nearest + 0.5) / rate)? + noise {
            frames = frames.checked_add(1).ok_or(CoordinateError::NonFinite)?;
        }
        i64::from(self.frame)
            .checked_add(frames)
            .map(SessionFrame::new)
            .ok_or(CoordinateError::NonFinite)
    }

    /// The tempo playing at `frame`, in beats per second.
    #[must_use]
    pub fn tempo_at(self, frame: SessionFrame) -> f64 {
        let Some(elapsed) = self.elapsed_seconds(frame) else {
            return self.beats_per_second();
        };
        self.approach.rate_at(elapsed).unwrap_or_else(|| {
            unreachable!("validated anchor and finite frame define a finite tempo")
        })
    }

    delegate::delegate! {
        to self.approach {
            /// Tempo at the committed frame, in beats per second.
            #[must_use]
            #[call(initial)]
            pub fn beats_per_second(self) -> f64;
            /// Time constant of the tempo approach, in seconds.
            #[must_use]
            #[call(time_constant)]
            pub fn smooth_seconds(self) -> f64;
            /// Tempo approached by this committed segment, in beats per second.
            #[must_use]
            #[call(target)]
            pub fn target_beats_per_second(self) -> f64;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_signal::SessionFrame;
    use kithara_test_utils::kithara;

    use super::{CoordinateError, SessionAnchor, SessionBeat};
    use crate::consts;

    fn rate() -> NonZeroU32 {
        NonZeroU32::new(consts::RATE).expect("invariant: the fixture rate is non-zero")
    }

    fn beat(value: f64) -> SessionBeat {
        SessionBeat::new(value).expect("invariant: the fixture beat is finite")
    }

    fn anchor_at(frame: i64, at_beat: f64) -> SessionAnchor {
        SessionAnchor::new(
            SessionFrame::new(frame),
            beat(at_beat),
            consts::BEATS_PER_SECOND,
            rate(),
        )
        .expect("invariant: the fixture tempo is a positive rate")
    }

    #[kithara::test]
    fn a_settled_retarget_keeps_one_frame_steps_near_a_half_frame() {
        let anchor = SessionAnchor::new(
            SessionFrame::new(0),
            beat(0.0),
            100.0 / 60.0,
            NonZeroU32::new(48_000).expect("rate"),
        )
        .expect("anchor")
        .retarget_tempo(SessionFrame::new(1_159_167), 2.0)
        .expect("retarget");
        let first = anchor.frame_at(beat(60.0)).expect("entry");
        for offset in [0, 1, 1537, 2047, 2561, 8191, 24_000] {
            let expected = SessionFrame::new(i64::from(first) + i64::from(offset));
            for noise in [-1e-12, 0.0, 1e-12] {
                let at = beat(60.0 + f64::from(offset) / 24_000.0 + noise);
                let frame = anchor.frame_at(at).expect("position");
                assert_eq!(frame, expected, "offset {offset}, noise {noise}");
            }
        }
    }

    #[kithara::test]
    fn frame_at_inverts_beat_at_exactly() {
        let anchor = anchor_at(1_024, 2.5);
        let frame = SessionFrame::new(1_024 + consts::FRAMES_PER_BEAT * 3);

        let round_tripped = anchor
            .beat_at(frame)
            .and_then(|beat| anchor.frame_at(beat))
            .expect("invariant: the round trip stays representable");

        assert_eq!(round_tripped, frame);
    }

    fn frame(value: i64) -> SessionFrame {
        SessionFrame::new(value)
    }

    fn beat_value(anchor: SessionAnchor, at: i64) -> f64 {
        f64::from(
            anchor
                .beat_at(frame(at))
                .expect("invariant: the fixture beat is representable"),
        )
    }

    #[kithara::test]
    fn a_retarget_keeps_the_beat_and_the_tempo_continuous() {
        let ramp = anchor_at(0, 0.0)
            .retarget(frame(0), 3.0, consts::SMOOTH_SECONDS)
            .expect("invariant: the first target is a positive rate");
        let before = (beat_value(ramp, 100), ramp.tempo_at(frame(100)));

        let retargeted = ramp
            .retarget(frame(100), 1.5, consts::SMOOTH_SECONDS)
            .expect("invariant: the second target is a positive rate");

        assert_eq!(beat_value(retargeted, 100), before.0);
        assert_eq!(retargeted.tempo_at(frame(100)), before.1);
        assert!(
            before.1 > consts::BEATS_PER_SECOND && before.1 < 3.0,
            "a retarget mid-ramp starts from the smoothed tempo, got {}",
            before.1
        );
    }

    #[kithara::test]
    fn frames_before_a_retarget_play_the_tempo_it_started_from() {
        let ramp = anchor_at(48_000, 4.0)
            .retarget(frame(48_000), 3.0, consts::SMOOTH_SECONDS)
            .expect("invariant: the target is a positive rate");

        assert_eq!(ramp.tempo_at(frame(0)), consts::BEATS_PER_SECOND);
        assert_eq!(beat_value(ramp, 0), 2.0);
        assert_eq!(
            ramp.frame_at(SessionBeat::new(2.0).expect("invariant: a finite beat")),
            Ok(frame(0))
        );
    }

    #[kithara::test]
    fn a_ramp_beat_is_the_integral_of_its_tempo() {
        let ramp = anchor_at(0, 4.0)
            .retarget(frame(0), 3.0, consts::SMOOTH_SECONDS)
            .expect("invariant: the target is a positive rate");
        let rate = f64::from(consts::RATE);
        let frames = 2_048_i64;
        let integrated = (0..frames)
            .map(|at| (ramp.tempo_at(frame(at)) + ramp.tempo_at(frame(at + 1))) / (2.0 * rate))
            .sum::<f64>();

        let advanced = beat_value(ramp, frames) - beat_value(ramp, 0);

        // The bound is the trapezoid error on the exponential, not a product
        // tolerance: 1e-7 beat is five microns of a frame at this tempo.
        assert!(
            (advanced - integrated).abs() < 1e-7,
            "beat advance {advanced} must equal the integrated tempo {integrated}"
        );
    }

    #[kithara::test]
    fn frame_at_inverts_beat_at_on_a_ramp() {
        let ramp = anchor_at(0, 0.0)
            .retarget(frame(0), 2.5, consts::SMOOTH_SECONDS)
            .expect("invariant: the target is a positive rate");

        for at in [0, 1, 17, 128, 240, 1_000, 48_000] {
            let round_tripped = ramp
                .beat_at(frame(at))
                .and_then(|beat| ramp.frame_at(beat))
                .expect("invariant: the round trip stays representable");
            assert_eq!(round_tripped, frame(at), "frame {at}");
        }
    }

    #[kithara::test]
    fn a_settled_ramp_advances_at_its_target_tempo() {
        let ramp = anchor_at(0, 0.0)
            .retarget(frame(0), 3.0, consts::SMOOTH_SECONDS)
            .expect("invariant: the target is a positive rate");
        let settled = consts::FRAMES_PER_BEAT * 4;

        let advanced =
            beat_value(ramp, settled + consts::FRAMES_PER_BEAT) - beat_value(ramp, settled);

        assert!(
            (advanced - 1.5).abs() < 1e-9,
            "half a second at 3 beats per second advances 1.5 beats, got {advanced}"
        );
    }

    #[kithara::test]
    fn every_retarget_of_a_turning_knob_is_accepted() {
        let mut ramp = anchor_at(0, 0.0);
        for step in 0..64_i64 {
            let target = if step % 2 == 0 { 2.1 } else { 1.9 };
            ramp = ramp
                .retarget(frame(step * 128), target, consts::SMOOTH_SECONDS)
                .expect("invariant: every knob position is a positive rate");
            let tempo = ramp.tempo_at(frame(step * 128));
            assert!(
                (1.9..=consts::BEATS_PER_SECOND.max(2.1)).contains(&tempo),
                "step {step}: tempo {tempo} left the knob range"
            );
        }
    }

    #[kithara::test]
    fn a_tempo_that_is_not_a_positive_rate_is_refused() {
        for refused in [0.0, -2.0, f64::from_bits(1), f64::NAN, f64::INFINITY] {
            assert_eq!(
                SessionAnchor::new(SessionFrame::new(0), beat(0.0), refused, rate()),
                Err(CoordinateError::NonInvertibleRate),
                "tempo {refused} is not an invertible slope",
            );
        }
    }

    #[kithara::test]
    fn ramp_inversion_covers_rising_and_falling_tempo_extremes() {
        for (start, target) in [(1.0 / 60.0, 1_000.0 / 60.0), (1_000.0 / 60.0, 1.0 / 60.0)] {
            let ramp = SessionAnchor::new(frame(0), beat(0.0), start, rate())
                .expect("valid tempo")
                .retarget(frame(0), target, consts::SMOOTH_SECONDS)
                .expect("valid ramp");
            for at in [0, 1, 17, 128, 240, 1_000, 48_000] {
                assert_eq!(
                    ramp.beat_at(frame(at)).and_then(|beat| ramp.frame_at(beat)),
                    Ok(frame(at))
                );
            }
        }
    }

    #[kithara::test]
    fn ramp_inversion_refuses_a_non_finite_integral() {
        let ramp = anchor_at(0, 0.0)
            .retarget(frame(0), 1e308, 1e308)
            .expect("finite positive parameters");
        assert_eq!(ramp.frame_at(beat(10.0)), Err(CoordinateError::NonFinite));
    }
}
