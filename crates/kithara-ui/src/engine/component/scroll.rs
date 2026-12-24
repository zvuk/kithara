use kithara_platform::time::Instant;
use num_traits::ToPrimitive;

use super::retained::Component;
use crate::{
    atoms::scroll_thumb::{self, ThumbUse},
    draw::{Pt, Rect},
    engine::model::{EngineEvent, Kind, ScrollConfig},
    interact::{
        CursorShape, Hit, Input, Outcome, PointerInput, PointerPhase, Scroll, ScrollAxis,
        recognizers::click,
    },
};

/// A thumb held by the pointer. Records the press position on the axis, the
/// offset then, and offset pixels per pixel of travel.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Grab {
    offset: f32,
    origin: f32,
    scale: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct ScrollState {
    config: ScrollConfig,
    grab: Option<Grab>,
    moved: Option<Instant>,
    pub(crate) offset: f32,
    viewport_extent: f32,
}

impl Default for ScrollState {
    fn default() -> Self {
        Self::new(ScrollConfig::plain(ScrollAxis::Vertical, 0.0))
    }
}

impl ScrollState {
    pub(crate) const fn new(config: ScrollConfig) -> Self {
        Self {
            config,
            grab: None,
            moved: None,
            offset: 0.0,
            viewport_extent: 0.0,
        }
    }

    fn clamp_offset(&mut self) {
        self.offset = self.offset.clamp(0.0, self.max_offset());
    }

    pub(crate) fn handle(&mut self, input: Input<'_>, hit: &Hit) -> Outcome<usize> {
        self.handle_at(input, hit, Instant::now())
    }

    pub(crate) fn handle_at(
        &mut self,
        input: Input<'_>,
        hit: &Hit,
        now: Instant,
    ) -> Outcome<usize> {
        if let Input::Wheel(scroll) = input {
            return self.wheel(scroll, hit, now);
        }
        if let Input::Pointer(pointer) = input
            && let Some(outcome) = self.thumb_input(pointer, hit, now)
        {
            return outcome;
        }
        if click::on_input(input, hit) == Outcome::IGNORED {
            return Outcome::IGNORED;
        }
        self.row_at(hit).map_or(Outcome::IGNORED, Outcome::set)
    }

    /// Whether the thumb is held by the pointer.
    pub(crate) const fn held(&self) -> bool {
        self.grab.is_some()
    }

    /// What this list's use says about its thumb at `now`. Elapsed time since
    /// the last offset change drops after fade, so idle lists read the same.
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

    pub(crate) fn max_offset(&self) -> f32 {
        (self.config.content_extent().max(0.0) - self.viewport_extent).max(0.0)
    }

    pub(crate) fn reconcile(&mut self, config: ScrollConfig) {
        self.config = config;
        self.clamp_offset();
    }

    fn row_at(&self, hit: &Hit) -> Option<usize> {
        let point = hit.inside()?;
        let items = self.config.item_layout()?;
        if self.config.axis() != ScrollAxis::Vertical || items.extent <= 0.0 || items.size <= 0.0 {
            return None;
        }
        let row_right = hit.area().x + (hit.area().w - items.cross_inset).max(0.0);
        if self.max_offset() > 0.0 && point.x >= row_right {
            return None;
        }
        let y = point.y - hit.area().y + self.offset;
        if y < 0.0 {
            return None;
        }
        let index = (y / items.extent).floor().to_usize()?;
        if index >= items.count || y - index.to_f32()? * items.extent >= items.size {
            return None;
        }
        Some(index)
    }

    fn move_to(&mut self, offset: f32, now: Instant) {
        let next = offset.clamp(0.0, self.max_offset());
        if next != self.offset {
            self.offset = next;
            self.moved = Some(now);
        }
    }

    /// Takes the offset an outside owner set, counting it as a scroll.
    pub(crate) fn sync_offset(&mut self, offset: f32) {
        self.move_to(offset, Instant::now());
    }

    fn thumb_input(
        &mut self,
        pointer: PointerInput,
        hit: &Hit,
        now: Instant,
    ) -> Option<Outcome<usize>> {
        match pointer.phase {
            PointerPhase::Down if pointer.presses_primary() => {
                self.press_thumb(pointer, hit, now).then(Outcome::captured)
            }
            PointerPhase::Move | PointerPhase::MoveLongPress => {
                let grab = self.grab?;
                let along = self.along(pointer.at?);
                self.move_to(grab.offset + (along - grab.origin) * grab.scale, now);
                Some(Outcome::captured())
            }
            PointerPhase::Up | PointerPhase::DoubleClick => {
                self.grab.take().map(|_| Outcome::captured())
            }
            PointerPhase::Cancel => {
                self.grab = None;
                None
            }
            PointerPhase::Down | PointerPhase::Leave | PointerPhase::LongPress => None,
        }
    }

    fn along(&self, point: Pt) -> f32 {
        match self.config.axis() {
            ScrollAxis::Horizontal => point.x,
            ScrollAxis::Vertical => point.y,
        }
    }

    fn press_thumb(&mut self, pointer: PointerInput, hit: &Hit, now: Instant) -> bool {
        let lane = self.config.lane();
        let (Some(point), Some(at)) = (hit.inside(), pointer.at) else {
            return false;
        };
        let area = hit.area();
        let (track, start, in_lane) = match self.config.axis() {
            ScrollAxis::Horizontal => (area.w, area.x, point.y >= area.y + area.h - lane),
            ScrollAxis::Vertical => (area.h, area.y, point.x >= area.x + area.w - lane),
        };
        if lane <= 0.0 || !in_lane {
            return false;
        }
        self.set_viewport(track);
        let extents = (self.config.content_extent(), track);
        let Some((thumb_start, length)) = scroll_thumb::span(track, extents, self.offset, lane)
        else {
            return false;
        };
        let travel = track - length;
        if travel <= 0.0 {
            return false;
        }
        let scale = self.max_offset() / travel;
        let along = self.along(point) - start;
        if along < thumb_start || along > thumb_start + length {
            self.move_to((along - length / 2.0).clamp(0.0, travel) * scale, now);
        }
        self.grab = Some(Grab {
            offset: self.offset,
            origin: self.along(at),
            scale,
        });
        true
    }

    pub(crate) fn set_viewport(&mut self, extent: f32) {
        self.viewport_extent = extent.max(0.0);
        self.clamp_offset();
    }

    fn wheel(&mut self, scroll: Scroll, hit: &Hit, now: Instant) -> Outcome<usize> {
        const LINE_STEP_PX: f32 = 60.0;

        if !hit.over() {
            return Outcome::IGNORED;
        }
        let area = hit.area();
        self.set_viewport(match self.config.axis() {
            ScrollAxis::Horizontal => area.w,
            ScrollAxis::Vertical => area.h,
        });
        let delta = scroll.delta(self.config.axis());
        if delta == 0.0 {
            return Outcome::IGNORED;
        }
        let delta = if scroll.is_pixels() {
            delta
        } else {
            delta * LINE_STEP_PX
        };
        let next = (self.offset - delta).clamp(0.0, self.max_offset());
        if next == self.offset {
            return Outcome::IGNORED;
        }
        self.offset = next;
        self.moved = Some(now);
        Outcome::captured()
    }
}

pub(crate) struct ScrollComponent {
    state: ScrollState,
    path: String,
}

impl ScrollComponent {
    pub(super) fn new(path: String, config: ScrollConfig) -> Self {
        Self {
            path,
            state: ScrollState::new(config),
        }
    }

    delegate::delegate! {
        to self.state {
            #[field]
            pub(super) fn offset(&self) -> f32;
            #[cfg(feature = "masonry")]
            pub(super) fn thumb_use(&self, over: bool, now: Instant) -> ThumbUse;
        }
    }

    pub(super) fn reconcile(mut self, next: Self) -> Self {
        self.path = next.path;
        self.state.reconcile(next.state.config);
        self
    }

    pub(super) fn set_viewport(&mut self, area: Rect) {
        self.state.set_viewport(match self.state.config.axis() {
            ScrollAxis::Horizontal => area.w,
            ScrollAxis::Vertical => area.h,
        });
    }
}

impl Component for ScrollComponent {
    fn cancel_pointer(&mut self) {
        self.state.grab = None;
    }

    fn captures_pointer(&self) -> bool {
        self.state.held()
    }

    fn cursor(&self, hit: &Hit) -> CursorShape {
        if self.state.row_at(hit).is_some() {
            CursorShape::Pointer
        } else {
            CursorShape::None
        }
    }

    fn handle(
        &mut self,
        input: Input<'_>,
        hit: &Hit,
        _index: Option<usize>,
        now: Instant,
    ) -> (Outcome<EngineEvent>, Option<&'static str>) {
        (
            self.state
                .handle_at(input, hit, now)
                .map(EngineEvent::Index),
            None,
        )
    }

    fn kind(&self) -> Kind {
        Kind::Scroll
    }

    fn path(&self) -> &str {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use kithara_platform::time::Duration;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::interact::{MOUSE, PointerButton};

    const LANE: f32 = 6.0;

    fn state() -> ScrollState {
        let mut state =
            ScrollState::new(ScrollConfig::plain(ScrollAxis::Vertical, 400.0).with_lane(LANE));
        state.set_viewport(100.0);
        state
    }

    fn area() -> Rect {
        Rect {
            h: 100.0,
            w: 100.0,
            x: 0.0,
            y: 0.0,
        }
    }

    fn pointer(phase: PointerPhase, at: Pt) -> Input<'static> {
        Input::Pointer(PointerInput::new(
            MOUSE,
            Some(PointerButton::Primary),
            phase,
            Some(at),
            1,
        ))
    }

    fn lane_point(y: f32) -> Pt {
        Pt { x: 97.0, y }
    }

    #[kithara::test]
    fn pressing_the_thumb_holds_it_and_moving_scrolls_in_proportion() {
        let mut state = state();
        let hit = Hit::new(Some(lane_point(5.0)), area());
        let now = Instant::now();

        assert!(
            state
                .handle_at(pointer(PointerPhase::Down, lane_point(5.0)), &hit, now)
                .is_captured()
        );
        assert!(state.held());
        state.handle_at(pointer(PointerPhase::Move, lane_point(30.0)), &hit, now);

        assert!(state.offset > 0.0);
        assert_eq!(state.offset, 25.0 * state.max_offset() / 75.0);
    }

    #[kithara::test]
    fn a_held_thumb_keeps_following_the_pointer_outside_the_list() {
        let mut state = state();
        let hit = Hit::new(Some(lane_point(5.0)), area());
        let now = Instant::now();
        state.handle_at(pointer(PointerPhase::Down, lane_point(5.0)), &hit, now);
        let outside = Hit::new(None, area());
        state.handle_at(
            pointer(PointerPhase::Move, Pt { x: 500.0, y: 400.0 }),
            &outside,
            now,
        );

        assert_eq!(state.offset, state.max_offset());
        assert!(state.held());
        assert!(state.thumb_use(false, now).held);
    }

    #[kithara::test]
    fn releasing_the_thumb_lets_it_go() {
        let mut state = state();
        let hit = Hit::new(Some(lane_point(5.0)), area());
        let now = Instant::now();
        state.handle_at(pointer(PointerPhase::Down, lane_point(5.0)), &hit, now);
        state.handle_at(pointer(PointerPhase::Up, lane_point(5.0)), &hit, now);

        assert!(!state.held());
    }

    /// Other controls hear a lost focus too, so the list passes it on.
    #[kithara::test]
    fn a_cancel_lets_the_thumb_go_and_is_not_captured() {
        let mut state = state();
        let hit = Hit::new(Some(lane_point(5.0)), area());
        let now = Instant::now();
        state.handle_at(pointer(PointerPhase::Down, lane_point(5.0)), &hit, now);
        let cancel = state.handle_at(Input::Pointer(PointerInput::cancel_every()), &hit, now);

        assert!(!cancel.is_captured());
        assert!(!state.held());
    }

    #[kithara::test]
    fn a_press_outside_the_lane_does_not_hold_the_thumb() {
        let mut state = state();
        let at = Pt { x: 50.0, y: 5.0 };
        let hit = Hit::new(Some(at), area());
        state.handle_at(pointer(PointerPhase::Down, at), &hit, Instant::now());

        assert!(!state.held());
    }

    #[kithara::test]
    fn the_thumb_lingers_after_the_offset_changes_then_goes() {
        let mut state = state();
        let then = Instant::now();
        state.sync_offset(20.0);
        let moved = state.moved.expect("an offset change is remembered");

        assert!(state.thumb_use(false, moved).animating());
        assert!(
            state
                .thumb_use(false, moved + Duration::from_millis(500))
                .animating()
        );
        assert_eq!(
            state
                .thumb_use(false, moved + Duration::from_secs(5))
                .since_scroll,
            None
        );
        assert!(then <= moved);
    }

    #[cfg(feature = "iced")]
    #[kithara::test]
    fn a_real_iced_press_on_the_lane_holds_the_thumb() {
        use iced::{
            Event, Point,
            mouse::{Button, Cursor, Event as MouseEvent},
        };

        let mut state = state();
        let at = lane_point(5.0);
        let event = Event::Mouse(MouseEvent::ButtonPressed(Button::Left));
        let cursor = Cursor::Available(Point::new(at.x, at.y));
        let input = crate::interact::iced::input_at(&event, cursor)
            .expect("a left press must become portable input");

        state.handle_at(input, &Hit::new(Some(at), area()), Instant::now());

        assert!(state.held());
    }
}
