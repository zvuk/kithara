use std::convert::Infallible;

use iced::{Element, Task, Theme, theme, window, window::Id};
use kithara_platform::time::Duration;
use kithara_ui::{
    builtin,
    compile::{CompiledUi, compile},
    registry::EndpointRegistry,
    render::{Clock, Ctx, Published, Skin, UiEvent, WindowCommand, custom::CustomKinds, tree},
    skin::SkinDoc,
    view::{Screens, ViewState},
};

use crate::{
    capture::{Capture, Shot},
    demo::DemoReads,
    fixture::{Resolver, consts, resolver},
    sections,
};

#[derive(Clone, Debug)]
pub enum Message {
    Tick,
    Ui(Published),
    /// Move to the next page to photograph, or finish and exit.
    CaptureNext,
    /// The page is on screen; ask the window for its pixels.
    CaptureShoot(Shot),
    /// Write one page to disk.
    CaptureSave(Shot, window::Screenshot),
}

pub struct Gallery {
    /// This host's clock, advanced by the tick subscription step. Documents
    /// bound to it move with the page.
    pub clock: Clock,
    /// The extensions this application registers, offered to whichever host
    /// draws the page that names one.
    pub kinds: CustomKinds,
    pub reads: DemoReads,
    /// How far that clock moves in one frame.
    pub step: Duration,
    pub window_id: Id,
    pub capture: Option<Capture>,
    /// The screen the gallery shows, and the pages of it compiled before.
    pub screens: Screens,
    /// State the documents keep for themselves, which no endpoint of this
    /// application answers.
    pub view: ViewState,
}

impl Gallery {
    /// Selects the next page and lets one frame render before the shot.
    fn capture_next(&mut self) -> Task<Message> {
        let Some(capture) = self.capture.as_mut() else {
            return Task::none();
        };
        let Some(shot) = capture.next() else {
            capture.report();
            return iced::exit();
        };
        self.select(shot);
        Task::done(Message::CaptureShoot(shot))
    }

    fn capture_save(&mut self, shot: Shot, image: &window::Screenshot) -> Task<Message> {
        let Some(capture) = self.capture.as_mut() else {
            return Task::none();
        };
        match capture.save(shot, image) {
            Ok(path) => println!("captured {} ({} left)", path.display(), capture.remaining()),
            Err(error) => eprintln!("capture failed: {error}"),
        }
        Task::done(Message::CaptureNext)
    }

    #[must_use]
    pub const fn compiled(&self) -> &CompiledUi {
        self.screens.shown()
    }

    /// Compiles every page again against the skin the gallery has turned to.
    ///
    /// A document is compiled against a skin, not only painted with it. Page
    /// metrics come from skin numbers, so changing skins rebuilds the pages.
    pub fn dress(&mut self) {
        let resolver = resolver();
        let endpoints = crate::demo::registry();
        let skin = self.skin().document();
        let ui = compiled(&resolver, &endpoints, skin, &self.view);
        self.screens.reset(ui);
    }

    /// The gallery with no window of iced's: the offscreen capture rasterises
    /// the same documents itself, and never opens one.
    #[must_use]
    pub fn mounted() -> Self {
        let resolver = resolver();
        let endpoints = crate::demo::registry();
        let skin = crate::demo::reads::skins()[0].document();
        let view = ViewState::default();
        Self {
            screens: Screens::new(
                crate::custom::config().screen_cache,
                compiled(&resolver, &endpoints, skin, &view),
            ),
            window_id: Id::unique(),
            clock: Clock::default(),
            step: Duration::from_millis(consts::STRESS_TICK_MS),
            reads: DemoReads::default(),
            kinds: crate::custom::kinds(),
            capture: None,
            view,
        }
    }

    /// Whether the page the gallery is showing reads differently next frame,
    /// which is the window's whole reason to come back for one.
    ///
    /// Two things move a page and only one of them is written down. Compiled
    /// pages carry declared motion. The app also feeds readings frame by frame,
    /// which documents cannot declare. A window that honoured the declaration alone froze the
    /// second kind between unrelated events.
    #[must_use]
    pub fn moves(&self) -> bool {
        self.compiled().animates || self.reads.feeds()
    }

    /// Opens the requested page cleanly, matching how the retained host mounts
    /// one at clock zero. Carrying prior state would capture hosts at different
    /// moments and break page films.
    pub fn select(&mut self, shot: Shot) {
        self.clock = Clock::default();
        self.reads = DemoReads::default();
        self.view = shot.standing();
        self.turn();
    }

    /// Settles what the page published: the screen's own state turns, and the
    /// write the page declares reaches the demo model.
    fn settle(&mut self, published: Published) -> Task<Message> {
        let Self {
            screens,
            reads,
            view,
            ..
        } = self;
        let event = screens.shown().views().settle(published, &*reads, view);
        self.turn();
        match event {
            Some(UiEvent::Write { key, value }) => {
                let was = self.reads.active_skin();
                self.reads.write(&key, value);
                if self.reads.active_skin() != was {
                    self.dress();
                }
                Task::none()
            }
            Some(UiEvent::Window(command)) => self.window(command),
            _ => Task::none(),
        }
    }

    /// The skin the gallery is dressed in, read off the same state every page
    /// is read from, so turning a page cannot undress it.
    #[must_use]
    pub fn skin(&self) -> &'static Skin {
        self.reads.skin()
    }

    /// One frame of the gallery's own time: the clock a document binds to,
    /// and the application's own reading of how far along it is.
    pub fn tick(&mut self) {
        self.clock = self.clock.advance(self.step);
        self.reads.tick();
    }

    /// Shows the page set in screen state and notifies the demo model. Fed
    /// pages receive updates only while shown.
    fn turn(&mut self) {
        let Self {
            reads,
            screens,
            view,
            ..
        } = self;
        let skin = reads.skin().document();
        screens
            .show(view, || {
                let endpoints = crate::demo::registry();
                Ok::<_, Infallible>(compiled(&resolver(), &endpoints, skin, view))
            })
            .unwrap_or_else(|never| match never {});
        let page = screens.shown().views().standing(view, sections::PAGE);
        if let Some(page) = page.and_then(sections::named) {
            reads.show(page);
        }
    }

    fn window(&self, command: WindowCommand) -> Task<Message> {
        match command {
            WindowCommand::Drag => window::drag(self.window_id),
            WindowCommand::Minimize => window::minimize(self.window_id, true),
            WindowCommand::ToggleMaximize => window::toggle_maximize(self.window_id),
            WindowCommand::Close => iced::exit(),
            _ => Task::none(),
        }
    }
}

pub fn update(state: &mut Gallery, message: Message) -> Task<Message> {
    match message {
        Message::Tick => {
            state.tick();
            Task::none()
        }
        Message::Ui(published) => state.settle(published),
        Message::CaptureNext => state.capture_next(),
        Message::CaptureShoot(shot) => {
            window::screenshot(state.window_id).map(move |image| Message::CaptureSave(shot, image))
        }
        Message::CaptureSave(shot, image) => state.capture_save(shot, &image),
    }
}

#[must_use]
pub fn view(state: &Gallery, _window: Id) -> Element<'_, Message> {
    iced::widget::responsive(move |size| {
        tree::render(
            &state.compiled().root,
            Ctx::new(
                state.compiled(),
                &state.reads,
                &state.view,
                state.skin().document(),
                state.clock,
            )
            .with_kinds(&state.kinds)
            .with_viewport(Some(kithara_ui::geom::Rect {
                x: 0.0,
                y: 0.0,
                w: size.width,
                h: size.height,
            })),
            state.skin(),
        )
        .map(Message::Ui)
    })
    .into()
}

/// The gallery's screen as it stands for `view`.
fn compiled(
    resolver: &Resolver,
    endpoints: &dyn EndpointRegistry,
    skin: &SkinDoc,
    view: &ViewState,
) -> CompiledUi {
    let entry = sections::entry();
    compile(
        entry,
        resolver,
        endpoints,
        skin,
        builtin::text_doc(),
        crate::custom::config(),
        view,
    )
    .unwrap_or_else(|error| panic!("the gallery document {entry} must compile: {error}"))
}

#[must_use]
pub fn theme(skin: &Skin) -> Theme {
    let palette = &skin.palette;
    Theme::custom(
        "Kithara".to_owned(),
        theme::Palette {
            background: palette.bg.into(),
            text: palette.text.into(),
            primary: palette.accent.into(),
            success: palette.success.into(),
            danger: palette.danger.into(),
            warning: palette.warning.into(),
        },
    )
}
