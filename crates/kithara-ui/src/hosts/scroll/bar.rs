use crate::{
    atoms::scroll_thumb::ThumbUse,
    draw::{DrawListBuilder, Pt, Rect, Rgba},
    interact::Hit,
    render::Skin,
    skin::ScrollStyle,
};

/// A viewport thumb's appearance, resolved once from the skin. Hosts without a
/// skin at paint time still draw the same bar.
#[derive(Clone, Copy)]
pub(crate) struct Bar {
    ticks: Option<Ticks>,
    thumb_color: Rgba,
    /// The room above and below the track.
    inset: f32,
    /// The strip at an edge of the window that takes the pointer.
    lane: f32,
    /// The room between the track and the side edge of the window.
    margin: f32,
    min_length: f32,
    width: f32,
}

/// The ticks of a rack's rails.
#[derive(Clone, Copy)]
struct Ticks {
    color: Rgba,
    height: f32,
    step: f32,
}

impl Bar {
    pub(crate) fn new(skin: &Skin) -> Self {
        let scroll = skin.scroll;
        let rack = scroll.rack;
        match scroll.style {
            ScrollStyle::Plain => Self {
                ticks: None,
                thumb_color: skin.rgba(scroll.thumb),
                inset: scroll.inset,
                lane: (scroll.width + scroll.inset * 2.0).max(8.0),
                margin: scroll.inset,
                min_length: scroll.min_length,
                width: scroll.width,
            },
            ScrollStyle::Rack => Self {
                ticks: Some(Ticks {
                    color: skin.rgba(rack.tick),
                    height: rack.tick_height,
                    step: rack.tick_step.max(1.0),
                }),
                thumb_color: skin.rgba(rack.thumb),
                inset: 0.0,
                lane: rack.lane,
                margin: ((rack.lane - rack.tick_width) / 2.0).max(0.0).round(),
                min_length: rack.min_length,
                width: rack.tick_width,
            },
        }
    }

    /// Whether this bar is a rack: a fixed rail over each side edge.
    pub(crate) const fn rack(self) -> bool {
        self.ticks.is_some()
    }

    /// Draws the indicator. A plain bar draws the thumb over the right edge
    /// of `bounds` while the window is in use. A rack draws its ticks always,
    /// and lights the ones under the thumb while content is hidden. The thumb
    /// covers `share` of the track, positioned `at` along the remaining travel.
    ///
    /// Both hosts use whole pixel rows. Rasterisers agree on pixel-aligned
    /// rectangles, not on rectangles that stop mid-row.
    pub(super) fn draw(
        self,
        bounds: Rect,
        position: Option<(f32, f32)>,
        usage: ThumbUse,
        list: &mut DrawListBuilder,
    ) {
        if let Some(ticks) = self.ticks {
            self.draw_rails(bounds, ticks, position, list);
            return;
        }
        let Some((share, at)) = position else {
            return;
        };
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

    /// Both rails share one column of ticks and one thumb, so the two
    /// indicators match after rounding. The ticks stay fixed, and the thumb
    /// colours the part of them that it covers.
    fn draw_rails(
        self,
        bounds: Rect,
        ticks: Ticks,
        position: Option<(f32, f32)>,
        list: &mut DrawListBuilder,
    ) {
        let right = self.track(bounds);
        if right.w <= 0.0 || right.h <= 0.0 {
            return;
        }
        let left = (bounds.x + self.margin).round();
        let thumb = position
            .and_then(|(share, at)| self.geometry(bounds, share, at))
            .map(|(_, thumb)| (thumb.y, thumb.y + thumb.h));
        let room = right.y + right.h - ticks.height;
        let rows = std::iter::successors(Some(right.y), |y| Some(y + ticks.step));
        for top in rows.map(f32::round).take_while(|y| *y <= room) {
            let bottom = top + ticks.height;
            let mut tick = |top: f32, bottom: f32, color| {
                for x in [left, right.x] {
                    let row = Rect {
                        x,
                        y: top,
                        h: bottom - top,
                        ..right
                    };
                    list.fill_rect(row, color);
                }
            };
            tick(top, bottom, ticks.color);
            if let Some((start, end)) = thumb
                && start < bottom
                && top < end
            {
                tick(top.max(start), bottom.min(end), self.thumb_color);
            }
        }
    }

    /// The right track and the thumb on it, whole rows, or `None` for a bar
    /// with no width or no room. A rack's left thumb has the same rows.
    pub(super) fn geometry(self, bounds: Rect, share: f32, at: f32) -> Option<(Rect, Rect)> {
        let track = self.track(bounds);
        if track.w <= 0.0 || track.h <= 0.0 {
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

    /// Whether `point` is on a strip the pointer can press to take the thumb.
    /// A strip is wider than the thumb itself, which is only a few pixels
    /// across. A rack has one strip over each side edge.
    pub(super) fn on_rail(self, bounds: Rect, point: Pt) -> bool {
        point.x >= bounds.x + bounds.w - self.lane || point.x < bounds.x + self.rail()
    }

    /// The strip along each side edge that a rail takes from the content under
    /// it. A plain bar takes none.
    pub(crate) fn rail(self) -> f32 {
        if self.rack() { self.lane } else { 0.0 }
    }

    /// Whether the pointer is on a rail of a rack. The content there hears no
    /// press and no wheel.
    pub(crate) fn covers(self, hit: &Hit) -> bool {
        self.rack()
            && hit
                .inside()
                .is_some_and(|point| self.on_rail(hit.area(), point))
    }

    /// The track sits inside its window like a frame side. A bar centred on the
    /// edge would spill half its width onto neighbouring content.
    fn track(self, bounds: Rect) -> Rect {
        Rect {
            x: (bounds.x + bounds.w - self.width - self.margin).round(),
            y: (bounds.y + self.inset).round(),
            w: self.width,
            h: (bounds.h - self.inset - self.inset).max(0.0).round(),
        }
    }
}
