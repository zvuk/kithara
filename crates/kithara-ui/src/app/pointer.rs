use masonry::{
    core::PointerEvent,
    dpi::PhysicalPosition,
    ui_events::{
        ScrollDelta,
        pointer::{
            PointerButton as MasonryPointerButton, PointerButtonEvent, PointerButtons,
            PointerId as MasonryPointerId, PointerInfo, PointerScrollEvent, PointerState,
            PointerType, PointerUpdate,
        },
    },
};

use crate::interact::{
    LeadPointer, MOUSE, PointerButton, PointerInput, PointerPhase, Scroll, ScrollAxis,
    masonry::masonry_pointer_id,
};

/// The pointers over one mounted document, as the events its tree hears.
#[derive(Default)]
pub(super) struct Pointers {
    pub(super) lead: LeadPointer,
    /// Where the mouse stands. The wheel acts there.
    mouse: PhysicalPosition<f64>,
    touch: PhysicalPosition<f64>,
}

impl Pointers {
    /// The event of a pointer, or `None` when the document does not hear it.
    ///
    /// The pointer leaving the window ends every hover beneath it; without this the control it left
    /// would keep drawing itself lit.
    pub(super) fn event(&mut self, input: PointerInput, scale: f64) -> Option<PointerEvent> {
        if matches!(input.button, Some(PointerButton::Other(_)))
            && matches!(
                input.phase,
                PointerPhase::Down | PointerPhase::Up | PointerPhase::DoubleClick
            )
        {
            return None;
        }
        if input.id != MOUSE && input.phase == PointerPhase::Down && input.at.is_none() {
            return None;
        }
        if !self.lead.routes(input) {
            return None;
        }
        let at = self.locate(input, scale);
        let pointer = pointer_info(masonry_pointer_id(input.id));
        let button = pointer_button(input.button);
        let buttons = self
            .lead
            .held()
            .iter()
            .filter_map(|held| pointer_button(Some(*held)))
            .fold(PointerButtons::new(), |buttons, native| buttons | native);
        let state = || pointer_state(at, buttons, scale, input.clicks);
        match input.phase {
            PointerPhase::Down => Some(PointerEvent::Down(PointerButtonEvent {
                button,
                pointer,
                state: state(),
            })),
            PointerPhase::Up | PointerPhase::DoubleClick => {
                Some(PointerEvent::Up(PointerButtonEvent {
                    button,
                    pointer,
                    state: state(),
                }))
            }
            PointerPhase::Move | PointerPhase::MoveLongPress => {
                Some(PointerEvent::Move(PointerUpdate {
                    pointer,
                    current: state(),
                    coalesced: Vec::new(),
                    predicted: Vec::new(),
                }))
            }
            PointerPhase::Leave => Some(PointerEvent::Leave(pointer)),
            PointerPhase::Cancel => Some(PointerEvent::Cancel(pointer)),
            PointerPhase::LongPress => None,
        }
    }

    pub(super) fn picker_press(&self, input: PointerInput) -> bool {
        input.phase == PointerPhase::Down
            && matches!(input.button, Some(PointerButton::Other(_)))
            && self.lead.can_route(input.id)
    }

    pub(super) fn locate(&mut self, input: PointerInput, scale: f64) -> PhysicalPosition<f64> {
        let last = if input.id == MOUSE {
            &mut self.mouse
        } else {
            &mut self.touch
        };
        if let Some(at) = input.at {
            *last = PhysicalPosition::new(f64::from(at.x) * scale, f64::from(at.y) * scale);
        }
        *last
    }

    pub(super) fn retire(&mut self) {
        self.lead = LeadPointer::default();
    }

    /// The wheel, turned where the mouse stands.
    pub(super) fn wheel(&self, scroll: Scroll, scale: f64) -> PointerEvent {
        let (x, y) = (
            scroll.delta(ScrollAxis::Horizontal),
            scroll.delta(ScrollAxis::Vertical),
        );
        let delta = if scroll.is_pixels() {
            ScrollDelta::PixelDelta(PhysicalPosition::new(x.into(), y.into()))
        } else {
            ScrollDelta::LineDelta(x, y)
        };
        PointerEvent::Scroll(PointerScrollEvent {
            delta,
            pointer: pointer_info(Some(MasonryPointerId::PRIMARY)),
            state: pointer_state(self.mouse, PointerButtons::new(), scale, 1),
        })
    }
}

fn pointer_info(id: Option<MasonryPointerId>) -> PointerInfo {
    PointerInfo {
        pointer_id: id,
        persistent_device_id: None,
        pointer_type: if id.is_some_and(MasonryPointerId::is_primary_pointer) {
            PointerType::Mouse
        } else {
            PointerType::Unknown
        },
    }
}

fn pointer_button(button: Option<PointerButton>) -> Option<MasonryPointerButton> {
    match button {
        None | Some(PointerButton::Primary) => Some(MasonryPointerButton::Primary),
        Some(PointerButton::Secondary) => Some(MasonryPointerButton::Secondary),
        Some(PointerButton::Auxiliary) => Some(MasonryPointerButton::Auxiliary),
        Some(PointerButton::Back) => Some(MasonryPointerButton::X1),
        Some(PointerButton::Forward) => Some(MasonryPointerButton::X2),
        Some(PointerButton::Other(_)) => None,
    }
}

fn pointer_state(
    at: PhysicalPosition<f64>,
    buttons: PointerButtons,
    scale: f64,
    clicks: u8,
) -> PointerState {
    PointerState {
        position: at,
        buttons,
        count: clicks.max(1),
        scale_factor: scale,
        ..PointerState::default()
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn native_events_report_the_remaining_buttons() {
        let mut pointers = Pointers::default();
        let primary = PointerButtons::from(MasonryPointerButton::Primary);
        let both = primary | MasonryPointerButton::Secondary;
        for (phase, button, expected) in [
            (PointerPhase::Down, None, primary),
            (PointerPhase::Down, Some(PointerButton::Secondary), both),
            (PointerPhase::Up, Some(PointerButton::Secondary), primary),
            (PointerPhase::DoubleClick, None, PointerButtons::new()),
        ] {
            let input = PointerInput::new(MOUSE, button, phase, None, 1);
            let Some(PointerEvent::Down(event) | PointerEvent::Up(event)) =
                pointers.event(input, 1.0)
            else {
                panic!("a mouse button change must reach the document")
            };
            assert_eq!(event.state.buttons, expected);
        }
    }
}
