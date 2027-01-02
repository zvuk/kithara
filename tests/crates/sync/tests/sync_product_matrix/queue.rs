#![cfg(not(target_os = "android"))]

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    ops::Range,
};

use kithara::{
    command::{Rejection, Seq, When, mailbox},
    events::TrackId,
    link::LinkedSnapshot,
    platform::{sync::mpsc::RecvTimeoutError, time::WallInstant},
    play::{
        CrossfadeCurve, CrossfadeLength::Seconds, CrossfadeSettings, DeckMixSettings,
        DeckMixerConfig, Position, TrackSettings, TrackSnapshot, WarpControls,
    },
    queue::{QueueSettings, Transition},
    render::bridge::{Fade, FadeDir, Slot, SlotSnapshot, SlotState},
    signal::{AudioChunkInfo, SegmentId, SessionEpoch, SourceSpan},
    sync::SessionAnchor,
    warp::{
        Beat, BeatGrid, BeatGridId, BeatGridQuery, BeatGridRevision, BeatGridSnapshot, MapPoint,
        MapPosition, Pitch,
    },
};
use kithara_integration_tests::{
    audio_artifact::{AudioArtifactTap, artifact_label},
    cochlea::phase::{Attack, Deck, Percussion, Verdict, measure_phase, measure_with_twin},
    offline::{
        OfflineHostRender,
        linked::{
            LinkCapture, LinkOwnerInput, LinkOwnerInputKind, LinkReceiptOrigin, LinkSpeed,
            LinkVerdict,
        },
    },
};
use kithara_test_fixtures::reference::{AudioReference, AudioReferenceHeader};
use kithara_test_utils::tracing;

use super::{
    cases::ZVUK_176114086_PHRASE,
    consumed::{Capture, Interval as ConsumedInterval, SourceIdentity},
    control::{CONTROL_GAIN, DecodedRecorder},
    imports::*,
    providers::Provider,
};

const RATE: u32 = 48_000;
const BLOCK: usize = 512;
const SOURCE_BLOCK: usize = 8192;
const SOURCES: &[&str] = &[
    "rhythm_wav_house_124_aligned",
    "rhythm_wav_downtempo_96_aligned",
    "rhythm_wav_techno_132_aligned",
    "rhythm_wav_16s_trip_hop_74_aligned",
    "rhythm_wav_breakbeat_140_aligned",
];
const REAL_SOURCES: &[&str] = &[
    "library_flac_48k_zvuk_48087747",
    "library_flac_48k_zvuk_158047584",
    "library_flac_48k_zvuk_176114086",
    "library_flac_48k_zvuk_113675858",
    "library_flac_48k_zvuk_122881119",
];

const RATE_TRACKS: &[(&str, Start)] = &[
    (REAL_SOURCES[0], Start::Seconds(0.0)),
    (REAL_SOURCES[1], Start::Seconds(0.0)),
    (REAL_SOURCES[2], Start::Seconds(0.0)),
    (REAL_SOURCES[3], Start::Seconds(0.0)),
    (REAL_SOURCES[4], Start::Seconds(0.0)),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MusicCase {
    Natural,
    RealNext,
    PhaseNext,
}

impl MusicCase {
    fn crossfade(self) -> CrossfadeSettings {
        match self {
            Self::Natural => CrossfadeSettings::default(),
            Self::RealNext | Self::PhaseNext => CrossfadeSettings {
                duration: Seconds(if self == Self::PhaseNext { 12.0 } else { 4.0 }),
                curve: CrossfadeCurve::EqualPower,
                ..CrossfadeSettings::default()
            },
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Natural => "queue321-five-music-tracks-100-to-120",
            Self::RealNext => "queue321-five-real-tracks-four-next-100-to-120",
            Self::PhaseNext => "queue321-five-real-tracks-phase-100-to-120",
        }
    }

    fn provider(self) -> Provider {
        match self {
            Self::Natural => Provider::Rhythm(SOURCES),
            Self::RealNext | Self::PhaseNext => Provider::Library(REAL_SOURCES),
        }
    }

    fn sources(self) -> &'static [&'static str] {
        match self {
            Self::Natural => SOURCES,
            Self::RealNext | Self::PhaseNext => REAL_SOURCES,
        }
    }
}

fn ryabina_listening_grid(model: &BeatGridModel) -> BeatGridModel {
    let shape: RawBeatGrid = serde_json::from_slice(
        kithara_test_fixtures::assets::ryabina_listening_grid_default().bytes(),
    )
    .expect("prepared Ryabina listening shape");
    let score = RawBeatGrid {
        model_id: shape.model_id,
        revision: shape.revision,
        state: shape.state,
        bpm: shape.bpm,
        beats: shape.beats,
        meter: shape.meter,
        ..model.as_raw().clone()
    };
    BeatGridModel::try_from(score).expect("the manual listening score is coherent")
}

#[kithara::test(native)]
fn prepared_ryabina_shape_preserves_coordinates_and_inherited_fields() {
    let mut supplied: RawBeatGrid =
        serde_json::from_slice(kithara_test_fixtures::assets::synthetic_grid_default().bytes())
            .expect("prepared input grid");
    supplied.duration = Some(900.125);
    let supplied = BeatGridModel::try_from(supplied).expect("grid with a known duration");
    let model = ryabina_listening_grid(&supplied);
    let raw = model.as_raw();
    assert_eq!(raw.duration, supplied.as_raw().duration);
    assert_eq!(raw.schema_version, supplied.as_raw().schema_version);
    assert_eq!(
        raw.model_id,
        "manual-listening-score:ryabina:132bpm:4-4:origin0:v1"
    );
    assert_eq!(raw.revision, 1);
    assert_eq!(raw.state, BeatGridState::Provisional);
    assert_eq!(raw.bpm, 132.0);
    assert_eq!(raw.beats.len(), 513);
    for (beat, ordinal) in raw.beats.iter().zip(0..=512_i64) {
        let seconds: f64 = ordinal.as_();
        let frame = (seconds * 60.0 / 132.0 * f64::from(RATE)).round();
        assert_eq!(beat.at.to_bits(), (frame / f64::from(RATE)).to_bits());
        assert_eq!(beat.ordinal, ordinal);
    }
    let meter = raw.meter.expect("manual meter");
    assert_eq!(meter.beats_per_bar.get(), 4);
    assert_eq!(meter.origin_beat_ordinal, 0);
    let downbeats = model.geometry().downbeats();
    assert_eq!(downbeats.len(), 129);
    for (downbeat, beat) in downbeats.iter().zip(raw.beats.iter().step_by(4)) {
        assert_eq!(downbeat.at.to_bits(), beat.at.to_bits());
        assert_eq!(downbeat.ordinal, beat.ordinal);
    }
}

type NativeStart = (TrackId, Slot, SessionFrame, Fade);
type NativeSegment = (TrackId, Slot, SessionFrame, u64, u64);

struct Voice {
    item: TrackId,
    entry: Position,
    declared: super::binding::DeclaredSource,
    decoded: Arc<Mutex<DecodedRecorder>>,
    asset: kithara_test_fixtures::asset::Asset,
    kind: MusicCase,
    first: BTreeMap<SegmentId, SlotSnapshot>,
    bound: Option<(SlotSnapshot, BeatGridSnapshot, f32)>,
    checks: usize,
}

impl Voice {
    fn native_reference(&self, range: Range<u64>) -> AudioReference {
        let started = WallInstant::now();
        let fixture = kithara_test_fixtures::reference::audio_range(&self.asset, |header| {
            native_reference_range(header, range)
        })
        .expect("independent native PCM of this named musical fixture");
        let reference_secs = started.elapsed().as_secs_f64();
        let reference_bytes = fixture.samples.len() * size_of::<f32>();
        assert_eq!(
            (fixture.sample_rate, fixture.channels),
            (RATE, 2),
            "native stereo fixture"
        );
        if self.kind == MusicCase::Natural {
            let expected_secs = if self.asset.entry().name.starts_with("rhythm_wav_16s_") {
                16
            } else {
                12
            };
            assert_eq!(
                fixture
                    .presentation_frames
                    .expect("exact native presentation")
                    .get(),
                u64::from(RATE) * expected_secs,
                "the fixed fixture matches its declared stereo duration"
            );
        }
        tracing::info!(target: "kithara_test::sync::queue321", phase = "reference_prepared",
            item = u64::from(self.item), source = self.asset.entry().name,
            reference_secs, reference_bytes);
        fixture
    }
}

fn native_reference_range(
    header: AudioReferenceHeader,
    range: Range<u64>,
) -> io::Result<Range<u64>> {
    let end = header
        .presentation_frames
        .ok_or_else(|| io::Error::other("reference has no exact native presentation"))?;
    if end.get() > header.total_frames {
        return Err(io::Error::other("native reference payload is truncated"));
    }
    if range.end > end.get() {
        return Err(io::Error::other(
            "native reference range exceeds its presentation",
        ));
    }
    Ok(range)
}

#[kithara::test(native)]
fn native_reference_range_rejects_encoder_padding_after_presentation() {
    let reference = AudioReference {
        samples: (0..24_u8).map(|sample| f32::from(sample) * 0.125).collect(),
        sample_rate: RATE,
        channels: 2,
        presentation_frames: std::num::NonZeroU64::new(10),
    };
    let bytes = Vec::try_from(&reference).expect("valid padded native reference");
    let read = |range| {
        AudioReference::from_reader_range(&mut io::Cursor::new(&bytes), |header| {
            assert_eq!(header.total_frames, 12);
            native_reference_range(header, range)
        })
    };
    let selected = read(4..10).expect("the final presentation frame is admitted");
    assert_eq!(selected.samples, reference.samples[8..20]);
    assert_eq!(selected.presentation_frames, reference.presentation_frames);
    assert!(
        read(4..11).is_err(),
        "encoder padding is not native presentation"
    );
}

struct Interval {
    voice: usize,
    slot: Slot,
    start: i64,
    active: Range<i64>,
    identity: SourceIdentity,
    source: SourceSpan,
    physical_origin: u64,
    physical_basis: SourceSpan,
    physical_domain: Range<u64>,
}

fn frame(at: SessionFrame) -> i64 {
    i64::from(at)
}

fn beat_frame(grid: &BeatGridSnapshot, beat: f64) -> i64 {
    let query = grid.position_at(MapPoint::new(
        grid.stamp(),
        Beat::new(beat).expect("finite Host beat"),
    ));
    let BeatGridQuery::Resolved(position) = query else {
        panic!("Host inverse query at beat {beat}: {query:?}; actual grid {grid:?}");
    };
    let MapPosition::Session(at) = *position.value().value() else {
        panic!("Host beat uses the session axis");
    };
    frame(at)
}

fn host_beat(grid: &BeatGridSnapshot, at: i64) -> f64 {
    let query = grid.beat_at(MapPoint::new(
        grid.stamp(),
        MapPosition::Session(SessionFrame::new(at)),
    ));
    let BeatGridQuery::Resolved(beat) = query else {
        panic!("Host beat query at actual session frame {at}: {query:?}; actual grid {grid:?}");
    };
    f64::from(*beat.value().value())
}

fn envelope(capture: &LinkCapture, item: TrackId, mixer: DeckMixerConfig) -> impl Fn(i64) -> f32 {
    let (_, _, start, fade) = *capture
        .starts
        .iter()
        .find(|(owner, ..)| *owner == item)
        .expect("every audible item has its own native Start");
    let settings = match fade {
        Fade::Crossfade(envelope) => envelope.settings(),
        Fade::Declick => CrossfadeSettings {
            duration: Seconds(mixer.declick().smooth_seconds.max(0.0)),
            curve: CrossfadeCurve::Linear,
            depth: 0.0,
            position: 0.5,
        },
    };
    let gain = |settings: CrossfadeSettings, at: SessionFrame, incoming: bool| {
        let rate: f32 = RATE.as_();
        let Seconds(seconds) = settings.duration else {
            panic!("this reference uses physical profiles");
        };
        let frames: u64 = (seconds * rate).round().as_();
        let last = frames.saturating_sub(1);
        let start = frame(at);
        let (out, into) = settings.gains(1.0);
        let settled = if incoming { into } else { out };
        move |session| {
            let elapsed =
                u64::try_from(session - start).expect("gain lies after its native command");
            if elapsed >= last {
                return settled;
            }
            let elapsed: f32 = elapsed.as_();
            let last: f32 = last.as_();
            let (out, into) = settings.gains((elapsed / last).min(1.0));
            if incoming { into } else { out }
        }
    };
    let incoming = gain(settings, start, true);
    let outgoing: Vec<_> = capture
        .fades
        .iter()
        .filter(|(owner, _, _, _, dir)| *owner == item && *dir == FadeDir::Out)
        .map(|(_, _, at, settings, _)| (frame(*at), gain(*settings, *at, false)))
        .collect();
    move |session| {
        outgoing
            .iter()
            .find(|(at, _)| *at <= session)
            .map_or_else(|| incoming(session), |(_, gain)| gain(session))
    }
}

#[kithara::test]
fn prepared_native_envelope_preserves_command_order_and_endpoints() {
    let item = TrackId(7);
    let rate: f32 = RATE.as_();
    let settings = CrossfadeSettings {
        duration: Seconds(11.0 / rate),
        curve: CrossfadeCurve::Linear,
        depth: 1.0,
        position: 0.5,
    };
    let capture = LinkCapture {
        starts: vec![(
            item,
            Slot::new(0),
            SessionFrame::new(0),
            Fade::Crossfade(kithara::render::mock::envelope(settings)),
        )],
        fades: vec![
            (
                TrackId(8),
                Slot::new(1),
                SessionFrame::new(1),
                settings,
                FadeDir::Out,
            ),
            (
                item,
                Slot::new(0),
                SessionFrame::new(40),
                settings,
                FadeDir::Out,
            ),
            (
                item,
                Slot::new(0),
                SessionFrame::new(20),
                settings,
                FadeDir::Out,
            ),
        ],
        ..LinkCapture::default()
    };
    let gain = envelope(&capture, item, DeckMixerConfig::default());
    for (session, expected) in [
        (0, 0.0_f32),
        (5, 0.5),
        (10, 1.0),
        (19, 1.0),
        (20, 1.0),
        (25, 0.5),
        (30, 0.0),
        (39, 0.0),
        (40, 1.0),
        (45, 0.5),
        (50, 0.0),
    ] {
        assert_eq!(
            gain(session).to_bits(),
            expected.to_bits(),
            "frame {session}"
        );
    }
}

fn intervals(
    voices: &[Voice],
    capture: &LinkCapture,
    consumed: &BTreeMap<TrackId, Capture>,
    bounded_end: Option<(TrackId, SessionFrame)>,
) -> Vec<Interval> {
    let mut result: Vec<_> = voices
        .iter()
        .enumerate()
        .flat_map(|(index, voice)| {
            voice_intervals(index, voice, capture, &consumed[&voice.item], bounded_end)
        })
        .collect();
    result.sort_by_key(|interval| (interval.slot.get(), interval.active.start));
    result
}

fn entry_boundary(voice: &Voice) -> Duration {
    let model = voice.declared.model();
    let raw = model.as_raw();
    let at_or_after = |seconds| {
        Duration::try_from_secs_f64(seconds).expect("finite declared beat time") >= voice.entry
    };
    let seconds = if raw.meter.is_some() {
        model
            .geometry()
            .downbeats()
            .iter()
            .find(|beat| at_or_after(beat.at))
            .expect("a declared downbeat covers the requested entry")
            .at
    } else {
        raw.beats
            .iter()
            .find(|beat| at_or_after(beat.at))
            .expect("a declared beat covers the requested entry")
            .at
    };
    Duration::try_from_secs_f64(seconds).expect("finite declared entry boundary")
}

fn residency_origin(voice: &Voice, info: AudioChunkInfo) -> u64 {
    let events = kithara_test_utils::test::usdt::events_of("lane_source_ready");
    let mut ready = events.iter().filter(|event| {
        event.field("item") == Some(u64::from(voice.item))
            && event.field("segment") == Some(info.segment.get())
            && event.field("source_revision") == Some(info.source_revision)
    });
    let event = ready.next().unwrap_or_else(|| {
        panic!(
            "UNSUPPORTED_ORACLE_WITNESS: item {:?}, segment {:?}: no actual current-ready source basis",
            voice.item, info.segment
        )
    });
    assert!(
        ready.next().is_none(),
        "UNSUPPORTED_ORACLE_WITNESS: current-ready source basis must be unique per item/segment/revision"
    );
    event.field("lane_seq").expect("actual preparation receipt");
    event
        .field("source_first_frame")
        .expect("actual first pre-Warp physical input")
}

fn native_end(
    capture: &LinkCapture,
    item: TrackId,
    bounded_end: Option<(TrackId, SessionFrame)>,
) -> i64 {
    if let Some((last, end)) = bounded_end
        && item == last
    {
        assert!(
            capture
                .faded
                .iter()
                .chain(&capture.ended)
                .all(|(owner, ..)| *owner != item),
            "bounded final voice has no native terminal event"
        );
        return frame(end);
    }
    capture
        .faded
        .iter()
        .chain(&capture.ended)
        .filter(|(owner, ..)| *owner == item)
        .map(|(_, _, at)| frame(*at))
        .min()
        .expect("native terminal frame")
}

fn native_end_precludes_speed(
    capture: Option<&LinkCapture>,
    item: TrackId,
    when: When<SessionFrame>,
) -> bool {
    let (Some(capture), When::At(at)) = (capture, when) else {
        return false;
    };
    capture
        .faded
        .iter()
        .chain(&capture.ended)
        .any(|(owner, _, end)| *owner == item && at >= *end)
}

#[kithara::test]
fn speed_settlement_retains_every_frame_before_the_native_end() {
    let item = TrackId::allocate();
    let other = TrackId::allocate();
    let slot = Slot::new(0);
    let end = SessionFrame::new(3_232_029);
    let at = When::At(SessionFrame::new(3_232_283));
    let mut capture = LinkCapture::default();
    assert!(!native_end_precludes_speed(None, item, at));
    capture
        .fades
        .push((item, slot, end, CrossfadeSettings::default(), FadeDir::Out));
    assert!(!native_end_precludes_speed(Some(&capture), item, at));
    capture.faded.push((other, slot, end));
    assert!(!native_end_precludes_speed(Some(&capture), item, at));
    capture.faded.push((item, slot, end));
    assert!(native_end_precludes_speed(Some(&capture), item, at));
    assert!(native_end_precludes_speed(
        Some(&capture),
        item,
        When::At(end)
    ));
    assert!(!native_end_precludes_speed(
        Some(&capture),
        item,
        When::At(SessionFrame::new(i64::from(end) - 1)),
    ));
    assert!(!native_end_precludes_speed(
        Some(&capture),
        item,
        When::Next
    ));
    capture.faded.clear();
    capture.ended.push((item, slot, end));
    assert!(native_end_precludes_speed(Some(&capture), item, at));
}

fn voice_intervals(
    index: usize,
    voice: &Voice,
    capture: &LinkCapture,
    consumed: &Capture,
    bounded_end: Option<(TrackId, SessionFrame)>,
) -> Vec<Interval> {
    let mut result = Vec::new();
    let &(_, slot, start, _) = capture
        .starts
        .iter()
        .find(|(owner, ..)| *owner == voice.item)
        .expect("one actual Start per item");
    let end = native_end(capture, voice.item, bounded_end);
    assert!(end > frame(start), "each real source has an audible domain");
    let packets = source_packets(voice, capture, slot, start, end);
    let (&first_start, &first_info) = packets
        .first_key_value()
        .expect("first actual complete source packet");
    assert_eq!(
        first_start,
        frame(start),
        "first actual source packet owns the native Start"
    );
    assert_eq!(
        first_info.lane_frame, 0,
        "first actual packet starts at the native segment origin"
    );
    let first_span = first_info
        .source_span
        .expect("first retained source geometry");
    assert_eq!(
        first_span.output_frames(),
        u64::from(first_info.frames),
        "first original packet retains its complete output extent"
    );
    assert_eq!(
        first_span.position_at(0),
        Some(entry_boundary(voice)),
        "actual first SourceSpan starts at the supplied first grid boundary"
    );
    assert_eq!(
        (
            first_info.spec.sample_rate.get(),
            first_info.spec.channels()
        ),
        (RATE, 2),
        "UNSUPPORTED_ORACLE_WITNESS: the fixed native source format never changes"
    );
    let identity = SourceIdentity::from(first_info);
    for info in packets.values() {
        assert_eq!(
            (
                info.segment,
                info.spec,
                info.source_revision,
                info.media_origin
            ),
            (
                first_info.segment,
                identity.spec,
                identity.source_revision,
                identity.media_origin,
            ),
            "UNSUPPORTED_ORACLE_WITNESS: no source Segment/spec/revision/origin change after actual Start"
        );
    }
    let initial_raw = first_span
        .source_ratio_at(0)
        .expect("first actual source span origin");
    let mut recording = voice.decoded.lock();
    let decoded = recording.view();
    let fixture_range = decoded
        .fixture_range(identity)
        .expect("captured fixture range");
    let fixture = voice.native_reference(fixture_range.clone());
    let physical_basis = decoded.physical_basis_lookup(identity);
    let (initial_origin, initial_basis) = physical_basis(initial_raw)
        .unwrap_or_else(|error| panic!("item {:?}: {error}", voice.item));
    let origin = residency_origin(voice, first_info);
    let initial_physical = initial_basis
        .output_ratio_at_source(initial_origin, initial_raw)
        .expect("first actual decoded physical source origin");
    assert!(
        initial_physical.0 >= u128::from(origin) * initial_physical.1.get(),
        "actual cue never precedes the witnessed retained prefix"
    );
    let endpoint = initial_basis
        .output_ratio_at_source(
            initial_origin,
            first_span
                .source_ratio_at(first_span.output_frames())
                .expect("first exact source-span endpoint"),
        )
        .expect("first physical source-window endpoint");
    let demand = endpoint.0.div_ceil(endpoint.1.get()) + 17 - u128::from(origin);
    assert!(
        demand <= (2 * SOURCE_BLOCK) as u128,
        "UNSUPPORTED_ORACLE_WITNESS: first no-keylock quantum exceeds the guaranteed residency capacity"
    );
    let physical_domain = decoded
        .fixture_domain(first_info, &fixture, fixture_range.start, origin)
        .unwrap_or_else(|error| panic!("named source {:?}: {error}", voice.item));
    let slices = consumed
        .covered(frame(start)..end)
        .unwrap_or_else(|error| panic!("item {:?}: {error}", voice.item));
    let mut frontier = frame(start);
    for (slice_start, interval) in slices {
        assert_eq!(
            (
                interval.identity.spec,
                interval.identity.source_revision,
                interval.identity.media_origin,
            ),
            (
                identity.spec,
                identity.source_revision,
                identity.media_origin
            ),
            "every actual consumed slice retains the first native source identity"
        );
        let span = interval.source;
        let slice_end = slice_start + i64::try_from(span.output_frames()).expect("slice frames");
        let active = slice_start.max(frame(start))..slice_end.min(end);
        assert_eq!(
            active.start, frontier,
            "item {:?}: actual consumed SourceSpan has a gap or overlap at {frontier}",
            voice.item
        );
        frontier = active.end;
        let raw = span
            .source_ratio_at(u64::try_from(active.start - slice_start).expect("slice offset"))
            .expect("exact consumed interval has a raw source coordinate");
        let (physical_origin, physical_basis) =
            physical_basis(raw).unwrap_or_else(|error| panic!("item {:?}: {error}", voice.item));
        result.push(Interval {
            voice: index,
            slot,
            start: slice_start,
            active,
            identity: interval.identity,
            source: span,
            physical_origin,
            physical_basis,
            physical_domain: physical_domain.clone(),
        });
    }
    drop(physical_basis);
    drop(recording);
    assert_eq!(
        frontier, end,
        "every audible sample through the native end has actual source geometry"
    );
    result
}

fn source_packets(
    voice: &Voice,
    capture: &LinkCapture,
    slot: Slot,
    start: SessionFrame,
    end: i64,
) -> BTreeMap<i64, AudioChunkInfo> {
    let mut packets = BTreeMap::new();
    for &(at, owner, seat, consumed) in &capture.consumed {
        if owner != voice.item {
            continue;
        }
        assert_eq!(
            seat, slot,
            "item never migrates away from its allocated slot"
        );
        let Some(info) = consumed.source else {
            continue;
        };
        let Some(mark) = consumed.mark else {
            continue;
        };
        assert_eq!(
            mark.lane.segment, info.segment,
            "actual packet/mark segment"
        );
        if mark.lane.frame <= info.lane_frame && info.frames > 0 {
            continue;
        }
        let custody = capture
            .segments
            .iter()
            .filter(|(item, seat, applied, segment, _)| {
                *item == owner && *seat == slot && *applied <= at && *segment == info.segment.get()
            })
            .map(|(_, _, applied, _, _)| frame(*applied))
            .max()
            .unwrap_or_else(|| {
                panic!(
                    "native Attach/Adopt owns every consumed source segment; \
                     owner={owner:?}; slot={slot:?}; observed_at={at:?}; \
                     snapshot={consumed:?}; start={start:?}; end={end}; \
                     segments={:?}; starts={:?}",
                    capture.segments, capture.starts,
                )
            });
        let origin = custody.max(frame(start));
        if consumed.state == SlotState::Playing
            && frame(mark.session) > frame(start)
            && frame(mark.session) < end
        {
            assert_eq!(
                frame(mark.session) - i64::try_from(mark.lane.frame).expect("lane frame"),
                origin,
                "native start/adoption owns the active lane/session translation"
            );
        }
        if info.frames == 0 {
            assert!(
                info.end_of_track,
                "only the actual terminal packet has no frames"
            );
            continue;
        }
        let span = info
            .source_span
            .expect("actual audio packet has an exact SourceSpan");
        assert!(span.output_frames() > 0);
        let packet_start =
            origin + i64::try_from(info.lane_frame).expect("packet lane fits session");
        if let Some(previous) = packets.insert(packet_start, info) {
            assert_eq!(
                previous, info,
                "same source interval has one immutable geometry"
            );
        }
    }
    packets
}

fn physical_reference_span(span: SourceSpan, basis: SourceSpan, origin: u64) -> Option<SourceSpan> {
    let pivot = basis.source_ratio_at(0)?;
    let inverse = basis.source_inverse(origin)?;
    let adjacent = inverse.output_at((pivot.0.checked_add(pivot.1.get())?, pivot.1))?;
    let advance = adjacent
        .0
        .checked_sub(u128::from(origin).checked_mul(adjacent.1.get())?)?;
    span.scaled_from(
        pivot,
        (u128::from(origin), std::num::NonZeroU128::MIN),
        (advance, adjacent.1),
    )
}

#[kithara::test]
fn prepared_physical_reference_preserves_exact_coordinates_and_speed() {
    let rate = NonZeroU32::new(RATE).expect("reference rate");
    let denominator = std::num::NonZeroU128::new(17).expect("reference denominator");
    let approach = SourceSpan::approaching(
        100_001,
        denominator,
        kithara::signal::ExponentialApproach::new(0.73, 1.37, 48.0).expect("reference approach"),
        5,
        rate,
        257,
    )
    .expect("analytic reference");
    let spans = [
        SourceSpan::try_from((100_001, 7, denominator, rate, 257)).expect("affine reference"),
        SourceSpan::try_from((100_001, 500, -1, denominator, rate, 257))
            .expect("accelerating reference"),
        approach,
        approach
            .scaled_from(
                (0, std::num::NonZeroU128::MIN),
                (1 << 24, std::num::NonZeroU128::MIN),
                (
                    147,
                    std::num::NonZeroU128::new(160).expect("reference scale"),
                ),
            )
            .expect("transformed analytic reference"),
    ];
    for (step, divisor) in [(147, 49), (147, 160), (1, 1)] {
        let basis = SourceSpan::try_from((
            503,
            step,
            std::num::NonZeroU128::new(divisor).expect("decoded denominator"),
            rate,
            512,
        ))
        .expect("affine decoded basis");
        for origin in [0, 50_000, 1 << 24] {
            let inverse = basis.source_inverse(origin).expect("decoded inverse");
            for source in spans {
                for domain in [0..257, 7..251] {
                    let clipped = source
                        .for_output_range(domain.clone())
                        .expect("source slice");
                    let prepared = physical_reference_span(clipped, basis, origin)
                        .expect("prepared physical source");
                    let mut previous = None;
                    for offset in 0..=clipped.output_frames() {
                        let expected = inverse
                            .output_at(
                                source
                                    .source_ratio_at(domain.start + offset)
                                    .expect("raw source"),
                            )
                            .expect("pointwise physical source");
                        let actual = prepared
                            .source_ratio_at(offset)
                            .expect("prepared coordinate");
                        assert_eq!(
                            actual, expected,
                            "origin {origin}, domain {domain:?}, frame {offset}"
                        );
                        if let Some((before, prepared_before)) = previous {
                            let expected_speed =
                                super::control::physical_source_speed(before, expected)
                                    .expect("pointwise speed");
                            let actual_speed =
                                super::control::physical_source_speed(prepared_before, actual)
                                    .expect("prepared speed");
                            assert_eq!(actual_speed.to_bits(), expected_speed.to_bits());
                        }
                        previous = Some((expected, actual));
                    }
                }
            }
        }
    }
}

struct VoiceReference {
    start: i64,
    samples: Vec<[f32; 2]>,
}

struct ReferenceSpec<'a> {
    voices: &'a [Voice],
    capture: &'a LinkCapture,
    intervals: &'a [Interval],
    mixer: DeckMixerConfig,
}

fn render_voice_reference(
    voice_index: usize,
    voice: &Voice,
    voice_intervals: &[&Interval],
    domain: &Range<i64>,
    shift: bool,
) -> Option<VoiceReference> {
    let mut voice_start = i64::MAX;
    let mut voice_end = i64::MIN;
    let mut any = false;
    for interval in voice_intervals {
        let active_start = interval.active.start.max(domain.start);
        let active_end = interval.active.end.min(domain.end);
        if active_start < active_end {
            voice_start = voice_start.min(active_start);
            voice_end = voice_end.max(active_end);
            any = true;
        }
    }
    if !any {
        return None;
    }
    tracing::info!(
        target: "kithara_test::sync::queue321",
        phase = "reference_progress",
        item = u64::from(voice.item),
        session_frame = voice_start,
        domain_start = domain.start,
        domain_end = domain.end,
        shift
    );
    let len = usize::try_from(voice_end - voice_start).expect("voice reference domain");
    let mut samples = vec![[0.0_f32; 2]; len];
    let mut recording = voice.decoded.lock();
    {
        let decoded = recording.view();
        for interval in voice_intervals {
            debug_assert_eq!(interval.voice, voice_index);
            let active =
                interval.active.start.max(domain.start)..interval.active.end.min(domain.end);
            if active.is_empty() {
                continue;
            }
            let source_start = u64::try_from(active.start - interval.start).expect("source offset");
            let source_end = u64::try_from(active.end - interval.start).expect("source endpoint");
            let span = interval
                .source
                .for_output_range(source_start..source_end)
                .and_then(|source| {
                    physical_reference_span(
                        source,
                        interval.physical_basis,
                        interval.physical_origin,
                    )
                })
                .expect("the admitted decoded basis projects the active source interval");
            let mut sample_source = decoded
                .sampler_at_domain(interval.identity, [0, 1], interval.physical_domain.clone())
                .unwrap_or_else(|error| {
                    panic!("source {:?} session {}: {error}", voice.item, active.start)
                });
            let mut carried = None;
            let mut speeds = super::control::SourceSpeeds::default();
            let active_start = active.start;
            for session in active {
                let offset = u64::try_from(session - active_start).expect("source offset");
                let physical = carried.take().unwrap_or_else(|| {
                    span.source_ratio_at(offset)
                        .expect("actual decoded physical coordinate")
                });
                let endpoint = span
                    .source_ratio_at(offset + 1)
                    .expect("physical source endpoint");
                carried = Some(endpoint);
                let speed = speeds
                    .between(physical, endpoint)
                    .expect("actual source speed");
                let position = if shift {
                    (
                        physical
                            .0
                            .checked_add(physical.1.get())
                            .expect("negative control source shift"),
                        physical.1,
                    )
                } else {
                    physical
                };
                let dest = usize::try_from(session - voice_start).expect("voice reference offset");
                samples[dest] = sample_source(position, speed).unwrap_or_else(|error| {
                    panic!("source {:?} session {session}: {error}", voice.item)
                });
            }
        }
    }
    drop(recording);
    Some(VoiceReference {
        start: voice_start,
        samples,
    })
}

fn render_all_voices_parallel(
    voices: &[Voice],
    intervals: &[Interval],
    domain: &Range<i64>,
) -> Vec<Option<VoiceReference>> {
    let mut grouped: Vec<Vec<&Interval>> = vec![Vec::new(); voices.len()];
    for interval in intervals {
        grouped[interval.voice].push(interval);
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = voices
            .iter()
            .zip(&grouped)
            .enumerate()
            .map(|(voice_index, (voice, voice_intervals))| {
                scope.spawn(move || {
                    render_voice_reference(voice_index, voice, voice_intervals, domain, false)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("voice reference worker completed"))
            .collect()
    })
}

#[derive(serde::Deserialize)]
struct PhaseNotes {
    provenance: String,
    profile: Percussion,
    attacks: Vec<(u64, i64)>,
}

fn retain_queue_checks(
    taps: [&mut Option<AudioArtifactTap>; 2],
    checks: &serde_json::Value,
) -> io::Result<()> {
    let annotated = checks["percussion_phase"]["annotations_present"] == true;
    if annotated && taps.iter().all(|tap| tap.is_none()) {
        return Err(io::Error::other(
            "annotated phase capture requires KITHARA_AUDIO_ARTIFACT_DIR",
        ));
    }
    for slot in taps {
        if let Some(tap) = slot {
            tap.evidence("queue321_final_checks", checks.clone());
        }
        if annotated && let Some(tap) = slot.take() {
            tap.finish()?;
        }
    }
    Ok(())
}

#[kithara::test(native)]
fn real_music_phase_annotated_capture_requires_artifact() {
    let checks = serde_json::json!({"percussion_phase": {"annotations_present": true}});
    assert!(retain_queue_checks([&mut None, &mut None], &checks).is_err());
    let control = serde_json::json!({"percussion_phase": {"annotations_present": false}});
    assert!(retain_queue_checks([&mut None, &mut None], &control).is_ok());
}

fn phase_notes() -> BTreeMap<String, PhaseNotes> {
    let Some(path) = std::env::var_os("KITHARA_QUEUE_PHASE_NOTES") else {
        return BTreeMap::new();
    };
    let bytes = std::fs::read(path).expect("read local queue annotations");
    let notes: BTreeMap<String, PhaseNotes> =
        serde_json::from_slice(&bytes).expect("source frames and planned Host beats");
    assert!(!notes.is_empty(), "phase annotation file is empty");
    notes
}

fn mapped_attacks(
    notes: &PhaseNotes,
    slices: &BTreeMap<i64, ConsumedInterval>,
    grid: &BeatGridSnapshot,
    range: &Range<i64>,
) -> Vec<Attack> {
    assert!(!notes.provenance.trim().is_empty());
    notes
        .attacks
        .iter()
        .filter_map(|&(source, beat)| {
            let host = beat_frame(grid, beat.as_());
            if !range.contains(&host) {
                return None;
            }
            let source_frames: f64 = source.as_();
            let target = Duration::from_secs_f64(source_frames / f64::from(RATE));
            let consumed = slices
                .iter()
                .find_map(|(&start, slice)| {
                    let at = target.checked_add(slice.identity.media_origin?)?;
                    let span = slice.source;
                    let mut end = span.output_frames();
                    if at < span.position_at(0)? || at >= span.position_at(end)? {
                        return None;
                    }
                    let mut first = 0;
                    while first < end {
                        let mid = first + (end - first) / 2;
                        if span.position_at(mid)? < at {
                            first = mid + 1;
                        } else {
                            end = mid;
                        }
                    }
                    Some(start + i64::try_from(first).expect("captured offset"))
                })
                .filter(|at| range.contains(at));
            Some(Attack {
                source,
                consumed,
                host,
            })
        })
        .collect()
}

fn kick_pcm(range: &Range<i64>, hits: impl Iterator<Item = i64>) -> Vec<[f32; 2]> {
    let mut pcm = vec![[0.0; 2]; usize::try_from(range.end - range.start).expect("four bars")];
    for host in hits {
        let start = usize::try_from(host - range.start).expect("beat offset");
        for (i, frame) in pcm[start..].iter_mut().take(1920).enumerate() {
            let sample: f32 = i.as_();
            let rate: f32 = RATE.as_();
            let time = sample / rate;
            *frame = [(time * 75.0 * std::f32::consts::TAU).cos() * (-90.0 * time).exp(); 2];
        }
    }
    pcm
}

fn host_phase_controls(grid: &BeatGridSnapshot, first: i64) -> serde_json::Value {
    let beats: Vec<_> = (first..=first + 16)
        .map(|beat| beat_frame(grid, beat.as_()))
        .collect();
    let range = beats[0]..beats[16];
    let attacks: Vec<_> = beats[1..16]
        .iter()
        .step_by(2)
        .map(|&host| Attack {
            source: u64::try_from(host - range.start).expect("beat offset"),
            consumed: Some(host),
            host,
        })
        .collect();
    let pcm = kick_pcm(&range, attacks.iter().map(|attack| attack.host));
    let deck = Deck {
        profile: Percussion::Kick,
        pcm: &pcm,
        attacks: &attacks,
    };
    let [aligned, negative] = measure_with_twin(RATE, range, &beats, [deck; 2]);
    assert!(aligned.complete, "{aligned:?}");
    assert!(aligned.discriminates_20ms(&negative), "{negative:?}");
    serde_json::json!({"synthetic_aligned": aligned, "synthetic_shifted_20ms": negative})
}

fn publish_queue_other_stem(dir: &std::path::Path, samples: &[f32]) -> io::Result<String> {
    let bytes: Vec<u8> = samples
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect();
    let sha = crate::real_music_phase_oracle::artifacts::pcm_f32_sha256_hex(samples);
    let path = dir.join(format!("{sha}.f32le"));
    if path.exists() {
        let existing = std::fs::read(&path)?;
        if existing != bytes {
            return Err(io::Error::other(format!(
                "corrupted or truncated existing queue stem sidecar: {}",
                path.display()
            )));
        }
        return Ok(sha);
    }
    std::fs::write(&path, &bytes)?;
    Ok(sha)
}

#[kithara::test(native)]
fn real_music_phase_queue_stem_publication_rejects_truncated_sidecar() {
    let dir = kithara_test_utils::TestTempDir::new();
    let samples = [0.25_f32, -0.25_f32, 0.5_f32, -0.5_f32];
    let sha = publish_queue_other_stem(dir.path(), &samples).expect("initial stem publish");
    assert_eq!(
        publish_queue_other_stem(dir.path(), &samples).expect("idempotent publish"),
        sha
    );
    std::fs::write(dir.path().join(format!("{sha}.f32le")), b"short").expect("truncate sidecar");
    assert!(publish_queue_other_stem(dir.path(), &samples).is_err());
}

fn queue_licensed_corpus_status(
    annotated_transitions: usize,
    qualified_transitions: usize,
    total_transitions: usize,
) -> &'static str {
    match annotated_transitions {
        0 => "not run",
        count if count < total_transitions => "incomplete",
        _ if qualified_transitions == total_transitions => "passed",
        _ => "failed",
    }
}

#[kithara::test(native)]
fn real_music_phase_queue_corpus_status_requires_complete_matching_annotations() {
    assert_eq!(queue_licensed_corpus_status(0, 0, 4), "not run");
    assert_eq!(queue_licensed_corpus_status(2, 2, 4), "incomplete");
    assert_eq!(queue_licensed_corpus_status(4, 3, 4), "failed");
    assert_eq!(queue_licensed_corpus_status(4, 4, 4), "passed");
}

fn queue_phase(
    spec: &ReferenceSpec<'_>,
    refs: &[Option<VoiceReference>],
    data: &CapturedMusic,
    consumed: &BTreeMap<TrackId, Capture>,
    grid: &BeatGridSnapshot,
    failures: &mut Vec<String>,
) -> serde_json::Value {
    let notes = phase_notes();
    let references: Vec<_> = refs.iter().map(Option::as_ref).collect();
    let mut transitions = Vec::new();
    let mut annotated_transitions = 0_usize;
    let mut qualified_transitions = 0_usize;
    for (index, pair) in spec.voices.windows(2).enumerate() {
        let start = spec
            .capture
            .starts
            .iter()
            .find(|(id, ..)| *id == pair[1].item)
            .expect("incoming start")
            .2;
        let range = frame(start)..native_end(spec.capture, pair[0].item, data.bounded_end);
        assert!(!range.is_empty());
        let first: i64 = host_beat(grid, range.start).floor().as_();
        let last: i64 = host_beat(grid, range.end).ceil().as_();
        let beats: Vec<_> = (first..=last)
            .map(|beat| beat_frame(grid, beat.as_()))
            .collect();
        assert!(
            beats
                .iter()
                .filter(|&&at| range.start <= at && at <= range.end)
                .count()
                >= 17,
            "phase capture requires four complete Host bars"
        );
        let sources = [0, 1].map(|i| pair[i].asset.entry().name);
        let inputs = sources.map(|name| notes.get(name));
        let slices = [0, 1].map(|i| {
            consumed[&pair[i].item]
                .covered(range.clone())
                .expect("physical overlap")
        });
        let mapped = [0, 1].map(|i| {
            inputs[i].map_or_else(Vec::new, |n| mapped_attacks(n, &slices[i], grid, &range))
        });
        let coordinates = [0,1].map(|i| {
            let (&at, slice) = slices[i].first_key_value().expect("first overlap slice");
            let offset = u64::try_from(range.start - at).expect("slice offset");
            serde_json::json!({
                "fixture": sources[i], "item": u64::from(pair[i].item),
                "planned_entry_seconds": entry_boundary(&pair[i]).as_secs_f64(),
                "consumed_at_overlap_seconds": slice.source.position_at(offset).expect("source time").as_secs_f64(),
                "annotation_source": inputs[i].map(|n| &n.provenance),
                "annotation_profile": inputs[i].map(|n| n.profile),
                "annotation_attacks": inputs[i].map(|n| &n.attacks),
            })
        });
        let start = usize::try_from(range.start).expect("overlap start");
        let end = usize::try_from(range.end).expect("overlap end");
        let master = &data.pcm.as_chunks::<2>().0[start..end];
        let others =
            [0, 1].map(|i| mix_voice_references(spec, &references, range.clone(), Some(index + i)));
        let other_pcm_sha256 = [0, 1].map(|i| {
            let sha = crate::real_music_phase_oracle::artifacts::pcm_f32_sha256_hex(&others[i]);
            if !notes.is_empty()
                && let Some(dir) = std::env::var_os("KITHARA_AUDIO_ARTIFACT_DIR")
                && let Err(error) =
                    publish_queue_other_stem(&std::path::PathBuf::from(dir), &others[i])
            {
                failures.push(format!(
                    "transition {index} side {i} stem publication failed: {error}"
                ));
            }
            sha
        });
        let stems = [0, 1].map(|i| {
            master
                .iter()
                .zip(others[i].as_chunks::<2>().0)
                .map(|(a, b)| [a[0] - b[0], a[1] - b[1]])
                .collect::<Vec<_>>()
        });
        let overlap_start = range.start;
        let overlap_end = range.end;
        let [observed, shifted] = measure_with_twin(
            RATE,
            range,
            &beats,
            [0, 1].map(|i| Deck {
                profile: inputs[i].map_or(Percussion::Kick, |n| n.profile),
                pcm: &stems[i],
                attacks: &mapped[i],
            }),
        );
        let discriminated = observed.discriminates_20ms(&shifted);
        let transition_annotated = inputs[0].is_some() && inputs[1].is_some();
        if transition_annotated {
            annotated_transitions += 1;
            if discriminated {
                qualified_transitions += 1;
            }
        }
        if !notes.is_empty() && !discriminated {
            failures.push(format!(
                "transition {index} lacks qualified phase or a measured +20 ms displacement"
            ));
        }
        transitions.push(serde_json::json!({
            "request": frame(data.next_requests[index].1), "coordinates": coordinates,
            "overlap_frames": {"start": overlap_start, "end": overlap_end},
            "other_pcm_sha256": other_pcm_sha256,
            "first_host_beat": first,
            "host_beats": beats, "observed": observed, "shifted_20ms": shifted,
            "host_controls": host_phase_controls(grid, first - 16),
            "shift_discriminated": discriminated,
        }));
    }
    assert_eq!(transitions.len(), 4);
    let licensed_corpus = queue_licensed_corpus_status(
        annotated_transitions,
        qualified_transitions,
        transitions.len(),
    );
    serde_json::json!({
        "method": "captured Master minus other native references at consumed spans",
        "engine": "OfflineHostRender Signalsmith rate", "rate": RATE, "channels": 2,
        "inputs": REAL_SOURCES,
        "master_pcm_sha256": crate::real_music_phase_oracle::artifacts::pcm_f32_sha256_hex(&data.pcm),
        "output_pcm_sha256": crate::real_music_phase_oracle::artifacts::pcm_f32_sha256_hex(&data.output),
        "annotations_present": !notes.is_empty(),
        "annotated_transitions": annotated_transitions,
        "qualified_transitions": qualified_transitions,
        "licensed_corpus": licensed_corpus,
        "transitions": transitions,
        "listening": "not run", "validation-pop-mixing-matrix": "not run",
    })
}

fn mix_voice_references(
    spec: &ReferenceSpec<'_>,
    voice_refs: &[Option<&VoiceReference>],
    domain: Range<i64>,
    omit: Option<usize>,
) -> Vec<f32> {
    let frames = usize::try_from(domain.end - domain.start).expect("reference domain");
    let mut expected = vec![0.0_f32; frames * 2];
    let mut gains = BTreeMap::new();
    for interval in spec.intervals {
        if omit == Some(interval.voice) {
            continue;
        }
        let active = interval.active.start.max(domain.start)..interval.active.end.min(domain.end);
        if active.is_empty() {
            continue;
        }
        let voice = &spec.voices[interval.voice];
        let gain = gains
            .entry(interval.voice)
            .or_insert_with(|| envelope(spec.capture, voice.item, spec.mixer));
        let voice_ref = voice_refs[interval.voice]
            .expect("active interval must have a rendered voice reference");
        for session in active {
            let src_idx = usize::try_from(session - voice_ref.start).expect("voice sample index");
            let samples = voice_ref.samples[src_idx];
            let gain = gain(session);
            let base = usize::try_from(session - domain.start).expect("reference offset") * 2;
            for (channel, sample) in samples.into_iter().enumerate() {
                if gain == 1.0 {
                    expected[base + channel] += sample;
                } else if gain != 0.0 {
                    expected[base + channel] = sample.mul_add(gain, expected[base + channel]);
                }
            }
        }
    }
    let ceiling = f32::from(kithara::effects::LimiterConfig::default().ceiling());
    for sample in &mut expected {
        *sample *= CONTROL_GAIN;
        assert!(
            sample.is_finite() && sample.abs() < ceiling,
            "declared mix must retain limiter headroom"
        );
    }
    expected
}

#[derive(Default)]
struct LaneOutcomes {
    recorded: usize,
    answered: BTreeSet<(TrackId, Seq)>,
}

impl LaneOutcomes {
    fn observe(&mut self, observation: &LinkObservation) {
        assert!(
            observation.placement_receipts.len() >= self.recorded,
            "Lane receipt history is append-only"
        );
        for (item, origin, receipt) in &observation.placement_receipts[self.recorded..] {
            if *origin == LinkReceiptOrigin::Lane {
                let seq = match receipt {
                    kithara::play::Settled::Applied { seq, .. }
                    | kithara::play::Settled::Rejected { seq, .. } => *seq,
                    kithara::play::Settled::Pending => continue,
                };
                self.answered.insert((*item, seq));
            }
        }
        self.recorded = observation.placement_receipts.len();
    }

    fn settled(&mut self, o: &LinkObservation, now: SessionFrame) -> bool {
        self.observe(o);
        cue_preparations_settled(o)
            && o.speeds.iter().all(|speed| {
                !matches!(
                    speed.before.status,
                    kithara::play::TrackStatus::Playing { .. }
                ) || matches!(speed.at, When::At(at) if at > now)
                    || self.answered.contains(&(speed.item, speed.seq))
                    || native_end_precludes_speed(o.capture.as_ref(), speed.item, speed.at)
            })
    }
}

#[kithara::test(native)]
fn lane_outcome_index_retains_origin_and_item_custody_as_history_grows() {
    let (posts, _owner) = mailbox::<(), ()>();
    let first = posts.post(()).expect("first sequence").seq();
    let second = posts.post(()).expect("second sequence").seq();
    let item = TrackId::from(1);
    let other = TrackId::from(2);
    let mut observation = LinkObservation::default();
    let mut outcomes = LaneOutcomes::default();
    observation.placement_receipts.push((
        item,
        LinkReceiptOrigin::Deck,
        kithara::play::Settled::Applied {
            seq: first,
            at: SessionFrame::new(0),
        },
    ));
    observation.placement_receipts.push((
        item,
        LinkReceiptOrigin::Lane,
        kithara::play::Settled::Pending,
    ));
    outcomes.observe(&observation);
    assert!(outcomes.answered.is_empty());
    observation.placement_receipts.push((
        item,
        LinkReceiptOrigin::Lane,
        kithara::play::Settled::Applied {
            seq: first,
            at: SessionFrame::new(0),
        },
    ));
    outcomes.observe(&observation);
    assert!(outcomes.answered.contains(&(item, first)));
    assert!(!outcomes.answered.contains(&(other, first)));
    assert!(!outcomes.answered.contains(&(item, second)));
    observation.placement_receipts.push((
        item,
        LinkReceiptOrigin::Lane,
        kithara::play::Settled::Rejected {
            seq: second,
            reason: Rejection::Stale,
        },
    ));
    observation.placement_receipts.push((
        other,
        LinkReceiptOrigin::Lane,
        kithara::play::Settled::Applied {
            seq: first,
            at: SessionFrame::new(0),
        },
    ));
    outcomes.observe(&observation);
    outcomes.observe(&observation);
    assert!(outcomes.answered.contains(&(item, second)));
    assert!(outcomes.answered.contains(&(other, first)));
    assert_eq!(outcomes.answered.len(), 3);
    assert_eq!(outcomes.recorded, observation.placement_receipts.len());
}

struct SettledQuery {
    snapshot: Vec<(LinkedSnapshot<TrackSnapshot>, SlotSnapshot)>,
    settled: bool,
}

enum MusicStep {
    Done,
    DeliverGrids,
    SettleSnapshot,
    SettleCopied {
        prev_snapshot: Vec<(LinkedSnapshot<TrackSnapshot>, SlotSnapshot)>,
        prev_grid: BeatGridSnapshot,
        prev_now: SessionFrame,
    },
}

struct OwnerMusicState {
    kind: MusicCase,
    forward_oracle: bool,
    voices: Vec<Voice>,
    deck: LinkedQueueHandle<TestPools>,
    master: TapProbe,
    output_wav: Option<AudioArtifactTap>,
    master_wav: Option<AudioArtifactTap>,
    data: CapturedMusic,
    grids: Vec<(SessionFrame, BeatGridSnapshot)>,
    lane_outcomes: LaneOutcomes,
    max_frames: u64,
    starts_seen: usize,
    law_time: Duration,
    render_time: Duration,
    wall: Instant,
    reported: Instant,
    postroll: Option<i64>,
    next_beat: Option<i64>,
    grid: BeatGridSnapshot,
    snapshot: Option<Vec<(LinkedSnapshot<TrackSnapshot>, SlotSnapshot)>>,
}

impl OwnerMusicState {
    fn advance_real(
        &mut self,
        snapshot: &[(LinkedSnapshot<TrackSnapshot>, SlotSnapshot)],
        now: SessionFrame,
    ) -> bool {
        let (start, count, faded) = self.deck.observe(|o| {
            let capture = o.capture.as_ref().expect("native capture");
            assert!(
                capture.ended.is_empty(),
                "real tracks do not end inside the bounded take"
            );
            (
                capture.starts.last().copied(),
                capture.starts.len(),
                capture.faded.len(),
            )
        });
        let Some((item, _, started, _)) = start else {
            return false;
        };
        assert!(count <= 5, "only the five declared real sources may start");
        if count < 5 && self.data.next_requests.len() == count {
            return false;
        }
        let beat = (host_beat(&self.grid, frame(started)) / 4.0).ceil() * 4.0 + 32.0;
        let due = beat_frame(&self.grid, beat);
        if frame(now) < due {
            return false;
        }
        assert_eq!(
            frame(now),
            due,
            "eight Host bars end on the observed bar boundary"
        );
        assert!(
            snapshot
                .iter()
                .any(|(track, slot)| track.track.item == item && slot.state == SlotState::Playing),
            "the current real source is actually Playing at the capture or Next boundary"
        );
        assert_eq!(
            faded,
            count - 1,
            "the preceding outgoing fade completes before another Next"
        );
        assert_eq!(
            self.data.next_requests.len(),
            count - 1,
            "one public Next per completed handover"
        );
        if count == 5 {
            assert_eq!(
                item, self.voices[4].item,
                "the fifth real source owns the bounded end"
            );
            self.data.bounded_end = Some((item, now));
            return true;
        }
        assert_eq!(
            item,
            self.voices[count - 1].item,
            "Next belongs to the outgoing item"
        );
        self.deck
            .control()
            .next(Transition::Crossfade)
            .expect("the public Next crossfade is accepted");
        self.data.next_requests.push((item, now));
        false
    }

    fn check_step_liveness(&self, position: u64, now: SessionFrame) -> (usize, bool) {
        let check_loads = self.data.answered.len() < self.voices.len();
        let (starts, first_start, faults_empty, needs_grid) = self.deck.observe(|o| {
            let capture = o.capture.as_ref().expect("capture");
            let needs_grid = check_loads
                && o.loads.iter().any(|(item, seq)| {
                    o.dispatcher.contains(&(*seq, LinkVerdict::Applied))
                        && !self.data.answered.contains(&(*item, *seq))
                });
            (
                capture.starts.len(),
                capture.starts.first().map(|(_, _, at, _)| *at),
                capture.faults.is_empty(),
                needs_grid,
            )
        });
        let origin = first_start.map_or(0, |at| {
            u64::try_from(frame(at)).expect("native Start is nonnegative")
        });
        let elapsed = position
            .checked_sub(origin)
            .expect("native Start precedes the current Host frame");
        assert!(
            elapsed <= self.max_frames,
            "the fixed Queue scenario must finish within its declared frame bound"
        );
        if !faults_empty {
            self.deck.observe(|o| {
                let capture = o.capture.as_ref().expect("typed capture");
                panic!(
                    "first native playback fault at {now:?}; faults={:?}; consumed={:?}; \
                     tracks={:?}; starts={:?}; segments={:?}; fades={:?}; \
                     consumed_tail={:?}; speeds={:?}; receipts={:?}; deck_events={:?}",
                    capture.faults,
                    o.consumed,
                    o.tracks,
                    capture.starts,
                    capture.segments,
                    capture.fades,
                    capture.consumed.iter().rev().take(8).collect::<Vec<_>>(),
                    o.speeds,
                    o.settled,
                    o.timeline
                        .iter()
                        .filter(|event| event["event"] == "deck event")
                        .collect::<Vec<_>>(),
                );
            });
        }
        (starts, needs_grid)
    }

    fn push_rendered_block(&mut self, frames: usize, output_start: usize, pcm_start: usize) {
        let drained = self.master.drain_into(&mut self.data.pcm);
        assert_eq!(self.master.drops(), 0, "Master tap retains every sample");
        assert_eq!(drained, frames * 2, "actual Master frame count");
        let output_slice = &self.data.output[output_start..];
        let pcm_slice = &self.data.pcm[pcm_start..];
        assert_eq!(
            output_slice.len(),
            pcm_slice.len(),
            "actual Output frame count"
        );
        self.data.output_delta = output_slice
            .iter()
            .zip(pcm_slice)
            .map(|(a, b)| (a - b).abs())
            .fold(self.data.output_delta, f32::max);
        if let Some(tap) = self.output_wav.as_mut() {
            tap.push(output_slice);
        }
        if let Some(tap) = self.master_wav.as_mut() {
            tap.push(pcm_slice);
        }
    }

    fn query_settled(&mut self, now: SessionFrame, remaining: Duration) -> SettledQuery {
        let mut on_owner = std::mem::take(&mut self.lane_outcomes);
        let reply = self.deck.queue_snapshot_with(move |o, snapshot| {
            let settled = on_owner.settled(o, now);
            if settled {
                assert!(
                    cue_preparations_settled(o),
                    "adopted cue preparation must settle before offline PCM advances: cues={:?}; ready={:?}",
                    o.cues,
                    o.ready_cues,
                );
            }
            (on_owner, snapshot, settled)
        });
        let (updated, snapshot, settled) = match reply.recv_timeout(Instant::now() + remaining) {
            Ok(answer) => answer,
            Err(RecvTimeoutError::Timeout) => {
                panic!("offline Queue snapshot query timed out at {now:?}");
            }
            Err(RecvTimeoutError::Disconnected) => {
                panic!("offline Queue snapshot query dropped before answering at {now:?}");
            }
        };
        self.lane_outcomes = updated;
        SettledQuery { snapshot, settled }
    }

    fn retarget_overlap(
        &mut self,
        consumed: &[(TrackId, SlotSnapshot)],
        now: SessionFrame,
        host: &mut kithara::host::Host<
            TestPools,
            kithara_integration_tests::offline::host::RenderClock<LinkedOwner<TestPools>>,
        >,
    ) {
        if self.data.retarget.is_none()
            && self
                .deck
                .observe(|o| o.capture.as_ref().expect("capture").starts.len() == 3)
        {
            let overlap: Vec<_> = consumed
                .iter()
                .filter(|(_, slot)| {
                    slot.state == SlotState::Playing && slot.gain > 0.0 && slot.gain < 1.0
                })
                .map(|(item, _)| *item)
                .collect();
            if overlap.len() == 2 {
                let actual_pair = [self.voices[1].item, self.voices[2].item];
                assert!(
                    actual_pair.iter().all(|item| overlap.contains(item)),
                    "second overlap contains its actual outgoing and incoming sources"
                );
                host.set_tempo(Tempo::new(120.0).expect("Host retarget"))
                    .expect("one Host retarget during the actual second overlap");
                self.data.retarget = Some((now, actual_pair));
                tracing::info!(target: "kithara_test::sync::queue321", phase = "host_retarget_request",
                    frame = frame(now), items = ?actual_pair);
                if let Some(tap) = self.output_wav.as_mut() {
                    tap.mark("Host tempo request 100 to 120 inside actual second overlap");
                }
            }
        }
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    fn run_startup(
        &mut self,
        owner: &mut OfflineHostRender<'_, TestPools, LinkedOwner<TestPools>>,
        startup_frames: usize,
    ) {
        for offset in (0..startup_frames).step_by(BLOCK - 1) {
            let frames = (startup_frames - offset).min(BLOCK - 1);
            hang_tick!(format!(
                "queue321: startup Host frame {}, remaining {}",
                owner.position(),
                startup_frames - offset
            ));
            let output_start = self.data.output.len();
            let pcm_start = self.data.pcm.len();
            owner.render_into(frames, &mut self.data.output);
            self.push_rendered_block(frames, output_start, pcm_start);
            hang_reset!();
        }
        if startup_frames > 0 {
            self.deck
                .control()
                .tick()
                .expect("normal app Queue tick after startup silence");
        }
    }

    fn scenario_done(
        &mut self,
        snapshot: &[(LinkedSnapshot<TrackSnapshot>, SlotSnapshot)],
        position: u64,
        now: SessionFrame,
    ) -> bool {
        match self.kind {
            MusicCase::Natural => {
                let final_end = self.deck.observe(|o| {
                    o.capture
                        .as_ref()
                        .expect("capture")
                        .ended
                        .iter()
                        .find(|(item, ..)| *item == self.voices[4].item)
                        .map(|(_, _, at)| *at)
                });
                if let Some(at) = final_end {
                    let required = *self
                        .postroll
                        .get_or_insert_with(|| frame(at) + BLOCK as i64);
                    if i64::try_from(position).expect("Host frame") >= required {
                        return true;
                    }
                }
                false
            }
            MusicCase::RealNext | MusicCase::PhaseNext => self.advance_real(snapshot, now),
        }
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    fn step_loop(
        &mut self,
        owner: &mut OfflineHostRender<'_, TestPools, LinkedOwner<TestPools>>,
    ) -> MusicStep {
        loop {
            let position = owner.position();
            let now = SessionFrame::new(i64::try_from(position).expect("Host frame"));
            hang_tick!(format!(
                "queue321: real Host frame {position}, starts {}, grids {}",
                self.starts_seen,
                self.data.answered.len()
            ));
            let (starts, needs_grid) = self.check_step_liveness(position, now);
            if needs_grid {
                self.snapshot = None;
                return MusicStep::DeliverGrids;
            }
            let snapshot = if let Some(snapshot) = self.snapshot.take() {
                snapshot
            } else {
                let query = self.query_settled(now, __hang_detector.remaining());
                if !query.settled {
                    return MusicStep::SettleSnapshot;
                }
                query.snapshot
            };
            self.grids.push((now, self.grid.clone()));
            if let Some(current) = self.deck.current()
                && self.data.selected_items.last() != Some(&current.id)
            {
                self.data.selected_items.push(current.id);
            }
            let consumed: Vec<_> = snapshot
                .iter()
                .map(|(track, slot)| (track.track.item, *slot))
                .collect();
            let law_started = WallInstant::now();
            let cur_grid = self.grid.clone();
            inspect_bindings_for(
                &self.deck,
                &mut self.voices,
                self.forward_oracle,
                BindingCheck {
                    snapshot: &snapshot,
                    grid: &cur_grid,
                    point: (now, self.next_beat == Some(frame(now))),
                    copied: None,
                },
                &mut self.data,
            );
            self.law_time += law_started.elapsed();
            self.retarget_overlap(&consumed, now, owner.host());
            if starts != self.starts_seen || self.reported.elapsed() >= Duration::from_secs(1) {
                self.trace_runtime(position);
                self.starts_seen = starts;
                self.reported = Instant::now();
            }
            if self.scenario_done(&snapshot, position, now) {
                return MusicStep::Done;
            }
            let (frames, boundary) = pull_frames(&consumed, &self.grid, now);
            let output_start = self.data.output.len();
            let pcm_start = self.data.pcm.len();
            let render_started = WallInstant::now();
            owner.render_into(frames, &mut self.data.output);
            self.deck.control().tick().expect("normal app Queue tick");
            let next_grid = owner.host().snapshot();
            self.render_time += render_started.elapsed();
            self.push_rendered_block(frames, output_start, pcm_start);
            let needs_copied = self.next_beat == Some(frame(now))
                && snapshot.iter().any(|(_, slot)| {
                    slot.state == SlotState::Playing
                        && slot.mark.zip(slot.source).is_some_and(|(mark, info)| {
                            mark.lane.frame > 0 && mark.lane.frame == info.lane_frame
                        })
                });
            let next_now = SessionFrame::new(i64::try_from(owner.position()).expect("Host frame"));
            let next_query = self.query_settled(next_now, __hang_detector.remaining());
            let prev_grid = std::mem::replace(&mut self.grid, next_grid);
            self.next_beat = Some(boundary);
            if next_query.settled {
                if needs_copied {
                    let law_started = WallInstant::now();
                    inspect_bindings_for(
                        &self.deck,
                        &mut self.voices,
                        self.forward_oracle,
                        BindingCheck {
                            snapshot: &snapshot,
                            grid: &prev_grid,
                            point: (now, true),
                            copied: Some(&next_query.snapshot),
                        },
                        &mut self.data,
                    );
                    self.law_time += law_started.elapsed();
                }
                self.snapshot = Some(next_query.snapshot);
            } else if needs_copied {
                return MusicStep::SettleCopied {
                    prev_snapshot: snapshot,
                    prev_grid,
                    prev_now: now,
                };
            }
            hang_reset!();
        }
    }

    fn trace_runtime(&self, position: u64) {
        trace_runtime_summary(
            &self.deck,
            position,
            self.wall.elapsed().as_secs_f64(),
            &self.data,
            self.grids.len(),
            self.law_time.as_micros(),
            self.render_time.as_micros(),
        );
    }
}

#[derive(Clone, Copy)]
struct BindingCheck<'a> {
    snapshot: &'a [(LinkedSnapshot<TrackSnapshot>, SlotSnapshot)],
    grid: &'a BeatGridSnapshot,
    point: (SessionFrame, bool),
    copied: Option<&'a [(LinkedSnapshot<TrackSnapshot>, SlotSnapshot)]>,
}

async fn deliver_grids_for(
    host: &OfflineHostHarness<TestPools, LinkedOwner<TestPools>>,
    deck: &LinkedQueueHandle<TestPools>,
    voices: &[Voice],
    data: &mut CapturedMusic,
) {
    let target = deck.id();
    let loads = deck.observe(|observation| {
        observation
            .loads
            .iter()
            .copied()
            .filter(|(_, seq)| {
                observation
                    .dispatcher
                    .contains(&(*seq, LinkVerdict::Applied))
            })
            .collect::<Vec<_>>()
    });
    for (item, load) in loads {
        if data.answered.contains(&(item, load)) {
            continue;
        }
        let model = voices
            .iter()
            .find(|voice| voice.item == item)
            .expect("one of five sources")
            .declared
            .model()
            .clone();
        host.send(LinkedHostCommand::Grid {
            deck: target,
            answer: GridAnswer {
                item,
                model: Ok(model),
            },
        })
        .await
        .expect("item scoped grid");
        data.answered.push((item, load));
    }
}

fn trace_runtime_summary(
    deck: &LinkedQueueHandle<TestPools>,
    position: u64,
    wall_s: f64,
    data: &CapturedMusic,
    grids: usize,
    law_us: u128,
    render_us: u128,
) {
    let current = deck
        .current()
        .map(|track| (u64::from(track.id), format!("{:?}", track.status)));
    deck.observe(|o| {
        let capture = o.capture.as_ref().expect("capture");
        let tracks: Vec<_> = o
            .tracks
            .iter()
            .map(|track| {
                (
                    u64::from(track.track.item),
                    track.track.slot,
                    format!("{:?}", track.track.status),
                    format!("{:?}", track.sync),
                )
            })
            .collect();
        let loaded = o
            .dispatcher
            .iter()
            .filter(|(_, verdict)| *verdict == LinkVerdict::Applied)
            .count();
        tracing::info!(target: "kithara_test::sync::queue321", phase = "progress",
            wall_s, frame = position, loads = ?o.loads, loaded,
            answered = data.answered.len(), current = ?current, tracks = ?tracks,
            native_starts = ?capture.starts, faded = ?capture.faded, ended = ?capture.ended,
            consumed_points = capture.consumed.len(), grids, law_checks = data.checks.len(),
            law_us, render_us);
    });
}

fn panic_voice_binding_failure(
    deck: &LinkedQueueHandle<TestPools>,
    item: TrackId,
    error: &str,
    now: SessionFrame,
    first: SlotSnapshot,
    slot: SlotSnapshot,
    linked: &LinkedSnapshot<TrackSnapshot>,
) -> ! {
    deck.observe(|o| {
        let capture = o.capture.as_ref().expect("typed capture");
        panic!(
            "item {item:?}: {error}; now={now:?}; first={first:?}; \
             consumed={slot:?}; linked={linked:?}; faults={:?}; \
             starts={:?}; segments={:?}; consumed_tail={:?}; \
             speeds={:?}; cues={:?}; receipts={:?}; inputs={:?}; deck_events={:?}",
            capture.faults,
            capture.starts,
            capture.segments,
            capture.consumed.iter().rev().take(8).collect::<Vec<_>>(),
            o.speeds,
            o.cue_curves,
            o.settled,
            o.owner_inputs,
            o.timeline
                .iter()
                .filter(|event| event["event"] == "deck event")
                .collect::<Vec<_>>(),
        );
    })
}

fn inspect_bindings_for(
    deck: &LinkedQueueHandle<TestPools>,
    voices: &mut [Voice],
    forward_oracle: bool,
    check: BindingCheck<'_>,
    data: &mut CapturedMusic,
) {
    let BindingCheck {
        snapshot,
        grid,
        point: (now, at_beat),
        copied,
    } = check;
    let sample_rate = NonZeroU32::new(RATE).expect("source rate");
    for voice in voices {
        let Some((linked, slot)) = snapshot.iter().find(|(track, slot)| {
            track.track.item == voice.item
                && slot.state == SlotState::Playing
                && slot.mark.zip(slot.source).is_some_and(|(mark, info)| {
                    if copied.is_some() {
                        at_beat && mark.lane.frame > 0 && mark.lane.frame == info.lane_frame
                    } else {
                        mark.lane.frame > info.lane_frame
                    }
                })
        }) else {
            continue;
        };
        let mark = slot.mark.expect("Playing mark");
        let first = if let Some(copied) = copied {
            assert_eq!(
                mark.session, now,
                "the copied boundary is the exact Host beat"
            );
            let seat = linked.track.slot.expect("the real Playing slot");
            let after = copied
                .iter()
                .find(|(track, _)| track.track.item == voice.item && track.track.slot == Some(seat))
                .expect("the copied beat retains its actual item and slot");
            data.boundary_copies.push(BoundaryCopy {
                item: voice.item,
                seat,
                before: *slot,
                after: after.clone(),
            });
            *voice
                .first
                .get(&mark.lane.segment)
                .expect("a copied boundary retains the original consumed segment anchor")
        } else {
            *voice.first.entry(mark.lane.segment).or_insert(*slot)
        };
        let inspect = at_beat
            || deck.observe(|o| {
                let capture = o.capture.as_ref().expect("typed capture");
                capture.starts.len() >= 2
                    && snapshot
                        .iter()
                        .filter(|(_, other)| {
                            other.state == SlotState::Playing
                                && other.gain > 0.0
                                && other.gain < 1.0
                        })
                        .count()
                        == 2
            });
        if !inspect {
            continue;
        }
        let result = deck.observe(|o| {
            if forward_oracle {
                super::binding::queue_observation(
                    &mut voice.declared,
                    grid,
                    o,
                    linked,
                    first,
                    *slot,
                )
            } else {
                super::binding::executed_law(&mut voice.declared, grid, o, linked, first, *slot)
            }
        });
        let (speed, failures, mut evidence, reference) = result.unwrap_or_else(|error| {
            panic_voice_binding_failure(deck, voice.item, &error, now, first, *slot, linked);
        });
        if copied.is_some() {
            evidence["copied_boundary"] = serde_json::json!({
                "item": u64::from(voice.item), "frame": frame(now),
                "actual_copied_domain": [frame(now), frame(now) + 1],
                "published_source": format!("{:?}", slot.source),
                "exact_source_coordinates": [0, 1],
            });
        }
        evidence["item"] = serde_json::json!(u64::from(voice.item));
        evidence["frame"] = serde_json::json!(frame(mark.session));
        let mut valid = failures.is_empty();
        evidence["law_failures"] = serde_json::json!(failures);
        data.failures.extend(
            failures
                .into_iter()
                .map(|failure| format!("item {:?} at {now:?}: {failure}", voice.item)),
        );
        if evidence["supplemental_source_support"] == "supported"
            && !matches!(linked.sync, kithara::link::SyncStatus::Correcting { .. })
        {
            let binding = super::binding::check(
                voice.declared.model(),
                sample_rate,
                grid,
                *slot,
                speed.as_(),
                4,
                reference,
            )
            .unwrap_or_else(|error| panic!("item {:?}: {error}", voice.item));
            let failures = binding.failures();
            valid &= failures.is_empty();
            evidence["binding"] = binding.evidence();
            evidence["binding_failures"] = serde_json::json!(failures);
            data.failures.extend(
                failures
                    .into_iter()
                    .map(|failure| format!("item {:?} at {now:?}: {failure}", voice.item)),
            );
            if valid {
                voice.bound = Some((*slot, grid.clone(), speed.as_()));
            }
        }
        evidence["passed"] = serde_json::json!(valid);
        if valid && at_beat {
            data.primary_beats.push((frame(now), voice.item));
        }
        data.checks.push(evidence);
        if valid {
            voice.checks += 1;
        }
    }
}

struct QueueMusic {
    kind: MusicCase,
    forward_oracle: bool,
    voices: Vec<Voice>,
    deck: LinkedQueueHandle<TestPools>,
    master_wav: Option<AudioArtifactTap>,
    output_wav: Option<AudioArtifactTap>,
    master: Option<TapProbe>,
    host: OfflineHostHarness<TestPools, LinkedOwner<TestPools>>,
    mixer: DeckMixerConfig,
    metronome: MetronomeConfig,
    _worker: PlayWorker<TestPools>,
}

struct BoundaryCopy {
    item: TrackId,
    seat: Slot,
    before: SlotSnapshot,
    after: (LinkedSnapshot<TrackSnapshot>, SlotSnapshot),
}

#[derive(Default)]
struct CapturedMusic {
    failures: Vec<String>,
    answered: Vec<(TrackId, Seq)>,
    pcm: Vec<f32>,
    output: Vec<f32>,
    next_requests: Vec<(TrackId, SessionFrame)>,
    bounded_end: Option<(TrackId, SessionFrame)>,
    retarget: Option<(SessionFrame, [TrackId; 2])>,
    checks: Vec<serde_json::Value>,
    selected_items: Vec<TrackId>,
    primary_beats: Vec<(i64, TrackId)>,
    boundary_copies: Vec<BoundaryCopy>,
    output_delta: f32,
    supplied_grid_shift_rejected: bool,
}

fn cue_preparations_settled(observation: &LinkObservation) -> bool {
    observation
        .cue_curves
        .iter()
        .filter(|cue| {
            cue.before.attached
                && cue.native.is_none()
                && observation
                    .ready_cues
                    .iter()
                    .any(|(item, seq)| *item == cue.item && seq.get() < cue.seq.get())
        })
        .all(|cue| {
            if observation.ready_cues.contains(&(cue.item, cue.seq))
                || observation
                    .placement_receipts
                    .iter()
                    .any(|(owner, origin, receipt)| {
                        *owner == cue.item
                            && *origin == LinkReceiptOrigin::Lane
                            && matches!(receipt,
                                kithara::play::Settled::Rejected { seq, .. }
                                if *seq == cue.seq)
                    })
            {
                return true;
            }
            let bases = usdt_trace::events_of("lane_source_ready");
            let previous = bases
                .iter()
                .rev()
                .find(|event| {
                    event.field("item") == Some(u64::from(cue.item))
                        && event
                            .field("lane_seq")
                            .is_some_and(|seq| seq < cue.seq.get())
                })
                .and_then(|event| event.field("segment"))
                .expect("an acknowledged cue retains its actual Lane source basis");
            let adopted = observation
                .capture
                .as_ref()
                .expect("native capture")
                .segments
                .iter()
                .rev()
                .find(|(item, ..)| *item == cue.item)
                .map(|(_, _, _, segment, _)| *segment);
            // The consumer must retire the old FIFO before its producer can finish preparing.
            adopted.is_none_or(|segment| segment <= previous)
        })
}

#[kithara::test(native, serial)]
fn a_pending_cue_allows_the_consumer_turn_that_releases_its_producer() {
    use kithara::signal::FrameCount;
    use kithara_integration_tests::offline::linked::LinkCue;

    let _trace = usdt_trace::scope();
    let item = TrackId::allocate();
    let other = TrackId::allocate();
    let (posts, _mailbox) = mailbox::<(), ()>();
    let initial = posts.post(()).expect("initial cue").seq();
    let replacement = posts.post(()).expect("replacement cue").seq();
    let old_segment = SegmentId::FIRST;
    let new_segment = old_segment.next();
    tracing::event!(target: "kithara_play_probe", tracing::Level::TRACE,
        probe = "lane_source_ready", item = u64::from(item),
        lane_seq = initial.get(), segment = old_segment.get());
    let before = TrackSnapshot {
        sync: None,
        consumed_epoch: None,
        segment: old_segment,
        controls: WarpControls::default(),
        output: kithara::play::SlotOutputSnapshot::default(),
        item,
        slot: Some(Slot::new(0)),
        status: kithara::play::TrackStatus::Loaded,
        speed: 1.0,
        position: Duration::ZERO,
        cached: Duration::ZERO,
        duration: Some(Duration::from_secs(12)),
        abr: None,
        metadata: kithara::decode::TrackMetadata::default(),
        mark: None,
        engine_latency: FrameCount::new(0),
        ring_depth: FrameCount::new(5631),
        lane_room: 128,
        pending_lane: false,
        pending_playing: None,
        attached: true,
        declick: FrameCount::new(240),
    };
    let mut observation = LinkObservation {
        capture: Some(LinkCapture::default()),
        cues: vec![(item, initial), (item, replacement)],
        cue_curves: vec![LinkCue {
            item,
            seq: replacement,
            position: Duration::ZERO,
            curve: kithara::sync::SpeedCurve::Constant(1.2),
            before,
            consumed: None,
            host_input: None,
            native: None,
            segment: None,
        }],
        ready_cues: vec![(item, initial)],
        ..LinkObservation::default()
    };
    let adoption = |owner, segment: SegmentId| {
        (
            owner,
            Slot::new(0),
            SessionFrame::new(0),
            segment.get(),
            replacement.get(),
        )
    };
    observation
        .capture
        .as_mut()
        .expect("native capture")
        .segments
        .push(adoption(item, old_segment));
    assert!(
        cue_preparations_settled(&observation),
        "the full old FIFO needs its consumer's native turn before its producer can become ready"
    );
    observation
        .capture
        .as_mut()
        .expect("native capture")
        .segments
        .push(adoption(other, new_segment));
    assert!(
        cue_preparations_settled(&observation),
        "another item's adoption does not move this cue's native phase"
    );
    observation
        .capture
        .as_mut()
        .expect("native capture")
        .segments
        .push(adoption(item, new_segment));
    assert!(
        !cue_preparations_settled(&observation),
        "after native adoption this cue must acknowledge its prepared PCM"
    );
    observation.ready_cues.push((other, replacement));
    assert!(
        !cue_preparations_settled(&observation),
        "another item's receipt cannot settle this cue"
    );
    observation.ready_cues.push((item, replacement));
    assert!(cue_preparations_settled(&observation));
}

impl QueueMusic {
    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    async fn new(
        kind: MusicCase,
        track: TrackSettings,
        backend: kithara::stretch::StretchKind,
    ) -> Self {
        let forward_oracle = !track.controls().pitch().keylock();
        let sample_rate = NonZeroU32::new(RATE).expect("source rate");
        let pools = pools();
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools.clone()).build());
        let initial = Tempo::new(100.0).expect("initial Host tempo");
        let metronome = MetronomeConfig::builder().level(0.25).duck(0.25).build();
        let settings = HostSettings::builder()
            .sample_rate(sample_rate)
            .tempo(initial)
            .metronome(metronome)
            .build();
        let trajectory = settings.trajectory();
        let config = HostConfig::offline(pools)
            .max_block_frames(
                NonZeroU32::new(BLOCK.try_into().expect("block frames fit u32")).expect("block"),
            )
            .settings(settings)
            .build();
        let host: OfflineHostHarness<TestPools, LinkedOwner<TestPools>> =
            OfflineHostHarness::layered(config, None, |core| {
                LinkedHost::new(LinkedHostConfig::builder().inner(core).build())
            })
            .await
            .expect("real offline Host");
        host.with(|host| host.metronome().set_enabled(true))
            .await
            .expect("Host metronome");
        let master = host
            .attach_tap(Tap::Master, BLOCK * 2 * 4)
            .await
            .expect("actual Master tap");
        let label = artifact_label();
        let output_wav =
            AudioArtifactTap::from_env(&format!("{label}-{}-output", kind.label()), RATE, 2)
                .expect("Output WAV export");
        let master_wav =
            AudioArtifactTap::from_env(&format!("{label}-{}-master", kind.label()), RATE, 2)
                .expect("Master WAV export");
        let mixer = DeckMixerConfig::builder()
            .eq_bands(0)
            .sample_rate(sample_rate)
            .slots(NonZeroUsize::new(2).expect("two actual reusable mixer slots"))
            .mix(
                DeckMixSettings::builder()
                    .crossfader(
                        kithara::play::CrossfaderGain::checked(CONTROL_GAIN)
                            .expect("the control gain is a crossfader gain"),
                    )
                    .build(),
            )
            .build();
        let crossfade = kind.crossfade();
        if kind == MusicCase::Natural {
            assert_eq!(crossfade.duration, Seconds(1.0), "original #321 crossfade");
        }
        let observation = Arc::new(Mutex::new(LinkObservation {
            capture: Some(LinkCapture::default()),
            ..LinkObservation::default()
        }));
        let warp = kithara::warp::WarpConfig::builder()
            .backend(backend)
            .render_quantum_frames(NonZeroUsize::new(BLOCK).expect("one observed Warp quantum"))
            .build();
        assert!(
            warp.source_block_frames().get() == SOURCE_BLOCK,
            "UNSUPPORTED_ORACLE_WITNESS: capture requires the fixed Warp geometry"
        );
        let queue = Queue::new(
            QueueConfig::with_factory(LinkedFactory::new(
                LinkedConfig::builder()
                    .inner(ObservedFactory::new(observation.clone()))
                    .trajectory(trajectory)
                    .build(),
            ))
            .mixer(mixer)
            .settings(QueueSettings::builder().crossfade(crossfade).build())
            .track(track)
            .should_autoplay(false)
            .prep(
                ResourcePrep::builder()
                    .worker(worker.clone())
                    .block_on_underrun(true)
                    .warp(warp)
                    .build(),
            )
            .store(memory_asset_store())
            .build(),
        );
        let deck = host
            .insert_linked(queue, observation)
            .await
            .expect("one ordinary Linked Queue");
        Self {
            kind,
            forward_oracle,
            host,
            deck,
            master: Some(master),
            mixer,
            metronome,
            voices: Vec::new(),
            output_wav,
            master_wav,
            _worker: worker,
        }
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    async fn append_sources(&mut self, tracks: &[(&str, Start)]) {
        assert!(
            tracks
                .iter()
                .map(|(name, _)| *name)
                .eq(self.kind.sources().iter().copied()),
            "every track has an explicit entry offset in queue order"
        );
        let target = self.deck.id();
        self.host
            .send(LinkedHostCommand::Sync {
                deck: target,
                on: true,
            })
            .await
            .expect("SYNC through the actual Host owner");
        let provider = self.kind.provider();
        for (index, (name, start)) in tracks.iter().enumerate() {
            hang_tick!(format!("queue321: append real source {index}: {name}"));
            let path_started = WallInstant::now();
            let asset =
                kithara_test_fixtures::assets::by_name(name).expect("existing musical fixture");
            let path = asset.path().expect("musical fixture materialized on disk");
            let path_secs = path_started.elapsed().as_secs_f64();
            let grid_started = WallInstant::now();
            let model = provider.beat_grid(index);
            let entry = Position::from_secs_f64(start.seconds(Some(&model)));
            let pinned_cue = match *name {
                "library_flac_48k_zvuk_176114086" => Some((64, 29.664094936)),
                "library_flac_48k_zvuk_113675858" if self.forward_oracle => {
                    Some((128, 58.197023491))
                }
                "library_flac_48k_zvuk_113675858" => Some((96, 43.651798117)),
                "library_flac_48k_zvuk_122881119" => Some((66, 32.153950926)),
                _ => None,
            };
            if let Some((ordinal, seconds)) = pinned_cue {
                let beat = model
                    .as_raw()
                    .beats
                    .iter()
                    .find(|beat| beat.ordinal == ordinal)
                    .expect("the supplied fixture grid contains the requested cue beat");
                assert_eq!(beat.at, seconds, "the supplied fixture cue stays fixed");
                if !self.forward_oracle {
                    assert_eq!(
                        *start,
                        Start::Beat(ordinal),
                        "keylock uses the requested cue beat"
                    );
                    assert_eq!(
                        entry,
                        Position::from_secs_f64(seconds),
                        "keylock uses the requested entry offset"
                    );
                }
            }
            if self.kind == MusicCase::Natural {
                assert!(
                    model.as_raw().meter.is_some(),
                    "fixed musical fixtures declare their meter"
                );
            }
            let config = ResourceConfig::for_src(
                ResourceSrc::parse(path.to_str().expect("source path")).expect("fixture source"),
            )
            .store(memory_asset_store())
            .discriminator(format!("queue321-{index}"))
            .build();
            let (decoded, observer) = DecodedRecorder::open();
            let control = self.deck.control().clone();
            let grid_secs = grid_started.elapsed().as_secs_f64();
            let owner_started = WallInstant::now();
            let item = self
                .host
                .run(move || {
                    let item = control.append_at(TrackSource::Config(Box::new(config)), entry)?;
                    control.attach_observer(item, observer);
                    Ok::<_, kithara::queue::QueueError>(item)
                })
                .await
                .expect("append to the same public QueueControl");
            tracing::info!(target: "kithara_test::sync::queue321", phase = "append_prepared",
                index, source = name, path_secs, grid_secs,
                owner_secs = owner_started.elapsed().as_secs_f64());
            let voice = Voice {
                item,
                entry,
                declared: super::binding::DeclaredSource::new(model),
                decoded,
                asset,
                kind: self.kind,
                first: BTreeMap::new(),
                bound: None,
                checks: 0,
            };
            if !self.forward_oracle
                && let Some((_, seconds)) = pinned_cue
            {
                assert_eq!(
                    entry_boundary(&voice),
                    Duration::from_secs_f64(seconds),
                    "the selected keylock boundary stays at the requested fixture cue"
                );
            }
            self.voices.push(voice);
            hang_reset!();
        }
    }

    fn record_acceptance(
        &mut self,
        data: &CapturedMusic,
        capture: &LinkCapture,
        interval_count: usize,
        required_beats: usize,
        opens: usize,
    ) -> serde_json::Value {
        let (issued, _) = data.retarget.expect("actual Host retarget");
        let events = usdt_trace::events();
        let consumed_slices = events
            .iter()
            .filter(|event| event.target == "kithara_render_probe" && event.probe == "pcm_consumed")
            .count();
        let geometry_events = events
            .iter()
            .filter(|event| {
                event.target == "kithara_render_probe" && event.probe == "pcm_consumed_geometry"
            })
            .count();
        let mut negative_controls = vec![
            "omit outgoing",
            "omit incoming",
            "one-frame source cue",
            "supplied grid shift",
        ];
        if self.forward_oracle {
            negative_controls.push("one-frame source cue forward law");
        }
        let negative_count = negative_controls.len();
        let tap_drops = self.master.as_ref().expect("Master tap present").drops();
        let evidence = serde_json::json!({
            "scenario": self.kind.label(),
            "sources": self.kind.sources(), "items": self.voices.iter().map(|voice| u64::from(voice.item)).collect::<Vec<_>>(),
            "source_grids": self.voices.iter().map(|voice| serde_json::json!({"item": u64::from(voice.item), "model": voice.declared.model().as_raw()})).collect::<Vec<_>>(),
            "public_next_requests": data.next_requests.iter().map(|(item, at)| serde_json::json!({"outgoing_item": u64::from(*item), "request_frame": frame(*at)})).collect::<Vec<_>>(),
            "bounded_final_playing": data.bounded_end.map(|(item, at)| serde_json::json!({"item": u64::from(item), "capture_end": frame(at)})),
            "crossfade_settings": format!("{:?}", self.kind.crossfade()),
            "capture_claim": match self.kind { MusicCase::Natural => "automatic handovers and final natural Ended", MusicCase::RealNext | MusicCase::PhaseNext => "four public Next handovers; bounded fifth source still Playing" },
            "capture_origin_session_frame": 0, "frames": data.pcm.len() / 2, "channels": 2, "sample_rate": RATE,
            "start_receipts": format!("{:?}", capture.starts), "outgoing_fades": format!("{:?}", capture.fades),
            "native_segments": format!("{:?}", capture.segments), "faded": format!("{:?}", capture.faded), "ended": format!("{:?}", capture.ended),
            "host_retarget_request_frame": frame(issued), "source_open_count": opens,
            "typed_source_intervals": interval_count, "all_host_beat_voice_checks": required_beats, "exact_pcm": true,
            "negative_controls": negative_controls,
            "grid_law_checks": data.checks, "nonblocking_underruns": 0, "tap_drops": tap_drops,
            "consumed_capture": {
                "history_events": events.len(), "consumed_slices": consumed_slices,
                "geometry_events": geometry_events, "per_probe_capacity": kithara_test_utils::test::usdt::MAX_EVENTS,
            },
            "source_ready_basis": events.iter().filter(|event| event.probe == "lane_source_ready")
                .map(|event| event.fields().collect::<BTreeMap<_, _>>()).collect::<Vec<_>>(),
            "cadence": "on-demand offline callbacks; Host max/Warp quantum 512, max pull 511; stop at actual packet interior then final frame and published Host beat boundaries; not device deadline stress"
        });
        for tap in [&mut self.output_wav, &mut self.master_wav]
            .into_iter()
            .flatten()
        {
            tap.evidence("queue321", evidence.clone());
        }
        serde_json::json!({
            "sources": self.voices.len(), "crossfades": capture.faded.len(),
            "frames": data.pcm.len() / 2, "source_opens": opens, "intervals": interval_count,
            "pcm": "exact-f32", "negative_controls": negative_count
        })
    }

    async fn render_block(
        &mut self,
        frames: usize,
        data: &mut CapturedMusic,
    ) -> (Instant, BeatGridSnapshot) {
        let control = self.deck.control().clone();
        let (started, output, grid) = self
            .host
            .render_timed(frames, move |host| {
                control.tick().expect("normal app Queue tick");
                host.snapshot()
            })
            .await;
        let master = self.master.as_mut().expect("Master tap present");
        let block = master.drain();
        assert_eq!(master.drops(), 0, "Master tap retains every sample");
        assert_eq!(block.len(), frames * 2, "actual Master frame count");
        assert_eq!(output.len(), block.len(), "actual Output frame count");
        data.output_delta = output
            .iter()
            .zip(&block)
            .map(|(a, b)| (a - b).abs())
            .fold(data.output_delta, f32::max);
        if let Some(tap) = self.output_wav.as_mut() {
            tap.push(&output);
        }
        if let Some(tap) = self.master_wav.as_mut() {
            tap.push(&block);
        }
        data.output.extend(output);
        data.pcm.extend(block);
        (started, grid)
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    async fn run(&mut self, startup_frames: usize) -> CapturedMusic {
        let wall = Instant::now();
        let mut data = CapturedMusic::default();
        self.start_clock(&mut data).await;
        let expected_main = match self.kind {
            MusicCase::Natural => RATE as usize * 65,
            MusicCase::RealNext | MusicCase::PhaseNext => RATE as usize * 105,
        };
        let reserve_samples = (startup_frames + expected_main) * 2;
        data.output.reserve(reserve_samples);
        data.pcm.reserve(reserve_samples);

        let source_count: f64 = self.kind.sources().len().as_();
        let max_frames: u64 = match self.kind {
            MusicCase::Natural => (((source_count * 4.0)
                + self
                    .voices
                    .iter()
                    .map(|voice| 12.0 * voice.declared.model().as_raw().bpm / 100.0)
                    .sum::<f64>())
                * f64::from(RATE))
            .ceil()
            .as_(),
            MusicCase::RealNext | MusicCase::PhaseNext => u64::from(RATE) * 120,
        };

        let voices = std::mem::take(&mut self.voices);
        let master = self.master.take().expect("Master tap present for run");
        let output_wav = self.output_wav.take();
        let master_wav = self.master_wav.take();
        let initial_grid = self.host.session_grid().await;
        let mut state = OwnerMusicState {
            kind: self.kind,
            forward_oracle: self.forward_oracle,
            voices,
            deck: self.deck.clone(),
            master,
            output_wav,
            master_wav,
            data,
            grids: Vec::new(),
            lane_outcomes: LaneOutcomes::default(),
            max_frames,
            starts_seen: 0,
            law_time: Duration::ZERO,
            render_time: Duration::ZERO,
            wall,
            reported: wall,
            postroll: None,
            next_beat: None,
            grid: initial_grid,
            snapshot: None,
        };
        if startup_frames > 0 {
            let (returned, ()) = self
                .host
                .on_owner(move |mut owner| {
                    state.run_startup(&mut owner, startup_frames);
                    (state, ())
                })
                .await;
            state = returned;
        }
        hang_reset!();
        self.deck.observe(|o| {
            assert!(
                o.capture.as_ref().expect("capture").starts.is_empty(),
                "startup callbacks precede every source Start"
            );
        });
        let first = state.voices[0].item;
        let prepared_at = self.host.position();
        let control = self.deck.control().clone();
        let mut events = control.subscribe();
        kithara_integration_tests::waits::wait_for_loader_done_event(
            &mut events,
            &control,
            first,
            __hang_detector.remaining(),
        )
        .await
        .expect("the first Queue source loads before its finite music timeline");
        drop(events);
        assert_eq!(
            self.host.position(),
            prepared_at,
            "source preparation renders no audio frames"
        );
        hang_reset!();
        let status = control.track(first).map(|entry| entry.status);
        assert!(
            matches!(status, Some(TrackStatus::Loaded | TrackStatus::Consumed)),
            "the finite music clock starts after its first source loads: {first:?}: {status:?}",
        );
        let control = self.deck.control().clone();
        state.grid = self
            .host
            .with(move |host| {
                control.tick().expect("normal app Queue tick");
                host.snapshot()
            })
            .await;

        let mut playing = false;
        loop {
            let (returned, step) = self
                .host
                .on_owner(move |mut owner| {
                    let step = state.step_loop(&mut owner);
                    (state, step)
                })
                .await;
            state = returned;
            hang_reset!();
            match step {
                MusicStep::Done => break,
                MusicStep::DeliverGrids => {
                    deliver_grids_for(&self.host, &self.deck, &state.voices, &mut state.data).await;
                    if !playing
                        && state
                            .data
                            .answered
                            .iter()
                            .any(|(item, _)| *item == state.voices[0].item)
                    {
                        let control = self.deck.control().clone();
                        self.host.run(move || control.play()).await;
                        playing = true;
                    }
                }
                MusicStep::SettleSnapshot => {
                    state.snapshot = Some(self.settled_snapshot(&mut state.lane_outcomes).await);
                }
                MusicStep::SettleCopied {
                    prev_snapshot,
                    prev_grid,
                    prev_now,
                } => {
                    let copied = self.settled_snapshot(&mut state.lane_outcomes).await;
                    let law_started = WallInstant::now();
                    inspect_bindings_for(
                        &self.deck,
                        &mut state.voices,
                        self.forward_oracle,
                        BindingCheck {
                            snapshot: &prev_snapshot,
                            grid: &prev_grid,
                            point: (prev_now, true),
                            copied: Some(&copied),
                        },
                        &mut state.data,
                    );
                    state.law_time += law_started.elapsed();
                    state.snapshot = Some(copied);
                }
            }
        }

        let position = self.host.position();
        state.trace_runtime(position);
        let mut data = state.data;
        let grids = state.grids;
        self.voices = state.voices;
        self.master = Some(state.master);
        self.output_wav = state.output_wav;
        self.master_wav = state.master_wav;

        let history = self.deck.observe(|observation| {
            super::binding::published_host_history(
                observation,
                &grids,
                NonZeroU32::new(RATE).expect("Host history clock"),
                &mut data.failures,
            )
        });
        if let Err(error) = history {
            data.failures.push(error);
        }
        tracing::info!(target: "kithara_test::sync::queue321", phase = "render_complete",
            wall_s = wall.elapsed().as_secs_f64(), frame = position, frames = data.pcm.len() / 2);
        data
    }

    async fn settled_snapshot(
        &self,
        outcomes: &mut LaneOutcomes,
    ) -> Vec<(LinkedSnapshot<TrackSnapshot>, SlotSnapshot)> {
        let position = self.host.position();
        let now = SessionFrame::new(i64::try_from(position).expect("Host frame"));
        let mut on_owner = std::mem::take(outcomes);
        let (updated, mut snapshot, settled) = self
            .deck
            .read_snapshot_with(move |o, snapshot| {
                let settled = on_owner.settled(o, now);
                (on_owner, snapshot, settled)
            })
            .await;
        *outcomes = updated;
        if !settled {
            kithara_test_utils::wait_until(Duration::from_secs(5), "Queue Lane outcomes", || {
            let settled = self.deck.observe(|o| outcomes.settled(o, now));
            if !settled {
                drop(
                    self.deck
                        .control()
                        .post(kithara::queue::QueueCommand::Tick)
                        .expect("settlement Queue tick admitted"),
                );
            }
            settled
        })
        .await
        .unwrap_or_else(|error| {
            let state = self.deck.observe(|observation| {
                let speeds: Vec<_> = observation
                    .speeds
                    .iter()
                    .map(|speed| {
                        (
                            speed.item,
                            speed.seq,
                            &speed.at,
                            &speed.before.status,
                            speed.consumed.as_ref().and_then(|slot| slot.mark),
                        )
                    })
                    .collect();
                let fades = observation
                    .capture
                    .as_ref()
                    .map(|capture| (&capture.fades, &capture.faded, &capture.ended));
                format!(
                    "frame={now:?}; receipts={:?}; speeds={speeds:?}; fades={fades:?}; consumed={:?}; cues={:?}; ready={:?}",
                    observation.placement_receipts, observation.consumed, observation.cues, observation.ready_cues,
                )
            });
            panic!(
                "due Lane commands must settle before checking the consumed boundary: {error}; {state}"
            );
        });
            snapshot = self.deck.read_snapshot().await;
        }
        assert_eq!(
            self.host.position(),
            position,
            "Lane settlement renders no PCM"
        );
        self.deck.observe(|observation| {
            assert!(
                cue_preparations_settled(observation),
                "adopted cue preparation must settle before offline PCM advances: cues={:?}; ready={:?}",
                observation.cues,
                observation.ready_cues,
            );
        });
        snapshot
    }

    async fn start_clock(&mut self, data: &mut CapturedMusic) {
        assert_eq!(
            self.host.position(),
            0,
            "startup capture begins at session zero"
        );
        self.deck.observe(|o| {
            assert!(
                o.capture.as_ref().expect("capture").starts.is_empty(),
                "no native source Start precedes the initial Host callback"
            );
        });
        self.render_block(BLOCK - 1, data).await;
        assert_eq!(self.host.position(), (BLOCK - 1) as u64);
        assert_eq!(data.pcm.len(), (BLOCK - 1) * 2);
        assert!(
            data.pcm.iter().all(|sample| *sample == 0.0),
            "the complete startup Master interval is retained silence before Play"
        );
        self.deck.observe(|o| {
            assert!(
                o.capture.as_ref().expect("capture").starts.is_empty(),
                "the initial Host callback runs before any source starts"
            );
        });
        let evidence = serde_json::json!({
            "capture_origin_session_frame": 0,
            "first_callback_end_session_frame": self.host.position(),
            "master_frames_retained": data.pcm.len() / 2,
            "source_starts": 0,
            "master_silence": true,
        });
        for tap in [&mut self.output_wav, &mut self.master_wav]
            .into_iter()
            .flatten()
        {
            tap.evidence("startup", evidence.clone());
        }
    }
}

fn copied_beat(
    item: TrackId,
    seat: Slot,
    before: SlotSnapshot,
    after: &(LinkedSnapshot<TrackSnapshot>, SlotSnapshot),
    capture: &Capture,
) -> Result<(), String> {
    let mark = before.mark.ok_or("boundary has no real PCM mark")?;
    let info = before.source.ok_or("boundary has no source identity")?;
    let span = info
        .source_span
        .ok_or("boundary has no exact upcoming SourceSpan")?;
    let copied_mark = after.1.mark.ok_or("copied beat has no real PCM mark")?;
    let copied_info = after.1.source.ok_or("copied beat has no source identity")?;
    if before.state != SlotState::Playing
        || after.1.state != SlotState::Playing
        || after.0.track.item != item
        || after.0.track.slot != Some(seat)
        || after
            .0
            .track
            .mark
            .is_none_or(|owner| owner.lane.segment != copied_mark.lane.segment)
        || mark.lane.frame == 0
        || mark.lane.frame != info.lane_frame
        || mark.lane.segment != info.segment
        || copied_mark.lane.segment != mark.lane.segment
        || copied_info.segment != info.segment
        || copied_info.spec != info.spec
        || copied_info.source_revision != info.source_revision
        || copied_info.media_origin != info.media_origin
        || copied_mark.session <= mark.session
        || copied_mark.lane.frame.checked_sub(mark.lane.frame)
            != copied_mark.session.frames_since(mark.session)
    {
        return Err(format!(
            "copied beat lost its real item, slot, segment or advancing PCM mark: item={item:?}, seat={seat:?}, before={before:?}, after={after:?}"
        ));
    }
    let at = frame(mark.session);
    let end = at.checked_add(1).ok_or("boundary session overflows")?;
    let covered = capture.covered(at..end)?;
    let (&start, copied) = covered
        .first_key_value()
        .ok_or("boundary has no actual copied sample")?;
    let offset = u64::try_from(at - start).map_err(|error| error.to_string())?;
    if copied.identity.spec != info.spec
        || copied.identity.source_revision != info.source_revision
        || copied.identity.media_origin != info.media_origin
        || copied.source.render_revision() != info.render_revision
        || copied.source.render_revision() != span.render_revision()
        || copied.source.mapping_revision() != info.mapping_revision
        || copied.source.mapping_revision() != span.mapping_revision()
        || copied.source.sample_rate() != span.sample_rate()
        || span.position_at(0) != Some(mark.position)
    {
        return Err(
            "copied beat lost exact source identity, mapping or render revision".to_owned(),
        );
    }
    for advance in 0..=1 {
        let actual = copied
            .source
            .source_ratio_at(offset + advance)
            .ok_or("copied sample has no exact source coordinate")?;
        let published = span
            .source_ratio_at(advance)
            .ok_or("boundary law does not cover its first sample")?;
        if actual != published {
            return Err(format!(
                "copied boundary at {at}+{advance} maps {actual:?}, published law requires {published:?}"
            ));
        }
    }
    Ok(())
}

fn copied_boundary_ledger(
    data: &CapturedMusic,
    consumed: &BTreeMap<TrackId, Capture>,
) -> BTreeMap<(i64, TrackId), (usize, usize)> {
    let mut copies = BTreeMap::<_, (usize, usize)>::new();
    for BoundaryCopy {
        item,
        seat,
        before,
        after,
    } in &data.boundary_copies
    {
        let at = frame(before.mark.expect("actual copied boundary mark").session);
        copies.entry((at, *item)).or_default().0 += 1;
        copied_beat(*item, *seat, *before, after, &consumed[item])
            .unwrap_or_else(|error| panic!("item {item:?} at {at}: {error}"));
    }
    for check in &data.checks {
        let Some(boundary) = check.get("copied_boundary") else {
            continue;
        };
        let at = boundary["frame"]
            .as_i64()
            .expect("actual copied beat frame");
        let item = TrackId::from(boundary["item"].as_u64().expect("actual copied beat item"));
        copies.entry((at, item)).or_default().1 += 1;
    }
    for ((at, item), counts) in &copies {
        assert_eq!(
            *counts,
            (1, 1),
            "item {item:?} at {at}: each copied beat has exactly one retained witness and grid/law check"
        );
    }
    copies
}

fn boundary_negative_controls(
    data: &CapturedMusic,
    consumed: &BTreeMap<TrackId, Capture>,
    failures: &mut Vec<String>,
) -> serde_json::Value {
    let copies = copied_boundary_ledger(data, consumed);
    let Some(BoundaryCopy {
        item,
        seat,
        before,
        after,
    }) = data.boundary_copies.first()
    else {
        failures.push("no real copied packet boundary exercised the boundary controls".to_owned());
        return serde_json::json!({"error": "no real copied boundary"});
    };
    let capture = &consumed[item];
    let info = before.source.expect("actual boundary source");
    let span = info.source_span.expect("actual boundary geometry");
    let at = frame(before.mark.expect("actual boundary mark").session);
    let trace = super::consumed::check_trace_negatives(
        u64::from(*item),
        RATE,
        at..at + 1,
        usdt_trace::events(),
    );
    let mut wrong_item = after.clone();
    wrong_item.0.track.item = *data
        .selected_items
        .iter()
        .find(|candidate| **candidate != *item)
        .expect("another actual Queue item");
    let mut wrong_segment = after.clone();
    let segment = info.segment.next();
    wrong_segment
        .1
        .source
        .as_mut()
        .expect("actual source")
        .segment = segment;
    wrong_segment
        .1
        .mark
        .as_mut()
        .expect("actual mark")
        .lane
        .segment = segment;
    wrong_segment.0.track.mark = wrong_segment.1.mark;
    let mut wrong_owner_segment = after.clone();
    wrong_owner_segment
        .0
        .track
        .mark
        .as_mut()
        .expect("actual owner mark")
        .lane
        .segment = segment;
    let mut missing_owner_mark = after.clone();
    missing_owner_mark.0.track.mark = None;
    let mut wrong_source = *before;
    wrong_source
        .source
        .as_mut()
        .expect("actual source")
        .source_revision = info
        .source_revision
        .checked_add(1)
        .expect("different source revision");
    let mut wrong_render = *before;
    let revised = info
        .render_revision
        .checked_add(1)
        .expect("different render revision");
    let revised_info = wrong_render.source.as_mut().expect("actual source");
    revised_info.render_revision = revised;
    revised_info.source_span = Some(span.with_render_revision(revised));
    let mut wrong_slope = *before;
    let origin = span.source_ratio_at(0).expect("actual boundary coordinate");
    let altered = span
        .scaled_from(origin, origin, (2, std::num::NonZeroU128::MIN))
        .expect("different slope through the same exact origin");
    assert_eq!(altered.source_ratio_at(0), span.source_ratio_at(0));
    assert_ne!(altered.source_ratio_at(1), span.source_ratio_at(1));
    wrong_slope
        .source
        .as_mut()
        .expect("actual source")
        .source_span = Some(altered);
    let outcomes = [
        ("missing_duplicate_or_orphan_geometry", trace.is_ok()),
        (
            "wrong_item",
            copied_beat(*item, *seat, *before, &wrong_item, capture).is_err(),
        ),
        (
            "reused_segment",
            copied_beat(*item, *seat, *before, &wrong_segment, capture).is_err(),
        ),
        (
            "wrong_owner_segment",
            copied_beat(*item, *seat, *before, &wrong_owner_segment, capture).is_err(),
        ),
        (
            "missing_owner_segment_mark",
            copied_beat(*item, *seat, *before, &missing_owner_mark, capture).is_err(),
        ),
        (
            "wrong_source_revision",
            copied_beat(*item, *seat, wrong_source, after, capture).is_err(),
        ),
        (
            "new_render_revision_at_same_origin",
            copied_beat(*item, *seat, wrong_render, after, capture).is_err(),
        ),
        (
            "different_slope_at_same_origin_and_revision",
            copied_beat(*item, *seat, wrong_slope, after, capture).is_err(),
        ),
    ];
    for (name, rejected) in outcomes {
        if !rejected {
            failures.push(format!("copied-boundary negative accepted {name}"));
        }
    }
    serde_json::json!({
        "item": u64::from(*item), "frame": at,
        "copied_beat_checks": data.boundary_copies.len(),
        "copied_beat_ledger": copies.iter().map(|((at, item), counts)| serde_json::json!({
            "frame": at, "item": u64::from(*item),
            "retained_witnesses": counts.0, "grid_law_checks": counts.1,
        })).collect::<Vec<_>>(),
        "trace_error": trace.err(),
        "outcomes": outcomes.into_iter().collect::<BTreeMap<_, _>>()
    })
}

fn pull_frames(
    consumed: &[(TrackId, SlotSnapshot)],
    grid: &BeatGridSnapshot,
    now: SessionFrame,
) -> (usize, i64) {
    let mut beat = host_beat(grid, frame(now)).floor() + 1.0;
    let mut boundary = beat_frame(grid, beat);
    while boundary <= frame(now) {
        beat += 1.0;
        boundary = beat_frame(grid, beat);
    }
    let frames = consumed
        .iter()
        .filter(|(_, slot)| slot.state == SlotState::Playing)
        .filter_map(|(_, slot)| Some((slot.mark?, slot.source?)))
        .filter_map(|(mark, info)| {
            info.source_span.and_then(|span| {
                info.lane_frame
                    .checked_add(span.output_frames())?
                    .checked_sub(mark.lane.frame)
            })
        })
        .map(|left| {
            usize::try_from(if left > 1 { left - 1 } else { 1 })
                .expect("observed packet interior or final frame")
        })
        .fold(BLOCK - 1, usize::min)
        .min(usize::try_from(boundary - frame(now)).expect("next actual Host beat boundary"));
    (frames, boundary)
}

fn assert_entry_boundaries(o: &LinkObservation, voices: &[Voice]) {
    for placement in &o.placements {
        let voice = voices
            .iter()
            .find(|voice| voice.item == placement.item)
            .expect("every placement belongs to a supplied voice");
        assert_eq!(
            placement.to,
            entry_boundary(voice),
            "placement uses the supplied entry boundary: {placement:#?}"
        );
    }
    for cue in &o.cue_curves {
        let voice = voices
            .iter()
            .find(|voice| voice.item == cue.item)
            .expect("every cue belongs to a supplied voice");
        assert_eq!(
            cue.position,
            entry_boundary(voice),
            "cue uses the supplied entry boundary: {cue:#?}"
        );
    }
}

fn outgoing_fade_entries(o: &LinkObservation) -> Vec<&serde_json::Value> {
    let end = o
        .timeline
        .iter()
        .rposition(|event| event["event"] == "command" && event["details"]["Fade"]["dir"] == "In")
        .unwrap_or(o.timeline.len());
    o.timeline[..end]
        .iter()
        .rev()
        .filter(|event| event["event"] == "entry")
        .take(16)
        .collect()
}

#[kithara::test]
fn outgoing_fade_diagnostics_keep_recent_entries_before_the_last_incoming_fade() {
    let mut o = LinkObservation::default();
    let fade = serde_json::json!({"event": "command", "details": {"Fade": {"dir": "In"}}});
    o.timeline.push(fade.clone());
    for frame in 0..20 {
        o.timeline
            .push(serde_json::json!({"event": "entry", "frame": frame}));
    }
    assert!(outgoing_fade_entries(&o).is_empty());
    o.timeline.push(fade);
    o.timeline
        .push(serde_json::json!({"event": "entry", "frame": 99}));
    let entries = outgoing_fade_entries(&o);
    assert_eq!(entries.len(), 16);
    assert_eq!(entries[0]["frame"], 19);
    assert_eq!(entries[15]["frame"], 4);
}

fn assert_transport(
    o: &LinkObservation,
    voices: &[Voice],
    data: &CapturedMusic,
    kind: MusicCase,
    failures: &mut Vec<String>,
) {
    let crossfade = kind.crossfade();
    let capture = o.capture.as_ref().expect("capture");
    assert_eq!(capture.starts.len(), 5, "all five sources actually start");
    assert_eq!(o.loads.len(), 5, "one actual Load per source");
    assert_eq!(
        data.answered.len(),
        5,
        "all five own their delivered grid answer"
    );
    assert_eq!(
        data.selected_items,
        voices.iter().map(|voice| voice.item).collect::<Vec<_>>(),
        "public Queue selection publishes all five items in playback order"
    );
    assert!(
        o.seeks.is_empty(),
        "Queue transitions never reopen a source to seek"
    );
    assert_entry_boundaries(o, voices);
    for voice in voices {
        let loaded = o
            .source_clocks
            .iter()
            .find(|(owner, _)| *owner == voice.item)
            .expect("actual Load publishes its initial source clock")
            .1;
        let raw_entry = loaded
            .media_origin
            .expect("the loaded source has its immutable media origin")
            .checked_add(voice.entry)
            .expect("the requested entry fits the source clock");
        assert_eq!(
            loaded.frame_offset,
            loaded.spec.frame_at(raw_entry).expect("entry source frame"),
            "the initial Load opens at its requested entry"
        );
    }
    assert!(
        capture.faults.is_empty(),
        "nonblocking source playback has no underrun/fault: {:?}",
        capture.faults
    );
    assert_eq!(
        capture.faded.len(),
        4,
        "four real outgoing crossfades; fades={:?}, ended={:?}, entries={:?}, receipts={:?}",
        capture.fades,
        capture.ended,
        outgoing_fade_entries(o),
        o.placement_receipts,
    );
    match kind {
        MusicCase::Natural => {
            assert_eq!(capture.ended.len(), 1, "last source reaches natural end");
            assert!(
                data.next_requests.is_empty(),
                "natural advance needs no public Next"
            );
            assert!(
                data.bounded_end.is_none(),
                "natural final Ended bounds the source"
            );
        }
        MusicCase::RealNext | MusicCase::PhaseNext => {
            assert!(
                capture.ended.is_empty(),
                "bounded real take contains no natural Ended"
            );
            assert_eq!(
                data.next_requests.len(),
                4,
                "four accepted public Next requests"
            );
            let (last, end) = data
                .bounded_end
                .expect("explicit final Playing capture boundary");
            assert_eq!(last, voices[4].item, "fifth real source remains Playing");
            assert_eq!(
                frame(end),
                i64::try_from(data.pcm.len() / 2).expect("capture frames")
            );
        }
    }
    for (index, voice) in voices.iter().enumerate() {
        assert_eq!(
            capture.starts[index].0, voice.item,
            "source order through the same Queue"
        );
        if voice.checks == 0 || voice.bound.is_none() {
            failures.push(format!(
                "item {:?}: every source must have a valid physical grid binding",
                voice.item
            ));
        }
        assert_eq!(
            o.loads
                .iter()
                .filter(|(item, _)| *item == voice.item)
                .count(),
            1
        );
        if index > 0 {
            let (previous, _, at, settings, _) = capture
                .fades
                .iter()
                .find(|(item, _, _, _, dir)| {
                    *item == voices[index - 1].item && *dir == FadeDir::Out
                })
                .expect("native outgoing Fade");
            assert_eq!(*previous, voices[index - 1].item);
            if kind != MusicCase::Natural {
                let (outgoing, requested) = data.next_requests[index - 1];
                assert_eq!(
                    outgoing, *previous,
                    "Next request retains its outgoing item"
                );
                assert!(
                    requested <= *at,
                    "native Applied F cannot precede the public Next request"
                );
            }
            assert_eq!(
                *at, capture.starts[index].2,
                "both crossfade voices share the actual Applied F"
            );
            assert_eq!(*settings, crossfade, "native outgoing envelope settings");
            assert_eq!(
                capture.starts[index].3,
                Fade::Crossfade(kithara::render::mock::envelope(*settings)),
                "incoming declared envelope"
            );
            let end = capture
                .faded
                .iter()
                .find(|(owner, ..)| owner == previous)
                .expect("native Faded")
                .2;
            let Seconds(seconds) = crossfade.duration else {
                panic!("physical listening profile");
            };
            let fade_frames: i64 = (f64::from(seconds) * f64::from(RATE)).round().as_();
            assert_eq!(
                frame(end) - frame(*at),
                fade_frames,
                "the entire declared envelope survives Host retarget"
            );
        }
    }
}

fn assert_reuse(
    o: &LinkObservation,
    voices: &[Voice],
    segments: &[(TrackId, Slot, SessionFrame, u64, u64)],
) {
    let capture = o.capture.as_ref().expect("capture");
    assert!(
        segments.iter().all(|(item, _, applied, _, _)| capture
            .starts
            .iter()
            .any(|(owner, _, start, _)| item == owner && applied <= start)),
        "UNSUPPORTED_ORACLE_WITNESS: named fixture jumps to a new source segment after its actual Start"
    );
    assert_eq!(
        capture.starts[0].1, capture.starts[4].1,
        "fifth source reuses first slot"
    );
    let first_custody = segments
        .iter()
        .find(|(item, ..)| *item == voices[0].item)
        .expect("first custody");
    let reused_custody = segments
        .iter()
        .find(|(item, ..)| *item == voices[4].item)
        .expect("fifth custody");
    assert_ne!(
        first_custody.0, reused_custody.0,
        "reused slot belongs to the fifth item"
    );
    let first_load = o
        .loads
        .iter()
        .find(|(item, _)| *item == voices[0].item)
        .expect("first actual Load")
        .1;
    let reused_load = o
        .loads
        .iter()
        .find(|(item, _)| *item == voices[4].item)
        .expect("fifth actual Load")
        .1;
    assert_ne!(
        first_load, reused_load,
        "slot reuse owns a distinct actual Load"
    );
    assert_ne!(
        voices[0].declared.model().as_raw(),
        voices[4].declared.model().as_raw(),
        "slot reuse owns the fifth source grid"
    );
}

fn assert_gains(o: &LinkObservation, mixer: DeckMixerConfig) {
    let capture = o.capture.as_ref().expect("capture");
    let mut envelopes = BTreeMap::new();
    for (item, _, start, _) in &capture.starts {
        envelopes
            .entry(*item)
            .or_insert_with(|| (*start, envelope(capture, *item, mixer)));
    }
    for &(at, item, _, slot) in &capture.consumed {
        if slot.state != SlotState::Playing {
            continue;
        }
        let Some(mark) = slot.mark else {
            continue;
        };
        let Some((start, gain)) = envelopes.get(&item) else {
            continue;
        };
        if mark.lane.frame == 0 || mark.session <= *start {
            continue;
        }
        let expected = gain(frame(mark.session) - 1);
        assert_eq!(
            slot.gain, expected,
            "item {item:?} published gain at {at:?} follows the native envelope"
        );
    }
}

/// Select retime inputs with a recorded trajectory.
fn published_retimes(o: &LinkObservation, issued: SessionFrame) -> Vec<(usize, &LinkOwnerInput)> {
    o.owner_inputs
        .iter()
        .enumerate()
        .filter(|(_, input)| {
            matches!(input.kind, LinkOwnerInputKind::Retime)
                && input.at.is_some_and(|at| at >= issued)
                && input.trajectory.is_some()
        })
        .collect()
}

fn assert_retarget(o: &LinkObservation, data: &CapturedMusic) {
    let capture = o.capture.as_ref().expect("capture");
    let (issued, overlap_items) = data
        .retarget
        .expect("a real Host retarget inside the second actual overlap");
    let end = capture
        .faded
        .iter()
        .find(|(owner, ..)| *owner == overlap_items[0])
        .expect("actual second outgoing Faded")
        .2;
    assert!(
        issued < end,
        "request itself occurs before the outgoing native Faded"
    );
    let retimes = published_retimes(o, issued);
    assert_eq!(retimes.len(), 1, "one actual owned Host retarget input");
    let retime = retimes[0].1;
    let at = retime.at.expect("actual owned retarget frame");
    let trajectory = retime
        .trajectory
        .as_ref()
        .expect("actual owned retarget trajectory");
    assert_eq!(
        trajectory
            .anchor_at(SessionFrame::new(0))
            .target_beats_per_second(),
        100.0 / 60.0,
        "the executed Host trajectory starts at the requested 100 BPM"
    );
    assert_eq!(
        trajectory.anchor_at(at).target_beats_per_second(),
        2.0,
        "the owned retarget applies the requested 120 BPM target"
    );
    let retime_input = retimes[0].0;
    for item in overlap_items {
        let applied: Vec<_> = o
            .speeds
            .iter()
            .filter(|speed| speed.item == item && speed.host_input == Some(retime_input))
            .filter_map(|speed| {
                o.placement_receipts
                    .iter()
                    .find_map(|(owner, origin, receipt)| {
                        (*owner == item && *origin == LinkReceiptOrigin::Lane)
                            .then_some(receipt)
                            .and_then(|receipt| match receipt {
                                kithara::play::Settled::Applied { seq, at }
                                    if *seq == speed.seq && *at >= issued =>
                                {
                                    Some(*at)
                                }
                                _ => None,
                            })
                    })
            })
            .collect();
        assert!(
            applied.iter().any(|at| *at < end),
            "both overlap voices actually apply the retarget before Faded"
        );
    }
    assert_eq!(
        applied_speed_from_unpublished_tempo(o, issued),
        None,
        "an unpublished tempo proposal never applies a lane speed"
    );
}

#[kithara::test(native)]
fn unpublished_tempo_proposals_are_not_committed_retarget_inputs() {
    let issued = SessionFrame::new(100);
    let mut observation = LinkObservation {
        owner_inputs: tempo_inputs_with_one_unpublished_attempt(issued),
        ..LinkObservation::default()
    };
    let committed = published_retimes(&observation, issued);
    assert_eq!(committed.len(), 1);
    assert_eq!(
        committed[0].0, 1,
        "retain the published input's original index"
    );
    observation.owner_inputs.push(LinkOwnerInput {
        item: None,
        at: Some(issued),
        trajectory: observation.owner_inputs[1].trajectory.clone(),
        kind: LinkOwnerInputKind::Retime,
    });
    assert_eq!(published_retimes(&observation, issued).len(), 2);
}

/// A lane speed the deck applied for a Retime try the Host never adopted.
fn applied_speed_from_unpublished_tempo(
    o: &LinkObservation,
    issued: SessionFrame,
) -> Option<(u64, u64, usize)> {
    o.speeds.iter().find_map(|speed| {
        let index = speed.host_input?;
        let input = o.owner_inputs.get(index)?;
        if !matches!(input.kind, LinkOwnerInputKind::Retime)
            || input.trajectory.is_some()
            || input.at.is_none_or(|at| at < issued)
        {
            return None;
        }
        let applied = o.placement_receipts.iter().any(|(owner, origin, receipt)| {
            *owner == speed.item
                && *origin == LinkReceiptOrigin::Lane
                && matches!(
                    receipt,
                    kithara::play::Settled::Applied { seq, .. } if *seq == speed.seq
                )
        });
        applied.then_some((u64::from(speed.item), speed.seq.get(), index))
    })
}

/// One Retime try without a trajectory, then one the Host adopted.
fn tempo_inputs_with_one_unpublished_attempt(issued: SessionFrame) -> Vec<LinkOwnerInput> {
    let trajectory = TempoTrajectory::new(
        TempoStep {
            frame: SessionFrame::new(0),
            beat: SessionBeat::default(),
            tempo: Tempo::new(100.0).expect("test tempo"),
        },
        std::num::NonZeroU16::new(4).expect("test meter"),
        NonZeroU32::new(RATE).expect("test rate"),
    );
    vec![
        LinkOwnerInput {
            item: None,
            at: Some(issued),
            trajectory: None,
            kind: LinkOwnerInputKind::Retime,
        },
        LinkOwnerInput {
            item: None,
            at: Some(issued),
            trajectory: Some(trajectory),
            kind: LinkOwnerInputKind::Retime,
        },
    ]
}

/// One observed lane speed attributed to the owner input at `host_input`.
fn observed_speed(item: TrackId, seq: Seq, host_input: usize) -> LinkSpeed {
    use kithara::signal::FrameCount;
    LinkSpeed {
        item,
        seq,
        curve: kithara::sync::SpeedCurve::Constant(1.0),
        at: When::At(SessionFrame::new(0)),
        landing: None,
        before: TrackSnapshot {
            sync: None,
            consumed_epoch: None,
            segment: SegmentId::FIRST,
            controls: WarpControls::default(),
            output: kithara::play::SlotOutputSnapshot::default(),
            item,
            slot: Some(Slot::new(0)),
            status: kithara::play::TrackStatus::Loaded,
            speed: 1.0,
            position: Duration::ZERO,
            cached: Duration::ZERO,
            duration: Some(Duration::from_secs(12)),
            abr: None,
            metadata: kithara::decode::TrackMetadata::default(),
            mark: None,
            engine_latency: FrameCount::new(0),
            ring_depth: FrameCount::new(0),
            lane_room: 0,
            pending_lane: false,
            pending_playing: None,
            attached: true,
            declick: FrameCount::new(0),
        },
        consumed: None,
        sample_rate: None,
        input: None,
        host_input: Some(host_input),
        planned: None,
    }
}

#[kithara::test(native)]
fn an_aborted_tempo_proposal_never_applies_a_lane_speed() {
    let issued = SessionFrame::new(100);
    let item = TrackId::allocate();
    let (posts, _mailbox) = mailbox::<(), ()>();
    let proposal = posts.post(()).expect("proposal speed").seq();
    let adopted = posts.post(()).expect("adopted speed").seq();
    let mut observation = LinkObservation {
        owner_inputs: tempo_inputs_with_one_unpublished_attempt(issued),
        speeds: vec![
            observed_speed(item, proposal, 0),
            observed_speed(item, adopted, 1),
        ],
        ..LinkObservation::default()
    };
    observation.placement_receipts.push((
        item,
        LinkReceiptOrigin::Lane,
        kithara::play::Settled::Pending,
    ));
    observation.placement_receipts.push((
        item,
        LinkReceiptOrigin::Deck,
        kithara::play::Settled::Applied {
            seq: proposal,
            at: issued,
        },
    ));
    observation.placement_receipts.push((
        item,
        LinkReceiptOrigin::Lane,
        kithara::play::Settled::Applied {
            seq: adopted,
            at: issued,
        },
    ));
    assert_eq!(published_retimes(&observation, issued).len(), 1);
    assert_eq!(
        applied_speed_from_unpublished_tempo(&observation, issued),
        None,
        "only an adopted retime input may carry an applied lane speed"
    );
}

#[kithara::test(native)]
fn an_applied_speed_from_an_unpublished_tempo_proposal_is_retained() {
    let issued = SessionFrame::new(100);
    let item = TrackId::allocate();
    let (posts, _mailbox) = mailbox::<(), ()>();
    let proposal = posts.post(()).expect("proposal speed").seq();
    let adopted = posts.post(()).expect("adopted speed").seq();
    let mut observation = LinkObservation {
        owner_inputs: tempo_inputs_with_one_unpublished_attempt(issued),
        speeds: vec![
            observed_speed(item, proposal, 0),
            observed_speed(item, adopted, 1),
        ],
        ..LinkObservation::default()
    };
    observation.placement_receipts.push((
        item,
        LinkReceiptOrigin::Lane,
        kithara::play::Settled::Applied {
            seq: proposal,
            at: issued,
        },
    ));
    assert_eq!(published_retimes(&observation, issued).len(), 1);
    assert_eq!(
        applied_speed_from_unpublished_tempo(&observation, issued),
        Some((u64::from(item), proposal.get(), 0)),
        "an unpublished proposal that applied a lane speed fails the guard"
    );
}

fn native_segments(o: &LinkObservation, voices: &[Voice]) -> Vec<NativeSegment> {
    let events: Vec<_> = usdt_trace::events()
        .into_iter()
        .filter(|event| {
            event.target == "kithara_render_probe"
                && matches!(event.probe, "deck_attached" | "deck_adopted")
        })
        .collect();
    let segments = native_segment_history(o, voices, &events)
        .unwrap_or_else(|error| panic!("native segment custody: {error}"));
    let mut missing = events.clone();
    missing.remove(0);
    assert!(
        native_segment_history(o, voices, &missing).is_err(),
        "native custody rejects a missing execution witness"
    );
    if let Some(adopted) = events
        .iter()
        .position(|event| event.probe == "deck_adopted")
    {
        let attached = events[..adopted]
            .iter()
            .rposition(|event| {
                event.probe == "deck_attached"
                    && event.field("slot") == events[adopted].field("slot")
            })
            .expect("the validated Adopt has an earlier native Attach");
        let mut reordered = events.clone();
        reordered.swap(attached, adopted);
        assert!(
            native_segment_history(o, voices, &reordered).is_err(),
            "native custody rejects an Adopt moved before its actual attachment"
        );
    }
    segments
}

fn native_segment_history(
    o: &LinkObservation,
    voices: &[Voice],
    events: &[usdt_trace::ProbeEvent],
) -> Result<Vec<NativeSegment>, String> {
    let capture = o.capture.as_ref().ok_or("missing native capture")?;
    let mut attached: Vec<NativeSegment> = Vec::new();
    let mut adopted: Vec<NativeSegment> = Vec::new();
    let mut segments = Vec::new();
    for (ordinal, event) in events.iter().enumerate() {
        let field = |name| {
            event
                .field(name)
                .ok_or_else(|| format!("missing native {name}"))
        };
        let slot = Slot::new(u16::try_from(field("slot")?).map_err(|_| "native slot overflows")?);
        let at =
            SessionFrame::new(i64::try_from(field("at")?).map_err(|_| "native frame overflows")?);
        let segment = field("segment")?;
        let seq = field("seq")?;
        if !o
            .deck
            .iter()
            .any(|(actual, verdict)| actual.get() == seq && *verdict == LinkVerdict::Applied)
        {
            return Err("an actual native operation also receives its Applied answer".to_owned());
        }
        let item = match event.probe {
            "deck_attached" => TrackId::from(field("track_id")?),
            "deck_adopted" => {
                let owner = attached
                    .iter()
                    .rev()
                    .find(|(_, seat, _, _, _)| *seat == slot)
                    .ok_or("every Adopt follows a real attachment in its slot")?;
                if owner.2 > at {
                    return Err("an Adopt cannot precede its native attachment frame".to_owned());
                }
                owner.0
            }
            _ => return Err("unexpected native segment operation".to_owned()),
        };
        let entry = (item, slot, at, segment, seq);
        if event.probe == "deck_attached" {
            attached.push(entry);
        } else {
            if capture
                .segments
                .iter()
                .filter(|receipt| **receipt == entry)
                .count()
                != 1
            {
                return Err(
                    "an Adopt receipt retains the actual RT slot owner and execution identity"
                        .to_owned(),
                );
            }
            adopted.push(entry);
        }
        segments.push((ordinal, entry));
    }
    if attached.len() != voices.len() {
        return Err("one actual Attach per source".to_owned());
    }
    for voice in voices {
        if attached
            .iter()
            .filter(|(item, ..)| *item == voice.item)
            .count()
            != 1
        {
            return Err("every source owns exactly one native attachment".to_owned());
        }
    }
    for receipt in &capture.segments {
        if adopted.iter().filter(|native| **native == *receipt).count() != 1 {
            return Err("every Applied Adopt receipt has exactly one native execution".to_owned());
        }
    }
    if segments.len() > 16 {
        return Err("bounded native segment custody".to_owned());
    }
    segments.sort_by_key(|(ordinal, (_, _, at, _, _))| (*at, *ordinal));
    Ok(segments.into_iter().map(|(_, segment)| segment).collect())
}

fn native_capture(
    case: &QueueMusic,
    data: &CapturedMusic,
    failures: &mut Vec<String>,
) -> LinkCapture {
    case.deck.observe(|o| {
        let segments = native_segments(o, &case.voices);
        assert_transport(o, &case.voices, data, case.kind, failures);
        assert_reuse(o, &case.voices, &segments);
        assert_gains(o, case.mixer);
        assert_retarget(o, data);
        let capture = o.capture.as_ref().expect("capture");
        LinkCapture {
            consumed: capture.consumed.clone(),
            starts: capture.starts.clone(),
            fades: capture.fades.clone(),
            segments,
            faded: capture.faded.clone(),
            ended: capture.ended.clone(),
            faults: capture.faults.clone(),
        }
    })
}

fn assert_all_beats(
    voices: &[Voice],
    capture: &LinkCapture,
    final_grid: &BeatGridSnapshot,
    primary_beats: &[(i64, TrackId)],
    domain: &Range<i64>,
    bounded_end: Option<(TrackId, SessionFrame)>,
    failures: &mut Vec<String>,
) -> usize {
    let first_beat: i64 = host_beat(final_grid, domain.start).ceil().as_();
    let last_beat: i64 = host_beat(final_grid, domain.end).floor().as_();
    let mut required_beats = 0;
    for beat in first_beat..=last_beat {
        let at = beat_frame(final_grid, beat.as_());
        for voice in voices {
            let start = capture
                .starts
                .iter()
                .find(|(item, ..)| *item == voice.item)
                .expect("native Start")
                .2;
            let end = native_end(capture, voice.item, bounded_end);
            if at > frame(start) && at < end {
                required_beats += 1;
                if !primary_beats.contains(&(at, voice.item)) {
                    failures.push(format!(
                        "item {:?}: Host beat {beat} at actual session frame {at} has no real consumed grid/law check",
                        voice.item
                    ));
                }
            }
        }
    }
    if required_beats == 0 {
        failures.push("all-beat census is nonempty".to_owned());
    }
    required_beats
}

fn assert_negative_controls(
    spec: &ReferenceSpec<'_>,
    voice_refs: &[Option<VoiceReference>],
    data: &CapturedMusic,
    laws: &[super::binding::QueueLaw],
    failures: &mut Vec<String>,
) -> serde_json::Value {
    let mut outcomes = serde_json::Map::new();
    let second_start: NativeStart = spec.capture.starts[2];
    let overlap_end = spec
        .capture
        .faded
        .iter()
        .find(|(item, ..)| *item == spec.voices[1].item)
        .expect("second outgoing Faded")
        .2;
    let overlap = (frame(second_start.2) + 1)..(frame(overlap_end) - 1);
    let actual = &data.pcm[usize::try_from(overlap.start).expect("overlap start") * 2
        ..usize::try_from(overlap.end).expect("overlap end") * 2];
    let ref_slices: Vec<Option<&VoiceReference>> = voice_refs.iter().map(Option::as_ref).collect();
    for (omit, name) in [(1, "omit_outgoing"), (2, "omit_incoming")] {
        let negative = mix_voice_references(spec, &ref_slices, overlap.clone(), Some(omit));
        let rejected = super::control::compare_pcm(actual, &negative).is_err();
        outcomes.insert(name.to_owned(), serde_json::json!(rejected));
        if !rejected {
            failures.push(format!(
                "omitting either actual overlapping source must fail: {name}"
            ));
        }
    }
    let voice2_intervals: Vec<_> = spec
        .intervals
        .iter()
        .filter(|interval| interval.voice == 2)
        .collect();
    let shifted_voice2 =
        render_voice_reference(2, &spec.voices[2], &voice2_intervals, &overlap, true);
    let mut shifted_refs = ref_slices;
    shifted_refs[2] = shifted_voice2.as_ref();
    let shifted = mix_voice_references(spec, &shifted_refs, overlap, None);
    let rejected = super::control::compare_pcm(actual, &shifted).is_err();
    outcomes.insert(
        "one_frame_source_cue".to_owned(),
        serde_json::json!(rejected),
    );
    if !rejected {
        failures.push(
            "a one-frame wrong source cue must fail with retained metadata unchanged".to_owned(),
        );
    }
    let mut shifted_spans: Vec<_> = spec
        .intervals
        .iter()
        .filter(|interval| interval.voice == 2)
        .map(|interval| {
            (
                interval.start,
                interval
                    .source
                    .scaled_from(
                        (0, std::num::NonZeroU128::MIN),
                        (1, std::num::NonZeroU128::MIN),
                        (1, std::num::NonZeroU128::MIN),
                    )
                    .expect("one-frame displaced source geometry"),
            )
        })
        .collect();
    shifted_spans.sort_by_key(|(start, _)| *start);
    let forward_rejected = laws[2].check_spans(&shifted_spans).is_err();
    outcomes.insert(
        "one_frame_source_cue_forward".to_owned(),
        serde_json::json!(forward_rejected),
    );
    if !forward_rejected {
        failures.push(
            "one-frame wrong source cue must fail the same independent forward law".to_owned(),
        );
    }
    outcomes.insert(
        "supplied_grid_shift".to_owned(),
        serde_json::json!(data.supplied_grid_shift_rejected),
    );
    if !data.supplied_grid_shift_rejected {
        failures.push("wrong supplied grid must fail independently of waveform peaks".to_owned());
    }
    serde_json::Value::Object(outcomes)
}

struct MusicAssertion {
    intervals: Vec<Interval>,
    required_beats: usize,
    evidence: serde_json::Value,
    voice_refs: Vec<Option<VoiceReference>>,
    failures: Vec<String>,
}

fn assert_music(
    voices: &[Voice],
    capture: &LinkCapture,
    consumed: &BTreeMap<TrackId, Capture>,
    data: &CapturedMusic,
    final_grid: &BeatGridSnapshot,
    laws: &[super::binding::QueueLaw],
    mixer: DeckMixerConfig,
) -> MusicAssertion {
    let mut failures = Vec::new();
    let wall = Instant::now();
    let intervals = intervals(voices, capture, consumed, data.bounded_end);
    let mut forward = Vec::new();
    for (index, law) in laws.iter().enumerate() {
        let mut spans: Vec<_> = intervals
            .iter()
            .filter(|interval| interval.voice == index)
            .map(|interval| (interval.start, interval.source))
            .collect();
        spans.sort_by_key(|(start, _)| *start);
        match law.check_spans(&spans) {
            Ok(mut evidence) => {
                let item = u64::from(voices[index].item);
                let checks: Vec<_> = data
                    .checks
                    .iter()
                    .filter(|check| check["item"].as_u64() == Some(item))
                    .collect();
                let supported = checks
                    .iter()
                    .filter(|check| check["supplemental_source_support"] == "supported")
                    .count();
                let tail = checks
                    .iter()
                    .filter(|check| check["supplemental_source_support"] == "uncovered_finite_tail")
                    .count();
                if supported == 0 {
                    failures.push(format!(
                        "item {:?}: no supported supplemental grid checks",
                        voices[index].item
                    ));
                }
                for check in checks {
                    let at =
                        SessionFrame::new(check["frame"].as_i64().expect("retained witness frame"));
                    if let Err(error) = law.check_status(at, check["correction_end"].as_i64()) {
                        failures.push(format!("item {:?}: {error}", voices[index].item));
                    }
                }
                evidence["item"] = serde_json::json!(item);
                evidence["supplemental_supported"] = serde_json::json!(supported);
                evidence["supplemental_uncovered_finite_tail"] = serde_json::json!(tail);
                forward.push(evidence);
            }
            Err(error) => failures.push(format!("item {:?}: {error}", voices[index].item)),
        }
    }
    assert_eq!(
        laws.len(),
        voices.len(),
        "each voice has an independent forward law"
    );
    let domain = 0..i64::try_from(data.pcm.len() / 2).expect("captured frames");
    let before_beats = failures.len();
    let required_beats = assert_all_beats(
        voices,
        capture,
        final_grid,
        &data.primary_beats,
        &domain,
        data.bounded_end,
        &mut failures,
    );
    let beat_failures = failures.len() - before_beats;
    tracing::info!(target: "kithara_test::sync::queue321", phase = "full_reference_begin");
    let voice_refs = render_all_voices_parallel(voices, &intervals, &domain);
    let ref_slices: Vec<Option<&VoiceReference>> = voice_refs.iter().map(Option::as_ref).collect();
    let spec = ReferenceSpec {
        voices,
        capture,
        intervals: &intervals,
        mixer,
    };
    let expected = mix_voice_references(&spec, &ref_slices, domain, None);
    tracing::info!(target: "kithara_test::sync::queue321", phase = "full_reference_complete",
        wall_s = wall.elapsed().as_secs_f64(), samples = expected.len());
    let comparison = super::control::compare_pcm(&data.pcm, &expected);
    let exact_pcm = comparison.is_ok();
    if let Err(error) = comparison {
        failures.push(format!(
            "exact complete source/Host mixed Master PCM: {error}"
        ));
    }
    MusicAssertion {
        intervals,
        required_beats,
        evidence: serde_json::json!({
            "all_beats": {"required": required_beats, "failures": beat_failures, "passed": beat_failures == 0},
            "exact_master_pcm": exact_pcm,
            "independent_forward_laws": forward,
        }),
        voice_refs,
        failures,
    }
}

fn output_contract(
    output: &[f32],
    data: &CapturedMusic,
    voices: &[Voice],
    capture: &LinkCapture,
    grid: &BeatGridSnapshot,
    config: MetronomeConfig,
) -> Result<serde_json::Value, String> {
    if output.len() != data.pcm.len() || output.is_empty() || !output.len().is_multiple_of(2) {
        return Err("Output retains the complete stereo Master frame domain".to_owned());
    }
    if output
        .iter()
        .chain(&data.pcm)
        .any(|sample| !sample.is_finite())
    {
        return Err("Output and Master contain only finite samples".to_owned());
    }
    let frames = i64::try_from(output.len() / 2).expect("bounded captured frames");
    let tail = Duration::from_millis(2) + config.decay() + config.hold() + config.release();
    let width: i64 = (tail.as_secs_f64() * f64::from(RATE)).ceil().as_();
    let first: i64 = host_beat(grid, 0).ceil().as_();
    let last: i64 = host_beat(grid, frames - 1).floor().as_();
    let windows: Vec<_> = (first..=last)
        .map(|beat| beat_frame(grid, beat.as_()))
        .map(|start| start..start + width)
        .collect();
    let mut complete_clicks = 0;
    for window in &windows {
        if window.start < 0 || window.end > frames {
            continue;
        }
        let samples = usize::try_from(window.start).expect("click start") * 2
            ..usize::try_from(window.end).expect("click end") * 2;
        if !output[samples.clone()]
            .iter()
            .zip(&data.pcm[samples])
            .any(|(actual, master)| actual.to_bits() != master.to_bits())
        {
            return Err(format!(
                "complete Host beat window {window:?} has no Output contribution"
            ));
        }
        complete_clicks += 1;
    }
    if complete_clicks == 0 {
        return Err("Output checks at least one complete Host beat window".to_owned());
    }
    let startup = (BLOCK - 1) * 2;
    if output.len() < startup
        || data.pcm[..startup].iter().any(|sample| *sample != 0.0)
        || output[..startup].iter().all(|sample| *sample == 0.0)
    {
        return Err("the silent-Master startup contains its actual Output click".to_owned());
    }
    let solo: Vec<_> = voices
        .iter()
        .enumerate()
        .map(|(index, voice)| {
            let start = if index == 0 {
                frame(capture.starts[index].2)
            } else {
                frame(
                    capture
                        .faded
                        .iter()
                        .find(|(owner, ..)| *owner == voices[index - 1].item)
                        .expect("preceding completed outgoing fade")
                        .2,
                )
            };
            let end = if index + 1 < voices.len() {
                frame(capture.starts[index + 1].2)
            } else {
                native_end(capture, voice.item, data.bounded_end)
            };
            start..end
        })
        .collect();
    let mut heard = vec![0usize; voices.len()];
    let mut checked = 0;
    let mut window = 0;
    for at in 0..frames {
        while windows.get(window).is_some_and(|span| span.end <= at) {
            window += 1;
        }
        if windows.get(window).is_some_and(|span| span.contains(&at)) {
            continue;
        }
        let sample = usize::try_from(at).expect("captured frame") * 2;
        let actual = &output[sample..sample + 2];
        let master = &data.pcm[sample..sample + 2];
        if actual
            .iter()
            .zip(master)
            .any(|(actual, master)| actual.to_bits() != master.to_bits())
        {
            return Err(format!(
                "Output differs from Master outside Host click/duck windows at {at}"
            ));
        }
        checked += 1;
        if master.iter().any(|sample| *sample != 0.0) {
            for (count, span) in heard.iter_mut().zip(&solo) {
                if span.contains(&at) {
                    *count += 1;
                }
            }
        }
    }
    if checked == 0 || heard.contains(&0) {
        return Err(format!(
            "Output passthrough needs nonzero solo music from every voice: {heard:?}"
        ));
    }
    Ok(serde_json::json!({
        "finite_complete_output": true,
        "complete_host_click_windows": complete_clicks,
        "bit_exact_passthrough_frames": checked,
        "nonzero_solo_passthrough_frames": heard,
        "startup_output_click": true,
        "proof_limit": "passthrough and contribution presence; not a full Output waveform reference",
    }))
}

#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
async fn capture_music(
    kind: MusicCase,
    key_lock: bool,
    tracks: &[(&str, Start)],
    startup_seconds: u32,
) {
    let _trace = usdt_trace::scope();
    let wall = WallInstant::now();
    tracing::info!(target: "kithara_test::sync::queue321", phase = "setup_begin");
    let backend = kithara::stretch::StretchKind::Signalsmith;
    let track = TrackSettings::builder()
        .maybe_controls(
            (key_lock.then_some(Pitch::HELD))
                .map(|pitch| WarpControls::builder().pitch(pitch).build()),
        )
        .build();
    assert!(
        backend.capabilities().contains(if key_lock {
            kithara::stretch::BackendCapabilities::KEYLOCK
        } else {
            kithara::stretch::BackendCapabilities::RATE
        }),
        "the selected backend supports the requested playback mode"
    );
    let mut case = QueueMusic::new(kind, track, backend).await;
    tracing::info!(target: "kithara_test::sync::queue321", phase = "owners_prepared",
        wall_s = wall.elapsed().as_secs_f64());
    case.append_sources(tracks).await;
    tracing::info!(target: "kithara_test::sync::queue321", phase = "render_begin",
        wall_s = wall.elapsed().as_secs_f64(), frame = case.host.position());
    let startup_frames = usize::try_from(u64::from(RATE) * u64::from(startup_seconds))
        .expect("startup frames fit usize");
    let mut data = case.run(startup_frames).await;
    if key_lock {
        check_keylock_music(&mut case, data).await;
        return;
    }
    hang_tick!(
        "queue321: validating native starts, ends, exact SourceSpan and physical mixed PCM"
            .to_owned()
    );
    tracing::info!(target: "kithara_test::sync::queue321", phase = "native_oracle_begin",
        wall_s = wall.elapsed().as_secs_f64(), frame = case.host.position());
    let mut failures = data.failures.clone();
    let capture = native_capture(&case, &data, &mut failures);
    tracing::info!(target: "kithara_test::sync::queue321", phase = "native_oracle_complete",
        wall_s = wall.elapsed().as_secs_f64());
    let opens = usdt_trace::events()
        .iter()
        .filter(|event| event.probe == "source_opened")
        .count();
    assert_eq!(
        opens, 5,
        "five Loads correspond to exactly five real source opens"
    );
    tracing::info!(target: "kithara_test::sync::queue321", phase = "source_open_census_complete");
    assert!(
        data.output_delta > 0.0,
        "Output WAV carries actual Host metronome separately from Master"
    );
    let final_grid = case.host.session_grid().await;
    tracing::info!(target: "kithara_test::sync::queue321", phase = "host_grid_complete");
    let voices = std::mem::take(&mut case.voices);
    let mixer = case.mixer;
    let metronome = case.metronome;
    let laws = case.deck.observe(|o| {
        voices
            .iter()
            .map(|voice| {
                let start = capture
                    .starts
                    .iter()
                    .find(|(item, ..)| *item == voice.item)
                    .expect("actual native Start")
                    .2;
                let first = *voice
                    .first
                    .values()
                    .next()
                    .expect("retained first consumed witness");
                super::binding::queue_law(
                    voice.declared.model(),
                    o,
                    voice.item,
                    start..SessionFrame::new(native_end(&capture, voice.item, data.bounded_end)),
                    (
                        first,
                        residency_origin(voice, first.source.expect("first source identity")),
                    ),
                    entry_boundary(voice),
                    voice.decoded.lock().view(),
                )
                .unwrap_or_else(|error| {
                    panic!("item {:?}: independent Queue law: {error}", voice.item)
                })
            })
            .collect::<Vec<_>>()
    });
    tracing::info!(target: "kithara_test::sync::queue321", phase = "queue_laws_complete");
    data.supplied_grid_shift_rejected = case.deck.observe(|o| {
        let voice = &voices[2];
        let mut displaced = voice.declared.model().as_raw().clone();
        for beat in &mut displaced.beats {
            beat.at += 1.0 / f64::from(RATE);
        }
        let displaced =
            BeatGridModel::try_from(displaced).expect("valid wrongly placed supplied grid");
        let start = capture
            .starts
            .iter()
            .find(|(item, ..)| *item == voice.item)
            .expect("actual native Start")
            .2;
        let first = *voice
            .first
            .values()
            .next()
            .expect("retained first consumed witness");
        super::binding::queue_law(
            &displaced,
            o,
            voice.item,
            start..SessionFrame::new(native_end(&capture, voice.item, data.bounded_end)),
            (
                first,
                residency_origin(voice, first.source.expect("first source identity")),
            ),
            entry_boundary(voice),
            voice.decoded.lock().view(),
        )
        .is_err()
    });
    tracing::info!(target: "kithara_test::sync::queue321", phase = "negative_grid_complete");
    hang_reset!();
    let (voices, data, capture, interval_count, required_beats, final_checks, failures) =
        kithara::platform::tokio::task::spawn_blocking(move || {
            tracing::info!(target: "kithara_test::sync::queue321", phase = "reference_task_begin");
            let consumed: BTreeMap<_, _> = voices
                .iter()
                .map(|voice| {
                    let capture = Capture::for_track(u64::from(voice.item), RATE)
                        .unwrap_or_else(|error| panic!("item {:?}: {error}", voice.item));
                    (voice.item, capture)
                })
                .collect();
            let MusicAssertion {
                intervals,
                required_beats,
                evidence: music_checks,
                voice_refs,
                failures: music_failures,
            } = assert_music(
                &voices,
                &capture,
                &consumed,
                &data,
                &final_grid,
                &laws,
                mixer,
            );
            failures.extend(music_failures);
            let output_checks = match output_contract(&data.output, &data, &voices, &capture, &final_grid, metronome) {
                Ok(checks) => checks,
                Err(error) => {
                    failures.push(format!("actual Output contract: {error}"));
                    serde_json::Value::Null
                }
            };
            let zero_output_rejected = output_contract(
                &vec![0.0; data.output.len()], &data, &voices, &capture, &final_grid, metronome
            ).is_err();
            if !zero_output_rejected {
                failures.push("the same Output contract must reject all-zero substitution".to_owned());
            }
            tracing::info!(target: "kithara_test::sync::queue321", phase = "negative_controls_begin",
                wall_s = wall.elapsed().as_secs_f64());
            let spec = ReferenceSpec {
                voices: &voices,
                capture: &capture,
                intervals: &intervals,
                mixer,
            };
            let negative_controls =
                assert_negative_controls(&spec, &voice_refs, &data, &laws, &mut failures);
            let boundary_controls = boundary_negative_controls(&data, &consumed, &mut failures);
            tracing::info!(target: "kithara_test::sync::queue321", phase = "negative_controls_complete",
                wall_s = wall.elapsed().as_secs_f64());
            let phase = (kind == MusicCase::PhaseNext).then(|| {
                let report = queue_phase(&spec, &voice_refs, &data, &consumed, &final_grid, &mut failures);
                tracing::info!(target: "kithara_test::sync::queue321", phase = "phase_complete",
                    wall_s = wall.elapsed().as_secs_f64());
                report
            });
            let final_checks = serde_json::json!({
                "percussion_phase": phase,
                "frames": data.pcm.len() / 2,
                "intervals": intervals.len(),
                "required_host_beat_voice_checks": required_beats,
                "online_failure_count": data.failures.len(),
                "valid_binding_checks": voices.iter()
                    .map(|voice| serde_json::json!({"item": u64::from(voice.item), "checks": voice.checks, "settled_binding": voice.bound.is_some()}))
                    .collect::<Vec<_>>(),
                "primary_beats": data.primary_beats.iter()
                    .map(|(at, item)| serde_json::json!({"frame": at, "item": u64::from(*item)}))
                    .collect::<Vec<_>>(),
                "grid_law_checks": data.checks,
                "music": music_checks,
                "output": output_checks,
                "all_zero_output_rejected": zero_output_rejected,
                "negative_control_count": 5,
                "negative_controls": negative_controls,
                "boundary_controls": boundary_controls,
                "failures": &failures,
                "passed": failures.is_empty(),
            });
            (
                voices,
                data,
                capture,
                intervals.len(),
                required_beats,
                final_checks,
                failures,
            )
        })
        .await
        .expect("complete Queue PCM reference analysis must join");
    case.voices = voices;
    let acceptance = failures
        .is_empty()
        .then(|| case.record_acceptance(&data, &capture, interval_count, required_beats, opens));
    retain_queue_checks([&mut case.output_wav, &mut case.master_wav], &final_checks)
        .expect("publish queue phase evidence");
    let Some(acceptance) = acceptance else {
        panic!("queue321 final checks: {failures:#?}");
    };
    eprintln!("QUEUE321_ACCEPTANCE {acceptance}");
    hang_reset!();
}

#[kithara::test(
    timeout(Long),
    native,
    tokio,
    multi_thread,
    serial,
    tracing("kithara_test::sync::queue321=info"),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
async fn one_queue_crossfades_five_music_tracks_and_retargets_host_during_overlap() {
    capture_music(
        MusicCase::Natural,
        false,
        &[
            ("rhythm_wav_house_124_aligned", Start::Seconds(0.0)),
            ("rhythm_wav_downtempo_96_aligned", Start::Seconds(0.0)),
            ("rhythm_wav_techno_132_aligned", Start::Seconds(0.0)),
            ("rhythm_wav_16s_trip_hop_74_aligned", Start::Seconds(0.0)),
            ("rhythm_wav_breakbeat_140_aligned", Start::Seconds(0.0)),
        ],
        0,
    )
    .await;
}

#[kithara::test(
    timeout(Long),
    native,
    tokio,
    multi_thread,
    serial,
    tracing("kithara_test::sync::queue321=info"),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
#[case::rate_from_start(MusicCase::RealNext, false, RATE_TRACKS, 0)]
#[case::phase_from_start(MusicCase::PhaseNext, false, RATE_TRACKS, 0)]
#[case::keylock_with_offsets(MusicCase::RealNext, true, &[
    ("library_flac_48k_zvuk_48087747", Start::Seconds(0.0)),
    ("library_flac_48k_zvuk_158047584", Start::Seconds(0.0)),
    ("library_flac_48k_zvuk_176114086", ZVUK_176114086_PHRASE),
    ("library_flac_48k_zvuk_113675858", Start::Beat(96)),
    ("library_flac_48k_zvuk_122881119", Start::Beat(66)),
], 0)]
#[case::keylock_after_silent_clock(MusicCase::RealNext, true, &[
    ("library_flac_48k_zvuk_48087747", Start::Seconds(0.0)),
    ("library_flac_48k_zvuk_158047584", Start::Seconds(0.0)),
    ("library_flac_48k_zvuk_176114086", ZVUK_176114086_PHRASE),
    ("library_flac_48k_zvuk_113675858", Start::Beat(96)),
    ("library_flac_48k_zvuk_122881119", Start::Beat(66)),
], 60)]
async fn one_queue_crossfades_five_real_tracks_through_four_public_next_requests(
    #[case] kind: MusicCase,
    #[case] key_lock: bool,
    #[case] tracks: &[(&str, Start)],
    #[case] startup_seconds: u32,
) {
    capture_music(kind, key_lock, tracks, startup_seconds).await;
}

#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
async fn check_keylock_music(case: &mut QueueMusic, data: CapturedMusic) {
    let mut failures = data.failures.clone();
    let capture = native_capture(case, &data, &mut failures);
    let opens = kithara_test_utils::test::usdt::events_of("source_opened").len();
    assert_eq!(opens, 5, "exactly five real source opens");
    assert!(data.output_delta > 0.0, "Output carries the Host metronome");
    let final_grid = case.host.session_grid().await;
    let voices = std::mem::take(&mut case.voices);
    let metronome = case.metronome;
    hang_reset!();
    let final_checks = kithara::platform::tokio::task::spawn_blocking(move || {
        let consumed: BTreeMap<_, _> = voices
            .iter()
            .map(|voice| {
                let capture = Capture::for_track(u64::from(voice.item), RATE)
                    .unwrap_or_else(|error| panic!("item {:?}: {error}", voice.item));
                (voice.item, capture)
            })
            .collect();
        let mut entry_checks = Vec::new();
        for voice in &voices {
            let start = frame(
                capture
                    .starts
                    .iter()
                    .find(|(item, ..)| *item == voice.item)
                    .expect("the cued track actually starts")
                    .2,
            );
            let end = native_end(&capture, voice.item, data.bounded_end);
            let copied = consumed[&voice.item]
                .covered(start..end)
                .expect("the complete audible source domain was actually consumed");
            let (&copied_at, interval) = copied.first_key_value().expect("first consumed frame");
            assert_eq!(copied_at, start, "the first PCM starts on its native Start");
            let identity = interval.identity;
            for interval in copied.values() {
                assert_eq!(
                    (
                        interval.identity.spec,
                        interval.identity.source_revision,
                        interval.identity.media_origin,
                    ),
                    (
                        identity.spec,
                        identity.source_revision,
                        identity.media_origin
                    ),
                    "every consumed slice retains the first native source identity"
                );
            }
            let actual = interval
                .source
                .position_at(0)
                .expect("first source position")
                .checked_sub(identity.media_origin.expect("immutable source origin"))
                .expect("the source entry follows its media origin");
            let selected = entry_boundary(voice);
            assert!(
                actual.abs_diff(selected) <= Duration::from_secs_f64(1.0 / f64::from(RATE)),
                "item {:?} must first consume its selected cue {selected:?}, got {actual:?}",
                voice.item,
            );
            entry_checks.push(serde_json::json!({
                "item": u64::from(voice.item),
                "requested_seconds": voice.entry.as_secs_f64(),
                "selected_seconds": selected.as_secs_f64(),
                "first_consumed_source_seconds": actual.as_secs_f64(),
            }));
        }
        let domain = 0..i64::try_from(data.pcm.len() / 2).expect("captured frames");
        let required_beats = assert_all_beats(
            &voices,
            &capture,
            &final_grid,
            &data.primary_beats,
            &domain,
            data.bounded_end,
            &mut failures,
        );
        let boundary_controls = boundary_negative_controls(&data, &consumed, &mut failures);
        let output_checks = match output_contract(
            &data.output,
            &data,
            &voices,
            &capture,
            &final_grid,
            metronome,
        ) {
            Ok(checks) => checks,
            Err(error) => {
                failures.push(format!("actual Output contract: {error}"));
                serde_json::Value::Null
            }
        };
        let zero_output_rejected = output_contract(
            &vec![0.0; data.output.len()],
            &data,
            &voices,
            &capture,
            &final_grid,
            metronome,
        )
        .is_err();
        if !zero_output_rejected {
            failures.push("the Output contract must reject all-zero substitution".to_owned());
        }
        serde_json::json!({
            "scenario": "five-real-tracks-four-next-keylock-100-to-120",
            "requested_backend": "Signalsmith", "keylock": true,
            "percussion_phase": {
                "verdict": "indeterminate", "reason": "no isolated keylock PCM",
                "listening": "not run", "validation-pop-mixing-matrix": "not run",
            },
            "entry_cues": entry_checks,
            "actual_backend": "not exposed by TrackSnapshot or existing probes",
            "sources": REAL_SOURCES,
            "source_grids": voices.iter().map(|voice| serde_json::json!({
                "item": u64::from(voice.item), "model": voice.declared.model().as_raw(),
                "requested_start_seconds": voice.entry.as_secs_f64(),
            })).collect::<Vec<_>>(),
            "frames": data.pcm.len() / 2, "sample_rate": RATE, "channels": 2,
            "source_open_count": opens,
            "public_next_requests": data.next_requests.iter().map(|(item, at)| serde_json::json!({
                "outgoing_item": u64::from(*item), "request_frame": frame(*at),
            })).collect::<Vec<_>>(),
            "crossfade_settings": format!("{:?}", MusicCase::RealNext.crossfade()),
            "start_receipts": format!("{:?}", capture.starts),
            "outgoing_fades": format!("{:?}", capture.fades),
            "faded": format!("{:?}", capture.faded),
            "bounded_final_playing": data.bounded_end.map(|(item, at)| serde_json::json!({
                "item": u64::from(item), "capture_end": frame(at),
            })),
            "host_retarget_request_frame": frame(data.retarget.expect("actual Host retarget").0),
            "required_host_beat_voice_checks": required_beats,
            "online_failure_count": data.failures.len(),
            "grid_law_checks": data.checks,
            "valid_binding_checks": voices.iter().map(|voice| serde_json::json!({
                "item": u64::from(voice.item), "checks": voice.checks,
                "settled_binding": voice.bound.is_some(),
            })).collect::<Vec<_>>(),
            "boundary_controls": boundary_controls,
            "output": output_checks,
            "all_zero_output_rejected": zero_output_rejected,
            "exact_master_pcm": "not_checked",
            "pitch_preservation": "listening capture; separate Warp owner frequency test",
            "failures": failures,
            "passed": failures.is_empty(),
        })
    })
    .await
    .expect("keylocked listening capture analysis must join");
    if case.output_wav.is_some() || case.master_wav.is_some() {
        let owner_timeline = case
            .deck
            .observe(|owner| serde_json::Value::Array(owner.timeline_evidence().collect()));
        for tap in [&mut case.output_wav, &mut case.master_wav]
            .into_iter()
            .flatten()
        {
            tap.evidence("queue_keylock_listening", final_checks.clone());
            tap.evidence("queue_owner_timeline", owner_timeline.clone());
        }
    }
    assert_eq!(
        final_checks["passed"], true,
        "keylocked listening capture checks: {final_checks}"
    );
    hang_reset!();
}

#[kithara::test(tokio, multi_thread, native, flash(false))]
async fn queued_music_render_reports_its_engine_callback_start() {
    let mut case = QueueMusic::new(
        MusicCase::Natural,
        TrackSettings::default(),
        kithara::stretch::StretchKind::default(),
    )
    .await;
    let (entered, waiting) = kithara::platform::tokio::sync::oneshot::channel();
    let (release, blocked) = kithara::platform::sync::mpsc::channel();
    let (finished, released) = kithara::platform::tokio::sync::oneshot::channel();
    {
        let mut owner = std::pin::pin!(case.host.run(move || {
            entered.send(()).expect("caller waits for the owner");
            blocked.recv().expect("caller releases the owner");
            finished
                .send(Instant::now())
                .expect("caller observes release");
        }));
        std::future::poll_fn(|cx| {
            assert!(Future::poll(owner.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        waiting.await.expect("owner entered the queued operation");
    }
    let mut data = CapturedMusic::default();
    let ((started, _), ()) =
        kithara::platform::tokio::join!(case.render_block(BLOCK, &mut data), async {
            time::sleep(Duration::from_millis(100)).await;
            release.send(()).expect("owner waits for release");
        },);
    let released = released.await.expect("owner reported release");
    assert_eq!(data.pcm.len(), BLOCK * 2);
    case.host.close().await;
    assert!(
        started >= released,
        "the reported callback start must follow queued owner work"
    );
}

const START: i64 = 1_234_567;
const BEAT: i64 = 24_000;
const DELAY: i64 = 960;

fn queue_control() -> ([i64; 17], Vec<Attack>) {
    let rate = NonZeroU32::new(RATE).expect("queue rate");
    let anchor = SessionAnchor::new(
        SessionFrame::new(START),
        SessionBeat::new(32.0).expect("Host beat"),
        2.0,
        rate,
    )
    .expect("Host anchor");
    let grid = BeatGridSnapshot::session(
        BeatGridId::allocate().expect("Host grid id"),
        BeatGridRevision::first(),
        SessionEpoch::new(0),
        anchor,
        None,
    );
    let beats = std::array::from_fn(|i| beat_frame(&grid, (32 + i).as_()));
    let interval = ConsumedInterval {
        identity: SourceIdentity {
            spec: AudioSpec::stereo(rate),
            source_revision: 1,
            media_origin: Some(Duration::from_secs(2)),
        },
        segment: 1,
        transport_revision: None,
        source: SourceSpan::new(96_000, 672_000, rate, 384_000).expect("1.5x consumed span"),
    };
    let notes = PhaseNotes {
        provenance: "synthetic 80 BPM".into(),
        profile: Percussion::Kick,
        attacks: (1..=13_u32)
            .map(|i| (u64::from(i) * 36_000, 32 + i64::from(i)))
            .collect(),
    };
    let slices = BTreeMap::from([(START, interval)]);
    let attacks = mapped_attacks(&notes, &slices, &grid, &(beats[0]..beats[16]));
    assert_eq!(attacks.len(), notes.attacks.len());
    for (attack, &(source, beat)) in attacks.iter().zip(&notes.attacks) {
        assert_eq!(attack.source, source);
        assert_eq!(attack.host, START + (beat - 32) * BEAT);
        assert_eq!(attack.consumed, Some(attack.host));
    }
    (beats, attacks)
}

fn kicks() -> impl Iterator<Item = i64> {
    (1..=13).map(|i| START + i * BEAT)
}

#[kithara::test(native)]
fn real_music_phase_queue_measures_twenty_ms_against_host() {
    let (beats, attacks) = queue_control();
    let range = beats[0]..beats[16];
    let pcm = kick_pcm(&range, kicks());
    let deck = Deck {
        profile: Percussion::Kick,
        pcm: &pcm,
        attacks: &attacks,
    };
    let [aligned, shifted] = measure_with_twin(RATE, range.clone(), &beats, [deck; 2]);
    assert!(
        aligned.discriminates_20ms(&shifted),
        "{aligned:?} {shifted:?}"
    );
    let window = &aligned.windows[0];
    assert_eq!(window.frames, range);
    assert_eq!(window.verdict, Verdict::Passed);
    assert_eq!(window.mutual, [0; 13]);
    let twin = &shifted.windows[0];
    assert!(!shifted.complete);
    assert_eq!(twin.verdict, Verdict::Failed);
    assert_eq!(twin.sides[0].offsets, [0; 13]);
    assert_eq!(twin.sides[1].offsets, [DELAY; 13]);
    assert_eq!(twin.mutual, [DELAY; 13]);
    assert_eq!(twin.mutual_p95, Some(960));

    let late = kick_pcm(&range, kicks().map(|at| at + DELAY));
    let both = measure_phase(RATE, range, &beats, &[Deck { pcm: &late, ..deck }; 2]);
    let window = &both.windows[0];
    assert!(!both.complete);
    assert_eq!(window.verdict, Verdict::Failed);
    assert_eq!(window.mutual_p95, Some(0));
    for side in &window.sides {
        assert_eq!(side.offsets, [DELAY; 13]);
    }
}

#[kithara::test(native)]
#[case::half_beat(BEAT / 2, BEAT, 13)]
#[case::one_beat(BEAT, BEAT, 13)]
#[case::two_beats(2 * BEAT, BEAT, 13)]
#[case::half_tempo(0, 2 * BEAT, 7)]
#[case::double_tempo(0, BEAT / 2, 25)]
fn real_music_phase_queue_rejects_shift_or_octave(
    #[case] delay: i64,
    #[case] period: i64,
    #[case] count: i64,
) {
    let (beats, attacks) = queue_control();
    let range = beats[0]..beats[16];
    let hits: Vec<_> = (0..count)
        .map(|i| START + BEAT + delay + i * period)
        .collect();
    let outgoing = kick_pcm(&range, kicks());
    let incoming = kick_pcm(&range, hits.iter().copied());
    let decks = [&outgoing, &incoming].map(|pcm| Deck {
        profile: Percussion::Kick,
        pcm,
        attacks: &attacks,
    });
    let [observed, twin] = measure_with_twin(RATE, range.clone(), &beats, decks);
    let window = &observed.windows[0];
    assert_eq!(window.frames, range);
    assert_eq!(window.sides[0].offsets, [0; 13]);
    assert_eq!(window.sides[1].annotations.len(), attacks.len());
    assert_eq!(window.sides[1].candidates, hits);
    assert!(matches!(window.verdict, Verdict::Indeterminate(_)));
    assert!(!observed.complete);
    assert!(!observed.discriminates_20ms(&twin));
}
