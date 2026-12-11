pub mod diff;
mod film;
mod geometry;
mod part;
mod set;
mod stage;

pub use film::{Film, page_file};
pub use geometry::{Geometry, read_geometry, write_geometry, write_png};
pub use part::{Locate, Region, part_file, shoot_part};
pub use set::shoot_set;
pub use stage::Stage;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
