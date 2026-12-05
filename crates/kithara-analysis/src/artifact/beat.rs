use kithara_platform::sync::Arc;
use num_traits::ToPrimitive;

use crate::{
    blob::{self, Blob, BlobError, MAX_PREALLOC, Reader, Writer},
    consts,
};

/// One artifact marker: its source frame, and the confidence the detector
/// reported for it - `None` where analysis placed it by extrapolation and no
/// detector saw it.
pub(crate) type MarkedBeat = (u64, Option<f32>);

/// One private tempo-fit region retained by the versioned artifact codec.
///
/// This is an analyzer result, not a `kithara-warp` map or render plan.
#[derive(Debug, Clone, Copy, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(get, vis = "pub(crate)")]
pub(crate) struct FitRegion {
    ratio_correction: f64,
    end_frame: u64,
    start_frame: u64,
}

impl FitRegion {
    pub(crate) const fn new(start_frame: u64, end_frame: u64, ratio_correction: f64) -> Self {
        Self {
            ratio_correction,
            end_frame,
            start_frame,
        }
    }
}

/// Cleaned beat-analysis artifact for one track.
///
/// All positions use source frames (`AudioChunkInfo.frame_offset` space),
/// never output, host-rate, or stretched time. This value carries no live grid
/// identity or revision; those belong to `kithara-warp::BeatGrid` implementors.
#[derive(Debug, Clone, PartialEq, fieldwork::Fieldwork)]
#[non_exhaustive]
#[fieldwork(opt_in, get)]
pub struct BeatArtifact {
    #[field(get)]
    beat_confidence: Arc<[Option<f32>]>,
    #[field(get)]
    beats: Arc<[u64]>,
    #[field(get)]
    downbeat_confidence: Arc<[Option<f32>]>,
    #[field(get)]
    downbeats: Arc<[u64]>,
    regions: Vec<FitRegion>,
    #[field(get, copy)]
    bpm: f64,
}

impl BeatArtifact {
    /// Constructs an artifact from already-cleaned detector facts.
    ///
    /// Markers arrive paired with their confidence so the two cannot be
    /// handed over misaligned: consumers never see two lists to reconcile.
    /// Confidence is canonicalized to the nearest normalized u16 value.
    /// Non-finite confidence is zero; finite values are clamped to [0, 1].
    #[must_use]
    pub fn new(
        bpm: f64,
        beats: Vec<(u64, Option<f32>)>,
        downbeats: Vec<(u64, Option<f32>)>,
    ) -> Self {
        Self::with_regions(bpm, beats, downbeats, Vec::new())
    }

    #[cfg(any(test, feature = "analysis-beat"))]
    pub(crate) fn regions(&self) -> &[FitRegion] {
        &self.regions
    }

    pub(crate) fn with_regions(
        bpm: f64,
        beats: Vec<MarkedBeat>,
        downbeats: Vec<MarkedBeat>,
        regions: Vec<FitRegion>,
    ) -> Self {
        let beat_confidence = Arc::from_iter(
            beats
                .iter()
                .map(|(_, confidence)| confidence.map(canonical_confidence)),
        );
        let beats = Arc::from_iter(beats.into_iter().map(|(frame, _)| frame));
        let downbeat_confidence = Arc::from_iter(
            downbeats
                .iter()
                .map(|(_, confidence)| confidence.map(canonical_confidence)),
        );
        let downbeats = Arc::from_iter(downbeats.into_iter().map(|(frame, _)| frame));
        Self {
            beat_confidence,
            beats,
            downbeat_confidence,
            downbeats,
            regions,
            bpm,
        }
    }

    /// Appends the versioned artifact encoding to caller-owned storage.
    pub fn write_to(&self, out: &mut Vec<u8>) {
        blob::write_to(self, out);
    }
}

impl TryFrom<&[u8]> for BeatArtifact {
    type Error = BlobError;

    fn try_from(bytes: &[u8]) -> Result<Self, BlobError> {
        blob::from_bytes(bytes)
    }
}

impl Blob for BeatArtifact {
    const VERSION: u32 = consts::VERSION;

    fn decode(r: &mut Reader<'_>) -> Result<Self, BlobError> {
        let bpm = read_finite(r)?;
        let beats = read_marks(r)?;
        let downbeats = read_marks(r)?;
        let region_count = r.read_count(24)?;
        let mut regions: Vec<FitRegion> = Vec::with_capacity(region_count.min(MAX_PREALLOC));
        for _ in 0..region_count {
            regions.push(FitRegion::new(
                r.read_u64()?,
                r.read_u64()?,
                read_finite(r)?,
            ));
        }
        Ok(Self::with_regions(bpm, beats, downbeats, regions))
    }

    fn encode(&self, w: &mut Writer<'_>) {
        w.write_f64(self.bpm);
        write_marks(w, &self.beats, &self.beat_confidence);
        write_marks(w, &self.downbeats, &self.downbeat_confidence);
        w.write_len(self.regions.len());
        for region in &self.regions {
            w.write_u64(region.start_frame());
            w.write_u64(region.end_frame());
            w.write_f64(region.ratio_correction());
        }
    }
}

fn read_finite(r: &mut Reader<'_>) -> Result<f64, BlobError> {
    let value = r.read_f64()?;
    if value.is_finite() {
        Ok(value)
    } else {
        Err(BlobError::Corrupt)
    }
}

fn canonical_confidence(value: f32) -> f32 {
    f32::from(quantized_confidence(value)) / f32::from(u16::MAX)
}

fn quantized_confidence(value: f32) -> u16 {
    if !value.is_finite() {
        return 0;
    }
    (value.clamp(0.0, 1.0) * f32::from(u16::MAX))
        .round()
        .to_u16()
        .unwrap_or(0)
}

fn write_marks(w: &mut Writer<'_>, frames: &[u64], confidence: &[Option<f32>]) {
    w.write_varint(frames.len() as u64);
    let mut previous = 0;
    for &frame in frames {
        w.write_varint(frame.wrapping_sub(previous));
        previous = frame;
    }
    for chunk in confidence.chunks(8) {
        let flags = chunk.iter().enumerate().fold(0, |flags, (bit, value)| {
            flags | (u8::from(value.is_some()) << bit)
        });
        w.write_u8(flags);
    }
    for value in confidence.iter().flatten() {
        w.write_u16(quantized_confidence(*value));
    }
}

fn read_marks(r: &mut Reader<'_>) -> Result<Vec<MarkedBeat>, BlobError> {
    let count = usize::try_from(r.read_varint()?).map_err(|_| BlobError::Corrupt)?;
    if count > r.remaining() {
        return Err(BlobError::Corrupt);
    }
    let mut out: Vec<MarkedBeat> = Vec::with_capacity(count.min(MAX_PREALLOC));
    let mut previous = 0u64;
    for index in 0..count {
        let delta = r.read_varint()?;
        let frame = previous.checked_add(delta).ok_or(BlobError::Corrupt)?;
        if index > 0 && delta == 0 {
            return Err(BlobError::Corrupt);
        }
        out.push((frame, None));
        previous = frame;
    }
    let flags = r.read_slice(count.div_ceil(8))?;
    if !count.is_multiple_of(8) && flags.last().is_some_and(|byte| byte >> (count % 8) != 0) {
        return Err(BlobError::Corrupt);
    }
    for (index, (_, confidence)) in out.iter_mut().enumerate() {
        if flags[index / 8] & (1 << (index % 8)) != 0 {
            *confidence = Some(f32::from(r.read_u16()?) / f32::from(u16::MAX));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod bytes_tests {
    use kithara_platform::sync::Arc;
    use kithara_test_utils::kithara;

    use super::{BeatArtifact, BlobError, FitRegion};
    use crate::{blob::to_bytes, consts};

    fn sample() -> BeatArtifact {
        BeatArtifact::with_regions(
            123.5,
            // A mix on purpose: the codec must carry both a detected
            // confidence and the absence of one.
            vec![
                (0, Some(0.9)),
                (22_050, Some(0.5)),
                (44_100, None),
                (66_150, Some(0.75)),
            ],
            vec![(0, Some(0.9)), (88_200, None)],
            vec![
                FitRegion::new(0, 88_200, 1.02),
                FitRegion::new(88_200, 176_400, 0.98),
            ],
        )
    }

    #[kithara::test]
    fn round_trips() {
        let artifact = sample();
        let bytes = to_bytes(&artifact);
        let back = BeatArtifact::try_from(bytes.as_slice()).expect("valid blob round-trips");
        assert_eq!(back, artifact);
    }

    #[kithara::test]
    fn invalid_confidences_are_uncertain_and_finite_values_are_clamped() {
        for (value, expected) in [
            (-0.1, 0.0),
            (f32::NEG_INFINITY, 0.0),
            (f32::NAN, 0.0),
            (f32::INFINITY, 0.0),
            (1.5, 1.0),
        ] {
            let artifact = BeatArtifact::new(120.0, vec![(0, Some(value))], vec![(0, Some(value))]);
            assert_eq!(artifact.beat_confidence()[0], Some(expected));
            assert_eq!(artifact.downbeat_confidence()[0], Some(expected));
        }
    }

    #[kithara::test]
    fn compact_v1_marks_use_deltas_and_a_presence_bitmap() {
        let artifact = BeatArtifact::new(
            120.0,
            (0..512)
                .map(|i| (i * 24_000, (i % 3 != 0).then_some(1.0)))
                .collect(),
            Vec::new(),
        );
        let bytes = to_bytes(&artifact);
        assert_eq!(consts::VERSION, 1);
        assert!(bytes.len() < 3_000, "{}", bytes.len());
        assert_eq!(BeatArtifact::try_from(bytes.as_slice()).unwrap(), artifact);
    }

    #[kithara::test]
    fn frozen_v2_fixture_is_refused() {
        assert!(matches!(
            BeatArtifact::try_from(consts::V2_FIXTURE),
            Err(BlobError::Version {
                found: 2,
                expected: 1
            })
        ));
    }

    #[kithara::test]
    fn clone_shares_immutable_marker_storage() {
        let artifact = sample();
        let cloned = artifact.clone();

        assert!(Arc::ptr_eq(&artifact.beats, &cloned.beats));
        assert!(Arc::ptr_eq(
            &artifact.beat_confidence,
            &cloned.beat_confidence
        ));
        assert!(Arc::ptr_eq(&artifact.downbeats, &cloned.downbeats));
        assert!(Arc::ptr_eq(
            &artifact.downbeat_confidence,
            &cloned.downbeat_confidence
        ));
    }

    #[kithara::test]
    fn degraded_grid_round_trips() {
        let artifact = BeatArtifact::new(0.0, Vec::new(), Vec::new());
        let bytes = to_bytes(&artifact);
        let back = BeatArtifact::try_from(bytes.as_slice()).expect("empty blob round-trips");
        assert_eq!(back, artifact);
    }

    #[kithara::test]
    fn rejects_wrong_version() {
        let mut bytes = to_bytes(&sample());
        bytes[0] = bytes[0].wrapping_add(1);
        assert!(matches!(
            BeatArtifact::try_from(bytes.as_slice()),
            Err(BlobError::Version { .. })
        ));
    }

    #[kithara::test]
    fn confidence_quantization_is_bounded_and_reserved_bits_are_refused() {
        let artifact = BeatArtifact::new(120.0, vec![(0, Some(0.9))], Vec::new());
        let stored = artifact.beat_confidence()[0].unwrap();
        assert!((stored - 0.9).abs() <= 0.5 / f32::from(u16::MAX));
        let mut bytes = to_bytes(&artifact);
        // u32 version, f64 BPM, one-byte count and one-byte frame delta.
        bytes[14] |= 0x80;
        assert!(matches!(
            BeatArtifact::try_from(bytes.as_slice()),
            Err(BlobError::Corrupt)
        ));
    }

    #[kithara::test]
    fn rejects_corrupt_blobs() {
        let corrupt =
            |bytes: &[u8]| matches!(BeatArtifact::try_from(bytes), Err(BlobError::Corrupt));
        assert!(corrupt(&[0, 0]), "shorter than the version header");

        let mut truncated = to_bytes(&sample());
        truncated.pop();
        assert!(corrupt(&truncated), "truncated body");

        let mut trailing = to_bytes(&sample());
        trailing.push(0);
        assert!(corrupt(&trailing), "trailing garbage");
    }
}
