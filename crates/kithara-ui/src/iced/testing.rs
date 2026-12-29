//! Test-only renderer construction shared by the Iced host's test suites.

use std::any::Any;

use iced::{
    Event, Pixels, Point, Rectangle, Renderer,
    advanced::widget::{Id, Operation, operation::Focusable},
    keyboard::{
        self, Key, Location, Modifiers,
        key::{Code, Named, Physical},
    },
    touch::{Event as Touch, Finger},
};
use iced_renderer::fallback::Renderer as FallbackRenderer;
use iced_tiny_skia::Renderer as TinySkiaRenderer;

use super::fonts::{SANS, load_once};
use crate::{
    draw::Pt,
    interact::{
        PointerPhase::{self, Cancel, Down, Move, Up},
        ScrollAxis,
    },
    render::{
        Published, ScrollSnap, SnapMode, UiEvent, WriteValue,
        custom::{AxisValue, CustomKinds, PairAction, Size2, Surface, TwoAxis},
    },
};

/// Creates a fresh `TinySkia` renderer with loaded SANS at 14 pixels.
pub(super) fn headless_renderer() -> Renderer {
    load_once().expect("load toolkit fonts");

    FallbackRenderer::Secondary(TinySkiaRenderer::new(SANS, Pixels(14.0)))
}

#[derive(Default)]
pub(super) struct Readings(pub(super) Vec<AxisValue>, pub(super) Vec<Rectangle>);

impl Operation for Readings {
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Any) {
        if let Some(axis) = state.downcast_ref::<AxisValue>() {
            self.0.push(*axis);
        }
    }

    fn focusable(&mut self, _: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
        self.1.push(bounds);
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
    sized_pair(Size2::new(100.0, 100.0), ["X", "Y"])
}

pub(super) fn pair_write(key: &str, x: f32, y: f32) -> Published {
    Published::Host(UiEvent::Write {
        key: key.into(),
        value: WriteValue::Point(Pt { x, y }),
    })
}

pub(super) fn sized_pair(size: Size2, names: [&'static str; 2]) -> CustomKinds {
    CustomKinds::default().with(
        "pair",
        move || {
            let surface =
                Surface::rectangle(size, [5.0; 4], Size2::new(10.0, 10.0)).expect("surface");
            TwoAxis::new(7, names, [0.5; 2], 0.25, surface).expect("pair")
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

pub(super) fn snap(keys: Vec<u64>) -> ScrollSnap {
    ScrollSnap::builder()
        .axis(ScrollAxis::Horizontal)
        .snap(SnapMode::Page)
        .keys(keys)
        .build()
}

pub(super) fn touch(id: u64, phase: PointerPhase, position: Point) -> Event {
    let id = Finger(id);
    Event::Touch(match phase {
        Down => Touch::FingerPressed { id, position },
        Up => Touch::FingerLifted { id, position },
        Move => Touch::FingerMoved { id, position },
        Cancel => Touch::FingerLost { id, position },
        _ => panic!("pointer phase"),
    })
}
