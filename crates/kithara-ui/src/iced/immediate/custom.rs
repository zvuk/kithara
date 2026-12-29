use std::cell::RefCell;

use iced::{
    Element, Event, Length, Rectangle, Renderer, Size as IcedSize, Theme,
    advanced::{
        Clipboard, Shell, Widget as IcedWidget,
        layout::{self, Layout, Node},
        renderer,
        widget::{
            Id, Operation, Tree,
            operation::Focusable,
            tree::{State, Tag},
        },
    },
    mouse::Cursor,
    time::Instant as IcedInstant,
    window,
};

use crate::{
    draw::{DrawList, DrawListBuilder, Pt, Rect, Transform},
    iced::controls::{PaintState, Probe, paint_region, snapped},
    interact::{
        Hit, Input, PointerId, PointerInput, PointerOwnership, PointerPhase, iced as iced_interact,
    },
    render::{
        Published, Skin,
        custom::{CustomKinds, CustomWidget, Repaint, Size2, SizeLimits, TextMeasurer},
    },
};

/// One registered extension drawn straight into an iced canvas.
///
/// The widget owns its state, so callers cannot tell if its picture changed.
/// Each frame rebuilds the list and drops geometry only on change. Retained
/// hosts do the same.
pub(crate) struct Custom<'a> {
    path: &'a str,
    transform: Transform,
    skin: &'a Skin,
    kind: &'a str,
    kinds: Option<&'a CustomKinds>,
}

impl<'a> Custom<'a> {
    pub(crate) const fn new(kind: &'a str, kinds: Option<&'a CustomKinds>, skin: &'a Skin) -> Self {
        Self {
            skin,
            kind,
            kinds,
            path: kind,
            transform: Transform::IDENTITY,
        }
    }

    pub(crate) const fn posed(mut self, path: &'a str, transform: Transform) -> Self {
        self.path = path;
        self.transform = transform;
        self
    }
}

/// A picture nothing outside the widget can key.
///
/// The probe never holds, so each frame rebuilds the list. `Marks` compares
/// lists so unchanged drawings skip tessellation.
struct Redrawn;

impl Probe for Redrawn {
    type Key = ();

    fn holds(&self, _key: &Self::Key) -> bool {
        false
    }

    fn keep(self) -> Self::Key {}
}

impl Focusable for CustomState {
    fn focus(&mut self) {
        self.focused = true;
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn unfocus(&mut self) {
        self.focused = false;
    }
}

struct CustomState {
    path: String,
    holds: Option<PointerInput>,
    key_release: Option<PointerId>,
    overflows: bool,
    focused: bool,
    drawn: Option<IcedInstant>,
    paint: PaintState<()>,
    widget: RefCell<Option<Box<dyn CustomWidget<Action = Published>>>>,
    kind: String,
}

impl CustomState {
    fn new(path: &str, kind: &str, kinds: Option<&CustomKinds>) -> Self {
        let mut state = Self::vacant(path, kind);
        *state.widget.get_mut() = kinds.and_then(|kinds| kinds.make(kind));
        if state.widget.get_mut().is_none() {
            tracing::error!(kind, "no registered widget for this kind");
        }
        state
    }

    fn vacant(path: &str, kind: &str) -> Self {
        Self {
            path: path.to_owned(),
            holds: None,
            key_release: None,
            overflows: false,
            focused: false,
            kind: kind.to_owned(),
            widget: RefCell::new(None),
            paint: PaintState::default(),
            drawn: None,
        }
    }

    fn redraw(&mut self, now: IcedInstant, shell: &mut Shell<'_, Published>) {
        let elapsed = self.drawn.replace(now).map(|last| now.duration_since(last));
        let asked = self.repaint();
        if let Some(elapsed) = elapsed
            && let Some(published) = self
                .widget
                .get_mut()
                .as_mut()
                .and_then(|widget| widget.frame(elapsed))
        {
            shell.publish(published);
        }
        if asked != Repaint::None || self.repaint() == Repaint::Continuous {
            shell.request_redraw();
        }
    }

    fn repaint(&self) -> Repaint {
        self.widget
            .borrow()
            .as_deref()
            .map_or(Repaint::None, CustomWidget::repaint)
    }
}

impl Custom<'_> {
    fn hit(&self, layout: Layout<'_>, input: Input<'_>, cursor: Cursor) -> Hit {
        let bounds = snapped(layout.bounds());
        let at = match input {
            Input::Pointer(pointer) => pointer.at,
            Input::Wheel(_) => cursor.position().map(Into::into),
            _ => None,
        };
        let local = at.and_then(|point| {
            self.transform.unapply(Pt {
                x: point.x - bounds.x,
                y: point.y - bounds.y,
            })
        });
        Hit::new(
            local,
            Rect {
                x: 0.0,
                y: 0.0,
                w: bounds.width,
                h: bounds.height,
            },
        )
    }

    fn list(&self, state: &CustomState, bounds: Rect) -> DrawList {
        let mut list = DrawListBuilder::default();
        state
            .paint
            .shaped(self.skin.text_resources.as_ref(), |text| {
                if let Some(widget) = state.widget.borrow_mut().as_mut() {
                    list.transformed(self.transform, |list| {
                        widget.paint(
                            list,
                            &mut TextMeasurer::new(text),
                            bounds,
                            self.skin.custom(&state.kind),
                        );
                    });
                }
            });
        list.finish()
    }

    fn state_for<'s>(&self, tree: &'s mut Tree) -> &'s mut CustomState {
        let state = tree.state.downcast_mut::<CustomState>();
        if state.kind != self.kind || state.path != self.path {
            *state = CustomState::new(self.path, self.kind, self.kinds);
        }
        state
    }
}

impl IcedWidget<Published, Theme, Renderer> for Custom<'_> {
    fn diff(&self, tree: &mut Tree) {
        self.state_for(tree);
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: Cursor,
        _viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let state = tree.state.downcast_ref::<CustomState>();
        if bounds.width < 1.0 || bounds.height < 1.0 {
            return;
        }
        let bounds = snapped(bounds);
        state.paint.mark(Redrawn, || {
            self.list(state, Rectangle::with_size(bounds.size()).into())
        });
        state.paint.replay(
            renderer,
            bounds,
            |list| paint_region(self.transform, bounds.size(), list),
            self.skin.text_resources.as_ref(),
        );
    }

    fn layout(&mut self, tree: &mut Tree, _renderer: &Renderer, limits: &layout::Limits) -> Node {
        let resources = self.skin.text_resources.as_ref();
        let state = self.state_for(tree);
        state.overflows = !self.transform.is_identity();
        let asked = SizeLimits::new(
            Size2::new(limits.min().width, limits.min().height),
            Size2::new(limits.max().width, limits.max().height),
        );
        let intrinsic = state.paint.shaped(resources, |text| {
            state
                .widget
                .borrow_mut()
                .as_mut()
                .map_or_else(Size2::default, |widget| {
                    widget.measure(&mut TextMeasurer::new(text), asked)
                })
        });
        Node::new(limits.resolve(
            Length::Fill,
            Length::Fill,
            IcedSize::new(intrinsic.w, intrinsic.h),
        ))
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let bounds = layout.bounds();
        let points = [
            Pt { x: 0.0, y: 0.0 },
            Pt {
                x: bounds.width,
                y: 0.0,
            },
            Pt {
                x: 0.0,
                y: bounds.height,
            },
            Pt {
                x: bounds.width,
                y: bounds.height,
            },
        ]
        .map(|point| self.transform.apply(point));
        let left = points.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
        let top = points.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
        let right = points.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max);
        let bottom = points.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max);
        let posed = Rectangle {
            x: bounds.x + left,
            y: bounds.y + top,
            width: right - left,
            height: bottom - top,
        };
        let state = self.state_for(tree);
        if state.key_release.is_some() {
            operation.custom(None, posed, &mut state.key_release);
        }
        let Some(axes) = state
            .widget
            .get_mut()
            .as_ref()
            .and_then(|widget| widget.axes())
        else {
            operation.custom(None, posed, &mut state.holds);
            return;
        };
        let focused = state.focused;
        let mut selected = None;
        let mut focused_id = None;
        for mut axis in axes {
            let id = Id::from(format!("{}/{:?}", self.path, axis.axis));
            state.focused = focused && axis.focused;
            operation.focusable(Some(&id), posed, state);
            axis.focused = state.focused;
            operation.custom(Some(&id), posed, &mut axis);
            if axis.focused {
                selected = Some(axis.axis);
                focused_id = Some(id);
            }
        }
        state.focused = selected.is_some();
        if let Some(axis) = selected
            && let Some(widget) = state.widget.get_mut().as_mut()
        {
            widget.focus_axis(axis);
        }
        operation.custom(focused_id.as_ref(), posed, &mut state.holds);
    }

    fn size(&self) -> IcedSize<Length> {
        IcedSize::new(Length::Fill, Length::Fill)
    }

    fn state(&self) -> State {
        State::new(CustomState::new(self.path, self.kind, self.kinds))
    }

    fn tag(&self) -> Tag {
        Tag::of::<CustomState>()
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
        viewport: &Rectangle,
    ) {
        let state = self.state_for(tree);
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            state.redraw(*now, shell);
            return;
        }
        let Some(mut input) = iced_interact::input_at(event, cursor) else {
            return;
        };
        let Some(widget) = state.widget.get_mut().as_mut() else {
            return;
        };
        if !self.transform.is_invertible() {
            input = Input::Pointer(PointerInput::cancel_every());
        }
        let hit = self.hit(layout, input, cursor);
        match input {
            Input::Pointer(pointer) if pointer.phase == PointerPhase::Down => {
                if shell.is_event_captured()
                    || state.holds.is_some_and(|press| !press.owns(pointer))
                {
                    return;
                }
                let admitted = pointer
                    .at
                    .is_some_and(|point| viewport.contains(point.into()))
                    && widget.hit_test(hit);
                if pointer.presses_primary() {
                    state.focused = admitted;
                }
                if !admitted {
                    return;
                }
            }
            Input::Pointer(pointer) if pointer == PointerInput::cancel_every() => {
                state.focused = false;
            }
            Input::KeyPressed { .. } | Input::KeyReleased { .. } if !state.focused => return,
            _ => {}
        }
        let outcome = widget.input(input, hit);
        if matches!(input, Input::KeyPressed { .. })
            && outcome.ownership() == PointerOwnership::Release
        {
            state.key_release = state.holds.map(|press| press.id);
        }
        match outcome.ownership() {
            PointerOwnership::Claim => {
                if let Input::Pointer(pointer) = input {
                    state.holds = Some(pointer);
                }
            }
            PointerOwnership::Release => state.holds = None,
            PointerOwnership::Unchanged => {}
        }
        let captured = outcome.is_captured();
        if let Some(published) = outcome.value() {
            shell.publish(published);
        }
        if captured {
            shell.request_redraw();
            shell.capture_event();
        }
        if state.repaint() != Repaint::None {
            shell.request_redraw();
        }
    }
}

pub(crate) fn take_captures(tree: &mut Tree, captured: &mut Vec<Tree>) {
    if tree.tag == Tag::of::<CustomState>()
        && tree.state.downcast_ref::<CustomState>().holds.is_some()
    {
        let state = tree.state.downcast_ref::<CustomState>();
        let placeholder = State::new(CustomState::vacant(&state.path, &state.kind));
        captured.push(Tree {
            tag: tree.tag,
            state: std::mem::replace(&mut tree.state, placeholder),
            children: Vec::new(),
        });
        return;
    }
    for child in &mut tree.children {
        take_captures(child, captured);
    }
}

pub(crate) fn restore_captures(tree: &mut Tree, captured: &mut Vec<Tree>) {
    if tree.tag == Tag::of::<CustomState>() {
        let state = tree.state.downcast_ref::<CustomState>();
        if let Some(index) = captured.iter().position(|old| {
            let old = old.state.downcast_ref::<CustomState>();
            old.kind == state.kind && old.path == state.path
        }) {
            *tree = captured.swap_remove(index);
        }
        return;
    }
    for child in &mut tree.children {
        restore_captures(child, captured);
    }
}

pub(crate) fn cancel_captures(tree: &mut Tree, retired: &mut Vec<(PointerId, Option<Published>)>) {
    if tree.tag == Tag::of::<CustomState>() {
        let state = tree.state.downcast_mut::<CustomState>();
        if let Some(press) = state.holds.take() {
            state.focused = false;
            let action = state.widget.get_mut().as_mut().and_then(|widget| {
                widget
                    .input(
                        Input::Pointer(PointerInput::cancel_every()),
                        Hit::new(None, Rectangle::default().into()),
                    )
                    .value()
            });
            retired.push((press.id, action));
        }
    }
    for child in &mut tree.children {
        cancel_captures(child, retired);
    }
}

fn overflows(tree: &Tree) -> bool {
    if super::viewport_window(tree).is_some() {
        return false;
    }
    (tree.tag == Tag::of::<CustomState>() && tree.state.downcast_ref::<CustomState>().overflows)
        || tree.children.iter().any(overflows)
}

pub(crate) fn draw_viewport(
    tree: &Tree,
    bounds: Rectangle,
    viewport: &Rectangle,
) -> Option<Rectangle> {
    if viewport.width <= 0.0 || viewport.height <= 0.0 {
        None
    } else if bounds.intersects(viewport) {
        Some(*viewport)
    } else {
        overflows(tree).then(|| viewport.union(&bounds))
    }
}

#[derive(Default)]
pub(crate) struct Captured(pub(crate) bool);

impl Operation for Captured {
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(holds) = state.downcast_ref::<Option<PointerInput>>() {
            self.0 |= holds.is_some();
        }
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
}

impl<'a> From<Custom<'a>> for Element<'a, Published> {
    fn from(custom: Custom<'a>) -> Self {
        Self::new(custom)
    }
}

#[cfg(test)]
mod tests {
    use std::any::Any;

    use iced::{
        Pixels, Point, Size,
        advanced::{
            clipboard,
            layout::{Layout, Limits},
            widget::Tree,
        },
        keyboard::{
            self, Key as IcedKey, Location, Modifiers,
            key::{Code, Named, Physical},
        },
        mouse::Button,
        touch::{Event as Touch, Finger},
    };
    use iced_renderer::fallback::Renderer as FallbackRenderer;
    use iced_tiny_skia::Renderer as TinySkiaRenderer;
    use kithara_platform::time::Duration;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        builtin,
        draw::{DrawCmd, Geom, Rgba},
        iced::fonts::SANS,
        ids::SourceUri,
        interact::{Hit, Input, Outcome, PointerOwnership, PointerPhase},
        render::{
            CustomSkin, UiEvent, WindowCommand,
            custom::{Axis, AxisValue, CustomWidget, PairAction, Surface, TwoAxis},
        },
        skin::parse_skin_over,
    };

    mod consts {
        use super::Size;

        pub(super) const KIND: &str = "press-extension";
        pub(super) const VIEWPORT: Size = Size {
            width: 200.0,
            height: 120.0,
        };
    }

    /// An extension that answers a press with its own action and asks for the
    /// frame schedule the test names.
    struct PressExtension(Repaint);

    impl CustomWidget for PressExtension {
        type Action = ();

        fn hit_test(&self, hit: Hit) -> bool {
            hit.inside().is_some_and(|point| point.x < 20.0)
        }

        fn input(&mut self, input: Input<'_>, hit: Hit) -> Outcome<Self::Action> {
            let Input::Pointer(pointer) = input else {
                return Outcome::IGNORED;
            };
            if pointer.phase == PointerPhase::Down && hit.over() {
                return Outcome::set(()).with_ownership(PointerOwnership::Claim);
            }
            Outcome::IGNORED
        }

        fn measure(&mut self, _text: &mut TextMeasurer<'_>, _limits: SizeLimits) -> Size2 {
            Size2::new(40.0, 40.0)
        }

        fn paint(
            &mut self,
            list: &mut DrawListBuilder,
            _text: &mut TextMeasurer<'_>,
            bounds: Rect,
            skin: &CustomSkin,
        ) {
            list.fill_rect(
                bounds,
                skin.color("ink").unwrap_or(Rgba {
                    a: 1.0,
                    b: 1.0,
                    g: 1.0,
                    r: 1.0,
                }),
            );
        }

        fn repaint(&self) -> Repaint {
            self.0
        }
    }

    fn kinds(repaint: Repaint) -> CustomKinds {
        CustomKinds::default().with(
            consts::KIND,
            move || PressExtension(repaint),
            |()| UiEvent::Window(WindowCommand::Minimize),
        )
    }

    fn renderer() -> Renderer {
        FallbackRenderer::Secondary(TinySkiaRenderer::new(SANS, Pixels(14.0)))
    }

    /// A skin dressing the extension this host mounts in one named colour.
    fn dressed(ink: &str) -> Skin {
        let origin = SourceUri("skins/dressed.kskin.ron".to_owned());
        let text = format!(
            r#"(schema: "kithara.skin", version: 1, id: "dressed",
                custom: {{ "{kind}": {{ "ink": Color("{ink}") }} }})"#,
            kind = consts::KIND,
        );
        let document =
            parse_skin_over(builtin::skin_doc(), &text, &origin).expect("the patch parses");
        Skin::resolve(document, builtin::text_doc(), &origin, &builtin::resolver())
            .expect("the dressed document resolves")
    }

    /// What the mounted extension draws under one skin.
    fn drawn(skin: &Skin) -> DrawList {
        let kinds = kinds(Repaint::None);
        let custom = Custom::new(consts::KIND, Some(&kinds), skin);
        let state = CustomState::new(consts::KIND, consts::KIND, Some(&kinds));
        custom.list(
            &state,
            Rect {
                h: consts::VIEWPORT.height,
                w: consts::VIEWPORT.width,
                x: 0.0,
                y: 0.0,
            },
        )
    }

    /// The skin reaches the extension every frame rather than at its making,
    /// so a host that changed skins draws the extension in the new one.
    #[kithara::test]
    fn the_extension_is_drawn_in_what_the_skin_dresses_its_kind_in() {
        assert_ne!(
            drawn(&dressed("#ff0000")),
            drawn(&dressed("#0000ff")),
            "the two skins dress this kind in two colours, so an extension drawing the same list              under both is reading neither"
        );
    }

    /// One press delivered to a mounted extension, with what the host published
    /// and whether it kept the event to itself.
    fn press(kinds: &CustomKinds) -> (Vec<Published>, bool) {
        deliver(
            kinds,
            &Event::Mouse(iced::mouse::Event::ButtonPressed(Button::Left)),
            Cursor::Available(Point::new(10.0, 10.0)),
        )
    }

    #[kithara::test]
    fn unavailable_cursor_does_not_hide_touch() {
        let (events, captured) = deliver(
            &kinds(Repaint::None),
            &Event::Touch(Touch::FingerPressed {
                id: Finger(1),
                position: Point::new(10.0, 10.0),
            }),
            Cursor::Unavailable,
        );
        assert!(captured);
        assert_eq!(events, [Published::window(WindowCommand::Minimize)]);
    }

    fn deliver(kinds: &CustomKinds, event: &Event, cursor: Cursor) -> (Vec<Published>, bool) {
        let mut element: Element<'_, Published> =
            Custom::new(consts::KIND, Some(kinds), builtin::skin()).into();
        let renderer = renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, consts::VIEWPORT),
        );
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            event,
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(consts::VIEWPORT),
        );
        let captured = shell.is_event_captured();
        drop(shell);
        (messages, captured)
    }

    /// The frame schedule the host asked for after one delivered animation
    /// frame.
    fn after_a_frame(kinds: &CustomKinds) -> window::RedrawRequest {
        let mut element: Element<'_, Published> =
            Custom::new(consts::KIND, Some(kinds), builtin::skin()).into();
        let renderer = renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, consts::VIEWPORT),
        );
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Window(window::Event::RedrawRequested(
                IcedInstant::now() + Duration::from_millis(16),
            )),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(consts::VIEWPORT),
        );
        let asked = shell.redraw_request();
        drop(shell);
        asked
    }

    #[kithara::test(timeout(Long))]
    fn a_press_leaves_as_the_event_the_registry_maps_it_to() {
        let (messages, _) = press(&kinds(Repaint::None));

        assert_eq!(messages, [Published::window(WindowCommand::Minimize)]);
    }

    #[kithara::test]
    fn a_claimed_press_does_not_reach_the_rest_of_the_tree() {
        let (_, captured) = press(&kinds(Repaint::None));

        assert!(captured);
    }

    #[kithara::test]
    fn a_continuous_extension_keeps_the_loop_awake() {
        assert_eq!(
            after_a_frame(&kinds(Repaint::Continuous)),
            window::RedrawRequest::NextFrame,
        );
    }

    #[kithara::test(timeout(Long))]
    fn an_extension_that_asks_for_nothing_lets_the_loop_sleep() {
        assert_ne!(
            after_a_frame(&kinds(Repaint::None)),
            window::RedrawRequest::NextFrame,
        );
    }

    #[derive(Default)]
    struct Readings(Vec<AxisValue>);

    impl Operation for Readings {
        fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Any) {
            if let Some(axis) = state.downcast_ref::<AxisValue>() {
                self.0.push(*axis);
            }
        }

        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
    }

    fn key(named: Named) -> Event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: IcedKey::Named(named),
            modified_key: IcedKey::Named(named),
            physical_key: Physical::Code(Code::ArrowRight),
            location: Location::Standard,
            modifiers: Modifiers::empty(),
            text: None,
            repeat: false,
        })
    }

    #[kithara::test]
    fn custom_hit_test_can_decline_a_press_inside_the_layout() {
        let event = Event::Mouse(iced::mouse::Event::ButtonPressed(Button::Left));
        let result = deliver(
            &kinds(Repaint::None),
            &event,
            Cursor::Available(Point::new(30.0, 10.0)),
        );
        assert_eq!(result, (Vec::new(), false));
    }

    #[kithara::test(timeout(Long))]
    fn transformed_touch_paints_and_steps_only_the_focused_pair() {
        let kinds = CustomKinds::default().with(
            "pad",
            || {
                let surface =
                    Surface::rectangle(Size2::new(200.0, 120.0), [5.0; 4], Size2::new(10.0, 10.0))
                        .expect("surface");
                TwoAxis::new(7, ["Width", "Height"], [0.5; 2], 0.25, surface).expect("pair")
            },
            |action| match action {
                PairAction::Preview(_, [x, y])
                | PairAction::Cancel(_, [x, y])
                | PairAction::Commit(_, [x, y]) => UiEvent::Write {
                    key: "pair".into(),
                    value: crate::render::WriteValue::Point(Pt { x, y }),
                },
                _ => panic!("unexpected action"),
            },
        );
        let renderer = renderer();
        let pose = Transform::scale(Pt { x: 0.5, y: 0.5 })
            .then(Transform::translate(Pt { x: 20.0, y: 10.0 }));
        let mut mounted = [("one", 0.0), ("two", 200.0)].map(|(name, x)| {
            let mut custom = Custom::new("pad", Some(&kinds), builtin::skin()).posed(name, pose);
            let mut tree = Tree::new(&custom as &dyn IcedWidget<Published, Theme, Renderer>);
            let node = custom
                .layout(
                    &mut tree,
                    &renderer,
                    &Limits::new(Size::ZERO, consts::VIEWPORT),
                )
                .move_to(Point::new(x, 0.0));
            (custom, tree, node)
        });
        let mut messages = Vec::new();
        let id = Finger(1);
        let start = Point::new(270.0, 40.0);
        let mut pictures = Vec::new();
        let outside = Point::new(500.0, 200.0);
        for event in [
            Event::Touch(Touch::FingerPressed {
                id,
                position: start,
            }),
            Event::Touch(Touch::FingerMoved {
                id,
                position: outside,
            }),
            Event::Touch(Touch::FingerLifted {
                id,
                position: outside,
            }),
            key(Named::Space),
            key(Named::ArrowUp),
            Event::Touch(Touch::FingerPressed {
                id,
                position: start,
            }),
            key(Named::Escape),
        ] {
            for (custom, tree, node) in &mut mounted {
                custom.update(
                    tree,
                    &event,
                    Layout::new(node),
                    Cursor::Unavailable,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &Rectangle::with_size(Size::new(400.0, 120.0)),
                );
            }
            let (custom, tree, node) = &mut mounted[1];
            let (values, second) = [
                ([0.5, 0.5], false),
                ([1.0, 1.0], false),
                ([1.0, 1.0], false),
                ([1.0, 1.0], true),
                ([1.0, 0.75], true),
                ([0.5, 0.5], true),
                ([1.0, 0.75], true),
            ][pictures.len()];
            let mut readings = Readings::default();
            custom.operate(tree, Layout::new(node), &renderer, &mut readings);
            assert_eq!(
                readings
                    .0
                    .iter()
                    .map(|axis| (axis.value, axis.focused))
                    .collect::<Vec<_>>(),
                [(values[0], !second), (values[1], second)]
            );
            let state = tree.state.downcast_mut::<CustomState>();
            assert_eq!(state.repaint(), Repaint::NextFrame);
            pictures.push(custom.list(state, Rectangle::with_size(consts::VIEWPORT).into()));
            let commands = pictures.last().expect("picture").commands();
            let [
                ..,
                DrawCmd::Fill {
                    geom: Geom::RoundedRect { rect, .. },
                    ..
                },
                DrawCmd::Fill {
                    geom: Geom::Rect(mark),
                    ..
                },
            ] = commands
            else {
                panic!("marker")
            };
            let x = 25.0 + 90.0 * values[0];
            let y = 15.0 + 50.0 * values[1];
            assert_eq!(
                *rect,
                Rect {
                    x: x - 2.5,
                    y: y - 2.5,
                    w: 5.0,
                    h: 5.0
                }
            );
            let (w, h) = if second { (1.0, 3.0) } else { (3.0, 1.0) };
            assert_eq!(
                *mark,
                Rect {
                    x: x - w * 0.5,
                    y: y - h * 0.5,
                    w,
                    h
                }
            );
            let now = IcedInstant::now();
            state.drawn.get_or_insert(now);
            state.redraw(now, &mut Shell::new(&mut messages));
            let mut idle = Shell::new(&mut messages);
            state.redraw(now, &mut idle);
            assert_ne!(idle.redraw_request(), window::RedrawRequest::NextFrame);
            assert_eq!(state.repaint(), Repaint::None);
        }
        assert_ne!(pictures[0], pictures[1]);
        assert_eq!(pictures[1], pictures[2]);
        assert_ne!(pictures[2], pictures[3]);
        assert_ne!(pictures[3], pictures[4]);
        assert_ne!(pictures[4], pictures[5]);
        assert_eq!(pictures[4], pictures[6]);
        let mut readings = Readings::default();
        for (custom, tree, node) in &mut mounted {
            custom.operate(tree, Layout::new(node), &renderer, &mut readings);
        }
        assert_eq!(readings.0.len(), 4);
        let focused: Vec<_> = readings.0.iter().filter(|axis| axis.focused).collect();
        assert_eq!(focused.len(), 1);
        let axis = focused[0];
        assert_eq!(
            (axis.axis, axis.name, axis.value, axis.step),
            (Axis::Second, "Height", 0.75, 0.25)
        );
        assert_eq!(
            messages,
            [
                [0.5, 0.5],
                [1.0, 1.0],
                [1.0, 1.0],
                [1.0, 0.75],
                [0.5, 0.5],
                [1.0, 0.75]
            ]
            .map(|[x, y]| Published::Host(UiEvent::Write {
                key: "pair".into(),
                value: crate::render::WriteValue::Point(Pt { x, y })
            }))
        );
    }

    #[kithara::test]
    fn translated_custom_ink_and_focus_extend_past_the_layout_box() {
        struct FocusBounds(Vec<Rectangle>);
        impl Operation for FocusBounds {
            fn focusable(&mut self, _: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
                self.0.push(bounds);
            }

            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
        }
        let kinds = CustomKinds::default().with(
            "pair",
            || {
                let surface =
                    Surface::rectangle(Size2::new(100.0, 100.0), [5.0; 4], Size2::new(10.0, 10.0))
                        .expect("surface");
                TwoAxis::new(7, ["X", "Y"], [0.5; 2], 0.25, surface).expect("pair")
            },
            |_| UiEvent::Window(WindowCommand::Minimize),
        );
        let renderer = renderer();
        let pose = Transform::translate(Pt { x: 120.0, y: -30.0 });
        let mut custom = Custom::new("pair", Some(&kinds), builtin::skin()).posed("pair", pose);
        let mut tree = Tree::new(&custom as &dyn IcedWidget<Published, Theme, Renderer>);
        let node = custom.layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, Size::new(100.0, 100.0)),
        );
        let state = tree.state.downcast_ref::<CustomState>();
        let list = custom.list(state, Rectangle::with_size(node.size()).into());
        let clip = paint_region(pose, node.size(), &list);
        assert!(clip.contains(Point::new(170.0, 20.0)));
        assert!(clip.y < 0.0);
        let mut bounds = FocusBounds(Vec::new());
        custom.operate(&mut tree, Layout::new(&node), &renderer, &mut bounds);
        assert_eq!(
            bounds.0,
            [Rectangle {
                x: 120.0,
                y: -30.0,
                width: 100.0,
                height: 100.0
            }; 2]
        );
    }
}
