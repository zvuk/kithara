use std::{
    collections::{BTreeMap, HashMap},
    num::{NonZeroU32, NonZeroU64},
    ops::Range,
    thread::ThreadId,
};

use kithara::{
    platform::time::Duration,
    signal::{AudioChunkInfo, AudioSpec, ChannelLayout, SourceSpan, Speakers, TransportRevision},
};
use kithara_test_utils::{
    test::usdt::{self, ProbeEvent},
    tracing,
};

const CHANNELS: u16 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq, kithara_derive::Mirror)]
#[mirror(from = AudioChunkInfo)]
pub struct SourceIdentity {
    pub spec: AudioSpec,
    pub source_revision: u64,
    pub media_origin: Option<Duration>,
}

impl SourceIdentity {
    /// Whether `chunk` was decoded from this source identity.
    pub fn describes(&self, chunk: &AudioChunkInfo) -> bool {
        chunk.source_revision == self.source_revision
            && chunk.spec == self.spec
            && chunk.media_origin == self.media_origin
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Interval {
    pub identity: SourceIdentity,
    pub segment: u64,
    pub transport_revision: Option<TransportRevision>,
    pub source: SourceSpan,
}

pub struct Capture {
    pub sample_rate: u32,
    /// Every consumed interval, retaining its native output frame and source identity.
    intervals: BTreeMap<i64, Interval>,
}

struct Render {
    item: u64,
    output: Range<i64>,
}

struct Pending {
    output: Range<i64>,
    revision: u64,
    source_start: u64,
    source_end: u64,
    identity: Option<(AudioSpec, u64, bool)>,
    segment: Option<u64>,
    transport_revision: Option<TransportRevision>,
    origin: Option<Duration>,
    words: [u64; 24],
    next: usize,
}

#[derive(Default)]
struct Thread {
    render: Option<Render>,
    pending: Option<Pending>,
}

fn field(event: &ProbeEvent, name: &str) -> Result<u64, String> {
    event
        .field(name)
        .ok_or_else(|| format!("{} has no {name}", event.probe))
}

fn frame(event: &ProbeEvent, name: &str) -> Result<i64, String> {
    i64::try_from(field(event, name)?).map_err(|error| error.to_string())
}

impl Render {
    fn read(event: &ProbeEvent) -> Result<Self, String> {
        let base = field(event, "output_base")?;
        let output = if base == u64::MAX {
            0..0
        } else {
            let base = i64::try_from(base).map_err(|error| error.to_string())?;
            let start = base
                .checked_add(frame(event, "range_start")?)
                .ok_or_else(|| "render range overflows".to_owned())?;
            let end = base
                .checked_add(frame(event, "range_end")?)
                .ok_or_else(|| "render range overflows".to_owned())?;
            start..end
        };
        Ok(Self {
            item: field(event, "track_id")?,
            output,
        })
    }
}

impl Pending {
    fn geometry(&mut self, event: &ProbeEvent) -> Result<bool, String> {
        if self.identity.is_none() || self.origin.is_none() {
            return Err("consumed geometry lost its source identity/origin".to_owned());
        }
        let part = usize::try_from(field(event, "part")?).map_err(|error| error.to_string())?;
        if part != self.next || part >= 6 {
            return Err(format!(
                "missing, duplicate or reordered consumed geometry fragment {part}; expected {}",
                self.next
            ));
        }
        for (offset, name) in ["first", "second", "third", "fourth"]
            .into_iter()
            .enumerate()
        {
            self.words[part * 4 + offset] = field(event, name)?;
        }
        self.next += 1;
        Ok(self.next == 6)
    }

    fn identity(&mut self, event: &ProbeEvent) -> Result<(), String> {
        if self.identity.is_some() || self.origin.is_some() || self.next != 0 {
            return Err("duplicate or misplaced consumed source identity".to_owned());
        }
        let rate = NonZeroU32::new(
            u32::try_from(field(event, "sample_rate")?).map_err(|error| error.to_string())?,
        )
        .ok_or_else(|| "consumed source has zero sample rate".to_owned())?;
        let channels =
            u16::try_from(field(event, "channels")?).map_err(|error| error.to_string())?;
        let present = field(event, "origin_present")?;
        if present > 1 {
            return Err("consumed source origin presence is malformed".to_owned());
        }
        self.transport_revision =
            NonZeroU64::new(field(event, "transport_revision")?).map(TransportRevision::from);
        self.identity = Some((
            AudioSpec::new(ChannelLayout::unspecified(channels), rate),
            field(event, "source_revision")?,
            present == 1,
        ));
        Ok(())
    }

    fn layout(event: &ProbeEvent, channels: u16) -> Result<ChannelLayout, String> {
        let positioned = field(event, "layout_positioned")?;
        let bits =
            u16::try_from(field(event, "speakers_mask")?).map_err(|error| error.to_string())?;
        let layout = match (positioned, bits) {
            (0, 0) => ChannelLayout::unspecified(channels),
            (1, bits) => {
                let speakers = Speakers::from_bits(bits)
                    .ok_or_else(|| "consumed source has unsupported speaker bits".to_owned())?;
                ChannelLayout::try_from(speakers).map_err(|error| error.to_string())?
            }
            _ => return Err("consumed source has malformed layout declaration".to_owned()),
        };
        if layout.channels() != channels {
            return Err("consumed speaker roles disagree with channel count".to_owned());
        }
        Ok(layout)
    }

    fn origin(&mut self, event: &ProbeEvent) -> Result<(), String> {
        let (_, _, present) = self
            .identity
            .ok_or_else(|| "consumed origin has no preceding source identity".to_owned())?;
        if self.segment.is_none() || self.origin.is_some() || self.next != 0 {
            return Err("duplicate or misplaced consumed source origin".to_owned());
        }
        let nanos = u32::try_from(field(event, "nanos")?).map_err(|error| error.to_string())?;
        if nanos >= 1_000_000_000 {
            return Err("consumed source origin has invalid nanoseconds".to_owned());
        }
        let origin = Duration::new(field(event, "seconds")?, nanos);
        if !present && origin != Duration::ZERO {
            return Err("absent consumed origin has a payload".to_owned());
        }
        self.origin = Some(origin);
        Ok(())
    }

    fn read(event: &ProbeEvent, render: &Render) -> Result<Self, String> {
        let output = frame(event, "output_start")?..frame(event, "output_end")?;
        if output.start < render.output.start
            || output.end > render.output.end
            || output.end <= output.start
        {
            return Err("consumed PCM range lies outside its real render entry".to_owned());
        }
        Ok(Self {
            output,
            revision: field(event, "render_revision")?,
            source_start: field(event, "source_start")?,
            source_end: field(event, "source_end")?,
            identity: None,
            segment: None,
            transport_revision: None,
            origin: None,
            words: [0; 24],
            next: 0,
        })
    }

    fn segment_identity(&mut self, event: &ProbeEvent) -> Result<(), String> {
        if self.identity.is_none()
            || self.segment.is_some()
            || self.origin.is_some()
            || self.next != 0
        {
            return Err("duplicate or misplaced consumed segment identity".to_owned());
        }
        let (spec, revision, present) = self
            .identity
            .ok_or_else(|| "consumed layout has no source identity".to_owned())?;
        let layout = Self::layout(event, spec.channels())?;
        self.identity = Some((AudioSpec::new(layout, spec.sample_rate), revision, present));
        self.segment = Some(field(event, "segment")?);
        Ok(())
    }
}

impl Capture {
    pub fn command_boundary(
        &self,
        retained: Range<i64>,
        previous: u64,
        revision: u64,
        expected: i64,
    ) -> Result<(), String> {
        let issued = retained.start;
        let mut first_changed = None;
        for (start, interval) in self.covered(retained)? {
            let start = start.max(issued);
            let actual = interval.source.render_revision();
            if start < expected && actual != previous {
                return Err("consumed source law changed before the admitted lane frame".to_owned());
            }
            if actual == revision {
                first_changed = Some(first_changed.map_or(start, |first: i64| first.min(start)));
            }
        }
        if first_changed != Some(expected) {
            return Err(format!(
                "new source law first consumed at {first_changed:?}, expected {expected}"
            ));
        }
        Ok(())
    }

    pub fn covered(&self, retained: Range<i64>) -> Result<BTreeMap<i64, Interval>, String> {
        let mut selected = BTreeMap::new();
        let mut cursor = retained.start;
        for (&start, &interval) in self.intervals.range(..retained.end) {
            let end = start
                .checked_add(
                    i64::try_from(interval.source.output_frames())
                        .map_err(|error| error.to_string())?,
                )
                .ok_or_else(|| "consumed output endpoint overflows".to_owned())?;
            if end <= retained.start {
                continue;
            }
            if start > cursor || (start < cursor && cursor != retained.start) {
                return Err(format!(
                    "consumed PCM coverage has a gap or overlap at {cursor}; next={start}..{end}"
                ));
            }
            cursor = end;
            selected.insert(start, interval);
        }
        if cursor < retained.end || selected.is_empty() {
            return Err(format!(
                "consumed PCM witness ends at {cursor}, before retained endpoint {}",
                retained.end
            ));
        }
        Ok(selected)
    }

    fn finish(&mut self, pending: &Pending) -> Result<(), String> {
        let source = SourceSpan::try_from(pending.words)
            .map_err(|()| "consumed native geometry is malformed".to_owned())?;
        let (spec, source_revision, present) = pending
            .identity
            .ok_or_else(|| "consumed source identity disappeared".to_owned())?;
        let origin = pending
            .origin
            .ok_or_else(|| "consumed source origin disappeared".to_owned())?;
        if source.output_frames()
            != u64::try_from(pending.output.end - pending.output.start)
                .map_err(|error| error.to_string())?
            || spec.sample_rate.get() != self.sample_rate
            || source.sample_rate().get() != self.sample_rate
            || spec.channels() != CHANNELS
            || !present
            || source.render_revision() != pending.revision
            || source.start() != pending.source_start
            || source.end() != pending.source_end
        {
            return Err(
                "consumed source lost output, revision, spec, origin or geometry custody"
                    .to_owned(),
            );
        }
        let identity = SourceIdentity {
            spec,
            source_revision,
            media_origin: Some(origin),
        };
        if let Some((&previous, interval)) = self.intervals.last_key_value() {
            let end = previous
                .checked_add(
                    i64::try_from(interval.source.output_frames())
                        .map_err(|error| error.to_string())?,
                )
                .ok_or_else(|| "native consumed endpoint overflows".to_owned())?;
            if pending.output.start < end {
                return Err(
                    "native consumed intervals overlap, duplicate or arrive out of order"
                        .to_owned(),
                );
            }
        }
        let segment = pending
            .segment
            .ok_or_else(|| "consumed segment identity disappeared".to_owned())?;
        if self
            .intervals
            .insert(
                pending.output.start,
                Interval {
                    identity,
                    segment,
                    transport_revision: pending.transport_revision,
                    source,
                },
            )
            .is_some()
        {
            return Err("duplicate consumed output interval for one track".to_owned());
        }
        Ok(())
    }

    pub fn first_frame(&self) -> Option<i64> {
        self.intervals.first_key_value().map(|(frame, _)| *frame)
    }

    pub fn for_track(item: u64, sample_rate: u32) -> Result<Self, String> {
        let events = usdt::events();
        let capture = Self::from_events(item, sample_rate, &events)?;
        let geometry_events = events
            .iter()
            .filter(|event| {
                event.target == "kithara_render_probe" && event.probe == "pcm_consumed_geometry"
            })
            .count();
        let consumed_slices = events
            .iter()
            .filter(|event| event.target == "kithara_render_probe" && event.probe == "pcm_consumed")
            .count();
        tracing::info!(
            item,
            history_events = events.len(),
            consumed_slices,
            geometry_events,
            selected_intervals = capture.intervals.len(),
            per_probe_capacity = usdt::MAX_EVENTS,
            "actual consumed geometry capture census"
        );
        Ok(capture)
    }

    pub fn from_events(item: u64, sample_rate: u32, events: &[ProbeEvent]) -> Result<Self, String> {
        let mut threads: HashMap<ThreadId, Thread> = HashMap::new();
        let mut capture = Self {
            sample_rate,
            intervals: BTreeMap::new(),
        };
        for event in events {
            if event.target != "kithara_render_probe" {
                continue;
            }
            let thread = threads.entry(event.thread).or_default();
            if event.probe == "render" {
                if thread.pending.is_some() {
                    return Err("new render interrupted consumed source geometry".to_owned());
                }
                thread.render = Some(Render::read(event)?);
                continue;
            }
            let Some(render) = thread.render.as_ref().filter(|render| render.item == item) else {
                continue;
            };
            if event.probe == "pcm_consumed" {
                if thread.pending.is_some() {
                    return Err("next PCM slice interrupted consumed source geometry".to_owned());
                }
                thread.pending = Some(Pending::read(event, render)?);
            } else if matches!(
                event.probe,
                "pcm_consumed_identity"
                    | "pcm_consumed_segment"
                    | "pcm_consumed_origin"
                    | "pcm_consumed_geometry"
            ) {
                let pending = thread
                    .pending
                    .as_mut()
                    .ok_or_else(|| "orphan or duplicate consumed source metadata".to_owned())?;
                let complete = match event.probe {
                    "pcm_consumed_identity" => {
                        pending.identity(event)?;
                        false
                    }
                    "pcm_consumed_segment" => {
                        pending.segment_identity(event)?;
                        false
                    }
                    "pcm_consumed_origin" => {
                        pending.origin(event)?;
                        false
                    }
                    _ => pending.geometry(event)?,
                };
                if complete {
                    let pending = thread
                        .pending
                        .take()
                        .ok_or_else(|| "consumed geometry disappeared".to_owned())?;
                    capture.finish(&pending)?;
                }
            }
        }
        if threads.values().any(|thread| thread.pending.is_some()) {
            return Err("capture ends with missing consumed source geometry".to_owned());
        }
        Ok(capture)
    }

    /// Retain the exact source law while removing callback and packet boundaries.
    pub fn trajectory(&self, retained: Range<i64>) -> Result<BTreeMap<i64, Interval>, String> {
        let mut trajectory: BTreeMap<i64, Interval> = BTreeMap::new();
        for (start, mut interval) in self.covered(retained.clone())? {
            let end = start
                .checked_add(
                    i64::try_from(interval.source.output_frames())
                        .map_err(|error| error.to_string())?,
                )
                .ok_or_else(|| "native trajectory endpoint overflows".to_owned())?;
            let first = start.max(retained.start);
            let last = end.min(retained.end);
            let from = u64::try_from(first - start).map_err(|error| error.to_string())?;
            let to = u64::try_from(last - start).map_err(|error| error.to_string())?;
            interval.source = interval.source.for_output_range(from..to).ok_or_else(|| {
                "native source law cannot retain the requested output range".to_owned()
            })?;
            if let Some(mut previous) = trajectory.last_entry() {
                let width = i64::try_from(previous.get().source.output_frames())
                    .map_err(|error| error.to_string())?;
                let previous_end = previous
                    .key()
                    .checked_add(width)
                    .ok_or_else(|| "joined native trajectory endpoint overflows".to_owned())?;
                if previous_end == first
                    && previous.get().identity == interval.identity
                    && previous.get().segment == interval.segment
                    && previous.get().transport_revision == interval.transport_revision
                    && let Some(joined) = previous.get().source.followed_by(interval.source)
                {
                    previous.get_mut().source = joined;
                    continue;
                }
            }
            trajectory.insert(first, interval);
        }
        Ok(trajectory)
    }
}

pub fn check_trace_negatives(
    item: u64,
    sample_rate: u32,
    retained: Range<i64>,
    mut events: Vec<ProbeEvent>,
) -> Result<(), String> {
    let mut owners = HashMap::new();
    let mut missing = None;
    for (index, event) in events.iter().enumerate() {
        if event.target != "kithara_render_probe" {
            continue;
        }
        if event.probe == "render" {
            owners.insert(event.thread, field(event, "track_id")?);
        } else if event.probe == "pcm_consumed_geometry" && owners.get(&event.thread) == Some(&item)
        {
            missing = Some(index);
            break;
        }
    }
    let missing =
        missing.ok_or_else(|| "trace negatives have no actual consumed geometry".to_owned())?;
    let removed = events.remove(missing);
    if Capture::from_events(item, sample_rate, &events)
        .and_then(|capture| capture.covered(retained.clone()))
        .is_ok()
    {
        return Err("physical oracle accepted an omitted native geometry fragment".to_owned());
    }
    events.insert(missing, removed);
    events.insert(missing, events[missing]);
    if Capture::from_events(item, sample_rate, &events)
        .and_then(|capture| capture.covered(retained.clone()))
        .is_ok()
    {
        return Err("physical oracle accepted a duplicate native geometry fragment".to_owned());
    }
    events.remove(missing);
    events.retain(|event| {
        event.target != "kithara_render_probe"
            || event.probe != "render"
            || event.field("track_id") != Some(item)
    });
    if Capture::from_events(item, sample_rate, &events)
        .and_then(|capture| capture.covered(retained))
        .is_ok()
    {
        return Err(
            "physical oracle accepted PCM without its real TrackId render owner".to_owned(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU128;

    use ::kithara::signal::ExponentialApproach;
    use kithara_test_utils::kithara;

    use super::*;

    fn raw_packet(item: u64) -> Vec<ProbeEvent> {
        let scope = usdt::scope();
        emit_packet(item, ChannelLayout::STEREO, || {});
        scope.events()
    }

    fn emit_packet(item: u64, layout: ChannelLayout, during_packet: impl FnOnce()) {
        let rate = NonZeroU32::new(48_000).expect("wire fixture rate");
        let source = SourceSpan::new(100, 108, rate, 4)
            .expect("wire fixture source")
            .with_render_revision(7);
        tracing::info!(target: "kithara_render_probe", probe = "render", track_id = item, output_base = 0u64, range_start = 0u64, range_end = 4u64);
        tracing::info!(target: "kithara_render_probe", probe = "pcm_consumed", render_revision = 7u64, output_start = 0u64, output_end = 4u64, source_start = 100u64, source_end = 108u64);
        during_packet();
        emit_source(source, layout);
    }

    fn emit_source(source: SourceSpan, layout: ChannelLayout) {
        tracing::info!(target: "kithara_render_probe", probe = "pcm_consumed_identity", source_revision = 7u64, sample_rate = 48_000u64, channels = 2u64, origin_present = 1u64, transport_revision = 1u64);
        tracing::info!(target: "kithara_render_probe", probe = "pcm_consumed_segment", segment = 0u64, layout_positioned = u64::from(layout.speakers().is_some()), speakers_mask = layout.speakers().map_or(0u64, |speakers| u64::from(speakers.bits())));
        tracing::info!(target: "kithara_render_probe", probe = "pcm_consumed_origin", seconds = 0u64, nanos = 0u64);
        let words: [u64; 24] = source.into();
        for (part, words) in words.as_chunks::<4>().0.iter().enumerate() {
            let part = u64::try_from(part).expect("wire fixture fragment");
            tracing::info!(target: "kithara_render_probe", probe = "pcm_consumed_geometry", part, first = words[0], second = words[1], third = words[2], fourth = words[3]);
        }
    }

    #[kithara::test(native)]
    fn consumed_layout_rejects_malformed_declarations() {
        let events = raw_packet(7);
        let segment = events
            .iter()
            .position(|event| event.probe == "pcm_consumed_segment")
            .expect("segment declaration");
        for (positioned, speakers) in [(2u64, 3u64), (1, 0), (1, 1), (1, 256), (0, 3)] {
            let trace = usdt::scope();
            tracing::info!(target: "kithara_render_probe", probe = "pcm_consumed_segment", segment = 0u64, layout_positioned = positioned, speakers_mask = speakers);
            let declaration = *trace.events().last().expect("malformed declaration");
            drop(trace);
            let mut corrupted = events.clone();
            corrupted[segment] = declaration;
            assert!(
                Capture::from_events(7, 48_000, &corrupted).is_err(),
                "layout {positioned}/{speakers} must be rejected"
            );
        }
        let trace = usdt::scope();
        tracing::info!(target: "kithara_render_probe", probe = "pcm_consumed_segment", segment = 0u64);
        let mut missing = events.clone();
        missing[segment] = *trace.events().last().expect("missing layout fields");
        drop(trace);
        assert!(Capture::from_events(7, 48_000, &missing).is_err());
    }

    #[kithara::test(native)]
    fn consumed_layout_preserves_same_count_source_identity() {
        let side = ChannelLayout::try_from(Speakers::SIDE_LEFT | Speakers::SIDE_RIGHT)
            .expect("side roles");
        let rate = NonZeroU32::new(48_000).expect("fixture rate");
        let layouts = [ChannelLayout::unspecified(2), ChannelLayout::STEREO, side];
        for layout in layouts {
            let trace = usdt::scope();
            emit_packet(7, layout, || {});
            let capture =
                Capture::from_events(7, 48_000, &trace.events()).expect("complete identity");
            drop(trace);
            let interval = capture
                .intervals
                .first_key_value()
                .expect("consumed packet")
                .1;
            assert_eq!(interval.identity.spec, AudioSpec::new(layout, rate));
            for other in layouts {
                let chunk = AudioChunkInfo {
                    spec: AudioSpec::new(other, rate),
                    source_revision: 7,
                    media_origin: Some(Duration::ZERO),
                    ..AudioChunkInfo::default()
                };
                assert_eq!(interval.identity.describes(&chunk), layout == other);
            }
        }
    }

    #[kithara::test(native)]
    fn native_segment_packets_require_complete_per_thread_render_custody() {
        let events = raw_packet(7);
        let expected = Capture::from_events(7, 48_000, &events)
            .expect("valid raw packet")
            .trajectory(0..4)
            .expect("valid raw coverage");
        let segment = events
            .iter()
            .position(|event| event.probe == "pcm_consumed_segment")
            .expect("segment event");
        let identity = events
            .iter()
            .position(|event| event.probe == "pcm_consumed_identity")
            .expect("identity event");
        for corruption in 0..4 {
            let mut corrupted = events.clone();
            match corruption {
                0 => {
                    corrupted.remove(segment);
                }
                1 => {
                    corrupted.insert(segment, events[segment]);
                }
                2 => {
                    let moved = corrupted.remove(segment);
                    corrupted.insert(identity, moved);
                }
                _ => {
                    corrupted.insert(segment, events[0]);
                }
            }
            assert!(
                Capture::from_events(7, 48_000, &corrupted).is_err(),
                "raw custody corruption {corruption}"
            );
        }
        let interleaved = {
            let scope = usdt::scope();
            let dispatch = tracing::dispatcher::get_default(Clone::clone);
            emit_packet(7, ChannelLayout::STEREO, move || {
                std::thread::spawn(move || {
                    tracing::dispatcher::with_default(&dispatch, || {
                        emit_packet(8, ChannelLayout::STEREO, || {});
                    });
                })
                .join()
                .expect("native trace fixture thread joins");
            });
            scope.events()
        };
        let other_thread = interleaved
            .iter()
            .find(|event| event.probe == "render" && event.field("track_id") == Some(8))
            .expect("actual other-thread render")
            .thread;
        assert_ne!(other_thread, events[0].thread);
        assert_eq!(
            expected,
            Capture::from_events(7, 48_000, &interleaved)
                .expect("independent thread interleaving")
                .trajectory(0..4)
                .expect("target coverage")
        );
        assert_eq!(
            expected,
            Capture::from_events(8, 48_000, &interleaved)
                .expect("other item render owner")
                .trajectory(0..4)
                .expect("other coverage")
        );
        let mut wrong_thread = events;
        wrong_thread[segment].thread = other_thread;
        assert!(
            Capture::from_events(7, 48_000, &wrong_thread).is_err(),
            "another thread cannot supply the pending packet's segment"
        );
    }

    fn fixture_capture(span: SourceSpan, cuts: &[u64]) -> Capture {
        let rate = span.sample_rate();
        let identity = SourceIdentity {
            spec: AudioSpec::stereo(rate),
            source_revision: 7,
            media_origin: Some(Duration::ZERO),
        };
        Capture {
            sample_rate: rate.get(),
            intervals: cuts
                .windows(2)
                .map(|ends| {
                    (
                        i64::try_from(ends[0]).expect("fixture output frame"),
                        Interval {
                            identity,
                            segment: 0,
                            transport_revision: Some(TransportRevision::first()),
                            source: span
                                .for_output_range(ends[0]..ends[1])
                                .expect("exact fixture source slice"),
                        },
                    )
                })
                .collect(),
        }
    }

    #[kithara::test(native)]
    #[case::rational(false)]
    #[case::approach(true)]
    fn trajectory_joins_only_exact_split_and_cropped_source_laws(#[case] approach: bool) {
        let rate = NonZeroU32::new(48_000).expect("fixture rate");
        let span = if approach {
            SourceSpan::approaching(
                100,
                NonZeroU128::MIN,
                ExponentialApproach::new(1.2, 0.9, 240.0).expect("curve"),
                0,
                rate,
                20,
            )
            .expect("source approach")
        } else {
            SourceSpan::new(100, 140, rate, 20).expect("source rational")
        }
        .with_render_revision(7)
        .with_mapping_revision(NonZeroU64::new(13));
        let whole = fixture_capture(span, &[0, 20]);
        let split = fixture_capture(span, &[0, 3, 11, 20]);
        assert_ne!(
            whole.covered(2..18).expect("whole coverage"),
            split.covered(2..18).expect("split coverage")
        );
        assert_eq!(
            whole.trajectory(2..18).expect("whole trajectory"),
            split.trajectory(2..18).expect("split trajectory")
        );
    }

    #[kithara::test(native)]
    fn trajectory_rejects_source_offset_step_and_revision_changes() {
        let rate = NonZeroU32::new(48_000).expect("fixture rate");
        let source = SourceSpan::new(100, 140, rate, 20)
            .expect("source")
            .with_render_revision(7);
        let expected = fixture_capture(source, &[0, 20])
            .trajectory(2..18)
            .expect("expected trajectory");
        for wrong in [
            SourceSpan::new(101, 141, rate, 20)
                .expect("one source frame offset")
                .with_render_revision(7),
            SourceSpan::new(100, 160, rate, 20)
                .expect("wrong exact step")
                .with_render_revision(7),
            source.with_render_revision(8),
            source.with_mapping_revision(NonZeroU64::new(1)),
        ] {
            assert_ne!(
                expected,
                fixture_capture(wrong, &[0, 3, 11, 20])
                    .trajectory(2..18)
                    .expect("wrong trajectory")
            );
        }
        for domain in 0..3 {
            let mut split = fixture_capture(source, &[0, 3, 20]);
            let next = split.intervals.get_mut(&3).expect("second interval");
            match domain {
                0 => next.segment = 1,
                1 => next.transport_revision = TransportRevision::first().checked_next(),
                _ => next.identity.source_revision += 1,
            }
            let changed = split.trajectory(2..18).expect("domain transition");
            assert_eq!(
                changed.len(),
                2,
                "an actual domain transition must remain a boundary"
            );
            assert_ne!(expected, changed);
        }
    }

    #[kithara::test(native)]
    fn trajectory_requires_complete_nonoverlapping_coverage() {
        let rate = NonZeroU32::new(48_000).expect("fixture rate");
        let source = SourceSpan::new(100, 140, rate, 20).expect("source");
        let mut missing = fixture_capture(source, &[0, 3, 11, 20]);
        missing.intervals.remove(&3);
        assert!(missing.trajectory(0..20).is_err());
        let mut overlap = fixture_capture(source, &[0, 3, 20]);
        overlap
            .intervals
            .get_mut(&0)
            .expect("first interval")
            .source = source.for_output_range(0..4).expect("overlap");
        assert!(overlap.trajectory(0..20).is_err());
        let source = source.for_output_range(0..3).expect("native interval");
        let pending = Pending {
            output: 10..13,
            revision: source.render_revision(),
            source_start: source.start(),
            source_end: source.end(),
            identity: Some((AudioSpec::stereo(rate), 7, true)),
            segment: Some(0),
            transport_revision: None,
            origin: Some(Duration::ZERO),
            words: source.into(),
            next: 6,
        };
        let mut capture = Capture {
            sample_rate: rate.get(),
            intervals: BTreeMap::new(),
        };
        capture.finish(&pending).expect("first native interval");
        assert!(
            capture.finish(&pending).is_err(),
            "duplicate native interval"
        );
        let previous = Pending {
            output: 0..3,
            ..pending
        };
        assert!(
            capture.finish(&previous).is_err(),
            "reordered native interval"
        );
    }

    fn revision_capture(first_new: u64) -> Capture {
        let rate = NonZeroU32::new(48_000).expect("test sample rate");
        let identity = SourceIdentity {
            spec: AudioSpec::stereo(rate),
            source_revision: 7,
            media_origin: Some(Duration::ZERO),
        };
        Capture {
            sample_rate: rate.get(),
            intervals: [(0, first_new, 1), (first_new, 130, 2)]
                .into_iter()
                .map(|(start, end, revision)| {
                    (
                        i64::try_from(start).expect("test frame"),
                        Interval {
                            identity,
                            segment: 0,
                            transport_revision: None,
                            source: SourceSpan::new(start, end, rate, end - start)
                                .expect("test source span")
                                .with_render_revision(revision),
                        },
                    )
                })
                .collect(),
        }
    }

    #[kithara::test(native)]
    #[case::early(126, false)]
    #[case::exact(127, true)]
    #[case::late(128, false)]
    fn command_revision_uses_the_consumed_frame_boundary(
        #[case] first_new: u64,
        #[case] accepted: bool,
    ) {
        let capture = revision_capture(first_new);
        let result = capture.command_boundary(125..129, 1, 2, 127);
        assert_eq!(result.is_ok(), accepted, "{result:?}");
        if first_new < 127 {
            assert!(
                result
                    .unwrap_err()
                    .contains("before the admitted lane frame")
            );
        } else if first_new > 127 {
            assert!(result.unwrap_err().contains("first consumed at Some(128)"));
        }
    }

    #[kithara::test(native)]
    fn command_boundary_requires_complete_native_coverage() {
        let mut capture = revision_capture(127);
        capture.intervals.remove(&0);
        assert!(capture.command_boundary(0..129, 1, 2, 127).is_err());
        let mut capture = revision_capture(127);
        let previous = capture.intervals.get_mut(&0).expect("previous interval");
        previous.source = SourceSpan::new(0, 128, previous.source.sample_rate(), 128)
            .expect("overlapping source span")
            .with_render_revision(1);
        assert!(capture.command_boundary(0..129, 1, 2, 127).is_err());
    }
}
