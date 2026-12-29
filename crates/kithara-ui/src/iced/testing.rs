//! Test-only renderer construction shared by the Iced host's test suites.

use std::any::Any;

use iced::{
    Event, Pixels, Rectangle, Renderer,
    advanced::widget::{Id, Operation},
    keyboard::{
        self, Key, Location, Modifiers,
        key::{Code, Named, Physical},
    },
};
use iced_renderer::fallback::Renderer as FallbackRenderer;
use iced_tiny_skia::Renderer as TinySkiaRenderer;

use super::fonts::{SANS, load_once};
use crate::{
    draw::Pt,
    render::{
        UiEvent, WriteValue,
        custom::{AxisValue, CustomKinds, PairAction, Size2, Surface, TwoAxis},
    },
};

/// Creates a fresh `TinySkia` renderer with loaded SANS at 14 pixels.
pub(super) fn headless_renderer() -> Renderer {
    load_once().expect("load toolkit fonts");

    FallbackRenderer::Secondary(TinySkiaRenderer::new(SANS, Pixels(14.0)))
}

#[derive(Default)]
pub(super) struct Readings(pub(super) Vec<AxisValue>);

impl Operation for Readings {
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Any) {
        if let Some(axis) = state.downcast_ref::<AxisValue>() {
            self.0.push(*axis);
        }
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
}

pub(super) fn key(named: Named) -> Event {
    Event::Keyboard(keyboard::Event::KeyPressed {
        key: Key::Named(named),
        modified_key: Key::Named(named),
        physical_key: Physical::Code(Code::ArrowRight),
        location: Location::Standard,
        modifiers: Modifiers::default(),
        text: None,
        repeat: false,
    })
}

pub(super) fn pair_kinds() -> CustomKinds {
    CustomKinds::default().with(
        "pair",
        || {
            let surface =
                Surface::rectangle(Size2::new(100.0, 100.0), [5.0; 4], Size2::new(10.0, 10.0))
                    .expect("surface");
            TwoAxis::new(7, ["X", "Y"], [0.5; 2], 0.25, surface).expect("pair")
        },
        |action| {
            let (key, [x, y]) = match action {
                PairAction::Preview(_, pair) => ("preview", pair),
                PairAction::Commit(_, pair) => ("commit", pair),
                PairAction::Cancel(_, pair) => ("cancel", pair),
                _ => panic!("edit action"),
            };
            UiEvent::Write {
                key: key.into(),
                value: WriteValue::Point(Pt { x, y }),
            }
        },
    )
}
