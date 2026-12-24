use kithara::{
    host::{DeckId, api::Tempo},
    ui::{
        draw::Pt,
        render::{OsFileEvent, Published, WindowCommand, WriteValue},
    },
};

use crate::{deck::EqMode, engine::MixCmd};

#[derive(Clone, Debug)]
pub(crate) enum SettingsMsg {
    Write {
        key: &'static str,
        value: WriteValue,
    },
    Reset,
}

/// All GUI events flow through this enum.
///
/// Deck-scoped events carry the deck they address; blocks themselves emit
/// [`super::deck::DeckMsg`] and know nothing about deck identity.
#[derive(Debug, Clone)]
pub(crate) enum Message {
    #[cfg(not(target_arch = "wasm32"))]
    AddMusicFolder,
    BroadcastToggle,
    BroadcastToggleLan,
    BroadcastCopyUrl,
    RecordingToggle,
    RecordingCut,
    RecordingClearClip,
    RecordingSetGain(f32),
    AudioOutput(crate::engine::AppCmd),
    SetTempo(Tempo),
    StepTempo(f32),
    Ui(Published),
    Deck(DeckId, super::deck::DeckMsg),
    SetEqMode(EqMode),
    /// The settings window's RESET put the startup mode back in force, which
    /// the engine must not record as a preference.
    ResetEqMode(EqMode),
    Settings(SettingsMsg),
    Mix(MixCmd),
    DeleteFocusedTrack,
    PauseHiddenDecks,
    Tick,
    Window(WindowCommand),
    WindowResized(iced::Size),
    /// An OS file drag over the window, or a file the OS asked the app to open.
    OsFile(OsFileEvent),
    /// The pointer moved to this window position.
    PointerMoved(Pt),
    /// The window manager asked the window to close; exits the app.
    WindowCloseRequested,
}
