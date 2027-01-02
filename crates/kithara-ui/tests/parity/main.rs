#![cfg(feature = "render")]

//! The two hosts laid out, drawn and driven side by side, through the public
//! API.

#[cfg(all(feature = "masonry", feature = "capture"))]
mod artwork;
#[cfg(all(feature = "masonry", feature = "capture"))]
mod census;
#[cfg(all(feature = "masonry", feature = "capture"))]
mod context;
#[cfg(all(feature = "masonry", feature = "capture"))]
#[path = "../support/context.rs"]
mod context_fixture;
#[cfg(all(feature = "masonry", feature = "capture"))]
mod curved_press;
#[cfg(all(feature = "masonry", feature = "capture"))]
mod immediate;
#[cfg(feature = "iced")]
mod layout;
#[cfg(all(feature = "masonry", feature = "capture"))]
#[path = "../support/press.rs"]
mod press_fixture;
#[cfg(all(feature = "masonry", feature = "capture"))]
mod scroll;
#[cfg(all(feature = "masonry", feature = "capture"))]
mod shared;
mod two_axis;
#[cfg(all(feature = "masonry", feature = "capture"))]
mod used;

#[cfg(all(
    feature = "masonry",
    any(feature = "capture", feature = "capture-masonry")
))]
mod stateful;

#[cfg(all(feature = "masonry", feature = "capture"))]
mod transitions;
