use std::{
    num::{NonZeroU32, NonZeroU64},
    ops::Range,
};

use bytes::{BufMut, Bytes, BytesMut};
use kithara_platform::time::Duration;
use kithara_signal::FrameCoverage;

use crate::{
    AnalysisFingerprint, AnalysisProgress, TrackAnalysis,
    archive::{AnalysisFileError, AnalysisFilePatch, AnalysisFileUpdate, AnalysisFileWrite},
    blob::{MAX_PREALLOC, Reader, Writer},
};

pub(super) mod consts {
    pub(in crate::archive) const FINGERPRINT_MAX: usize = 1024;
    pub(in crate::archive) const INDEX_ENTRY_LEN: usize = 1;
    pub(in crate::archive) const HEADER_FIELDS_LEN: usize = 92;
}

/// Immutable identity and fixed-chunk layout of one analysis file.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct AnalysisFileSpec {
    fingerprint: AnalysisFingerprint,
    source_sample_rate: NonZeroU32,
    chunk_frames: NonZeroU64,
    extent: u64,
}

impl AnalysisFileSpec {
    /// Define the exact axis, extent, chunk size, and analyzer fingerprints.
    ///
    /// # Errors
    ///
    /// Returns a typed size/configuration error when the tag directory or index
    /// cannot represent the supplied values.
    pub fn new(
        source_sample_rate: NonZeroU32,
        extent: u64,
        chunk_frames: NonZeroU64,
        fingerprint: AnalysisFingerprint,
    ) -> Result<Self, AnalysisFileError> {
        validate_fingerprint(&fingerprint)?;
        let spec = Self {
            fingerprint,
            source_sample_rate,
            chunk_frames,
            extent,
        };
        spec.layout()?;
        Ok(spec)
    }

    #[must_use]
    pub const fn chunk_frames(&self) -> NonZeroU64 {
        self.chunk_frames
    }

    #[must_use]
    pub const fn extent(&self) -> u64 {
        self.extent
    }

    #[must_use]
    pub const fn fingerprint(&self) -> &AnalysisFingerprint {
        &self.fingerprint
    }

    /// Derive a file identity from a snapshot once its extent is known.
    ///
    /// # Errors
    ///
    /// Returns [`AnalysisFileError::UnknownExtent`] for a progressive snapshot
    /// whose fixed index cannot yet be sized.
    pub fn for_analysis(
        analysis: &TrackAnalysis,
        chunk_frames: NonZeroU64,
    ) -> Result<Self, AnalysisFileError> {
        let extent = analysis.extent().ok_or(AnalysisFileError::UnknownExtent)?;
        Self::new(
            analysis.source_sample_rate(),
            extent,
            chunk_frames,
            analysis.fingerprint().clone(),
        )
    }

    fn layout(&self) -> Result<Layout, AnalysisFileError> {
        let chunk_count = self.extent.div_ceil(self.chunk_frames.get());
        let count = usize::try_from(chunk_count).map_err(|_| AnalysisFileError::TooLarge)?;
        if count > MAX_PREALLOC {
            return Err(AnalysisFileError::TooLarge);
        }
        let index_bytes = count
            .checked_mul(consts::INDEX_ENTRY_LEN)
            .ok_or(AnalysisFileError::TooLarge)?;
        let header_len = header_len(&self.fingerprint);
        let payload_offset = header_len
            .checked_add(index_bytes)
            .ok_or(AnalysisFileError::TooLarge)?;
        Ok(Layout {
            chunk_count,
            index_offset: u64::try_from(header_len).map_err(|_| AnalysisFileError::TooLarge)?,
            payload_offset: u64::try_from(payload_offset)
                .map_err(|_| AnalysisFileError::TooLarge)?,
        })
    }

    /// Whether the stored frame count exactly matches a configured wall-clock
    /// chunk duration on the stored source-rate axis.
    #[must_use]
    pub fn matches_chunk_duration(&self, duration: Duration) -> bool {
        u128::from(self.chunk_frames.get()) * 1_000_000_000
            == u128::from(self.source_sample_rate.get()) * duration.as_nanos()
    }

    #[must_use]
    pub const fn source_sample_rate(&self) -> NonZeroU32 {
        self.source_sample_rate
    }
}

/// Parsed indexed analysis file and its latest complete snapshot payload.
#[derive(Debug)]
#[non_exhaustive]
pub struct AnalysisFile {
    spec: AnalysisFileSpec,
    latest: AnalysisProgress,
    header: Header,
    index: Vec<IndexEntry>,
}

impl AnalysisFile {
    /// Build the streaming update that creates a new indexed file.
    ///
    /// # Errors
    ///
    /// Returns a typed configuration, size, or payload encoding error.
    pub fn create(
        spec: &AnalysisFileSpec,
        progress: &AnalysisProgress,
    ) -> Result<AnalysisFileUpdate, AnalysisFileError> {
        build_update(spec, None, progress)
    }

    #[must_use]
    pub const fn latest(&self) -> &AnalysisProgress {
        &self.latest
    }

    /// Parse a committed file and derive its source axis and fixed layout from
    /// the validated header.
    ///
    /// # Errors
    ///
    /// Accepts a stored fingerprint whose tags sit in `expected_fingerprint`,
    /// as a narrowed pass writes. Rejects any other mismatch, invalid bounds,
    /// overflow, malformed index entries, or inconsistent header/index payload.
    pub fn parse(
        bytes: &[u8],
        expected_fingerprint: &AnalysisFingerprint,
    ) -> Result<Self, AnalysisFileError> {
        let header = Header::decode(bytes)?;
        if !serves(&header.fingerprint, expected_fingerprint) {
            return Err(AnalysisFileError::Config);
        }
        let spec = AnalysisFileSpec::new(
            header.source_sample_rate,
            header.extent,
            header.chunk_frames,
            header.fingerprint.clone(),
        )?;
        let layout = spec.layout()?;
        header.validate(layout, bytes.len())?;

        let index = Self::read_index(&header, bytes)?;
        let latest = Self::read_latest(&header, bytes, &spec)?;
        validate_index_coverage(&spec, &index, latest.analysis())?;
        Ok(Self {
            spec,
            latest,
            header,
            index,
        })
    }

    fn read_index(header: &Header, bytes: &[u8]) -> Result<Vec<IndexEntry>, AnalysisFileError> {
        let index_start =
            usize::try_from(header.index_offset).map_err(|_| AnalysisFileError::Corrupt)?;
        let index_end =
            usize::try_from(header.payload_offset).map_err(|_| AnalysisFileError::Corrupt)?;
        let index_bytes = bytes
            .get(index_start..index_end)
            .ok_or(AnalysisFileError::Corrupt)?;
        let count = usize::try_from(header.chunk_count).map_err(|_| AnalysisFileError::Corrupt)?;
        if index_bytes.len() != count.saturating_mul(consts::INDEX_ENTRY_LEN) {
            return Err(AnalysisFileError::Corrupt);
        }

        let mut index: Vec<IndexEntry> = Vec::with_capacity(count);
        for raw in index_bytes.as_chunks::<{ consts::INDEX_ENTRY_LEN }>().0 {
            let entry = IndexEntry::decode(raw)?;
            index.push(entry);
        }
        Ok(index)
    }

    fn read_latest(
        header: &Header,
        bytes: &[u8],
        spec: &AnalysisFileSpec,
    ) -> Result<AnalysisProgress, AnalysisFileError> {
        let latest_start = usize::try_from(header.latest_payload_offset)
            .map_err(|_| AnalysisFileError::Corrupt)?;
        let latest_end = usize::try_from(
            header
                .latest_payload_offset
                .checked_add(header.latest_payload_len)
                .ok_or(AnalysisFileError::Corrupt)?,
        )
        .map_err(|_| AnalysisFileError::Corrupt)?;
        let payload = bytes
            .get(latest_start..latest_end)
            .ok_or(AnalysisFileError::Corrupt)?;
        let latest = AnalysisProgress::try_from((payload, spec.fingerprint()))?;
        let analysis = latest.analysis();
        if validate_analysis(spec, analysis).is_err() {
            return Err(AnalysisFileError::Corrupt);
        }
        if analysis.revision() != header.latest_revision || analysis.is_settled() != header.settled
        {
            return Err(AnalysisFileError::Corrupt);
        }
        if latest
            .resume_meta()
            .is_some_and(|(chunk_frames, _)| chunk_frames != spec.chunk_frames)
        {
            return Err(AnalysisFileError::Corrupt);
        }
        Ok(latest)
    }

    #[must_use]
    pub const fn spec(&self) -> &AnalysisFileSpec {
        &self.spec
    }

    /// Build a replacement generation with a newer complete snapshot payload.
    /// Already-filled chunk entries remain unchanged; the single payload slot
    /// is replaced and truncated to its new exact length.
    ///
    /// # Errors
    ///
    /// Rejects stale revisions, coverage regression, or configuration drift.
    pub fn update(
        &self,
        progress: &AnalysisProgress,
    ) -> Result<AnalysisFileUpdate, AnalysisFileError> {
        build_update(&self.spec, Some(self), progress)
    }
}

impl From<AnalysisFile> for AnalysisProgress {
    fn from(file: AnalysisFile) -> Self {
        file.latest
    }
}

#[derive(Clone, Copy)]
struct Layout {
    chunk_count: u64,
    index_offset: u64,
    payload_offset: u64,
}

#[derive(Clone, Debug)]
struct Header {
    fingerprint: AnalysisFingerprint,
    source_sample_rate: NonZeroU32,
    chunk_frames: NonZeroU64,
    settled: bool,
    chunk_count: u64,
    extent: u64,
    index_offset: u64,
    latest_payload_len: u64,
    latest_payload_offset: u64,
    latest_revision: u64,
    payload_end: u64,
    payload_offset: u64,
}

struct HeaderIdentity {
    settled: bool,
    latest_revision: u64,
}

struct HeaderGeometry {
    source_sample_rate: NonZeroU32,
    extent: u64,
    chunk_frames: NonZeroU64,
    chunk_count: u64,
}

struct HeaderOffsets {
    index_offset: u64,
    payload_offset: u64,
    payload_end: u64,
    latest_payload_offset: u64,
    latest_payload_len: u64,
}

impl Header {
    fn base(spec: &AnalysisFileSpec, layout: Layout) -> Self {
        Self {
            settled: false,
            latest_revision: 0,
            source_sample_rate: spec.source_sample_rate,
            extent: spec.extent,
            chunk_frames: spec.chunk_frames,
            chunk_count: layout.chunk_count,
            index_offset: layout.index_offset,
            payload_offset: layout.payload_offset,
            payload_end: layout.payload_offset,
            latest_payload_offset: layout.payload_offset,
            latest_payload_len: 0,
            fingerprint: spec.fingerprint.clone(),
        }
    }

    fn decode(bytes: &[u8]) -> Result<Self, AnalysisFileError> {
        let mut reader = Reader::new(bytes);
        let identity = read_header_identity(&mut reader)?;
        let geometry = read_header_geometry(&mut reader)?;
        let offsets = read_header_offsets(&mut reader)?;
        let fingerprint = read_fingerprints(&mut reader).map_err(|_| AnalysisFileError::Corrupt)?;
        let index_offset =
            usize::try_from(offsets.index_offset).map_err(|_| AnalysisFileError::Corrupt)?;
        if bytes.len() - reader.remaining() != index_offset {
            return Err(AnalysisFileError::Corrupt);
        }
        Ok(Self {
            settled: identity.settled,
            latest_revision: identity.latest_revision,
            source_sample_rate: geometry.source_sample_rate,
            extent: geometry.extent,
            chunk_frames: geometry.chunk_frames,
            chunk_count: geometry.chunk_count,
            index_offset: offsets.index_offset,
            payload_offset: offsets.payload_offset,
            payload_end: offsets.payload_end,
            latest_payload_offset: offsets.latest_payload_offset,
            latest_payload_len: offsets.latest_payload_len,
            fingerprint,
        })
    }

    fn encode(&self) -> Result<Bytes, AnalysisFileError> {
        let mut out = BytesMut::with_capacity(header_len(&self.fingerprint));
        out.extend_from_slice(b"KAF\0");
        out.put_u16_le(1);
        out.put_u16_le(0);
        out.put_u8(u8::from(self.settled));
        out.extend_from_slice(&[0; 3]);
        push_u64(&mut out, self.latest_revision);
        push_u32(&mut out, self.source_sample_rate.get());
        out.extend_from_slice(&[0; 4]);
        push_u64(&mut out, self.extent);
        push_u64(&mut out, self.chunk_frames.get());
        push_u64(&mut out, self.chunk_count);
        push_u64(&mut out, self.index_offset);
        push_u64(&mut out, self.payload_offset);
        push_u64(&mut out, self.payload_end);
        push_u64(&mut out, self.latest_payload_offset);
        push_u64(&mut out, self.latest_payload_len);
        let mut directory = Vec::new();
        let mut writer = Writer::new(&mut directory);
        let tags = tags(&self.fingerprint);
        writer.write_u8(
            u8::try_from(tags.iter().filter(|(_, tag)| tag.is_some()).count())
                .map_err(|_| AnalysisFileError::TooLarge)?,
        );
        for (id, tag) in tags {
            if let Some(tag) = tag {
                writer.write_u8(id);
                writer.write_str(tag)?;
            }
        }
        out.extend_from_slice(&directory);
        if out.len() != header_len(&self.fingerprint) {
            return Err(AnalysisFileError::Corrupt);
        }
        Ok(out.freeze())
    }

    fn validate(&self, layout: Layout, byte_len: usize) -> Result<(), AnalysisFileError> {
        if self.chunk_count != layout.chunk_count
            || self.index_offset != layout.index_offset
            || self.payload_offset != layout.payload_offset
        {
            return Err(AnalysisFileError::Corrupt);
        }
        let byte_len = u64::try_from(byte_len).map_err(|_| AnalysisFileError::Corrupt)?;
        let latest_end = self
            .latest_payload_offset
            .checked_add(self.latest_payload_len)
            .ok_or(AnalysisFileError::Corrupt)?;
        if self.payload_end != byte_len
            || self.payload_end < self.payload_offset
            || self.latest_payload_len == 0
            || self.latest_payload_offset != self.payload_offset
            || latest_end != self.payload_end
        {
            return Err(AnalysisFileError::Corrupt);
        }
        Ok(())
    }
}

fn read_header_identity(reader: &mut Reader<'_>) -> Result<HeaderIdentity, AnalysisFileError> {
    reader
        .read_header(*b"KAF\0", 0)
        .map_err(|error| match error {
            crate::BlobError::Version { found, expected } => {
                AnalysisFileError::Version { found, expected }
            }
            _ => AnalysisFileError::Corrupt,
        })?;
    let settled = reader.read_bool().map_err(|_| AnalysisFileError::Corrupt)?;
    if reader
        .read_array::<3>()
        .map_err(|_| AnalysisFileError::Corrupt)?
        != [0; 3]
    {
        return Err(AnalysisFileError::Corrupt);
    }
    let latest_revision = reader.read_u64().map_err(|_| AnalysisFileError::Corrupt)?;
    Ok(HeaderIdentity {
        settled,
        latest_revision,
    })
}

fn read_header_geometry(reader: &mut Reader<'_>) -> Result<HeaderGeometry, AnalysisFileError> {
    let source_sample_rate =
        NonZeroU32::new(reader.read_u32().map_err(|_| AnalysisFileError::Corrupt)?)
            .ok_or(AnalysisFileError::Corrupt)?;
    if reader
        .read_array::<4>()
        .map_err(|_| AnalysisFileError::Corrupt)?
        != [0; 4]
    {
        return Err(AnalysisFileError::Corrupt);
    }
    let extent = reader.read_u64().map_err(|_| AnalysisFileError::Corrupt)?;
    let chunk_frames = NonZeroU64::new(reader.read_u64().map_err(|_| AnalysisFileError::Corrupt)?)
        .ok_or(AnalysisFileError::Corrupt)?;
    let chunk_count = reader.read_u64().map_err(|_| AnalysisFileError::Corrupt)?;
    Ok(HeaderGeometry {
        source_sample_rate,
        extent,
        chunk_frames,
        chunk_count,
    })
}

fn read_header_offsets(reader: &mut Reader<'_>) -> Result<HeaderOffsets, AnalysisFileError> {
    Ok(HeaderOffsets {
        index_offset: reader.read_u64().map_err(|_| AnalysisFileError::Corrupt)?,
        payload_offset: reader.read_u64().map_err(|_| AnalysisFileError::Corrupt)?,
        payload_end: reader.read_u64().map_err(|_| AnalysisFileError::Corrupt)?,
        latest_payload_offset: reader.read_u64().map_err(|_| AnalysisFileError::Corrupt)?,
        latest_payload_len: reader.read_u64().map_err(|_| AnalysisFileError::Corrupt)?,
    })
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct IndexEntry(bool);

impl IndexEntry {
    fn decode(bytes: &[u8]) -> Result<Self, AnalysisFileError> {
        let mut reader = Reader::new(bytes);
        let entry = Self(reader.read_bool().map_err(|_| AnalysisFileError::Corrupt)?);
        reader.finish().map_err(|_| AnalysisFileError::Corrupt)?;
        Ok(entry)
    }

    fn encode(self) -> [u8; consts::INDEX_ENTRY_LEN] {
        [u8::from(self.0)]
    }

    const fn is_empty(self) -> bool {
        !self.0
    }
}

fn build_update(
    spec: &AnalysisFileSpec,
    existing: Option<&AnalysisFile>,
    progress: &AnalysisProgress,
) -> Result<AnalysisFileUpdate, AnalysisFileError> {
    let analysis = progress.analysis();
    validate_analysis(spec, analysis)?;
    progress.validate_resume()?;
    if progress
        .resume_meta()
        .is_some_and(|(chunk_frames, _)| chunk_frames != spec.chunk_frames)
    {
        return Err(AnalysisFileError::Config);
    }
    let layout = spec.layout()?;
    let (mut header, index, initial) = if let Some(file) = existing {
        let (header, index) = state_for_update(file, analysis)?;
        (header, index, None)
    } else {
        let header = Header::base(spec, layout);
        let count = usize::try_from(layout.chunk_count).map_err(|_| AnalysisFileError::TooLarge)?;
        let index: Vec<IndexEntry> = vec![IndexEntry::default(); count];
        let mut initial = BytesMut::from(header.encode()?.as_ref());
        let initial_len =
            usize::try_from(layout.payload_offset).map_err(|_| AnalysisFileError::TooLarge)?;
        initial.resize(initial_len, 0);
        (header, index, Some(initial.freeze()))
    };

    let mut payload = Vec::new();
    progress.write_to(&mut payload)?;
    let payload_len = u64::try_from(payload.len()).map_err(|_| AnalysisFileError::TooLarge)?;
    let payload_offset = layout.payload_offset;
    let final_len = payload_offset
        .checked_add(payload_len)
        .ok_or(AnalysisFileError::TooLarge)?;
    let mut patches = index_patches(spec, layout, &index, analysis)?;

    header.settled = analysis.is_settled();
    header.latest_revision = analysis.revision();
    header.payload_end = final_len;
    header.latest_payload_offset = payload_offset;
    header.latest_payload_len = payload_len;
    patches.push(AnalysisFilePatch::new(0, header.encode()?));

    Ok(AnalysisFileUpdate::new(
        initial,
        AnalysisFileWrite::new(payload_offset, Bytes::from(payload)),
        patches,
        final_len,
    ))
}

fn state_for_update(
    file: &AnalysisFile,
    analysis: &TrackAnalysis,
) -> Result<(Header, Vec<IndexEntry>), AnalysisFileError> {
    if analysis.revision() <= file.header.latest_revision {
        return Err(AnalysisFileError::StaleRevision {
            stored: file.header.latest_revision,
            incoming: analysis.revision(),
        });
    }
    if file.header.settled && !analysis.is_settled() {
        return Err(AnalysisFileError::Config);
    }
    Ok((file.header.clone(), file.index.clone()))
}

fn index_patches(
    spec: &AnalysisFileSpec,
    layout: Layout,
    index: &[IndexEntry],
    analysis: &TrackAnalysis,
) -> Result<Vec<AnalysisFilePatch>, AnalysisFileError> {
    let entry = IndexEntry(true);
    let mut patches: Vec<AnalysisFilePatch> = Vec::new();
    for (index_position, held) in index.iter().copied().enumerate() {
        let id = u64::try_from(index_position).map_err(|_| AnalysisFileError::TooLarge)?;
        let range = chunk_range(spec, id)?;
        let covered = analysis.coverage().covers(&range);
        if !held.is_empty() && !covered {
            return Err(AnalysisFileError::CoverageRegression { chunk: id });
        }
        if held.is_empty() && covered {
            let offset = index_entry_offset(layout, id)?;
            patches.push(AnalysisFilePatch::new(
                offset,
                Bytes::copy_from_slice(&entry.encode()),
            ));
        }
    }
    Ok(patches)
}

fn validate_analysis(
    spec: &AnalysisFileSpec,
    analysis: &TrackAnalysis,
) -> Result<(), AnalysisFileError> {
    if analysis.source_sample_rate() != spec.source_sample_rate
        || analysis.extent() != Some(spec.extent)
        || analysis.fingerprint() != &spec.fingerprint
        || analysis
            .coverage()
            .iter()
            .any(|range| range.end > spec.extent)
    {
        return Err(AnalysisFileError::Config);
    }
    Ok(())
}

fn validate_index_coverage(
    spec: &AnalysisFileSpec,
    index: &[IndexEntry],
    latest: &TrackAnalysis,
) -> Result<(), AnalysisFileError> {
    for (position, entry) in index.iter().copied().enumerate() {
        let id = u64::try_from(position).map_err(|_| AnalysisFileError::Corrupt)?;
        let range = chunk_range(spec, id).map_err(|_| AnalysisFileError::Corrupt)?;
        let covered = latest.coverage().covers(&range);
        if entry.is_empty() != !covered {
            return Err(AnalysisFileError::Corrupt);
        }
    }
    Ok(())
}

fn chunk_range(spec: &AnalysisFileSpec, id: u64) -> Result<Range<u64>, AnalysisFileError> {
    let start = id
        .checked_mul(spec.chunk_frames.get())
        .ok_or(AnalysisFileError::TooLarge)?;
    let end = start
        .saturating_add(spec.chunk_frames.get())
        .min(spec.extent);
    if end <= start {
        return Err(AnalysisFileError::Corrupt);
    }
    Ok(start..start + end - start)
}

fn index_entry_offset(layout: Layout, id: u64) -> Result<u64, AnalysisFileError> {
    let relative = id
        .checked_mul(
            u64::try_from(consts::INDEX_ENTRY_LEN).map_err(|_| AnalysisFileError::TooLarge)?,
        )
        .ok_or(AnalysisFileError::TooLarge)?;
    layout
        .index_offset
        .checked_add(relative)
        .ok_or(AnalysisFileError::TooLarge)
}

fn serves(stored: &AnalysisFingerprint, active: &AnalysisFingerprint) -> bool {
    let tags = [
        (stored.beat(), active.beat()),
        (stored.waveform(), active.waveform()),
        (stored.key(), active.key()),
        (stored.energy(), active.energy()),
        (stored.loudness(), active.loudness()),
        (stored.bounds(), active.bounds()),
        (stored.weighted_loudness(), active.weighted_loudness()),
        (stored.local_peak_rms(), active.local_peak_rms()),
    ];
    tags.iter().any(|(own, _)| own.is_some())
        && tags
            .iter()
            .all(|(own, active)| own.is_none() || own == active)
}

fn validate_fingerprint(fingerprint: &AnalysisFingerprint) -> Result<(), AnalysisFileError> {
    for value in [
        fingerprint.waveform(),
        fingerprint.beat(),
        fingerprint.key(),
        fingerprint.energy(),
        fingerprint.loudness(),
        fingerprint.bounds(),
        fingerprint.weighted_loudness(),
        fingerprint.local_peak_rms(),
    ] {
        if value.is_some_and(str::is_empty) {
            return Err(AnalysisFileError::Config);
        }
        let len = value.map_or(0, str::len);
        if len > consts::FINGERPRINT_MAX {
            return Err(AnalysisFileError::FingerprintTooLong {
                len,
                max: consts::FINGERPRINT_MAX,
            });
        }
    }
    Ok(())
}

fn tags(fingerprint: &AnalysisFingerprint) -> [(u8, Option<&str>); 8] {
    [
        (1, fingerprint.beat()),
        (2, fingerprint.key()),
        (3, fingerprint.energy()),
        (4, fingerprint.loudness()),
        (5, fingerprint.bounds()),
        (6, fingerprint.waveform()),
        (
            crate::WeightedLoudness::TLV,
            fingerprint.weighted_loudness(),
        ),
        (
            crate::artifact::LocalPeakRms::TLV,
            fingerprint.local_peak_rms(),
        ),
    ]
}

fn header_len(fingerprint: &AnalysisFingerprint) -> usize {
    consts::HEADER_FIELDS_LEN
        + 1
        + tags(fingerprint)
            .iter()
            .filter_map(|(_, tag)| *tag)
            .map(|tag| 5 + tag.len())
            .sum::<usize>()
}

fn read_fingerprints(reader: &mut Reader<'_>) -> Result<AnalysisFingerprint, AnalysisFileError> {
    let mut tags: [Option<String>; 8] = [None, None, None, None, None, None, None, None];
    let count = reader.read_u8()?;
    if usize::from(count) > tags.len() {
        return Err(AnalysisFileError::Corrupt);
    }
    for _ in 0..count {
        let index = match reader.read_u8()? {
            1 => 0,
            2 => 1,
            6 => 2,
            3 => 3,
            4 => 4,
            5 => 5,
            crate::WeightedLoudness::TLV => 6,
            crate::artifact::LocalPeakRms::TLV => 7,
            _ => return Err(AnalysisFileError::Corrupt),
        };
        if tags[index].is_some() {
            return Err(AnalysisFileError::Corrupt);
        }
        let len = usize::try_from(reader.read_u32()?).map_err(|_| AnalysisFileError::Corrupt)?;
        if len == 0 || len > consts::FINGERPRINT_MAX {
            return Err(AnalysisFileError::Corrupt);
        }
        tags[index] = Some(
            std::str::from_utf8(reader.read_slice(len)?)
                .map_err(|_| AnalysisFileError::Corrupt)?
                .to_owned(),
        );
    }
    let [
        beat,
        key,
        waveform,
        energy,
        loudness,
        bounds,
        weighted,
        local,
    ] = tags;
    Ok(AnalysisFingerprint::builder()
        .maybe_beat(beat)
        .maybe_key(key)
        .maybe_waveform(waveform)
        .maybe_energy(energy)
        .maybe_loudness(loudness)
        .maybe_bounds(bounds)
        .maybe_weighted_loudness(weighted)
        .maybe_local_peak_rms(local)
        .build())
}

fn push_u32(out: &mut BytesMut, value: u32) {
    out.put_u32_le(value);
}

fn push_u64(out: &mut BytesMut, value: u64) {
    out.put_u64_le(value);
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};

    use kithara_test_utils::kithara;

    use super::{AnalysisFingerprint, Header, header_len};

    #[kithara::test]
    fn weighted_tag_round_trips_in_the_archive_header() {
        let fingerprint = AnalysisFingerprint::builder()
            .weighted_loudness("sha256:0123abcd")
            .build();
        let header = Header {
            fingerprint: fingerprint.clone(),
            source_sample_rate: NonZeroU32::new(48_000).expect("rate"),
            chunk_frames: NonZeroU64::MIN,
            settled: false,
            chunk_count: 1,
            extent: 1,
            index_offset: u64::try_from(header_len(&fingerprint)).expect("header len"),
            latest_payload_len: 0,
            latest_payload_offset: 0,
            latest_revision: 0,
            payload_end: 0,
            payload_offset: 0,
        };
        let bytes = header.encode().expect("header");
        let decoded = Header::decode(&bytes).expect("decode");
        assert_eq!(
            decoded.fingerprint.weighted_loudness(),
            Some("sha256:0123abcd")
        );
    }

    #[kithara::test]
    fn local_peak_rms_tag_round_trips_in_the_archive_header() {
        let fingerprint = AnalysisFingerprint::builder()
            .local_peak_rms("sinc-kaiser-64:factor1:beta9:reflect:tp4:v1")
            .build();
        let header = Header {
            fingerprint: fingerprint.clone(),
            source_sample_rate: NonZeroU32::new(48_000).expect("rate"),
            chunk_frames: NonZeroU64::MIN,
            settled: false,
            chunk_count: 1,
            extent: 1,
            index_offset: u64::try_from(header_len(&fingerprint)).expect("header len"),
            latest_payload_len: 0,
            latest_payload_offset: 0,
            latest_revision: 0,
            payload_end: 0,
            payload_offset: 0,
        };
        let bytes = header.encode().expect("header");
        let decoded = Header::decode(&bytes).expect("decode");
        assert_eq!(
            decoded.fingerprint.local_peak_rms(),
            Some("sinc-kaiser-64:factor1:beta9:reflect:tp4:v1")
        );
    }
}
