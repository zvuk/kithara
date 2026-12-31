use std::{any::Any, cell::RefCell};

use iced::{
    Element, Event, Length, Point, Rectangle, Renderer, Size, Theme, Vector,
    advanced::{
        Clipboard, Renderer as _, Shell, Widget as IcedWidget,
        clipboard::Null,
        layout::{self, Layout},
        mouse::{self, Cursor},
        overlay, renderer,
        widget::{
            self, Operation, Tree,
            operation::focusable,
            tree::{State, Tag},
        },
    },
    keyboard::{self, Modifiers},
    time::Instant,
    window::{Event as WindowEvent, RedrawRequest},
};
use kithara_platform::{sync::Arc, time::Duration};

use super::{
    geometry::{Pick, Probe},
    host::{Zone, blur_skipped},
};
use crate::{
    engine::Engine,
    hosts::{
        drag::{Carried, DragSession},
        event::press_events,
        window::DragGhost,
    },
    iced::{
        immediate::{
            Admission, Pressed, Release, Retired, cancel_captures, captured, reconcile_captures,
        },
        layer::draw_host_layer,
        table::carried,
    },
    interact::{
        Input, LeadPointer, MOUSE, PointerButton, PointerInput, PointerPhase, PressEvent,
        PressKind::{Cancel, Down, Up},
        iced as iced_interact,
    },
    render::{Published, Skin, UiEvent},
    shaping::TextContext,
    view::Routes,
};

pub(super) struct DragRoot<'a> {
    routes: Arc<Routes>,
    elapsed: Duration,
    child: Element<'a, Published>,
    skin: &'a Skin,
}

#[cfg(test)]
pub(super) fn drag_root<'a>(
    child: Element<'a, Published>,
    skin: &'a Skin,
) -> Element<'a, Published> {
    timed_root(child, skin, Duration::ZERO, Arc::default())
}

pub(super) fn timed_root<'a>(
    child: Element<'a, Published>,
    skin: &'a Skin,
    elapsed: Duration,
    routes: Arc<Routes>,
) -> Element<'a, Published> {
    Element::new(DragRoot {
        routes,
        elapsed,
        child,
        skin,
    })
}

pub(crate) fn publish(mut events: Vec<(String, PressEvent)>, shell: &mut Shell<'_, Published>) {
    events.sort_by(|(a, x), (b, y)| (x.at, a).cmp(&(y.at, b)));
    for (key, event) in events {
        if matches!(event.kind, Down | Up | Cancel) {
            shell.request_redraw();
        }
        press_events(key, event, |e| shell.publish(e));
    }
}

pub(super) struct Root {
    now: Duration,
    last: Option<Instant>,
    /// Iced forwards uncaptured events after the overlay batch.
    forwarded: usize,
    bubbling: bool,
    pub(super) session: DragSession,
    ghost: DragGhost,
    hovered: Option<String>,
    lead: LeadPointer,
    origin: Point,
    routes: Arc<Routes>,
    pending: Vec<Published>,
    modifiers: Modifiers,
    mouse: Option<Point>,
    overlay_mouse: Option<Point>,
    text: RefCell<Option<TextContext>>,
}

fn document_pointer(event: &Event) -> Option<PointerInput> {
    if let Some(Input::Pointer(pointer)) = iced_interact::input(event) {
        return Some(pointer);
    }
    let (button, phase) = match event {
        Event::Mouse(mouse::Event::ButtonPressed(button)) => (button, PointerPhase::Down),
        Event::Mouse(mouse::Event::ButtonReleased(button)) => (button, PointerPhase::Up),
        _ => return None,
    };
    let button = match button {
        mouse::Button::Middle => PointerButton::Auxiliary,
        mouse::Button::Back => PointerButton::Back,
        mouse::Button::Forward => PointerButton::Forward,
        _ => return None,
    };
    Some(PointerInput::new(MOUSE, Some(button), phase, None, 1))
}

impl Root {
    fn advance_clock(&mut self, event: &Event, overlay: bool) {
        if overlay && std::mem::take(&mut self.bubbling) {
            return;
        }
        if !overlay && self.forwarded > 0 {
            self.forwarded -= 1;
            return;
        }
        let at = match event {
            Event::Window(iced::window::Event::RedrawRequested(at)) => *at,
            _ => Instant::now(),
        };
        if let Some(last) = self.last {
            self.now = self.now.saturating_add(at.saturating_duration_since(last));
        }
        self.last = Some(self.last.map_or(at, |last| last.max(at)));
    }

    fn dispatch(
        &mut self,
        event: &Event,
        cursor: Cursor,
        independent: bool,
        shell: &mut Shell<'_, Published>,
    ) -> Option<(Cursor, Option<Event>)> {
        match event {
            Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                self.modifiers = *modifiers;
            }
            Event::Window(iced::window::Event::Unfocused) => {
                self.modifiers = Modifiers::default();
            }
            _ => {}
        }
        let Some(pointer) = document_pointer(event) else {
            return Some((cursor, None));
        };
        let at = if matches!(event, Event::Touch(_)) {
            pointer
                .at
                .map_or(Cursor::Unavailable, |p| Cursor::Available(p.into()))
        } else {
            cursor
        };
        let before = (pointer.phase == PointerPhase::Down).then_some(Event::Keyboard(
            keyboard::Event::ModifiersChanged(self.modifiers),
        ));
        let allowed = if independent && pointer.phase == PointerPhase::Down {
            true
        } else {
            self.lead.routes(pointer) || independent
        };
        if allowed && !independent && pointer.phase == PointerPhase::Cancel && self.session.cancel()
        {
            self.ghost.carry(None);
            shell.invalidate_layout();
            shell.request_redraw();
        }
        allowed.then_some((at, before))
    }

    fn flush(&mut self, shell: &mut Shell<'_, Published>) {
        for message in self.pending.drain(..) {
            shell.publish(message);
        }
    }

    /// Iced sends a batch to overlays first. Each pass tracks the last move
    /// before each button event.
    fn event_cursor(last: &mut Option<Point>, event: &Event, cursor: Cursor) -> Cursor {
        match (event, cursor) {
            (Event::Mouse(mouse::Event::CursorMoved { position }), Cursor::Available(_)) => {
                *last = Some(*position);
                return Cursor::Available(*position);
            }
            (
                Event::Mouse(mouse::Event::ButtonPressed(_) | mouse::Event::ButtonReleased(_)),
                Cursor::Available(_),
            ) => {
                return last.map_or(cursor, Cursor::Available);
            }
            (Event::Mouse(mouse::Event::CursorLeft | mouse::Event::CursorEntered), _)
            | (
                Event::Window(iced::window::Event::Unfocused | iced::window::Event::Resized(_)),
                _,
            )
            | (_, Cursor::Unavailable | Cursor::Levitating(_)) => *last = None,
            _ => {}
        }
        cursor
    }

    fn follow(
        &mut self,
        event: &Event,
        shell: &mut Shell<'_, Published>,
        update: impl FnOnce(&mut Shell<'_, Published>),
        mut operate: impl FnMut(&mut dyn Operation),
    ) {
        let mut published = Vec::new();
        let mut local = Shell::new(&mut published);
        update(&mut local);
        super::host::absorb_shell(shell, &local);
        if local.is_event_captured()
            && matches!(event, Event::Keyboard(keyboard::Event::KeyPressed { .. }))
        {
            let mut release = Release::default();
            operate(&mut release);
            self.retire(release.0);
        }
        let mut followed = false;
        for event in published {
            if matches!(&event, Published::Host(UiEvent::Window(command)) if command.takes_pointer())
            {
                self.lead.admits(PointerInput::cancel_every());
            }
            if let Published::Host(UiEvent::Press { event: p, .. }) = &event
                && p.kind == Cancel
            {
                let up = PointerInput::new(p.contact, Some(p.button), PointerPhase::Up, None, 1);
                self.lead.routes(up);
            }
            if !matches!(event, Published::Carry { .. }) {
                shell.publish(event);
                continue;
            }
            followed = true;
            let dropped = self.session.follow(&event, |table, index| {
                let mut lookup = Lookup {
                    table,
                    index,
                    found: None,
                };
                operate(&mut lookup);
                lookup.found
            });
            if let Some(dropped) = dropped {
                shell.publish(dropped);
            }
        }
        if !followed {
            return;
        }
        self.ghost.carry(self.session.label());
        shell.request_redraw();
    }

    fn retire(&mut self, retired: Retired) {
        for (id, action) in retired {
            self.lead.admits(PointerInput {
                id,
                ..PointerInput::cancel_every()
            });
            self.pending.extend(action);
        }
    }

    fn timers(
        &self,
        event: &Event,
        shell: &mut Shell<'_, Published>,
        after: bool,
        operate: impl FnOnce(&mut dyn Operation),
    ) {
        let mut timers = Timers {
            now: self.now,
            inclusive: after && matches!(event, Event::Window(WindowEvent::RedrawRequested(_))),
            blur: after && matches!(event, Event::Window(WindowEvent::Unfocused)),
            ..Timers::default()
        };
        operate(&mut timers);
        publish(timers.events, shell);
        if after && let Some(at) = timers.next {
            let base = self.last.unwrap_or_else(Instant::now);
            if let Some(wake) = base.checked_add(at.saturating_sub(self.now)) {
                shell.request_redraw_at(RedrawRequest::At(wake));
            }
        }
    }
}

#[derive(Default)]
struct Timers {
    now: Duration,
    inclusive: bool,
    blur: bool,
    next: Option<Duration>,
    events: Vec<(String, PressEvent)>,
}

impl Operation for Timers {
    fn custom(&mut self, _: Option<&widget::Id>, _: Rectangle, state: &mut dyn Any) {
        let Some(engine) = state.downcast_mut::<Engine>() else {
            return;
        };
        engine.set_press_time(self.now);
        if self.blur {
            engine.retire_presses();
        }
        while let Some((at, path)) = engine.deadline() {
            if at > self.now || (at == self.now && !self.inclusive) {
                self.next = Some(self.next.map_or(at, |old| old.min(at)));
                break;
            }
            let key = path.to_owned();
            engine.fire_press(&key);
        }
        self.events.extend(engine.take_presses());
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
}

struct DragOverlay<'a> {
    nested: bool,
    overlay: overlay::Element<'a, Published, Theme, Renderer>,
    root: &'a mut Root,
}

impl overlay::Overlay<Published, Theme, Renderer> for DragOverlay<'_> {
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> layout::Node {
        let overlay = self.overlay.as_overlay_mut();
        let node = overlay.layout(renderer, bounds);
        let mut release = Release::default();
        overlay.operate(Layout::new(&node), renderer, &mut release);
        self.root.retire(release.0);
        node
    }

    fn overlay<'b>(
        &'b mut self,
        layout: Layout<'b>,
        renderer: &Renderer,
    ) -> Option<overlay::Element<'b, Published, Theme, Renderer>> {
        let overlay = self.overlay.as_overlay_mut().overlay(layout, renderer)?;
        Some(overlay::Element::new(Box::new(DragOverlay {
            overlay,
            root: &mut *self.root,
            nested: true,
        })))
    }

    fn update(
        &mut self,
        event: &Event,
        layout: Layout<'_>,
        cursor: Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
    ) {
        self.root.flush(shell);
        let cursor = Root::event_cursor(&mut self.root.overlay_mouse, event, cursor);
        self.root.advance_clock(event, true);
        let overlay = RefCell::new(self.overlay.as_overlay_mut());
        let operate = |operation: &mut dyn Operation| {
            overlay.borrow_mut().operate(layout, renderer, operation);
        };
        self.root.timers(event, shell, false, operate);
        let Some((cursor, before)) = self.root.dispatch(event, cursor, false, shell) else {
            self.root.timers(event, shell, true, operate);
            shell.capture_event();
            return;
        };
        self.root.follow(
            event,
            shell,
            |local| {
                for event in before.iter().chain([event]) {
                    overlay
                        .borrow_mut()
                        .update(event, layout, cursor, renderer, clipboard, local);
                }
            },
            operate,
        );
        self.root.timers(event, shell, true, operate);
        if !shell.is_event_captured() {
            if self.nested {
                self.root.bubbling = true;
            } else {
                self.root.forwarded += 1;
            }
        } else if matches!(event, Event::Mouse(_)) {
            self.root.mouse = None;
        }
    }

    delegate::delegate! {
        to self.overlay.as_overlay_mut() {
            fn operate(
                &mut self,
                layout: Layout<'_>,
                renderer: &Renderer,
                operation: &mut dyn Operation,
            );
        }
        to self.overlay.as_overlay() {
            fn draw(
                &self,
                renderer: &mut Renderer,
                theme: &Theme,
                style: &renderer::Style,
                layout: Layout<'_>,
                cursor: Cursor,
            );
            fn mouse_interaction(
                &self,
                layout: Layout<'_>,
                cursor: Cursor,
                renderer: &Renderer,
            ) -> mouse::Interaction;
            fn index(&self) -> f32;
        }
    }
}

struct Lookup<'p> {
    table: &'p str,
    index: usize,
    found: Option<Carried>,
}

impl Operation for Lookup<'_> {
    fn custom(&mut self, _id: Option<&widget::Id>, _bounds: Rectangle, state: &mut dyn Any) {
        if self.found.is_none() {
            self.found = carried(state, self.table, self.index);
        }
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        if self.found.is_none() {
            operate(self);
        }
    }
}

struct Hover<'p> {
    zone: Option<&'p str>,
}

impl Operation for Hover<'_> {
    fn custom(&mut self, _id: Option<&widget::Id>, _bounds: Rectangle, state: &mut dyn Any) {
        if let Some(zone) = state.downcast_mut::<Zone>() {
            zone.hover(self.zone);
        }
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
}

impl IcedWidget<Published, Theme, Renderer> for DragRoot<'_> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.child)]
    }

    fn diff(&self, tree: &mut Tree) {
        let root = tree.state.downcast_mut::<Root>();
        root.ghost = DragGhost::new(root.session.label(), self.skin);
        if self.elapsed > root.now {
            let step = self.elapsed.saturating_sub(root.now);
            root.now = self.elapsed;
            root.last = root.last.and_then(|last| last.checked_add(step));
        }
        let replaced = !Arc::ptr_eq(&root.routes, &self.routes);
        let mut due = Vec::new();
        let child = &mut tree.children[0];
        let retired = reconcile_captures(child, &self.child, root.now, replaced, &mut due);
        publish(due, &mut Shell::new(&mut root.pending));
        if replaced {
            root.pending.retain_mut(|e| root.routes.bind_expired(e));
            root.routes = Arc::clone(&self.routes);
        }
        root.retire(retired);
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
        self.child.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
        let root = tree.state.downcast_ref::<Root>();
        if root.session.label().is_some() {
            let mut text = root.text.borrow_mut();
            let text = text.get_or_insert_with(|| self.skin.text_resources.as_ref().into());
            let layer = root.ghost.layer(
                cursor.position().map(Into::into),
                layout.bounds().into(),
                text,
            );
            renderer.with_layer(layout.bounds(), |renderer| {
                draw_host_layer(renderer, &layer, self.skin.text_resources.as_ref());
            });
        }
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let Tree {
            state, children, ..
        } = tree;
        let child = self.child.as_widget_mut();
        let node = child.layout(&mut children[0], renderer, limits);
        let root = state.downcast_mut::<Root>();
        let mut release = Release::default();
        super::measure::retired(&mut children[0], &mut release.0);
        let opened = super::measure::opened(&mut children[0]);
        if opened {
            cancel_captures(&mut children[0], &mut release.0);
        } else if captured(&children[0]) {
            let layout = Layout::with_offset(root.origin - node.bounds().position(), &node);
            child.operate(&mut children[0], layout, renderer, &mut release);
        }
        root.retire(release.0);
        if opened {
            root.session.cancel();
            root.ghost.carry(None);
            root.lead.admits(PointerInput::cancel_every());
            super::host::blur_tree(&mut children[0]);
            self.child.as_widget_mut().update(
                &mut children[0],
                &Event::Window(iced::window::Event::Unfocused),
                Layout::new(&node),
                Cursor::Unavailable,
                renderer,
                &mut Null,
                &mut Shell::new(&mut root.pending),
                &node.bounds(),
            );
        }
        if root.session.hovered() != root.hovered.as_deref() {
            root.hovered = root.session.hovered().map(str::to_owned);
            let mut hover = Hover {
                zone: root.hovered.as_deref(),
            };
            self.child.as_widget_mut().operate(
                &mut children[0],
                Layout::new(&node),
                renderer,
                &mut hover,
            );
        }
        node
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.child.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.child
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Published, Theme, Renderer>> {
        let Tree {
            state, children, ..
        } = tree;
        let root = state.downcast_mut::<Root>();
        let Some(overlay) = self.child.as_widget_mut().overlay(
            &mut children[0],
            layout,
            renderer,
            viewport,
            translation,
        ) else {
            root.overlay_mouse = None;
            return None;
        };
        root.overlay_mouse = root.overlay_mouse.or(root.mouse);
        Some(overlay::Element::new(Box::new(DragOverlay {
            overlay,
            root,
            nested: false,
        })))
    }

    fn state(&self) -> State {
        State::new(Root {
            now: self.elapsed,
            last: None,
            forwarded: 0,
            bubbling: false,
            session: DragSession::default(),
            ghost: DragGhost::new(None, self.skin),
            hovered: None,
            lead: LeadPointer::default(),
            origin: Point::ORIGIN,
            routes: Arc::clone(&self.routes),
            pending: Vec::new(),
            modifiers: Modifiers::default(),
            mouse: None,
            overlay_mouse: None,
            text: RefCell::new(None),
        })
    }

    fn tag(&self) -> Tag {
        Tag::of::<Root>()
    }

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
        let Tree {
            state, children, ..
        } = tree;
        let root = state.downcast_mut::<Root>();
        let child = self.child.as_widget_mut();
        let origin = layout.position();
        if std::mem::replace(&mut root.origin, origin) != origin && captured(&children[0]) {
            let mut release = Release::default();
            child.operate(&mut children[0], layout, renderer, &mut release);
            root.retire(release.0);
        }
        root.flush(shell);
        root.advance_clock(event, false);
        root.timers(event, shell, false, |op| {
            child.operate(&mut children[0], layout, renderer, op);
        });
        let cursor = Root::event_cursor(&mut root.mouse, event, cursor);
        let mut walk = Walk {
            child: &mut *child,
            children: &mut children[..],
            layout,
            renderer,
            viewport,
        };
        let (independent, preserve_focus) = match admit(root, &mut walk, event, cursor, shell) {
            Routed::Consumed => return,
            Routed::Open {
                independent,
                preserve_focus,
            } => (independent, preserve_focus),
        };
        let Some((cursor, before)) = root.dispatch(event, cursor, independent, shell) else {
            shell.capture_event();
            return;
        };
        if let Some(Input::Pointer(pointer)) = iced_interact::input(event)
            && pointer.presses_primary()
            && preserve_focus.is_none()
        {
            let mut blur = focusable::unfocus();
            child.operate(&mut children[0], layout, renderer, &mut blur);
        }
        if root.session.label().is_some()
            && matches!(event, Event::Mouse(mouse::Event::CursorMoved { .. }))
        {
            shell.request_redraw();
        }
        let child = RefCell::new((&mut self.child, &mut children[0]));
        root.follow(
            event,
            shell,
            |local| {
                let (child, tree) = &mut *child.borrow_mut();
                for event in before.iter().chain([event]) {
                    child.as_widget_mut().update(
                        tree, event, layout, cursor, renderer, clipboard, local, viewport,
                    );
                }
            },
            |operation| {
                let (child, tree) = &mut *child.borrow_mut();
                child
                    .as_widget_mut()
                    .operate(tree, layout, renderer, operation);
            },
        );
        root.timers(event, shell, true, |op| {
            let (child, tree) = &mut *child.borrow_mut();
            child.as_widget_mut().operate(tree, layout, renderer, op);
        });
        if matches!(event, Event::Window(iced::window::Event::Unfocused)) {
            let mut lost = Vec::new();
            let (_, tree) = &mut *child.borrow_mut();
            cancel_captures(tree, &mut lost);
            root.retire(lost);
            root.flush(shell);
        } else if let Some(id) = preserve_focus {
            let (child, tree) = &mut *child.borrow_mut();
            child
                .as_widget_mut()
                .operate(tree, layout, renderer, &mut focusable::focus::<()>(id));
        }
    }

    delegate::delegate! {
        to self.child.as_widget() {
            fn size(&self) -> Size<Length>;
            fn size_hint(&self) -> Size<Length>;
        }
    }
}

/// What the document pre-pass did with one event.
enum Routed {
    /// The pre-pass took the event, so the document must not hear it.
    Consumed,
    /// The event goes on, on its own or through the lead.
    Open {
        independent: bool,
        preserve_focus: Option<widget::Id>,
    },
}

impl Routed {
    /// The event goes on through the lead, which is what every other event does.
    fn open() -> Self {
        Self::Open {
            independent: false,
            preserve_focus: None,
        }
    }
}

/// The traversal one pre-pass walks.
struct Walk<'a, 'widget> {
    child: &'a mut (dyn IcedWidget<Published, Theme, Renderer> + 'widget),
    children: &'a mut [Tree],
    layout: Layout<'a>,
    renderer: &'a Renderer,
    viewport: &'a Rectangle,
}

/// Offers the pointer to every window before the document routes it.
fn admit(
    root: &mut Root,
    walk: &mut Walk<'_, '_>,
    event: &Event,
    cursor: Cursor,
    shell: &mut Shell<'_, Published>,
) -> Routed {
    let Some(Input::Pointer(pointer)) = iced_interact::input_at(event, cursor) else {
        return Routed::open();
    };
    if pointer.is_other_button()
        || !matches!(
            pointer.phase,
            PointerPhase::Down | PointerPhase::Move | PointerPhase::Up | PointerPhase::Cancel
        )
    {
        return Routed::open();
    }
    let mut admission = Admission {
        shell,
        pointer,
        claimed: false,
        preserve_focus: None,
        target: None,
        contact: false,
        started: false,
        holder: None,
    };
    walk.child.operate(
        &mut walk.children[0],
        walk.layout,
        walk.renderer,
        &mut admission,
    );
    if admission.contact {
        if matches!(pointer.phase, PointerPhase::Up | PointerPhase::Cancel) {
            root.lead.routes(pointer);
        }
        return Routed::Consumed;
    }
    if pointer.presses_primary() && admission.holder == Some(pointer.id) {
        return Routed::Consumed;
    }
    pick_and_start(walk, pointer, &mut admission)
}

/// Picks the destination of a primary press and starts its contact.
fn pick_and_start(
    walk: &mut Walk<'_, '_>,
    pointer: PointerInput,
    admission: &mut Admission<'_, '_>,
) -> Routed {
    if pointer.presses_primary()
        && !admission.claimed
        && pointer
            .at
            .is_some_and(|at| walk.viewport.contains(at.into()))
    {
        let mut pick = Pick::new(Probe {
            pointer,
            clip: *walk.viewport,
        });
        walk.child
            .operate(&mut walk.children[0], walk.layout, walk.renderer, &mut pick);
        if let Some(target) = pick.target
            && target.viewport.is_some()
            && !target.vetoes()
        {
            admission.target = Some(target);
            walk.child
                .operate(&mut walk.children[0], walk.layout, walk.renderer, admission);
        }
    }
    if admission.started {
        return settle_started(walk, pointer, admission);
    }
    if admission.shell.is_event_captured() {
        return Routed::Consumed;
    }
    Routed::Open {
        independent: admission.claimed,
        preserve_focus: admission.preserve_focus.take(),
    }
}

/// Gives a started contact the focus it owns and ends the event.
fn settle_started(
    walk: &mut Walk<'_, '_>,
    pointer: PointerInput,
    admission: &mut Admission<'_, '_>,
) -> Routed {
    let at = pointer
        .at
        .map_or(Cursor::Unavailable, |point| Cursor::Available(point.into()));
    if admission.preserve_focus.is_none() {
        walk.child.operate(
            &mut walk.children[0],
            walk.layout,
            walk.renderer,
            &mut focusable::unfocus(),
        );
    }
    blur_skipped(&mut walk.children[0], admission.shell);
    if let Some(mut pressed) = Pressed::of(Some(Input::Pointer(pointer)), at) {
        walk.child.operate(
            &mut walk.children[0],
            walk.layout,
            walk.renderer,
            &mut pressed,
        );
    }
    if let Some(id) = admission.preserve_focus.take() {
        walk.child.operate(
            &mut walk.children[0],
            walk.layout,
            walk.renderer,
            &mut focusable::focus::<()>(id),
        );
    }
    admission.shell.request_redraw();
    Routed::Consumed
}

#[cfg(test)]
#[path = "tests/drag.rs"]
mod tests;
