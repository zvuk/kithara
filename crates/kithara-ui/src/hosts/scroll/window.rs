use kithara_platform::time::Instant;

use super::{Bar, aligned::Alignment};
use crate::{
    atoms::scroll_thumb::ThumbUse,
    draw::{DrawListBuilder, Rect},
    interact::{
        CursorShape, Hit, Input, Key, MOUSE, Outcome, PointerInput, PointerOwnership, PointerPhase,
        recognizers::wheel,
    },
};

mod consts {
    /// How far one wheel detent moves the content. A viewport of rows is read by
    /// the row, so a detent is worth about one of them rather than a page.
    pub(super) const STEP: f32 = 40.0;
}

/// A window held by the pointer: where the pointer pressed, the offset then,
/// and how much offset one pixel of travel is worth. The scale is positive for
/// a thumb, which moves with the pointer, and negative for a pan, which takes
/// the content along.
#[derive(Clone, Copy)]
struct Grab {
    offset: f32,
    origin: f32,
    scale: f32,
}

/// Vertical origins for the three parts of a scroll with a final section.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Section {
    pub(crate) leading: f32,
    pub(crate) header: f32,
    pub(crate) rows: f32,
    pub(crate) clip: f32,
}

/// A bounded window over content taller than itself.
///
/// The host owns the offset, not the document. The document declares the
/// window, and layout determines how far content can travel. Both hosts keep one
/// instance so wheel distance and scrollbar drawing match.
#[derive(Clone, Default, fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
pub(crate) struct Window {
    pub(super) snap: Option<Box<Alignment>>,
    pub(super) accum: f32,
    content: f32,
    extent: f32,
    grab: Option<Grab>,
    moved: Option<Instant>,
    #[field(get(copy, const_fn), vis = "pub(crate)")]
    pub(super) offset: f32,
}

impl Window {
    pub(crate) const fn new() -> Self {
        Self {
            snap: None,
            accum: 0.0,
            content: 0.0,
            extent: 0.0,
            grab: None,
            moved: None,
            offset: 0.0,
        }
    }

    /// Whether the indicator still has frames to draw. A rack does not fade,
    /// so it has none.
    pub(crate) fn animating(&self, bar: Bar) -> bool {
        !self.snapping() && !bar.rack() && self.thumb_use(false, Instant::now()).animating()
    }

    /// The cursor over a rail of a rack, also while a rail is held.
    pub(crate) fn cursor(&self, hit: &Hit, bar: Bar) -> CursorShape {
        if !self.snapping() && (bar.covers(hit) || (bar.rack() && self.grab.is_some())) {
            CursorShape::ResizeV
        } else {
            CursorShape::None
        }
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn for_remount(&self) -> Self {
        let mut next = self.clone();
        if let Some(id) = next.contact() {
            let cancel = PointerInput::new(id, None, PointerPhase::Cancel, None, 0);
            let _ = next.snap_input(Input::Pointer(cancel), None);
        }
        next.let_go();
        next
    }

    fn hold(&mut self, origin: f32, scale: f32) {
        self.grab = Some(Grab {
            origin,
            scale,
            offset: self.offset,
        });
    }

    /// Draws the indicator over the window's own edges.
    ///
    /// A window with nothing hidden below draws no thumb. A full-height thumb
    /// shows no travel and would add a bar beside static content.
    pub(crate) fn indicate(
        &self,
        bounds: Rect,
        (bar, over): (Bar, bool),
        list: &mut DrawListBuilder,
    ) {
        if self.snapping() {
            return;
        }
        let travel = self.travel();
        let position = (travel > 0.0).then(|| (self.extent / self.content, self.offset / travel));
        bar.draw(bounds, position, self.thumb_use(over, Instant::now()), list);
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn inherit_grab(&mut self, old: &mut Self) {
        self.grab = old.grab.take();
    }

    fn key(&mut self, key: Key<'_>) -> Outcome<f32> {
        let next = match key {
            Key::ArrowDown => self.offset + consts::STEP,
            Key::ArrowUp => self.offset - consts::STEP,
            Key::PageDown => self.offset + self.extent,
            Key::PageUp => self.offset - self.extent,
            Key::Home => 0.0,
            Key::End => self.travel(),
            _ => return Outcome::IGNORED,
        };
        self.move_to(next)
    }

    /// Ends a gesture whose lift never came, and keeps the offset.
    pub(crate) const fn let_go(&mut self) {
        self.grab = None;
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

    /// Takes the input that asked for `offset`, and answers with the new offset
    /// when the window moved.
    fn move_to(&mut self, offset: f32) -> Outcome<f32> {
        let next = offset.clamp(0.0, self.travel());
        if next == self.offset {
            return Outcome::captured();
        }
        self.offset = next;
        self.moved = Some(Instant::now());
        Outcome::set(next)
    }

    /// Holds the content under a finger. The mouse has the wheel and the rails
    /// to scroll with, so its press stays free.
    fn pan(&mut self, pointer: PointerInput) -> Outcome<f32> {
        let Some(at) = pointer.at.filter(|_| pointer.id != MOUSE) else {
            return Outcome::IGNORED;
        };
        self.hold(at.y, -1.0);
        Outcome::captured().with_ownership(PointerOwnership::Claim)
    }

    /// Takes the gesture of the window itself. A press on a rail holds it.
    /// Moving scrolls in proportion wherever the pointer is, and releasing lets
    /// go. A press beside a plain thumb brings the thumb to the pointer. A host
    /// offers this before the children of the window.
    pub(crate) fn pointer(&mut self, input: Input<'_>, hit: &Hit, bar: Bar) -> Outcome<f32> {
        if self.snapping() {
            return Outcome::IGNORED;
        }
        let Input::Pointer(pointer) = input else {
            return Outcome::IGNORED;
        };
        if pointer.presses_primary() {
            self.let_go();
            return self.press(pointer, hit, bar);
        }
        let Some(grab) = self.grab else {
            return Outcome::IGNORED;
        };
        match pointer.phase {
            PointerPhase::Move | PointerPhase::MoveLongPress => {
                pointer.at.map_or(Outcome::IGNORED, |at| {
                    self.move_to(grab.offset + (at.y - grab.origin) * grab.scale)
                })
            }
            PointerPhase::Up | PointerPhase::DoubleClick => {
                self.let_go();
                Outcome::captured().with_ownership(PointerOwnership::Release)
            }
            PointerPhase::Cancel => {
                self.let_go();
                Outcome::IGNORED.with_ownership(PointerOwnership::Release)
            }
            PointerPhase::Down | PointerPhase::Leave | PointerPhase::LongPress => Outcome::IGNORED,
        }
    }

    fn press(&mut self, pointer: PointerInput, hit: &Hit, bar: Bar) -> Outcome<f32> {
        let travel = self.travel();
        let (Some(point), Some(at)) = (hit.inside(), pointer.at) else {
            return Outcome::IGNORED;
        };
        let area = hit.area();
        if travel <= 0.0 || !bar.on_rail(area, point) {
            return Outcome::IGNORED;
        }
        let Some((track, thumb)) =
            bar.geometry(area, self.extent / self.content, self.offset / travel)
        else {
            return Outcome::IGNORED;
        };
        let thumb_travel = track.h - thumb.h;
        let drag_range = if thumb_travel > 0.0 {
            thumb_travel
        } else {
            track.h
        };
        let scale = travel / drag_range;
        let beside = point.y < thumb.y || point.y > thumb.y + thumb.h;
        let outcome = if beside && !bar.rack() {
            self.move_to((point.y - thumb.h / 2.0 - track.y).clamp(0.0, drag_range) * scale)
        } else {
            Outcome::captured()
        };
        self.hold(at.y, scale);
        outcome.with_ownership(PointerOwnership::Claim)
    }

    pub(crate) fn section(&mut self, heights: [f32; 3], extent: f32) -> Section {
        let [before, height, rows] = heights;
        let leading = -self.measured(before + height + rows, extent);
        let origin = leading + before;
        let header = origin.max(0.0).min(origin + rows);
        Section {
            leading,
            header,
            rows: origin + height,
            clip: header + height,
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

    const fn travel(&self) -> f32 {
        let travel = self.content - self.extent;
        if travel > 0.0 { travel } else { 0.0 }
    }

    /// Takes the input that no child claimed. A plain window takes only a wheel
    /// that moves it. A rack also keeps the vertical wheel at its limits. It
    /// moves on arrow, page, and boundary keys, and pans with a finger that
    /// presses free content.
    pub(crate) fn unclaimed(&mut self, input: Input<'_>, hit: &Hit, bar: Bar) -> Outcome<f32> {
        if self.snapping() {
            return Outcome::IGNORED;
        }
        match input {
            Input::Wheel(scroll) => {
                if self.wheel(input) {
                    Outcome::set(self.offset)
                } else if bar.rack() && scroll.y() != 0.0 {
                    Outcome::captured()
                } else {
                    Outcome::IGNORED
                }
            }
            Input::KeyPressed { key, .. } if bar.rack() => self.key(key),
            Input::Pointer(pointer) if bar.rack() && pointer.presses_primary() && hit.over() => {
                self.pan(pointer)
            }
            _ => Outcome::IGNORED,
        }
    }

    /// Moves the window and reports whether it moved.
    ///
    /// Wheel events at travel limits are not consumed. They pass to the
    /// enclosing viewport instead of stopping at a window that cannot scroll.
    fn wheel(&mut self, input: Input<'_>) -> bool {
        let Input::Wheel(scroll) = input else {
            return false;
        };
        let steps = wheel::steps(&mut self.accum, scroll);
        if steps == 0.0 {
            return false;
        }
        let before = self.offset;
        self.move_to(steps.mul_add(consts::STEP, before));
        self.offset != before
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;
    use num_traits::cast::AsPrimitive;

    use super::{Bar, Window, consts::STEP};
    use crate::{
        builtin,
        draw::{DrawCmd, DrawListBuilder, Geom, Paint, Pt, Rect},
        interact::{
            CursorShape, Hit, Input, Key, MOUSE, Modifiers, Outcome, PointerButton, PointerInput,
            PointerOwnership, PointerPhase, Scroll,
        },
        render::Skin,
        skin::{ColorRole, ScrollStyle},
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

    #[kithara::test]
    fn a_window_taller_than_its_content_answers_no_wheel() {
        let mut view = viewport(80.0, 100.0);

        assert!(!view.wheel(lines(-1.0)));
        assert_eq!(view.offset, 0.0);
    }

    #[kithara::test]
    fn the_end_of_travel_releases_the_wheel_in_one_direction_only() {
        let mut view = viewport(140.0, 100.0);
        assert!(view.wheel(lines(-1.0)));

        assert!(!view.wheel(lines(-1.0)), "there is nowhere further to go");
        assert!(view.wheel(lines(1.0)));
    }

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

        let pressed = view.pointer(press(PointerPhase::Down, 197.0, 5.0), &hit, bar);
        assert_eq!(pressed.ownership(), PointerOwnership::Claim);
        let moved = view.pointer(press(PointerPhase::Move, 197.0, 15.0), &hit, bar);
        assert!(moved.has_value());
        assert!(view.measured(400.0, 100.0) > 0.0);
        let lifted = view.pointer(press(PointerPhase::Up, 197.0, 15.0), &hit, bar);
        assert_eq!(lifted.ownership(), PointerOwnership::Release);
        let after = view.pointer(press(PointerPhase::Move, 197.0, 25.0), &hit, bar);
        assert_eq!(after, Outcome::IGNORED);
    }

    #[kithara::test]
    fn a_press_away_from_the_lane_leaves_the_window_alone() {
        let mut view = viewport(400.0, 100.0);
        let hit = Hit::new(Some(Pt { x: 50.0, y: 5.0 }), window());

        let pressed = view.pointer(
            press(PointerPhase::Down, 50.0, 5.0),
            &hit,
            Bar::new(builtin::skin()),
        );
        assert_eq!(pressed, Outcome::IGNORED);
    }

    fn rack() -> Bar {
        let mut skin: Skin = builtin::skin().clone();
        skin.scroll.style = ScrollStyle::Rack;
        Bar::new(&skin)
    }

    /// The boxes `view` draws in one colour of the skin.
    fn painted(view: &Window, bar: Bar, role: ColorRole) -> Vec<Rect> {
        let mut list = DrawListBuilder::default();
        view.indicate(window(), (bar, false), &mut list);
        let ink = builtin::skin().rgba(role);
        list.finish()
            .commands()
            .iter()
            .filter_map(|command| match command {
                DrawCmd::Fill {
                    geom: Geom::Rect(rect),
                    paint: Paint::Solid(color),
                } if *color == ink => Some(*rect),
                _ => None,
            })
            .collect()
    }

    fn racked(view: &Window) -> Vec<Rect> {
        painted(view, rack(), builtin::skin().scroll.rack.thumb)
    }

    fn key(key: Key<'static>) -> Input<'static> {
        Input::KeyPressed {
            key,
            modifiers: Modifiers::default(),
            text: None,
        }
    }

    /// Both rails light the same rows, and only the third of the travel that
    /// the window shows. The cases cover the top, mid-scroll, an end inside a tick,
    /// and the final end.
    #[kithara::test]
    #[case::top(0, 0.0)]
    #[case::inside_a_tick(3, 40.0)]
    #[case::end(20, 67.0)]
    fn both_rack_indicators_light_what_the_window_shows(#[case] detents: usize, #[case] top: f32) {
        let mut view = viewport(300.0, 100.0);
        for _ in 0..detents {
            view.wheel(lines(-1.0));
        }
        let (left, right): (Vec<_>, Vec<_>) = racked(&view)
            .into_iter()
            .partition(|lit| lit.x < window().w / 2.0);
        let rows = |rail: &[Rect]| {
            rail.iter()
                .map(|lit| (lit.y, lit.y + lit.h))
                .collect::<Vec<_>>()
        };
        assert_eq!(rows(&left), rows(&right));
        assert!(left.iter().all(|lit| lit.x >= 0.0));
        assert!(right.iter().all(|lit| lit.x + lit.w <= window().w));

        let bottom = top + 33.0;
        let step = builtin::skin().scroll.rack.tick_step;
        let (first, last) = (rows(&right)[0].0, rows(&right)[right.len() - 1].1);
        assert!(first >= top && first < top + step, "lit from {first}");
        assert!(last <= bottom && last > bottom - step, "lit to {last}");
    }

    /// A press on a rail beside its indicator takes the rail where it stands.
    /// The drag then moves the content by the share it covers. The cursor tells
    /// of both.
    #[kithara::test]
    fn a_rail_is_held_where_it_is_pressed() {
        let mut view = viewport(400.0, 100.0);
        let hit = Hit::new(Some(Pt { x: 2.0, y: 90.0 }), window());

        let pressed = view.pointer(press(PointerPhase::Down, 2.0, 90.0), &hit, rack());
        assert!(pressed.is_captured() && !pressed.has_value());
        view.pointer(press(PointerPhase::Move, 2.0, 80.0), &hit, rack());
        assert_eq!(view.measured(400.0, 100.0), 0.0);
        view.pointer(press(PointerPhase::Move, 2.0, 100.0), &hit, rack());
        assert_eq!(view.measured(400.0, 100.0), 40.0);

        let beside = Hit::new(Some(Pt { x: 50.0, y: 90.0 }), window());
        assert_eq!(view.cursor(&beside, rack()), CursorShape::ResizeV);
        view.pointer(press(PointerPhase::Up, 2.0, 100.0), &hit, rack());
        assert_eq!(view.cursor(&beside, rack()), CursorShape::None);
        assert_eq!(view.cursor(&hit, rack()), CursorShape::ResizeV);
    }

    #[kithara::test]
    #[case::shorter_than_min_thumb(12.0, 40.0, 2.0, 8.0)]
    #[case::no_taller_than_min_thumb(18.0, 40.0, 4.0, 13.0)]
    #[case::thumb_rounds_to_the_full_track(100.0, 100.5, 10.0, 60.0)]
    fn an_overflowing_rack_keeps_mouse_drag_when_the_thumb_fills_the_track(
        #[case] extent: f32,
        #[case] content: f32,
        #[case] press_y: f32,
        #[case] drag_y: f32,
    ) {
        let area = Rect {
            x: 0.0,
            y: 0.0,
            w: 200.0,
            h: extent,
        };
        let mut view = viewport(content, extent);
        let hit = Hit::new(Some(Pt { x: 2.0, y: press_y }), area);

        let pressed = view.pointer(press(PointerPhase::Down, 2.0, press_y), &hit, rack());
        assert!(pressed.is_captured());
        assert_eq!(pressed.ownership(), PointerOwnership::Claim);
        let moved = view.pointer(press(PointerPhase::Move, 2.0, drag_y), &hit, rack());
        assert!(moved.has_value());
        assert_eq!(view.measured(content, extent), (content - extent) / 2.0);
        let released = view.pointer(press(PointerPhase::Up, 2.0, drag_y), &hit, rack());
        assert_eq!(released.ownership(), PointerOwnership::Release);
        assert_eq!(
            view.pointer(press(PointerPhase::Move, 2.0, press_y), &hit, rack()),
            Outcome::IGNORED,
        );
    }

    /// A rack with nothing hidden keeps its ticks and draws no indicator.
    #[kithara::test]
    fn a_rack_that_fits_keeps_its_ticks_and_hides_its_indicators() {
        let view = viewport(80.0, 100.0);

        assert!(racked(&view).is_empty());
        assert!(!painted(&view, rack(), builtin::skin().scroll.rack.tick).is_empty());
    }

    /// Ticks cover the track at any step and stay in it, also when a tick
    /// rounds down past the edge. No row takes more than one.
    #[kithara::test]
    #[case::fine(0.25)]
    #[case::fractional(7.5)]
    #[case::flush(10.0)]
    #[case::rounded(98.5)]
    fn ticks_cover_the_track_at_any_step(#[case] step: f32) {
        let mut skin: Skin = builtin::skin().clone();
        skin.scroll.style = ScrollStyle::Rack;
        skin.scroll.rack.tick_step = step;
        skin.scroll.rack.tick_height = 1.5;
        let ticks = painted(
            &viewport(80.0, 100.0),
            Bar::new(&skin),
            skin.scroll.rack.tick,
        );
        let rows = ticks
            .iter()
            .filter(|tick| tick.x < 100.0)
            .map(|tick| tick.y);
        let Some((track, _)) = Bar::new(&skin).geometry(window(), 1.0, 0.0) else {
            panic!("test window has room for a rail");
        };
        let last = rows.clone().fold(f32::MIN, f32::max);
        let end = track.y + track.h - skin.scroll.rack.tick_height;

        assert!(
            last >= end - step.max(1.0) - 0.5 && last <= end,
            "the ticks reach {last}"
        );
        let count: f32 = rows.count().as_();
        assert!(count <= track.h + 1.0, "{count} ticks");
    }

    /// At either limit the rack keeps the wheel for itself, while a plain
    /// window lets it go.
    #[kithara::test]
    fn a_rack_keeps_the_wheel_at_both_limits() {
        let hit = Hit::new(Some(Pt { x: 100.0, y: 50.0 }), window());
        let mut view = viewport(140.0, 100.0);

        assert!(view.unclaimed(lines(1.0), &hit, rack()).is_captured());
        assert!(view.unclaimed(lines(-1.0), &hit, rack()).has_value());
        assert!(view.unclaimed(lines(-1.0), &hit, rack()).is_captured());
        assert!(
            !view
                .unclaimed(lines(-1.0), &hit, Bar::new(builtin::skin()))
                .is_captured()
        );
        assert!(
            !view
                .unclaimed(Input::Wheel(Scroll::Lines { x: 1.0, y: 0.0 }), &hit, rack())
                .is_captured(),
            "a sideways wheel is not the rack's"
        );
    }

    /// Page keys move one viewport, boundary keys reach either end, and no key
    /// moves the rack past its limits.
    #[kithara::test]
    fn page_and_boundary_keys_stay_within_the_travel() {
        let hit = Hit::new(None, window());
        let mut view = viewport(250.0, 100.0);

        for (pressed, offset) in [
            (Key::PageDown, 100.0),
            (Key::ArrowDown, 100.0 + STEP),
            (Key::PageDown, 150.0),
            (Key::PageDown, 150.0),
            (Key::Home, 0.0),
            (Key::PageUp, 0.0),
            (Key::End, 150.0),
            (Key::ArrowUp, 150.0 - STEP),
        ] {
            assert!(view.unclaimed(key(pressed), &hit, rack()).is_captured());
            assert_eq!(view.offset, offset, "after {pressed:?}");
        }
        assert!(
            !view
                .unclaimed(key(Key::End), &hit, Bar::new(builtin::skin()))
                .is_captured()
        );
    }
}
