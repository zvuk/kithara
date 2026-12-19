use kithara::ui::{
    draw::Pt,
    render::{OsFileEvent, Walk},
};

use super::{app::Kithara, reads::ReadRoot};

/// Applies one OS file-drag event: hover lights a deck, drop loads or notices.
pub(crate) fn handle_os_file(state: &mut Kithara, event: OsFileEvent) {
    let pointer = state.ui.cache.pointer().copied();
    match event {
        OsFileEvent::Hovered { at, .. } => {
            let at = at.or(pointer);
            let hovered = hovered_deck(state, at);
            state.ui.cache.set_os_drop_hover(hovered);
        }
        OsFileEvent::HoverLeft => {
            state.ui.cache.set_os_drop_hover(None);
        }
        OsFileEvent::Dropped { path, at } => {
            state.ui.cache.set_os_drop_hover(None);
            let at = at.or(pointer);
            let target = hovered_deck(state, at).unwrap_or_else(|| state.ui.cache.focus_deck());
            platform::handle_dropped_path(state, &path, target);
        }
        _ => {}
    }
}

fn hovered_deck(state: &Kithara, at: Option<Pt>) -> Option<&'static str> {
    let zone = state
        .ui
        .drop_zone_at(at, &Walk::new(&ReadRoot::new(state)))?;
    match zone {
        "deck-a" => Some("a"),
        "deck-b" => Some("b"),
        _ => None,
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod platform {
    use std::{ffi::OsStr, fs, path::Path};

    use kithara_app_library::Playable;

    use crate::{
        engine::Command,
        gui::{app::Kithara, library::listing},
    };

    pub(super) fn handle_dropped_path(
        state: &mut Kithara,
        path: &Path,
        target_letter: &'static str,
    ) {
        let meta = match fs::metadata(path) {
            Ok(meta) => meta,
            Err(err) => {
                state
                    .ui
                    .cache
                    .set_notice(Some(format!("Cannot read dropped item: {err}")));
                return;
            }
        };
        if meta.is_dir() {
            state.picker.picked(Some(path.to_path_buf()));
            return;
        }
        if is_supported_drop_file(path) {
            if let Err(err) = fs::File::open(path) {
                state
                    .ui
                    .cache
                    .set_notice(Some(format!("Cannot read dropped item: {err}")));
                return;
            }
            let Some(url) = path.to_str() else {
                state
                    .ui
                    .cache
                    .set_notice(Some("Unsupported non-UTF-8 file path".to_owned()));
                return;
            };
            let mut track = Playable::new(url.to_owned());
            track.title = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_owned);
            let Some(deck) = state
                .snapshot
                .lettered(target_letter)
                .map(|snapshot| snapshot.id)
            else {
                return;
            };
            state.ui.cache.focus(target_letter);
            state.ui.cache.set_notice(None);
            state.send(Command::LoadOntoDeck {
                deck,
                track: Box::new(track),
                resolved: None,
            });
            return;
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("file");
        state
            .ui
            .cache
            .set_notice(Some(format!("Unsupported file type: {name}")));
    }

    /// Whether a dropped path is a library audio file or an HLS playlist.
    pub(super) fn is_supported_drop_file(path: &Path) -> bool {
        listing::playable(path)
            || path.extension().and_then(OsStr::to_str).is_some_and(|ext| {
                ext.eq_ignore_ascii_case("m3u8") || ext.eq_ignore_ascii_case("m3u")
            })
    }

    #[cfg(test)]
    mod tests {
        use std::{
            convert::Infallible,
            path::{Path, PathBuf},
        };

        use ::kithara::ui::{
            draw::Pt,
            render::{OsFileEvent, Walk},
        };
        use kithara_test_fixtures::assets;
        use kithara_test_utils::{TestTempDir, kithara, off_thread::OffThread};

        use super::is_supported_drop_file;
        use crate::{
            analysis::fixtures::long_wav,
            engine::{Command, Envelope},
            gui::{message::Message, reads::ReadRoot, rig::Rig},
            pools::AppQueueControl,
        };

        async fn on_rig(job: impl FnOnce(&mut Rig) + Send + 'static) {
            let rig = OffThread::spawn("app-host", || Ok::<_, Infallible>(Rig::offline()))
                .await
                .expect("rig fixture is infallible");
            rig.call(job).await;
            rig.close().await;
        }

        fn drop_path(rig: &mut Rig, path: PathBuf, at: Option<Pt>) {
            rig.message(Message::OsFile(OsFileEvent::Dropped { path, at }));
        }

        fn start_playing(rig: &mut Rig, source: &str) -> AppQueueControl {
            rig.pump();
            let queue = rig.queues[0].clone();
            queue
                .append(source)
                .expect("deck A takes the playing track");
            queue.play();
            rig.until(
                "deck A plays",
                Rig::DEADLINE,
                |_| {},
                |_| queue.is_playing(),
            );
            queue
        }

        fn take_load(rig: &mut Rig) -> Envelope {
            loop {
                let envelope = rig
                    .commands
                    .try_recv()
                    .expect("the drop sends a load command");
                if matches!(envelope.command, Command::LoadOntoDeck { .. }) {
                    return envelope;
                }
            }
        }

        fn apply_load(rig: &mut Rig, envelope: Envelope) {
            rig.engine.apply(envelope);
            rig.pump();
        }

        fn deck_point(rig: &Rig, zone: &str) -> Pt {
            let size = rig.ui.ui.cache.window.size();
            let root = ReadRoot::new(&rig.ui);
            let reads = Walk::new(&root);
            let mut y = 0.0_f32;
            while y < size.height {
                let mut x = 0.0_f32;
                while x < size.width {
                    let at = Pt { x, y };
                    if rig.ui.ui.drop_zone_at(Some(at), &reads) == Some(zone) {
                        return at;
                    }
                    x += 8.0;
                }
                y += 8.0;
            }
            panic!("the window has no `{zone}` drop zone");
        }

        fn tree_rows(rig: &Rig) -> Vec<(u8, String)> {
            rig.ui
                .library
                .tree()
                .into_iter()
                .map(|row| (row.depth, row.label.to_owned()))
                .collect()
        }

        fn queue_urls(rig: &Rig, index: usize) -> Vec<Option<String>> {
            rig.queues[index]
                .tracks()
                .into_iter()
                .map(|track| track.url)
                .collect()
        }

        #[kithara::test(native, timeout(Long))]
        fn supported_drop_file_accepts_audio_and_playlists() {
            for accepted in [
                "track.mp3",
                "track.flac",
                "track.wav",
                "live.m3u8",
                "LIVE.M3U8",
                "list.m3u",
            ] {
                assert!(
                    is_supported_drop_file(Path::new(accepted)),
                    "expected {accepted}"
                );
            }
            for rejected in ["notes.txt", "doc.pdf", "README"] {
                assert!(
                    !is_supported_drop_file(Path::new(rejected)),
                    "rejected {rejected}"
                );
            }
        }

        #[kithara::test(native, tokio, timeout(Long))]
        async fn dropping_a_directory_adds_a_music_folder_without_stopping_playback(
            long_wav: String,
        ) {
            let dir = TestTempDir::new();
            let folder = dir.path().to_path_buf();
            let folder_name = folder
                .file_name()
                .and_then(|name| name.to_str())
                .expect("utf-8 folder name")
                .to_owned();

            on_rig(move |rig| {
                let queue = start_playing(rig, &long_wav);
                let before = queue_urls(rig, 0);

                drop_path(rig, folder, None);
                rig.frame();
                rig.pump();

                let rows = tree_rows(rig);
                let at = rows
                    .iter()
                    .position(|(_, label)| label == "Music Folders")
                    .unwrap_or_else(|| panic!("the tree draws Music Folders: {rows:?}"));
                rig.ui.library.toggle(at);
                let rows = tree_rows(rig);
                assert_eq!(
                    rows.get(at + 1),
                    Some(&(2, folder_name)),
                    "the dropped folder appears under Music Folders: {rows:?}"
                );
                assert_eq!(queue_urls(rig, 0), before);
                assert!(rig.queues[1].tracks().is_empty());
                assert!(queue.is_playing());
                assert!(rig.ui.ui.cache.notice().is_none());
            })
            .await;
        }

        #[kithara::test(native, tokio, timeout(Long))]
        fn dropping_a_supported_file_over_deck_b_loads_deck_b() {
            let dir = TestTempDir::new();
            let track = dir.write("song.wav", assets::sine_wav_a440_2s().bytes());
            let source = track.to_str().expect("utf-8 wav path").to_owned();

            on_rig(move |rig| {
                rig.pump();
                rig.ui.ui.cache.focus("a");
                let at = deck_point(rig, "deck-b");
                drop_path(rig, track, Some(at));

                assert_eq!(rig.ui.ui.cache.focus_deck(), "b");
                let envelope = take_load(rig);
                match &envelope.command {
                    Command::LoadOntoDeck { deck, track, .. } => {
                        assert_eq!(*deck, rig.deck("b"));
                        assert_eq!(track.source, source);
                    }
                    other => panic!("expected LoadOntoDeck for deck B, got {other:?}"),
                }
                apply_load(rig, envelope);
                assert!(rig.queues[0].tracks().is_empty());
                assert_eq!(rig.queues[1].tracks().len(), 1);
                assert!(rig.ui.ui.cache.notice().is_none());
            })
            .await;
        }

        #[kithara::test(native, tokio, timeout(Long))]
        fn dropping_an_m3u8_outside_deck_bounds_loads_focused_deck_a() {
            let dir = TestTempDir::new();
            let playlist = dir.write("stream.m3u8", b"#EXTM3U\n");
            let source = playlist.to_str().expect("utf-8 playlist path").to_owned();

            on_rig(move |rig| {
                rig.pump();
                rig.ui.ui.cache.focus("a");
                drop_path(rig, playlist, None);

                assert_eq!(rig.ui.ui.cache.focus_deck(), "a");
                let envelope = take_load(rig);
                match &envelope.command {
                    Command::LoadOntoDeck { deck, track, .. } => {
                        assert_eq!(*deck, rig.deck("a"));
                        assert_eq!(track.source, source);
                    }
                    other => panic!("expected LoadOntoDeck for deck A, got {other:?}"),
                }
                apply_load(rig, envelope);
                assert_eq!(rig.queues[0].tracks().len(), 1);
                assert!(rig.queues[1].tracks().is_empty());
                assert!(rig.ui.ui.cache.notice().is_none());
            })
            .await;
        }

        #[kithara::test(native, tokio, timeout(Long))]
        async fn dropping_an_unsupported_file_sets_a_notice_without_touching_playback(
            long_wav: String,
        ) {
            let dir = TestTempDir::new();
            let notes = dir.write("notes.txt", b"hello");
            on_rig(move |rig| {
                let queue = start_playing(rig, &long_wav);
                let before = queue_urls(rig, 0);

                drop_path(rig, notes, None);
                rig.pump();

                assert_eq!(
                    rig.ui.ui.cache.notice(),
                    Some("Unsupported file type: notes.txt")
                );
                assert_eq!(queue_urls(rig, 0), before);
                assert!(rig.queues[1].tracks().is_empty());
                assert!(queue.is_playing());
            })
            .await;
        }

        #[kithara::test(native, tokio, timeout(Long))]
        async fn dropping_a_missing_path_sets_a_notice_without_touching_decks(long_wav: String) {
            let dir = TestTempDir::new();
            let missing = dir.path().join("does-not-exist.mp3");
            on_rig(move |rig| {
                let queue = start_playing(rig, &long_wav);
                let before = queue_urls(rig, 0);

                drop_path(rig, missing, None);
                rig.pump();

                let notice = rig.ui.ui.cache.notice();
                assert!(
                    notice.is_some_and(|text| text.starts_with("Cannot read dropped item:")),
                    "unexpected notice: {notice:?}"
                );
                assert_eq!(queue_urls(rig, 0), before);
                assert!(rig.queues[1].tracks().is_empty());
                assert!(queue.is_playing());
            })
            .await;
        }

        #[kithara::test(platform = not(windows), native, tokio, timeout(Long))]
        async fn dropping_unreadable_file_sets_notice_without_touching_decks(long_wav: String) {
            use std::os::unix::fs::PermissionsExt;

            let dir = TestTempDir::new();
            let locked = dir.path().join("locked.wav");
            std::fs::write(&locked, b"RIFF").expect("write temp wav");
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
                .expect("chmod 000");

            if std::fs::File::open(&locked).is_ok() {
                let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644));
                return;
            }

            on_rig(move |rig| {
                let queue = start_playing(rig, &long_wav);
                let before = queue_urls(rig, 0);

                drop_path(rig, locked.clone(), None);
                rig.pump();

                let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644));

                let notice = rig.ui.ui.cache.notice();
                assert!(
                    notice.is_some_and(|text| text.starts_with("Cannot read dropped item:")),
                    "unexpected notice: {notice:?}"
                );
                assert_eq!(queue_urls(rig, 0), before);
                assert!(rig.queues[1].tracks().is_empty());
                assert!(queue.is_playing());
            })
            .await;
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod platform {
    use std::path::Path;

    use crate::gui::app::Kithara;

    pub(super) fn handle_dropped_path(
        state: &mut Kithara,
        _path: &Path,
        _target_letter: &'static str,
    ) {
        state
            .ui
            .cache
            .set_notice(Some("Local file drop is not supported on web".to_owned()));
    }
}
