use std::{num::NonZeroU128, ops::Range};

use kithara_bufpool::HasPool;
use kithara_platform::sync::Arc;
use kithara_signal::SourceSpan;
use kithara_stretch::{ElasticCapabilities, ElasticError, ElasticRequest};
use kithara_sync::SpeedCurve;
use num_traits::ToPrimitive;

use super::{
    super::trajectory::Trajectory,
    core::WarpRenderer,
    mapping::{fraction, span_speed},
    projected::Projection,
};
use crate::WarpRenderError;

fn cache_frame_within_one(
    span: SourceSpan,
    offset: usize,
    frame: usize,
    current: (u128, NonZeroU128),
) -> Result<bool, ElasticError> {
    let previous = fraction(
        offset
            .checked_add(frame)
            .and_then(|frame| u64::try_from(frame).ok())
            .and_then(|frame| span.source_ratio_at(frame))
            .ok_or(ElasticError::SampleCountOverflow)?,
    );
    let current = fraction(current);
    let difference = previous
        .sub(current)
        .or_else(|| current.sub(previous))
        .ok_or(ElasticError::SampleCountOverflow)?;
    Ok(difference.numerator <= difference.denominator.get())
}

fn cache_piece_matches(
    span: SourceSpan,
    current_span: SourceSpan,
    offset: usize,
    checked: usize,
    piece: usize,
) -> Result<bool, ElasticError> {
    let range = if span.is_affine() && current_span.is_affine() {
        piece..=piece
    } else {
        1..=piece
    };
    for local in range {
        let local_u64 = u64::try_from(local).map_err(|_| ElasticError::SampleCountOverflow)?;
        let current = current_span
            .source_ratio_at(local_u64)
            .ok_or(ElasticError::SampleCountOverflow)?;
        if !cache_frame_within_one(span, offset, checked + local, current)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) struct NativePacket {
    pub(super) source: Range<u64>,
    pub(super) request: ElasticRequest,
    pub(super) audible: u64,
}

impl<S: HasPool<f32>> WarpRenderer<S> {
    /// Takes the speed step `curve` opens with into the law `lead` output frames
    /// before [`Self::set_speed`] applies it, and returns whether the law changed.
    ///
    /// A live native keylock engine reads its law one latency ahead: it renders
    /// through a step known that early, and `set_speed` then keeps the stream.
    /// The step is taken when `lead` meets that latency and the law holds its
    /// speed. `curve` must also open on another native speed, except unity. Any
    /// other step re-primes the engine on its frame. A later call moves the
    /// step; [`Self::reset`] withdraws it.
    ///
    /// # Errors
    /// Returns an error when the stepped law is not representable.
    pub fn anticipate_speed(
        &mut self,
        curve: &SpeedCurve,
        lead: u64,
    ) -> Result<bool, WarpRenderError> {
        let Some(speed) = self.step_ahead(curve, lead)? else {
            return Ok(false);
        };
        let held = self.trajectory.speed()?;
        let mut ahead = self.trajectory.clone();
        ahead.replace(SpeedCurve::Steps(Arc::from([(lead, speed)])))?;
        if !self.can_continue_native(&ahead)? {
            return Ok(false);
        }
        self.speed_ahead = Some(held);
        self.trajectory = ahead;
        self.prepared_quantum = None;
        Ok(true)
    }

    pub(in crate::render) fn can_continue_native(
        &self,
        trajectory: &Trajectory,
    ) -> Result<bool, ElasticError> {
        if !self.native_stream_live() || trajectory.constant_unity() {
            return Ok(false);
        }
        if !self.native_velocity_matches(trajectory)? {
            return Ok(false);
        }
        let Some((start, cached)) = self.native_cached_origin(trajectory)? else {
            return Ok(false);
        };
        let capabilities = self
            .engine
            .as_ref()
            .ok_or(ElasticError::PoolCapacity)?
            .capabilities();
        let Some((_, maximum)) = self.native_rates_at(trajectory, capabilities, true)? else {
            return Ok(false);
        };
        let maximum = self.native_projection_packet(maximum, capabilities)?;
        Ok(self
            .native_packet_plan(trajectory, start, cached, maximum)?
            .is_some())
    }

    fn native_cache_matches(
        &self,
        projection: &Projection,
        trajectory: &Trajectory,
        start: u64,
    ) -> Result<bool, ElasticError> {
        let cached = self.native_cached_frames(projection)?;
        if cached == 0 {
            return Ok(true);
        }
        let Some((from, span)) = projection.cached_span else {
            return Ok(false);
        };
        let Some(offset) = projection
            .offset
            .checked_div(usize::from(self.spec.channels()))
            .ok_or(ElasticError::SampleCountOverflow)?
            .checked_sub(from)
        else {
            return Ok(false);
        };
        if !cache_frame_within_one(
            span,
            offset,
            0,
            trajectory.at_offset(start, self.spec.sample_rate, 0)?,
        )? {
            return Ok(false);
        }
        let mut cursor = trajectory.clone();
        let mut checked = 0;
        while checked < cached {
            let piece = cursor.output_limit(cached - checked);
            let current_span = cursor.span(start, self.spec.sample_rate, piece)?;
            if !cache_piece_matches(span, current_span, offset, checked, piece)? {
                return Ok(false);
            }
            cursor.advance(current_span)?;
            checked += piece;
        }
        Ok(true)
    }

    pub(super) fn native_cached_frames(
        &self,
        projection: &Projection,
    ) -> Result<usize, ElasticError> {
        projection.buffers[0]
            .len()
            .checked_sub(projection.offset)
            .and_then(|samples| samples.checked_div(usize::from(self.spec.channels())))
            .ok_or(ElasticError::SampleCountOverflow)
    }

    fn native_cached_origin(
        &self,
        trajectory: &Trajectory,
    ) -> Result<Option<(u64, usize)>, ElasticError> {
        let Some(projection) = self
            .projection
            .as_ref()
            .filter(|projection| projection.feed.is_some() && projection.audible.is_some())
        else {
            return Ok(None);
        };
        let Some((start, rate)) = self.rendered_source_end else {
            return Ok(None);
        };
        if rate != self.spec.sample_rate
            || !self.native_cache_matches(projection, trajectory, start)?
        {
            return Ok(None);
        }
        Ok(Some((start, self.native_cached_frames(projection)?)))
    }

    /// Geometry of a packet of `frames` outputs starting `output` frames past
    /// `start`. Gives its span from the last law boundary inside the packet,
    /// and that span's packet start frame.
    pub(super) fn native_cached_span(
        &self,
        start: u64,
        output: usize,
        frames: usize,
    ) -> Result<(usize, SourceSpan), ElasticError> {
        let mut cursor = self.trajectory.clone();
        cursor.advance_by(
            start,
            self.spec.sample_rate,
            u64::try_from(output).map_err(|_| ElasticError::SampleCountOverflow)?,
        )?;
        let mut from = 0;
        let mut piece = cursor.output_limit(frames);
        while piece < frames - from {
            cursor.advance_by(
                start,
                self.spec.sample_rate,
                u64::try_from(piece).map_err(|_| ElasticError::SampleCountOverflow)?,
            )?;
            from += piece;
            piece = cursor.output_limit(frames - from);
        }
        Ok((from, cursor.span(start, self.spec.sample_rate, piece)?))
    }

    pub(super) fn native_packet_plan(
        &self,
        trajectory: &Trajectory,
        start: u64,
        output: usize,
        maximum: usize,
    ) -> Result<Option<NativePacket>, ElasticError> {
        let projection = self.projection.as_ref().ok_or(ElasticError::PoolCapacity)?;
        let input = projection.feed.ok_or(ElasticError::EmptySource)?;
        let audible = projection.audible.ok_or(ElasticError::EmptySource)?;
        let capabilities = self
            .engine
            .as_ref()
            .ok_or(ElasticError::PoolCapacity)?
            .capabilities();
        let preferred = crate::consts::NATIVE_CONTROL_PACKET_FRAMES.min(maximum);
        for frames in (preferred..maximum)
            .step_by(crate::consts::NATIVE_CONTROL_PACKET_FRAMES)
            .chain([maximum])
        {
            let boundary = output
                .checked_add(frames)
                .ok_or(ElasticError::SampleCountOverflow)?;
            let end = self.native_boundary_at(trajectory, start, boundary)?;
            let heard = self.native_source_boundary(trajectory, start, boundary)?;
            if let Some(request) =
                self.native_span_request(input..end, audible..heard, frames, capabilities)?
            {
                return Ok(Some(NativePacket {
                    source: input..end,
                    request,
                    audible: heard,
                }));
            }
        }
        Ok(None)
    }

    fn native_request_fits(
        &self,
        request: ElasticRequest,
        capabilities: ElasticCapabilities,
    ) -> Result<bool, ElasticError> {
        let output = request
            .output_frames()
            .to_f64()
            .ok_or(ElasticError::SampleCountOverflow)?;
        let input = request
            .source_frames()
            .to_f64()
            .ok_or(ElasticError::SampleCountOverflow)?;
        let audible = request
            .output_source_frames()
            .to_f64()
            .ok_or(ElasticError::SampleCountOverflow)?;
        let envelope = capabilities.rate_envelope();
        Ok(request.source_frames()
            <= self
                .source_block_frames
                .get()
                .min(capabilities.max_source_frames())
            && request.output_frames() <= capabilities.max_output_frames()
            && envelope.contains_rate(input / output)
            && envelope.contains_rate(audible / output))
    }

    fn native_span_request(
        &self,
        source: Range<u64>,
        audible: Range<u64>,
        output: usize,
        capabilities: ElasticCapabilities,
    ) -> Result<Option<ElasticRequest>, ElasticError> {
        let Some(source_frames) = source
            .end
            .checked_sub(source.start)
            .filter(|frames| *frames > 0)
        else {
            return Ok(None);
        };
        let Some(audible_frames) = audible
            .end
            .checked_sub(audible.start)
            .filter(|frames| *frames > 0)
        else {
            return Ok(None);
        };
        let source_frames =
            usize::try_from(source_frames).map_err(|_| ElasticError::SampleCountOverflow)?;
        let audible_frames =
            usize::try_from(audible_frames).map_err(|_| ElasticError::SampleCountOverflow)?;
        let request = ElasticRequest::new(source_frames, output)?
            .with_output_source_frames(audible_frames)?;
        Ok(self
            .native_request_fits(request, capabilities)?
            .then_some(request))
    }

    fn native_stream_live(&self) -> bool {
        self.active
            && self.mapped_render
            && self.pitch_controls().keylock()
            && self.stretch_target() == (self.current_kind, self.current_pitch_engine)
            && self.terminal_source_end.is_none()
            && self.pending_unity_meta.is_none()
            && !self.backend_transition_pending
            && !self.reset_pending
            && !self.rebuild_pending
    }

    fn native_velocity_matches(&self, trajectory: &Trajectory) -> Result<bool, ElasticError> {
        let speed = trajectory.speed()?.to_bits();
        if speed == self.trajectory.speed()?.to_bits() {
            return Ok(true);
        }
        if !self.unity_retirement_pending() {
            return Ok(false);
        }
        let Some(span) = self
            .projection
            .as_ref()
            .and_then(|projection| projection.cached_span)
            .map(|(_, span)| span)
            .filter(|span| span.is_affine())
        else {
            return Ok(false);
        };
        let held = span_speed(span, 0)?
            .to_f32()
            .ok_or(ElasticError::SampleCountOverflow)?;
        Ok(held.to_bits() == speed)
    }

    /// Whether the engine can still read a step `lead` output frames ahead
    /// that its law does not hold yet.
    fn reads_ahead(&self, lead: u64) -> Result<bool, ElasticError> {
        let latency = u64::try_from(self.engine_latency().get())
            .map_err(|_| ElasticError::SampleCountOverflow)?;
        Ok(self.native_stream_live()
            && lead >= latency
            && (self.speed_ahead.is_some() || self.trajectory.holds_speed())
            && self.trajectory.frames_to_step() != Some(lead))
    }

    /// The speed the law steps to `lead` output frames ahead for `curve`, or
    /// `None` when that step is left to its frame.
    fn step_ahead(&self, curve: &SpeedCurve, lead: u64) -> Result<Option<f32>, ElasticError> {
        if !self.reads_ahead(lead)? {
            return Ok(None);
        }
        let mut next = self.trajectory.clone();
        let Ok(speed) = next.replace(curve.clone()) else {
            return Ok(None);
        };
        let held = self.trajectory.speed()?;
        let capabilities = self
            .engine
            .as_ref()
            .ok_or(ElasticError::PoolCapacity)?
            .capabilities();
        let steps = speed.to_bits() != held.to_bits() && speed.to_bits() != 1.0_f32.to_bits();
        Ok((steps && self.native_rates_at(&next, capabilities, true)?.is_some()).then_some(speed))
    }
}

#[cfg(all(test, feature = "stretch-signalsmith"))]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};

    use kithara_signal::{AudioSpec, ExponentialApproach};
    use kithara_stretch::StretchKind;
    use kithara_sync::SpeedCurve;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{Pitch, Warp, WarpConfig, WarpControls, test_pools::pools};

    #[kithara::test]
    fn native_cache_matches_agrees_with_pointwise_at_offset() {
        let spec = AudioSpec::stereo(NonZeroU32::new(8_000).expect("sr"));
        let controls = WarpControls::builder().pitch(Pitch::HELD).build();
        let cfg = WarpConfig::builder()
            .backend(StretchKind::Signalsmith)
            .controls(controls)
            .build();
        let ch = usize::from(spec.channels());
        let mut renderer = Warp::new((), &cfg).renderer(spec, pools());
        let mut proj = renderer.projection.take().expect("projection");
        proj.buffers[0].ensure_len(128 * ch).expect("len");
        proj.buffers[0].truncate(128 * ch);

        let law = ExponentialApproach::new(1.1, 1.8, 400.0).expect("law");
        let ramp = SpeedCurve::Ramp {
            to: 1.5,
            frames: NonZeroU64::new(64).expect("f"),
        };
        let steps = |pairs: &[(u64, f32)]| SpeedCurve::Steps(pairs.to_vec().into());
        let c1 = [
            ("same", 1.0_f32, SpeedCurve::Constant(1.1)),
            ("close", 1.0, steps(&[(0, 1.1), (60, 1.105)])),
            ("ramp", 1.1, ramp),
            ("approach", 1.1, SpeedCurve::Approach(law)),
            (
                "rejoins_after_interior_drift",
                0.8,
                SpeedCurve::Approach(ExponentialApproach::new(0.8, 1.25, 40.0).expect("law")),
            ),
            ("drifted", 1.0, steps(&[(0, 1.1), (10, 1.6)])),
        ];
        let c2 = [
            ("step_same", 1.0, SpeedCurve::Constant(0.9)),
            ("step_drifted", 1.0, steps(&[(0, 0.9), (8, 1.5)])),
        ];
        for (base, from_span, off, cases) in [
            (SpeedCurve::Constant(1.1), 0usize, 16usize, c1.as_slice()),
            (
                steps(&[(0, 1.1), (40, 1.3), (90, 0.9)]),
                16,
                96,
                c2.as_slice(),
            ),
        ] {
            let mut traj = Trajectory::new(1.0);
            traj.replace(base).expect("base");
            renderer.trajectory = traj;
            let (from, cached) = renderer
                .native_cached_span(1_000, from_span, 128)
                .expect("span");
            proj.offset = off * ch;
            proj.cached_span = Some((from, cached));
            let u = |n| u64::try_from(n).expect("u64");
            let origin = cached.source_ratio_at(u(off - from)).expect("origin");
            for (label, speed, curve) in cases {
                let mut cand = Trajectory::new(*speed);
                cand.replace(curve.clone()).expect("curve");
                cand.reanchor(1_000, spec.sample_rate, origin)
                    .expect("reanchor");
                let actual = renderer
                    .native_cache_matches(&proj, &cand, 1_000)
                    .expect("match");
                let expected = (0..=128 - off).all(|f| {
                    let p = cached.source_ratio_at(u(off - from + f)).expect("p");
                    let c = cand.at_offset(1_000, spec.sample_rate, u(f)).expect("c");
                    (p.0 * c.1.get()).abs_diff(c.0 * p.1.get()) <= p.1.get() * c.1.get()
                });
                assert_eq!(actual, expected, "{label}");
            }
        }
    }

    #[kithara::test]
    fn native_cache_rejects_interior_drift_when_endpoints_agree() {
        let sample_rate = NonZeroU32::new(8_000).expect("sample rate");
        let cached = Trajectory::new(1.1);
        let span = cached.span(1_000, sample_rate, 112).expect("cached span");
        let mut candidate = Trajectory::new(0.8);
        candidate
            .replace(SpeedCurve::Approach(
                ExponentialApproach::new(0.8, 1.25, 40.0).expect("law"),
            ))
            .expect("candidate law");
        candidate
            .reanchor(1_000, sample_rate, span.source_ratio_at(0).expect("origin"))
            .expect("candidate origin");
        let current = candidate
            .span(1_000, sample_rate, 112)
            .expect("candidate span");
        assert!(
            cache_frame_within_one(span, 0, 112, current.source_ratio_at(112).expect("end"))
                .expect("endpoint comparison")
        );
        assert!(!cache_piece_matches(span, current, 0, 0, 112).expect("interior comparison"));
    }

    #[kithara::test]
    fn native_cache_packet_ceiling_respects_prepared_storage() {
        let spec = AudioSpec::stereo(NonZeroU32::new(8_000).expect("sample rate"));
        let config = WarpConfig::builder()
            .backend(StretchKind::Signalsmith)
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
            .source_block_frames(NonZeroUsize::new(65_536).expect("source limit"))
            .build();
        let renderer = Warp::new((), &config).renderer(spec, pools());
        let capabilities = renderer
            .engine
            .as_ref()
            .expect("prepared engine")
            .capabilities();
        let frames = renderer
            .native_projection_packet(0.625, capabilities)
            .expect("packet bound");
        let capacity = renderer
            .projection
            .as_ref()
            .expect("native projection")
            .buffers[0]
            .capacity()
            / usize::from(spec.channels());
        assert!(frames <= capacity);
        assert!(frames <= capabilities.max_output_frames());
        assert!(frames > 480, "prepared storage admits a control bridge");
    }
}
