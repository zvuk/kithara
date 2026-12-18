use crate::{
    atoms::scroll_thumb::ThumbUse,
    draw::{DrawListBuilder, Rect, Rgba},
    render::Skin,
};

/// What a viewport's thumb looks like, resolved once from the skin so a
/// host that has no skin at paint time still draws the same bar.
#[derive(Clone, Copy)]
pub(crate) struct Bar {
    thumb_color: Rgba,
    inset: f32,
    min_length: f32,
    width: f32,
}

impl Bar {
    pub(crate) fn new(skin: &Skin) -> Self {
        let scroll = skin.scroll;
        Self {
            inset: scroll.inset,
            min_length: scroll.min_length,
            thumb_color: skin.rgba(scroll.thumb),
            width: scroll.width,
        }
    }

    /// Draws the bar over the right edge of `bounds`: a thumb covering `share`
    /// of the track, `at` of the way down whatever the track leaves it.
    ///
    /// Whole rows on both hosts: two rasterisers agree about a rectangle that
    /// starts and ends on a pixel, and need not about one that stops halfway
    /// through a row.
    pub(super) fn draw(
        self,
        bounds: Rect,
        (share, at): (f32, f32),
        usage: ThumbUse,
        list: &mut DrawListBuilder,
    ) {
        let opacity = usage.opacity();
        if opacity <= 0.0 {
            return;
        }
        let Some((_, thumb)) = self.geometry(bounds, share, at) else {
            return;
        };
        list.fill_rect(
            thumb,
            Rgba {
                a: self.thumb_color.a * opacity,
                ..self.thumb_color
            },
        );
    }

    /// The track and the thumb on it, whole rows, or `None` for a bar with no
    /// width or no room.
    pub(super) fn geometry(self, bounds: Rect, share: f32, at: f32) -> Option<(Rect, Rect)> {
        let track = self.track(bounds);
        if self.width <= 0.0 || track.h <= 0.0 {
            return None;
        }
        let length = (track.h * share).max(self.min_length).min(track.h).round();
        let thumb = Rect {
            y: (track.y + (track.h - length) * at).round(),
            h: length,
            ..track
        };
        Some((track, thumb))
    }

    /// Where the strip the pointer may press to take the thumb starts: wider
    /// than the thumb itself, which is only a few pixels across.
    pub(super) fn lane_start(self, bounds: Rect) -> f32 {
        bounds.x + bounds.w - (self.width + self.inset * 2.0).max(8.0)
    }

    /// The track hangs inside the window it belongs to, the way a frame side
    /// does: a bar centred on the edge would put half of itself outside the
    /// window, on whatever is drawn beside it.
    fn track(self, bounds: Rect) -> Rect {
        Rect {
            x: (bounds.x + bounds.w - self.width - self.inset).round(),
            y: (bounds.y + self.inset).round(),
            w: self.width,
            h: (bounds.h - self.inset - self.inset).max(0.0).round(),
        }
    }
}
