use std::time::Duration;

use crate::{
    draw::{DrawListBuilder, Rect, Rgba},
    interact::ScrollAxis,
};

/// How long the thumb stays drawn after the offset last changed.
const LINGER: Duration = Duration::from_millis(800);
/// How long the thumb takes to leave once it stops being drawn in full.
const FADE: Duration = Duration::from_millis(150);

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
    /// The share of the thumb's colour to draw: all of it while the list is in
    /// use, none once it has been idle past the fade.
    pub(crate) fn opacity(self) -> f32 {
        if self.held || self.over {
            return 1.0;
        }
        match self.since_scroll {
            Some(idle) if idle <= LINGER => 1.0,
            Some(idle) if idle < LINGER + FADE => {
                1.0 - (idle - LINGER).as_secs_f32() / FADE.as_secs_f32()
            }
            _ => 0.0,
        }
    }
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
    let (content, viewport) = extents;
    let maximum = (content - viewport).max(0.0);
    let opacity = usage.opacity();
    if viewport <= 0.0 || maximum <= 0.0 || opacity <= 0.0 {
        return;
    }
    let track_extent = match axis {
        ScrollAxis::Horizontal => track.w,
        ScrollAxis::Vertical => track.h,
    };
    let thumb_extent = (track_extent * viewport / content)
        .max(thickness)
        .min(track_extent);
    let travel = offset.clamp(0.0, maximum) / maximum * (track_extent - thumb_extent);
    let thumb = match axis {
        ScrollAxis::Horizontal => Rect {
            w: thumb_extent,
            x: track.x + travel,
            ..track
        },
        ScrollAxis::Vertical => Rect {
            h: thumb_extent,
            y: track.y + travel,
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

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::draw::DrawCmd;

    const TRACK: Rect = Rect {
        h: 100.0,
        w: 4.0,
        x: 96.0,
        y: 0.0,
    };

    const COLOR: Rgba = Rgba {
        a: 1.0,
        b: 0.5,
        g: 0.5,
        r: 0.5,
    };

    fn drawn(usage: ThumbUse, content: f32) -> Vec<DrawCmd> {
        let mut list = DrawListBuilder::default();
        paint(
            &mut list,
            TRACK,
            ScrollAxis::Vertical,
            (content, 100.0),
            0.0,
            (4.0, COLOR, usage),
        );
        list.finish().commands().to_vec()
    }

    fn since(ms: u64) -> ThumbUse {
        ThumbUse {
            since_scroll: Some(Duration::from_millis(ms)),
            ..ThumbUse::default()
        }
    }

    #[kithara::test]
    fn scroll_thumb_is_hidden_with_the_pointer_away_and_no_recent_scroll() {
        assert!(drawn(ThumbUse::default(), 400.0).is_empty());
        assert!(drawn(since(2_000), 400.0).is_empty());
    }

    #[kithara::test]
    fn scroll_thumb_shows_with_the_pointer_inside() {
        let usage = ThumbUse {
            over: true,
            ..ThumbUse::default()
        };
        assert_eq!(drawn(usage, 400.0).len(), 1);
    }

    #[kithara::test]
    fn scroll_thumb_shows_for_800ms_after_an_offset_change_then_fades() {
        assert_eq!(drawn(since(800), 400.0).len(), 1);
        assert!(since(875).opacity() > 0.0 && since(875).opacity() < 1.0);
        assert!(drawn(since(950), 400.0).is_empty());
    }

    #[kithara::test]
    fn scroll_thumb_shows_while_held_even_with_the_pointer_away() {
        let usage = ThumbUse {
            held: true,
            ..ThumbUse::default()
        };
        assert_eq!(drawn(usage, 400.0).len(), 1);
    }

    #[kithara::test]
    fn scroll_thumb_is_absent_when_the_rows_fit_even_under_the_pointer() {
        let usage = ThumbUse {
            over: true,
            held: true,
            since_scroll: Some(Duration::ZERO),
        };
        assert!(drawn(usage, 100.0).is_empty());
    }

    #[kithara::test]
    fn scroll_thumb_draws_no_rail_in_any_state() {
        for usage in [
            ThumbUse::default(),
            since(100),
            ThumbUse {
                over: true,
                ..ThumbUse::default()
            },
        ] {
            assert!(drawn(usage, 400.0).len() <= 1);
        }
    }
}
