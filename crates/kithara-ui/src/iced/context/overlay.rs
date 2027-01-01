use std::{cell::RefCell, rc::Rc};

use iced::{
    Event, Renderer, Size, Theme,
    advanced::{
        Clipboard, Shell,
        layout::{Layout, Node},
        mouse::{self, Cursor},
        overlay::{self, Nested},
        renderer,
        widget::Operation,
    },
};

use super::Held;
use crate::{
    hosts::{context::Drive, menu::MenuOutcome},
    interact::iced as input,
    render::{Published, Skin, UiEvent, WriteValue},
};

pub(super) struct Menu<'skin, 'state> {
    pub(super) held: Rc<Held>,
    pub(super) skin: &'skin Skin,
    pub(super) child: RefCell<Option<Nested<'state, Published, Theme, Renderer>>>,
}

fn close(held: &Held, shell: &mut Shell<'_, Published>) {
    if held.surface.borrow_mut().close() {
        shell.publish(Published::Host(UiEvent::ContextClosed));
    }
    shell.request_redraw();
}

impl Menu<'_, '_> {
    fn drive(&mut self, event: &Event, pointer: Cursor, shell: &mut Shell<'_, Published>) {
        if self.held.closed.replace(false) {
            shell.publish(Published::Host(UiEvent::ContextClosed));
        }
        match event {
            Event::Window(iced::window::Event::Unfocused) => {
                self.held.surface.borrow_mut().session.focused = false;
                close(&self.held, shell);
                return;
            }
            Event::Window(iced::window::Event::Focused) => {
                self.held.surface.borrow_mut().session.focused = true;
                self.held.fresh.set(true);
                shell.request_redraw();
            }
            _ => {}
        }
        let inclusive = matches!(
            event,
            Event::Window(iced::window::Event::RedrawRequested(_))
        );
        let request = self.held.surface.borrow_mut().drain(inclusive);
        if let Some(request) = request {
            self.held.cancel.set(true);
            shell.capture_event();
            shell.publish(Published::Host(UiEvent::Context(request)));
            shell.request_redraw();
        }
        let Some(input) = input::input_at(event, pointer).or_else(|| input::input(event)) else {
            return;
        };
        let (drive, outcome) = self
            .held
            .surface
            .borrow_mut()
            .input(input, self.held.focus.borrow().as_deref());
        if let Some(outcome) = outcome {
            match outcome {
                MenuOutcome::Choose(write) => {
                    let valid = {
                        let s = self.held.surface.borrow();
                        s.open
                            .as_ref()
                            .is_some_and(|o| s.session.accepts(&o.request, &s.snapshot))
                    };
                    if valid {
                        shell.publish(Published::Host(UiEvent::Write {
                            key: crate::expand::scoped_key(&write.id, &write.scope),
                            value: WriteValue::Trigger,
                        }));
                    }
                    close(&self.held, shell);
                }
                MenuOutcome::Dismiss => close(&self.held, shell),
                MenuOutcome::Idle => {}
            }
        }
        match drive {
            Drive::Open(request) => {
                let mut s = self.held.surface.borrow_mut();
                if s.dismiss() {
                    shell.publish(Published::Host(UiEvent::ContextClosed));
                }
                shell.publish(Published::Host(UiEvent::Context(request)));
                shell.capture_event();
            }
            Drive::Close => {
                close(&self.held, shell);
                shell.capture_event();
            }
            Drive::Capture => shell.capture_event(),
            Drive::Pass => {}
        }
        self.held.surface.borrow_mut().layout(self.skin);
        let surface = self.held.surface.borrow();
        if surface.session.deadline().is_some() || surface.open.is_some() {
            shell.request_redraw();
        }
    }
}

impl overlay::Overlay<Published, Theme, Renderer> for Menu<'_, '_> {
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> Node {
        self.child
            .get_mut()
            .as_mut()
            .map_or_else(|| Node::new(bounds), |child| child.layout(renderer, bounds))
    }

    fn operate(&mut self, layout: Layout<'_>, renderer: &Renderer, operation: &mut dyn Operation) {
        if let Some(child) = self.child.get_mut().as_mut() {
            child.operate(layout, renderer, operation);
        }
    }

    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        pointer: Cursor,
    ) {
        if let Some(child) = self.child.borrow_mut().as_mut() {
            child.draw(renderer, theme, style, layout, pointer);
        }
        let mut surface = self.held.surface.borrow_mut();
        surface.layout(self.skin);
        for layer in &surface.layers {
            crate::iced::layer::draw_host_layer(renderer, layer, self.skin.text_resources.as_ref());
        }
    }

    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        pointer: Cursor,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        if self.held.surface.borrow().layers.iter().any(|l| {
            pointer
                .position()
                .is_some_and(|p| l.bounds().contains(p.into()))
        }) {
            return mouse::Interaction::Pointer;
        }
        self.child
            .borrow_mut()
            .as_mut()
            .map_or(mouse::Interaction::None, |child| {
                child.mouse_interaction(layout, pointer, renderer)
            })
    }

    fn update(
        &mut self,
        event: &Event,
        layout: Layout<'_>,
        pointer: Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
    ) {
        self.drive(event, pointer, shell);
        if !shell.is_event_captured()
            && let Some(child) = self.child.get_mut().as_mut()
        {
            child.update(event, layout, pointer, renderer, clipboard, shell);
        }
    }
}
