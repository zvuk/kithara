use std::any::Any;

use iced::{
    Element, Event, Length, Point, Rectangle, Renderer, Size, Theme, Vector,
    advanced::{
        Clipboard, Renderer as _, Shell, Widget as IcedWidget,
        graphics::geometry::Renderer as _,
        layout::{Layout, Limits, Node},
        mouse,
        mouse::{Cursor, Interaction},
        overlay, renderer,
        widget::{
            Id, Operation, Tree,
            tree::{State, Tag},
        },
    },
    time::Instant,
    touch::Event as TouchEvent,
    widget::canvas::Frame,
    window::Event as WindowEvent,
};

use crate::{
    backends::{finish, replay_ordered},
    draw::{DrawListBuilder, Rect},
    hosts::scroll::{Bar, Window},
    iced::{
        controls::scroll_layout::{clipped, place, regions},
        tree::{
            absorb_shell, blur_skipped,
            geometry::{Capture, Pick, Picked, PressKind},
            pending_child,
        },
    },
    interact::{
        CursorShape, Hit, Input, Outcome, PointerId, PointerInput, PointerOwnership, PointerPhase,
        iced as iced_interact,
    },
    render::{ControlAction, Published, ScrollSnap, Skin},
    skin::ScrollSkin,
};

/// The window a viewport keeps between frames, and whether the last press
/// landed inside it. Keys reach a rack only after such a press.
struct Held {
    path: String,
    skin_id: String,
    scroll: ScrollSkin,
    retired: Option<Published>,
    last_frame: Option<Instant>,
    focused: bool,
    engine_held: bool,
    window: Window,
}

pub(crate) fn project_capture(tree: &mut Tree, paths: &[&str]) {
    if tree.tag == Tag::of::<Held>() {
        let held = tree.state.downcast_mut::<Held>();
        let captured = held
            .window
            .snap_path()
            .is_some_and(|path| paths.contains(&path));
        if captured && !held.engine_held {
            held.window.arrest_coast();
            held.last_frame = None;
        }
        held.engine_held = captured;
    }
}

pub(crate) fn blur_window(tree: &mut Tree) {
    if tree.tag == Tag::of::<Held>() {
        tree.state.downcast_mut::<Held>().focused = false;
    }
}

pub(crate) fn viewport_window(tree: &Tree) -> Option<&Window> {
    window(tree.tag, &tree.state)
}

pub(super) fn window(tag: Tag, state: &State) -> Option<&Window> {
    (tag == Tag::of::<Held>()).then(|| &state.downcast_ref::<Held>().window)
}

pub(crate) fn context_scroll(tree: &Tree) -> Option<(&str, f32)> {
    (tree.tag == Tag::of::<Held>()).then(|| {
        let held = tree.state.downcast_ref::<Held>();
        (held.path.as_str(), held.window.offset())
    })
}

/// A window over a child taller than itself.
///
/// Iced's built-in scrollable hides its offset, which would force duplicate
/// state for a scrollbar. This viewport shares the common window with Masonry,
/// keeping wheel distance and scrollbar math identical.
pub(crate) struct Viewport<'a> {
    path: &'a str,
    snap: Option<(&'a str, ScrollSnap)>,
    skin: &'a Skin,
    children: Vec<Element<'a, Published>>,
    height: Length,
    width: Length,
}

impl<'a> Viewport<'a> {
    pub(crate) fn new(
        child: Element<'a, Published>,
        width: Length,
        height: Length,
        skin: &'a Skin,
    ) -> Self {
        Self {
            path: "",
            snap: None,
            skin,
            children: vec![child],
            height,
            width,
        }
    }

    pub(crate) fn bind(mut self, path: &'a str, binding: Option<&ScrollSnap>) -> Self {
        self.path = path;
        self.snap = binding.map(|snap| (path, snap.clone()));
        self
    }

    fn reconcile(&self, held: &mut Held) {
        self.path.clone_into(&mut held.path);
        if held.skin_id != self.skin.id() || held.scroll != self.skin.scroll {
            self.skin.id().clone_into(&mut held.skin_id);
            held.scroll = self.skin.scroll;
            held.focused = false;
            held.window.let_go();
            if let Some(id) = held.window.contact() {
                let cancel = PointerInput {
                    id,
                    ..PointerInput::cancel_every()
                };
                held.retired = held.window.snap_input(Input::Pointer(cancel), None).value();
            }
        }
        let (path, binding) = self
            .snap
            .as_ref()
            .map_or(("", None), |(path, binding)| (*path, Some(binding)));
        if let (_, Some(event)) = held.window.bind(path, binding) {
            held.retired = Some(event);
        }
    }

    pub(crate) fn section(mut self, section: Option<[Element<'a, Published>; 2]>) -> Self {
        self.children.extend(section.into_iter().flatten());
        self
    }
}

impl IcedWidget<Published, Theme, Renderer> for Viewport<'_> {
    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(&self.children);
        self.reconcile(tree.state.downcast_mut::<Held>());
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let Some(clip) = bounds.intersection(viewport) else {
            return;
        };
        for ((widget, state), (child, region)) in self
            .children
            .iter()
            .zip(&tree.children)
            .zip(regions(layout))
        {
            let Some(area) = region.intersection(&clip) else {
                continue;
            };
            let Some(traversal) = super::draw_viewport(state, child.bounds(), &area) else {
                continue;
            };
            renderer.with_layer(area, |renderer| {
                widget.as_widget().draw(
                    state,
                    renderer,
                    theme,
                    style,
                    child,
                    clipped(cursor, area),
                    &traversal,
                );
            });
        }
        let mut list = DrawListBuilder::default();
        tree.state.downcast_ref::<Held>().window.indicate(
            Rect {
                h: bounds.height,
                w: bounds.width,
                x: 0.0,
                y: 0.0,
            },
            (Bar::new(self.skin), cursor.is_over(bounds)),
            &mut list,
        );
        let list = list.finish();
        if list.commands().is_empty() {
            return;
        }
        renderer.with_layer(clip, |renderer| {
            renderer.with_translation(Vector::new(bounds.x, bounds.y), |renderer| {
                let mut frame = Frame::new(renderer, bounds.size());
                replay_ordered(&list, &mut frame, self.skin.text_resources.as_ref());
                renderer.draw_geometry(finish(frame.into_geometry()));
            });
        });
    }

    /// The window is the declared box; the child keeps whatever height it asked
    /// for and the window moves it under itself.
    ///
    /// Measures the scrolled axis uncompressed so a `Fill` child reports its
    /// content size. A compressed limit would match the window height, leaving
    /// nothing to scroll.
    fn layout(&mut self, tree: &mut Tree, renderer: &Renderer, limits: &Limits) -> Node {
        let size = limits.resolve(self.width, self.height, limits.max());
        let window = &tree.state.downcast_ref::<Held>().window;
        if window.empty() {
            return Node::new(size);
        }
        let horizontal = window.horizontal();
        let limit = if horizontal {
            Size::new(f32::INFINITY, size.height)
        } else {
            Size::new(size.width, f32::INFINITY)
        };
        let inner = Limits::with_compression(Size::ZERO, limit, Size::new(horizontal, !horizontal));
        let mut nodes: Vec<_> = self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .map(|(widget, state)| widget.as_widget_mut().layout(state, renderer, &inner))
            .collect();
        let window = &mut tree.state.downcast_mut::<Held>().window;
        place(window, &mut nodes, size);
        Node::with_children(size, nodes)
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: Cursor,
        _viewport: &Rectangle,
        renderer: &Renderer,
    ) -> Interaction {
        let bounds = layout.bounds();
        let window = &tree.state.downcast_ref::<Held>().window;
        let shape = window.cursor(&iced_interact::hit(bounds, cursor), Bar::new(self.skin));
        if shape != CursorShape::None {
            return shape.into();
        }
        self.children
            .iter()
            .zip(&tree.children)
            .zip(regions(layout))
            .map(|((widget, state), (child, region))| {
                widget.as_widget().mouse_interaction(
                    state,
                    child,
                    clipped(cursor, region),
                    &region,
                    renderer,
                )
            })
            .max()
            .unwrap_or_default()
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let bounds = layout.bounds();
        if let Some(probe) = Pick::request(operation, bounds) {
            let Some(probe) = probe.within(bounds) else {
                return;
            };
            let mut pick = Pick::new(probe);
            for ((widget, state), (child, region)) in self
                .children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(regions(layout))
            {
                if probe.within(region).is_some() {
                    widget
                        .as_widget_mut()
                        .operate(state, child, renderer, &mut pick);
                }
            }
            if let Some((path, _)) = &self.snap
                && !pick.vetoed()
                && tree
                    .state
                    .downcast_ref::<Held>()
                    .window
                    .position()
                    .is_some()
            {
                let target = pick
                    .target
                    .get_or_insert_with(|| Picked::surface(PressKind::Free));
                if target.viewport.is_none() {
                    target.viewport = Some((*path).to_owned());
                }
            }
            pick.finish(operation, bounds);
            return;
        }
        operation.container(None, bounds);
        operation.traverse(&mut |operation| {
            let held = tree.state.downcast_mut::<Held>();
            let mut destination = Destination(None);
            operation.custom(None, bounds, &mut destination);
            match destination.0.as_deref() {
                Some(path) => {
                    if self.snap.as_ref().is_some_and(|(own, _)| *own == path) {
                        if held.window.dragging()
                            || tree.children.iter().any(|child| held.captured(child))
                        {
                            operation.custom(None, bounds, &mut Occupied);
                        } else {
                            operation.custom(None, bounds, held);
                        }
                    }
                }
                None => operation.custom(None, bounds, held),
            }
            for ((widget, state), child) in self
                .children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(layout.children())
            {
                widget
                    .as_widget_mut()
                    .operate(state, child, renderer, operation);
            }
        });
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Published, Theme, Renderer>> {
        if tree.state.downcast_ref::<Held>().window.empty() {
            return None;
        }
        overlay::from_children(
            &mut self.children,
            tree,
            layout,
            renderer,
            &layout.bounds().intersection(viewport).unwrap_or_default(),
            translation,
        )
    }

    fn size(&self) -> Size<Length> {
        Size::new(self.width, self.height)
    }

    fn state(&self) -> State {
        let mut held = Held {
            path: self.path.to_owned(),
            skin_id: self.skin.id().to_owned(),
            scroll: self.skin.scroll,
            retired: None,
            focused: false,
            engine_held: false,
            last_frame: None,
            window: Window::new(),
        };
        self.reconcile(&mut held);
        State::new(held)
    }

    fn tag(&self) -> Tag {
        Tag::of::<Held>()
    }

    /// The window hears its own gesture before the child does, and the child
    /// then hears the event as one outside itself. The wheel goes to the child
    /// first. The window takes only what the child left.
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let bar = Bar::new(self.skin);
        let held = tree.state.downcast_mut::<Held>();
        let captured = tree.children.iter().any(|child| held.captured(child));
        held.observe(event, bar, captured, shell);
        let input = iced_interact::input_at(event, cursor);
        let Some(cursor) = held.admit(event, input, cursor, bounds, shell, &mut tree.children[0])
        else {
            if matches!(input, Some(Input::Pointer(pointer)) if pointer.presses_primary()) {
                for child in &mut tree.children {
                    blur_skipped(child, shell);
                }
            }
            return;
        };
        if held.window.snapping()
            && (held.window.dragging() || captured)
            && matches!(input, Some(Input::Pointer(pointer)) if pointer.presses_primary())
        {
            shell.capture_event();
            return;
        }
        let hit = iced_interact::hit(bounds, cursor);
        let taken = input.is_some_and(|input| settle(held.first(input, &hit, bar), shell));
        let within = held.child_cursor(event, cursor, bounds, bar, &hit, taken);
        let shown = bounds.intersection(viewport);
        let mut deliver = |event: &Event, shell: &mut Shell<'_, Published>| {
            for ((widget, state), (child, region)) in self
                .children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(regions(layout))
            {
                let area = super::input_viewport(
                    state,
                    child.bounds(),
                    region.intersection(viewport).unwrap_or_default(),
                    input,
                );
                let pointer = if starts_gesture(event) {
                    clipped(within, region)
                } else {
                    within
                };
                widget.as_widget_mut().update(
                    state, event, child, pointer, renderer, clipboard, shell, &area,
                );
            }
        };
        if let Some(Input::Pointer(pointer)) = input
            && pointer.presses_primary()
            && self
                .snap
                .as_ref()
                .is_some_and(|(_, snap)| !snap.slots.is_empty())
        {
            held.press_child(pointer, event, bounds, shell, deliver);
            held.watch_child(pointer, bounds, &mut tree.children[0]);
        } else {
            deliver(event, shell);
        }
        let Some(input) = input else {
            return;
        };
        if tree.children.iter().any(|child| held.captured(child)) {
            if matches!(input, Input::Pointer(pointer) if pointer.presses_primary()) {
                held.window.arrest_coast();
                held.last_frame = None;
            }
        } else if shown.is_some() && !shell.is_event_captured() {
            held.after_child(input, &hit, bar, bounds, shell);
        }
    }
}

impl Held {
    fn admit(
        &mut self,
        event: &Event,
        input: Option<Input<'_>>,
        cursor: Cursor,
        bounds: Rectangle,
        shell: &mut Shell<'_, Published>,
        tree: &mut Tree,
    ) -> Option<Cursor> {
        let watching = self.window.watched().is_some();
        if watching
            && let Some(Input::Pointer(p)) = input
            && matches!(p.phase, PointerPhase::Move | PointerPhase::MoveLongPress)
            && self.window.has_contact(p.id)
            && pending_child(tree).and_then(|e| e.pending_press()) != self.window.watched()
        {
            return Some(cursor);
        }
        let cursor = match (event, input) {
            (Event::Touch(_), Some(Input::Pointer(pointer))) if self.window.snapping() => {
                pointer.at.map_or(Cursor::Unavailable, |at| {
                    Cursor::Available(Point::new(at.x, at.y))
                })
            }
            _ => cursor,
        };
        if let Some(Input::Pointer(pointer)) = input
            && self.window.snapping()
        {
            let mut messages = Vec::new();
            let mut local = Shell::new(&mut messages);
            let captured = self.capture(pointer, bounds, cursor, &mut local);
            if watching
                && self.window.dragging()
                && let Some(engine) = pending_child(tree)
            {
                engine.cancel_pending_press();
                crate::iced::tree::publish_presses(engine.take_presses(), shell);
            }
            shell.merge(local, std::convert::identity);
            if captured {
                return None;
            }
        }
        Some(cursor)
    }

    fn after_child(
        &mut self,
        input: Input<'_>,
        hit: &Hit,
        bar: Bar,
        bounds: Rectangle,
        shell: &mut Shell<'_, Published>,
    ) {
        if self.window.snapping() {
            let reaches = match input {
                Input::KeyPressed { .. } => self.focused,
                Input::Pointer(p) => p.presses_primary() && hit.over(),
                Input::Wheel(_) => hit.over(),
                _ => false,
            };
            if reaches {
                self.snap(input, bounds, None, shell);
            }
        } else {
            settle(self.unclaimed(input, hit, bar), shell);
        }
    }

    fn capture(
        &mut self,
        pointer: PointerInput,
        bounds: Rectangle,
        cursor: Cursor,
        shell: &mut Shell<'_, Published>,
    ) -> bool {
        if pointer.presses_primary() {
            self.focused = cursor.is_over(bounds);
            return !self.focused;
        }
        if self.window.has_contact(pointer.id) {
            if pointer.is_other_button() {
                return self.window.watched().is_none();
            }
            self.snap(Input::Pointer(pointer), bounds, None, shell);
            return self.window.watched().is_none()
                && !matches!(
                    pointer.phase,
                    PointerPhase::Up | PointerPhase::DoubleClick | PointerPhase::Cancel
                );
        }
        if pointer.id == PointerInput::cancel_every().id
            && let Some(id) = self.window.contact()
        {
            self.snap(
                Input::Pointer(PointerInput { id, ..pointer }),
                bounds,
                None,
                shell,
            );
        }
        false
    }

    fn captured(&self, child: &Tree) -> bool {
        self.engine_held
            || super::custom::captured(child)
            || crate::iced::tree::engine_captured(child)
    }

    fn child_cursor(
        &self,
        event: &Event,
        cursor: Cursor,
        bounds: Rectangle,
        bar: Bar,
        hit: &Hit,
        taken: bool,
    ) -> Cursor {
        if taken || (!self.window.snapping() && starts_gesture(event) && bar.covers(hit)) {
            Cursor::Unavailable
        } else if starts_gesture(event) {
            clipped(cursor, bounds)
        } else {
            cursor
        }
    }

    /// Offers the window what it hears before its child. A primary press gives
    /// it the keys or takes them away.
    fn first(&mut self, input: Input<'_>, hit: &Hit, bar: Bar) -> Outcome<f32> {
        let Input::Pointer(pointer) = input else {
            return Outcome::IGNORED;
        };
        if pointer.presses_primary() {
            self.focused = hit.over();
        }
        self.window.pointer(input, hit, bar)
    }

    fn frame(&mut self, now: Instant, inclusive: bool, shell: &mut Shell<'_, Published>) {
        let last = self.last_frame.unwrap_or(now);
        self.last_frame = Some(now.max(last));
        if let Some(event) = self
            .window
            .advance(now.saturating_duration_since(last), inclusive)
        {
            shell.publish(event);
            shell.invalidate_layout();
        }
        if self.window.needs_tick() {
            shell.request_redraw();
        }
    }

    fn observe(
        &mut self,
        event: &Event,
        bar: Bar,
        captured: bool,
        shell: &mut Shell<'_, Published>,
    ) {
        if let Some(event) = self.retired.take() {
            shell.publish(event);
        }
        if let Event::Window(WindowEvent::RedrawRequested(now)) = event {
            if self.window.coasting() && captured {
                self.last_frame = None;
            } else if self.window.snapping() {
                self.frame(*now, true, shell);
            } else if self.window.animating(bar) {
                shell.request_redraw();
            }
        }
    }

    fn press_child(
        &mut self,
        pointer: PointerInput,
        event: &Event,
        bounds: Rectangle,
        shell: &mut Shell<'_, Published>,
        mut deliver: impl FnMut(&Event, &mut Shell<'_, Published>),
    ) {
        let mut messages = Vec::new();
        let mut local = Shell::new(&mut messages);
        deliver(event, &mut local);
        absorb_shell(shell, &local);
        for message in messages {
            if let Published::Gesture {
                path,
                action: ControlAction::Activate,
            } = &message
                && let Some(anchor) = self.window.slot(|slot| slot == path)
            {
                if let Event::Touch(TouchEvent::FingerPressed { id, position }) = event {
                    let cancel = Event::Touch(TouchEvent::FingerLost {
                        id: *id,
                        position: *position,
                    });
                    deliver(&cancel, &mut Shell::new(&mut Vec::new()));
                }
                self.snap(Input::Pointer(pointer), bounds, Some(anchor), shell);
            } else {
                shell.publish(message);
            }
        }
    }

    fn snap(
        &mut self,
        input: Input<'_>,
        bounds: Rectangle,
        slot: Option<String>,
        shell: &mut Shell<'_, Published>,
    ) {
        self.snap_at(input, bounds, slot, Instant::now(), shell);
    }

    fn snap_at(
        &mut self,
        input: Input<'_>,
        bounds: Rectangle,
        slot: Option<String>,
        now: Instant,
        shell: &mut Shell<'_, Published>,
    ) {
        let input = match input {
            Input::Pointer(mut pointer) => {
                if let Some(at) = &mut pointer.at {
                    at.x -= bounds.x;
                    at.y -= bounds.y;
                }
                Input::Pointer(pointer)
            }
            other => other,
        };
        let down = matches!(input, Input::Pointer(p) if p.presses_primary() && self.window.contact().is_none());
        let phase = match input {
            Input::Pointer(p) if self.window.has_contact(p.id) => Some(p.phase),
            _ => None,
        };
        let motion = matches!(
            phase,
            Some(PointerPhase::Move | PointerPhase::MoveLongPress)
        );
        if motion || phase == Some(PointerPhase::Up) {
            self.frame(now, !motion, shell);
        }
        let before = self.window.position();
        let outcome = self.window.snap_input(input, slot);
        if down && outcome.is_captured() {
            self.last_frame = None;
            self.frame(now, true, shell);
        } else if motion && self.window.needs_tick() {
            self.frame(now, true, shell);
        }
        if outcome.is_captured() {
            if !matches!(input, Input::Pointer(p) if p.phase == PointerPhase::Cancel) {
                shell.capture_event();
            }
            shell.request_redraw();
        }
        if before != self.window.position() {
            shell.invalidate_layout();
        }
        if let Some(event) = outcome.value() {
            shell.publish(event);
        }
    }

    /// Offers the window an input that no control took. A key reaches it only
    /// while it holds the keys, any other input only over it.
    fn unclaimed(&mut self, input: Input<'_>, hit: &Hit, bar: Bar) -> Outcome<f32> {
        let reaches = match input {
            Input::KeyPressed { .. } => self.focused,
            _ => hit.over(),
        };
        if reaches {
            self.window.unclaimed(input, hit, bar)
        } else {
            Outcome::IGNORED
        }
    }

    fn watch_child(&mut self, mut local: PointerInput, bounds: Rectangle, tree: &mut Tree) {
        if let Some(path) = pending_child(tree).and_then(|e| e.pending_press())
            && let Some(slot) = self.window.slot(|slot| slot == path)
        {
            if let Some(at) = &mut local.at {
                at.x -= bounds.x;
                at.y -= bounds.y;
            }
            let _ = self.window.watch_child(local, slot);
            self.last_frame = Some(Instant::now());
        }
    }
}

struct Destination(Option<String>);
struct Occupied;

pub(crate) struct Admission<'shell, 'messages> {
    pub(crate) shell: &'shell mut Shell<'messages, Published>,
    pub(crate) pointer: PointerInput,
    pub(crate) claimed: bool,
    pub(crate) preserve_focus: Option<Id>,
    pub(crate) target: Option<Picked>,
    pub(crate) contact: bool,
    pub(crate) started: bool,
    /// The pointer a captured component in the document answers.
    pub(crate) holder: Option<PointerId>,
}

impl Admission<'_, '_> {
    /// Starts the contact the pick chose, when this window can own it.
    fn begin(&mut self, held: &mut Held, bounds: Rectangle) {
        if held.window.position().is_none() {
            return;
        }
        let Some((kind, route)) = self
            .target
            .as_ref()
            .map(|target| (target.kind, target.route.clone()))
        else {
            return;
        };
        let slot = match kind {
            PressKind::Free => None,
            PressKind::Activation => {
                let Some(route) = route.as_deref() else {
                    return;
                };
                let Some(slot) = held.window.slot(|path| path == route) else {
                    return;
                };
                Some(slot)
            }
            PressKind::Custom => {
                self.claimed = true;
                return;
            }
            PressKind::Control | PressKind::Blocked => return,
        };
        held.snap(Input::Pointer(self.pointer), bounds, slot, self.shell);
        self.started = held.window.has_contact(self.pointer.id) && held.window.dragging();
        self.claimed |= self.started;
    }
}

impl Operation for Admission<'_, '_> {
    fn custom(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Any) {
        if let Some(capture) = state.downcast_mut::<Capture>() {
            self.holder = Some(capture.0);
            return;
        }
        if let Some(destination) = state.downcast_mut::<Destination>() {
            destination.0 = self
                .target
                .as_ref()
                .and_then(|target| target.viewport.clone());
            return;
        }
        if self.target.is_some() {
            if self.started || self.shell.is_event_captured() {
                return;
            }
            if state.is::<Occupied>() {
                self.shell.capture_event();
            } else if let Some(held) = state.downcast_mut::<Held>() {
                self.begin(held, bounds);
            }
            return;
        }
        if let Some(holds) = state.downcast_ref::<Option<PointerInput>>() {
            self.claimed |= holds.is_some_and(|press| press.owns(self.pointer));
            if self.pointer.presses_primary()
                && holds.is_some_and(|press| !press.owns(self.pointer))
            {
                self.preserve_focus = self.preserve_focus.take().or_else(|| id.cloned());
            }
            return;
        }
        let Some(held) = state.downcast_mut::<Held>().filter(|_| !self.contact) else {
            return;
        };
        if self.pointer == PointerInput::cancel_every() {
            if let Some(owner) = held.window.contact() {
                held.snap(
                    Input::Pointer(PointerInput {
                        id: owner,
                        ..self.pointer
                    }),
                    bounds,
                    None,
                    self.shell,
                );
            }
            return;
        }
        if held.window.has_contact(self.pointer.id) {
            if held.window.watched().is_some() {
                self.claimed = true;
                return;
            }
            self.contact = true;
            held.snap(Input::Pointer(self.pointer), bounds, None, self.shell);
        }
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
}

/// Tells every window about a primary press that a control above them took.
/// A window under the press takes the keys, and any other gives them up. A
/// gesture whose lift never came ends.
pub(crate) struct Pressed {
    /// Where the press landed, or `None` outside the window that holds the
    /// widgets under visit.
    at: Option<Point>,
}

impl Pressed {
    /// The notice of `input`, if that is a primary press.
    pub(crate) fn of(input: Option<Input<'_>>, cursor: Cursor) -> Option<Self> {
        let pressed = matches!(input, Some(Input::Pointer(pointer)) if pointer.presses_primary());
        pressed.then(|| Self {
            at: cursor.position(),
        })
    }
}

impl Operation for Pressed {
    fn custom(&mut self, _id: Option<&Id>, bounds: Rectangle, state: &mut dyn Any) {
        if let Some(held) = state.downcast_mut::<Held>() {
            self.at = self.at.filter(|at| bounds.contains(*at));
            held.focused = self.at.is_some();
            held.window.let_go();
        } else if let Some(anchor) = state.downcast_mut::<super::anchored::State>() {
            anchor.press = self.at.filter(|at| bounds.contains(*at));
        }
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let at = self.at;
        operate(self);
        self.at = at;
    }
}

/// Whether `event` starts a gesture. A gesture already under way keeps its
/// pointer when that pointer leaves the window.
const fn starts_gesture(event: &Event) -> bool {
    matches!(
        event,
        Event::Mouse(mouse::Event::ButtonPressed(_) | mouse::Event::WheelScrolled { .. })
            | Event::Touch(TouchEvent::FingerPressed { .. })
    )
}

/// Shows what the window did with an input, and answers whether it took it.
fn settle(outcome: Outcome<f32>, shell: &mut Shell<'_, Published>) -> bool {
    if outcome.is_captured() {
        shell.capture_event();
    }
    if outcome.has_value() {
        shell.invalidate_layout();
    }
    if outcome.has_value() || outcome.ownership() != PointerOwnership::Unchanged {
        shell.request_redraw();
    }
    outcome.is_captured()
}

impl<'a> From<Viewport<'a>> for Element<'a, Published> {
    fn from(viewport: Viewport<'a>) -> Self {
        Self::new(viewport)
    }
}

#[cfg(test)]
mod tests {
    use iced::{
        advanced::clipboard,
        mouse::{Cursor, ScrollDelta},
        widget::Space,
    };
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        builtin,
        draw::Pt,
        iced::testing::headless_renderer,
        interact::{PointerId, ScrollAxis},
        render::{ScrollPhase, SnapMode, UiEvent},
        skin::ScrollStyle,
    };

    mod consts {
        use iced::Point;
        use kithara_platform::time::Duration;

        pub(super) const COAST: Duration = Duration::from_millis(240);
        pub(super) const HOLD: Duration = Duration::from_millis(500);
        pub(super) const IDLE: Duration = Duration::from_secs(5);
        pub(super) const SAMPLE: Duration = Duration::from_millis(120);
        pub(super) const BAND: f32 = 0.5;
        pub(super) const PRESS: Point = Point { x: 50.0, y: 80.0 };
        pub(super) const THRESHOLD: f32 = 6.0;

        pub(super) const CONTENT: f32 = 300.0;
        pub(super) const END: f32 = 240.0;
        pub(super) const OUTER: f32 = 100.0;
        pub(super) const RACK: f32 = 200.0;
        pub(super) const RAIL: f32 = 2.0;
        pub(super) const STEP: f32 = 40.0;
        pub(super) const WIDTH: f32 = 200.0;
        pub(super) const WHEEL: Point = Point { x: 100.0, y: 50.0 };
    }

    struct TakesWheel;

    impl IcedWidget<Published, Theme, Renderer> for TakesWheel {
        fn draw(
            &self,
            _tree: &Tree,
            _renderer: &mut Renderer,
            _theme: &Theme,
            _style: &renderer::Style,
            _layout: Layout<'_>,
            _cursor: Cursor,
            _viewport: &Rectangle,
        ) {
        }

        fn layout(&mut self, _tree: &mut Tree, _renderer: &Renderer, limits: &Limits) -> Node {
            Node::new(limits.resolve(
                Length::Fixed(consts::WIDTH),
                Length::Fixed(consts::CONTENT),
                limits.max(),
            ))
        }

        fn size(&self) -> Size<Length> {
            Size::new(Length::Fixed(consts::WIDTH), Length::Fixed(consts::CONTENT))
        }

        fn update(
            &mut self,
            _tree: &mut Tree,
            event: &Event,
            _layout: Layout<'_>,
            _cursor: Cursor,
            _renderer: &Renderer,
            _clipboard: &mut dyn Clipboard,
            shell: &mut Shell<'_, Published>,
            _viewport: &Rectangle,
        ) {
            if matches!(event, Event::Mouse(mouse::Event::WheelScrolled { .. })) {
                shell.capture_event();
            }
        }
    }

    struct Rig<'a> {
        element: Element<'a, Published>,
        node: Node,
        renderer: Renderer,
        tree: Tree,
        viewport: Rectangle,
    }

    impl<'a> Rig<'a> {
        fn layout(&mut self) {
            self.node = self.element.as_widget_mut().layout(
                &mut self.tree,
                &self.renderer,
                &Limits::new(Size::ZERO, self.viewport.size()),
            );
        }

        fn mount(element: Element<'a, Published>, viewport: Size) -> Self {
            let renderer = headless_renderer();
            let tree = Tree::new(element.as_widget());
            let mut rig = Self {
                element,
                node: Node::new(Size::ZERO),
                renderer,
                tree,
                viewport: Rectangle::with_size(viewport),
            };
            rig.layout();
            rig
        }

        fn wheel_at(&mut self, at: Point, y: f32) {
            let mut clipboard = clipboard::Null;
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            self.element.as_widget_mut().update(
                &mut self.tree,
                &Event::Mouse(mouse::Event::WheelScrolled {
                    delta: ScrollDelta::Lines { y, x: 0.0 },
                }),
                Layout::new(&self.node),
                Cursor::Available(at),
                &self.renderer,
                &mut clipboard,
                &mut shell,
                &self.viewport,
            );
            self.layout();
        }
    }

    fn pressed_tile(shell: &mut Shell<'_, Published>) -> (State, Rectangle, Instant) {
        let binding = ScrollSnap::builder()
            .axis(ScrollAxis::Vertical)
            .snap(SnapMode::Item {
                extent: consts::STEP,
                band: consts::BAND,
            })
            .keys(vec![0, 1, 2, 3])
            .max_coast(consts::COAST)
            .hold(consts::HOLD)
            .slots([("tile".to_owned(), 0)].into())
            .build();
        let viewport = Viewport::new(
            space(consts::CONTENT),
            Length::Fill,
            Length::Fill,
            builtin::skin(),
        )
        .bind("list", Some(&binding));
        let mut state = viewport.state();
        let held = state.downcast_mut::<Held>();
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(consts::WIDTH, consts::OUTER));
        let now = Instant::now();
        held.frame(now - consts::IDLE, true, shell);
        held.snap_at(
            pointer(PointerPhase::Down, consts::PRESS.y),
            bounds,
            Some("tile".into()),
            now,
            shell,
        );
        (state, bounds, now)
    }

    fn pointer(phase: PointerPhase, y: f32) -> Input<'static> {
        Input::Pointer(PointerInput::new(
            PointerId::finger(1),
            None,
            phase,
            Some(Pt {
                y,
                x: consts::PRESS.x,
            }),
            1,
        ))
    }

    #[kithara::test]
    fn threshold_motion_wins_at_the_hold_deadline() {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        let (mut state, bounds, start) = pressed_tile(&mut shell);
        let held = state.downcast_mut::<Held>();
        let deadline = start + consts::HOLD;
        held.snap_at(
            pointer(PointerPhase::Move, consts::PRESS.y - consts::THRESHOLD),
            bounds,
            None,
            deadline,
            &mut shell,
        );
        assert_eq!(
            held.window.position().map(|p| p.offset),
            Some(consts::THRESHOLD)
        );
        assert!(matches!(
            messages.as_slice(),
            [Published::Host(UiEvent::Scroll {
                phase: ScrollPhase::Cancel { key: 0 },
                ..
            })]
        ));
    }

    #[kithara::test]
    fn snap_uses_the_first_interval_after_down_for_inertia() {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        let (mut state, bounds, start) = pressed_tile(&mut shell);
        let held = state.downcast_mut::<Held>();
        let first = start + consts::SAMPLE;
        held.frame(first, true, &mut shell);
        held.snap(
            pointer(PointerPhase::Move, consts::PRESS.y - consts::STEP),
            bounds,
            None,
            &mut shell,
        );
        held.snap(
            pointer(PointerPhase::Up, consts::PRESS.y - consts::STEP),
            bounds,
            None,
            &mut shell,
        );
        held.frame(first + consts::COAST, true, &mut shell);
        assert_eq!(held.window.position().map(|p| p.key), Some(2));
    }

    fn racked() -> Skin {
        let mut skin = builtin::skin().clone();
        skin.scroll.style = ScrollStyle::Rack;
        skin
    }

    fn space(height: f32) -> Element<'static, Published> {
        Space::new()
            .width(Length::Fixed(consts::WIDTH))
            .height(Length::Fixed(height))
            .into()
    }

    fn stacked<'a>(plain: &'a Skin, rack: &'a Skin, content: f32) -> Element<'a, Published> {
        Viewport::new(
            Viewport::new(
                space(content),
                Length::Fixed(consts::WIDTH),
                Length::Fixed(consts::RACK),
                rack,
            )
            .into(),
            Length::Fixed(consts::WIDTH),
            Length::Fixed(consts::OUTER),
            plain,
        )
        .into()
    }

    fn child_y(layout: Layout<'_>) -> f32 {
        layout
            .children()
            .next()
            .expect("the viewport lays out its child")
            .bounds()
            .y
    }

    fn nested_offsets(node: &Node) -> (f32, f32) {
        let outer = Layout::new(node);
        let rack = outer
            .children()
            .next()
            .expect("the outer window holds the rack");
        (-child_y(outer), rack.bounds().y - child_y(rack))
    }

    fn offset(node: &Node) -> f32 {
        -child_y(Layout::new(node))
    }

    #[kithara::test]
    fn a_nested_rack_takes_the_wheel_before_the_outer_window() {
        let rack = racked();
        let mut rig = Rig::mount(
            stacked(builtin::skin(), &rack, consts::CONTENT),
            Size::new(consts::WIDTH, consts::OUTER),
        );

        rig.wheel_at(consts::WHEEL, -1.0);

        assert_eq!(nested_offsets(&rig.node), (0.0, consts::STEP));
    }

    #[kithara::test]
    fn a_nested_rack_keeps_the_wheel_at_its_limit() {
        let rack = racked();
        let mut rig = Rig::mount(
            stacked(builtin::skin(), &rack, consts::END),
            Size::new(consts::WIDTH, consts::OUTER),
        );

        rig.wheel_at(consts::WHEEL, -1.0);
        rig.wheel_at(consts::WHEEL, -1.0);

        assert_eq!(nested_offsets(&rig.node), (0.0, consts::STEP));
    }

    #[kithara::test]
    fn wheel_over_a_nested_rack_rail_moves_the_rack() {
        let rack = racked();
        let mut rig = Rig::mount(
            stacked(builtin::skin(), &rack, consts::CONTENT),
            Size::new(consts::WIDTH, consts::OUTER),
        );

        rig.wheel_at(Point::new(consts::RAIL, consts::WHEEL.y), -1.0);

        assert_eq!(nested_offsets(&rig.node), (0.0, consts::STEP));
    }

    #[kithara::test]
    fn a_control_that_takes_the_wheel_keeps_it_from_the_rack() {
        let rack = racked();
        let mut rig = Rig::mount(
            Viewport::new(
                Element::new(TakesWheel),
                Length::Fixed(consts::WIDTH),
                Length::Fixed(consts::RACK),
                &rack,
            )
            .into(),
            Size::new(consts::WIDTH, consts::RACK),
        );

        rig.wheel_at(consts::WHEEL, -1.0);

        assert_eq!(offset(&rig.node), 0.0);
    }
}
