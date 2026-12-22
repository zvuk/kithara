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
    pub(super) ui_wake: wake::UiWake,
}

impl Kithara {
    /// Whether the app holds a folder picker to answer Add folder.
    pub(in crate::gui) const PICKS_FOLDERS: bool = cfg!(not(target_arch = "wasm32"));

    /// Boot function for `iced::daemon()`. Opens the app window.
    pub(crate) fn new(boot: Boot) -> (Self, Task<Message>) {
        let (window_id, open) = window::open(window_settings(boot.ui.window_min()));
        let open = open.discard().chain(window::gain_focus(window_id));
        (Self::mounted(boot, window_id), open)
    }

    /// The same state without a window of iced's: a host that owns its own
    /// window mounts the application through here.
    pub(crate) fn mounted(boot: Boot, window_id: window::Id) -> Self {
        let published = boot.snapshots.load_full();
        let mut state = Self {
            snapshot: Arc::clone(&published),
            published,
            snapshots: boot.snapshots,
            commands: boot.commands,
            library: boot.library,
            #[cfg(not(target_arch = "wasm32"))]
            picker: boot.picker,
            ui: boot.ui,
            palette: boot.palette.into(),
            settings: boot.settings,
            config_path: boot.config_path,
            window_id,
            overlay: Overlay::default(),
            seq: 0,
            seen_recordings: 0,
            ui_wake: boot.ui_wake,
        };
        state.refresh();
        state
    }

    pub(in crate::gui) fn register_committed_recordings(&mut self) {
        let files = self.snapshot.recording.committed_files.clone();
        for path in files.iter().skip(self.seen_recordings) {
            self.library.register_recording(path);
        }
        self.seen_recordings = files.len();
    }

    pub(crate) fn refresh(&mut self) {
        self.published = self.snapshots.load_full();
        self.overlay.retire(self.published.applied_seq);
        self.snapshot = self.overlay.over(&self.published);
        if let Some(failure_msg) = self.ui.cache.open_url.observe_snapshot(&self.snapshot) {
            self.ui.cache.set_notice(Some(failure_msg));
        }
        self.ui.cache.refresh(&self.snapshot, &self.ui.runtime);
    }

    pub(crate) fn send(&mut self, command: Command) {
        self.seq += 1;
        self.overlay.record(self.seq, &command);
        let envelope = Envelope {
            command,
            seq: self.seq,
        };
        if let Err(error) = self.commands.send(envelope) {
            warn!(seq = error.0.seq, "the engine stopped taking commands");
        }
    }

    /// The window paints no ground of its own: the document lays down the page
    /// in the shape the skin gives the window, and whatever the shape leaves
    /// out is the desktop behind it.
    pub(crate) fn style(_state: &Self, theme: &Theme) -> Style {
        Style {
            background_color: Color::TRANSPARENT,
            text_color: theme.base().text_color,
        }
    }

    /// Time-tick subscription for player state sync, pointer motion, OS file
    /// drag, and keyboard. Tick interval scales with playback state to save
    /// CPU while idle.
    pub(crate) fn subscription(&self) -> Subscription<Message> {
        const SUBSCRIPTION_CAPACITY: usize = 6;
        let playing = self.snapshot.decks.iter().any(|deck| deck.playing);
        let cfg = subscription_config(playing);
        let mut subs: Vec<Subscription<Message>> = Vec::with_capacity(SUBSCRIPTION_CAPACITY);
        subs.push(
            iced_time::every(Duration::from_millis(cfg.tick_interval_ms)).map(|_| Message::Tick),
        );
        subs.push(window::close_requests().map(|_| Message::WindowCloseRequested));
        subs.push(window::resize_events().map(|(_, size)| Message::WindowResized(size)));
        subs.push(event::listen_with(|event, _status, _window| match event {
            IcedEvent::Mouse(MouseEvent::CursorMoved { position }) => {
                Some(Message::PointerMoved(Pt {
                    x: position.x,
                    y: position.y,
                }))
            }
            IcedEvent::Window(window_event) => match window_event {
                window::Event::FileHovered(path) => {
                    Some(Message::OsFile(OsFileEvent::Hovered { path, at: None }))
                }
                window::Event::FilesHoveredLeft => Some(Message::OsFile(OsFileEvent::HoverLeft)),
                window::Event::FileDropped(path) => {
                    Some(Message::OsFile(OsFileEvent::Dropped { path, at: None }))
                }
                _ => None,
            },
            _ => None,
        }));
        if cfg.is_keyboard_enabled {
            subs.push(event::listen_with(|event, status, _window| match event {
                IcedEvent::Keyboard(KeyboardEvent::KeyPressed {
                    ref key, modifiers, ..
                }) if status == Status::Ignored => subscription::shortcut(key, modifiers),
                _ => None,
            }));
        }
        subs.push(wake::subscription(&self.ui_wake));
        Subscription::batch(subs)
    }

    /// The dark + gold theme.
    pub(crate) fn theme(&self, _window: window::Id) -> Theme {
        theme::kithara_theme(&self.palette)
    }

    /// Window title.
    pub(crate) fn title(_state: &Self, _window: window::Id) -> String {
        "Kithara".to_string()
    }
}

#[cfg(all(
    not(target_arch = "wasm32"),
    not(target_os = "ios"),
    not(target_os = "android")
))]
pub(super) mod wake {
    use std::hash::{Hash, Hasher};

    use iced::{
        Subscription,
        futures::{SinkExt, StreamExt, stream::BoxStream},
    };

    use super::Message;
    pub(crate) use crate::media_session::UiWake;

    /// Clones share one notify allocation, which is the subscription identity.
    struct WakeKey(UiWake);

    impl Hash for WakeKey {
        fn hash<H: Hasher>(&self, state: &mut H) {
            std::ptr::from_ref(self.0.notify()).hash(state);
        }
    }

    fn ticks(key: &WakeKey) -> BoxStream<'static, Message> {
        let wake = key.0.clone();
        iced::stream::channel(1, async move |mut output| {
            loop {
                wake.notify().notified().await;
                if output.send(Message::Tick).await.is_err() {
                    break;
                }
            }
        })
        .boxed()
    }

    pub(super) fn subscription(ui_wake: &UiWake) -> Subscription<Message> {
        Subscription::run_with(WakeKey(ui_wake.clone()), ticks)
    }
}

#[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
pub(super) mod wake {
    use iced::Subscription;

    use super::Message;

    #[derive(Default)]
    pub(crate) struct UiWake;

    impl UiWake {
        #[cfg(feature = "masonry")]
        pub(crate) fn set_waker(&self, _: ::kithara::platform::sync::Arc<dyn Fn() + Send + Sync>) {}
    }

    pub(super) fn subscription(_: &UiWake) -> Subscription<Message> {
        Subscription::none()
    }
}

#[cfg(test)]
mod tests {
    use ::kithara::{platform::tokio::sync::mpsc, ui::source::UiConfig};
    use futures::StreamExt;
    use iced_runtime::{Action, task, window};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{gui::test_fixture, theme::Palette};

    #[kithara::test]
    fn opening_the_app_also_requests_window_focus() {
        let runtime = test_fixture::runtime();
        runtime.block_on(async {
            let snapshots = Arc::new(ArcSwap::from_pointee(EngineSnapshot::unpublished()));
            let (commands, _) = mpsc::unbounded_channel();
            let boot = Boot::builder()
                .ui_config(&UiConfig::default())
                .tracks(Vec::new())
                .palette(Palette::default())
                .snapshots(snapshots)
                .commands(commands)
                .runtime(runtime.handle().clone())
                .settings(test_fixture::bare_settings())
                .build()
                .unwrap();

            let (state, open) = Kithara::new(boot);
            let expected = state.window_id;
            let mut actions = task::into_stream(open).expect("window open is an effectful task");

            let opened = actions.next().await.expect("open action");
            let Action::Window(window::Action::Open(id, _, completion)) = opened else {
                panic!("expected window open before focus");
            };
            assert_eq!(id, expected);
            completion.send(id).expect("open completion is accepted");

            let focused = actions.next().await.expect("focus action");
            let Action::Window(window::Action::GainFocus(id)) = focused else {
                panic!("expected gain focus after window open");
            };
            assert_eq!(id, expected);
        });
    }
}
