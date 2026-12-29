use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    num::NonZeroU32,
    ops::Range,
    path::Path,
};

use kithara::{
    platform::time::Duration,
    render::bridge::SlotSnapshot,
    signal::{AudioSpec, SourceSpan},
};
use kithara_integration_tests::cochlea::phase::{Attack, Deck, Percussion, measure_phase};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    capture::RATE,
    digest, run,
    windows::{self, Window},
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Notes {
    provenance: String,
    profile: Percussion,
    attacks: Vec<(u64, i64)>,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
struct Slice {
    start: i64,
    end: i64,
    segment: u64,
    origin: Duration,
    words: [u64; 24],
}

impl Slice {
    fn locate(&self, media: Duration) -> Option<i64> {
        let span = SourceSpan::try_from(self.words).ok()?;
        let at = self.origin.checked_add(media)?;
        let mut high = u64::try_from(self.end.checked_sub(self.start)?).ok()?;
        if high > span.output_frames()
            || at < span.position_at(0)?
            || at >= span.position_at(high)?
        {
            return None;
        }
        let mut low = 0;
        while low < high {
            let mid = low + (high - low) / 2;
            if span.position_at(mid)? < at {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        let frame = self.start.checked_add(i64::try_from(low).ok()?)?;
        (frame < self.end).then_some(frame)
    }
}

#[derive(Default, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Trace(VecDeque<Slice>);

impl Trace {
    pub(super) fn record(&mut self, slot: &SlotSnapshot) {
        let mark = slot.mark.expect("validated boundary");
        let source = slot.source.expect("consumed source");
        let count = mark.lane.frame - source.lane_frame;
        if count == 0 {
            return;
        }
        let end = i64::from(mark.session);
        let slice = Slice {
            start: end - i64::try_from(count).expect("consumed chunk"),
            end,
            segment: source.segment.get(),
            origin: source.media_origin.expect("consumed media origin"),
            words: source.source_span.expect("consumed mapping").into(),
        };
        while self
            .0
            .front()
            .is_some_and(|s| s.end < end - 12 * i64::from(RATE))
        {
            self.0.pop_front();
        }
        if let Some(last) = self.0.back_mut()
            && last.start == slice.start
            && last.segment == slice.segment
            && last.origin == slice.origin
            && last.words == slice.words
        {
            last.end = last.end.max(end);
        } else {
            self.0.push_back(slice);
        }
    }

    fn consumed(&self, source: u64, frames: &Range<i64>) -> Option<i64> {
        let spec = AudioSpec::mono(NonZeroU32::new(RATE)?);
        let media = spec.duration_for(source).ok()?;
        let mut mapped = self
            .0
            .iter()
            .filter(|s| s.start < frames.end && s.end > frames.start)
            .filter_map(|s| s.locate(media))
            .filter(|at| frames.contains(at));
        let at = mapped.next()?;
        (mapped.next().is_none()
            && self
                .0
                .iter()
                .filter(|s| s.start <= at && at < s.end)
                .count()
                == 1)
            .then_some(at)
    }

    fn attacks(&self, notes: &Notes, frames: &Range<i64>) -> Vec<Attack> {
        assert!(!notes.provenance.trim().is_empty());
        assert!(
            notes
                .attacks
                .windows(2)
                .all(|p| p[0].0 < p[1].0 && p[0].1 < p[1].1)
        );
        notes
            .attacks
            .iter()
            .map(|&(source, host)| {
                assert!(frames.contains(&host) && host % (i64::from(RATE) / 2) == 0);
                Attack {
                    source,
                    host,
                    consumed: self.consumed(source, frames),
                }
            })
            .collect()
    }
}

pub(super) fn overlap(report: &Value) -> Range<i64> {
    let first = report["start_frames"][1].as_i64().expect("incoming start");
    let end = report["outgoing_end_frame"].as_i64().expect("outgoing end");
    assert!(first >= 0 && first < end);
    first..end
}

fn read_overlap(path: &Path, frames: &Range<i64>) -> Vec<u8> {
    let mut file = File::open(path).expect("captured PCM");
    let offset = u64::try_from(frames.start).expect("start") * 8;
    let size = usize::try_from(frames.end - frames.start).expect("overlap") * 8;
    file.seek(SeekFrom::Start(offset)).expect("PCM seek");
    let mut bytes = vec![0; size];
    file.read_exact(&mut bytes).expect("complete overlap");
    bytes
}

fn store(root: &Path, bytes: &[u8], suffix: &str) -> String {
    let hash = digest(bytes);
    let path = root.join(format!("{hash}.{suffix}"));
    if path.exists() {
        assert_eq!(super::file_digest(&path).expect("existing evidence"), hash);
    } else {
        run::write_bytes(&path, bytes);
    }
    hash
}

pub(super) fn save(
    root: &Path,
    traces: &[Trace; 2],
    replay: &Path,
    report: &Value,
    muted: i64,
) -> Value {
    let mapping = serde_json::to_vec(traces).expect("source traces");
    let incoming = read_overlap(replay, &overlap(report));
    json!({
        "status":"isolated", "muted_since":muted,
        "mapping_sha256":store(root, &mapping, "mapping.json"),
        "incoming_sha256":store(root, &incoming, "incoming.f32le")
    })
}

fn load(root: &Path, hash: &Value, suffix: &str) -> Vec<u8> {
    let hash = hash.as_str().expect("phase digest");
    run::check_hash(hash);
    let bytes = fs::read(root.join(format!("{hash}.{suffix}"))).expect("phase evidence");
    assert_eq!(digest(&bytes), hash);
    bytes
}

fn stereo(bytes: &[u8]) -> Vec<[f32; 2]> {
    let (frames, remainder) = bytes.as_chunks::<8>();
    assert!(remainder.is_empty());
    frames
        .iter()
        .map(|frame| {
            let (left, right) = frame.split_at(4);
            [left, right].map(|channel| {
                let sample = f32::from_le_bytes(channel.try_into().expect("float"));
                assert!(sample.is_finite());
                sample
            })
        })
        .collect()
}

pub(super) fn measure(root: &Path, host: &Value, notes: &[Notes; 2]) -> Vec<Window> {
    let phase = &host["phase"];
    if phase["status"] != "isolated" || host["limiter_reduction_db"] != 0.0 {
        return Vec::new();
    }
    let frames = overlap(host);
    if !phase["muted_since"]
        .as_i64()
        .is_some_and(|at| (0..=frames.start).contains(&at))
    {
        return Vec::new();
    }
    let mapping = load(root, &phase["mapping_sha256"], "mapping.json");
    let traces: [Trace; 2] = serde_json::from_slice(&mapping).expect("consumed traces");
    let attacks = [0, 1].map(|i| traces[i].attacks(&notes[i], &frames));
    let hash = host["pcm_sha256"].as_str().expect("verified Master digest");
    let mut outgoing = stereo(&read_overlap(&root.join(format!("{hash}.f32le")), &frames));
    let incoming = stereo(&load(root, &phase["incoming_sha256"], "incoming.f32le"));
    assert_eq!(outgoing.len(), incoming.len());
    if outgoing.iter().flatten().all(|&sample| sample == 0.0) {
        return Vec::new();
    }
    for (mix, solo) in outgoing.iter_mut().zip(&incoming) {
        mix[0] -= solo[0];
        mix[1] -= solo[1];
    }
    let pcm = [outgoing, incoming];
    let decks = [0, 1].map(|i| Deck {
        profile: notes[i].profile,
        pcm: &pcm[i],
        attacks: &attacks[i],
    });
    let beats = windows::beats(RATE, &frames);
    measure_phase(RATE, frames, &beats, &decks)
        .windows
        .into_iter()
        .map(|window| Window {
            sample_rate: RATE,
            oracle: serde_json::to_value(window).expect("native phase window"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::panic::catch_unwind;

    use kithara::{
        render::{LaneFrame, bridge::SlotMark},
        signal::{AudioChunkInfo, SegmentId, SessionFrame},
    };

    use super::{
        Duration, NonZeroU32, Notes, Percussion, RATE, SlotSnapshot, SourceSpan, Trace, Value, fs,
        json, measure, save, store, windows,
    };

    fn trace() -> Trace {
        let rate = NonZeroU32::new(RATE).expect("sample rate");
        let span = SourceSpan::new(1_200, 385_200, rate, 384_000).expect("identity");
        let source = AudioChunkInfo {
            segment: SegmentId::FIRST,
            frames: 384_000,
            media_origin: Some(Duration::from_millis(25)),
            source_span: Some(span),
            ..AudioChunkInfo::default()
        };
        let mut trace = Trace::default();
        for frame in [192_000, 384_000, 384_000] {
            let slot = SlotSnapshot {
                mark: Some(SlotMark {
                    session: SessionFrame::new(i64::try_from(frame).expect("positive frame")),
                    lane: LaneFrame {
                        segment: source.segment,
                        frame,
                    },
                    position: span.position_at(frame).expect("covered"),
                }),
                source: Some(source),
                ..SlotSnapshot::default()
            };
            trace.record(&slot);
        }
        trace
    }

    #[kithara::test]
    fn mapping_requires_one_consumed_owner_inside_the_overlap() {
        let mut mapping = trace();
        let range = 24_000..384_000;
        assert_eq!(mapping.0.len(), 1);
        assert_eq!(mapping.consumed(23_999, &range), None);
        assert_eq!(mapping.consumed(24_000, &range), Some(24_000));
        assert_eq!(mapping.consumed(384_000, &range), None);
        mapping.0.extend(trace().0);
        assert_eq!(mapping.consumed(24_000, &range), None);
    }

    #[kithara::test(native, flash(false), timeout(Long))]
    fn isolated_pcm_and_consumed_mapping_determine_the_verdict() {
        let dir = tempfile::tempdir().expect("phase controls");
        let root = dir.path();
        let pcm = crate::controls::backbeats();
        let bytes = |scale: f32| {
            pcm.iter()
                .flatten()
                .flat_map(|sample| (sample * scale).to_le_bytes())
                .collect::<Vec<_>>()
        };
        let solo = root.join("replay");
        fs::write(&solo, bytes(1.0)).expect("solo PCM");
        let mut host = json!({
            "start_frames":[0,0],"outgoing_end_frame":384000,
            "limiter_reduction_db":0.0, "pcm_sha256":store(root, &bytes(2.0), "f32le")
        });
        let notes = [0, 1].map(|_| Notes {
            provenance: "synthetic backbeat".into(),
            profile: Percussion::Backbeat,
            attacks: (1_u32..16)
                .step_by(2)
                .map(|beat| (u64::from(beat) * 24_000, i64::from(beat) * 24_000))
                .collect(),
        });
        let score = |host: &Value| windows::score(&measure(root, host, &notes));
        host["phase"] = save(root, &[trace(), trace()], &solo, &host, 0);
        assert_eq!(score(&host)["status"], "passed");
        let mut late = host.clone();
        late["phase"]["muted_since"] = json!(1);
        assert_eq!(score(&late)["status"], "indeterminate");
        let mut silent = host.clone();
        silent["pcm_sha256"] = json!(store(root, &bytes(0.0), "f32le"));
        assert_eq!(score(&silent)["status"], "indeterminate");
        host["phase"] = save(root, &[trace(), Trace::default()], &solo, &host, 0);
        assert_eq!(score(&host)["status"], "indeterminate");
        for (field, suffix) in [
            ("incoming_sha256", "incoming.f32le"),
            ("mapping_sha256", "mapping.json"),
        ] {
            let hash = host["phase"][field].as_str().expect("sidecar");
            let path = root.join(format!("{hash}.{suffix}"));
            let original = fs::read(&path).expect("sidecar");
            fs::write(&path, b"tampered").expect("replace");
            assert!(catch_unwind(|| score(&host)).is_err());
            fs::write(path, original).expect("restore");
        }
    }
}
