#[path = "../drag/follow.rs"]
mod follow;

use std::{any::Any, cell::RefCell, rc::Rc};

use iced::{
    Element, Event, Length, Point, Rectangle, Renderer, Size, Theme, Vector,
    advanced::{
        Clipboard, Renderer as _, Shell, Widget as IcedWidget,
        clipboard::Null,
        layout::{self, Layout},
        mouse::{self, Cursor},
        overlay::{self, Nested},
        renderer,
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
use kithara_platform::{sync::Arc, time::Duration};

use super::{
    event::PressClock,
    geometry::{Pick, Probe},
    host::{Zone, blur_skipped},
};
use crate::{
    hosts::{context::Snapshot, drag::DragSession, window::DragGhost},
    iced::{
        context,
        immediate::{Admission, Pressed, Release, Retired, cancel_captures, captured},
        layer::draw_host_layer,
    },
    interact::{
        Input, LeadPointer, PointerButton, PointerInput, PointerPhase, iced as iced_interact,
    },
    render::{Published, Skin, presentation::Presentation},
    shaping::TextContext,
    view::Routes,
};

struct DragRoot<'a> {
    popover_open: bool,
    routes: Arc<Routes>,
    elapsed: Duration,
    child: Element<'a, Published>,
    skin: &'a Skin,
    presentation: Option<Presentation>,
    ticket: Option<Rc<std::cell::Cell<bool>>>,
    automatic: bool,
    skipped: usize,
    snapshot: Option<Snapshot>,
}

#[cfg(test)]
pub(super) fn drag_root<'a>(
    child: Element<'a, Published>,
    skin: &'a Skin,
) -> Element<'a, Published> {
    frame_root(child, skin, None, false, None)
}

pub(super) fn frame_root<'a>(
    child: Element<'a, Published>,
    skin: &'a Skin,
    presentation: Option<&Presentation>,
    automatic: bool,
    ctx: Option<crate::render::Ctx<'_, '_>>,
) -> Element<'a, Published> {
    Element::new(DragRoot {
        popover_open: ctx.is_some_and(|ctx| ctx.ui.views().popover_open(ctx.view)),
        routes: ctx.map_or_else(Arc::default, |ctx| Arc::clone(&ctx.ui.views().routes)),
        elapsed: ctx.map_or(Duration::ZERO, |ctx| ctx.clock.elapsed),
        child,
        skin,
        presentation: presentation.cloned(),
        ticket: presentation.map(Presentation::ready),
        automatic,
        skipped: 0,
        snapshot: ctx.map(|ctx| Snapshot::capture(ctx, ctx.stage_room())),
    })
}

pub(super) struct Root {
    menu: Rc<context::Held>,
    clock: PressClock,
    pub(super) session: DragSession,
    ghost: DragGhost,
    hovered: Option<String>,
    lead: LeadPointer,
    origin: Point,
    pending: Vec<Published>,
    refused: bool,
    presentation: Option<Presentation>,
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
        let Some(Input::Pointer(pointer)) = super::event::document_input(event, cursor) else {
            return Some((cursor, None));
        };
        if matches!(pointer.button, Some(PointerButton::Other(_))) {
            return self.lead.can_route(pointer.id).then_some((cursor, None));
        }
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
        let presentation = self.presentation.as_ref();
        if let Some(p) = presentation.filter(|_| allowed && !independent) {
            p.admitted(pointer);
        }
        allowed.then_some((at, before))
    }

    fn flush(&mut self, shell: &mut Shell<'_, Published>) {
        for message in self.pending.drain(..) {
            shell.publish(message);
        }
    }

    /// Iced gives overlays and base widgets the final cursor of the batch.
    /// Each pass keeps the last move across releases for the next press.
    /// Hosts must send `CursorMoved` when the pointer changes position.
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
    nested: bool,
    pending: bool,
    skipped: Option<&'a mut usize>,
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
            pending: self.pending,
            skipped: None,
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
        if self.root.menu.cancel.get() {
            return;
        }
        if self.pending {
            if let Some(count) = &mut self.skipped {
                **count += 1;
            }
            return;
        }
        self.root.flush(shell);
        let cursor = Root::event_cursor(&mut self.root.overlay_mouse, event, cursor);
        self.root.clock.advance(event, true);
        let overlay = RefCell::new(self.overlay.as_overlay_mut());
        let operate = |operation: &mut dyn Operation| {
            overlay.borrow_mut().operate(layout, renderer, operation);
        };
        self.root.clock.timers(event, shell, false, operate);
        if !DragRoot::mapped(event, cursor, shell, self.root, operate) {
            self.root.clock.timers(event, shell, true, operate);
            return;
        }
        let Some((cursor, before)) = self.root.dispatch(event, cursor, false, shell) else {
            self.root.clock.timers(event, shell, true, operate);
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
        self.root.clock.timers(event, shell, true, operate);
        if !shell.is_event_captured() {
            self.root.clock.forward(self.nested);
        } else if matches!(event, Event::Mouse(_)) {
            self.root.mouse = None;
        }
    }

    delegate::delegate! {
        to self.overlay.as_overlay_mut() {
            fn operate(&mut self, layout: Layout<'_>, renderer: &Renderer, operation: &mut dyn Operation);
        }
        to self.overlay.as_overlay() {
            fn draw(&self, renderer: &mut Renderer, theme: &Theme, style: &renderer::Style,
                layout: Layout<'_>, cursor: Cursor);
            #[expr(if self.pending { mouse::Interaction::None } else { $ })]
            fn mouse_interaction(&self, layout: Layout<'_>, cursor: Cursor, renderer: &Renderer) -> mouse::Interaction;
            fn index(&self) -> f32;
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
        if let (Some(p), Some(at)) = (&self.presentation, cursor.position()) {
            p.hover(at.into());
        }
        cursor
    }

    fn mapped(
        event: &Event,
        cursor: Cursor,
        shell: &mut Shell<'_, Published>,
        root: &mut Root,
        mut visit: impl FnMut(&mut dyn Operation),
    ) -> bool {
        let Some(presentation) = &root.presentation else {
            return true;
        };
        if let Some(wait) = presentation.wait()
            && let Some(at) = Instant::now().checked_add(wait)
        {
            shell.request_redraw_at(at);
        }
        let retire =
            |id| super::widget_state_sync("", id, |r: &mut super::Retire, _, id| r.0 = Some(id));
        if let Some(id) = presentation.release_retired(&mut root.lead) {
            visit(&mut retire(id));
        }
        let pointer = match iced_interact::input_at(event, cursor) {
            Some(Input::Pointer(p)) => p,
            Some(Input::Wheel(_)) => {
                crate::interact::mouse(PointerPhase::Move, cursor.position().map(Into::into))
            }
            _ => return true,
        };
        let accepted = presentation.pointer(pointer, |at| {
            let mut pick = Pick::new(Probe {
                pointer: crate::interact::mouse(PointerPhase::Down, Some(at)),
                clip: Rectangle::INFINITE,
            });
            visit(&mut pick);
            pick.target
                .and_then(|t| t.route)
                .and_then(|path| presentation.recording(path.split("//").next()?))
                .is_some_and(|r| !r.excluded())
        });
        if let Some(id) = presentation.release_retired(&mut root.lead) {
            visit(&mut retire(id));
        }
        if !accepted {
            shell.capture_event();
        }
        accepted
    }

    fn pending(&self) -> bool {
        let ticket = self.ticket.as_ref();
        ticket.map_or(self.automatic, |ready| !ready.get())
    }

    fn replay(
        &mut self,
        tree: &mut Tree,
        (event, cursor): (&Event, Cursor),
        (layout, viewport): (Layout<'_>, &Rectangle),
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
    ) -> bool {
        let staged = self.pending() || tree.children.len() > 1 || self.skipped > 0;
        self.skipped = self.skipped.saturating_sub(1);
        if !self.settle(tree, shell) {
            if let Some(prior) = tree.children.get_mut(1)
                && !matches!(event, Event::Window(RedrawRequested(_)))
            {
                let root = prior.state.downcast_mut::<Root>();
                let arrival = Some(Instant::now());
                root.clock.deferred.push((event.clone(), cursor, arrival));
            }
            return true;
        }
        let mut events = std::mem::take(&mut tree.state.downcast_mut::<Root>().clock.deferred);
        let remaining = std::mem::take(&mut self.skipped);
        let current = events.len();
        if staged || current > 0 {
            events.push((event.clone(), cursor, None));
        }
        for (i, (input, at, arrival)) in events.into_iter().enumerate() {
            let root = tree.state.downcast_mut::<Root>();
            root.clock.replay(arrival, self.elapsed);
            let mut messages = Vec::new();
            let mut local = Shell::new(&mut messages);
            if let Some(overlay) = self.overlay(tree, layout, renderer, viewport, Vector::ZERO) {
                let mut overlay = Nested::new(overlay);
                let node = overlay.layout(renderer, viewport.size());
                let surface = Layout::new(&node);
                overlay.update(&input, surface, at, renderer, clipboard, &mut local);
            }
            if !local.is_event_captured() {
                self.update(
                    tree, &input, layout, at, renderer, clipboard, &mut local, viewport,
                );
            }
            if i == current {
                self.skipped = remaining;
                shell.merge(local, std::convert::identity);
                return true;
            }
            super::host::absorb_effects(shell, &local);
            for m in messages {
                shell.publish(m);
            }
        }
        false
    }

    fn settle(&mut self, tree: &mut Tree, shell: &mut Shell<'_, Published>) -> bool {
        let pending = self.pending();
        let root = tree.state.downcast_mut::<Root>();
        if self.automatic {
            let frame = self.presentation.as_ref();
            if let Some(Err(error)) = frame.map(Presentation::try_complete_frame) {
                tracing::error!(%error, "Iced refused the frame");
                self.ticket.take_if(|ready| !ready.get());
            }
            if pending && (!self.pending() || (self.ticket.is_none() && !root.refused)) {
                shell.publish(Published::Presented(self.ticket.is_some()));
            }
            root.refused = self.pending() && (root.refused || self.ticket.is_none());
        }
        if self.pending() {
            if self.ticket.is_some() {
                shell.request_redraw();
            }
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
        let refused = tree.state.downcast_ref::<Root>().refused;
        let menu = Rc::clone(&tree.state.downcast_ref::<Root>().menu);
        menu.fresh.set(true);
        if tree.children.len() > 1 {
            *tree = tree.children.remove(1);
        }
        if self.pending() {
            let widget: &dyn IcedWidget<Published, Theme, Renderer> = self;
            let prior = std::mem::replace(tree, Tree::new(widget));
            tree.state.downcast_mut::<Root>().menu = menu;
            tree.state.downcast_mut::<Root>().refused = refused;
            if !prior.state.downcast_ref::<Root>().refused {
                tree.children.push(prior);
            }
            return;
        }
        let root = tree.state.downcast_mut::<Root>();
        root.refused = false;
        root.presentation.clone_from(&self.presentation);
        root.ghost = DragGhost::new(root.session.label(), self.skin);
        let child = &mut tree.children[0];
        let binding = (self.elapsed, &self.routes);
        let clock = &mut root.clock;
        let retired = clock.reconcile(child, &self.child, binding, &mut root.pending);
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
        let root = state.downcast_mut::<Root>();
        let pending = self.pending() || children.len() > 1 || !root.clock.deferred.is_empty();
        let menu = Rc::clone(&root.menu);
        if let Some(snapshot) = &self.snapshot {
            context::prepare(
                &mut self.child,
                &mut children[0],
                layout,
                renderer,
                &menu,
                snapshot.clone(),
            );
        }
        let child = self.child.as_widget_mut().overlay(
            &mut children[0],
            layout,
            renderer,
            viewport,
            translation,
        );
        if child.is_some() {
            root.overlay_mouse = root.overlay_mouse.or(root.mouse);
        } else {
            root.overlay_mouse = None;
        }
        let child = child.map(|overlay| {
            overlay::Element::new(Box::new(DragOverlay {
                pending,
                skipped: Some(&mut self.skipped),
                overlay,
                root,
                nested: false,
            }))
        });
        if self.snapshot.is_some() {
            Some(context::layer(child, menu, self.skin))
        } else {
            child
        }
    }

    fn state(&self) -> State {
        State::new(Root {
            menu: Rc::default(),
            clock: PressClock::new(self.elapsed, &self.routes),
            session: DragSession::default(),
            ghost: DragGhost::new(None, self.skin),
            hovered: None,
            lead: LeadPointer::default(),
            origin: Point::ORIGIN,
            pending: Vec::new(),
            refused: false,
            presentation: self.presentation.clone(),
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
        let root = tree.state.downcast_mut::<Root>();
        if root.menu.cancel.replace(false) {
            let mut lost = Vec::new();
            cancel_captures(&mut tree.children[0], &mut lost);
            root.retire(lost);
            root.session.cancel();
            root.ghost.carry(None);
        }
        let input = (event, cursor);
        let area = (layout, viewport);
        if self.replay(tree, input, area, renderer, clipboard, shell) {
            return;
        }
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
        root.clock.advance(event, false);
        root.clock.timers(event, shell, false, |op| {
            child.operate(&mut children[0], layout, renderer, op);
        });
        let cursor = Root::event_cursor(&mut root.mouse, event, cursor);
        if !Self::mapped(event, cursor, shell, root, |probe| {
            child.operate(&mut children[0], layout, renderer, probe);
        }) {
            return;
        }
        if self.popover_open
            && let Some(Input::Pointer(pointer)) = iced_interact::input_at(event, cursor)
            && pointer.phase == PointerPhase::Down
        {
            let mut pick = Pick::new(Probe {
                pointer,
                clip: *viewport,
            });
            child.operate(&mut children[0], layout, renderer, &mut pick);
            if pick.dismissed
                && pointer.presses_primary()
                && let Some(path) = pick.target.and_then(|hit| hit.route)
                && self.routes.selects_page(&path)
            {
                shell.publish(Published::Gesture {
                    path,
                    action: crate::render::ControlAction::Activate,
                });
            }
            if pick.dismissed {
                shell.capture_event();
                return;
            }
        }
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
        root.clock.timers(event, shell, true, |op| {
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

enum Routed {
    Consumed,
    Open {
        independent: bool,
        preserve_focus: Option<widget::Id>,
    },
}

impl Routed {
    fn open() -> Self {
        Self::Open {
            independent: false,
            preserve_focus: None,
        }
    }
}

struct Walk<'a, 'widget> {
    child: &'a mut (dyn IcedWidget<Published, Theme, Renderer> + 'widget),
    children: &'a mut [Tree],
    layout: Layout<'a>,
    renderer: &'a Renderer,
    viewport: &'a Rectangle,
}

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

fn settle_started(
    walk: &mut Walk<'_, '_>,
    pointer: PointerInput,
    admission: &mut Admission<'_, '_>,
) -> Routed {
    let at = pointer
        .at
        .map_or(Cursor::Unavailable, |point| Cursor::Available(point.into()));
    if let Some(target) = &admission.target
        && target.kind == super::geometry::PressKind::Activation
        && let Some(path) = target.route.as_deref()
    {
        if admission.preserve_focus.is_none() {
            walk.child.operate(
                &mut walk.children[0],
                walk.layout,
                walk.renderer,
                &mut focusable::unfocus(),
            );
        }
        blur_skipped(&mut walk.children[0], admission.shell);
        let mut focus =
            super::widget_state_sync(path, (), |engine: &mut crate::engine::Engine, path, ()| {
                if engine.focus_paths().any(|key| key == path) {
                    engine.focus_path(Some(path));
                }
            });
        let tree = &mut walk.children[0];
        walk.child
            .operate(tree, walk.layout, walk.renderer, &mut focus);
    }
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
