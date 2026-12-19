use std::{
    num::{NonZeroU32, NonZeroU64, NonZeroUsize},
    ops::Range,
};

use kithara::{
    events::TrackId,
    signal::{AudioChunk, AudioChunkInfo, SourceSpan},
    sync::SpeedCurve,
    warp::{Warp, WarpCapabilities, WarpConfig, WarpRenderError},
};
use kithara_integration_tests::{
    offline::linked::LinkObservation,
    source_geometry::{Capture, Interval},
};
use kithara::render::bridge::SlotMark;
use kithara_test_fixtures::reference::AudioReference;
use kithara_test_utils::bufpool::{pools, sample_buffer};
use num_traits::ToPrimitive;

use super::{analytic_parts, applied_curves, reference::DecodedCapture};

type CurveChanges = Vec<(i64, SpeedCurve)>;

fn replay_program(
    curves: &[(i64, SpeedCurve)],
    retained: Range<i64>,
) -> Result<(SpeedCurve, CurveChanges), String> {
    let (at, active) = curves
        .iter()
        .filter(|(at, _)| *at <= retained.start)
        .max_by_key(|(at, _)| *at)
        .ok_or_else(|| "source entry has no active speed law".to_owned())?;
    let elapsed = u64::try_from(retained.start - at).map_err(|error| error.to_string())?;
    let parts = analytic_parts(active)?;
    let index = parts
        .iter()
        .rposition(|(at, _)| *at <= elapsed)
        .ok_or_else(|| "source entry has no active speed law".to_owned())?;
    let resumed = parts[index]
        .1
        .resumed(elapsed - parts[index].0)
        .ok_or_else(|| "source entry cannot resume its speed law".to_owned())?;
    let mut initial = vec![(0, resumed)];
    initial.extend(
        parts[index + 1..]
            .iter()
            .map(|(at, law)| (at - elapsed, *law)),
    );
    let changes = curves
        .iter()
        .filter(|(at, _)| *at > retained.start && *at < retained.end)
        .cloned()
        .collect();
    Ok((SpeedCurve::ApproachSteps(initial.into()), changes))
}

/// A sealed source, applied-law and native-window snapshot for key-lock PCM validation.
pub(in super::super) struct KeylockReference {
    decoded: DecodedCapture,
    expected_source: AudioReference,
    config: WarpConfig,
    entry: Interval,
    start: i64,
    retained: Range<i64>,
    initial_curve: SpeedCurve,
    changes: CurveChanges,
}

impl KeylockReference {
    /// Retain the declared landing and resume its law at that same Host frame.
    pub(in super::super) fn new(
        observation: &LinkObservation,
        item: TrackId,
        mark: SlotMark,
        capture: &Capture,
        retained: Range<i64>,
        source: (DecodedCapture, AudioReference),
        config: &WarpConfig,
    ) -> Result<Self, String> {
        if !config.controls().pitch().keylock()
            || !config
                .backend()
                .capabilities()
                .contains(WarpCapabilities::KEYLOCK)
        {
            return Err(
                "key-lock reference requires an effective key-lock backend and controls".to_owned(),
            );
        }
        let rate =
            NonZeroU32::new(capture.sample_rate).ok_or_else(|| "source rate is zero".to_owned())?;
        let applied = applied_curves(observation, item, mark, rate)?;
        let entry = applied
            .iter()
            .filter_map(|applied| {
                applied
                    .command
                    .landing
                    .map(|(_, at)| (i64::from(at), applied))
            })
            .filter(|(at, _)| *at <= retained.start)
            .max_by_key(|(at, _)| *at)
            .ok_or_else(|| {
                "key-lock source has no declared entry before the retained window".to_owned()
            })?;
        let start = entry.0;
        if applied.iter().any(|applied| {
            applied
                .command
                .landing
                .is_some_and(|(_, at)| i64::from(at) > start && i64::from(at) < retained.end)
        }) {
            return Err("key-lock replay window crosses another source entry".to_owned());
        }
        let curves: Vec<_> = applied
            .iter()
            .map(|applied| (i64::from(applied.at), applied.command.curve.clone()))
            .collect();
        let (initial_curve, changes) = replay_program(&curves, start..retained.end)?;
        let initial_speed = analytic_parts(&initial_curve)?[0]
            .1
            .rate_at(0.0)
            .and_then(|rate| rate.to_f32())
            .ok_or_else(|| "source entry speed is undefined".to_owned())?;
        let native = capture.trajectory(start..retained.end)?;
        let first = *native
            .first_key_value()
            .ok_or_else(|| "key-lock source history is empty".to_owned())?
            .1;
        if native.values().any(|interval| {
            interval.identity != first.identity || interval.segment != mark.lane.segment.get()
        }) {
            return Err("key-lock replay crosses another source identity or segment".to_owned());
        }
        let config = config.starting_at(initial_speed, config.controls());
        let (decoded, expected_source) = source;
        Ok(Self {
            decoded,
            expected_source,
            config,
            entry: first,
            start,
            retained,
            initial_curve,
            changes,
        })
    }

    /// Require exact PCM and reject phase or tempo changes under unchanged native geometry.
    pub(in super::super) fn check(
        actual: &[f32],
        expected: &[f32],
        sample_rate: u32,
        tempo: f64,
    ) -> Result<(), String> {
        super::compare_pcm(actual, expected)?;
        if !expected.iter().any(|sample| *sample != 0.0) {
            return Err("key-lock reference is silent".to_owned());
        }
        if !actual.len().is_multiple_of(2) {
            return Err("key-lock reference requires complete stereo frames".to_owned());
        }
        let period = f64::from(sample_rate) * 60.0 / tempo;
        let beat = period
            .round()
            .to_usize()
            .filter(|frames| *frames > 0)
            .ok_or_else(|| "key-lock reference needs a positive finite beat period".to_owned())?;
        let bar = (period * 4.0)
            .round()
            .to_usize()
            .ok_or_else(|| "key-lock bar period exceeds the reference domain".to_owned())?;
        for (label, frames) in [("one frame", 1), ("one beat", beat), ("one bar", bar)] {
            let samples = frames
                .checked_mul(2)
                .ok_or_else(|| "key-lock negative control size overflows".to_owned())?;
            if samples >= actual.len()
                || super::compare_pcm(&actual[samples..], &expected[..expected.len() - samples])
                    .is_ok()
            {
                return Err(format!(
                    "key-lock reference cannot reject {label} of PCM shift with unchanged native geometry"
                ));
            }
        }
        let wrong_tempo: Vec<_> = (0..actual.len() / 2)
            .flat_map(|frame| actual[frame / 2 * 2..frame / 2 * 2 + 2].iter().copied())
            .collect();
        if super::compare_pcm(&wrong_tempo, expected).is_ok() {
            return Err(
                "key-lock reference cannot reject half-tempo PCM with unchanged native geometry"
                    .to_owned(),
            );
        }
        Ok(())
    }

    /// Describe the sealed input domain and replay configuration.
    pub(in super::super) fn evidence(&self) -> serde_json::Value {
        serde_json::json!({
            "source": format!("{:?}", self.entry.identity),
            "source_entry": self.start,
            "retained_start": self.retained.start,
            "retained_end": self.retained.end,
            "curve": format!("{:?}", self.initial_curve),
            "decoded_chunks": self.decoded.chunks.len(),
            "fixture_frames": self.expected_source.presentation_frames.map(NonZeroU64::get),
            "backend": self.config.backend().to_string(),
            "keylock": self.config.controls().pitch().keylock(),
            "quantum": self.config.render_quantum_frames().map(NonZeroUsize::get),
        })
    }

    fn meta(
        &self,
        decoded: &DecodedCapture,
        cursor: u64,
        frames: usize,
    ) -> Result<AudioChunkInfo, String> {
        let chunk = decoded.chunk(self.entry.identity, cursor)?.0;
        let basis = chunk
            .source_geometry()
            .ok_or_else(|| "source replay input has no basis".to_owned())?;
        let span = SourceSpan::new(
            cursor,
            cursor + u64::try_from(frames.max(1)).map_err(|error| error.to_string())?,
            chunk.spec.sample_rate,
            u64::try_from(frames.max(1)).map_err(|error| error.to_string())?,
        )
        .and_then(|span| basis.map_output_span(chunk.frame_offset, span))
        .and_then(|span| span.for_output_range(0..u64::try_from(frames).ok()?))
        .ok_or_else(|| "source replay input basis cannot extend".to_owned())?;
        Ok(AudioChunkInfo {
            frame_offset: cursor,
            frames: u32::try_from(frames).map_err(|error| error.to_string())?,
            source_span: Some(span),
            ..chunk
        })
    }

    /// Validate the independent fixture and replay Warp on the retained Host frames.
    pub(in super::super) fn render(self) -> Result<Vec<f32>, String> {
        let decoded = &self.decoded;
        let first = &self.entry;
        let raw = first
            .source
            .source_ratio_at(0)
            .ok_or_else(|| "source replay has no raw origin".to_owned())?;
        let (origin, basis) = decoded.physical_basis(self.entry.identity, raw)?;
        let physical = basis
            .source_inverse(origin)
            .and_then(|inverse| inverse.output_at(raw))
            .ok_or_else(|| "source replay has no physical origin".to_owned())?;
        let mut cursor =
            u64::try_from(physical.0 / physical.1).map_err(|error| error.to_string())?;
        decoded.fixture_domain(
            self.meta(decoded, cursor, 1)?,
            &self.expected_source,
            0,
            cursor,
        )?;
        let channels = usize::from(self.entry.identity.spec.channels());
        let source_end = decoded
            .chunks
            .values()
            .filter(|(info, _)| self.entry.identity.describes(info))
            .map(|(info, _)| info.frame_range().end)
            .max()
            .ok_or_else(|| "source replay has no decoded domain".to_owned())?;
        let pcm_pools = pools();
        let mut renderer =
            Warp::new((), &self.config).renderer(self.entry.identity.spec, pcm_pools.clone());
        renderer
            .set_speed(self.initial_curve.clone(), 1)
            .map_err(|error| error.to_string())?;
        let mut source = decoded.sampler(self.entry.identity);
        let meta = self.meta(decoded, cursor, 1)?;
        renderer
            .reanchor_source(meta, physical)
            .map_err(|error| error.to_string())?;
        let mut at = self.start;
        let mut changes = self.changes.iter().cloned().peekable();
        let mut output = Vec::new();
        while at < self.retained.end {
            while changes.peek().is_some_and(|(frame, _)| *frame <= at) {
                let (_, curve) = changes
                    .next()
                    .ok_or_else(|| "source replay lost a speed change".to_owned())?;
                renderer
                    .set_speed(curve, renderer.render_revision() + 1)
                    .map_err(|error| error.to_string())?;
            }
            if let Some((frame, curve)) = changes.peek() {
                renderer
                    .anticipate_speed(
                        curve,
                        u64::try_from(frame - at).map_err(|error| error.to_string())?,
                    )
                    .map_err(|error| error.to_string())?;
            }
            renderer.prepare(self.entry.identity.spec);
            let until = changes
                .peek()
                .map_or(self.retained.end, |(frame, _)| *frame)
                .min(self.retained.end);
            let limit = usize::try_from(until - at).map_err(|error| error.to_string())?;
            let available = usize::try_from(
                source_end
                    .checked_sub(cursor)
                    .ok_or_else(|| "source replay cursor exceeds decoded domain".to_owned())?,
            )
            .map_err(|error| error.to_string())?;
            let meta = self.meta(decoded, cursor, available)?;
            let frames = match renderer.prepare_source_window(meta, available, limit) {
                Ok(frames) => frames.get(),
                Err(WarpRenderError::NeedsService) => {
                    renderer
                        .prepare_engine_latency(self.entry.identity.spec)
                        .map_err(|error| error.to_string())?;
                    continue;
                }
                Err(error) => return Err(error.to_string()),
            };
            let mut input = Vec::with_capacity(frames * channels);
            for frame in
                cursor..cursor + u64::try_from(frames).map_err(|error| error.to_string())?
            {
                for channel in 0..channels {
                    input.push(source(
                        i64::try_from(frame).map_err(|error| error.to_string())?,
                        channel,
                    )?);
                }
            }
            let mut meta = self.meta(decoded, cursor, frames)?;
            meta.frames = u32::try_from(frames).map_err(|error| error.to_string())?;
            let chunk = AudioChunk::new(meta, sample_buffer(&pcm_pools, &input));
            let rendered = renderer
                .render_quantum(chunk)
                .continue_value()
                .ok_or_else(|| "source replay terminated".to_owned())?;
            cursor += u64::try_from(frames).map_err(|error| error.to_string())?;
            if let Some(chunk) = rendered {
                let count = i64::try_from(chunk.frames()).map_err(|error| error.to_string())?;
                if at + count > self.retained.start {
                    let skip = usize::try_from((self.retained.start - at).max(0))
                        .map_err(|error| error.to_string())?;
                    output.extend_from_slice(&chunk.samples[skip * channels..]);
                }
                at += count;
            } else if frames == 0 {
                return Err("source replay did not advance".to_owned());
            }
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use ::kithara::signal::ExponentialApproach;
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn replay_uses_the_last_applied_law_and_never_reapplies_the_start_command() {
        let law = ExponentialApproach::new(0.9, 1.3, 240.0).unwrap();
        let curves = [
            (0, SpeedCurve::Constant(0.8)),
            (95, SpeedCurve::Approach(law)),
            (105, SpeedCurve::Constant(1.5)),
            (120, SpeedCurve::Constant(0.75)),
        ];
        for start in [95, 100] {
            let (initial, changes) = replay_program(&curves, start..120).unwrap();
            let initial = analytic_parts(&initial).unwrap();
            assert_eq!(initial[0].0, 0);
            assert_eq!(
                initial[0].1.rate_at(0.0),
                law.rate_at((start - 95).to_f64().unwrap())
            );
            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0].0, 105);
        }
    }
}
