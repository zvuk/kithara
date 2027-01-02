//! The neutral input model and every recognizer, driven through the public API.

use kithara_ui_draw::Rect;

mod carry;
mod click;
mod crossing;
mod cursor;
mod curve;
mod double_click;
#[cfg(feature = "iced")]
mod iced;
mod input;
mod item;
#[cfg(feature = "masonry")]
mod masonry;
mod outcome;
mod pointer;
mod press;
mod scalar;
mod span;
mod stepper;

fn area(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect { x, y, w, h }
}
