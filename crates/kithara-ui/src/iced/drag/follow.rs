use std::any::Any;

use iced::{
    Event, Rectangle,
    advanced::{
        Shell,
        widget::{self, Operation},
    },
    keyboard,
};

use super::Root;
use crate::{
    hosts::drag::Carried,
    iced::{immediate::Release, table::carried},
    interact::{PointerInput, PointerPhase, PressKind::Cancel},
    render::{Published, UiEvent},
};

impl Root {
    pub(super) fn follow(
        &mut self,
        event: &Event,
        shell: &mut Shell<'_, Published>,
        update: impl FnOnce(&mut Shell<'_, Published>),
        mut operate: impl FnMut(&mut dyn Operation),
    ) {
        let mut published = Vec::new();
        let mut local = Shell::new(&mut published);
        update(&mut local);
        super::super::host::absorb_shell(shell, &local);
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
