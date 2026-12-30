use std::{hash::BuildHasher, mem};

use kithara_platform::time::Duration;
use kithara_signal::{AudioChunkInfo, AudioSpec, PlaneStorage, SegmentId};

use crate::{
    AudioCache, AudioCacheWriter, CacheElement, CacheError, CacheWritePolicy, MaterializationKey,
};

/// Share a scan only after confirming the source revision and variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScanReuse {
    Isolate,
    Verified,
}

pub(super) type Times = [Option<Duration>; 4];

pub(super) struct Run {
    pub(super) start: usize,
    pub(super) frame_offset: u64,
    pub(super) lane_frame: u64,
    pub(super) source_revision: u64,
    pub(super) segment: SegmentId,
    pub(super) segment_index: Option<u32>,
    pub(super) variant_index: Option<usize>,
    pub(super) times: Option<Box<Times>>,
}

impl Run {
    fn packet(&self, spec: AudioSpec) -> AudioChunkInfo {
        let [mo, me, vo, end] = self.times.as_deref().copied().unwrap_or_default();
        let mut m = AudioChunkInfo {
            spec,
            ..Default::default()
        };
        (m.media_origin, m.media_end, m.visible_origin) = (mo, me, vo);
        (m.frame_offset, m.lane_frame, m.source_revision) =
            (self.frame_offset, self.lane_frame, self.source_revision);
        (m.segment, m.segment_index, m.variant_index) =
            (self.segment, self.segment_index, self.variant_index);
        (m.end_of_track, m.end_timestamp) = (end.is_some(), end.unwrap_or_default());
        m
    }
}

/// Packet boundaries in one page. The page span owns playback timestamps.
#[derive(Default)]
#[non_exhaustive]
pub struct PacketTimeline {
    pub(super) runs: Vec<Run>,
    pub(super) timed: usize,
    pub(super) owner: u64,
}

impl PacketTimeline {
    pub(crate) fn owner(&self) -> Option<u64> {
        (!self.runs.is_empty()).then_some(self.owner)
    }

    pub(crate) fn visible(&self, session: Option<&PacketSession>) -> bool {
        PacketSession::owners(session).any(|owner| owner == self.owner())
    }

    pub(crate) fn bytes(&self) -> usize {
        let base = usize::from(!self.runs.is_empty()) * size_of::<Self>();
        base + self.runs.capacity() * size_of::<Run>() + self.timed * size_of::<Times>()
    }

    fn at(&self, spec: AudioSpec, offset: usize, frames: usize) -> Option<(AudioChunkInfo, usize)> {
        let next = self.runs.partition_point(|r| r.start <= offset);
        let run = self.runs.get(next.checked_sub(1)?)?;
        let end = self.runs.get(next).map_or(frames, |r| r.start);
        let skip = u64::try_from(offset - run.start).ok()?;
        let pkt = Self::shifted(run.packet(spec), skip)?;
        Some((pkt, end.checked_sub(offset)?))
    }

    /// Check that two packets share the same track and lane timelines.
    #[must_use]
    pub fn is_continuation(a: &AudioChunkInfo, dist: u64, b: &AudioChunkInfo) -> bool {
        let key = |p: &AudioChunkInfo| {
            let id = (p.segment, p.segment_index, p.variant_index, p.end_of_track);
            (
                id,
                p.source_revision,
                p.media_origin,
                p.media_end,
                p.visible_origin,
            )
        };
        a.lane_frame.checked_add(dist) == Some(b.lane_frame)
            && a.frame_offset.checked_add(dist) == Some(b.frame_offset)
            && key(a) == key(b)
    }

    /// Advance both offsets by the consumed prefix.
    #[must_use]
    pub fn shifted(mut packet: AudioChunkInfo, skip: u64) -> Option<AudioChunkInfo> {
        packet.frame_offset = packet.frame_offset.checked_add(skip)?;
        packet.lane_frame = packet.lane_frame.checked_add(skip)?;
        Some(packet)
    }

    pub(super) fn covers(&self, frames: usize) -> bool {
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

type Res<T = ()> = Result<T, CacheError>;

impl<S: Send + Sync + 'static, B: PlaneStorage> AudioCache<S, B> {
    /// Owner zero marks checked scans. Playback owners are private to each window.
    ///
    /// # Errors
    /// Returns an error for a cancelled or foreign writer.
    pub fn begin_packets(&mut self, w: &AudioCacheWriter, reuse: ScanReuse) -> Res {
        w.check_owner(self)?;
        self.clock = self.clock.checked_add(1).ok_or(CacheError::Configuration)?;
        let scan = w.policy == CacheWritePolicy::BackgroundScan && reuse == ScanReuse::Verified;
        let owner = [self.sessions.hash_one(self.clock).max(1), 0][usize::from(scan)];
        let (key, pending) = (w.key.clone(), PacketTimeline::default());
        self.packets = Some(PacketSession {
            key,
            pending,
            owner,
            reuse,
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

    pub(crate) fn take_packets(&mut self, k: &MaterializationKey, n: usize) -> Res<PacketTimeline> {
        let err = CacheError::Configuration;
        let s = self.packets.as_mut().filter(|s| &s.key == k).ok_or(err)?;
        let mut packets = mem::take(&mut s.pending);
        packets.owner = s.owner;
        packets.covers(n).then_some(packets).ok_or(err)
    }
}

impl<S: Send + Sync + 'static, B: PlaneStorage + Send + Sync + 'static> AudioCache<S, B>
where
    B::Element: CacheElement,
{
    /// Stage a packet boundary at a page-relative frame offset.
    ///
    /// # Errors
    /// Returns an error for an invalid sequence, writer or insufficient RAM.
    pub fn stage_packet(&mut self, w: &AudioCacheWriter, start: usize, pkt: AudioChunkInfo) -> Res {
        w.check_owner(self)?;
        let err = CacheError::Configuration;
        let s = self.packets.as_mut().ok_or(err)?;
        if s.key != w.key || start >= self.config.page_frames || pkt.spec != w.key.spec {
            return Err(err);
        }
        let pending = &mut s.pending;
        if let Some(last) = pending.runs.last_mut() {
            if start <= last.start {
                return Err(err);
            }
            let delta = u64::try_from(start - last.start).map_err(|_| err)?;
            if PacketTimeline::is_continuation(&last.packet(pkt.spec), delta, &pkt) {
                if let Some([_, _, _, end]) = last.times.as_deref_mut() {
                    *end = pkt.end_of_track.then_some(pkt.end_timestamp);
                }
                return Ok(());
            }
        }
        let eot = pkt.end_of_track.then_some(pkt.end_timestamp);
        let times = [pkt.media_origin, pkt.media_end, pkt.visible_origin, eot];
        let timed = times.iter().any(Option::is_some);
        let full = pending.runs.len() == pending.runs.capacity();
        let grow = [0, pending.runs.len().max(1)][usize::from(full)];
        let head = usize::from(pending.runs.is_empty()) * size_of::<PacketTimeline>();
        let extra = grow * size_of::<Run>() + usize::from(timed) * size_of::<Times>() + head;
        self.make_room_with(0, extra, w.policy)?;
        let (pending, b) = (
            &mut self.packets.as_mut().ok_or(err)?.pending,
            CacheError::Budget,
        );
        pending.runs.try_reserve_exact(grow).map_err(|_| b)?;
        pending.timed += usize::from(timed);
        pending.runs.push(Run {
            start,
            frame_offset: pkt.frame_offset,
            lane_frame: pkt.lane_frame,
            source_revision: pkt.source_revision,
            segment: pkt.segment,
            segment_index: pkt.segment_index,
            variant_index: pkt.variant_index,
            times: timed.then(|| Box::new(times)),
        });
        Ok(())
    }
}
