use std::collections::VecDeque;

use bytes::Bytes;
use kithara_platform::sync::Arc;

use crate::{BroadcastResult, config::BroadcastConfig, segment::Segment};

/// Shareable view of a rendered playlist and its retained segments.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PlaylistSnapshot {
    pub playlist: Arc<str>,
    pub segments: Arc<[Segment]>,
    pub is_finished: bool,
    /// Native leading PCM delay of the current encoder, in input frames.
    /// Unknown for standalone windows without an encoder.
    pub encoder_delay_frames: Option<u32>,
}

impl PlaylistSnapshot {
    /// No retained segments and no encoder delay.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            playlist: Arc::from(""),
            segments: Arc::<[Segment]>::from([]),
            is_finished: false,
            encoder_delay_frames: None,
        }
    }

    /// Bytes of the retained segment `seq`.
    #[must_use]
    pub fn segment(&self, seq: u64) -> Option<Bytes> {
        self.segments
            .iter()
            .find(|segment| segment.seq == seq)
            .map(|segment| segment.bytes.clone())
    }
}

/// Owner of the live playlist window and grace retention.
#[derive(Debug)]
pub struct LiveWindow {
    segments: VecDeque<Segment>,
    finished: bool,
    discontinuity_sequence: u64,
    target_seconds: u64,
    retention: usize,
    window: usize,
}

impl LiveWindow {
    /// Open the window described by a valid broadcast configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when the configuration cannot form a valid window.
    pub fn new<S>(config: &BroadcastConfig<S>) -> BroadcastResult<Self> {
        config.validate()?;

        Ok(Self {
            window: config.window,
            retention: config.window + config.grace,
            target_seconds: config.target_seconds()?,
            discontinuity_sequence: 0,
            segments: VecDeque::with_capacity(config.window + config.grace),
            finished: false,
        })
    }

    /// End the stream: the playlist gains `EXT-X-ENDLIST`.
    pub fn finish(&mut self) {
        self.finished = true;
    }

    /// Append a closed segment, evicting whatever falls past the retention.
    pub fn push(&mut self, segment: Segment) {
        self.segments.push_back(segment);

        if self.segments.len() > self.window {
            let unlisted = self.segments.len() - self.window - 1;
            if self.segments[unlisted].discontinuity {
                self.discontinuity_sequence += 1;
            }
        }
        while self.segments.len() > self.retention {
            self.segments.pop_front();
        }
    }

    fn render(&self) -> String {
        let evicted = self.segments.len().saturating_sub(self.window);
        let listed = self.segments.range(evicted..);
        let target = self.target_seconds;
        let media_sequence = listed.clone().next().map_or(0, |segment| segment.seq);
        let discontinuity_sequence = self.discontinuity_sequence;

        let mut playlist = format!(
            "#EXTM3U\n\
             #EXT-X-VERSION:3\n\
             #EXT-X-TARGETDURATION:{target}\n\
             #EXT-X-MEDIA-SEQUENCE:{media_sequence}\n\
             #EXT-X-DISCONTINUITY-SEQUENCE:{discontinuity_sequence}\n"
        );
        for segment in listed {
            if segment.discontinuity {
                playlist.push_str("#EXT-X-DISCONTINUITY\n");
            }
            let seconds = f64::from(segment.duration_ts) / f64::from(segment.timescale);
            playlist.push_str(&format!("#EXTINF:{seconds:.3},\nseg/{}.aac\n", segment.seq));
        }
        if self.finished {
            playlist.push_str("#EXT-X-ENDLIST\n");
        }
        playlist
    }

    /// Snapshot the playlist and retained segments.
    #[must_use]
    pub fn snapshot(&self) -> PlaylistSnapshot {
        PlaylistSnapshot {
            playlist: Arc::from(self.render()),
            segments: self.segments.iter().cloned().collect(),
            is_finished: self.finished,
            encoder_delay_frames: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use kithara_platform::time::Duration;
    use kithara_test_utils::{
        bufpool::{TestPools, pools},
        kithara,
    };
    use kithara_worker::{Worker, WorkerConfig};

    use super::LiveWindow;
    use crate::{config::BroadcastConfig, consts, segment::Segment};

    fn config() -> BroadcastConfig<TestPools> {
        BroadcastConfig::builder(Worker::new(WorkerConfig::new()), pools()).build()
    }

    fn listed_window() -> usize {
        config().window
    }

    fn window() -> LiveWindow {
        LiveWindow::new(&config()).expect("window")
    }

    fn segment(seq: u64, discontinuity: bool) -> Segment {
        Segment {
            seq,
            bytes: Bytes::from(vec![u8::try_from(seq % 256).expect("fits"); 8]),
            duration_ts: consts::DURATION_TS,
            discontinuity,
            timescale: consts::TIMESCALE,
        }
    }

    fn fill(window: &mut LiveWindow, count: u64) {
        fill_from(window, 0, count);
    }

    fn fill_from(window: &mut LiveWindow, first: u64, count: u64) {
        for seq in first..first + count {
            window.push(segment(seq, false));
        }
    }

    fn listed() -> u64 {
        u64::try_from(listed_window()).expect("the window fits a sequence number")
    }

    #[kithara::test(native)]
    fn the_playlist_holds_the_last_window_of_segments() {
        let mut window = window();

        fill(&mut window, 10);

        assert_eq!(
            window.snapshot().playlist.as_ref(),
            "#EXTM3U\n\
             #EXT-X-VERSION:3\n\
             #EXT-X-TARGETDURATION:4\n\
             #EXT-X-MEDIA-SEQUENCE:4\n\
             #EXT-X-DISCONTINUITY-SEQUENCE:0\n\
             #EXTINF:4.011,\n\
             seg/4.aac\n\
             #EXTINF:4.011,\n\
             seg/5.aac\n\
             #EXTINF:4.011,\n\
             seg/6.aac\n\
             #EXTINF:4.011,\n\
             seg/7.aac\n\
             #EXTINF:4.011,\n\
             seg/8.aac\n\
             #EXTINF:4.011,\n\
             seg/9.aac\n"
        );
    }

    #[kithara::test(native)]
    fn an_evicted_segment_stays_fetchable_for_the_grace() {
        let mut window = window();

        fill(&mut window, 10);
        let snapshot = window.snapshot();

        assert!(
            snapshot.segment(3).is_some(),
            "the segment evicted into the grace is still fetchable"
        );
        assert!(
            snapshot.segment(0).is_none(),
            "the segment past the grace is gone"
        );
        assert!(snapshot.segment(9).is_some());
    }

    #[kithara::test(native)]
    fn a_discontinuous_segment_carries_the_tag() {
        let mut window = window();

        window.push(segment(0, false));
        window.push(segment(1, true));

        assert_eq!(
            window.snapshot().playlist.as_ref(),
            "#EXTM3U\n\
             #EXT-X-VERSION:3\n\
             #EXT-X-TARGETDURATION:4\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-DISCONTINUITY-SEQUENCE:0\n\
             #EXTINF:4.011,\n\
             seg/0.aac\n\
             #EXT-X-DISCONTINUITY\n\
             #EXTINF:4.011,\n\
             seg/1.aac\n"
        );
    }

    #[kithara::test(native)]
    fn the_discontinuity_sequence_counts_the_tags_that_left_the_playlist() {
        let mut window = window();

        window.push(segment(0, true));
        fill_from(&mut window, 1, listed() - 1);
        assert!(
            window
                .snapshot()
                .playlist
                .contains("#EXT-X-DISCONTINUITY-SEQUENCE:0\n"),
            "a listed discontinuity is still the client's to see"
        );

        window.push(segment(listed(), false));
        let snapshot = window.snapshot();

        assert!(
            snapshot
                .playlist
                .contains("#EXT-X-DISCONTINUITY-SEQUENCE:1\n"),
            "{}",
            snapshot.playlist
        );
        assert!(
            !snapshot.playlist.contains("#EXT-X-DISCONTINUITY\n"),
            "the discontinuous segment left the playlist"
        );
    }

    #[kithara::test(native)]
    fn a_live_playlist_has_no_endlist_and_a_finished_one_does() {
        let mut window = window();
        fill(&mut window, 3);

        let live = window.snapshot();
        window.finish();
        let finished = window.snapshot();

        assert!(!live.playlist.contains("#EXT-X-ENDLIST"));
        assert!(!live.is_finished);
        assert_eq!(
            finished.playlist.as_ref(),
            format!("{}#EXT-X-ENDLIST\n", live.playlist)
        );
        assert!(finished.is_finished);
        assert_eq!(
            window.snapshot().playlist,
            finished.playlist,
            "a finished playlist stays put"
        );
    }

    #[kithara::test(native)]
    fn the_target_duration_is_the_configured_one_whatever_the_window_holds() {
        let mut window = window();
        let empty = window.snapshot();

        window.push(segment(0, false));
        let running = window.snapshot();
        window.push(Segment {
            duration_ts: 6 * consts::TIMESCALE,
            ..segment(1, false)
        });
        let overlong = window.snapshot();

        for playlist in [&empty, &running, &overlong] {
            assert!(
                playlist.playlist.contains("#EXT-X-TARGETDURATION:4\n"),
                "a client is told one target duration for the life of the stream: {}",
                playlist.playlist
            );
        }
    }

    #[kithara::test(native)]
    fn a_window_of_short_segments_keeps_the_configured_target_duration() {
        let mut window = window();

        window.push(Segment {
            duration_ts: consts::TIMESCALE / 2,
            ..segment(0, true)
        });

        assert!(
            window
                .snapshot()
                .playlist
                .contains("#EXT-X-TARGETDURATION:4\n"),
            "a drop-truncated segment must not lower what the client was told: {}",
            window.snapshot().playlist
        );
    }

    #[kithara::test(native)]
    fn an_empty_window_renders_a_playlist_with_no_segments() {
        assert_eq!(
            window().snapshot().playlist.as_ref(),
            "#EXTM3U\n\
             #EXT-X-VERSION:3\n\
             #EXT-X-TARGETDURATION:4\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-DISCONTINUITY-SEQUENCE:0\n"
        );
    }

    #[kithara::test(native)]
    fn the_rendered_playlist_is_grammatical_hls() {
        let mut window = window();
        fill(&mut window, 10);
        window.push(segment(10, true));

        let live = window.snapshot();
        let parsed = hls_m3u8::MediaPlaylist::try_from(live.playlist.as_ref())
            .expect("the live playlist parses");
        assert_eq!(parsed.media_sequence, 5);
        assert_eq!(parsed.discontinuity_sequence, 0);
        assert_eq!(parsed.segments.iter().count(), listed_window());
        assert!(!parsed.has_end_list);

        window.finish();
        let finished = window.snapshot();
        let parsed = hls_m3u8::MediaPlaylist::try_from(finished.playlist.as_ref())
            .expect("the finished playlist parses");
        assert!(parsed.has_end_list);
    }

    #[kithara::test(native)]
    fn a_window_the_playlist_rules_reject_is_refused() {
        let mut config = config();
        config.window = 0;
        assert!(LiveWindow::new(&config).is_err());
        config.window = 6;
        config.sample_rate = 0;
        assert!(LiveWindow::new(&config).is_err());
        config.sample_rate = 48_000;
        config.segment_target = Duration::from_millis(500);
        config.window = 5;
        assert!(LiveWindow::new(&config).is_err());
    }
}
