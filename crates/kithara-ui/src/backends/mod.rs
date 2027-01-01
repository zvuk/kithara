#[cfg(all(test, feature = "masonry"))]
pub(crate) mod conformance;
#[cfg(feature = "iced")]
mod geometry;
#[cfg(feature = "iced")]
mod iced_canvas;
#[cfg(feature = "masonry")]
mod image;
#[cfg(feature = "iced")]
mod linear;
#[cfg(all(test, feature = "masonry"))]
mod lottie;
#[cfg(all(
    feature = "masonry",
    any(test, feature = "capture", feature = "capture-masonry")
))]
mod offscreen;
#[cfg(all(
    feature = "masonry",
    any(test, feature = "capture", feature = "capture-masonry")
))]
mod readback;
#[cfg(any(feature = "iced", feature = "vello"))]
pub(crate) mod uploads;
#[cfg(feature = "vello")]
mod vello;

#[cfg(feature = "iced")]
pub(crate) use geometry::{LinearGeometry, finish};
#[cfg(feature = "iced")]
pub(crate) use iced_canvas::{
    font, layer_ranges, path, rect_rectangle, replay_ordered, replay_slice_ordered_in,
};
#[cfg(feature = "masonry")]
pub(crate) use image::VelloImageBackend;
#[cfg(all(
    feature = "masonry",
    any(test, feature = "capture", feature = "capture-masonry")
))]
pub(crate) use offscreen::{PassSize, area_renderer, request_device};
#[cfg(all(
    feature = "masonry",
    any(feature = "capture", feature = "capture-masonry")
))]
pub(crate) use offscreen::{RenderPassSpec, TargetSpec, create_target, render_wgpu_pass};
#[cfg(all(test, feature = "masonry"))]
pub(crate) use offscreen::{SceneRgbaSpec, render_scene_rgba};
#[cfg(all(
    feature = "masonry",
    any(test, feature = "capture", feature = "capture-masonry")
))]
pub(crate) use readback::{read_back, vello_instance};
#[cfg(feature = "masonry")]
pub(crate) use vello::affine;
#[cfg(feature = "vello")]
pub use vello::{VelloBackend, paint_color};

#[cfg(all(test, feature = "capture", feature = "masonry"))]
mod group_tests;
#[cfg(feature = "iced")]
pub(crate) mod iced_group;
