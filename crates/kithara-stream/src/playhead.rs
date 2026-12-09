#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU64, Ordering};

use kithara_platform::time::Duration;
use kithara_test_utils::kithara;

/// Download-side cache coverage published via [`PlayheadWrite::set_cached`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CachedSpan {
    /// Byte endpoint of contiguous cached coverage from the active reader cursor;
    /// projected onto the playhead's duration at read time. A zero `total` leaves
    /// the published span unchanged.
    BytePrefix { cached: u64, total: u64 },
    /// Exact cached timeline endpoint, clamped to the playhead's
    /// duration when known.
    Duration(Duration),
}

/// Decoder-reported chunk position used to advance the playhead.
///
/// This struct is the kithara-stream-local mirror of the fields
/// [`PlayheadWrite::advance`] needs from a decoder's per-chunk metadata.
/// It keeps the transport-facing playhead independent from the decoded-signal
/// layer owned by `kithara-signal`; playback converts the richer chunk metadata
/// at the boundary.
///
/// Decoder backends fill it from their own meta — see
/// the playback-side conversion from `AudioChunkInfo` to `ChunkPosition`.
#[derive(Debug, Clone, Copy)]
pub struct ChunkPosition {
    /// Absolute byte offset of the chunk's source data when the
    /// decoder reports it (Apple `mStartOffset`, Android API 28+).
    pub source_byte_offset: Option<u64>,
    /// Decoder-reported wall-clock position **after** the chunk has
    /// been emitted (or, for a seek landing, the landed position).
    /// Authoritative — derived from the decoder's own frame counter
    /// inside its own arithmetic, so the playhead never recomputes
    /// `frames * 1e9 / sample_rate`. Always strictly greater than (or
    /// equal to, for seek landings) the chunk start.
    pub end_position_ns: u64,
    /// Absolute frame offset of the *first* frame in the chunk.
    pub frame_offset: u64,
    /// Number of frames the chunk covers.
    pub frames: u64,
    /// Source bytes the chunk decoded from (decoder ground truth).
    pub source_bytes: u64,
    /// Original visible position in this consumed chunk's raw clock, when known.
    pub visible_origin: Option<Duration>,
}

/// Source-agnostic playback playhead. The committed position is the single
/// coherent value readers need — a lone atomic, no torn read across fields.
#[derive(Debug)]
pub struct PlayheadState {
    /// Packed download-side cache coverage: bit 63 clear stores parts per
    /// million (`0..=1_000_000`, projected onto `total_duration_ns` at read
    /// time); bit 63 set stores an exact nanosecond span clamped to
    /// `total_duration_ns` when known.
    cached: AtomicU64,
    decoded_frontier_ns: AtomicU64,
    position_ns: AtomicU64,
    total_duration_ns: AtomicU64,
}

/// Read-only view of the committed playhead.
pub trait PlayheadRead: Send + Sync {
    /// Endpoint of the source's cached prefix or contiguous run at its reader,
    /// measured from the timeline origin.
    ///
    /// This is what "available without more network" means to a host progress
    /// bar. Returns `Duration::ZERO` when nothing is cached or a byte-prefix
    /// source does not yet know its duration or total size. Independent of
    /// [`Self::decoded_frontier`]: bytes can be cached long before they are
    /// decoded, and a decoder can run ahead of what the download side reported.
    fn cached(&self) -> Duration;

    fn decoded_frontier(&self) -> Duration;
    fn duration(&self) -> Option<Duration>;
    fn position(&self) -> Duration;
}

/// Mutating view — the decode/produce path holds this. It is the ONLY mutator;
/// no à-la-carte field setters to desync.
pub trait PlayheadWrite: PlayheadRead {
    /// Advance to a consumed raw endpoint, capped in the chunk's source clock.
    fn advance(&self, pos: &ChunkPosition);

    /// Advance partial raw progress using the matching consumed chunk geometry.
    fn advance_partial(&self, position: Duration, visible_origin: Option<Duration>);

    /// Pin after a seek to decoder truth, even when duration metadata is stale.
    fn land(&self, pos: &ChunkPosition);

    /// Publish source cache coverage. The source's download side is the only
    /// writer and owns what the asset store holds.
    fn set_cached(&self, cached: CachedSpan);

    fn set_decoded_frontier(&self, t: Duration);
    fn set_duration(&self, duration: Option<Duration>);

    /// Absolute seek/reset write, not capped by duration metadata.
    fn set_position(&self, position: Duration);
}

impl PlayheadState {
    /// Fixed-point scale for byte-prefix coverage: the value meaning "fully cached".
    const CACHED_FULL_PPM: u32 = 1_000_000;
    /// Bit 63 selects an exact nanosecond duration over a byte-prefix fraction.
    const CACHED_DURATION_TAG: u64 = 1 << 63;
    /// Lower 63 bits hold the nanosecond payload when [`Self::CACHED_DURATION_TAG`] is set.
    const CACHED_DURATION_MASK: u64 = !Self::CACHED_DURATION_TAG;
    /// Sentinel stored in `total_duration_ns` for "duration unknown".
    const NO_DURATION: u64 = u64::MAX;

    #[must_use]
    pub const fn new() -> Self {
        Self {
            position_ns: AtomicU64::new(0),
            total_duration_ns: AtomicU64::new(Self::NO_DURATION),
            decoded_frontier_ns: AtomicU64::new(0),
            cached: AtomicU64::new(0),
        }
    }

    fn cap(&self, visible_origin: Option<Duration>) -> u64 {
        visible_origin
            .and_then(|origin| origin.checked_add(self.duration()?))
            .and_then(|end| u64::try_from(end.as_nanos()).ok())
            .unwrap_or(u64::MAX)
    }

    fn write_ns(&self, ns: u64) {
        self.position_ns.store(ns, Ordering::Release);
    }

    fn write_ns_capped(&self, ns: u64, visible_origin: Option<Duration>) {
        self.position_ns
            .store(ns.min(self.cap(visible_origin)), Ordering::Release);
    }
}

impl Default for PlayheadState {
    fn default() -> Self {
        Self::new()
    }
}

impl PlayheadRead for PlayheadState {
    fn cached(&self) -> Duration {
        let raw = self.cached.load(Ordering::Relaxed);
        if raw & Self::CACHED_DURATION_TAG != 0 {
            let span = Duration::from_nanos(raw & Self::CACHED_DURATION_MASK);
            return self.duration().map_or(span, |duration| span.min(duration));
        }
        let ppm = u32::try_from(raw).unwrap_or(Self::CACHED_FULL_PPM);
        self.duration().map_or_else(Default::default, |duration| {
            duration.mul_f64(f64::from(ppm) / f64::from(Self::CACHED_FULL_PPM))
        })
    }

    fn decoded_frontier(&self) -> Duration {
        Duration::from_nanos(self.decoded_frontier_ns.load(Ordering::Relaxed))
    }

    fn duration(&self) -> Option<Duration> {
        match self.total_duration_ns.load(Ordering::Acquire) {
            Self::NO_DURATION => None,
            d => Some(Duration::from_nanos(d)),
        }
    }

    fn position(&self) -> Duration {
        Duration::from_nanos(self.position_ns.load(Ordering::Acquire))
    }
}

impl PlayheadWrite for PlayheadState {
    fn advance(&self, pos: &ChunkPosition) {
        kithara::probe_event!(write_playhead, committed_ns = pos.end_position_ns);
        self.write_ns_capped(pos.end_position_ns, pos.visible_origin);
    }

    fn advance_partial(&self, position: Duration, visible_origin: Option<Duration>) {
        let nanos = u64::try_from(position.as_nanos()).unwrap_or(u64::MAX);
        self.write_ns_capped(nanos, visible_origin);
    }

    fn land(&self, pos: &ChunkPosition) {
        self.write_ns(pos.end_position_ns);
    }

    fn set_cached(&self, cached: CachedSpan) {
        match cached {
            CachedSpan::BytePrefix { cached, total } => {
                let Some(total_u128) = (total > 0).then(|| u128::from(total)) else {
                    return;
                };
                let cached_u128 = u128::from(cached.min(total));
                let ppm = cached_u128 * u128::from(Self::CACHED_FULL_PPM) / total_u128;
                let encoded = u64::from(u32::try_from(ppm).unwrap_or(Self::CACHED_FULL_PPM));
                self.cached.store(encoded, Ordering::Relaxed);
            }
            CachedSpan::Duration(span) => {
                let nanos = u64::try_from(span.as_nanos())
                    .unwrap_or(Self::CACHED_DURATION_MASK)
                    .min(Self::CACHED_DURATION_MASK);
                self.cached
                    .store(Self::CACHED_DURATION_TAG | nanos, Ordering::Relaxed);
            }
        }
    }

    fn set_decoded_frontier(&self, t: Duration) {
        let nanos = u64::try_from(t.as_nanos()).unwrap_or(u64::MAX);
        self.decoded_frontier_ns.fetch_max(nanos, Ordering::Relaxed);
    }

    fn set_duration(&self, duration: Option<Duration>) {
        let raw = duration
            .and_then(|d| u64::try_from(d.as_nanos()).ok())
            .unwrap_or(Self::NO_DURATION);
        self.total_duration_ns.store(raw, Ordering::Release);
    }

    fn set_position(&self, position: Duration) {
        let nanos = u64::try_from(position.as_nanos()).unwrap_or(u64::MAX);
        self.write_ns(nanos);
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn partial_advance_caps_at_duration() {
        let s = PlayheadState::new();
        s.set_duration(Some(Duration::from_secs(5)));
        s.advance_partial(Duration::from_secs(9), Some(Duration::ZERO));
        assert_eq!(s.position(), Duration::from_secs(5));
    }

    #[kithara::test]
    fn set_position_allows_seek_landing_past_stale_duration() {
        let s = PlayheadState::new();
        s.set_duration(Some(Duration::from_secs(5)));
        s.set_position(Duration::from_secs(9));
        assert_eq!(s.position(), Duration::from_secs(9));
    }

    #[kithara::test]
    fn advance_under_duration_reflects_end_then_caps() {
        let s = PlayheadState::new();
        s.set_duration(Some(Duration::from_secs(10)));

        let pos = ChunkPosition {
            frame_offset: 0,
            frames: 44100,
            end_position_ns: 1_000_000_000,
            source_bytes: 4096,
            source_byte_offset: None,
            visible_origin: Some(Duration::ZERO),
        };
        s.advance(&pos);
        assert_eq!(
            s.position(),
            Duration::from_nanos(1_000_000_000),
            "position must reflect end_position_ns when under duration"
        );

        let pos_past = ChunkPosition {
            frame_offset: 0,
            frames: 44100,
            end_position_ns: 15_000_000_000,
            source_bytes: 4096,
            source_byte_offset: None,
            visible_origin: Some(Duration::ZERO),
        };
        s.advance(&pos_past);
        assert_eq!(
            s.position(),
            Duration::from_secs(10),
            "position must be capped at total_duration"
        );
    }

    #[kithara::test]
    fn advance_caps_at_duration() {
        let s = PlayheadState::new();
        s.set_duration(Some(Duration::from_secs(5)));
        let pos = ChunkPosition {
            frame_offset: 0,
            frames: 44100,
            end_position_ns: 9_000_000_000,
            source_bytes: 0,
            source_byte_offset: None,
            visible_origin: Some(Duration::ZERO),
        };
        s.advance(&pos);
        assert_eq!(s.position(), Duration::from_secs(5));
    }

    #[kithara::test]
    fn land_allows_seek_landing_past_stale_duration() {
        let s = PlayheadState::new();
        s.set_duration(Some(Duration::from_secs(5)));
        let pos = ChunkPosition {
            frame_offset: 0,
            frames: 0,
            end_position_ns: 9_000_000_000,
            source_bytes: 0,
            source_byte_offset: None,
            visible_origin: Some(Duration::ZERO),
        };
        s.land(&pos);
        assert_eq!(s.position(), Duration::from_secs(9));
    }

    #[kithara::test]
    fn no_duration_allows_any_position_via_advance() {
        let s = PlayheadState::new();
        // No duration set — cap is u64::MAX, advance goes through freely
        let pos = ChunkPosition {
            frame_offset: 0,
            frames: 44100,
            end_position_ns: 100_000_000_000,
            source_bytes: 0,
            source_byte_offset: None,
            visible_origin: Some(Duration::ZERO),
        };
        s.advance(&pos);
        assert_eq!(s.position(), Duration::from_nanos(100_000_000_000));
    }

    #[kithara::test]
    fn per_chunk_geometry_caps_each_raw_clock_without_changing_visible_length() {
        let s = PlayheadState::new();
        s.set_duration(Some(Duration::from_millis(952)));
        s.advance_partial(
            Duration::from_millis(1_700),
            Some(Duration::from_millis(717)),
        );
        assert_eq!(s.position(), Duration::from_millis(1_669));
        s.advance_partial(
            Duration::from_millis(1_700),
            Some(Duration::from_millis(300)),
        );
        assert_eq!(s.position(), Duration::from_millis(1_252));
        s.advance_partial(
            Duration::from_millis(1_700),
            Some(Duration::from_millis(717)),
        );
        assert_eq!(s.position(), Duration::from_millis(1_669));
        assert_eq!(s.duration(), Some(Duration::from_millis(952)));
    }

    #[kithara::test]
    fn unknown_original_origin_does_not_cap_a_sought_suffix() {
        let s = PlayheadState::new();
        s.set_duration(Some(Duration::from_millis(952)));
        s.advance_partial(Duration::from_millis(1_500), None);
        assert_eq!(s.position(), Duration::from_millis(1_500));
    }

    #[kithara::test]
    fn duration_none_round_trips() {
        let s = PlayheadState::new();
        assert_eq!(s.duration(), None);
        s.set_duration(Some(Duration::from_secs(10)));
        assert_eq!(s.duration(), Some(Duration::from_secs(10)));
        s.set_duration(None);
        assert_eq!(s.duration(), None);
    }

    #[kithara::test]
    fn decoded_frontier_is_monotonic() {
        let s = PlayheadState::new();
        assert_eq!(s.decoded_frontier(), Duration::ZERO);

        s.set_decoded_frontier(Duration::from_millis(900));
        s.set_decoded_frontier(Duration::from_millis(400));

        assert_eq!(s.decoded_frontier(), Duration::from_millis(900));
    }

    #[kithara::test]
    fn cached_projects_the_byte_prefix_onto_the_timeline() {
        let s = PlayheadState::new();
        s.set_duration(Some(Duration::from_secs(200)));
        s.set_cached(CachedSpan::BytePrefix {
            cached: 250,
            total: 1000,
        });
        assert_eq!(s.cached(), Duration::from_secs(50));
    }

    #[kithara::test]
    fn cached_covers_the_whole_track_once_every_byte_landed() {
        let s = PlayheadState::new();
        s.set_duration(Some(Duration::from_secs(187)));
        s.set_cached(CachedSpan::BytePrefix {
            cached: 2_994_349,
            total: 2_994_349,
        });
        assert_eq!(s.cached(), Duration::from_secs(187));
    }

    /// The download side reports bytes long before an MP3's duration settles,
    /// so the fraction has to survive until a duration exists to project it on.
    #[kithara::test]
    fn cached_survives_a_duration_that_settles_after_the_bytes_landed() {
        let s = PlayheadState::new();
        s.set_cached(CachedSpan::BytePrefix {
            cached: 1000,
            total: 1000,
        });
        assert_eq!(s.cached(), Duration::ZERO);

        s.set_duration(Some(Duration::from_secs(120)));
        assert_eq!(s.cached(), Duration::from_secs(120));
    }

    #[kithara::test]
    fn cached_ignores_an_unknown_total_size() {
        let s = PlayheadState::new();
        s.set_duration(Some(Duration::from_secs(100)));
        s.set_cached(CachedSpan::BytePrefix {
            cached: 500,
            total: 1000,
        });
        s.set_cached(CachedSpan::BytePrefix {
            cached: 900,
            total: 0,
        });
        assert_eq!(s.cached(), Duration::from_secs(50));
    }

    #[kithara::test]
    fn cached_duration_reports_exact_span_and_clamps_to_duration() {
        let s = PlayheadState::new();
        s.set_duration(Some(Duration::from_secs(120)));
        s.set_cached(CachedSpan::Duration(Duration::from_millis(42_500)));
        assert_eq!(s.cached(), Duration::from_millis(42_500));

        s.set_cached(CachedSpan::Duration(Duration::from_secs(180)));
        assert_eq!(s.cached(), Duration::from_secs(120));

        s.set_cached(CachedSpan::Duration(Duration::ZERO));
        assert_eq!(s.cached(), Duration::ZERO);
    }

    #[kithara::test]
    fn cached_duration_reports_before_duration_settles_and_clamps_once_known() {
        let s = PlayheadState::new();
        s.set_cached(CachedSpan::Duration(Duration::from_secs(30)));
        assert_eq!(s.cached(), Duration::from_secs(30));

        s.set_duration(Some(Duration::from_secs(20)));
        assert_eq!(s.cached(), Duration::from_secs(20));
    }
}
