use iced::{Element, window::Id};

use super::{app::Kithara, message::Message};
use crate::engine::DeckSnapshot;

pub(crate) fn view(state: &Kithara, _window: Id) -> Element<'_, Message> {
    super::ui::view(state)
}

/// Display supplied or decoded tags, leaving unknown artist and album absent.
pub(crate) fn track_subtitle(deck: &DeckSnapshot) -> String {
    let Some(index) = deck.current_track_index else {
        return "Artist / Album unavailable".to_string();
    };
    let Some(entry) = deck.tracks.get(index) else {
        return "Artist / Album unavailable".to_string();
    };
    match (
        entry.metadata().artist.as_deref(),
        entry.metadata().album.as_deref(),
    ) {
        (Some(artist), Some(album)) => return format!("{artist} / {album}"),
        (Some(artist), None) => return artist.to_owned(),
        (None, Some(album)) => return album.to_owned(),
        (None, None) => {}
    }
    "Artist / Album unavailable".to_string()
}

#[cfg(test)]
mod tests {
    use ::kithara::platform::{sync::Arc, tokio::sync::mpsc};
    use arc_swap::ArcSwap;
    use iced::window::Id;
    use kithara_test_utils::kithara;

    use super::{super::test_fixture, Kithara, Message, view};
    use crate::{engine::EngineSnapshot, gui::update::update};

    #[kithara::test(native, tokio)]
    async fn untagged_local_track_uses_only_filename_and_never_parent_folders() {
        use ::kithara::{play::TrackSettings, warp::BeatGridId};

        use crate::{
            analysis::fixtures::{queue_off, track},
            deck::TempoPercent,
            engine::DeckSnapshot,
            mix::MixStrip,
            state::UiState,
        };
        let (host, queue) = queue_off().await;
        track(&host, 1, "/music/ArtistName/AlbumName/01 - Track.mp3").await;
        let state = UiState::new(&queue);
        assert_eq!(state.track_name, "01 - Track");
        let mut deck = DeckSnapshot::builder()
            .id(BeatGridId::allocate().expect("fixture deck"))
            .letter("a")
            .strip(MixStrip::new(0, 1))
            .eq_bands(Vec::new())
            .tempo(TempoPercent::DEFAULT)
            .synced(false)
            .settings(TrackSettings::default())
            .state(&state)
            .build();
        deck.current_track_index = Some(0);
        assert_eq!(super::track_subtitle(&deck), "Artist / Album unavailable");
        assert!(deck.tracks[0].metadata().artist.is_none());
        assert!(deck.tracks[0].metadata().album.is_none());
    }

    #[kithara::test(native)]
    fn the_studio_draws_before_the_engine_publishes() {
        let (runtime, config) = test_fixture::runtime_and_config();
        let snapshots = Arc::new(ArcSwap::from_pointee(EngineSnapshot::unpublished()));
        let (commands, _receiver) = mpsc::unbounded_channel();
        let window = Id::unique();
        let mut state = Kithara::mounted(
            test_fixture::boot(
                runtime.handle(),
                &config,
                snapshots,
                commands,
                Vec::new(),
                test_fixture::bare_settings(),
            ),
            window,
        );

        assert_eq!(update(&mut state, Message::Tick).units(), 0);
        drop(view(&state, window));
    }
}
