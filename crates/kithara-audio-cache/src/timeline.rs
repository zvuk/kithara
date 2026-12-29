use std::{collections::BTreeMap, ops::Range};

use kithara_signal::{AudioChunkInfo, PlaneStorage};

use crate::{AudioCache, AudioCacheWriter, CacheError, CacheWritePolicy, MaterializationKey};

struct Run {
    end: usize,
    packet: AudioChunkInfo,
}

/// Share a scan only after confirming the source revision and variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScanReuse {
    Isolate,
    Verified,
}

/// Track and lane coordinates for disjoint intervals of published PCM.
#[non_exhaustive]
pub struct PacketTimeline {
    pub(crate) key: MaterializationKey,
    runs: BTreeMap<usize, Run>,
    lane_starts: BTreeMap<usize, u64>,
}

impl PacketTimeline {
    /// Return the track and lane basis at this output frame and the run length.
    /// The page span owns playback timestamps and frame count.
    #[must_use]
    fn at(&self, frame: usize) -> Option<(AudioChunkInfo, usize)> {
        let (packet, end) = self.track_at(frame)?;
        let boundary = self.lane_starts.range(frame + 1..end).next();
        Some((packet, boundary.map_or(end, |(&at, _)| at) - frame))
    }

    fn track_at(&self, frame: usize) -> Option<(AudioChunkInfo, usize)> {
        let (&start, run) = self.runs.range(..=frame).next_back()?;
        if frame >= run.end {
            return None;
        }
        let mut packet = run.packet;
        let (&origin, &lane) = self
            .lane_starts
            .range(start..=frame)
            .next_back()
            .unwrap_or((&start, &packet.lane_frame));
        packet.frame_offset = packet
            .frame_offset
            .checked_add(u64::try_from(frame - start).ok()?)?;
        packet.lane_frame = lane.checked_add(u64::try_from(frame - origin).ok()?)?;
        Some((packet, run.end))
    }

    /// Check that two packets share the same track and lane timelines.
    #[must_use]
    pub fn is_continuation(first: &AudioChunkInfo, distance: u64, next: &AudioChunkInfo) -> bool {
        first.lane_frame.checked_add(distance) == Some(next.lane_frame)
            && Self::same_track(first, distance, next)
    }

    fn same_track(first: &AudioChunkInfo, distance: u64, next: &AudioChunkInfo) -> bool {
        first.frame_offset.checked_add(distance) == Some(next.frame_offset)
            && first.segment == next.segment
            && first.segment_index == next.segment_index
            && first.variant_index == next.variant_index
            && first.source_revision == next.source_revision
            && first.media_origin == next.media_origin
            && first.media_end == next.media_end
            && first.end_of_track == next.end_of_track
            && first.visible_origin == next.visible_origin
    }

    /// Check the full page before it enters the RT table.
    pub(crate) fn covers(&self, frames: Range<usize>) -> bool {
        let mut cursor = frames.start;
        while cursor < frames.end {
            let Some((_, run)) = self.runs.range(..=cursor).next_back() else {
                return false;
            };
            if run.end <= cursor {
                return false;
            }
            cursor = run.end;
        }
        true
    }

    /// Advance both offsets by the consumed prefix.
    #[must_use]
    pub fn shifted(mut packet: AudioChunkInfo, skip: u64) -> Option<AudioChunkInfo> {
        packet.frame_offset = packet.frame_offset.checked_add(skip)?;
        packet.lane_frame = packet.lane_frame.checked_add(skip)?;
        Some(packet)
    }

    fn replace(&mut self, frames: Range<usize>, packet: Option<AudioChunkInfo>) {
        if frames.is_empty() {
            return;
        }
        let start = frames.start;
        let mut end = frames.end;
        let tail = self.track_at(end);
        let prior_lane = start
            .checked_sub(1)
            .and_then(|frame| self.track_at(frame))
            .and_then(|(prior, _)| prior.lane_frame.checked_add(1));
        while let Some((&at, _)) = self.lane_starts.range(start..=end).next() {
            self.lane_starts.remove(&at);
        }
        while let Some((&at, _)) = self.runs.range(start..end).next() {
            self.runs.remove(&at);
        }
        let mut origin = start;
        let mut basis = packet;
        if let Some((&at, previous)) = self.runs.range_mut(..start).next_back()
            && previous.end >= start
        {
            previous.end = start;
            if let Some(packet) = packet
                && u64::try_from(start - at)
                    .is_ok_and(|delta| Self::same_track(&previous.packet, delta, &packet))
            {
                if prior_lane != Some(packet.lane_frame) {
                    self.lane_starts.insert(start, packet.lane_frame);
                }
                origin = at;
                basis = Some(AudioChunkInfo {
                    end_timestamp: packet.end_timestamp,
                    ..previous.packet
                });
            }
        }
        if let Some((next, stop)) = tail {
            if let Some(basis) = &mut basis
                && u64::try_from(end - origin)
                    .is_ok_and(|delta| Self::same_track(basis, delta, &next))
            {
                let lane =
                    packet.and_then(|p| p.lane_frame.checked_add(u64::try_from(end - start).ok()?));
                if lane != Some(next.lane_frame) {
                    self.lane_starts.insert(end, next.lane_frame);
                }
                self.runs.remove(&end);
                end = stop;
                basis.end_timestamp = next.end_timestamp;
            } else {
                self.runs.insert(
                    end,
                    Run {
                        packet: next,
                        end: stop,
                    },
                );
            }
        }
        if let Some(packet) = basis {
            self.runs.insert(origin, Run { end, packet });
        }
    }
}

impl<S: Send + Sync + 'static, B: PlaneStorage> AudioCache<S, B> {
    /// Start a packet window. Only a verified playback key can adopt a scan.
    ///
    /// # Errors
    /// Returns an error for a cancelled or foreign writer.
    pub fn begin_packets(
        &mut self,
        writer: &AudioCacheWriter,
        reuse: ScanReuse,
    ) -> Result<(), CacheError> {
        writer.check_owner(self)?;
        let scan = self.scan.take_if(|t| {
            reuse == ScanReuse::Verified
                && writer.policy == CacheWritePolicy::Playback
                && t.key == writer.key
        });
        self.packets = Some(scan.unwrap_or_else(|| PacketTimeline {
            key: writer.key.clone(),
            runs: BTreeMap::new(),
            lane_starts: BTreeMap::new(),
        }));
        Ok(())
    }

    pub(crate) fn discard_packets(&mut self, key: &MaterializationKey, index: usize) {
        let pf = self.config.page_frames;
        let Some(start) = index.checked_mul(pf) else {
            return;
        };
        let matching = [&mut self.packets, &mut self.scan]
            .into_iter()
            .flatten()
            .filter(|t| &t.key == key);
        for timeline in matching {
            timeline.replace(start..start.saturating_add(pf), None);
        }
    }

    /// Close the packet window. Keep the latest stable scan for playback.
    pub fn finish_packets(&mut self, writer: &AudioCacheWriter, reuse: ScanReuse) {
        if writer.check_owner(self).is_ok()
            && let Some(timeline) = self.packets.take_if(|t| t.key == writer.key)
            && reuse == ScanReuse::Verified
            && writer.policy == CacheWritePolicy::BackgroundScan
        {
            self.scan = Some(timeline);
        }
    }

    /// Return the packet and the number of frames before the next boundary.
    #[must_use]
    pub fn packet_at(&self, frame: usize) -> Option<(AudioChunkInfo, usize)> {
        self.packets.as_ref()?.at(frame)
    }

    pub(crate) fn record_packets(
        &mut self,
        key: &MaterializationKey,
        end: usize,
        packets: &[(usize, AudioChunkInfo)],
    ) {
        let Some(timeline) = self.packets.as_mut().filter(|t| &t.key == key) else {
            return;
        };
        let mut origins = packets.iter().peekable();
        while let Some(&(start, packet)) = origins.next() {
            let stop = origins.peek().map_or(end, |(at, _)| *at);
            timeline.replace(start..stop, Some(packet));
        }
    }
}
