use std::{
    fmt::Display,
    fs::create_dir_all,
    ops::Range,
    path::{Path, PathBuf},
};

use kurbo::Rect;
use num_traits::cast::AsPrimitive;

use super::{Geometry, Stage, write_png};

/// A rectangle of one photograph, in that photograph's own pixels.
///
/// A caller builds one to say which part of a frame a picture is cut from, so
/// its fields stay open.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Region {
    pub height: u32,
    pub width: u32,
    pub x: u32,
    pub y: u32,
}

impl Region {
    /// The pixels a rectangle laid out in points covers in a photograph taken
    /// at this scale.
    ///
    /// # Errors
    /// Refuses rectangles starting before the frame or covering zero pixels.
    /// Clamping them would photograph the wrong area under the control's name.
    pub fn of(rect: Rect, scale: f64) -> Result<Self, String> {
        if rect.x0 < 0.0 || rect.y0 < 0.0 {
            return Err(format!(
                "a control at {},{} is laid out before the frame begins",
                rect.x0, rect.y0
            ));
        }
        if rect.width() <= 0.0 || rect.height() <= 0.0 {
            return Err(format!(
                "a control of {}x{} points covers nothing",
                rect.width(),
                rect.height()
            ));
        }
        let pixels = |points: f64| -> u32 { (points * scale).round().as_() };
        Ok(Self {
            height: pixels(rect.height()),
            width: pixels(rect.width()),
            x: pixels(rect.x0),
            y: pixels(rect.y0),
        })
    }

    /// Where each row of this region sits in the pixels of that frame.
    ///
    /// # Errors
    /// Refuses empty, out-of-frame, or under-filled regions. Regions are never
    /// clipped to fit: a cropped image is not a picture of the control.
    fn rows(
        self,
        frame: Geometry,
        pixels: &[u8],
    ) -> Result<impl Iterator<Item = Range<usize>>, String> {
        /// How many bytes one pixel of a photograph carries.
        const CHANNELS: usize = 4;

        if self.width == 0 || self.height == 0 {
            return Err(format!(
                "a region of {}x{} pixels photographs nothing",
                self.width, self.height
            ));
        }
        let corner = self
            .x
            .checked_add(self.width)
            .zip(self.y.checked_add(self.height));
        let Some((_, bottom)) =
            corner.filter(|&(right, bottom)| right <= frame.width && bottom <= frame.height)
        else {
            return Err(format!(
                "a region of {}x{} at {},{} leaves the {}x{} frame",
                self.width, self.height, self.x, self.y, frame.width, frame.height
            ));
        };
        let stride = AsPrimitive::<usize>::as_(frame.width) * CHANNELS;
        let filled = stride * AsPrimitive::<usize>::as_(frame.height);
        if pixels.len() != filled {
            return Err(format!(
                "a {}x{} frame is {filled} bytes, got {}",
                frame.width,
                frame.height,
                pixels.len()
            ));
        }
        let width = AsPrimitive::<usize>::as_(self.width) * CHANNELS;
        let start = AsPrimitive::<usize>::as_(self.x) * CHANNELS;
        let rows = AsPrimitive::<usize>::as_(self.y)..AsPrimitive::<usize>::as_(bottom);
        Ok(rows.map(move |row| {
            let from = row * stride + start;
            from..from + width
        }))
    }
}

/// What a stage answers when it knows where the controls it drew ended up.
///
/// Only retained hosts can answer. Immediate hosts forget their tree each
/// draw and never name it. This stays separate from [`Stage`] so stateless
/// hosts do not implement it.
pub trait Locate {
    /// Logical-point layout box for the control at this document path, or
    /// `None` if the open page draws none.
    fn locate(&self, path: &str) -> Option<Rect>;
}

/// Photographs one control of one page into a directory, answering with the
/// file written.
///
/// One picture, not a set. Sets share one geometry across pages, but a
/// control moves per page, leaving no common frame to record.
///
/// # Errors
/// Fails if creating the directory fails, opening or drawing fails, the path
/// is absent, or cutting the control region fails.
pub fn shoot_part<S>(
    stage: &mut S,
    page: &S::Page,
    path: &str,
    dir: &Path,
) -> Result<PathBuf, String>
where
    S: Stage + Locate,
    S::Page: Display,
{
    create_dir_all(dir).map_err(|error| format!("create {}: {error}", dir.display()))?;
    stage.turn(page)?;
    let frame = stage.geometry();
    let rect = stage
        .locate(path)
        .ok_or_else(|| format!("{page} draws no control at {path}"))?;
    let region = Region::of(rect, frame.scale)?;
    let file = dir.join(part_file(page, path));
    let pixels = stage.shoot()?;
    let rows = region.rows(frame, pixels)?;
    write_png(
        &file,
        region.width,
        region.height,
        rows.map(|row| &pixels[row]),
    )?;
    Ok(file)
}

/// Where a photograph of one control lands: the page it was drawn on and the
/// control's own path, whose separators a file name cannot carry.
pub fn part_file<Page: Display>(page: &Page, path: &str) -> String {
    let control: String = path
        .chars()
        .map(|char| {
            if char.is_ascii_alphanumeric() {
                char
            } else {
                '-'
            }
        })
        .collect();
    format!("{page}-{control}.png")
}
