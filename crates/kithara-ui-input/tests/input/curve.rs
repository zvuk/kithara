use kithara_platform::time::Instant;
use kithara_test_utils::kithara;
use kithara_ui_draw::Pt;
use kithara_ui_input::{
    CursorShape, Curve, CurveError, CurvedScalar, Detent,
    Direction::{self, Clockwise, Counterclockwise},
    Hit, Hover, Input, PointerId, PointerInput,
    PointerPhase::{Cancel, DoubleClick, Down, Move, Up},
    Projection::{self, Angular, Vertical},
    mouse,
    recognizers::{Scalar, ScalarState},
};

const CENTER: Pt = pt(5., 5.);
const BAND: Detent = band(4., 5., 6.);

const fn band(low: f64, value: f64, high: f64) -> Detent {
    Detent { value, low, high }
}

const fn pt(x: f32, y: f32) -> Pt {
    Pt { x, y }
}

fn angular(curve: Curve) -> CurvedScalar {
    CurvedScalar::new(curve, Angular, 0., 1., [0., 1.], None).expect("unit arc")
}

fn arc() -> Curve {
    Curve::new(CENTER, 4., 0., 0.5, Clockwise).expect("valid curve")
}

fn spec(projection: Projection, detent: Option<Detent>) -> CurvedScalar {
    CurvedScalar::new(arc(), projection, 0., 10., [0., 10.], detent).expect("valid curve")
}

#[kithara::test]
fn directed_arcs_cross_the_seam_and_clamp_to_the_nearest_end() {
    for (direction, start, sign) in [(Clockwise, -0.25, 1.), (Counterclockwise, 1.25, -1.)] {
        let s = angular(Curve::new(CENTER, 4., start, 0.5, direction).expect("half turn"));
        let vertical = |dy: f32| pt(5., 5. + sign * dy);
        let handles = [-1., 0.5, 2.].map(|f| s.handle(f));
        assert_eq!(handles, [vertical(-4.), pt(9., 5.), vertical(4.)]);
        for f in [0., 0.125, 0.5, 0.875, 1.] {
            let projected = s.project(s.handle(f), 0.);
            assert!(projected.is_some_and(|v| (v - f).abs() < 1e-6));
        }
        let left = |dy| s.project(pt(1., vertical(dy).y), 0.);
        assert_eq!([-1., 0., 1.].map(left), [Some(0.), Some(0.), Some(1.)]);
    }
}

#[kithara::test]
fn vertical_projection_ignores_x_and_the_handle_ignores_projection_and_detent() {
    let v = spec(Vertical, Some(BAND));
    let points = [pt(0., 5.), pt(10., 5.), pt(5., -1.), pt(5., 11.)];
    let expected = [0.5, 0.5, 1., 0.].map(Some);
    assert_eq!(points.map(|p| v.project(p, 0.)), expected);
    assert_eq!(v.handle(0.4), spec(Angular, Some(BAND)).handle(0.4));
    assert_ne!(v.handle(0.4), v.handle(0.5));
    assert_eq!(v.project(pt(f32::NAN, 0.), 0.), None);
}

#[kithara::test]
fn detent_includes_both_bounds_before_narrowing() {
    let s = spec(Vertical, Some(BAND));
    let snap = |f| s.apply_detent(f);
    let outside = [0.3, 0.399999999, 0.600000001, 0.7];
    assert_eq!(outside.map(snap), outside);
    assert_eq!([0.4, 0.5, 0.6].map(snap), [0.5; 3]);
    assert_eq!([-1., 2.].map(snap), [0., 1.]);
    let exact = spec(Vertical, Some(band(5., 5., 5.)));
    assert_eq!([0.4, 0.5].map(|f| exact.apply_detent(f)), [0.4, 0.5]);
}

#[kithara::test]
fn captured_projection_keeps_the_raw_angle_across_poles_and_invalid_motion() {
    let snapped = spec(Angular, Some(BAND));
    let bare = spec(Angular, None);
    let mut state = ScalarState::default();
    let now = Instant::now();
    let mut sample = |spec, phase, x, y, current| {
        let p = Some(pt(x, y));
        let input = Input::Pointer(mouse(phase, p));
        let hit = Hit::new(p, super::area(10., 20., 10., 10.));
        let drag = Scalar::curved(Hover::new(CursorShape::ResizeV), spec, current);
        drag.on_input(&mut state, input, &hit, now).value()
    };
    assert_eq!(sample(snapped, Down, 9., 25., 0.3), None);
    assert_eq!(sample(snapped, Down, 15., 25., 0.3), Some(0.3));
    assert_eq!(sample(snapped, Move, 25., 35., 0.7), Some(0.25));
    assert_eq!(sample(snapped, Move, 15., f32::NAN, 0.7), None);
    assert_eq!(sample(snapped, Move, 15., 25., 0.7), Some(0.25));

    let raw = bare.project(pt(7., 15.), 0.).expect("finite point");
    assert_eq!(sample(snapped, Move, 17., 35., 0.7), Some(0.5));
    let pole = sample(bare, Move, 15., 25., 0.5).expect("retained angle");
    assert!((f64::from(pole) - raw).abs() < 1e-6);
    assert_eq!(sample(snapped, Cancel, 15., 25., 0.7), None);
    assert_eq!(sample(snapped, Move, 15., 25., 0.7), None);
    assert_eq!(sample(snapped, Down, 15., 25., f32::NAN), None);
    assert!(!state.captures_pointer());
}

#[kithara::test]
fn only_the_drag_owner_can_move_or_release_a_scalar() {
    let scalar = Scalar::curved(Hover::new(CursorShape::ResizeV), spec(Vertical, None), 0.);
    let mut state = ScalarState::default();
    let hit = Hit::new(Some(CENTER), super::area(0., 0., 10., 10.));
    let now = Instant::now();
    let mut send = |id, phase| {
        let p = PointerInput::new(PointerId::finger(id), None, phase, hit.at(), 1);
        let result = scalar.on_input(&mut state, Input::Pointer(p), &hit, now);
        result.is_captured()
    };
    assert!(send(2, Down));
    let foreign = [Down, Move, Up, Cancel, DoubleClick];
    assert_eq!(foreign.map(|phase| send(1, phase)), [false; 5]);
    assert!(send(2, Move) && send(2, Up));
    assert!(!state.captures_pointer());
}

#[kithara::test]
fn invalid_geometry_and_overflow_fail_before_capture() {
    let build = |c, r, a, s| Curve::new(c, r, a, s, Clockwise);
    let sweeps = [-1., 0., 1., 2.].map(|s| build(CENTER, 1., 0., s));
    assert_eq!(sweeps, [Err(CurveError::Sweep); 4]);
    let radii = [-1., 0.].map(|r| build(CENTER, r, 0., 0.5));
    assert_eq!(radii, [Err(CurveError::Radius); 2]);
    for n in [f32::MIN, f32::MAX] {
        let edges = [pt(n, 0.), pt(0., n)].map(|p| build(p, f32::MAX, 0., 0.5));
        assert_eq!(edges, [Err(CurveError::Extent); 2]);
    }
    let make = |top, h, r, d| CurvedScalar::new(arc(), Vertical, top, h, r, d);
    let range = [0., 10.];
    let heights = [-1., 0.].map(|h| make(0., h, range, None));
    assert_eq!(heights, [Err(CurveError::Height); 2]);
    let max = f32::MAX;
    assert_eq!(make(max, max, range, None), Err(CurveError::Extent));
    let ranges = [[1., 1.], [2., 1.], [f64::MIN, f64::MAX]];
    let invalid = ranges.map(|r| make(0., 1., r, None));
    assert_eq!(invalid, [Err(CurveError::Range); 3]);
    let detent = |d| make(0., 1., range, Some(d));
    for (low, value, high) in [(-1., 5., 6.), (4., 3., 6.), (4., 7., 6.), (4., 5., 11.)] {
        assert_eq!(detent(band(low, value, high)), Err(CurveError::Detent));
    }
    for n in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let b = f64::from(n);
        let error = CurveError::NonFinite;
        assert_eq!(build(pt(n, CENTER.y), 1., 0., 0.5), Err(error));
        assert_eq!(build(pt(CENTER.x, n), 1., 0., 0.5), Err(error));
        assert_eq!(build(CENTER, n, 0., 0.5), Err(error));
        assert_eq!(build(CENTER, 1., b, 0.5), Err(error));
        assert_eq!(build(CENTER, 1., 0., b), Err(error));
        assert_eq!(make(n, 1., range, None), Err(error));
        assert_eq!(make(0., n, range, None), Err(error));
        assert_eq!(make(0., 1., [b, 1.], None), Err(error));
        assert_eq!(make(0., 1., [0., b], None), Err(error));
        assert_eq!(detent(Detent { low: b, ..BAND }), Err(error));
        assert_eq!(detent(Detent { high: b, ..BAND }), Err(error));
        assert_eq!(detent(Detent { value: b, ..BAND }), Err(error));
    }
}

#[kithara::test]
#[case::low(10., 2., 8., 0.3)]
#[case::high(10., 2., 6., 0.3)]
#[case::sevenths(7., 1., 6., 2. / 7.)]
fn vertical_detent_edges(#[case] h: f32, #[case] low: f64, #[case] y: f32, #[case] value: f32) {
    let d = Some(band(low, low + 1., low + 2.));
    let range = [0., f64::from(h)];
    let spec = CurvedScalar::new(arc(), Vertical, 0., h, range, d).expect("valid detent");
    assert_eq!(drag(spec, h, 5., y), Some(value));
}

fn drag(spec: CurvedScalar, height: f32, x: f32, y: f32) -> Option<f32> {
    let hit = Hit::new(Some(pt(x, y)), super::area(0., 0., 10., height));
    let scalar = Scalar::curved(Hover::new(CursorShape::ResizeV), spec, 0.);
    let input = Input::Pointer(mouse(Down, hit.at()));
    let mut state = ScalarState::default();
    let now = Instant::now();
    scalar.on_input(&mut state, input, &hit, now).value()
}

#[kithara::test]
#[case(Clockwise, 0.3, 0.4, -1.)]
#[case(Clockwise, 0.25, 0.5, -1.)]
#[case(Counterclockwise, 0.75, 0.5, 1.)]
fn arc_tie(#[case] dir: Direction, #[case] start: f64, #[case] sweep: f64, #[case] side: f32) {
    let spec = angular(Curve::new(CENTER, 4., start, sweep, dir).expect("valid arc"));
    assert_eq!(spec.project(pt(9., 5.), 0.), Some(0.));
    assert_eq!(spec.project(pt(9., 5. + side * 0.000001), 0.), Some(1.));
}

#[kithara::test]
#[case(2_f64.powi(53), 2_f64.powi(53) + 2.)]
#[case(0., f64::from_bits(1))]
fn unmatched_detents_preserve_midpoints(#[case] min: f64, #[case] max: f64) {
    for detent in [None, Some(band(min, min, min))] {
        let scalar = CurvedScalar::new(arc(), Vertical, 0., 10., [min, max], detent).expect("arc");
        assert_eq!(scalar.apply_detent(0.5), 0.5);
        assert_eq!(drag(scalar, 10., 5., 5.), Some(0.5));
    }
}

#[kithara::test]
#[case(Counterclockwise, -0.3)]
#[case(Clockwise, 0.3)]
#[case(Counterclockwise, -1.3)]
#[case(Clockwise, 1.3)]
fn signed_starts_preserve_exact_ties(#[case] direction: Direction, #[case] start: f64) {
    let make = |s| angular(Curve::new(CENTER, 4., start, s, direction).expect("signed start"));
    let right = pt(9., 5.);
    let scalar = make(1. - 2. * start.fract().abs());
    assert_eq!(scalar.project(right, 0.), Some(0.));
    let nearest = f64::from(start.abs() > 1.);
    assert_eq!(make(0.4).project(right, 0.), Some(nearest));
    let dy = if start < 0. { -3.804226 } else { 3.804226 };
    for (f, y) in [(0., 5. + dy), (1., 5. - dy)] {
        let point = scalar.handle(f);
        assert!((point.x - 3.763932).abs() < 1e-5 && (point.y - y).abs() < 1e-5);
    }
}

#[kithara::test]
fn angular_detent_edges_survive_the_pole() -> Result<(), CurveError> {
    let center = pt(50., 50.);
    let area = super::area(0., 0., 100., 100.);
    for (direction, sign, y) in [(Clockwise, 1., 90.), (Counterclockwise, -1., 10.)] {
        let arc = Curve::new(center, 40., sign * 0.125, 0.625, direction)?;
        for (band, expected) in [(band(0., 1., 2.), 0.1), (band(2., 5., 8.), 0.5)] {
            let spec = CurvedScalar::new(arc, Angular, 0., 100., [0., 10.], Some(band))?;
            let scalar = Scalar::curved(Hover::new(CursorShape::ResizeV), spec, 0.);
            let mut state = ScalarState::default();
            for (phase, at) in [(Down, pt(50., y)), (Move, center)] {
                let input = Input::Pointer(mouse(phase, Some(at)));
                let hit = Hit::new(Some(at), area);
                let out = scalar.on_input(&mut state, input, &hit, Instant::now());
                assert_eq!(out.value(), Some(expected));
            }
        }
    }
    Ok(())
}

#[kithara::test]
fn narrow_turns_keep_interior_offsets() -> Result<(), CurveError> {
    let x = 2_f32.powi(-60);
    let spec = angular(Curve::new(pt(x, 0.), 1., 0.25, f64::from(x), Clockwise)?);
    let f = std::f64::consts::TAU.recip();
    let projected = spec.project(pt(0., 1.), 0.).expect("interior point");
    assert!((projected - f).abs() < 1e-14);
    assert!(spec.handle(f).x.abs() < x * 1e-6);
    let r = 2_f32.powi(60);
    let arc = Curve::new(pt(-r, 60.), r, -0.07500000000000001, 0.1, Clockwise)?;
    let spec = angular(arc);
    assert!((spec.handle(0.75).y - (60. - 8. * std::f32::consts::TAU)).abs() < 1e-5);
    let y = 2_f32.powi(32);
    let sweep = (f64::from(y) + 60.) * f / f64::from(r);
    let spec = angular(Curve::new(pt(r, -y), r, 0.5, sweep, Counterclockwise)?);
    assert!(spec.handle(1.).distance(pt(8., 60.)) < 1e-4);
    let start = 2_f64.powi(-56) * f;
    for radius in [2_f32.powi(112), 2_f32.powi(116)] {
        let sweep = 60. * f / f64::from(radius);
        let center = pt(-radius, -radius * 2_f32.powi(-56));
        let spec = angular(Curve::new(center, radius, start, sweep, Clockwise)?);
        assert!((spec.handle(1.).y - spec.handle(0.).y - 60.).abs() < 1e-4);
        assert!(spec.handle(0.5625).y > spec.handle(0.5).y);
    }
    Ok(())
}

#[kithara::test]
fn octant_offsets_survive_ties_and_closed_detent_edges() -> Result<(), CurveError> {
    let x = 2_f32.powi(-80);
    let make = |y, sweep| {
        let arc = Curve::new(Pt { x, y }, 1., 0., sweep, Clockwise)?;
        CurvedScalar::new(arc, Angular, 0., 10., [0., 10.], Some(band(4., 4., 5.)))
    };
    let spec = make(2., 0.5)?;
    assert_eq!(spec.project(pt(0., 1.), 0.), Some(1.));
    assert_eq!(drag(spec, 10., 0., 3.), Some(0.5));
    assert_eq!(drag(spec, 10., x, 3.), Some(0.4));
    assert_eq!(drag(make(0., 0.25)?, 10., 1., 1.), Some(0.5));
    Ok(())
}

#[kithara::test]
fn non_octant_boundaries_keep_coordinate_residuals() -> Result<(), CurveError> {
    for (side, end, value) in [(1., 1., 0.5), (-1., 0., 0.29516724)] {
        let x = side * 2_f32.powi(-53);
        let center = Pt { x, y: -x / 2. };
        let a = 0.07379180882521663;
        let make = |start, sweep, dir, d| {
            let c = Curve::new(center, 1., start, sweep, dir)?;
            CurvedScalar::new(c, Angular, 0., 10., [0., 1.], d)
        };
        let arc = make(a - 0.0625, 0.875, Counterclockwise, None)?;
        let snap = make(0., 0.25, Clockwise, Some(band(4. * a, 0.5, 1.)))?;
        assert_eq!(arc.project(pt(2., 1.), 0.), Some(end));
        assert_eq!(drag(snap, 10., 2., 1.), Some(value));
    }
    Ok(())
}
