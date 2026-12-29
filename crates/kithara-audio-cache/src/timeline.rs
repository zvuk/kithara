use std::{hash::BuildHasher, mem};

use kithara_platform::time::Duration;
use kithara_signal::{AudioChunkInfo, AudioSpec, PlaneStorage, SegmentId};

use crate::{
    AudioCache, AudioCacheWriter, CacheElement, CacheError, CacheWritePolicy, MaterializationKey,
};

pub(crate) mod wire;

/// Share a scan only after confirming the source revision and variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScanReuse {
    Isolate,
    Verified,
}

type Times = [Option<Duration>; 4];

struct Run {
    start: usize,
    frame_offset: u64,
    lane_frame: u64,
    source_revision: u64,
    segment: SegmentId,
    segment_index: Option<u32>,
    variant_index: Option<usize>,
    times: Option<Box<Times>>,
}

impl Run {
    fn packet(&self, spec: AudioSpec) -> AudioChunkInfo {
        let [media_origin, media_end, visible_origin, end] =
            self.times.as_deref().copied().unwrap_or_default();
        AudioChunkInfo {
            spec,
            frame_offset: self.frame_offset,
            lane_frame: self.lane_frame,
            source_revision: self.source_revision,
            segment: self.segment,
            segment_index: self.segment_index,
            variant_index: self.variant_index,
            media_origin,
            media_end,
            visible_origin,
            end_of_track: end.is_some(),
            end_timestamp: end.unwrap_or_default(),
            ..AudioChunkInfo::default()
        }
    }
}

/// Packet boundaries in one page. The page span owns playback timestamps.
#[derive(Default)]
#[non_exhaustive]
pub struct PacketTimeline {
    runs: Vec<Run>,
    timed: usize,
    owner: u64,
}

impl PacketTimeline {
    pub(crate) fn owner(&self) -> Option<u64> {
        (!self.runs.is_empty()).then_some(self.owner)
    }

    pub(crate) fn visible(&self, session: Option<&PacketSession>) -> bool {
        PacketSession::owners(session).any(|owner| owner == self.owner())
    }

    pub(crate) fn bytes(&self) -> usize {
        usize::from(!self.runs.is_empty()) * size_of::<Self>()
            + self.runs.capacity() * size_of::<Run>()
            + self.timed * size_of::<Times>()
    }

    fn at(&self, spec: AudioSpec, offset: usize, frames: usize) -> Option<(AudioChunkInfo, usize)> {
        let next = self.runs.partition_point(|r| r.start <= offset);
        let run = self.runs.get(next.checked_sub(1)?)?;
        let end = self.runs.get(next).map_or(frames, |r| r.start);
        let skip = u64::try_from(offset - run.start).ok()?;
        Some((
            Self::shifted(run.packet(spec), skip)?,
            end.checked_sub(offset)?,
        ))
    }

    /// Check that two packets share the same track and lane timelines.
    #[must_use]
    pub fn is_continuation(first: &AudioChunkInfo, distance: u64, next: &AudioChunkInfo) -> bool {
        first.lane_frame.checked_add(distance) == Some(next.lane_frame)
            && first.frame_offset.checked_add(distance) == Some(next.frame_offset)
            && first.segment == next.segment
            && first.segment_index == next.segment_index
            && first.variant_index == next.variant_index
            && first.source_revision == next.source_revision
            && first.media_origin == next.media_origin
            && first.media_end == next.media_end
            && first.end_of_track == next.end_of_track
            && first.visible_origin == next.visible_origin
    }

    /// Advance both offsets by the consumed prefix.
    #[must_use]
    pub fn shifted(mut packet: AudioChunkInfo, skip: u64) -> Option<AudioChunkInfo> {
        packet.frame_offset = packet.frame_offset.checked_add(skip)?;
        packet.lane_frame = packet.lane_frame.checked_add(skip)?;
        Some(packet)
    }

    fn covers(&self, frames: usize) -> bool {
        self.runs.first().is_some_and(|r| r.start == 0)
            && self.runs.last().is_some_and(|r| r.start < frames)
    }
}

pub(crate) struct PacketSession {
    pub(crate) key: MaterializationKey,
    pub(crate) pending: PacketTimeline,
    owner: u64,
    reuse: ScanReuse,
}

impl PacketSession {
    pub(crate) fn owners(session: Option<&Self>) -> impl Iterator<Item = Option<u64>> {
        let own = session.map(|s| s.owner);
        let shared = session.is_some_and(|s| s.reuse == ScanReuse::Verified && s.owner != 0);
        std::iter::once(own).chain(shared.then_some(Some(0)))
    }
}

impl<S: Send + Sync + 'static, B: PlaneStorage> AudioCache<S, B> {
    /// Owner zero marks verified scans. Playback owners are private to each window.
    ///
    /// # Errors
    /// Returns an error for a cancelled or foreign writer.
    pub fn begin_packets(
        &mut self,
        writer: &AudioCacheWriter,
        reuse: ScanReuse,
    ) -> Result<(), CacheError> {
        writer.check_owner(self)?;
        self.clock = self.clock.checked_add(1).ok_or(CacheError::Configuration)?;
        let owner =
            if writer.policy == CacheWritePolicy::BackgroundScan && reuse == ScanReuse::Verified {
                0
            } else {
                self.sessions.hash_one(self.clock).max(1)
            };
        self.packets = Some(PacketSession {
            key: writer.key.clone(),
            owner,
            reuse,
            pending: PacketTimeline::default(),
        });
        Ok(())
    }

    /// Drop the staging records without changing any published page.
    pub fn clear_packets(&mut self) {
        if let Some(session) = &mut self.packets {
            session.pending = PacketTimeline::default();
        }
    }

    /// Close the packet window before transferring the cache to another reader.
    pub fn finish_packets(&mut self) {
        self.packets = None;
    }

    /// Return the resident packet and the frame count to its next boundary.
    #[must_use]
    pub fn packet_at(&self, frame: usize) -> Option<(AudioChunkInfo, usize)> {
        let session = self.packets.as_ref()?;
        let pf = self.config.page_frames;
        let page = &self.pages.get(&(session.key.clone(), frame / pf))?.page;
        if frame % pf >= page.frames || !page.packets.visible(Some(session)) {
            return None;
        }
        page.packets.at(session.key.spec, frame % pf, page.frames)
    }

    pub(crate) fn take_packets(
        &mut self,
        key: &MaterializationKey,
        frames: usize,
    ) -> Result<PacketTimeline, CacheError> {
        let session = self
            .packets
            .as_mut()
            .filter(|s| &s.key == key)
            .ok_or(CacheError::Configuration)?;
        let mut packets = mem::take(&mut session.pending);
        if !packets.covers(frames) {
            return Err(CacheError::Configuration);
        }
        packets.owner = session.owner;
        Ok(packets)
    }
}

impl<S, B> AudioCache<S, B>
where
    S: Send + Sync + 'static,
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
{
    /// Stage a packet boundary at a page-relative frame offset.
    ///
    /// # Errors
    /// Returns an error for an invalid sequence, writer or insufficient RAM.
    pub fn stage_packet(
        &mut self,
        writer: &AudioCacheWriter,
        start: usize,
        packet: AudioChunkInfo,
    ) -> Result<(), CacheError> {
        writer.check_owner(self)?;
        let session = self
            .packets
            .as_mut()
            .filter(|s| s.key == writer.key)
            .ok_or(CacheError::Configuration)?;
        let pending = &mut session.pending;
        if start >= self.config.page_frames || packet.spec != writer.key.spec {
            return Err(CacheError::Configuration);
        }
        if let Some(last) = pending.runs.last_mut() {
            if start <= last.start {
                return Err(CacheError::Configuration);
            }
            let delta = u64::try_from(start - last.start).map_err(|_| CacheError::Configuration)?;
            if PacketTimeline::is_continuation(&last.packet(packet.spec), delta, &packet) {
                if let Some([_, _, _, end]) = last.times.as_deref_mut() {
                    *end = packet.end_of_track.then_some(packet.end_timestamp);
                }
                return Ok(());
            }
        }
        let times = [
            packet.media_origin,
            packet.media_end,
            packet.visible_origin,
            packet.end_of_track.then_some(packet.end_timestamp),
        ];
        let timed = times.iter().any(Option::is_some);
        let grow = if pending.runs.len() == pending.runs.capacity() {
            pending.runs.len().max(1)
        } else {
            0
        };
        let extra = grow * size_of::<Run>()
            + usize::from(timed) * size_of::<Times>()
            + usize::from(pending.runs.is_empty()) * size_of::<PacketTimeline>();
        self.make_room_with(0, extra, writer.policy)?;
        let pending = &mut self
            .packets
            .as_mut()
            .ok_or(CacheError::Configuration)?
            .pending;
        pending
            .runs
            .try_reserve_exact(grow)
            .map_err(|_| CacheError::Budget)?;
        pending.timed += usize::from(timed);
        pending.runs.push(Run {
            start,
            frame_offset: packet.frame_offset,
            lane_frame: packet.lane_frame,
            source_revision: packet.source_revision,
            segment: packet.segment,
            segment_index: packet.segment_index,
            variant_index: packet.variant_index,
            times: timed.then(|| Box::new(times)),
        });
        Ok(())
    }
}
