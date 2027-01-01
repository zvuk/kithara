use iced::{
    Background, Color, Event, Point, Rectangle, Size, Theme,
    advanced::{
        clipboard, input_method,
        mouse::Cursor,
        renderer::{Quad, Style},
    },
    event,
    keyboard::{
        self, Location, Modifiers,
        key::{Code, Physical},
    },
    mouse::{self, Button, Interaction, ScrollDelta},
    time::Instant,
    touch,
    window::{self, RedrawRequest},
};
use iced_renderer::fallback::Renderer as FallbackRenderer;
use iced_runtime::{
    UserInterface,
    user_interface::{Cache, State},
};
use kithara_ui::{
    app::App,
    compile::CompiledUi,
    draw::{Pt, Unsupported},
    interact::PointerPhase,
    render::{
        Clock, Ctx, OpenContext, Published, Skin, UiEvent, fonts::load_once,
        presentation::Presentation, tree,
    },
    view::ViewState,
};
use num_traits::cast::AsPrimitive;

use crate::shared::renderer;

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct Immediate<'a, A> {
    #[field(get(copy), vis = "pub(crate)")]
    ui: &'a CompiledUi,
    skin: &'a Skin,
    #[field(get, vis = "pub(crate)")]
    app: A,
    pub(crate) presentation: Presentation,
    pub(crate) clock: Clock,
    /// What the interface kept of the tree it built last time. An immediate
    /// host forgets the tree between frames. Widget gesture state (a started
    /// press or latched surface) lives only here.
    cache: Cache,
    #[field(get(copy), vis = "pub(crate)")]
    hand: Interaction,
    renderer: iced::Renderer,
    size: Size,
    #[field(get(copy), vis = "pub(crate)")]
    frames: usize,
    now: Instant,
    pub(super) state: State,
    #[field(get, vis = "pub(crate)")]
    view: ViewState,
    pub(crate) open: Option<OpenContext>,
    pub(crate) defer_open: bool,
}

impl<'a, A: App> Immediate<'a, A> {
    /// A full press at one window point. The pointer arrives, presses, and
    /// releases, each in its own frame like a runtime delivers them.
    pub(crate) fn click_at(&mut self, at: Pt) -> bool {
        let cursor = Point::new(at.x, at.y);
        [
            Event::Mouse(mouse::Event::CursorMoved { position: cursor }),
            Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(Button::Left)),
        ]
        .into_iter()
        .fold(false, |took, event| self.play(cursor, &event) | took)
    }

    pub(super) fn deliver(&mut self, cursor: Point, events: &[Event]) -> (Vec<Published>, bool) {
        self.deliver_with(cursor, events, None)
    }

    fn deliver_with(
        &mut self,
        cursor: Point,
        events: &[Event],
        semantics: Option<&mut tree::Semantics>,
    ) -> (Vec<Published>, bool) {
        let element = self.element();
        let Self {
            cache,
            hand,
            renderer,
            size,
            state,
            ..
        } = self;
        let mut interface = UserInterface::build(element, *size, std::mem::take(cache), renderer);
        let mut published: Vec<Published> = Vec::new();
        let (settled, statuses) = interface.update(
            events,
            Cursor::Available(cursor),
            renderer,
            &mut clipboard::Null,
            &mut published,
        );
        if let State::Updated {
            mouse_interaction, ..
        } = &settled
        {
            *hand = *mouse_interaction;
        }
        if let Some(operation) = semantics {
            interface.operate(renderer, operation);
        }
        *state = settled;
        *cache = interface.into_cache();
        let captured = statuses
            .iter()
            .any(|status| matches!(status, event::Status::Captured));
        (published, captured)
    }

    /// Builds the tree, hands it one event, and keeps what the tree remembered
    /// along with the hand it asked for.
    ///
    /// A tree that reports itself outdated has no hand to give: its layout no
    /// longer answers for the pointer. The runtime rebuilds and asks again, and
    /// so does this, with no event the second time so nothing is delivered
    /// twice.
    fn dispatch(&mut self, cursor: Point, event: &Event) -> (Vec<Published>, bool) {
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            self.now = *now;
        }
        let (mut published, mut captured) = self.deliver(cursor, std::slice::from_ref(event));
        if matches!(self.state, State::Outdated) {
            let (again, took) = self.deliver(cursor, &[]);
            published.extend(again);
            captured |= took;
        }
        if matches!(
            self.state,
            State::Updated {
                redraw_request: RedrawRequest::NextFrame,
                ..
            }
        ) {
            self.frames += 1;
            let redraw = Event::Window(window::Event::RedrawRequested(self.now));
            let (drawn, _) = self.deliver(cursor, std::slice::from_ref(&redraw));
            published.extend(drawn);
        }
        (published, captured)
    }

    pub(crate) fn draw(&mut self) -> &mut iced_tiny_skia::Renderer {
        self.draw_at(Cursor::Unavailable)
    }

    fn draw_at(&mut self, cursor: Cursor) -> &mut iced_tiny_skia::Renderer {
        let element = self.element();
        let Self {
            cache,
            renderer,
            size,
            ..
        } = self;
        let mut interface = UserInterface::build(element, *size, std::mem::take(cache), renderer);
        drop(interface.update(
            &[],
            cursor,
            renderer,
            &mut clipboard::Null,
            &mut Vec::<Published>::new(),
        ));
        interface.draw(
            renderer,
            &Theme::Dark,
            &Style {
                text_color: Color::WHITE,
            },
            cursor,
        );
        *cache = interface.into_cache();
        let FallbackRenderer::Secondary(software) = renderer else {
            panic!("the parity harness draws through the software renderer");
        };
        software
    }

    pub(crate) fn element(&self) -> iced::Element<'a, Published> {
        let (ui, skin) = (self.ui, self.skin);
        self.app.reads(|reads| {
            let frame = Rectangle::with_size(self.size);
            let ctx = Ctx::new(ui, reads, &self.view, skin.document(), self.clock)
                .with_viewport(Some(frame.into()));
            let ctx = match self.open.as_ref() {
                Some(open) => ctx.with_context(open),
                None => ctx,
            };
            if ui.has_layers {
                let rule = self.app.transition();
                tree::try_present(&ui.root, ctx, skin, &self.presentation, rule)
                    .expect("valid stage")
            } else {
                tree::render(&ui.root, ctx, skin)
            }
        })
    }

    pub(crate) fn quads(&mut self) -> Vec<(Rectangle, Quad, Background)> {
        self.quads_at(Cursor::Unavailable)
    }

    pub(crate) fn quads_at(&mut self, cursor: Cursor) -> Vec<(Rectangle, Quad, Background)> {
        self.draw_at(cursor)
            .layers()
            .iter()
            .flat_map(|layer| {
                layer
                    .quads
                    .iter()
                    .map(move |(quad, background)| (layer.bounds, *quad, *background))
            })
            .collect()
    }

    pub(crate) fn semantics(&mut self) -> tree::Semantics {
        let mut result = tree::Semantics::default();
        self.deliver_with(Point::ORIGIN, &[], Some(&mut result));
        result
    }
}

impl<'a, A: App> Immediate<'a, A> {
    pub(crate) fn hover_at(&mut self, at: Pt) -> bool {
        let cursor = Point::new(at.x, at.y);
        let moved = Event::Mouse(mouse::Event::CursorMoved { position: cursor });
        self.play(cursor, &moved)
    }

    pub(crate) fn key_at(&mut self, at: Pt, key: keyboard::Key, code: Code) -> bool {
        self.key_events(at, key, code, true)
    }

    pub(crate) fn key_down_at(&mut self, at: Pt, key: keyboard::Key, code: Code) -> bool {
        self.key_events(at, key, code, false)
    }

    fn key_events(&mut self, at: Pt, key: keyboard::Key, code: Code, release: bool) -> bool {
        let cursor = Point::new(at.x, at.y);
        let text = match &key {
            keyboard::Key::Character(character) => Some(character.clone()),
            keyboard::Key::Named(_) | keyboard::Key::Unidentified => None,
        };
        [
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key.clone(),
                physical_key: Physical::Code(code),
                location: Location::Standard,
                modifiers: Modifiers::empty(),
                text,
                repeat: false,
            }),
            Event::Keyboard(keyboard::Event::KeyReleased {
                modified_key: key.clone(),
                key,
                physical_key: Physical::Code(code),
                location: Location::Standard,
                modifiers: Modifiers::empty(),
            }),
        ]
        .into_iter()
        .take(if release { 2 } else { 1 })
        .fold(false, |took, event| self.play(cursor, &event) | took)
    }

    pub(crate) fn modifiers_at(&mut self, at: Pt, modifiers: Modifiers) -> bool {
        let cursor = Point::new(at.x, at.y);
        let changed = Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers));
        self.play(cursor, &changed)
    }
}

impl<'a, A: App> Immediate<'a, A> {
    pub(crate) fn commit_at(&mut self, at: Pt, text: &str) -> bool {
        let cursor = Point::new(at.x, at.y);
        let commit = Event::InputMethod(input_method::Event::Commit(text.to_owned()));
        self.play(cursor, &commit)
    }

    pub(crate) fn finger_at(&mut self, finger: u64, phase: PointerPhase, at: Pt) -> bool {
        self.play(at.into(), &Self::finger(finger, phase, at))
    }

    fn finger(finger: u64, phase: PointerPhase, at: Pt) -> Event {
        let (id, position) = (touch::Finger(finger), at.into());
        Event::Touch(match phase {
            PointerPhase::Down => touch::Event::FingerPressed { id, position },
            PointerPhase::Move => touch::Event::FingerMoved { id, position },
            PointerPhase::Up => touch::Event::FingerLifted { id, position },
            _ => touch::Event::FingerLost { id, position },
        })
    }

    pub(crate) fn fingers_pressed(&mut self, first: (u64, Pt), second: (u64, Pt)) -> bool {
        self.fingers_before_redraw([first, second].map(|(id, at)| (id, PointerPhase::Down, at)))
    }

    pub(crate) fn fingers_before_redraw<const N: usize>(
        &mut self,
        fingers: [(u64, PointerPhase, Pt); N],
    ) -> bool {
        let cursor = fingers.last().expect("a touch frame has an event").2.into();
        let events = fingers.map(|(id, phase, at)| Self::finger(id, phase, at));
        let (published, captured) = self.deliver(cursor, &events);
        for event in published {
            self.settle(event);
        }
        captured
    }

    pub(crate) fn touch_at(&mut self, at: Pt) -> bool {
        self.finger_at(0, PointerPhase::Down, at) | self.finger_at(0, PointerPhase::Up, at)
    }

    /// One event of the window itself, the pointer resting at one point.
    pub(crate) fn window_at(&mut self, at: Pt, event: window::Event) -> bool {
        self.play(Point::new(at.x, at.y), &Event::Window(event))
    }
}

impl<'a, A: App> Immediate<'a, A> {
    pub(crate) fn mount(app: A, ui: &'a CompiledUi, skin: &'a Skin, size: (u32, u32)) -> Self {
        tree::admit(ui).expect("the initial fixture fits Iced");
        load_once().expect("load toolkit fonts");
        Self {
            app,
            skin,
            ui,
            cache: Cache::default(),
            clock: Clock::default(),
            presentation: Presentation::new(),
            hand: Interaction::None,
            frames: 0,
            now: Instant::now(),
            renderer: renderer(),
            size: Size::new(size.0.as_(), size.1.as_()),
            state: State::Outdated,
            view: ViewState::default(),
            open: None,
            defer_open: false,
        }
    }

    /// The window takes another size.
    pub(crate) fn resize(&mut self, size: (u32, u32)) {
        self.size = Size::new(size.0.as_(), size.1.as_());
        self.deliver(Point::ORIGIN, &[]);
    }

    pub(crate) fn show(&mut self, ui: &'a CompiledUi) -> Result<(), Unsupported> {
        tree::admit(ui)?;
        self.ui = ui;
        Ok(())
    }

    /// The document is drawn in another skin from now on.
    pub(crate) fn wear(&mut self, skin: &'a Skin) {
        self.skin = skin;
    }
}

impl<'a, A: App> Immediate<'a, A> {
    pub(super) fn play(&mut self, cursor: Point, event: &Event) -> bool {
        self.app.tick();
        let (published, captured) = self.dispatch(cursor, event);
        for event in published {
            self.settle(event);
        }
        captured
    }

    /// The pointer arrives at one point and presses without letting go, which
    /// is where a drag starts. Travel is `hover_at`, which is the same move
    /// event with the button already down.
    pub(crate) fn press_at(&mut self, at: Pt) -> bool {
        let cursor = Point::new(at.x, at.y);
        [
            Event::Mouse(mouse::Event::CursorMoved { position: cursor }),
            Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
        ]
        .into_iter()
        .fold(false, |took, event| self.play(cursor, &event) | took)
    }

    pub(crate) fn release_at(&mut self, at: Pt) -> bool {
        let cursor = Point::new(at.x, at.y);
        let released = Event::Mouse(mouse::Event::ButtonReleased(Button::Left));
        self.play(cursor, &released)
    }

    fn settle(&mut self, published: Published) {
        let delivered = {
            let Self { app, ui, view, .. } = self;
            app.reads(|reads| ui.views().settle(published, reads, view))
        };
        if let Some(event) = delivered {
            match &event {
                UiEvent::Context(request) if !self.defer_open => {
                    if let Some(menu) = self
                        .app
                        .context_menu(request)
                        .filter(|menu| !menu.is_empty())
                    {
                        self.open = Some(OpenContext::new(request.clone(), menu));
                    }
                }
                UiEvent::ContextClosed => self.open = None,
                _ => {}
            }
            self.app.update(event);
        }
    }

    pub(crate) fn secondary_at(&mut self, at: Pt) -> bool {
        let cursor = Point::new(at.x, at.y);
        [
            Event::Mouse(mouse::Event::CursorMoved { position: cursor }),
            Event::Mouse(mouse::Event::ButtonPressed(Button::Right)),
            Event::Mouse(mouse::Event::ButtonReleased(Button::Right)),
        ]
        .into_iter()
        .fold(false, |took, event| self.play(cursor, &event) | took)
    }

    pub(crate) fn shift_f10_at(&mut self, at: Pt) -> bool {
        let cursor = Point::new(at.x, at.y);
        self.play(
            cursor,
            &Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::F10),
                modified_key: keyboard::Key::Named(keyboard::key::Named::F10),
                physical_key: Physical::Code(Code::F10),
                location: Location::Standard,
                modifiers: Modifiers::SHIFT,
                text: None,
                repeat: false,
            }),
        )
    }

    /// One wheel notch over a window point after moving the pointer there.
    /// Without a move, the wheel lands at the prior pointer position.
    ///
    /// Arrival is aim, not gesture, so its consumption is ignored. Otherwise a
    /// widget taking every move would answer for an unread wheel.
    pub(crate) fn wheel_at(&mut self, at: Pt, notches: f32) -> bool {
        let cursor = Point::new(at.x, at.y);
        self.hover_at(at);
        let wheel = Event::Mouse(mouse::Event::WheelScrolled {
            delta: ScrollDelta::Lines { x: 0.0, y: notches },
        });
        self.play(cursor, &wheel)
    }
}
