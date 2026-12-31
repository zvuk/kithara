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
    touch,
};

use super::host::Zone;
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
}

pub(super) fn drag_root<'a>(
    child: Element<'a, Published>,
    skin: &'a Skin,
) -> Element<'a, Published> {
    Element::new(DragRoot {
        child,
        skin,
        presentation: None,
    })
}

pub(super) struct Root {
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
    fn hover(&self, bounds: Rectangle, cursor: Cursor) -> Cursor {
        let (Some(p), Some(at)) = (&self.presentation, cursor.position()) else {
            return cursor;
        };
        p.route(bounds.into(), at.into(), None)
            .map_or(Cursor::Unavailable, |(point, _)| {
                Cursor::Available(point.into())
            })
    }

    fn mapped(
        presentation: &Presentation,
        event: &Event,
        cursor: Cursor,
        bounds: Rectangle,
        shell: &mut Shell<'_, Published>,
        root: &mut Root,
        tree: &mut Tree,
    ) -> Option<(Event, Cursor)> {
        if presentation.animated_frame() {
            shell.request_redraw();
        } else if let Some(wait) = presentation.wait()
            && let Some(at) = Instant::now().checked_add(wait)
        {
            shell.request_redraw_at(at);
        }
        let mut mapped = event.clone();
        let pointer = match iced_interact::input(event) {
            Some(Input::Pointer(pointer)) => Some(pointer),
            _ => None,
        };
        let at = match event {
            Event::Mouse(_) => cursor.position(),
            Event::Touch(_) => pointer.and_then(|p| p.at.map(Into::into)),
            Event::Window(iced::window::Event::Unfocused) => {
                presentation.reset_contacts();
                None
            }
            _ => None,
        };
        let Some(at) = at else {
            if let Some(pointer) = pointer {
                presentation.positionless(pointer);
            } else {
                presentation.reset_selection();
            }
            return Some((mapped, cursor));
        };
        let Some((local, preempt)) = presentation.route(bounds.into(), at.into(), pointer) else {
            shell.capture_event();
            return None;
        };
        if preempt {
            root.lead.admits(PointerInput::cancel_every());
            super::host::cancel_captured(tree);
        }
        if let Event::Mouse(mouse::Event::CursorMoved { position })
        | Event::Touch(
            touch::Event::FingerPressed { position, .. }
            | touch::Event::FingerMoved { position, .. }
            | touch::Event::FingerLifted { position, .. }
            | touch::Event::FingerLost { position, .. },
        ) = &mut mapped
        {
            *position = local.into();
        }
        Some((mapped, Cursor::Available(local.into())))
    }
}

impl IcedWidget<Published, Theme, Renderer> for DragRoot<'_> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.child)]
    }

    fn diff(&self, tree: &mut Tree) {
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
        let hovered = self.hover(layout.bounds(), cursor);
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
            self.hover(layout.bounds(), cursor),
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
        if root.moved(layout.position(), &children[0]) {
            let mut release = Release::default();
            child.operate(&mut children[0], layout, renderer, &mut release);
            root.retire(release.0);
        }
        root.flush(shell);
        let mapped;
        let mut event = event;
        let mut cursor = cursor;
        if let Some(presentation) = &self.presentation {
            let Some((next, at)) = Self::mapped(
                presentation,
                event,
                cursor,
                layout.bounds(),
                shell,
                root,
                &mut children[0],
            ) else {
                return;
            };
            mapped = next;
            event = &mapped;
            cursor = at;
        }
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
