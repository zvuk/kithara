use kithara_platform::time::Duration;

use crate::{
    consts::{SCROLL_THUMB_FADE, SCROLL_THUMB_LINGER},
    draw::{DrawListBuilder, Rect, Rgba},
    interact::ScrollAxis,
};

/// What a list's use says about its scroll thumb: whether the pointer is over
/// the list, whether the thumb is held, and how long ago the offset last
/// changed.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ThumbUse {
    pub(crate) held: bool,
    pub(crate) over: bool,
    pub(crate) since_scroll: Option<Duration>,
}

impl ThumbUse {
    /// What two axes of one list say together: either's use is the list's.
    pub(crate) fn or(self, other: Self) -> Self {
        Self {
            held: self.held || other.held,
            over: self.over || other.over,
            since_scroll: match (self.since_scroll, other.since_scroll) {
                (Some(left), Some(right)) => Some(left.min(right)),
                (left, right) => left.or(right),
            },
        }
    }

    /// Whether the thumb is held or still inside its linger and fade, which is
    /// when the list has to keep repainting without any input.
    pub(crate) fn animating(self) -> bool {
        self.held
            || self
                .since_scroll
                .is_some_and(|idle| idle < SCROLL_THUMB_LINGER + SCROLL_THUMB_FADE)
    }

    /// The share of the thumb's colour to draw: all of it while the list is in
    /// use, none once it has been idle past the fade.
    pub(crate) fn opacity(self) -> f32 {
        if self.held || self.over {
            return 1.0;
        }
        match self.since_scroll {
            Some(idle) if idle <= SCROLL_THUMB_LINGER => 1.0,
            Some(idle) if idle < SCROLL_THUMB_LINGER + SCROLL_THUMB_FADE => {
                1.0 - (idle - SCROLL_THUMB_LINGER).as_secs_f32() / SCROLL_THUMB_FADE.as_secs_f32()
            }
            _ => 0.0,
        }
    }
}

/// Where the thumb sits along a track of `track` pixels: its start and its
/// length, never shorter than `minimum`. `None` when the content fits.
pub(crate) fn span(
    track: f32,
    (content, viewport): (f32, f32),
    offset: f32,
    minimum: f32,
) -> Option<(f32, f32)> {
    let maximum = (content - viewport).max(0.0);
    if viewport <= 0.0 || maximum <= 0.0 || track <= 0.0 {
        return None;
    }
    let length = (track * viewport / content).max(minimum).min(track);
    let start = offset.clamp(0.0, maximum) / maximum * (track - length);
    Some((start, length))
}

/// Draws the thumb over `track`, the strip it travels along, and nothing else:
/// no rail, and nothing when the content fits or the list is idle.
pub(crate) fn paint(
    list: &mut DrawListBuilder,
    track: Rect,
    axis: ScrollAxis,
    extents: (f32, f32),
    offset: f32,
    (thickness, color, usage): (f32, Rgba, ThumbUse),
) {
    let opacity = usage.opacity();
    if opacity <= 0.0 {
        return;
    }
    let track_extent = match axis {
        ScrollAxis::Horizontal => track.w,
        ScrollAxis::Vertical => track.h,
    };
    let Some((start, length)) = span(track_extent, extents, offset, thickness) else {
        return;
    };
    let thumb = match axis {
        ScrollAxis::Horizontal => Rect {
            w: length,
            x: track.x + start,
            ..track
        },
        ScrollAxis::Vertical => Rect {
            h: length,
            y: track.y + start,
            ..track
        },
    };
    list.fill_rect(
        thumb,
        Rgba {
            a: color.a * opacity,
            ..color
        },
    );
}
