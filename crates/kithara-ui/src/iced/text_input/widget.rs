use std::any::Any;

use iced::{
    Element, Event, Length, Rectangle, Renderer, Size, Theme,
    advanced::{
        Clipboard, Shell, Widget as IcedWidget,
        layout::{self, Layout},
        mouse, renderer,
        widget::{
            self, Operation, Tree,
            tree::{State, Tag},
        },
    },
    widget::canvas::{Canvas, Program},
    window,
};

use super::{
    paint::SearchPaint,
    program::{InputProgram, PaintProgram},
};
use crate::{
    atoms::search::input_bounds,
    draw::Rect,
    engine::{Descriptor, Engine, Target, TextInputSnapshot},
    interact::{Hit, InputMethodRequest, TextInputLayout, iced as iced_interact},
    render::{InputOwner, Published, Skin},
};

pub(crate) fn search_input<'a>(
    path: &str,
    query: &str,
    skin: &'a Skin,
    owner: InputOwner,
) -> Element<'a, Published> {
    let paint = SearchPaint::new(query, skin);
    let input_layout = paint.layout();
    match owner {
        InputOwner::Leaf => TextInputWidget::new(
            Canvas::new(InputProgram::new(path, paint))
                .width(Length::Fill)
                .height(Length::Fill),
            path,
            query,
            input_layout,
            owner,
            skin,
        )
        .view(),
        InputOwner::Engine => TextInputWidget::new(
            Canvas::new(PaintProgram::new(paint))
                .width(Length::Fill)
                .height(Length::Fill),
            path,
            query,
            input_layout,
            owner,
            skin,
        )
        .view(),
    }
}

pub(crate) fn sync_text_input(path: &str, snapshot: TextInputSnapshot) -> impl Operation + '_ {
    struct Sync<'a> {
        path: &'a str,
        snapshot: TextInputSnapshot,
    }

    impl Operation for Sync<'_> {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }

        fn custom(&mut self, _id: Option<&widget::Id>, _bounds: Rectangle, state: &mut dyn Any) {
            if let Some(state) = state.downcast_mut::<TextInputState>() {
                state.sync(self.path, self.snapshot.clone());
            }
        }
    }

    Sync { path, snapshot }
}

struct TextInputWidget<'a, P>
where
    P: Program<Published, Theme, Renderer, State = TextInputState>,
{
    canvas: Canvas<P, Published>,
    owner: InputOwner,
    path: String,
    query: String,
    input_layout: TextInputLayout,
    skin: &'a Skin,
}

impl<'a, P> TextInputWidget<'a, P>
where
    P: Program<Published, Theme, Renderer, State = TextInputState>,
{
    fn new(
        canvas: Canvas<P, Published>,
        path: &str,
        query: &str,
        input_layout: TextInputLayout,
        owner: InputOwner,
        skin: &'a Skin,
    ) -> Self {
        Self {
            canvas,
            owner,
            path: path.to_owned(),
            query: query.to_owned(),
            input_layout,
            skin,
        }
    }

    fn view(self) -> Element<'a, Published>
    where
        P: 'a,
    {
        Element::new(self)
    }
}

impl<P> IcedWidget<Published, Theme, Renderer> for TextInputWidget<'_, P>
where
    P: Program<Published, Theme, Renderer, State = TextInputState>,
{
    fn diff(&self, tree: &mut Tree) {
        tree.state.downcast_mut::<TextInputState>().reconcile(
            &self.path,
            &self.query,
            self.input_layout.clone(),
            self.owner,
        );
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.custom(
            None,
            layout.bounds(),
            tree.state.downcast_mut::<TextInputState>(),
        );
    }

    fn state(&self) -> State {
        State::new(TextInputState::new(
            &self.path,
            &self.query,
            self.input_layout.clone(),
            self.owner,
        ))
    }

    fn tag(&self) -> Tag {
        Tag::of::<TextInputState>()
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
        viewport: &Rectangle,
    ) {
        let pasted = if matches!(self.owner, InputOwner::Leaf)
            && tree
                .state
                .downcast_ref::<TextInputState>()
                .snapshot()
                .focused
        {
            super::paste(event, clipboard)
        } else {
            None
        };
        let event = pasted.as_ref().unwrap_or(event);
        self.canvas.update(
            tree, event, layout, cursor, renderer, clipboard, shell, viewport,
        );
        if matches!(self.owner, InputOwner::Leaf)
            && matches!(event, Event::Window(window::Event::RedrawRequested(_)))
        {
            let state = tree.state.downcast_ref::<TextInputState>();
            let input = input_bounds(layout.bounds().into(), self.skin);
            let request = iced_interact::input_method(state.input_method(input));
            shell.request_input_method(&request);
        }
    }

    delegate::delegate! {
        to self.canvas {
            fn size(&self) -> Size<Length>;
            fn size_hint(&self) -> Size<Length>;
            fn layout(
                &mut self,
                tree: &mut Tree,
                renderer: &Renderer,
                limits: &layout::Limits,
            ) -> layout::Node;
            fn mouse_interaction(
                &self,
                tree: &Tree,
                layout: Layout<'_>,
                cursor: mouse::Cursor,
                viewport: &Rectangle,
                renderer: &Renderer,
            ) -> mouse::Interaction;
            fn draw(
                &self,
                tree: &Tree,
                renderer: &mut Renderer,
                theme: &Theme,
                style: &renderer::Style,
                layout: Layout<'_>,
                cursor: mouse::Cursor,
                viewport: &Rectangle,
            );
        }
    }
}

#[derive(Default, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(super) struct TextInputState {
    engine: Option<Engine>,
    path: String,
    input_layout: TextInputLayout,
    #[field(get, vis = "pub(super)")]
    snapshot: TextInputSnapshot,
}

impl TextInputState {
    fn new(path: &str, query: &str, input_layout: TextInputLayout, owner: InputOwner) -> Self {
        let mut state = Self::default();
        state.reconcile(path, query, input_layout, owner);
        state
    }

    fn input_method(&self, bounds: Rect) -> Option<InputMethodRequest<'_>> {
        let engine = self.engine.as_ref()?;
        let target = Target::new(&self.path, Hit::new(None, bounds));
        engine.input_method(&[target])
    }

    fn reconcile(
        &mut self,
        path: &str,
        query: &str,
        input_layout: TextInputLayout,
        owner: InputOwner,
    ) {
        let path_changed = self.path != path;
        let was_leaf = self.engine.is_some();
        self.path = path.to_owned();
        self.input_layout = input_layout;
        match owner {
            InputOwner::Leaf => {
                self.engine.get_or_insert_with(Engine::default).reconcile([
                    Descriptor::text_input(
                        self.path.clone(),
                        query.to_owned(),
                        self.input_layout.clone(),
                    ),
                ]);
                self.refresh();
            }
            InputOwner::Engine => {
                self.engine = None;
                if path_changed || was_leaf {
                    self.snapshot = TextInputSnapshot::default();
                }
            }
        }
    }

    pub(super) fn refresh(&mut self) {
        if let Some(snapshot) = self
            .engine
            .as_ref()
            .and_then(|engine| engine.text_input_snapshot(&self.path))
        {
            self.snapshot = snapshot;
        }
    }

    fn sync(&mut self, path: &str, snapshot: TextInputSnapshot) {
        if self.path == path {
            self.snapshot = snapshot;
        }
    }

    delegate::delegate! {
        to self.engine {
            #[call(as_ref)]
            pub(super) const fn engine(&self) -> Option<&Engine>;
            #[call(as_mut)]
            pub(super) fn engine_mut(&mut self) -> Option<&mut Engine>;
        }
    }
}

#[cfg(test)]
mod tests {
    use iced::{
        Pixels, Point,
        advanced::{
            InputMethod as IcedInputMethod, input_method,
            layout::{Layout, Limits},
            widget::Tree,
        },
        keyboard::{
            self, Location, Modifiers,
            key::{Code, Physical},
        },
        mouse::{self, Button, Cursor},
        window,
    };
    use iced_renderer::fallback::Renderer as FallbackRenderer;
    use iced_tiny_skia::Renderer as TinySkiaRenderer;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        builtin,
        hosts::event::control_event,
        iced::{
            fonts::{SANS, load_once},
            text_input::ClipboardText,
        },
        render::ControlAction,
    };

    fn renderer() -> Renderer {
        load_once().expect("load toolkit fonts");
        FallbackRenderer::Secondary(TinySkiaRenderer::new(SANS, Pixels(14.0)))
    }

    fn character_event(character: &str, code: Code) -> Event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Character(character.into()),
            modified_key: keyboard::Key::Character(character.into()),
            physical_key: Physical::Code(code),
            location: Location::Standard,
            modifiers: Modifiers::empty(),
            text: Some(character.into()),
            repeat: false,
        })
    }

    fn redraw_event() -> Event {
        Event::Window(window::Event::RedrawRequested(iced::time::Instant::now()))
    }

    /// Drives one laid-out search input through iced update calls.
    struct Session<'a> {
        clipboard: ClipboardText,
        element: Element<'a, Published>,
        messages: Vec<Published>,
        node: layout::Node,
        renderer: Renderer,
        tree: Tree,
        viewport_bounds: Rectangle,
    }

    impl<'a> Session<'a> {
        fn leaf_search(query: &str) -> Self {
            let renderer = renderer();
            let viewport = Size::new(180.0, builtin::skin().tree.search_height);
            let mut element = search_input(
                "tree/browser/search",
                query,
                builtin::skin(),
                InputOwner::Leaf,
            );
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &Limits::new(Size::ZERO, viewport),
            );
            Self {
                element,
                node,
                renderer,
                tree,
                clipboard: ClipboardText,
                messages: Vec::new(),
                viewport_bounds: Rectangle::with_size(viewport),
            }
        }

        fn update(&mut self, event: &Event, cursor: Cursor) -> bool {
            let mut shell = Shell::new(&mut self.messages);
            self.element.as_widget_mut().update(
                &mut self.tree,
                event,
                Layout::new(&self.node),
                cursor,
                &self.renderer,
                &mut self.clipboard,
                &mut shell,
                &self.viewport_bounds,
            );
            let captured = shell.is_event_captured();
            drop(shell);
            captured
        }

        fn input_method_after(&mut self, event: &Event) -> IcedInputMethod {
            let mut shell = Shell::new(&mut self.messages);
            self.element.as_widget_mut().update(
                &mut self.tree,
                event,
                Layout::new(&self.node),
                Cursor::Unavailable,
                &self.renderer,
                &mut self.clipboard,
                &mut shell,
                &self.viewport_bounds,
            );
            let request = shell.input_method().clone();
            drop(shell);
            request
        }
    }

    #[kithara::test]
    fn leaf_search_types_and_answers_composition_through_its_local_engine() {
        let mut session = Session::leaf_search("ab");
        let pointer = Cursor::Available(Point::new(
            session.viewport_bounds.width - 1.0,
            session.viewport_bounds.height / 2.0,
        ));

        for event in [
            Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(Button::Left)),
        ] {
            assert!(session.update(&event, pointer));
        }

        assert!(session.update(&character_event("x", Code::KeyX), Cursor::Unavailable));
        assert_eq!(
            session.messages,
            [control_event(
                "tree/browser/search",
                ControlAction::Text("abx".to_owned())
            )]
        );

        assert!(session.update(
            &Event::InputMethod(input_method::Event::Preedit("日本".to_owned(), Some(3..6))),
            Cursor::Unavailable,
        ));
        assert_eq!(session.messages.len(), 1, "preedit must not publish");

        match session.input_method_after(&redraw_event()) {
            IcedInputMethod::Enabled {
                preedit: Some(preedit),
                ..
            } => assert_eq!(preedit.content, "日本"),
            request => panic!("leaf preedit must reach iced: {request:?}"),
        }

        assert!(session.update(
            &Event::InputMethod(input_method::Event::Commit("日".to_owned())),
            Cursor::Unavailable,
        ));
        assert_eq!(
            session.messages,
            [
                control_event("tree/browser/search", ControlAction::Text("abx".to_owned())),
                control_event(
                    "tree/browser/search",
                    ControlAction::Text("abx\u{65e5}".to_owned())
                ),
            ]
        );
        let mut paste = character_event("v", Code::KeyV);
        if let Event::Keyboard(keyboard::Event::KeyPressed { modifiers, .. }) = &mut paste {
            *modifiers = Modifiers::COMMAND;
        }
        session.update(&paste, Cursor::Unavailable);
        assert_eq!(
            session.messages.last(),
            Some(&control_event(
                "tree/browser/search",
                ControlAction::Text("abx日 pasted".to_owned())
            ))
        );
    }
}
