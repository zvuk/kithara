use kithara_platform::time::Instant;
use kithara_test_utils::kithara;
use kithara_ui_draw::{Pt, Rect};
use kithara_ui_input::{
    CursorShape, Curve, CurveError, CurvedScalar, Detent, Direction, Hit, Hover, Input,
    PointerPhase::{Cancel, Down, Move},
    Projection, mouse,
    recognizers::{Scalar, ScalarState},
};

const CENTER: Pt = Pt { x: 5., y: 5. };
const BAND: Detent = band(4., 5., 6.);

fn invalid<T>(e: CurveError) -> T {
    panic!("invalid curve fixture: {e:?}")
}

const fn band(low: f64, value: f64, high: f64) -> Detent {
    Detent { value, low, high }
}

fn area(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect { x, y, w, h }
}

fn arc() -> Curve {
    Curve::new(CENTER, 4., 0., 0.5, Direction::Clockwise).unwrap_or_else(invalid)
}

fn spec(projection: Projection, detent: Option<Detent>) -> CurvedScalar {
    CurvedScalar::new(arc(), projection, 0., 10., [0., 10.], detent).unwrap_or_else(invalid)
}

#[kithara::test]
fn directed_arcs_cross_the_seam_and_clamp_to_the_nearest_end() {
    for (direction, start, sign) in [
        (Direction::Clockwise, -0.25, 1.),
        (Direction::Counterclockwise, 1.25, -1.),
    ] {
        let curve = Curve::new(CENTER, 4., start, 0.5, direction).unwrap_or_else(invalid);
        let s = CurvedScalar::new(curve, Projection::Angular, 0., 1., [0., 1.], None)
            .unwrap_or_else(invalid);
        let vertical = |dy: f32| Pt {
            x: 5.,
            y: 5. + sign * dy,
        };
        assert_eq!(s.handle(-1.), vertical(-4.));
        assert_eq!(s.handle(0.5), Pt { x: 9., y: 5. });
        assert_eq!(s.handle(2.), vertical(4.));
        for f in [0., 0.125, 0.5, 0.875, 1.] {
            assert!(
                s.project(s.handle(f), 0.)
                    .is_some_and(|v| (v - f).abs() < 1e-6)
            );
        }
        for (dy, expected) in [(-1., 0.), (0., 0.), (1., 1.)] {
            let left = Pt {
                x: 1.,
                ..vertical(dy)
            };
            assert_eq!(s.project(left, 0.), Some(expected));
        }
    }
}

#[kithara::test]
fn vertical_projection_ignores_x_and_the_handle_ignores_projection_and_detent() {
    let v = spec(Projection::Vertical, Some(BAND));
    for (x, y, f) in [(0., 5., 0.5), (10., 5., 0.5), (5., -1., 1.), (5., 11., 0.)] {
        assert_eq!(v.project(Pt { x, y }, 0.), Some(f));
    }
    assert_eq!(
        v.handle(0.4),
        spec(Projection::Angular, Some(BAND)).handle(0.4)
    );
    assert_ne!(v.handle(0.4), v.handle(0.5));
    assert_eq!(v.project(Pt { x: f32::NAN, y: 0. }, 0.), None);
}

#[kithara::test]
fn detent_includes_both_bounds_before_narrowing() {
    let s = spec(Projection::Vertical, Some(BAND));
    for (raw, expected) in [
        (0.3, 0.3),
        (0.4, 0.5),
        (0.5, 0.5),
        (0.6, 0.5),
        (0.7, 0.7),
        (0.399999999, 0.399999999),
        (0.600000001, 0.600000001),
        (-1., 0.),
        (2., 1.),
    ] {
        assert!((s.apply_detent(raw) - expected).abs() < 1e-14);
    }
    let exact = spec(Projection::Vertical, Some(band(5., 5., 5.)));
    assert_eq!(exact.apply_detent(0.4), 0.4);
    assert_eq!(exact.apply_detent(0.5), 0.5);
}

#[kithara::test]
fn captured_projection_keeps_the_raw_angle_across_poles_and_invalid_motion() {
    let snapped = spec(Projection::Angular, Some(BAND));
    let bare = spec(Projection::Angular, None);
    let mut state = ScalarState::default();
    let now = Instant::now();
    let area = area(10., 20., 10., 10.);
    let mut sample = |spec, phase, x, y, current| {
        let p = Some(Pt { x, y });
        let input = Input::Pointer(mouse(phase, p));
        Scalar::curved(Hover::new(CursorShape::ResizeV), spec, current)
            .on_input(&mut state, input, &Hit::new(p, area), now)
            .value()
    };
    assert_eq!(sample(snapped, Down, 9., 25., 0.3), None);
    assert_eq!(sample(snapped, Down, 15., 25., 0.3), Some(0.3));
    assert_eq!(sample(snapped, Move, 25., 35., 0.7), Some(0.25));
    assert_eq!(sample(snapped, Move, 15., f32::NAN, 0.7), None);
    assert_eq!(sample(snapped, Move, 15., 25., 0.7), Some(0.25));

    let raw = bare
        .project(Pt { x: 7., y: 15. }, 0.)
        .unwrap_or_else(|| panic!("finite point"));
    assert_eq!(sample(snapped, Move, 17., 35., 0.7), Some(0.5));
    let pole = sample(bare, Move, 15., 25., 0.5).unwrap_or_else(|| panic!("retained angle"));
    assert!((f64::from(pole) - raw).abs() < 1e-6);
    assert_eq!(sample(snapped, Cancel, 15., 25., 0.7), None);
    assert_eq!(sample(snapped, Move, 15., 25., 0.7), None);
    assert_eq!(sample(snapped, Down, 15., 25., f32::NAN), None);
    assert!(!state.captures_pointer());
}

#[kithara::test]
fn invalid_geometry_and_overflow_fail_before_capture() {
    let build = |c, r, a, s| Curve::new(c, r, a, s, Direction::Clockwise);
    for sweep in [-1., 0., 1., 2.] {
        assert_eq!(build(CENTER, 1., 0., sweep), Err(CurveError::Sweep));
    }
    for radius in [-1., 0.] {
        assert_eq!(build(CENTER, radius, 0., 0.5), Err(CurveError::Radius));
    }
    for (x, y) in [
        (f32::MAX, 0.),
        (f32::MIN, 0.),
        (0., f32::MAX),
        (0., f32::MIN),
    ] {
        assert_eq!(
            build(Pt { x, y }, f32::MAX, 0., 0.5),
            Err(CurveError::Extent)
        );
    }
    let make = |top, h, r, d| CurvedScalar::new(arc(), Projection::Vertical, top, h, r, d);
    let range = [0., 10.];
    for h in [-1., 0.] {
        assert_eq!(make(0., h, range, None), Err(CurveError::Height));
    }
    assert_eq!(
        make(f32::MAX, f32::MAX, range, None),
        Err(CurveError::Extent)
    );
    for r in [[1., 1.], [2., 1.], [f64::MIN, f64::MAX]] {
        assert_eq!(make(0., 1., r, None), Err(CurveError::Range));
    }
    for (low, value, high) in [(-1., 5., 6.), (4., 3., 6.), (4., 7., 6.), (4., 5., 11.)] {
        assert_eq!(
            make(0., 1., range, Some(Detent { low, value, high })),
            Err(CurveError::Detent)
        );
    }
    for n in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let b = f64::from(n);
        for result in [
            build(Pt { x: n, ..CENTER }, 1., 0., 0.5),
            build(Pt { y: n, ..CENTER }, 1., 0., 0.5),
            build(CENTER, n, 0., 0.5),
            build(CENTER, 1., b, 0.5),
            build(CENTER, 1., 0., b),
        ] {
            assert_eq!(result, Err(CurveError::NonFinite));
        }
        for result in [
            make(n, 1., range, None),
            make(0., n, range, None),
            make(0., 1., [b, 1.], None),
            make(0., 1., [0., b], None),
            make(0., 1., range, Some(Detent { low: b, ..BAND })),
            make(0., 1., range, Some(Detent { high: b, ..BAND })),
            make(0., 1., range, Some(Detent { value: b, ..BAND })),
        ] {
            assert_eq!(result, Err(CurveError::NonFinite));
        }
    }
}

#[kithara::test]
fn vertical_drag_includes_closed_detent_edges() -> Result<(), CurveError> {
    for (height, max, low, y, expected) in [
        (10., 10., 2., 8., 0.3),
        (10., 10., 2., 6., 0.3),
        (7., 7., 1., 6., 2. / 7.),
    ] {
        let d = Some(band(low, low + 1., low + 2.));
        let spec = CurvedScalar::new(arc(), Projection::Vertical, 0., height, [0., max], d)?;
        assert_eq!(drag(spec, height, 5., y), Some(expected));
    }
    Ok(())
}

fn drag(spec: CurvedScalar, height: f32, x: f32, y: f32) -> Option<f32> {
    let p = Some(Pt { x, y });
    let hit = Hit::new(p, area(0., 0., 10., height));
    let scalar = Scalar::curved(Hover::new(CursorShape::ResizeV), spec, 0.);
    let input = Input::Pointer(mouse(Down, p));
    let mut state = ScalarState::default();
    scalar
        .on_input(&mut state, input, &hit, Instant::now())
        .value()
}

#[kithara::test]
#[case(Direction::Clockwise,0.3,0.4,-1.)]
#[case(Direction::Clockwise,0.25,0.5,-1.)]
#[case(Direction::Counterclockwise, 0.75, 0.5, 1.)]
fn arc_tie_prefers_start(
    #[case] direction: Direction,
    #[case] start: f64,
    #[case] sweep: f64,
    #[case] side: f32,
) {
    let curve = Curve::new(CENTER, 4., start, sweep, direction).unwrap_or_else(invalid);
    let spec = CurvedScalar::new(curve, Projection::Angular, 0., 1., [0., 1.], None)
        .unwrap_or_else(invalid);
    assert_eq!(spec.project(Pt { x: 9., y: 5. }, 0.), Some(0.));
    let near = Pt {
        x: 9.,
        y: 5. + side * 0.000001,
    };
    assert_eq!(spec.project(near, 0.), Some(1.));
}

#[kithara::test]
#[case(2_f64.powi(53), 2_f64.powi(53) + 2.)]
#[case(0., f64::from_bits(1))]
fn unmatched_detents_preserve_midpoints(#[case] min: f64, #[case] max: f64) {
    for detent in [None, Some(band(min, min, min))] {
        let scalar = CurvedScalar::new(arc(), Projection::Vertical, 0., 10., [min, max], detent)
            .unwrap_or_else(invalid);
        assert_eq!(scalar.apply_detent(0.5), 0.5);
        assert_eq!(drag(scalar, 10., 5., 5.), Some(0.5));
    }
}

#[kithara::test]
#[case(Direction::Counterclockwise, -0.3)]
#[case(Direction::Clockwise, 0.3)]
#[case(Direction::Counterclockwise, -1.3)]
#[case(Direction::Clockwise, 1.3)]
fn signed_starts_preserve_exact_ties(#[case] direction: Direction, #[case] start: f64) {
    let make = |sweep| {
        let curve = Curve::new(CENTER, 4., start, sweep, direction).unwrap_or_else(invalid);
        CurvedScalar::new(curve, Projection::Angular, 0., 1., [0., 1.], None)
            .unwrap_or_else(invalid)
    };
    let right = Pt { x: 9., y: 5. };
    let scalar = make(1. - 2. * start.fract().abs());
    assert_eq!(scalar.project(right, 0.), Some(0.));
    assert_eq!(
        make(0.4).project(right, 0.),
        Some(if start.abs() > 1. { 1. } else { 0. })
    );
    let dy = if start < 0. { -3.804226 } else { 3.804226 };
    for (f, y) in [(0., 5. + dy), (1., 5. - dy)] {
        let point = scalar.handle(f);
        assert!((point.x - 3.763932).abs() < 1e-5 && (point.y - y).abs() < 1e-5);
    }
}

#[kithara::test]
fn angular_detent_edges_survive_the_pole() -> Result<(), CurveError> {
    let center = Pt { x: 50., y: 50. };
    let area = area(0., 0., 100., 100.);
    for (direction, sign, y) in [
        (Direction::Clockwise, 1., 90.),
        (Direction::Counterclockwise, -1., 10.),
    ] {
        let arc = Curve::new(center, 40., sign * 0.125, 0.625, direction)?;
        for (low, value, high) in [(0., 1., 2.), (2., 5., 8.)] {
            let band = Detent { value, low, high };
            let spec =
                CurvedScalar::new(arc, Projection::Angular, 0., 100., [0., 10.], Some(band))?;
            let scalar = Scalar::curved(Hover::new(CursorShape::ResizeV), spec, 0.);
            let mut state = ScalarState::default();
            let edge = Pt { y, x: 50. };
            for (phase, at) in [(Down, edge), (Move, center)] {
                let input = Input::Pointer(mouse(phase, Some(at)));
                let hit = Hit::new(Some(at), area);
                let out = scalar.on_input(&mut state, input, &hit, Instant::now());
                assert_eq!(out.value(), Some(if low == 0. { 0.1 } else { 0.5 }));
            }
        }
    }
    Ok(())
}

#[kithara::test]
fn narrow_turns_keep_interior_offsets() -> Result<(), CurveError> {
    let x = 2_f32.powi(-60);
    let arc = Curve::new(
        Pt { x, y: 0. },
        1.,
        0.25,
        f64::from(x),
        Direction::Clockwise,
    )?;
    let spec = CurvedScalar::new(arc, Projection::Angular, 0., 1., [0., 1.], None)?;
    let f = std::f64::consts::TAU.recip();
    assert!(
        spec.project(Pt { x: 0., y: 1. }, 0.)
            .is_some_and(|v| (v - f).abs() < 1e-14)
    );
    assert!(spec.handle(f).x.abs() < x * 1e-6);
    Ok(())
}

#[kithara::test]
fn octant_offsets_survive_ties_and_closed_detent_edges() -> Result<(), CurveError> {
    let x = 2_f32.powi(-80);
    let make = |y, sweep| {
        let arc = Curve::new(Pt { x, y }, 1., 0., sweep, Direction::Clockwise)?;
        let band = band(4., 4., 5.);
        CurvedScalar::new(arc, Projection::Angular, 0., 10., [0., 10.], Some(band))
    };
    let spec = make(2., 0.5)?;
    assert_eq!(spec.project(Pt { x: 0., y: 1. }, 0.), Some(1.));
    assert_eq!(drag(spec, 10., 0., 3.), Some(0.5));
    assert_eq!(drag(spec, 10., x, 3.), Some(0.4));
    assert_eq!(drag(make(0., 0.25)?, 10., 1., 1.), Some(0.5));
    Ok(())
}

#[kithara::test]
#[case(1., 1., 0.5)]
#[case(-1., 0., 0.29516724)]
fn non_octant_boundaries_keep_coordinate_residuals(
    #[case] side: f32,
    #[case] end: f64,
    #[case] value: f32,
) -> Result<(), CurveError> {
    let x = side * 2_f32.powi(-53);
    let center = Pt { x, y: -x / 2. };
    let a = 0.07379180882521663;
    let make = |start, sweep, dir, d| {
        let c = Curve::new(center, 1., start, sweep, dir)?;
        CurvedScalar::new(c, Projection::Angular, 0., 10., [0., 1.], d)
    };
    let arc = make(a - 0.0625, 0.875, Direction::Counterclockwise, None)?;
    let snap = make(0., 0.25, Direction::Clockwise, Some(band(4. * a, 0.5, 1.)))?;
    let end_at = arc.project(Pt { x: 2., y: 1. }, 0.);
    assert_eq!((end_at, drag(snap, 10., 2., 1.)), (Some(end), Some(value)));
    Ok(())
}
