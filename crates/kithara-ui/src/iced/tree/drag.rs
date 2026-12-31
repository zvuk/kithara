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
    window::Event::RedrawRequested,
};

use super::host::{Probe, Zone};
use crate::{
    hosts::{
        drag::{Carried, DragSession},
        window::DragGhost,
    },
    iced::{
        immediate::{Admission, Release, Retired, cancel_captures, captured, reconcile_captures},
        layer::draw_host_layer,
        table::carried,
    },
    interact::{Input, LeadPointer, PointerInput, PointerPhase, iced as iced_interact},
    render::{Published, Skin, UiEvent, presentation::Presentation},
    shaping::TextContext,
};

pub(super) struct DragRoot<'a> {
    pub(super) child: Element<'a, Published>,
    pub(super) skin: &'a Skin,
    pub(super) presentation: Option<Presentation>,
    pub(super) ticket: Option<std::rc::Rc<std::cell::Cell<bool>>>,
    pub(super) automatic: bool,
}

pub(super) fn drag_root<'a>(
    child: Element<'a, Published>,
    skin: &'a Skin,
) -> Element<'a, Published> {
    Element::new(DragRoot {
        child,
        skin,
        presentation: None,
        ticket: None,
        automatic: false,
    })
}

pub(super) struct Root {
    pub(super) session: DragSession,
    ghost: DragGhost,
    hovered: Option<String>,
    lead: LeadPointer,
    origin: Point,
    pending: Vec<Published>,
    deferred: Vec<(Event, Cursor)>,
    modifiers: Modifiers,
    mouse: Option<Point>,
    overlay_mouse: Option<Point>,
    text: RefCell<Option<TextContext>>,
}

impl Root {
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
        let Some(Input::Pointer(pointer)) = iced_interact::input(event) else {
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

    /// Iced sends the batch to overlays before base widgets. Each pass needs
    /// the last move before the press, independent of the batch's final cursor.
    fn event_cursor(last: &mut Option<Point>, event: &Event, cursor: Cursor) -> Cursor {
        match (event, cursor) {
            (Event::Mouse(mouse::Event::CursorMoved { position }), Cursor::Available(_)) => {
                *last = Some(*position);
                return Cursor::Available(*position);
            }
            (Event::Mouse(mouse::Event::ButtonPressed(_)), Cursor::Available(_)) => {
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

    fn moved(&mut self, origin: Point, child: &Tree) -> bool {
        std::mem::replace(&mut self.origin, origin) != origin && captured(child)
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
}

struct DragOverlay<'a> {
    pending: bool,
    presentation: Option<&'a Presentation>,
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
            presentation: self.presentation,
            pending: self.pending,
            root: &mut *self.root,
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
        if self.pending {
            return;
        }
        self.root.flush(shell);
        let cursor = Root::event_cursor(&mut self.root.overlay_mouse, event, cursor);
        if let Some(p) = self.presentation
            && !DragRoot::mapped(p, event, cursor, shell, self.root, |probe| {
                self.overlay
                    .as_overlay_mut()
                    .operate(layout, renderer, probe);
            })
        {
            return;
        }
        let Some((cursor, before)) = self.root.dispatch(event, cursor, false, shell) else {
            shell.capture_event();
            return;
        };
        let overlay = RefCell::new(&mut self.overlay);
        self.root.follow(
            event,
            shell,
            |local| {
                for event in before.iter().chain([event]) {
                    overlay
                        .borrow_mut()
                        .as_overlay_mut()
                        .update(event, layout, cursor, renderer, clipboard, local);
                }
            },
            |operation| {
                overlay
                    .borrow_mut()
                    .as_overlay_mut()
                    .operate(layout, renderer, operation);
            },
        );
        if shell.is_event_captured() && matches!(event, Event::Mouse(_)) {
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

impl DragRoot<'_> {
    fn hover(&self, cursor: Cursor) -> Cursor {
        let (Some(p), Some(at)) = (&self.presentation, cursor.position()) else {
            return cursor;
        };
        p.hover(at.into());
        cursor
    }

    fn mapped(
        presentation: &Presentation,
        event: &Event,
        cursor: Cursor,
        shell: &mut Shell<'_, Published>,
        root: &mut Root,
        mut visit: impl FnMut(&mut Probe),
    ) -> bool {
        if let Some(wait) = presentation.wait()
            && let Some(at) = Instant::now().checked_add(wait)
        {
            shell.request_redraw_at(at);
        }
        if matches!(event, Event::Window(iced::window::Event::Unfocused)) {
            presentation.reset_contacts();
        }
        if presentation.release_retired(&mut root.lead) {
            visit(&mut Probe(Some(Cursor::Unavailable)));
        }
        let Some(Input::Pointer(pointer)) = iced_interact::input_at(event, cursor) else {
            return true;
        };
        let Some(preempt) = presentation.pointer(pointer, |at| {
            visit(&mut Probe(Some(Cursor::Available(at.into()))));
            true
        }) else {
            shell.capture_event();
            return false;
        };
        if preempt {
            visit(&mut Probe(Some(Cursor::Unavailable)));
            root.lead.admits(PointerInput::cancel_every());
        }
        true
    }

    fn pending(&self) -> bool {
        self.ticket
            .as_ref()
            .map_or(self.automatic, |ready| !ready.get())
    }

    fn settle(
        &self,
        tree: &mut Tree,
        event: &Event,
        cursor: Cursor,
        shell: &mut Shell<'_, Published>,
    ) -> bool {
        let pending = self.pending();
        if self.automatic {
            let presentation = self.presentation.as_ref();
            let refused = presentation.is_none_or(|p| p.try_complete_frame().is_err());
            if refused || (pending && !self.pending()) {
                shell.publish(Published::Presented(!refused));
            }
        }
        if self.pending() {
            if let Some(prior) = tree.children.get_mut(1)
                && !matches!(event, Event::Window(RedrawRequested(_)))
            {
                let root = prior.state.downcast_mut::<Root>();
                root.deferred.push((event.clone(), cursor));
            }
            shell.request_redraw();
            return false;
        }
        if tree.children.len() > 1 {
            self.diff(tree);
            shell.invalidate_layout();
        }
        true
    }
}

impl IcedWidget<Published, Theme, Renderer> for DragRoot<'_> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.child)]
    }

    fn diff(&self, tree: &mut Tree) {
        if tree.children.len() > 1 {
            *tree = tree.children.remove(1);
        }
        if self.pending() {
            let widget: &dyn IcedWidget<Published, Theme, Renderer> = self;
            let staged = Tree::new(widget);
            let prior = std::mem::replace(tree, staged);
            tree.children.push(prior);
            return;
        }
        let root = tree.state.downcast_mut::<Root>();
        root.ghost = DragGhost::new(root.session.label(), self.skin);
        root.retire(reconcile_captures(&mut tree.children[0], &self.child));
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
        let hovered = self.hover(cursor);
        if let Some(presentation) = &self.presentation {
            presentation.clear_immediate();
        }
        self.child.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            hovered,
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
            self.hover(cursor),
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
        let pending = self.pending() || children.len() > 1;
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
            pending,
            root,
            presentation: self.presentation.as_ref(),
        })))
    }

    fn state(&self) -> State {
        State::new(Root {
            session: DragSession::default(),
            ghost: DragGhost::new(None, self.skin),
            hovered: None,
            lead: LeadPointer::default(),
            origin: Point::ORIGIN,
            pending: Vec::new(),
            deferred: Vec::new(),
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
        if !self.settle(tree, event, cursor, shell) {
            return;
        }
        for (input, at) in std::mem::take(&mut tree.state.downcast_mut::<Root>().deferred) {
            self.update(
                tree, &input, layout, at, renderer, clipboard, shell, viewport,
            );
        }
        let Tree {
            state, children, ..
        } = tree;
        let root = state.downcast_mut::<Root>();
        let child = self.child.as_widget_mut();
        if root.moved(layout.position(), &children[0]) {
            let mut release = Release::default();
            child.operate(&mut children[0], layout, renderer, &mut release);
            root.retire(release.0);
        }
        root.flush(shell);
        let cursor = Root::event_cursor(&mut root.mouse, event, cursor);
        if let Some(presentation) = &self.presentation
            && !Self::mapped(presentation, event, cursor, shell, root, |probe| {
                child.operate(&mut children[0], layout, renderer, probe);
            })
        {
            return;
        }
        let input = iced_interact::input(event);
        let primary = matches!(input, Some(Input::Pointer(p)) if p.presses_primary());
        let touch = matches!(event, Event::Touch(_));
        let admitted = input.filter(|_| touch || primary);
        let (independent, preserve_focus) = if let Some(Input::Pointer(pointer)) = admitted {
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
            (touch && admission.claimed, admission.preserve_focus)
        } else {
            (false, None)
        };
        let Some((cursor, before)) = root.dispatch(event, cursor, independent, shell) else {
            shell.capture_event();
            return;
        };
        if primary && preserve_focus.is_none() {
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
