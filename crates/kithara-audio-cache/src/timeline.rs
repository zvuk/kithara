use std::{collections::BTreeMap, ops::Range};

use kithara_signal::{AudioChunkInfo, PlaneStorage};

use crate::{AudioCache, AudioCacheWriter, CacheWritePolicy, MaterializationKey};

struct Run {
    end: usize,
    packet: AudioChunkInfo,
}

/// Track and lane coordinates for disjoint intervals of published PCM.
#[derive(Default)]
#[non_exhaustive]
pub struct PacketTimeline {
    runs: BTreeMap<usize, Run>,
}

impl PacketTimeline {
    /// Return the track and lane basis at this output frame and the run length.
    /// The page span owns playback timestamps and frame count.
    #[must_use]
    pub fn at(&self, frame: usize) -> Option<(AudioChunkInfo, usize)> {
        let (&start, run) = self.runs.range(..=frame).next_back()?;
        if frame >= run.end {
            return None;
        }
        let packet = Self::shifted(run.packet, u64::try_from(frame - start).ok()?)?;
        Some((packet, run.end - frame))
    }

    /// Check that two packets share the same track and lane timelines.
    #[must_use]
    pub fn is_continuation(first: &AudioChunkInfo, distance: u64, next: &AudioChunkInfo) -> bool {
        first.frame_offset.checked_add(distance) == Some(next.frame_offset)
            && first.lane_frame.checked_add(distance) == Some(next.lane_frame)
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

    /// Replace the published interval. Keep adjacent packets in one run.
    pub fn publish(&mut self, frames: Range<usize>, packet: AudioChunkInfo, budget: usize) {
        if frames.is_empty() {
            return;
        }
        let start = frames.start;
        let mut end = frames.end;
        let tail = self.at(end);
        while let Some((&at, _)) = self.runs.range(start..end).next() {
            self.runs.remove(&at);
        }
        let mut origin = start;
        let mut basis = packet;
        if let Some((&at, previous)) = self.runs.range_mut(..start).next_back()
            && previous.end >= start
        {
            previous.end = start;
            if u64::try_from(start - at)
                .is_ok_and(|delta| Self::is_continuation(&previous.packet, delta, &packet))
            {
                origin = at;
                basis = previous.packet;
                basis.end_timestamp = packet.end_timestamp;
            }
        }
        if let Some((next, remaining)) = tail {
            if u64::try_from(end - origin)
                .is_ok_and(|delta| Self::is_continuation(&basis, delta, &next))
            {
                self.runs.remove(&end);
                end += remaining;
                basis.end_timestamp = next.end_timestamp;
            } else {
                self.runs.insert(
                    end,
                    Run {
                        packet: next,
                        end: end + remaining,
                    },
                );
            }
        }
        self.runs.insert(origin, Run { end, packet: basis });
        let limit = (budget / size_of::<(usize, Run)>()).max(1);
        while self.runs.len() > limit {
            if self
                .runs
                .first_key_value()
                .is_some_and(|(&first, _)| first == origin)
            {
                self.runs.pop_last();
            } else {
                self.runs.pop_first();
            }
        }
    }
}

impl<S: Send + Sync + 'static, B: PlaneStorage> AudioCache<S, B> {
    /// Transfer the most recent background scan to playback of the same key.
    #[must_use]
    pub fn take_scan_timeline(&mut self, key: &MaterializationKey) -> Option<PacketTimeline> {
        if self.cancel.is_cancelled() {
            return None;
        }
        self.scan
            .take_if(|(scanned, _)| scanned == key)
            .map(|(_, timeline)| timeline)
    }

    /// Keep the latest scan from a live writer of this cache.
    pub fn finish_scan(&mut self, writer: &AudioCacheWriter, timeline: PacketTimeline) {
        if writer.policy == CacheWritePolicy::BackgroundScan && writer.check_owner(self).is_ok() {
            self.scan = Some((writer.key.clone(), timeline));
        }
    }
}
