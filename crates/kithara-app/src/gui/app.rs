use arc_swap::ArcSwap;
use iced::{
    Color, Event as IcedEvent, Subscription, Task, Theme, event,
    event::Status,
    keyboard::Event as KeyboardEvent,
    mouse::Event as MouseEvent,
    theme::{Base, Style},
    time as iced_time, window,
};
use kithara::{
    platform::{sync::Arc, time::Duration, tokio::sync::mpsc::UnboundedSender},
    ui::{draw::Pt, render::OsFileEvent},
};
use tracing::warn;

#[cfg(not(target_arch = "wasm32"))]
use super::library::FolderPicker;
use super::{
    frontend::{Boot, window_settings},
    library::Library,
    message::Message,
    overlay::Overlay,
    settings::Settings,
    subscription,
    subscription::subscription_config,
    theme,
    ui::AppUi,
};
use crate::{
    engine::{Command, EngineSnapshot, Envelope},
    theme::gui,
};

/// Main GUI application state.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct Kithara {
    /// The compiled UI and its host-owned view state.
    pub(crate) ui: AppUi,
    pub(crate) snapshot: Arc<EngineSnapshot>,
    /// The library shell and the sources it mounts.
    pub(in crate::gui) library: Library,
    /// Asks the user for a folder to add to the library's Music Folders.
    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::gui) picker: FolderPicker,
    pub(crate) palette: gui::GuiPalette,
    /// What the settings window lists, reads and writes.
    pub(in crate::gui) settings: Settings,
    /// Where the configuration overlay was read from or is looked for.
    pub(in crate::gui) config_path: String,
    /// The app window; window-chrome commands execute against it.
    pub(crate) window_id: window::Id,
    published: Arc<EngineSnapshot>,
    snapshots: Arc<ArcSwap<EngineSnapshot>>,
    overlay: Overlay,
    commands: UnboundedSender<Envelope>,
    #[field(get, copy, vis = "pub(in crate::gui)")]
    seq: u64,
    seen_recordings: usize,
    #[cfg(all(
        not(target_arch = "wasm32"),
        not(target_os = "ios"),
        not(target_os = "android")
    ))]
    pub(super) ui_wake: crate::media_session::UiWake,
