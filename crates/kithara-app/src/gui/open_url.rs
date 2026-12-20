use kithara::{
    events::TrackId,
    play::{ResourceSrc, SourceFailure, SourceFailureKind},
    queue::TrackStatus,
};

use crate::engine::EngineSnapshot;

/// A URL the open-URL modal accepted and handed to a deck, waiting for the
/// matching queue status.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingUrlLoad {
    pub(crate) deck: &'static str,
    pub(crate) url: String,
    pub(crate) min_seq: u64,
    pub(crate) prior_track_id: Option<TrackId>,
}

/// Host-owned state for the open-URL modal: draft input, recent sources, and
/// the load still waiting on a snapshot.
#[derive(Clone, Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, set)]
pub(crate) struct OpenUrlState {
    #[field(get, copy, vis = "pub(crate)")]
    open: bool,
    #[field(get(deref = false), set, vis = "pub(crate)")]
    input: String,
    #[field(get, set, copy, vis = "pub(crate)")]
    target_deck: &'static str,
    #[field(get(option_borrow_inner = false), set, vis = "pub(crate)")]
    error: Option<String>,
    #[field(get(deref = false), vis = "pub(crate)")]
    recent: Vec<String>,
    pending: Option<PendingUrlLoad>,
}

impl Default for OpenUrlState {
    fn default() -> Self {
        Self {
            open: false,
            input: String::new(),
            target_deck: "a",
            error: None,
            recent: Vec::new(),
            pending: None,
        }
    }
}

impl OpenUrlState {
    const MAX_RECENT: usize = 10;

    pub(crate) fn open_modal(&mut self, focus_deck: &'static str) {
        self.open = true;
        self.error = None;
        self.target_deck = if focus_deck == "b" { "b" } else { "a" };
    }

    pub(crate) fn close_modal(&mut self) {
        self.open = false;
        self.error = None;
    }

    pub(crate) fn record_recent(&mut self, url: String) {
        self.recent.retain(|existing| existing != &url);
        self.recent.insert(0, url);
        self.recent.truncate(Self::MAX_RECENT);
    }

    pub(crate) fn select_recent(&mut self, index: usize) {
        if let Some(url) = self.recent.get(index).cloned() {
            self.input = url;
            self.error = None;
        }
    }

    /// Accepts the drafted source, records it, and closes the modal.
    ///
    /// # Errors
    /// Returns the message stored on the modal when the draft is empty or
    /// `ResourceSrc` rejects it. The modal stays open in both cases.
    pub(crate) fn validate_submit(&mut self) -> Result<(String, &'static str), String> {
        let trimmed = self.input.trim();
        if trimmed.is_empty() {
            return Err(self.reject("Enter a URL or absolute file path"));
        }

        match ResourceSrc::parse(trimmed) {
            Err(err) => Err(self.reject(err.to_string())),
            Ok(src) => {
                let canonical = src.to_string();
                self.record_recent(canonical.clone());
                let deck = self.target_deck;
                self.pending = Some(PendingUrlLoad {
                    deck,
                    url: canonical.clone(),
                    min_seq: 0,
                    prior_track_id: None,
                });
                self.open = false;
                self.error = None;
                Ok((canonical, deck))
            }
        }
    }

    pub(crate) const fn arm_pending(&mut self, min_seq: u64, prior_track_id: Option<TrackId>) {
        if let Some(pending) = &mut self.pending {
            pending.min_seq = min_seq;
            pending.prior_track_id = prior_track_id;
        }
    }

    /// Watches the pending URL load against the latest engine snapshot.
    ///
    /// A matching failed track returns a formatted failure. A loaded or
    /// consumed track clears the wait once the snapshot reflects the armed
    /// command sequence or a new track identity.
    pub(crate) fn observe_snapshot(&mut self, snapshot: &EngineSnapshot) -> Option<String> {
        let pending = self.pending.as_ref()?;
        if snapshot.applied_seq < pending.min_seq {
            return None;
        }
        let deck = snapshot.lettered(pending.deck)?;
        let track = deck
            .current_track_index
            .and_then(|index| deck.tracks.get(index))
            .filter(|track| track.url.as_deref() == Some(pending.url.as_str()))
            .or_else(|| {
                deck.tracks
                    .iter()
                    .find(|track| track.url.as_deref() == Some(pending.url.as_str()))
            })?;
        if pending.min_seq == 0
            && pending.prior_track_id == Some(track.id)
            && matches!(track.status, TrackStatus::Loaded | TrackStatus::Consumed)
        {
            return None;
        }
        match &track.status {
            TrackStatus::Failed(failure) => {
                let formatted = Self::format_source_failure(failure);
                self.pending = None;
                Some(formatted)
            }
            TrackStatus::Loaded | TrackStatus::Consumed => {
                self.pending = None;
                None
            }
            _ => None,
        }
    }

    /// Formats a typed source failure as a category prefix plus its detail.
    pub(crate) fn format_source_failure(failure: &SourceFailure) -> String {
        let prefix = match failure.kind {
            SourceFailureKind::AuthExpired | SourceFailureKind::Forbidden => "Authorization failed",
            SourceFailureKind::Offline
            | SourceFailureKind::TransientNetwork
            | SourceFailureKind::RateLimited { .. } => "Network error",
            SourceFailureKind::Unavailable => "Unavailable",
            SourceFailureKind::UnsupportedMedia | SourceFailureKind::UnsupportedRange => {
                "Unsupported media"
            }
            SourceFailureKind::DrmKeyRefused => "DRM error",
            SourceFailureKind::Cancelled => "Cancelled",
            _ => "Load failed",
        };
        format!("{prefix}: {}", failure.detail)
    }

    fn reject(&mut self, message: impl Into<String>) -> String {
        let error = message.into();
        self.error = Some(error.clone());
        self.open = true;
        error
    }
}

#[cfg(test)]
mod tests {
    use ::kithara::play::{SourceFailure, SourceFailureKind};
    use kithara_test_utils::kithara;

    use super::*;

    fn submit(state: &mut OpenUrlState, input: &str) -> Result<(String, &'static str), String> {
        state.set_input(input.to_owned());
        state.validate_submit()
    }

    #[kithara::test]
    fn empty_submit_keeps_the_modal_open() {
        let mut state = OpenUrlState::default();
        state.open_modal("a");
        let error = submit(&mut state, "   ").expect_err("empty draft is rejected");
        assert_eq!(error, "Enter a URL or absolute file path");
        assert_eq!(state.error(), &Some(error));
        assert!(state.open());
        assert!(state.pending.is_none());
        assert!(state.recent().is_empty());
    }

    #[kithara::test]
    fn invalid_submit_keeps_the_modal_open() {
        let mut state = OpenUrlState::default();
        state.open_modal("b");
        let error = submit(&mut state, "not a source").expect_err("relative text is rejected");
        assert!(!error.is_empty());
        assert_eq!(state.error(), &Some(error));
        assert!(state.open());
        assert_eq!(state.target_deck(), "b");
        assert!(state.pending.is_none());
    }

    #[kithara::test]
    fn valid_http_https_and_m3u8_close_the_modal() {
        let mut state = OpenUrlState::default();

        state.open_modal("a");
        let (http, deck) =
            submit(&mut state, "  http://example.com/track.mp3  ").expect("http URL is accepted");
        assert_eq!(http, "http://example.com/track.mp3");
        assert_eq!(deck, "a");
        assert!(!state.open());
        assert_eq!(state.error(), &None);
        assert_eq!(
            state.pending,
            Some(PendingUrlLoad {
                deck: "a",
                url: "http://example.com/track.mp3".to_owned(),
                min_seq: 0,
                prior_track_id: None,
            })
        );

        state.open_modal("b");
        let (https, deck) =
            submit(&mut state, "https://example.com/track.mp3").expect("https URL is accepted");
        assert_eq!(https, "https://example.com/track.mp3");
        assert_eq!(deck, "b");
        assert!(!state.open());

        state.open_modal("a");
        let (playlist, deck) =
            submit(&mut state, "https://example.com/live.m3u8").expect("m3u8 URL is accepted");
        assert_eq!(playlist, "https://example.com/live.m3u8");
        assert_eq!(deck, "a");
        assert_eq!(
            state.recent().as_slice(),
            [
                "https://example.com/live.m3u8",
                "https://example.com/track.mp3",
                "http://example.com/track.mp3",
            ]
        );
    }

    #[kithara::test]
    fn recent_urls_are_deduplicated_mru_and_capped_at_ten() {
        let mut state = OpenUrlState::default();
        for index in 0..11 {
            state.record_recent(format!("https://example.com/{index}.mp3"));
        }
        assert_eq!(state.recent().len(), OpenUrlState::MAX_RECENT);
        assert_eq!(state.recent()[0], "https://example.com/10.mp3");
        assert_eq!(state.recent()[9], "https://example.com/1.mp3");

        state.record_recent("https://example.com/5.mp3".to_owned());
        assert_eq!(state.recent().len(), OpenUrlState::MAX_RECENT);
        assert_eq!(state.recent()[0], "https://example.com/5.mp3");
        assert_eq!(
            state
                .recent()
                .iter()
                .filter(|url| url.as_str() == "https://example.com/5.mp3")
                .count(),
            1
        );

        state.open_modal("a");
        submit(&mut state, "https://example.com/5.mp3").expect("repeat URL is accepted");
        assert_eq!(state.recent()[0], "https://example.com/5.mp3");
        assert_eq!(state.recent().len(), OpenUrlState::MAX_RECENT);
    }

    #[kithara::test]
    fn selecting_a_recent_url_fills_the_draft() {
        let mut state = OpenUrlState::default();
        state.record_recent("https://example.com/a.mp3".to_owned());
        state.set_error(Some("stale".to_owned()));
        state.select_recent(0);
        assert_eq!(state.input(), "https://example.com/a.mp3");
        assert_eq!(state.error(), &None);
        state.select_recent(4);
        assert_eq!(state.input(), "https://example.com/a.mp3");
    }

    #[kithara::test]
    fn opening_and_closing_the_modal_clears_the_error() {
        let mut state = OpenUrlState::default();
        assert_eq!(state.target_deck(), "a");
        state.set_error(Some("stale".to_owned()));
        state.open_modal("deck");
        assert!(state.open());
        assert_eq!(state.error(), &None);
        assert_eq!(state.target_deck(), "a");
        state.open_modal("b");
        assert_eq!(state.target_deck(), "b");
        state.set_error(Some("stale".to_owned()));
        state.close_modal();
        assert!(!state.open());
        assert_eq!(state.error(), &None);
    }

    #[kithara::test]
    fn source_failures_are_prefixed_by_category() {
        let cases = [
            (SourceFailureKind::AuthExpired, "Authorization failed"),
            (SourceFailureKind::Forbidden, "Authorization failed"),
            (SourceFailureKind::Offline, "Network error"),
            (SourceFailureKind::TransientNetwork, "Network error"),
            (
                SourceFailureKind::RateLimited {
                    retry_after_secs: Some(8),
                },
                "Network error",
            ),
            (SourceFailureKind::Unavailable, "Unavailable"),
            (SourceFailureKind::UnsupportedMedia, "Unsupported media"),
            (SourceFailureKind::UnsupportedRange, "Unsupported media"),
            (SourceFailureKind::DrmKeyRefused, "DRM error"),
            (SourceFailureKind::Cancelled, "Cancelled"),
            (SourceFailureKind::Other, "Load failed"),
        ];
        for (kind, prefix) in cases {
            let failure = SourceFailure::new(kind, "detail");
            assert_eq!(
                OpenUrlState::format_source_failure(&failure),
                format!("{prefix}: detail")
            );
        }
    }

    #[kithara::test]
    fn observe_snapshot_ignores_a_wait_without_a_matching_track() {
        let mut state = OpenUrlState::default();
        assert_eq!(state.observe_snapshot(&EngineSnapshot::unpublished()), None);

        state.open_modal("a");
        submit(&mut state, "https://example.com/track.mp3").expect("valid URL is accepted");
        assert!(state.pending.is_some());
        assert_eq!(state.observe_snapshot(&EngineSnapshot::unpublished()), None);
        assert_eq!(
            state.pending.as_ref().map(|pending| pending.url.as_str()),
            Some("https://example.com/track.mp3")
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod native {
        use ::kithara::{
            effects::GainDb,
            play::{SourceFailure, SourceFailureKind, TrackSettings},
            queue::{TrackEntry, TrackStatus},
            warp::BeatGridId,
        };
        use kithara_test_utils::kithara;

        use super::*;
        use crate::{
            analysis::fixtures,
            deck::{EqMode, TempoPercent},
            engine::DeckSnapshot,
            mix::MixStrip,
            state::UiState,
        };

        fn snapshot_with(
            url: &str,
            status: TrackStatus,
            mut tracks: Vec<TrackEntry>,
        ) -> EngineSnapshot {
            tracks[0].status = status;
            tracks[0].url = Some(url.to_owned());
            let mut ui = UiState::empty();
            ui.tracks = tracks;
            ui.current_track_index = Some(0);
            let mut snapshot = EngineSnapshot::unpublished();
            snapshot.decks.push(
                DeckSnapshot::builder()
                    .id(BeatGridId::allocate()
                        .expect("a fixture deck id fits in the identity space"))
                    .letter("a")
                    .strip(MixStrip::new(0, 1))
                    .eq_bands(vec![GainDb::default(); EqMode::default().bands().len()])
                    .tempo(TempoPercent::DEFAULT)
                    .synced(false)
                    .settings(TrackSettings::default())
                    .state(&ui)
                    .build(),
            );
            snapshot
        }

        async fn queued_tracks(url: &str) -> Vec<TrackEntry> {
            let (host, queue) = fixtures::queue_off().await;
            fixtures::track(&host, 1, url).await;
            queue.tracks()
        }

        #[kithara::test(native, tokio)]
        async fn observe_snapshot_formats_a_failed_pending_load() {
            let url = "https://example.com/track.mp3";
            let snapshot = snapshot_with(
                url,
                TrackStatus::Failed(SourceFailure::new(
                    SourceFailureKind::Unavailable,
                    "missing",
                )),
                queued_tracks(url).await,
            );
            let mut state = OpenUrlState::default();
            state.open_modal("a");
            submit(&mut state, url).expect("valid URL is accepted");

            assert_eq!(
                state.observe_snapshot(&snapshot),
                Some("Unavailable: missing".to_owned())
            );
            assert!(state.pending.is_none());
        }

        #[kithara::test(native, tokio)]
        async fn observe_snapshot_clears_a_loaded_or_consumed_pending_load() {
            let url = "https://example.com/track.mp3";
            for status in [TrackStatus::Loaded, TrackStatus::Consumed] {
                let snapshot = snapshot_with(url, status, queued_tracks(url).await);
                let mut state = OpenUrlState::default();
                state.open_modal("a");
                submit(&mut state, url).expect("valid URL is accepted");

                assert_eq!(state.observe_snapshot(&snapshot), None);
                assert!(state.pending.is_none());
            }
        }

        #[kithara::test(native, tokio)]
        async fn observe_snapshot_keeps_waiting_while_the_track_loads() {
            let url = "https://example.com/track.mp3";
            let snapshot = snapshot_with(url, TrackStatus::Loading, queued_tracks(url).await);
            let mut state = OpenUrlState::default();
            state.open_modal("a");
            submit(&mut state, url).expect("valid URL is accepted");

            assert_eq!(state.observe_snapshot(&snapshot), None);
            assert_eq!(
                state.pending.as_ref().map(|pending| pending.url.as_str()),
                Some(url)
            );
        }

        #[kithara::test(native, tokio)]
        async fn reloading_same_url_waits_for_new_seq_and_reports_failure() {
            let url = "https://example.com/live.m3u8";
            let tracks = queued_tracks(url).await;
            let prior_id = tracks[0].id;
            let mut state = OpenUrlState::default();
            state.open_modal("a");
            submit(&mut state, url).expect("valid URL is accepted");
            state.arm_pending(5, Some(prior_id));

            let mut stale = snapshot_with(url, TrackStatus::Loaded, tracks.clone());
            stale.applied_seq = 4;
            assert_eq!(state.observe_snapshot(&stale), None);
            assert!(state.pending.is_some());

            let mut failed = snapshot_with(
                url,
                TrackStatus::Failed(SourceFailure {
                    kind: SourceFailureKind::TransientNetwork,
                    detail: "connection reset".to_owned(),
                }),
                tracks,
            );
            failed.applied_seq = 5;
            assert_eq!(
                state.observe_snapshot(&failed),
                Some("Network error: connection reset".to_owned())
            );
            assert!(state.pending.is_none());
        }
    }
}
