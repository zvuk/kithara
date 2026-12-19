use kithara_platform::time::Instant;

use super::Bar;
use crate::{
    atoms::scroll_thumb::ThumbUse,
    draw::{DrawListBuilder, Rect},
    interact::{Hit, Input, PointerInput, PointerPhase, recognizers::wheel},
};

mod consts {
    /// How far one wheel detent moves the content. A viewport of rows is read by
    /// the row, so a detent is worth about one of them rather than a page.
    pub(super) const STEP: f32 = 40.0;
}

/// A thumb held by the pointer: where the pointer pressed, the offset then,
/// and how much offset one pixel of travel is worth.
#[derive(Clone, Copy)]
struct Grab {
    offset: f32,
    origin: f32,
    scale: f32,
}

/// A bounded window over content taller than itself.
///
/// The host owns the offset, not the document. The document declares the
/// window, and layout determines how far content can travel. Both hosts keep one
/// instance so wheel distance and scrollbar drawing match.
#[derive(Default)]
pub(crate) struct Window {
    accum: f32,
    content: f32,
    extent: f32,
    grab: Option<Grab>,
    moved: Option<Instant>,
    offset: f32,
}

impl Window {
    pub(crate) const fn new() -> Self {
        Self {
            accum: 0.0,
            content: 0.0,
            extent: 0.0,
            grab: None,
            moved: None,
            offset: 0.0,
        }
    }

    /// Thumb use state: whether the pointer hovers over it and time since the
    /// last scroll. Time drops after fade so idle windows read identically.
    pub(crate) fn thumb_use(&self, over: bool, now: Instant) -> ThumbUse {
        let usage = ThumbUse {
            held: self.grab.is_some(),
            over,
            since_scroll: self.moved.map(|moved| now.saturating_duration_since(moved)),
        };
        if usage.animating() {
            usage
        } else {
            ThumbUse {
                since_scroll: None,
                ..usage
            }
        }
    }

    /// Draws the thumb over the window's own right edge, only while the window
    /// is in use.
    ///
    /// A window with nothing hidden below draws nothing. A full-height thumb
    /// shows no travel and would add a bar beside static content.
    pub(crate) fn indicate(
        &self,
        bounds: Rect,
        (bar, over): (Bar, bool),
        list: &mut DrawListBuilder,
    ) {
        let travel = self.travel();
        if travel <= 0.0 {
            return;
        }
        bar.draw(
            bounds,
            (self.extent / self.content, self.offset / travel),
            self.thumb_use(over, Instant::now()),
            list,
        );
    }

    /// Whether the thumb is held by the pointer.
    #[cfg(any(feature = "masonry", test))]
    pub(crate) const fn held(&self) -> bool {
        self.grab.is_some()
    }

    /// Takes the pointer for a thumb drag: pressing the thumb's lane holds it,
    /// moving scrolls in proportion wherever the pointer is, releasing lets go.
    /// Answers whether the input was this window's.
    pub(crate) fn pointer(&mut self, input: Input<'_>, hit: &Hit, bar: Bar) -> bool {
        let Input::Pointer(pointer) = input else {
            return false;
        };
        match pointer.phase {
            PointerPhase::Down if pointer.presses_primary() => self.press(pointer, hit, bar),
            PointerPhase::Move | PointerPhase::MoveLongPress => {
                let (Some(grab), Some(at)) = (self.grab, pointer.at) else {
                    return false;
                };
                self.move_to(grab.offset + (at.y - grab.origin) * grab.scale);
                true
            }
            PointerPhase::Up | PointerPhase::Cancel | PointerPhase::DoubleClick => {
                self.grab.take().is_some()
            }
            PointerPhase::Down | PointerPhase::Leave | PointerPhase::LongPress => false,
        }
    }

    fn move_to(&mut self, offset: f32) {
        let next = offset.clamp(0.0, self.travel());
        if next != self.offset {
            self.offset = next;
            self.moved = Some(Instant::now());
        }
    }

    fn press(&mut self, pointer: PointerInput, hit: &Hit, bar: Bar) -> bool {
        let travel = self.travel();
        let (Some(point), Some(at)) = (hit.inside(), pointer.at) else {
            return false;
        };
        let area = hit.area();
        if travel <= 0.0 || point.x < bar.lane_start(area) {
            return false;
        }
        let Some((track, thumb)) =
            bar.geometry(area, self.extent / self.content, self.offset / travel)
        else {
            return false;
        };
        let room = track.h - thumb.h;
        if room <= 0.0 {
            return false;
        }
        let scale = travel / room;
        if point.y < thumb.y || point.y > thumb.y + thumb.h {
            self.move_to((point.y - thumb.h / 2.0 - track.y).clamp(0.0, room) * scale);
        }
        self.grab = Some(Grab {
            offset: self.offset,
            origin: at.y,
            scale,
        });
        true
    }

    /// Takes the measured content and window, and answers where the content
    /// now starts. A window that grew past the end of the travel pulls the
    /// content back down with it rather than leaving blank space below.
    pub(crate) fn measured(&mut self, content: f32, extent: f32) -> f32 {
        self.content = content;
        self.extent = extent;
        self.offset = self.offset.clamp(0.0, self.travel());
        self.offset
    }

    const fn travel(&self) -> f32 {
        let travel = self.content - self.extent;
        if travel > 0.0 { travel } else { 0.0 }
    }

    /// Moves the window and reports whether it moved.
    ///
    /// Wheel events at travel limits are not consumed. They pass to the
    /// enclosing viewport instead of stopping at a window that cannot scroll.
    pub(crate) fn wheel(&mut self, input: Input<'_>) -> bool {
        let Input::Wheel(scroll) = input else {
            return false;
        };
        let steps = wheel::steps(&mut self.accum, scroll);
        if steps == 0.0 {
            return false;
        }
        let next = steps
            .mul_add(consts::STEP, self.offset)
            .clamp(0.0, self.travel());
        let moved = std::mem::replace(&mut self.offset, next) != next;
        if moved {
            self.moved = Some(Instant::now());
        }
        moved
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{Bar, Window, consts::STEP};
    use crate::{
        builtin,
        draw::{DrawCmd, DrawListBuilder, Geom, Pt, Rect},
        interact::{Hit, Input, MOUSE, PointerButton, PointerInput, PointerPhase, Scroll},
    };

    fn viewport(content: f32, extent: f32) -> Window {
        let mut view = Window::default();
        view.measured(content, extent);
        view
    }

    fn lines(y: f32) -> Input<'static> {
        Input::Wheel(Scroll::Lines { y, x: 0.0 })
    }

    fn window() -> Rect {
        Rect {
            x: 0.0,
            y: 0.0,
            w: 200.0,
            h: 100.0,
        }
    }

    fn drawn(view: &Window) -> Vec<Rect> {
        let mut list = DrawListBuilder::default();
        view.indicate(window(), (Bar::new(builtin::skin()), true), &mut list);
        list.finish()
            .commands()
            .iter()
            .filter_map(|command| match command {
                DrawCmd::Fill {
                    geom: Geom::Rect(rect),
                    ..
                } => Some(*rect),
                _ => None,
            })
            .collect()
    }

    /// The window walks the content and stops at its end rather than running
    /// past it into blank space.
    #[kithara::test]
    fn the_window_travels_the_overflow_and_clamps_at_both_ends() {
        let mut view = viewport(300.0, 100.0);

        assert!(view.wheel(lines(-1.0)));
        assert_eq!(view.offset, STEP);
        for _ in 0..20 {
            view.wheel(lines(-1.0));
        }
        assert_eq!(view.offset, 200.0, "the last row is the end of the travel");

        for _ in 0..20 {
            view.wheel(lines(1.0));
        }
        assert_eq!(view.offset, 0.0);
    }

    /// A window with nothing hidden below it has no travel, so the wheel is
    /// left for whatever encloses it.
    #[kithara::test]
    fn a_window_taller_than_its_content_answers_no_wheel() {
        let mut view = viewport(80.0, 100.0);

        assert!(!view.wheel(lines(-1.0)));
        assert_eq!(view.offset, 0.0);
    }

    /// At the end of the travel a further wheel the same way is not consumed,
    /// while one back the other way still is.
    #[kithara::test]
    fn the_end_of_travel_releases_the_wheel_in_one_direction_only() {
        let mut view = viewport(140.0, 100.0);
        assert!(view.wheel(lines(-1.0)));

        assert!(!view.wheel(lines(-1.0)), "there is nowhere further to go");
        assert!(view.wheel(lines(1.0)));
    }

    /// A window that grows past its travel end pulls content back down. This
    /// avoids an offset that leaves the last row above the bottom edge.
    #[kithara::test]
    fn a_window_that_grew_pulls_the_content_back_to_the_end_of_the_travel() {
        let mut view = viewport(300.0, 100.0);
        for _ in 0..20 {
            view.wheel(lines(-1.0));
        }

        assert_eq!(view.measured(300.0, 250.0), 50.0);
    }

    fn track() -> Rect {
        let Some((track, _)) = Bar::new(builtin::skin()).geometry(window(), 1.0, 0.0) else {
            panic!("test window has room for a scroll track");
        };
        track
    }

    #[kithara::test]
    fn a_window_with_nothing_hidden_draws_no_indicator() {
        assert!(drawn(&viewport(80.0, 100.0)).is_empty());
    }

    #[kithara::test]
    fn an_overflowing_window_draws_only_a_thumb() {
        assert_eq!(drawn(&viewport(300.0, 100.0)).len(), 1);
    }

    /// The thumb says how much of the content the window shows: a third of it
    /// here, so a third of the track.
    #[kithara::test]
    fn the_thumb_is_the_visible_share_of_the_track() {
        let drawn = drawn(&viewport(300.0, 100.0));
        let [thumb] = drawn.as_slice() else {
            panic!("an overflowing window draws only a thumb: {drawn:?}");
        };

        assert_eq!(thumb.h, (track().h / 3.0).round());
    }

    #[kithara::test]
    fn the_thumb_starts_at_the_top_of_the_track_before_any_wheel() {
        let drawn = drawn(&viewport(300.0, 100.0));
        let [thumb] = drawn.as_slice() else {
            panic!("an overflowing window draws only a thumb: {drawn:?}");
        };

        assert_eq!(thumb.y, track().y);
    }

    /// At the end of travel, the thumb reaches its track end. The bar reads as
    /// finished rather than nearly finished.
    #[kithara::test]
    fn the_thumb_ends_with_the_travel() {
        let mut view = viewport(300.0, 100.0);
        for _ in 0..20 {
            view.wheel(lines(-1.0));
        }

        let drawn = drawn(&view);
        let [thumb] = drawn.as_slice() else {
            panic!("an overflowing window draws only a thumb: {drawn:?}");
        };
        let track = track();

        assert_eq!(thumb.y + thumb.h, track.y + track.h);
    }

    /// The thumb sits inside its window like a frame side. A bar centred on the
    /// right edge would spill half its width onto neighbouring content.
    #[kithara::test]
    fn the_thumb_hangs_inside_the_window() {
        let drawn = drawn(&viewport(300.0, 100.0));
        let [thumb] = drawn.as_slice() else {
            panic!("an overflowing window draws only a thumb: {drawn:?}");
        };
        let window = window();

        assert!(thumb.x + thumb.w <= window.x + window.w);
    }

    fn press(phase: PointerPhase, x: f32, y: f32) -> Input<'static> {
        Input::Pointer(PointerInput::new(
            MOUSE,
            Some(PointerButton::Primary),
            phase,
            Some(Pt { x, y }),
            1,
        ))
    }

    #[kithara::test]
    fn the_thumb_can_be_held_dragged_and_let_go() {
        let mut view = viewport(400.0, 100.0);
        let bar = Bar::new(builtin::skin());
        let hit = Hit::new(Some(Pt { x: 197.0, y: 5.0 }), window());

        assert!(view.pointer(press(PointerPhase::Down, 197.0, 5.0), &hit, bar));
        assert!(view.held());
        assert!(view.pointer(press(PointerPhase::Move, 197.0, 15.0), &hit, bar));
        assert!(view.measured(400.0, 100.0) > 0.0);
        assert!(view.pointer(press(PointerPhase::Up, 197.0, 15.0), &hit, bar));
        assert!(!view.held());
    }

    #[kithara::test]
    fn a_press_away_from_the_lane_leaves_the_window_alone() {
        let mut view = viewport(400.0, 100.0);
        let hit = Hit::new(Some(Pt { x: 50.0, y: 5.0 }), window());

        assert!(!view.pointer(
            press(PointerPhase::Down, 50.0, 5.0),
            &hit,
            Bar::new(builtin::skin())
        ));
        assert!(!view.held());
    }
}
