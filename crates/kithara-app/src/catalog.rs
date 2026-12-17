use std::collections::BTreeMap;

use kithara::{
    decode::TrackMetadata,
    events::TrackId,
    play::ResourceSrc,
    queue::{QueueError, TrackEntry, Transition},
};
use kithara_app_library::{
    InvalidPlayable, LibrarySource, Playable, ResolvedStream, SourceFault, StreamAccess,
};

use crate::{
    config::AppConfig,
    pools::{AppQueueControl, AppTrackSource},
    sources::{build_resolved_source, build_source},
};

#[must_use]
pub(crate) fn canonical_source(url: &str) -> String {
    ResourceSrc::parse(url).map_or_else(|_| url.to_string(), |src| src.to_string())
}

/// Typed failure from loading or switching a catalogue track.
#[derive(Debug, derive_more::Display, derive_more::Error, derive_more::From)]
pub enum CatalogError {
    #[from]
    #[display("{_0}")]
    InvalidPlayable(#[error(source)] InvalidPlayable),
    /// Not a chain link: [`SourceFault`] is a typed fault, not an error.
    #[from]
    #[error(ignore)]
    #[display("source stream resolution failed: {}", _0.kind())]
    Source(SourceFault),
    #[display("direct byte stream playback is not supported by the URL queue")]
    DirectUnsupported,
    #[from]
    #[display("{_0}")]
    Queue(#[error(source)] QueueError),
}

/// Resolves a stream from `source`, selecting URL issuance vs direct byte
/// access before execution and never falling back from one to the other.
///
/// # Errors
/// Returns the provider's typed [`SourceFault`] or [`CatalogError::DirectUnsupported`].
pub fn resolve_from_source(
    source: &dyn LibrarySource,
    item_id: &str,
    quality: Option<&str>,
) -> Result<ResolvedStream, CatalogError> {
    match source.stream_access() {
        StreamAccess::Url => source
            .resolve_stream(item_id, quality)
            .map_err(CatalogError::Source),
        StreamAccess::Direct => {
            let _direct = source.open_stream(item_id).map_err(CatalogError::Source)?;
            Err(CatalogError::DirectUnsupported)
        }
    }
}

struct CatalogEntry {
    playable: Playable,
    active_quality: Option<String>,
    resolved: Option<ResolvedStream>,
}

/// Immutable catalogue descriptions of the tracks one deck has loaded.
#[derive(Default)]
pub struct Catalog {
    entries: BTreeMap<TrackId, CatalogEntry>,
}

impl Catalog {
    #[cfg(feature = "gui")]
    pub(crate) fn get(&self, id: TrackId) -> Option<&Playable> {
        self.entries.get(&id).map(|entry| &entry.playable)
    }

    /// Loads a catalogue track with an optional owner-resolved stream,
    /// retaining an existing resource with the same identity unless its
    /// resolved URL, headers, or cache scope changed.
    ///
    /// # Errors
    /// Returns invalid drag data, a typed source fault, or the queue's refusal.
    pub fn load_onto_resolved(
        &mut self,
        queue: &AppQueueControl,
        track: &Playable,
        resolved: Option<ResolvedStream>,
        config: &AppConfig,
    ) -> Result<(), CatalogError> {
        track.validate()?;
        let queued = queue.tracks();
        self.entries
            .retain(|id, _| queued.iter().any(|entry| entry.id == *id));
        let id = match self.entry_for(track, &queued) {
            Some(id) => self.refresh_existing(id, track, resolved, queue, &queued, config)?,
            None => self.append_new(track, resolved, queue, config)?,
        };
        let transition = if queue.is_playing() {
            Transition::Crossfade
        } else {
            Transition::None
        };
        queue.select(id, transition)?;
        Ok(())
    }

    /// The loaded entry standing for `track`: one carrying the same identity,
    /// or the queue row whose URL is `track`'s canonical source.
    fn entry_for(&self, track: &Playable, queued: &[TrackEntry]) -> Option<TrackId> {
        track.identity.as_ref().map_or_else(
            || {
                let source = canonical_source(&track.source);
                queued
                    .iter()
                    .find(|entry| entry.url.as_deref() == Some(source.as_str()))
                    .map(|entry| entry.id)
            },
            |identity| {
                self.entries.iter().find_map(|(id, previous)| {
                    (previous.playable.identity.as_ref() == Some(identity)).then_some(*id)
                })
            },
        )
    }

    /// The stream `id` must switch to because it differs from the stored one.
    fn next_resolved(
        &self,
        id: TrackId,
        track: &Playable,
        resolved: Option<ResolvedStream>,
    ) -> Result<Option<ResolvedStream>, CatalogError> {
        let Some(entry) = self.entries.get(&id) else {
            return Ok(None);
        };
        let candidate = match resolved {
            Some(stream) => Some(stream),
            None if !track.choices.is_empty() => {
                Some(track.resolve_stream(entry.active_quality.as_deref())?)
            }
            None => None,
        };
        Ok(candidate.filter(|next| entry.resolved.as_ref() != Some(next)))
    }

    /// Points the entry `id` at `track`, replacing its queue source only when
    /// the resolved stream changed, and yields the entry's id.
    fn refresh_existing(
        &mut self,
        id: TrackId,
        track: &Playable,
        resolved: Option<ResolvedStream>,
        queue: &AppQueueControl,
        queued: &[TrackEntry],
        config: &AppConfig,
    ) -> Result<TrackId, CatalogError> {
        let Some(next_resolved) = self.next_resolved(id, track, resolved)? else {
            if let Some(entry) = self.entries.get_mut(&id) {
                entry.playable = track.clone();
            }
            return Ok(id);
        };
        let replacement = build_resolved_track_source(track, &next_resolved, config)?;
        if queue.current().is_some_and(|current| current.id == id) {
            queue.replace_source(id, replacement)?;
            if let Some(entry) = self.entries.get_mut(&id) {
                entry.resolved = Some(next_resolved);
                entry.playable = track.clone();
            }
            return Ok(id);
        }
        let index = queued
            .iter()
            .position(|entry| entry.id == id)
            .ok_or(QueueError::UnknownTrackId(id))?;
        let next_id = TrackId::allocate();
        queue.replace_at_with_id(index, next_id, replacement)?;
        if let Some(mut updated) = self.entries.remove(&id) {
            updated.resolved = Some(next_resolved);
            updated.playable = track.clone();
            self.entries.insert(next_id, updated);
        }
        Ok(next_id)
    }

    /// Appends `track` as a fresh queue row, tracking an entry when the track
    /// carries a choice list or an identity.
    fn append_new(
        &mut self,
        track: &Playable,
        resolved: Option<ResolvedStream>,
        queue: &AppQueueControl,
        config: &AppConfig,
    ) -> Result<TrackId, CatalogError> {
        let (source, stored_resolved) = match resolved {
            Some(stream) => {
                let built = build_resolved_track_source(track, &stream, config)?;
                (built, Some(stream))
            }
            None if track.choices.is_empty() => (plain_track_source(track, config), None),
            None => {
                let stream = track.resolve_stream(None)?;
                let built = build_resolved_track_source(track, &stream, config)?;
                (built, Some(stream))
            }
        };
        let id = queue.append(source)?;
        if !track.choices.is_empty() || track.identity.is_some() {
            let initial_quality = initial_choice_label(track);
            self.entries.insert(
                id,
                CatalogEntry {
                    playable: track.clone(),
                    active_quality: initial_quality,
                    resolved: stored_resolved,
                },
            );
        }
        Ok(id)
    }

    #[cfg(feature = "gui")]
    pub(crate) fn remove(&mut self, id: TrackId) {
        self.entries.remove(&id);
    }

    /// Selects an available source for `id` using an optional owner-resolved stream.
    ///
    /// # Errors
    /// Returns a stale/unavailable choice, typed source fault, or the queue's refusal.
    pub fn select_quality_resolved(
        &mut self,
        queue: &AppQueueControl,
        id: TrackId,
        variant: Option<usize>,
        resolved: Option<ResolvedStream>,
        config: &AppConfig,
    ) -> Result<(), CatalogError> {
        if queue
            .current()
            .is_none_or(|track| track.id != id || track.source_changing)
        {
            return Err(QueueError::NotReady(id).into());
        }
        let entry = self.entries.get_mut(&id).ok_or(QueueError::NotReady(id))?;
        let choice = select_choice(&entry.playable, variant).ok_or(QueueError::NotReady(id))?;
        let label = choice.label.clone();
        let next_resolved = match resolved {
            Some(stream) => stream,
            None => entry.playable.resolve_stream(Some(&label))?,
        };
        let current = queue
            .track_source(id)
            .ok_or(QueueError::UnknownTrackId(id))?;
        if entry.resolved.as_ref() == Some(&next_resolved)
            && current.uri() == Some(next_resolved.url.as_str())
        {
            entry.active_quality = Some(label);
            return Ok(());
        }
        let replacement = build_resolved_track_source(&entry.playable, &next_resolved, config)?;
        queue.replace_source(id, replacement)?;
        entry.active_quality = Some(label);
        entry.resolved = Some(next_resolved);
        Ok(())
    }
}

fn select_choice(
    track: &Playable,
    variant: Option<usize>,
) -> Option<&kithara_app_library::PlaybackChoice> {
    variant.map_or_else(
        || track.choices.iter().find(|choice| choice.adaptive),
        |index| track.choices.get(index).filter(|choice| !choice.adaptive),
    )
}

fn initial_choice_label(track: &Playable) -> Option<String> {
    let initial = url::Url::parse(&track.source).ok()?;
    track
        .choices
        .iter()
        .find(|choice| choice.source == initial)
        .map(|choice| choice.label.clone())
}

fn plain_track_source(track: &Playable, config: &AppConfig) -> AppTrackSource {
    let mut source = build_source(&track.source, config);
    attach_metadata(&mut source, track);
    source
}

fn build_resolved_track_source(
    track: &Playable,
    stream: &ResolvedStream,
    config: &AppConfig,
) -> Result<AppTrackSource, CatalogError> {
    let mut source = build_resolved_source(stream, config)?;
    attach_metadata(&mut source, track);
    Ok(source)
}

fn attach_metadata(source: &mut AppTrackSource, track: &Playable) {
    if let AppTrackSource::Config(resource) = source {
        resource.set_metadata(TrackMetadata {
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            ..TrackMetadata::default()
        });
        if let Some(artwork) = &track.artwork {
            resource.set_artwork(ResourceSrc::Url(artwork.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test(native)]
    fn a_source_is_normalized_like_queue_urls() {
        assert_eq!(
            canonical_source("HTTPS://Example.COM:443/a.mp3"),
            "https://example.com/a.mp3"
        );
        assert_eq!(canonical_source("/music/b.mp3"), "/music/b.mp3");
        assert_eq!(canonical_source("not a source"), "not a source");
    }

    #[kithara::test(native)]
    fn catalog_error_keeps_its_cause_chain() {
        use std::error::Error as _;

        assert!(CatalogError::from(InvalidPlayable).source().is_some());
        let refused = CatalogError::from(QueueError::UnknownTrackId(TrackId::allocate()));
        assert!(refused.source().is_some());
        let fault = CatalogError::from(SourceFault::AuthExpired);
        assert!(fault.source().is_none());
        assert_eq!(
            fault.to_string(),
            "source stream resolution failed: auth_expired"
        );
        assert_eq!(
            CatalogError::DirectUnsupported.to_string(),
            "direct byte stream playback is not supported by the URL queue"
        );
    }

    #[cfg(feature = "gui")]
    mod source_resolution_tests {
        use std::{
            convert::Infallible,
            sync::atomic::{AtomicUsize, Ordering},
        };

        use ::kithara::{
            host::HostConfig,
            platform::CancelScope,
            play::{Headers, ResourcePrep},
            queue::QueueConfig,
            ui::{module::IconName, render::TableRow},
        };
        use kithara_app_library::{
            BranchNode, DirectStream, PageStatus, PlaybackChoice, SourceCapabilities,
        };
        use kithara_config::Configure;
        use kithara_test_utils::{kithara, off_thread::OffThread};
        use url::Url;

        use super::*;

        struct StubSource {
            branch: BranchNode,
            access: StreamAccess,
            resolved: Result<ResolvedStream, SourceFault>,
            open_fault: Option<SourceFault>,
            resolve_calls: AtomicUsize,
            open_calls: AtomicUsize,
        }

        impl StubSource {
            fn url_source(resolved: Result<ResolvedStream, SourceFault>) -> Self {
                Self {
                    branch: BranchNode::new("stub", "Stub".to_owned(), IconName::Folder),
                    access: StreamAccess::Url,
                    resolved,
                    open_fault: None,
                    resolve_calls: AtomicUsize::new(0),
                    open_calls: AtomicUsize::new(0),
                }
            }

            fn direct_source(open_fault: Option<SourceFault>) -> Self {
                Self {
                    branch: BranchNode::new("stub", "Stub".to_owned(), IconName::Folder),
                    access: StreamAccess::Direct,
                    resolved: Err(SourceFault::Unsupported("resolve_stream")),
                    open_fault,
                    resolve_calls: AtomicUsize::new(0),
                    open_calls: AtomicUsize::new(0),
                }
            }
        }

        impl LibrarySource for StubSource {
            fn analysis_key(&self, _row: usize) -> Option<&str> {
                None
            }

            fn branch(&self) -> &BranchNode {
                &self.branch
            }

            fn capabilities(&self) -> SourceCapabilities {
                SourceCapabilities::default()
            }

            fn expand(&mut self, _node: &str) {}

            fn id(&self) -> &str {
                "stub"
            }

            fn row_key(&self, _row: usize) -> Option<&str> {
                None
            }

            fn rows(&self, _selected: Option<&str>) -> Vec<TableRow<'_>> {
                Vec::new()
            }

            fn select(&mut self, _node: &str) {}

            fn status(&self) -> PageStatus {
                PageStatus::Ready
            }

            fn tick(&mut self) {}

            fn stream_access(&self) -> StreamAccess {
                self.access
            }

            fn resolve_stream(
                &self,
                _item_id: &str,
                _quality: Option<&str>,
            ) -> Result<ResolvedStream, SourceFault> {
                self.resolve_calls.fetch_add(1, Ordering::SeqCst);
                self.resolved.clone()
            }

            fn open_stream(&self, _item_id: &str) -> Result<DirectStream, SourceFault> {
                self.open_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(fault) = self.open_fault {
                    return Err(fault);
                }
                Ok(Box::new(std::io::Cursor::new(b"audio")))
            }
        }

        #[kithara::test(native)]
        fn resolve_from_source_selects_access_before_execution_and_preserves_typed_fault() {
            let url_source = StubSource::url_source(Err(SourceFault::RateLimited {
                retry_after_secs: Some(30),
            }));
            let err = resolve_from_source(&url_source, "stub:track:1", None)
                .expect_err("rate limit fault must propagate");
            assert!(matches!(
                err,
                CatalogError::Source(SourceFault::RateLimited {
                    retry_after_secs: Some(30)
                })
            ));
            assert_eq!(url_source.resolve_calls.load(Ordering::SeqCst), 1);
            assert_eq!(url_source.open_calls.load(Ordering::SeqCst), 0);

            let direct_ok = StubSource::direct_source(None);
            let err = resolve_from_source(&direct_ok, "stub:track:1", None)
                .expect_err("direct access must not fall back to URL resolution");
            assert!(matches!(err, CatalogError::DirectUnsupported));
            assert_eq!(direct_ok.resolve_calls.load(Ordering::SeqCst), 0);
            assert_eq!(direct_ok.open_calls.load(Ordering::SeqCst), 1);

            let direct_err = StubSource::direct_source(Some(SourceFault::AuthExpired));
            let err = resolve_from_source(&direct_err, "stub:track:1", None)
                .expect_err("direct fault must propagate");
            assert!(matches!(
                err,
                CatalogError::Source(SourceFault::AuthExpired)
            ));
            assert_eq!(direct_err.resolve_calls.load(Ordering::SeqCst), 0);
            assert_eq!(direct_err.open_calls.load(Ordering::SeqCst), 1);
        }

        /// Runs `job` against a queue mounted on the offline host, on a thread
        /// of its own: the host's calls block, and a test body is an async poll.
        async fn with_mounted_queue<J>(job: J)
        where
            J: FnOnce(&AppQueueControl, &AppConfig) + Send + 'static,
        {
            let owner = OffThread::spawn("catalog-queue", || Ok::<_, Infallible>(()))
                .await
                .expect("owner thread is infallible");
            owner
                .call(move |()| {
                    let scope = CancelScope::new(None);
                    let cancel = scope.token();
                    let config = crate::analysis::fixtures::app_config(
                        &cancel,
                        crate::analysis::fixtures::memory_store(),
                    );
                    let mut host = crate::pools::host(
                        HostConfig::offline(config.worker.pools().clone()).build(),
                    )
                    .expect("offline host");
                    let prep = ResourcePrep::builder()
                        .worker(config.worker.clone())
                        .warp(config.warp.clone())
                        .block_on_underrun(true)
                        .cancel(cancel.child())
                        .build();
                    let queue_config =
                        QueueConfig::with_factory(crate::pools::factory(host.settings()))
                            .prep(prep)
                            .store(config.store.clone())
                            .cancel(cancel.child())
                            .build();
                    let queue = host
                        .insert(crate::pools::AppQueue::new(queue_config))
                        .expect("queue mounts");
                    job(queue.control(), &config);
                    let _ = host.remove(&queue);
                })
                .await;
            owner.close().await;
        }

        #[kithara::test(native, tokio)]
        async fn load_onto_resolved_refreshes_existing_track_when_stream_changes() {
            with_mounted_queue(|control, config| {
                let v1 = Url::parse("https://media.example/v1.mp3").expect("valid URL");
                let v2 = Url::parse("https://media.example/v2.mp3").expect("valid URL");
                let mut track = Playable::new(v1.to_string());
                track.identity = Some("stub:track:1".to_owned());
                track.choices.push(PlaybackChoice {
                    source: v1.clone(),
                    headers: Headers::default(),
                    label: "High".to_owned(),
                    adaptive: false,
                });

                let mut headers_v1 = Headers::default();
                headers_v1.insert("Authorization", "Bearer token-v1");
                let mut source = StubSource::url_source(Ok(ResolvedStream {
                    url: v1.clone(),
                    headers: headers_v1,
                    cache_scope: Some("account:1".to_owned()),
                }));

                let mut catalog = Catalog::default();
                let resolved_v1 = resolve_from_source(&source, "stub:track:1", None)
                    .expect("initial stream resolves");
                catalog
                    .load_onto_resolved(control, &track, Some(resolved_v1), config)
                    .expect("initial source load");
                assert_eq!(control.tracks().len(), 1);
                let id = control.tracks()[0].id;
                assert_eq!(
                    control
                        .track_source(id)
                        .and_then(|src| src.uri().map(str::to_owned)),
                    Some(v1.to_string())
                );

                let mut headers_v2 = Headers::default();
                headers_v2.insert("Authorization", "Bearer token-v2");
                source.resolved = Ok(ResolvedStream {
                    url: v2.clone(),
                    headers: headers_v2,
                    cache_scope: Some("account:2".to_owned()),
                });
                let resolved_v2 = resolve_from_source(&source, "stub:track:1", None)
                    .expect("refreshed stream resolves");
                catalog
                    .load_onto_resolved(control, &track, Some(resolved_v2), config)
                    .expect("refreshed source load");
                assert_eq!(control.tracks().len(), 1);
                let refreshed_id = control.tracks()[0].id;
                assert_eq!(
                    control
                        .track_source(refreshed_id)
                        .and_then(|src| src.uri().map(str::to_owned)),
                    Some(v2.to_string())
                );
                assert_eq!(source.resolve_calls.load(Ordering::SeqCst), 2);
            })
            .await;
        }

        #[kithara::test(native, tokio)]
        async fn load_onto_resolved_refreshes_non_current_track_with_updated_credentials() {
            with_mounted_queue(|control, config| {
                let track1_v1 = Url::parse("https://media.example/t1-v1.mp3").expect("valid URL");
                let track1_v2 = Url::parse("https://media.example/t1-v2.mp3").expect("valid URL");
                let track2_url = Url::parse("https://media.example/t2.mp3").expect("valid URL");

                let mut track1 = Playable::new(track1_v1.to_string());
                track1.identity = Some("stub:track:1".to_owned());
                track1.choices.push(PlaybackChoice {
                    source: track1_v1.clone(),
                    headers: Headers::default(),
                    label: "High".to_owned(),
                    adaptive: false,
                });
                let mut track2 = Playable::new(track2_url.to_string());
                track2.identity = Some("stub:track:2".to_owned());
                track2.choices.push(PlaybackChoice {
                    source: track2_url.clone(),
                    headers: Headers::default(),
                    label: "High".to_owned(),
                    adaptive: false,
                });

                let mut headers_v1 = Headers::default();
                headers_v1.insert("Authorization", "Bearer token-v1");
                let mut headers_v2 = Headers::default();
                headers_v2.insert("Authorization", "Bearer token-v2");

                let mut catalog = Catalog::default();
                catalog
                    .load_onto_resolved(
                        control,
                        &track1,
                        Some(ResolvedStream {
                            url: track1_v1.clone(),
                            headers: headers_v1.clone(),
                            cache_scope: Some("account:1".to_owned()),
                        }),
                        config,
                    )
                    .expect("track 1 initial load");
                catalog
                    .load_onto_resolved(
                        control,
                        &track2,
                        Some(ResolvedStream {
                            url: track2_url.clone(),
                            headers: headers_v1,
                            cache_scope: Some("account:1".to_owned()),
                        }),
                        config,
                    )
                    .expect("track 2 initial load");
                assert_eq!(control.tracks().len(), 2);
                let track2_id = control.tracks()[1].id;

                catalog
                    .load_onto_resolved(
                        control,
                        &track1,
                        Some(ResolvedStream {
                            url: track1_v2.clone(),
                            headers: headers_v2,
                            cache_scope: Some("account:2".to_owned()),
                        }),
                        config,
                    )
                    .expect("reloading non-current track with updated credentials must succeed");

                let tracks = control.tracks();
                assert_eq!(tracks.len(), 2);
                assert_eq!(tracks[1].id, track2_id);
                assert_eq!(
                    control
                        .track_source(tracks[0].id)
                        .and_then(|src| src.uri().map(str::to_owned)),
                    Some(track1_v2.to_string())
                );
            })
            .await;
        }
    }
}
