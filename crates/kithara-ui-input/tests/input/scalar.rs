use kithara_platform::time::Instant;
use kithara_test_utils::kithara;
use kithara_ui_draw::{Pt, Rect};
use kithara_ui_input::{
    CursorShape, Hit, Hover, Input, Key, Modifiers, Outcome, PointerPhase, Scroll,
    mouse as mouse_input,
    recognizers::{Scalar, ScalarState, Track, WheelStep},
};

fn knob() -> Rect {
    Rect {
        h: 34.0,
        w: 34.0,
        x: 0.0,
        y: 0.0,
    }
}

fn hit(y: f32) -> Hit {
    Hit::new(Some(Pt { y, x: 17.0 }), knob())
}

/// This recognizer normalizes against the area, so it reads the hit instead
/// of the event. The event carries the same point to keep the fixture clear.
fn moved(y: f32) -> Input<'static> {
    Input::Pointer(mouse_input(PointerPhase::Move, Some(Pt { y, x: 17.0 })))
}

fn pressed_at(y: f32) -> Input<'static> {
    Input::Pointer(mouse_input(PointerPhase::Down, Some(Pt { y, x: 17.0 })))
}

fn moved_on_meter(y: f32) -> Input<'static> {
    Input::Pointer(mouse_input(PointerPhase::Move, Some(Pt { y, x: 6.0 })))
}

fn pointer(phase: PointerPhase) -> Input<'static> {
    Input::Pointer(mouse_input(phase, None))
}

fn drag(value: f32) -> Scalar {
    Scalar::builder()
        .track(Track::RelativeVertical {
            value,
            range: 128.0,
            fine: None,
        })
        .hover(Hover::new(CursorShape::ResizeV))
        .build()
}

fn resetting(reset: f32) -> Scalar {
    Scalar::builder()
        .track(Track::RelativeVertical {
            range: 128.0,
            value: 0.8,
            fine: None,
        })
        .hover(Hover::new(CursorShape::ResizeV))
        .reset(reset)
        .build()
}

fn wheel_drag() -> Scalar {
    Scalar::builder()
        .track(Track::RelativeVertical {
            range: 140.0,
            value: 0.5,
            fine: None,
        })
        .hover(Hover::new(CursorShape::ResizeV))
        .wheel(WheelStep {
            value: 0.5,
            step: 0.25,
        })
        .build()
}

/// The VU meter's area: offset from the origin, so an inverted axis that
/// forgot to subtract `area.y` would still look right at the top edge.
fn meter() -> Rect {
    Rect {
        h: 40.0,
        w: 12.0,
        x: 0.0,
        y: 10.0,
    }
}

fn on_meter(y: f32) -> Hit {
    Hit::new(Some(Pt { y, x: 6.0 }), meter())
}

fn seeking() -> Scalar {
    Scalar::builder()
        .track(Track::AbsoluteVertical)
        .hover(Hover::new(CursorShape::ResizeV))
        .build()
}

#[kithara::test]
fn relative_vertical_drag_is_up_positive_and_scaled_by_range() {
    let drag = drag(0.5);
    let now = Instant::now();

    for (from, to, expected) in [(33.0, 1.0, 0.75), (1.0, 33.0, 0.25)] {
        let mut state = ScalarState::default();
        assert_eq!(
            drag.on_input(&mut state, pointer(PointerPhase::Down), &hit(from), now),
            Outcome::captured()
        );
        assert_eq!(
            drag.on_input(&mut state, moved(to), &hit(to), now),
            Outcome::set(expected),
            "{from} -> {to}"
        );
    }
}

#[kithara::test]
fn relative_drag_measures_travel_in_the_pointer_space() {
    let drag = drag(0.5);
    let mut state = ScalarState::default();
    let now = Instant::now();
    let down = Input::Pointer(mouse_input(
        PointerPhase::Down,
        Some(Pt { x: 17.0, y: 50.0 }),
    ));

    assert_eq!(
        drag.on_input(&mut state, down, &hit(10.0), now),
        Outcome::captured()
    );
    assert_eq!(
        drag.on_input(&mut state, moved(18.0), &hit(-22.0), now),
        Outcome::set(0.75)
    );
}

#[kithara::test]
fn relative_vertical_press_captures_without_publishing() {
    let drag = drag(0.5);
    let mut state = ScalarState::default();
    let outcome = drag.on_input(
        &mut state,
        pointer(PointerPhase::Down),
        &hit(17.0),
        Instant::now(),
    );

    assert_eq!(outcome.value(), None, "a relative press seeks nothing");
    assert!(outcome.is_captured());
}

#[kithara::test]
fn a_reset_never_becomes_a_drag() {
    let drag = resetting(0.5);
    let cursor = hit(17.0);
    let mut state = ScalarState::default();
    let now = Instant::now();

    drag.on_input(&mut state, pointer(PointerPhase::Down), &cursor, now);
    drag.on_input(&mut state, pointer(PointerPhase::Up), &cursor, now);
    assert_eq!(
        drag.on_input(&mut state, pointer(PointerPhase::Down), &cursor, now),
        Outcome::set(0.5)
    );
    assert_eq!(
        drag.on_input(&mut state, moved(1.0), &hit(1.0), now),
        Outcome::IGNORED,
        "the press that reset the value must not have armed a drag"
    );
}

#[kithara::test]
fn the_release_after_a_reset_is_not_captured() {
    let drag = resetting(0.5);
    let cursor = hit(17.0);
    let mut state = ScalarState::default();
    let now = Instant::now();

    drag.on_input(&mut state, pointer(PointerPhase::Down), &cursor, now);
    drag.on_input(&mut state, pointer(PointerPhase::Up), &cursor, now);
    drag.on_input(&mut state, pointer(PointerPhase::Down), &cursor, now);

    assert_eq!(
        drag.on_input(&mut state, pointer(PointerPhase::Up), &cursor, now),
        Outcome::IGNORED,
        "no gesture is active, so the release belongs to whoever is behind"
    );
}

#[kithara::test]
fn relative_drag_double_click_resets_to_configured_value() {
    let drag = resetting(0.5);
    let cursor = hit(17.0);
    let mut state = ScalarState::default();
    let now = Instant::now();

    assert_eq!(
        drag.on_input(&mut state, pointer(PointerPhase::Down), &cursor, now),
        Outcome::captured()
    );
    assert_eq!(
        drag.on_input(&mut state, pointer(PointerPhase::Up), &cursor, now),
        Outcome::captured()
    );
    assert_eq!(
        drag.on_input(&mut state, pointer(PointerPhase::Down), &cursor, now),
        Outcome::set(0.5)
    );
}

#[kithara::test]
fn wheel_steps_the_value_by_direction_and_clamps() {
    let drag = wheel_drag();
    let cursor = hit(17.0);
    let mut state = ScalarState::default();
    let now = Instant::now();

    assert_eq!(
        drag.on_input(&mut state, Input::Wheel(Scroll::lines(-1.0)), &cursor, now,),
        Outcome::set(0.75)
    );
    assert_eq!(
        drag.on_input(&mut state, Input::Wheel(Scroll::lines(1.0)), &cursor, now,),
        Outcome::set(0.25)
    );
    assert_eq!(
        drag.on_input(&mut state, Input::Wheel(Scroll::lines(0.0)), &cursor, now,),
        Outcome::captured(),
        "zero delta must still capture over an opted-in control"
    );
    assert_eq!(
        drag.on_input(
            &mut state,
            Input::Wheel(Scroll::lines(1.0)),
            &hit(100.0),
            now,
        ),
        Outcome::IGNORED
    );
}

#[kithara::test]
fn trackpad_pixels_accumulate_to_whole_steps() {
    let drag = wheel_drag();
    let cursor = hit(17.0);
    let mut state = ScalarState::default();
    let now = Instant::now();

    assert_eq!(
        drag.on_input(
            &mut state,
            Input::Wheel(Scroll::Pixels { x: 0.0, y: -12.0 }),
            &cursor,
            now,
        ),
        Outcome::captured(),
        "sub-threshold pixels capture without publishing"
    );
    assert_eq!(
        drag.on_input(
            &mut state,
            Input::Wheel(Scroll::Pixels { x: 0.0, y: -12.0 }),
            &cursor,
            now,
        ),
        Outcome::set(0.75)
    );
    assert_eq!(
        drag.on_input(
            &mut state,
            Input::Wheel(Scroll::Pixels { x: 0.0, y: 45.0 }),
            &cursor,
            now,
        ),
        Outcome::set(0.0)
    );
}

#[kithara::test]
fn an_absolute_press_seeks_the_inverted_position() {
    let seeking = seeking();
    let now = Instant::now();

    // Every fraction here is dyadic, so the equality holds without a residue.
    for (y, expected) in [(10.0, 1.0), (20.0, 0.75), (30.0, 0.5), (40.0, 0.25)] {
        let mut state = ScalarState::default();
        assert_eq!(
            seeking.on_input(&mut state, pointer(PointerPhase::Down), &on_meter(y), now),
            Outcome::set(expected),
            "at y={y}"
        );
    }
}

#[kithara::test]
fn an_absolute_drag_on_zero_height_publishes_nothing() {
    let seeking = seeking();
    let mut state = ScalarState::default();
    let now = Instant::now();
    seeking.on_input(
        &mut state,
        pointer(PointerPhase::Down),
        &on_meter(30.0),
        now,
    );

    let flattened = Hit::new(Some(Pt { x: 6.0, y: 30.0 }), Rect { h: 0.0, ..meter() });

    assert_eq!(
        seeking.on_input(&mut state, moved_on_meter(30.0), &flattened, now),
        Outcome::IGNORED,
        "a degenerate height must publish nothing rather than a clamped zero"
    );
}

#[kithara::test]
fn an_absolute_drag_keeps_publishing_after_the_pointer_leaves() {
    let seeking = seeking();
    let mut state = ScalarState::default();
    let now = Instant::now();
    seeking.on_input(
        &mut state,
        pointer(PointerPhase::Down),
        &on_meter(30.0),
        now,
    );

    assert_eq!(
        seeking.on_input(&mut state, moved_on_meter(200.0), &on_meter(200.0), now),
        Outcome::set(0.0)
    );
}

#[kithara::test]
fn an_absolute_press_seeks_and_captures_and_the_release_is_silent() {
    let seeking = seeking();
    let cursor = on_meter(30.0);
    let mut state = ScalarState::default();
    let now = Instant::now();

    let pressed = seeking.on_input(&mut state, pointer(PointerPhase::Down), &cursor, now);
    let released = seeking.on_input(&mut state, pointer(PointerPhase::Up), &cursor, now);

    assert_eq!(pressed, Outcome::set(0.5));
    assert_eq!(released, Outcome::captured());
}

/// A rail offset from the origin, so a normalization that forgot to
/// subtract `area.x` would still look right at the left edge.
fn rail() -> Rect {
    Rect {
        h: 40.0,
        w: 200.0,
        x: 20.0,
        y: 4.0,
    }
}

fn on_rail(x: f32) -> Hit {
    Hit::new(Some(Pt { x, y: 24.0 }), rail())
}

fn across(x: f32) -> Input<'static> {
    Input::Pointer(mouse_input(PointerPhase::Move, Some(Pt { x, y: 24.0 })))
}

fn sliding(track: Track) -> Scalar {
    Scalar::builder()
        .track(track)
        .hover(Hover::new(CursorShape::ResizeH))
        .build()
}

#[kithara::test]
fn an_absolute_horizontal_drag_maps_to_the_normalized_position_and_clamps() {
    let slide = sliding(Track::AbsoluteHorizontal);
    let mut state = ScalarState::default();
    let now = Instant::now();

    assert_eq!(
        slide.on_input(
            &mut state,
            pointer(PointerPhase::Down),
            &on_rail(120.0),
            now
        ),
        Outcome::set(0.5),
        "the press seeks, offset by the rail's own origin"
    );
    for (x, expected) in [(20.0, 0.0), (220.0, 1.0), (0.0, 0.0), (260.0, 1.0)] {
        assert_eq!(
            slide.on_input(&mut state, across(x), &on_rail(x), now),
            Outcome::set(expected),
            "at x={x}"
        );
    }
}

#[kithara::test]
fn an_absolute_horizontal_drag_on_zero_width_publishes_nothing() {
    let slide = sliding(Track::AbsoluteHorizontal);
    let mut state = ScalarState::default();
    let now = Instant::now();
    slide.on_input(
        &mut state,
        pointer(PointerPhase::Down),
        &on_rail(120.0),
        now,
    );

    let flattened = Hit::new(Some(Pt { x: 120.0, y: 24.0 }), Rect { w: 0.0, ..rail() });

    assert_eq!(
        slide.on_input(&mut state, across(120.0), &flattened, now),
        Outcome::IGNORED,
        "a degenerate width must publish nothing rather than a clamped zero"
    );
}

#[kithara::test]
fn a_click_track_seeks_once_and_never_arms_a_drag() {
    let click = Scalar::builder()
        .track(Track::HorizontalClick)
        .hover(Hover::new(CursorShape::Pointer))
        .build();
    let mut state = ScalarState::default();
    let now = Instant::now();

    assert_eq!(
        click.on_input(
            &mut state,
            pointer(PointerPhase::Down),
            &on_rail(120.0),
            now
        ),
        Outcome::set(0.5)
    );
    assert_eq!(
        click.on_input(&mut state, across(220.0), &on_rail(220.0), now),
        Outcome::IGNORED,
        "the press seeks without arming, so the move belongs to whoever is behind"
    );
}

#[kithara::test]
fn a_relative_horizontal_drag_walks_back_from_the_start_value() {
    let slide = sliding(Track::RelativeHorizontal {
        scale: 0.2,
        value: 0.4,
    });
    let mut state = ScalarState::default();
    let now = Instant::now();

    assert_eq!(
        slide.on_input(
            &mut state,
            pointer(PointerPhase::Down),
            &on_rail(120.0),
            now
        ),
        Outcome::captured(),
        "a relative press seeks nothing"
    );

    let Some(value) = slide
        .on_input(&mut state, across(170.0), &on_rail(170.0), now)
        .value()
    else {
        panic!("a relative drag must publish its movement");
    };
    // 50 px of a 200 px rail, scaled by 0.2, walked back from 0.4.
    assert!((value - 0.35).abs() < 0.000_1, "got {value}");

    assert_eq!(
        slide.on_input(&mut state, pointer(PointerPhase::Up), &on_rail(170.0), now),
        Outcome::captured()
    );
}

#[kithara::test]
fn a_pixel_drag_counts_from_the_start_width_and_floors_at_the_minimum() {
    let divider = Rect {
        h: 22.0,
        w: 7.0,
        x: 0.0,
        y: 0.0,
    };
    let on_divider = |x: f32| Hit::new(Some(Pt { x, y: 11.0 }), divider);
    let drag = Scalar::builder()
        .track(Track::HorizontalPixels {
            minimum: 28.0,
            maximum: None,
            direction: 1.0,
            value: 180.0,
        })
        .hover(Hover::new(CursorShape::ResizeH))
        .build();
    let mut state = ScalarState::default();
    let now = Instant::now();

    assert_eq!(
        drag.on_input(
            &mut state,
            pointer(PointerPhase::Down),
            &on_divider(3.0),
            now
        ),
        Outcome::captured(),
        "a width drag has no value to seek on the press"
    );
    assert_eq!(
        drag.on_input(
            &mut state,
            Input::Pointer(mouse_input(
                PointerPhase::Move,
                Some(Pt { x: 43.0, y: 11.0 }),
            )),
            &on_divider(43.0),
            now,
        ),
        Outcome::set(220.0)
    );
    assert_eq!(
        drag.on_input(
            &mut state,
            Input::Pointer(mouse_input(
                PointerPhase::Move,
                Some(Pt { x: -300.0, y: 11.0 }),
            )),
            &on_divider(-300.0),
            now,
        ),
        Outcome::set(28.0),
        "the floor is a width, so it clamps below and not above"
    );
    let reverse = Scalar::builder()
        .track(Track::HorizontalPixels {
            minimum: 28.0,
            maximum: Some(220.0),
            direction: -1.0,
            value: 180.0,
        })
        .hover(Hover::new(CursorShape::ResizeH))
        .build();
    reverse.on_input(
        &mut state,
        pointer(PointerPhase::Down),
        &on_divider(3.0),
        now,
    );
    for (x, width) in [(43.0, 140.0), (-300.0, 220.0), (300.0, 28.0)] {
        assert_eq!(
            reverse.on_input(
                &mut state,
                Input::Pointer(mouse_input(PointerPhase::Move, Some(Pt { x, y: 11.0 }))),
                &on_divider(x),
                now
            ),
            Outcome::set(width)
        );
    }
}

#[kithara::test]
fn a_wheel_without_an_opt_in_leaves_the_scroll_to_whoever_is_behind() {
    let seeking = seeking();
    let mut state = ScalarState::default();

    assert_eq!(
        seeking.on_input(
            &mut state,
            Input::Wheel(Scroll::lines(1.0)),
            &on_meter(30.0),
            Instant::now(),
        ),
        Outcome::IGNORED,
        "a control that did not opt in must let the page scroll"
    );
}

#[kithara::test]
fn without_a_reset_the_second_press_is_an_ordinary_press() {
    let seeking = seeking();
    let cursor = on_meter(30.0);
    let mut state = ScalarState::default();
    let now = Instant::now();

    seeking.on_input(&mut state, pointer(PointerPhase::Down), &cursor, now);
    seeking.on_input(&mut state, pointer(PointerPhase::Up), &cursor, now);

    assert_eq!(
        seeking.on_input(&mut state, pointer(PointerPhase::Down), &cursor, now),
        Outcome::set(0.5),
        "the second press seeks again rather than resetting"
    );
    assert_eq!(
        seeking.on_input(&mut state, moved_on_meter(20.0), &on_meter(20.0), now),
        Outcome::set(0.75),
        "and it armed the gesture, so the move that follows still drags"
    );
}

fn dial() -> Scalar {
    Scalar::builder()
        .track(Track::RelativeVertical {
            range: 128.0,
            value: 0.5,
            fine: Some(0.25),
        })
        .hover(Hover::new(CursorShape::ResizeV))
        .keys(WheelStep {
            step: 0.125,
            value: 0.5,
        })
        .reset(0.25)
        .build()
}

/// A dial whose detent reaches 1/16 of the travel to each side of the middle.
fn detented(value: f32) -> Scalar {
    let step = WheelStep { value, step: 0.125 };
    Scalar::builder()
        .track(Track::RelativeVertical {
            value,
            range: 128.0,
            fine: Some(0.25),
        })
        .hover(Hover::new(CursorShape::ResizeV))
        .detent(0.0625)
        .keys(step)
        .wheel(step)
        .reset(0.5)
        .build()
}

#[kithara::test]
fn a_drag_rests_in_the_detent_and_leaves_it_at_its_edge() {
    let dial = detented(0.25);
    let mut state = ScalarState::default();
    let now = Instant::now();
    dial.on_input(&mut state, pressed_at(64.0), &hit(17.0), now);

    for (y, expected) in [
        (41.0, Outcome::set(0.4296875)),
        (40.0, Outcome::set(0.4375)),
        (39.0, Outcome::set(0.5)),
        (32.0, Outcome::captured()),
        (25.0, Outcome::captured()),
        (24.0, Outcome::set(0.5625)),
    ] {
        assert_eq!(
            dial.on_input(&mut state, moved(y), &hit(17.0), now),
            expected,
            "at {y}"
        );
    }
}

/// The owner can hold a value inside the detent. The first travel writes the
/// exact middle, and a hand that made no travel writes nothing.
#[kithara::test]
fn a_drag_from_inside_the_detent_writes_the_middle_once() {
    let dial = detented(0.53);
    let mut state = ScalarState::default();
    let now = Instant::now();
    dial.on_input(&mut state, pressed_at(64.0), &hit(17.0), now);

    for (y, expected) in [
        (64.0, Outcome::captured()),
        (66.0, Outcome::set(0.5)),
        (68.0, Outcome::captured()),
    ] {
        assert_eq!(
            dial.on_input(&mut state, moved(y), &hit(17.0), now),
            expected,
            "at {y}"
        );
    }
}

/// The hand keeps the travel it made inside the detent when Shift changes.
#[kithara::test]
fn shift_inside_the_detent_moves_nothing() {
    let dial = detented(0.5);
    let mut state = ScalarState::default();
    let now = Instant::now();
    dial.on_input(&mut state, pressed_at(64.0), &hit(17.0), now);

    for (input, expected) in [
        (moved(60.0), Outcome::captured()),
        (shift(true), Outcome::IGNORED),
        (moved(60.0), Outcome::captured()),
        (moved(44.0), Outcome::set(0.5625)),
    ] {
        assert_eq!(
            dial.on_input(&mut state, input, &hit(17.0), now),
            expected,
            "{input:?}"
        );
    }
}

#[kithara::test]
#[case::up_from_the_middle(0.5, Key::ArrowUp, 0.625)]
#[case::down_from_the_middle(0.5, Key::ArrowDown, 0.375)]
#[case::into_the_middle(0.4, Key::ArrowUp, 0.5)]
#[case::across_the_middle(0.55, Key::ArrowDown, 0.5)]
#[case::the_far_end_is_no_step(0.8, Key::Home, 0.0)]
#[case::zero(0.8, Key::character("0", None), 0.5)]
fn a_step_leaves_the_detent_and_does_not_jump_over_it(
    #[case] value: f32,
    #[case] pressed: Key<'static>,
    #[case] expected: f32,
) {
    assert_eq!(
        detented(value).on_input(
            &mut ScalarState::default(),
            key(pressed, Modifiers::default()),
            &hit(100.0),
            Instant::now(),
        ),
        Outcome::set(expected)
    );
}

/// A swipe of three steps stops in the middle too.
#[kithara::test]
fn a_wheel_stops_in_the_middle() {
    for (value, y, expected) in [(0.4, -60.0, 0.5), (0.5, -20.0, 0.625), (0.5, 20.0, 0.375)] {
        assert_eq!(
            detented(value).on_input(
                &mut ScalarState::default(),
                Input::Wheel(Scroll::Pixels { x: 0.0, y }),
                &hit(17.0),
                Instant::now(),
            ),
            Outcome::set(expected),
            "{value} by {y}"
        );
    }
}

const fn shift(held: bool) -> Input<'static> {
    Input::ModifiersChanged(Modifiers::new(false, false, false, held))
}

const fn key(key: Key<'static>, modifiers: Modifiers) -> Input<'static> {
    Input::KeyPressed {
        key,
        modifiers,
        text: None,
    }
}

#[kithara::test]
fn shift_scales_the_travel_from_the_value_the_drag_stands_at() {
    let dial = dial();
    let mut state = ScalarState::default();
    let now = Instant::now();
    dial.on_input(&mut state, pointer(PointerPhase::Down), &hit(33.0), now);

    for (input, expected) in [
        (moved(17.0), Outcome::set(0.625)),
        (shift(true), Outcome::IGNORED),
        (moved(17.0), Outcome::captured()),
        (moved(1.0), Outcome::set(0.65625)),
        (shift(false), Outcome::IGNORED),
        (moved(1.0), Outcome::captured()),
        (moved(-15.0), Outcome::set(0.78125)),
        (moved(-300.0), Outcome::set(1.0)),
        (moved(-301.0), Outcome::captured()),
    ] {
        let actual = dial.on_input(&mut state, input, &hit(17.0), now);
        assert_eq!(actual, expected, "{input:?}");
    }
}

#[kithara::test]
#[case::horizontal(Track::RelativeHorizontal { scale: 0.5, value: 0.5 })]
#[case::pixels(Track::HorizontalPixels {
    minimum: 28.0,
    maximum: None,
    direction: 1.0,
    value: 64.0,
})]
fn a_track_without_a_fine_drag_does_not_notice_shift(#[case] track: Track) {
    let now = Instant::now();
    let walk = |shifts: bool| {
        let drag = sliding(track);
        let mut state = ScalarState::default();
        let mut phase = PointerPhase::Down;
        [(130.0, true), (150.0, false), (151.0, true), (90.0, false)].map(|(x, held)| {
            let at = Some(Pt { x, y: x / 10.0 });
            let hit = Hit::new(at, rail());
            if shifts {
                let told = drag.on_input(&mut state, shift(held), &hit, now);
                assert_eq!(told, Outcome::IGNORED);
            }
            let input = Input::Pointer(mouse_input(phase, at));
            phase = PointerPhase::Move;
            drag.on_input(&mut state, input, &hit, now)
        })
    };
    assert_eq!(walk(true), walk(false));
}

#[kithara::test]
fn a_key_steps_the_value_unless_a_shortcut_holds_it() {
    let dial = dial();
    let plain = Modifiers::default();
    let control = Modifiers::new(false, true, false, false);
    let mut state = ScalarState::default();
    let now = Instant::now();
    let mut send = |k, mods| dial.on_input(&mut state, key(k, mods), &hit(100.0), now);
    for (pressed, expected) in [
        (Key::ArrowUp, Outcome::set(0.625)),
        (Key::ArrowRight, Outcome::set(0.625)),
        (Key::ArrowDown, Outcome::set(0.375)),
        (Key::ArrowLeft, Outcome::set(0.375)),
        (Key::Home, Outcome::set(0.0)),
        (Key::End, Outcome::set(1.0)),
        (Key::Enter, Outcome::set(0.25)),
        (Key::Space, Outcome::set(0.25)),
        (Key::Escape, Outcome::IGNORED),
        (Key::character("0", None), Outcome::IGNORED),
    ] {
        assert_eq!(send(pressed, plain), expected, "{pressed:?}");
        assert_eq!(
            send(pressed, control),
            Outcome::IGNORED,
            "{pressed:?} with control"
        );
    }
    assert_eq!(
        drag(0.5).on_input(&mut state, key(Key::ArrowUp, plain), &hit(17.0), now),
        Outcome::IGNORED,
        "a track without keys leaves them to whoever is behind"
    );
}

#[kithara::test]
fn keyboard_edit_reanchors_an_active_drag() {
    let dial = dial();
    let mut state = ScalarState::default();
    let now = Instant::now();
    let mut send = |input, y| dial.on_input(&mut state, input, &hit(y), now);
    send(pointer(PointerPhase::Down), 25.0);
    send(moved(17.0), 17.0);
    let home = key(Key::Home, Modifiers::default());
    assert_eq!(send(home, 17.0), Outcome::set(0.0));
    assert_eq!(send(moved(16.0), 16.0), Outcome::set(1.0 / 128.0));
}
