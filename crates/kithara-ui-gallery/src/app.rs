use std::convert::Infallible;

use iced::{Element, Rectangle, Task, Theme, theme, widget, window, window::Id};
use kithara_platform::time::Duration;
use kithara_ui::{
    builtin,
    compile::{CompiledUi, compile},
    registry::EndpointRegistry,
    render::{
        Clock, Ctx, OpenContext, Published, Skin, UiEvent, WindowCommand, custom::CustomKinds,
        presentation::Presentation, tree,
    },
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
    CaptureNext,
    CaptureShoot(Shot),
    CaptureSave(Shot, window::Screenshot),
}

pub struct Gallery {
    pub clock: Clock,
    presentation: Presentation,
    staged: Option<(Screens, ViewState, Option<UiEvent>)>,
    pub kinds: CustomKinds,
    pub reads: DemoReads,
    pub step: Duration,
    pub window_id: Id,
    pub capture: Option<Capture>,
    pub screens: Screens,
    pub view: ViewState,
    open: Option<OpenContext>,
}

impl Gallery {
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

    /// Recompiles the shown screen against the active skin and drops cached pages.
    pub fn dress(&mut self) {
        let resolver = resolver();
        let endpoints = crate::demo::registry();
        let skin = self.skin().document();
        let ui = compiled(&resolver, &endpoints, skin, &self.view);
        self.screens.reset(ui);
        self.open = None;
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
            presentation: Presentation::new(),
            staged: None,
            step: Duration::from_millis(consts::STRESS_TICK_MS),
            reads: DemoReads::default(),
            kinds: crate::custom::kinds(),
            capture: None,
            view,
            open: None,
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
        self.open = None;
        self.turn();
    }

    fn settle(&mut self, published: Published) -> Task<Message> {
        let event = if let Published::Presented(accepted) = published {
            let Some((screens, view, event)) = self.staged.take().filter(|_| accepted) else {
                return Task::none();
            };
            self.screens = screens;
            self.view = view;
            self.show_page();
            event
        } else {
            let mut view = self.view.clone();
            let views = self.compiled().views();
            let event = views.settle(published, &self.reads, &mut view);
            if view != self.view {
                let mut screens = self.screens.clone();
                Self::prepare(&mut screens, &view, self.skin().document());
                if screens.shown().has_layers {
                    self.staged = Some((screens, view, event));
                    return Task::none();
                }
                self.view = view;
                self.screens = screens;
                self.show_page();
            }
            event
        };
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
            Some(UiEvent::Context(request)) => {
                self.open = crate::demo::drawn_menu(&request.menu, &request.scope)
                    .map(|menu| OpenContext::new(request, menu));
                Task::none()
            }
            Some(UiEvent::ContextClosed) => {
                self.open = None;
                Task::none()
            }
            _ => Task::none(),
        }
    }

    #[must_use]
    pub fn skin(&self) -> &'static Skin {
        self.reads.skin()
    }

    pub fn tick(&mut self) {
        self.clock = self.clock.advance(self.step);
        self.reads.tick();
    }

    fn turn(&mut self) {
        let skin = self.skin().document();
        Self::prepare(&mut self.screens, &self.view, skin);
        self.show_page();
    }

    fn prepare(screens: &mut Screens, view: &ViewState, skin: &SkinDoc) {
        screens
            .show(view, || {
                let endpoints = crate::demo::registry();
                Ok::<_, Infallible>(compiled(&resolver(), &endpoints, skin, view))
            })
            .unwrap_or_else(|never| match never {});
    }

    fn show_page(&mut self) {
        let page = self.compiled().views().standing(&self.view, sections::PAGE);
        if let Some(page) = page.and_then(sections::named) {
            self.reads.show(page);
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
    widget::responsive(move |size| {
        let (ui, view) = match &state.staged {
            Some((screens, view, _)) => (screens.shown(), view),
            None => (state.compiled(), &state.view),
        };
        let mut ctx = Ctx::new(ui, &state.reads, view, state.skin().document(), state.clock)
            .with_kinds(&state.kinds)
            .with_presentation(&state.presentation)
            .with_viewport(Some(Rectangle::with_size(size).into()));
        if let Some(open) = &state.open {
            ctx = ctx.with_context(open);
        }
        tree::render(&ui.root, ctx, state.skin()).map(Message::Ui)
    })
    .into()
}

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
