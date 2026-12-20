use kithara::{
    host::{DeckId, api::Tempo},
    ui::{
        draw::Pt,
        render::{OsFileEvent, Published, WindowCommand, WriteValue},
    },
};

use crate::{deck::EqMode, engine::MixCmd};

/// What a settings row or the window's RESET asks the preferences owner for.
#[derive(Clone, Debug)]
pub(crate) enum SettingsMsg {
    /// A row wrote its value under its document key.
    Write {
        key: &'static str,
        value: WriteValue,
    },
    /// RESET of the section the window stands on.
    Reset,
}

/// All GUI events flow through this enum.
///
/// Deck-scoped events carry the deck they address; blocks themselves emit
/// [`super::deck::DeckMsg`] and know nothing about deck identity.
#[derive(Debug, Clone)]
pub(crate) enum Message {
    /// Ask the user for a folder to add to the library's Music Folders.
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
    /// Move the host tempo.
    SetTempo(Tempo),
    StepTempo(f32),
    /// What the compiled UI published; settled against the document's
    /// writes, then translated by [`super::ui::translate`].
    Ui(Published),
    /// Event addressed to one deck.
    Deck(DeckId, super::deck::DeckMsg),
    /// Replace the EQ topology of every deck.
    SetEqMode(EqMode),
    /// The settings window's RESET put the startup mode back in force, which
    /// the engine must not record as a preference.
    ResetEqMode(EqMode),
    /// The settings window wrote a preference or asked a section back to its
    /// defaults.
    Settings(SettingsMsg),
    /// Session-mix edit (crossfader, gain, fader).
    Mix(MixCmd),
    /// Delete the current track of the focused deck (keyboard shortcut;
    /// the subscription has no access to the focus).
    DeleteFocusedTrack,
    /// Pause every deck the current layout does not lay out.
    PauseHiddenDecks,
    /// Periodic tick from the subscription.
    Tick,
    /// Window chrome the bar draws itself; executed against the
    /// window this app owns.
    Window(WindowCommand),
    /// The window settled at a new size; the menu draws it.
    WindowResized(iced::Size),
    /// An OS file drag over the window, or a file the OS asked the app to open.
    OsFile(OsFileEvent),
    /// The pointer moved to this window position.
    PointerMoved(Pt),
    /// The window manager asked the window to close; exits the app.
    WindowCloseRequested,
}
