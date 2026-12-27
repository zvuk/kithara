use std::num::NonZeroU32;

use kithara_command::Seq;
use kithara_signal::{SessionEpoch, SessionFrame};

use super::{PlayerTrack, RtSink};
use crate::{
    bridge::{ParameterCurve, SlotBinding, SlotOutputSnapshot},
    consts::FADE_CHUNK,
    rt::command::parameter::{ManualGlide, ParameterState, ProgramState},
};

/// Applied complete-output amplitude and the inbox-owned program that supplies it.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(super) struct SlotOutput {
    #[field(get, vis = "pub(super)")]
    gain: f64,
    state: ParameterState,
    rendered: usize,
}

impl Default for SlotOutput {
    fn default() -> Self {
        Self {
            gain: 1.0,
            state: ParameterState::default(),
            rendered: 0,
        }
    }
}

impl SlotOutput {
    /// Multiply the combined post-effect PCM before the independent `TrackFade`.
    pub(super) fn apply(
        &mut self,
        curve: Option<&ParameterCurve>,
        start: SessionFrame,
        planes: &mut [&mut [f32]],
        range: std::ops::Range<usize>,
    ) {
        if planes
            .iter()
            .any(|plane| plane.get(range.clone()).is_none())
        {
            return;
        }
        if curve.is_none() && self.state.manual.is_none() && self.gain == 1.0 {
            return;
        }
        for from in range.clone().step_by(FADE_CHUNK) {
            let end = range.end.min(from.saturating_add(FADE_CHUNK));
            let frames = end - from;
            let mut values = [self.gain; FADE_CHUNK];
            if let Some(curve) = curve {
                let at = SessionFrame::new(
                    i64::from(start).saturating_add(i64::try_from(from).unwrap_or(i64::MAX)),
                );
                self.state.write(curve, at, &mut values[..frames]);
            } else if let Some(manual) = &mut self.state.manual {
                manual.write(&mut values[..frames]);
                self.rendered += frames;
            }
            if let Some(value) = values.get(frames.saturating_sub(1)) {
                self.gain = *value;
            }
            let mut gains = [0.0; FADE_CHUNK];
            kithara_dsp::narrow_f64(&values[..frames], &mut gains[..frames]);
            for plane in &mut *planes {
                if let Some(samples) = plane.get_mut(from..end) {
                    kithara_dsp::multiply_in_place(samples, &gains[..frames]);
                }
            }
        }
    }

    pub(super) fn advance_manual(&mut self, frames: usize) {
        let Some(manual) = &mut self.state.manual else {
            return;
        };
        for _ in self.rendered..frames {
            if manual.smoother.has_settled() {
                break;
            }
            manual.smoother.next_smoothed();
            manual.smoother.settle();
        }
        self.rendered = 0;
        self.gain = manual.smoother.current_value();
        if manual.smoother.has_settled() {
            self.state.manual = None;
        }
    }

    pub(super) fn update_sample_rate(&mut self, rate: NonZeroU32) {
        if let Some(manual) = &mut self.state.manual {
            manual.smoother.update_sample_rate(rate);
        }
    }

    pub(super) fn authority(&self) -> Option<Seq> {
        self.state.authority
    }

    pub(super) fn cancel(&mut self) -> Option<Seq> {
        let previous = self.active();
        self.state.program = ProgramState::Manual;
        self.state.origin = None;
        previous
    }

    /// Retire only custody; the last applied amplitude remains authoritative.
    pub(super) fn finish(&mut self) -> Option<Seq> {
        let seq = self.active()?;
        self.state.program = ProgramState::Held(seq);
        Some(seq)
    }

    fn observe(&mut self, curve: &ParameterCurve, at: SessionFrame) {
        if at >= curve.start() {
            let mut value = [self.gain];
            self.state.write(curve, at, &mut value);
            self.gain = value[0];
        }
    }

    pub(super) fn replace(&mut self, seq: Seq) -> Option<Seq> {
        let previous = self.active();
        self.state.begin(seq);
        previous
    }

    pub(super) fn revoke(&mut self, seq: Seq) -> Option<Seq> {
        self.state.manual = None;
        self.rendered = 0;
        self.state.authority = Some(seq);
        self.cancel()
    }

    delegate::delegate! {
        to self.state.program {
            #[call(applied)]
            pub(super) fn program(&self) -> Option<Seq>;
            pub(super) fn active(&self) -> Option<Seq>;
        }
    }
}

impl PlayerTrack {
    pub(in crate::rt) fn advance_output(
        &mut self,
        curve: &ParameterCurve,
        at: SessionFrame,
    ) -> Option<Seq> {
        self.output.observe(curve, at);
        (curve.end() <= at).then(|| self.output.finish()).flatten()
    }

    pub(in crate::rt) fn begin_output(&mut self, seq: Seq) {
        assert!(
            self.output.replace(seq).is_none(),
            "the previous output program was retired"
        );
    }

    pub(in crate::rt) fn cancel_output(
        &mut self,
        curve: Option<&ParameterCurve>,
        at: SessionFrame,
    ) -> Option<Seq> {
        if let Some(curve) = curve {
            self.output.observe(curve, at);
        }
        self.output.cancel()
    }

    pub(in crate::rt) fn manual_output(&mut self, seq: Seq, target: f64, rate: NonZeroU32) {
        self.output.revoke(seq);
        self.output.state.manual = Some(ManualGlide::native(self.output.gain, target, rate));
    }

    pub(in crate::rt) fn output_program(&self) -> Option<Seq> {
        self.output.active()
    }

    pub(in crate::rt) fn output_snapshot(&self) -> SlotOutputSnapshot {
        SlotOutputSnapshot::new(
            self.output.gain(),
            self.output.program(),
            self.output.authority(),
        )
    }

    pub(in crate::rt) fn poll_output_end(
        &mut self,
        offset: Option<usize>,
        budget: &mut usize,
        sink: &mut RtSink<'_>,
        curve: Option<&ParameterCurve>,
    ) -> Option<Seq> {
        let offset = offset?;
        if !self.poll_end(offset, budget, sink) {
            return None;
        }
        self.cancel_output(curve, sink.at(offset))
    }

    pub(in crate::rt) fn revoke_output(
        &mut self,
        seq: Seq,
        curve: Option<&ParameterCurve>,
        at: SessionFrame,
    ) -> Option<Seq> {
        if let Some(curve) = curve {
            self.output.observe(curve, at);
        }
        self.output.revoke(seq)
    }

    pub(in crate::rt) fn supersede_output(
        &mut self,
        curve: Option<&ParameterCurve>,
        at: SessionFrame,
    ) -> Option<Seq> {
        let curve = curve?;
        let output = &mut self.output;
        output.gain = output.state.takeover_value(curve, at, output.gain);
        let previous = output.cancel();
        output.state.origin = Some((at, output.gain));
        previous
    }

    pub(in crate::rt) fn slot_binding(&self, epoch: SessionEpoch) -> Option<SlotBinding> {
        Some(SlotBinding::new(
            self.item_id,
            self.attachment?,
            self.segment(),
            epoch,
        ))
    }
}

#[cfg(test)]
mod tests {
    use kithara_dsp::curve::CurveShape;
    use kithara_test_utils::kithara;
    use num_traits::ToPrimitive;

    use super::*;
    use crate::bridge::ParameterKnot;

    #[kithara::test]
    fn complete_output_cubic_copies_boundaries_and_survives_subdivision() {
        let origin = (1_i64 << 40) + 3;
        let curve = ParameterCurve::new(vec![
            ParameterKnot::new(
                SessionFrame::new(origin + 2),
                1.0,
                CurveShape::cubic(0.0, 1.0).expect("S shape"),
            )
            .expect("unity knot"),
            ParameterKnot::new(SessionFrame::new(origin + 10), 0.0, CurveShape::HOLD)
                .expect("mute knot"),
        ])
        .expect("ordered curve");
        let expected = [
            1.0, 1.0, 1.0, 0.95703125, 0.84375, 0.68359375, 0.5, 0.31640625, 0.15625, 0.04296875,
            0.0, 0.0, 0.0,
        ];
        for block in [1, 3, 7, 13] {
            let mut output = SlotOutput::default();
            let mut left = [0.5; 13];
            let mut right = [-0.25; 13];
            for from in (0..left.len()).step_by(block) {
                output.apply(
                    Some(&curve),
                    SessionFrame::new(origin),
                    &mut [&mut left, &mut right],
                    from..(from + block).min(13),
                );
            }
            for ((left, right), gain) in left.into_iter().zip(right).zip(expected) {
                assert_eq!(left, 0.5 * gain);
                assert_eq!(right, -0.25 * gain);
            }
            assert_eq!(output.gain(), 0.0);
        }
    }

    #[kithara::test]
    fn long_output_curves_use_integer_frames_across_callback_boundaries() {
        let origin = (1_i64 << 40) + 19;
        let duration = (1_u64 << 25) + 3;
        let curve = ParameterCurve::new(vec![
            ParameterKnot::new(SessionFrame::new(origin), 0.75, CurveShape::LINEAR)
                .expect("positive initial gain"),
            ParameterKnot::new(
                SessionFrame::new(origin + i64::try_from(duration).expect("fixture duration")),
                0.25,
                CurveShape::HOLD,
            )
            .expect("terminal gain"),
        ])
        .expect("long ordered curve");
        for window in [0, (1 << 24) - 3, duration - 3] {
            let expected: Vec<_> = (0..7_u64)
                .map(|index| {
                    let frame = window + index;
                    let gain = if frame >= duration {
                        0.25
                    } else {
                        0.75 - 0.5
                            * (frame.to_f64().expect("finite frame")
                                / duration.to_f64().expect("finite duration"))
                    };
                    gain.to_f32().expect("bounded amplitude")
                })
                .collect();
            for block in [1, 3, 7] {
                let mut output = SlotOutput::default();
                let (mut left, mut right) = ([0.5_f32; 7], [-0.25_f32; 7]);
                for from in (0..7).step_by(block) {
                    let end = (from + block).min(7);
                    let offset = window + u64::try_from(from).expect("small offset");
                    let start =
                        SessionFrame::new(origin + i64::try_from(offset).expect("local frame"));
                    output.apply(
                        Some(&curve),
                        start,
                        &mut [&mut left[from..end], &mut right[from..end]],
                        0..end - from,
                    );
                }
                for ((left, right), gain) in left.into_iter().zip(right).zip(&expected) {
                    assert_eq!(left.to_bits(), (0.5_f32 * gain).to_bits());
                    assert_eq!(right.to_bits(), (-0.25_f32 * gain).to_bits());
                }
            }
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Law {
        Hold,
        Linear,
        Cubic(f64, f64),
    }

    /// The scalar segment law in its fixed f64 operation order.
    fn scalar_gain(law: Law, [left, right]: [f64; 2], time: f64) -> f64 {
        let progress = match law {
            Law::Hold => 0.0,
            Law::Linear => time,
            Law::Cubic(first, second) => {
                let remaining = 1.0 - time;
                let a = 3.0 * remaining * remaining * time * first;
                let b = 3.0 * remaining * time * time * second;
                ((a + b) + time * time * time).clamp(0.0, 1.0)
            }
        };
        if time >= 1.0 {
            right
        } else if time <= 0.0 || left == right || progress == 0.0 {
            left
        } else if progress == 1.0 {
            right
        } else {
            left + (right - left) * progress
        }
    }

    fn seqs() -> [Seq; 2] {
        use kithara_command::{Batch, ChannelConfig, When, channel};

        let (mut sender, _inbox) =
            channel::<crate::bridge::DeckProtocol>(ChannelConfig::builder().build());
        [(); 2].map(|()| {
            sender
                .send(
                    When::Next,
                    Batch {
                        basis: Vec::new(),
                        commands: Vec::new(),
                    },
                )
                .expect("fixture sequence")
        })
    }

    #[kithara::test]
    fn long_odd_tails_match_the_scalar_law_for_every_shape_and_direction() {
        let origin = (1_i64 << 40) + 5;
        let chunk = u64::try_from(FADE_CHUNK).expect("chunk frames");
        let duration = (1_u64 << 24) + 2 * chunk + 5;
        let frames = 2 * FADE_CHUNK + 7;
        for (shape, law) in [
            (CurveShape::HOLD, Law::Hold),
            (CurveShape::LINEAR, Law::Linear),
            (
                CurveShape::cubic(0.2, 0.6).expect("bounded cubic"),
                Law::Cubic(0.2, 0.6),
            ),
        ] {
            for endpoints in [[0.9, 0.1], [0.1, 0.9], [0.3, 0.3]] {
                let curve = ParameterCurve::new(vec![
                    ParameterKnot::new(SessionFrame::new(origin), endpoints[0], shape)
                        .expect("initial gain"),
                    ParameterKnot::new(
                        SessionFrame::new(origin + i64::try_from(duration).expect("duration")),
                        endpoints[1],
                        CurveShape::HOLD,
                    )
                    .expect("terminal gain"),
                ])
                .expect("long ordered curve");
                for window in [0, (1 << 24) - 3, duration - chunk - 2] {
                    let expected: Vec<_> = (0..frames)
                        .map(|index| {
                            let frame = window + u64::try_from(index).expect("small index");
                            let time = frame.to_f64().expect("finite frame")
                                / duration.to_f64().expect("finite duration");
                            let gain = scalar_gain(law, endpoints, time)
                                .to_f32()
                                .expect("bounded amplitude");
                            [(0.5_f32 * gain).to_bits(), (-0.25_f32 * gain).to_bits()]
                        })
                        .collect();
                    for block in [1, 7, FADE_CHUNK + 3, frames] {
                        let mut output = SlotOutput::default();
                        let mut left = vec![0.5_f32; frames];
                        let mut right = vec![-0.25_f32; frames];
                        for from in (0..frames).step_by(block) {
                            let end = (from + block).min(frames);
                            let offset = window + u64::try_from(from).expect("small offset");
                            let start = SessionFrame::new(
                                origin + i64::try_from(offset).expect("local frame"),
                            );
                            output.apply(
                                Some(&curve),
                                start,
                                &mut [&mut left[from..end], &mut right[from..end]],
                                0..end - from,
                            );
                        }
                        let actual: Vec<_> = left
                            .iter()
                            .zip(&right)
                            .map(|(left, right)| [left.to_bits(), right.to_bits()])
                            .collect();
                        assert_eq!(
                            actual, expected,
                            "{law:?} {endpoints:?} window {window} block {block}"
                        );
                    }
                }
            }
        }
    }

    #[kithara::test]
    fn replacement_and_cancellation_never_apply_a_revoked_suffix() {
        let origin = (1_i64 << 40) + 11;
        let knot = |at: i64, value: f64, shape: CurveShape| {
            ParameterKnot::new(SessionFrame::new(origin + at), value, shape).expect("finite knot")
        };
        let first = ParameterCurve::new(vec![
            knot(0, 1.0, CurveShape::LINEAR),
            knot(64, 0.0, CurveShape::HOLD),
        ])
        .expect("first program");
        let second = ParameterCurve::new(vec![
            knot(13, 0.25, CurveShape::cubic(1.0, 1.0).expect("ease out")),
            knot(29, 0.75, CurveShape::HOLD),
        ])
        .expect("replacement program");
        let [old, new] = seqs();
        let mut output = SlotOutput::default();
        let mut samples = [0.5_f32; 64];
        assert_eq!(output.replace(old), None);
        output.apply(
            Some(&first),
            SessionFrame::new(origin),
            &mut [&mut samples],
            0..13,
        );
        assert_eq!(output.program(), Some(old));
        assert_eq!(output.replace(new), Some(old));
        output.apply(
            Some(&second),
            SessionFrame::new(origin),
            &mut [&mut samples],
            13..40,
        );
        assert_eq!(output.program(), Some(new));
        assert_eq!(output.cancel(), Some(new));
        output.apply(None, SessionFrame::new(origin), &mut [&mut samples], 40..64);
        assert_eq!((output.program(), output.active()), (None, None));
        assert_eq!(output.gain(), 0.75);
        for (frame, sample) in samples.iter().enumerate() {
            let at = frame.to_f64().expect("small frame");
            let gain = match frame {
                0..13 => scalar_gain(Law::Linear, [1.0, 0.0], at / 64.0),
                13..29 => scalar_gain(Law::Cubic(1.0, 1.0), [0.25, 0.75], (at - 13.0) / 16.0),
                _ => 0.75,
            };
            let gain = gain.to_f32().expect("bounded amplitude");
            assert_eq!(
                sample.to_bits(),
                (0.5_f32 * gain).to_bits(),
                "frame {frame}"
            );
        }
    }
}
