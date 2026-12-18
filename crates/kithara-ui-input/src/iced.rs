use iced::{
    Event, Rectangle,
    advanced::{InputMethod as IcedInputMethod, input_method, input_method::Purpose},
    keyboard::{
        self, Event as KeyboardEvent,
        key::{Code, Key as IcedKey, Named, Physical},
    },
    mouse::{Button, Cursor, Event as MouseEvent, ScrollDelta},
};
use input_method::Event as InputMethodEvent;

use super::{
    Hit, Input, InputMethod, InputMethodRequest, Key, MOUSE, Modifiers, PointerButton,
    PointerInput, PointerPhase, Scroll, mouse as mouse_input,
};

mod consts {
    use super::Code;

    pub(super) const LETTERS: [(Code, char); 26] = crate::letters!(Code);
}

#[must_use]
pub fn input(event: &Event) -> Option<Input<'_>> {
    match event {
        Event::Keyboard(KeyboardEvent::KeyPressed {
            key,
            physical_key,
            modifiers,
            text,
            ..
        }) => Some(Input::KeyPressed {
            key: portable_key(key, *physical_key),
            modifiers: portable_modifiers(*modifiers),
            text: text.as_deref(),
        }),
        Event::Keyboard(KeyboardEvent::KeyReleased {
            key,
            physical_key,
            modifiers,
            ..
        }) => Some(Input::KeyReleased {
            key: portable_key(key, *physical_key),
            modifiers: portable_modifiers(*modifiers),
        }),
        Event::Keyboard(KeyboardEvent::ModifiersChanged(modifiers)) => {
            Some(Input::ModifiersChanged(portable_modifiers(*modifiers)))
        }
        Event::InputMethod(event) => Some(Input::InputMethod(match event {
            InputMethodEvent::Opened => InputMethod::Opened,
            InputMethodEvent::Preedit(content, selection) => InputMethod::Preedit {
                content,
                selection: selection.as_ref().map(|range| (range.start, range.end)),
            },
            InputMethodEvent::Commit(content) => InputMethod::Commit(content),
            InputMethodEvent::Closed => InputMethod::Closed,
        })),
        Event::Mouse(MouseEvent::ButtonPressed(Button::Left)) => {
            Some(Input::Pointer(mouse_input(PointerPhase::Down, None)))
        }
        Event::Mouse(MouseEvent::CursorMoved { position }) => Some(Input::Pointer(mouse_input(
            PointerPhase::Move,
            Some((*position).into()),
        ))),
        Event::Mouse(MouseEvent::CursorLeft) => {
            Some(Input::Pointer(mouse_input(PointerPhase::Leave, None)))
        }
        Event::Mouse(MouseEvent::ButtonReleased(Button::Left)) => {
            Some(Input::Pointer(mouse_input(PointerPhase::Up, None)))
        }
        Event::Mouse(MouseEvent::ButtonPressed(Button::Right)) => {
            Some(Input::Pointer(secondary(PointerPhase::Down)))
        }
        Event::Mouse(MouseEvent::ButtonReleased(Button::Right)) => {
            Some(Input::Pointer(secondary(PointerPhase::Up)))
        }
        Event::Mouse(MouseEvent::WheelScrolled { delta }) => Some(Input::Wheel(match delta {
            ScrollDelta::Lines { x, y } => Scroll::Lines { x: *x, y: *y },
            ScrollDelta::Pixels { x, y } => Scroll::Pixels { x: *x, y: *y },
        })),
        _ => None,
    }
}

/// Like [`input`], with the pointer's position filled in from `cursor` on the
/// presses and releases iced reports without one, so a gesture that starts on a
/// press knows where it began.
#[must_use]
pub fn input_at(event: &Event, cursor: Cursor) -> Option<Input<'_>> {
    Some(match input(event)? {
        Input::Pointer(mut pointer) if pointer.at.is_none() => {
            pointer.at = cursor.position().map(Into::into);
            Input::Pointer(pointer)
        }
        other => other,
    })
}

const fn secondary(phase: PointerPhase) -> PointerInput {
    PointerInput::new(MOUSE, Some(PointerButton::Secondary), phase, None, 1)
}

fn portable_key(key: &IcedKey, physical: Physical) -> Key<'_> {
    match key {
        IcedKey::Named(Named::ArrowDown) => Key::ArrowDown,
        IcedKey::Named(Named::ArrowLeft) => Key::ArrowLeft,
        IcedKey::Named(Named::ArrowRight) => Key::ArrowRight,
        IcedKey::Named(Named::ArrowUp) => Key::ArrowUp,
        IcedKey::Named(Named::Backspace) => Key::Backspace,
        IcedKey::Named(Named::Delete) => Key::Delete,
        IcedKey::Named(Named::End) => Key::End,
        IcedKey::Named(Named::Enter) => Key::Enter,
        IcedKey::Named(Named::Escape) => Key::Escape,
        IcedKey::Named(Named::Home) => Key::Home,
        IcedKey::Named(Named::Space) => Key::Space,
        IcedKey::Character(character) => Key::character(character.as_str(), letter(physical)),
        IcedKey::Named(_) | IcedKey::Unidentified => Key::Other,
    }
}

fn letter(physical: Physical) -> Option<char> {
    let Physical::Code(code) = physical else {
        return None;
    };
    consts::LETTERS
        .iter()
        .find(|(lettered, _)| *lettered == code)
        .map(|(_, letter)| *letter)
}

#[must_use]
pub fn input_method(request: Option<InputMethodRequest<'_>>) -> IcedInputMethod<&str> {
    let Some(request) = request else {
        return IcedInputMethod::Disabled;
    };
    IcedInputMethod::Enabled {
        cursor: Rectangle {
            height: request.caret.h,
            width: request.caret.w,
            x: request.caret.x,
            y: request.caret.y,
        },
        purpose: Purpose::Normal,
        preedit: request.preedit.map(|preedit| input_method::Preedit {
            content: preedit.content,
            selection: preedit.selection,
            text_size: Some(iced::Pixels(request.text_size)),
        }),
    }
}

fn portable_modifiers(modifiers: keyboard::Modifiers) -> Modifiers {
    Modifiers::new(
        modifiers.alt(),
        modifiers.control(),
        modifiers.logo(),
        modifiers.shift(),
    )
}

pub fn hit(bounds: Rectangle, cursor: Cursor) -> Hit {
    Hit::new(cursor.position().map(Into::into), bounds.into())
}
