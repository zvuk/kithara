use kithara::{
    platform::time::Duration,
    signal::{AudioSpec, SessionFrame},
};
use kithara_integration_tests::{
    offline::linked::LinkOwnerInputKind, source_geometry::Capture, usdt_trace,
};

use super::{
    super::{ProductHarness, binding::select_nearest, control::applied_curves},
    measurement::ALIGNMENT_FRAMES,
};

pub(super) struct Issued {
    frame: i64,
    first_speed: [usize; 2],
}

type Landing = Option<(Duration, SessionFrame)>;

impl Issued {
    pub(super) fn now(rig: &ProductHarness) -> Self {
        Self {
            frame: i64::try_from(rig.output_frames).expect("session frame fits i64"),
            first_speed: std::array::from_fn(|i| rig.decks[i].observe(|o| o.speeds.len())),
        }
    }

    pub(super) async fn seek(
        self,
        rig: &ProductHarness,
        origin: i64,
        seconds: f64,
    ) -> Result<usize, String> {
        let host = rig.host.session_grid().await;
        let requested = Duration::from_secs_f64(seconds);
        self.verify(rig, origin, |index, capture, landing, _| {
            let (to, at) = landing.ok_or("seek has no landing")?;
            let frame = i64::from(at);
            let span = capture.covered(frame..frame + 1)?;
            let first = span
                .get(&frame)
                .ok_or("no new source span at seek landing")?;
            let spec = first.identity.spec;
            let model = rig.provider_grid(index);
            let anchor = select_nearest(&model, spec.sample_rate, &host, requested, at, 4)?;
            let errors = anchor.command_failures(&model, spec.sample_rate, &host, to, at)?;
            if !errors.is_empty() {
                return Err(errors.join("; "));
            }
            let raw = first.source.position_at(0).ok_or("missing seek position")?;
            let zero = first.identity.media_origin.ok_or("missing content zero")?;
            let actual = raw.checked_sub(zero).ok_or("seek precedes content zero")?;
            check_frames(spec, anchor.media, actual)?;
            Ok(frame)
        })
    }

    pub(super) fn tempo(
        self,
        rig: &ProductHarness,
        origin: i64,
        ratio: f64,
    ) -> Result<usize, String> {
        let end = i64::try_from(rig.output_frames).map_err(|error| error.to_string())?;
        self.verify(rig, origin, |_, capture, landing, applied| {
            if landing.is_some() {
                return Err("tempo change relocated the track".to_owned());
            }
            let start = end - i64::from(capture.sample_rate);
            if start < applied {
                return Err("tempo lacks a full second of consumed PCM".to_owned());
            }
            let spans = capture.trajectory(start..end)?;
            let (_, first) = spans.first_key_value().ok_or("missing tempo start")?;
            let (_, last) = spans.last_key_value().ok_or("missing tempo end")?;
            let elapsed = last
                .source
                .position_at(last.source.output_frames())
                .and_then(|to| to.checked_sub(first.source.position_at(0)?))
                .ok_or("invalid tempo source interval")?;
            check_frames(first.identity.spec, Duration::from_secs_f64(ratio), elapsed)?;
            Ok(applied)
        })
    }

    fn verify(
        self,
        rig: &ProductHarness,
        origin: i64,
        check: impl Fn(usize, &Capture, Landing, i64) -> Result<i64, String>,
    ) -> Result<usize, String> {
        let (events, overflowed) = usdt_trace::recorded();
        if overflowed {
            return Err("incomplete command consumption trace".to_owned());
        }
        let end = i64::try_from(rig.output_frames).map_err(|error| error.to_string())?;
        let mut frames = [0; 2];
        for (index, frame) in frames.iter_mut().enumerate() {
            let deck = &rig.decks[index];
            let item = deck.current().ok_or("missing alignment item")?.id;
            let (rate, previous, revision, at, landing) = deck.observe(|observation| {
                let rate = observation.consumed_rate.ok_or("missing source rate")?;
                let command = observation.speeds[self.first_speed[index]..]
                    .iter()
                    .find(|speed| {
                        let retime = speed.input.is_some_and(|input| {
                            let owner = &observation.owner_inputs[input];
                            matches!(owner.kind, LinkOwnerInputKind::Retime)
                                && owner.trajectory.is_some()
                        });
                        speed.item == item && (speed.landing.is_some() || retime)
                    })
                    .ok_or("no new aligned seek or tempo command")?;
                let slot = command.consumed.ok_or("missing consumed slot")?;
                let mark = slot.mark.ok_or("missing consumed mark")?;
                let previous = slot.source.ok_or("missing prior source")?.render_revision;
                let applied = applied_curves(observation, item, mark, rate)?
                    .into_iter()
                    .find(|curve| curve.command.seq == command.seq)
                    .ok_or("command has no applied lane receipt")?;
                let revision = command.seq.get();
                let at = i64::from(applied.at);
                Ok::<_, String>((rate, previous, revision, at, command.landing))
            })?;
            let capture = Capture::from_events(u64::from(item), rate.get(), &events)?;
            capture.command_boundary(self.frame..end, previous, revision, at)?;
            *frame = check(index, &capture, landing, at)
                .map_err(|error| format!("deck {index}: {error}"))?;
        }
        if frames[0] != frames[1] {
            return Err(format!("different consumed event boundaries: {frames:?}"));
        }
        usize::try_from(frames[0] - origin).map_err(|error| error.to_string())
    }
}

fn check_frames(spec: AudioSpec, expected: Duration, actual: Duration) -> Result<(), String> {
    let delta = spec
        .frame_at(actual.abs_diff(expected))
        .map_err(|error| error.to_string())?;
    if delta > u64::try_from(ALIGNMENT_FRAMES).expect("alignment limit fits u64") {
        return Err(format!(
            "consumed {actual:?}, expected {expected:?}, error={delta} frames"
        ));
    }
    Ok(())
}
