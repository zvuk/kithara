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
use kithara_platform::time::Duration;

use super::host::{Zone, press_engines};
use crate::{
    engine::{Engine, component::RetainedComponent},
    hosts::{
        drag::{Carried, DragSession},
        event::press_events,
        window::DragGhost,
    },
    iced::{
        immediate::{
            Admission, Release, Retired, cancel_captures, captured, reconcile_captures,
            viewport_window,
        },
        layer::draw_host_layer,
        table::carried,
    },
    interact::{
        Input, LeadPointer, PointerButton, PointerInput, PointerPhase, PressKind,
        iced as iced_interact,
    },
    render::{Published, Skin, UiEvent},
    shaping::TextContext,
};

pub(super) struct DragRoot<'a> {
    elapsed: Duration,
    child: Element<'a, Published>,
    skin: &'a Skin,
}

pub(super) fn drag_root<'a>(
    child: Element<'a, Published>,
    skin: &'a Skin,
) -> Element<'a, Published> {
    timed_root(child, skin, Duration::ZERO)
}

pub(super) fn timed_root<'a>(
    child: Element<'a, Published>,
    skin: &'a Skin,
    elapsed: Duration,
) -> Element<'a, Published> {
    Element::new(DragRoot {
        elapsed,
        child,
        skin,
    })
}

pub(in crate::iced) fn engines(tree: &mut Tree) -> Vec<&mut Engine> {
    let mut list = Vec::new();
    press_engines(tree, &mut list);
    list
}

fn slot_keys(tree: &Tree, out: &mut Vec<(String, u64)>) {
    if let Some(binding) = viewport_window(tree).and_then(|window| window.binding()) {
        for path in binding.slots.keys() {
            if let Some(key) = binding.slot_key(path) {
                out.push((path.clone(), key));
            }
        }
    }
    for child in &tree.children {
        slot_keys(child, out);
    }
}

fn next(engines: &[&mut Engine]) -> Option<(Duration, String, usize)> {
    engines
        .iter()
        .enumerate()
        .filter_map(|(i, e)| {
            let (at, path) = e.deadline()?;
            Some((at, path.to_owned(), i))
        })
        .min()
}

fn drain(engine: &mut Engine, shell: &mut Shell<'_, Published>) {
    for (key, event) in engine.take_presses() {
        if matches!(
            event.kind,
            PressKind::Down | PressKind::Up | PressKind::Cancel
        ) {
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
    batch_cursor: Option<(Cursor, Cursor)>,
    bubbling: bool,
    pub(super) session: DragSession,
    ghost: DragGhost,
    hovered: Option<String>,
    lead: LeadPointer,
    origin: Point,
    pending: Vec<Published>,
    modifiers: Modifiers,
    text: RefCell<Option<TextContext>>,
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
    ) -> Option<(Cursor, Option<Event>)> {
        match event {
            Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                self.modifiers = *modifiers;
            }
            Event::Window(iced::window::Event::Unfocused) => {
                self.modifiers = Modifiers::default();
                self.session = DragSession::default();
            }
            _ => {}
        }
        let at = self.resolve_cursor(event, cursor);
        let Some(Input::Pointer(pointer)) = iced_interact::input(event) else {
            return Some((at, None));
        };
        if matches!(pointer.button, Some(PointerButton::Other(_)))
            && matches!(
                pointer.phase,
                PointerPhase::Down | PointerPhase::Up | PointerPhase::DoubleClick
            )
        {
            return None;
        }
        let before = (pointer.phase == PointerPhase::Down).then_some(Event::Keyboard(
            keyboard::Event::ModifiersChanged(self.modifiers),
        ));
        let allowed = if independent && pointer.phase == PointerPhase::Down {
            true
        } else {
            self.lead.routes(pointer) || independent
        };
        allowed.then_some((at, before))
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

    fn flush(&mut self, shell: &mut Shell<'_, Published>) {
        for message in self.pending.drain(..) {
            shell.publish(message);
        }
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

    fn resolve_cursor(&mut self, event: &Event, cursor: Cursor) -> Cursor {
        let at = match event {
            Event::Mouse(mouse::Event::CursorMoved { position }) => Cursor::Available(*position),
            Event::Mouse(mouse::Event::CursorLeft) => Cursor::Unavailable,
            Event::Touch(_) => {
                let Some(Input::Pointer(p)) = iced_interact::input(event) else {
                    return Cursor::Unavailable;
                };
                return p
                    .at
                    .map_or(Cursor::Unavailable, |p| Cursor::Available(p.into()));
            }
            Event::Window(WindowEvent::RedrawRequested(_) | WindowEvent::Unfocused) => {
                self.batch_cursor = None;
                return cursor;
            }
            _ => {
                self.batch_cursor = self.batch_cursor.filter(|(base, _)| *base == cursor);
                return self.batch_cursor.map_or(cursor, |(_, at)| at);
            }
        };
        self.batch_cursor = Some((cursor, at));
        at
    }

    fn timers<'a, 'b>(
        &self,
        event: &'a Event,
        shell: &'a mut Shell<'b, Published>,
        after: bool,
    ) -> Timers<'a, 'b> {
        Timers {
            event,
            shell,
            after,
            now: self.now,
            last: self.last,
        }
    }
}

struct Timers<'a, 'b> {
    now: Duration,
    last: Option<Instant>,
    event: &'a Event,
    shell: &'a mut Shell<'b, Published>,
    after: bool,
}

impl Timers<'_, '_> {
    fn due(&self, at: Duration) -> bool {
        let redraw = matches!(
            self.event,
            Event::Window(iced::window::Event::RedrawRequested(_))
        );
        at < self.now || (at == self.now && self.after && redraw)
    }

    fn operate(&mut self, mut operate: impl FnMut(&mut dyn Operation)) {
        let mut fire = None;
        loop {
            let mut pass = OverlayTimers {
                now: self.now,
                event: self.event,
                shell: self.shell,
                after: self.after,
                fire,
                index: 0,
                next: None,
            };
            operate(&mut pass);
            let Some((at, key, index)) = pass.next else {
                break;
            };
            if !self.due(at) {
                self.schedule(at);
                break;
            }
            fire = Some((index, key));
        }
    }

    fn run(&mut self, list: &mut [&mut Engine]) {
        for engine in list.iter_mut() {
            prepare(engine, self.now, self.after, self.event, self.shell);
        }
        while let Some((at, key, i)) = next(list) {
            if !self.due(at) {
                self.schedule(at);
                break;
            }
            list[i].fire_press(&key);
            drain(list[i], self.shell);
        }
    }

    fn schedule(&mut self, at: Duration) {
        if self.after
            && let Some(wake) = self
                .last
                .unwrap_or_else(Instant::now)
                .checked_add(at.saturating_sub(self.now))
        {
            self.shell.request_redraw_at(RedrawRequest::At(wake));
        }
    }
}

fn prepare(
    engine: &mut Engine,
    now: Duration,
    after: bool,
    event: &Event,
    shell: &mut Shell<'_, Published>,
) {
    engine.set_press_time(now);
    if after && matches!(event, Event::Window(iced::window::Event::Unfocused)) {
        engine.retire_presses();
    }
    drain(engine, shell);
}

struct OverlayTimers<'a, 'b> {
    now: Duration,
    event: &'a Event,
    shell: &'a mut Shell<'b, Published>,
    after: bool,
    fire: Option<(usize, String)>,
    index: usize,
    next: Option<(Duration, String, usize)>,
}

impl Operation for OverlayTimers<'_, '_> {
    fn custom(&mut self, _: Option<&widget::Id>, _: Rectangle, state: &mut dyn Any) {
        let Some(engine) = state.downcast_mut::<Engine>() else {
            return;
        };
        let index = self.index;
        self.index += 1;
        match &self.fire {
            None => prepare(engine, self.now, self.after, self.event, self.shell),
            Some((target, key)) if *target == index => {
                engine.fire_press(key);
                drain(engine, self.shell);
            }
            _ => {}
        }
        if let Some((at, path)) = engine.deadline() {
            let candidate = (at, path.to_owned(), index);
            if self.next.as_ref().is_none_or(|best| candidate < *best) {
                self.next = Some(candidate);
            }
        }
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
        self.root.advance_clock(event, true);
        let overlay = RefCell::new(self.overlay.as_overlay_mut());
        let operate = |operation: &mut dyn Operation| {
            overlay.borrow_mut().operate(layout, renderer, operation);
        };
        self.root.timers(event, shell, false).operate(&operate);
        let Some((cursor, before)) = self.root.dispatch(event, cursor, false) else {
            self.root.timers(event, shell, true).operate(&operate);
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
        self.root.timers(event, shell, true).operate(&operate);
        if !shell.is_event_captured() {
            if self.nested {
                self.root.bubbling = true;
            } else {
                self.root.forwarded += 1;
            }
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
        root.batch_cursor = None;
        root.ghost = DragGhost::new(root.session.label(), self.skin);
        let child = &mut tree.children[0];
        let mut slots = Vec::new();
        slot_keys(child, &mut slots);
        let mut old: Vec<(String, Option<u64>, Box<crate::engine::component::Timed>)> = Vec::new();
        for engine in engines(child) {
            engine.set_press_time(root.now);
            for component in &mut engine.components {
                if let RetainedComponent::Activation(c) = component
                    && let Some(timed) = c.timed.take()
                {
                    let path = component.path();
                    let slot = slots.iter().find(|(p, _)| p == path).map(|(_, key)| *key);
                    old.push((path.to_owned(), slot, timed));
                }
            }
        }
        root.retire(reconcile_captures(child, &self.child));
        if self.elapsed > root.now {
            let step = self.elapsed.saturating_sub(root.now);
            root.now = self.elapsed;
            root.last = root.last.and_then(|last| last.checked_add(step));
        }
        if !old.is_empty() {
            slots.clear();
            slot_keys(child, &mut slots);
            for engine in engines(child) {
                for component in &mut engine.components {
                    let slot = slots
                        .iter()
                        .find(|(p, _)| p == component.path())
                        .map(|(_, key)| *key);
                    let Some(index) = old.iter().position(|(key, old_slot, t)| {
                        *old_slot == slot
                            && key == component.path()
                            && component.timed().is_some_and(|new| new.policy == t.policy)
                    }) else {
                        continue;
                    };
                    if let RetainedComponent::Activation(c) = component {
                        c.timed = Some(old.swap_remove(index).2);
                    }
                }
            }
            for (key, _, mut timed) in old {
                timed.now = root.now;
                timed.retire();
                for event in timed.events {
                    root.lead.admits(PointerInput {
                        id: event.contact,
                        ..PointerInput::cancel_every()
                    });
                    press_events(key.clone(), event, |e| root.pending.push(e));
                }
            }
        }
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
            root.session = DragSession::default();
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
        let overlay = self.child.as_widget_mut().overlay(
            &mut children[0],
            layout,
            renderer,
            viewport,
            translation,
        )?;
        Some(overlay::Element::new(Box::new(DragOverlay {
            overlay,
            root: state.downcast_mut::<Root>(),
            nested: false,
        })))
    }

    fn state(&self) -> State {
        State::new(Root {
            now: self.elapsed,
            last: None,
            forwarded: 0,
            batch_cursor: None,
            bubbling: false,
            session: DragSession::default(),
            ghost: DragGhost::new(None, self.skin),
            hovered: None,
            lead: LeadPointer::default(),
            origin: Point::ORIGIN,
            pending: Vec::new(),
            modifiers: Modifiers::default(),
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
        root.timers(event, shell, false)
            .run(&mut engines(&mut children[0]));
        let (independent, preserve_focus) = if let Some(Input::Pointer(pointer)) =
            iced_interact::input(event)
            && (matches!(event, Event::Touch(_)) || pointer.presses_primary())
        {
            let mut admission = Admission {
                shell,
                pointer,
                claimed: false,
                preserve_focus: None,
            };
            child.operate(&mut children[0], layout, renderer, &mut admission);
            if admission.shell.is_event_captured() {
                return;
            }
            (
                matches!(event, Event::Touch(_)) && admission.claimed,
                admission.preserve_focus,
            )
        } else {
            (false, None)
        };
        let Some((cursor, before)) = root.dispatch(event, cursor, independent) else {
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
        root.timers(event, shell, true)
            .run(&mut engines(child.borrow_mut().1));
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

#[cfg(test)]
#[path = "tests/drag.rs"]
mod tests;
