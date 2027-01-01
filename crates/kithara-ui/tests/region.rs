#![cfg(any(feature = "iced", feature = "masonry"))]
use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    draw::{DrawBuffers, DrawCmd, DrawList, DrawListBuilder, Geom, Pt, Rect, Verb},
    interact::{
        Hit, Input, Key, Modifiers, PointerButton as Button, PointerInput, PointerOwnership,
        PointerPhase, mouse, recognizers::Edge,
    },
    region::{Axis, Band, Change, Edit, Editor, Error, Frame, Handle, Region, Source, Wave},
    render::{WaveBands, WaveBucket, custom::TextMeasurer},
    shaping::TextContext,
};

type Pair = [f64; 2];
const AREA: Rect = rect(0., 100., 20.);
const SOURCE: Source = Source {
    key: 1,
    revision: 7,
};

fn region() -> Region {
    model([0., 10.], [0., 10.], [2., 6.], 1.)
}

fn model(extent: Pair, trim: Pair, fade: Pair, step: f64) -> Region {
    Region {
        source: SOURCE,
        extent,
        trim,
        fade,
        step,
    }
}

fn default_editor() -> Editor {
    Editor::new(region(), axis()).expect("invariant: default region is valid")
}

fn axis() -> Axis {
    Axis::new([0., 10.], 3.).expect("invariant: the cursor lies inside the test axis")
}

fn oriented(forward: bool) -> impl Fn(f64, f64) -> Pair {
    move |a, b| if forward { [a, b] } else { [-b, -a] }
}

fn binade() -> (f64, f64) {
    (2_f64.powi(30), 2_f64.powi(-22))
}

fn key_input(key: Key<'_>) -> Input<'_> {
    Input::KeyPressed {
        key,
        modifiers: Modifiers::default(),
        text: None,
    }
}

const fn rect(x: f32, w: f32, h: f32) -> Rect {
    Rect { x, w, h, y: 0. }
}

fn bounds(w: f32) -> Rect {
    rect(0., w, 80.)
}

fn point(x: f32) -> Pt {
    Pt { x, y: 1. }
}

fn preview(edit: Option<Edit>) -> Change {
    let Some(Edit::Preview(change)) = edit else {
        panic!()
    };
    change
}

fn assert_commit(editor: &mut Editor, area: Rect, x: f32, expected: Pair) {
    let change = preview(editor.drag(area, point(x)));
    assert_eq!(change.pair, expected);
    assert_eq!(editor.release(), Some(Edit::Commit(change)));
}

const START: Handle = Handle {
    band: Band::Fade,
    edge: Edge::Min,
};

fn wave(buckets: &[WaveBucket]) -> Wave<'_> {
    Wave {
        source: SOURCE,
        buckets,
        bands: WaveBands::Three,
    }
}

fn bars(wave: Wave<'_>, frame: Frame) -> DrawList {
    let mut list = DrawListBuilder::default();
    wave.backdrop(&mut list, frame, builtin::skin())
        .expect("matching wave revision");
    list.finish()
}

fn peak_x(list: &DrawList) -> f32 {
    list.commands()
        .iter()
        .filter_map(|cmd| match cmd {
            DrawCmd::Fill {
                geom: Geom::Path(path),
                ..
            } => path.verbs().iter().find_map(|verb| match verb {
                Verb::LineTo(p) => Some(*p),
                _ => None,
            }),
            _ => None,
        })
        .min_by(|a, b| a.y.total_cmp(&b.y))
        .expect("wave must draw a peak")
        .x
}

fn decimal_editor(end: f64) -> Editor {
    bands(region().extent, [0., 0.3], [0., end], 0.1, axis())
        .expect("invariant: fade lies inside trim")
}

fn check_unlinked(extent: Pair, fade: Pair, step: f64, edge: Edge, x: f32, expected: f64) {
    let mut editor = fade_editor(extent, fade, step).expect("invariant: valid fade");
    let (view, index) = (editor.frame(AREA).axis, usize::from(edge == Edge::Max));
    editor.focus(Handle { edge, ..START });
    assert!(editor.press(AREA, point(view.x(AREA, fade[index]))));
    editor.drag(AREA, point(x));
    assert_eq!(editor.display(Band::Fade)[index], expected);
}

fn fade_editor(extent: Pair, fade: Pair, step: f64) -> Result<Editor, Error> {
    fade_on_axis(extent, fade, step, Axis::new(extent, extent[0])?)
}

fn fade_on_axis(extent: Pair, fade: Pair, step: f64, axis: Axis) -> Result<Editor, Error> {
    bands(extent, extent, fade, step, axis)
}

fn bands(extent: Pair, trim: Pair, fade: Pair, step: f64, axis: Axis) -> Result<Editor, Error> {
    Editor::new(model(extent, trim, fade, step), axis)
}

fn linked(mut editor: Editor) -> Editor {
    editor.link(Band::Fade, true);
    editor
}

fn drag_linked_fade(editor: Editor, edge: Edge, x: f32) -> Pair {
    let mut editor = linked(editor);
    editor.focus(Handle { edge, ..START });
    assert!(editor.press(AREA, point(x)));
    let change = preview(editor.drag(AREA, point(100. - x)));
    assert_eq!(editor.release(), Some(Edit::Commit(change)));
    change.pair
}

type Snap = (Edge, f32, f32, Vec<f64>, Pair, Band);
const GAP: f64 = 1. / S;
const HALF: f64 = TWO52 / 2.;
const Q49: f64 = TWO52 / 8.;
const MID: Pair = [HALF - 1025.75, HALF - 1.25];
const TWO52: f64 = 4_503_599_627_370_496.;
const A: f64 = -36_028_797_018_963_968.;
const B: f64 = -6_755_399_441_055_744.;
const S: f64 = 1_048_576.;
const D: f64 = 9_007_199_003_082_752.;
const F: Pair = [0.5, 1.5 - f64::EPSILON];

fn assert_cursor(command: &DrawCmd, x: f32, h: f32) -> &DrawList {
    let DrawCmd::Clip { list, .. } = command else {
        panic!()
    };
    assert!(
        matches!(list.commands().last(),Some(DrawCmd::Fill{geom:Geom::Rect(r),..}) if r.x+r.w/2.==x && r.h==h)
    );
    list
}

fn assert_halves(list: &DrawList, left: bool, right: bool) {
    for (right_half, expected) in [(false, left), (true, right)] {
        assert_eq!(list.commands()[1..].iter().any(|cmd| {
            matches!(cmd, DrawCmd::Fill {geom: Geom::Rect(r), ..} if (r.x >= 100.) == right_half)
        }), expected);
    }
}

fn local_bars(a: f64, axis: Axis) -> DrawList {
    let buckets = [WaveBucket::from([240; 8]), WaveBucket::from([0; 8])];
    bars(wave(&buckets), wave_frame([a, -a], axis, bounds(200.)))
}

fn wave_frame(extent: Pair, axis: Axis, bounds: Rect) -> Frame {
    Frame {
        source: SOURCE,
        extent,
        axis,
        bounds,
    }
}

macro_rules! region_tests {
    ($($(#[$attr:meta])* fn $name:ident($($arg:ident $(@ $fields:tt)?: $ty:ty),*) { $($body:tt)* })*) => {
        $(
            #[kithara::test]
            $(#[$attr])*
            fn $name($(#[case] $arg: $ty),*) -> Result<(), Error> {
                $($(let $fields = $arg;)?)*
                $($body)*
                Ok(())
            }
        )*
    };
}

region_tests! {
fn coincident_ranges_keep_their_band_and_focused_edge() {
    let mut editor = fade_on_axis(region().extent, [0., 0.], 1., axis()).unwrap(); let p = Pt { x: 0., y: 2. };
    assert_eq!(editor.hit(AREA, p), Some(START));
    let edge = Edge::Max; editor.focus(Handle { edge, ..START }); assert_eq!(editor.hit(AREA, p).unwrap().edge, Edge::Max);
    let trim = editor.hit(AREA, Pt { x: 0., y: 10. }).unwrap(); assert_eq!(trim.band, Band::Trim);
    editor.press(AREA, p);
    assert!(
        matches!(editor.drag(AREA,Pt{x:10.,y:19.}),Some(Edit::Preview(change)) if change.pair==[0.,1.] && change.handle.band==Band::Fade)
    );
}
fn a_linked_shift_stops_at_the_far_bound_and_replacement_cancels_once() {
    let mut editor = linked(default_editor()); editor.press(AREA, Pt { x: 20., y: 2. });
    assert!(
        matches!(editor.drag(AREA,Pt{x:70.,y:2.}),Some(Edit::Preview(change)) if change.pair==[6.,10.])
    );
    let next = Region { source: Source { key: 2, ..SOURCE }, ..region() };
    assert!(
        matches!(editor.bind(next,axis()),Ok(Some(Edit::Cancel(source,START))) if source==SOURCE)
    );
    assert_eq!(editor.release(), None);
}
fn invalid_outer_bounds_are_refused_before_capture() {
    for trim in [[0., 0.], [8., 1.], [-1., 9.], [0., 11.]] {
        assert!(matches!(
            Editor::new(Region { trim, ..region() }, axis()),
            Err(Error::Trim)
        ));
    }
}
fn refusal_restores_each_pair_and_reprojection_is_passive() {
    let mut editor = default_editor(); for (x, y) in [(20., 1.), (0., 19.)] {
        let p = Pt { x: x + 10., y }; editor.press(AREA, Pt { x, y }); let change = preview(editor.drag(AREA, p));
        assert_eq!(editor.drag(AREA, p), None);
        assert_eq!(editor.display(change.handle.band), change.pair);
        assert_eq!(editor.release(), Some(Edit::Commit(change)));
        assert_eq!(editor.release(), None);
        let band = change.handle.band; assert_eq!(editor.display(band), region().pair(band));
    }
    let trimmed = model(region().extent, [4., 5.], [4.5, 4.5], 1.); for next in [trimmed, region()] {
        assert_eq!(editor.replace(next, axis()), Ok(None));
        for band in [Band::Fade, Band::Trim] {
            assert_eq!(editor.display(band), next.pair(band));
        }
    }
}
fn snap_uses_logical_distance_and_filters_before_comparing() {
    let mut editor = default_editor(); assert_eq!(editor.grid(vec![3.], f32::NAN), Err(Error::Grid));
    for (viewport, x, grid, radius, linked, expected) in [
        ([0., 10.], 36., vec![4.], 4., false, 4.), ([0., 10.], 34., vec![4.], 6., false, 4.),
        ([0., 10.], 34., vec![4.], 5.99, false, 3.), ([1., 6.], 48., vec![4.], 6., false, 3.),
        ([0., 10.], 40., vec![5., 3.], 10., false, 3.), ([0., 10.], 64., vec![7., 5., 6.4], 15., true, 5.),
    ] {
        let view = Axis::new(viewport, 3.).unwrap(); editor.replace(region(), view).unwrap();
        editor.grid(grid, radius).unwrap(); editor.link(Band::Fade, linked); editor.press(AREA, point(view.x(AREA, 2.)));
        assert_eq!(preview(editor.drag(AREA, point(x))).pair[0], expected);
        editor.cancel();
    }
}
fn external_wave_borrows_one_revision_across_cursor_and_view_changes() {
    let mut buckets = [WaveBucket::from([20; 8]); 100]; buckets[28..32].fill(WaveBucket::from([240; 8]));
    let (wave, mut region) = (wave(&buckets), region()); region.extent = [0., 100.]; let bounds = Rect { w: 200., ..AREA };
    let mut editor = Editor::new(region, Axis::new([20., 60.], 30.)?)?; let initial = bars(wave, editor.frame(bounds));
    assert!((35. ..65.).contains(&peak_x(&initial)));
    editor.replace(region, Axis::new([10., 50.], 30.)?)?;
    assert!((85. ..115.).contains(&peak_x(&bars(wave, editor.frame(bounds)))));
    let (mut zoomed, mut list) = (None, DrawListBuilder::default());
    for (end, position, x) in [(60., 30., 50.), (40., 30., 100.), (40., 35., 150.)] {
        let axis = Axis::new([20., end], position)?; editor.replace(region, axis)?;
        let frame = wave_frame(region.extent, axis, bounds); assert_eq!(frame, editor.frame(bounds));
        assert_eq!(frame.axis.cursor(bounds), x);
        let painted = bars(wave, frame); if end == 40. {
            assert!((75. ..125.).contains(&peak_x(&painted)));
            assert_eq!(zoomed.get_or_insert_with(|| painted.clone()), &painted);
        } else {
            assert_eq!(initial, painted);
        }
        wave.paint(&mut list, frame, builtin::skin())?;
        assert!(std::ptr::eq(wave.buckets, buckets.as_slice()));
    }
    let drawing = list.finish(); for (command, x) in drawing.commands().iter().zip([50., 100., 150.]) {
        assert_cursor(command, x, bounds.h);
    }
    assert_eq!(drawing.commands().len(), 3);
    region.source.revision += 1; editor.replace(region, Axis::new([20., 60.], 30.)?)?;
    let mut second = [WaveBucket::from([20; 8]); 100]; second[48..52].fill(WaveBucket::from([200; 8]));
    let revised = Wave { source: region.source, buckets: &second, ..wave }; let swapped = bars(revised, editor.frame(bounds));
    assert_ne!(initial, swapped);
    assert!((135. ..165.).contains(&peak_x(&swapped)));
    let mut list = DrawListBuilder::default(); let stale = wave.paint(&mut list, editor.frame(bounds), builtin::skin());
    assert_eq!(stale, Err(Error::Stale));
    region.source = SOURCE; assert_eq!(editor.replace(region, axis()), Err(Error::Stale));
}
fn decimal_steps_reach_the_endpoint_without_inverting_trim() {
    let mut editor = decimal_editor(0.3); editor.press(AREA, point(0.));
    assert_eq!(preview(editor.drag(AREA, point(10.))).pair, [0.3, 0.3]);
}
fn retired_source_cannot_interrupt_a_drag() {
    let mut editor = default_editor(); let next = Region { source: Source { key: 2, revision: 8 }, ..region() };
    editor.bind(next, axis()).unwrap(); assert!(editor.press(AREA, point(20.)));
    assert_eq!(editor.replace(region(), axis()), Err(Error::Stale));
    assert_eq!(editor.accepted(), next);
    assert_eq!(preview(editor.drag(AREA, point(30.))).source, next.source);
}
fn keyboard_and_drag_snap_to_the_same_displayed_grid() {
    let mut editor = default_editor(); editor.grid(vec![4.], 10.).unwrap(); editor.press(AREA, point(20.));
    let change = preview(editor.drag(AREA, point(30.))); assert_eq!(change.pair, [4., 6.]);
    editor.cancel(); let input = editor.input(key_input(Key::ArrowRight), Hit::new(None, AREA));
    assert_eq!(input.value(), Some(Edit::Commit(change)));
}
fn secondary_release_keeps_primary_capture() {
    let mut editor = default_editor(); let mut send = |phase, button, x| {
        let p = Some(point(x)); let mut event = mouse(phase, p); event.button = button;
        editor.input(Input::Pointer(event), Hit::new(p, AREA)).value()
    };
    let (left, right) = (Some(Button::Primary), Some(Button::Secondary)); assert_eq!(send(PointerPhase::Down, left, 20.), None);
    let change = preview(send(PointerPhase::Move, None, 30.)); assert_eq!(send(PointerPhase::Down, right, 30.), None);
    assert_eq!(send(PointerPhase::Up, right, 30.), None);
    let commit = Some(Edit::Commit(change)); assert_eq!(send(PointerPhase::Up, left, 30.), commit);
    assert_eq!(send(PointerPhase::Up, left, 30.), None);
}
fn narrow_window_keeps_wave_bars_under_the_cursor() {
    let axis = Axis::new([50_000_000., 50_000_001.], 50_000_000.5).unwrap();
    let frame = wave_frame([0., 100_000_000.], axis, AREA); let list = bars(wave(&[WaveBucket::from([160; 8]); 128]), frame);
    assert_eq!(frame.axis.cursor(AREA), 50.); let marker = frame.axis.x(AREA, 50_000_000.5);
    assert!(list.commands().iter().any(|cmd| {
        let DrawCmd::Fill{geom:Geom::Path(path),..}=cmd else {return false};
        matches!(path.verbs(),[Verb::MoveTo(a),_,Verb::LineTo(b),..] if a.x<=marker && b.x>=marker && b.x-a.x<10.)
    }));
}
fn nested_region_and_wave_lists_reuse_the_supplied_draw_pool() {
    let (buffers, skin) = (DrawBuffers::default(), builtin::skin());
    let mut context = TextContext::new().unwrap(); let mut text = TextMeasurer::from(&mut context);
    let mut editor = default_editor(); editor.focus(START); let buckets = [WaveBucket::from([160; 8]); 32];
    let (wave, area) = (wave(&buckets), Rect { w: 40., ..AREA }); let mut paint = || {
        let mut list = buffers.list(); let backdrop = |layer: &mut DrawListBuilder, frame| wave.paint(layer, frame, skin);
        editor.paint(&mut list, &mut text, area, skin, backdrop).unwrap();
        drop(list.finish()); buffers.stats()
    };
    let (before, after) = (paint(), paint()); assert_eq!(before.put_drops, 0);
    assert_eq!(after.alloc_misses, before.alloc_misses);
    assert_eq!(after.put_drops, 0);
    assert!(after.home_hits > before.home_hits);
}
fn paired_duration_shift_commits_one_bounded_delta() {
    let mut editor = linked(default_editor()); assert!(editor.press(AREA, point(20.)));
    let at = point(70.); let change = preview(editor.drag(AREA, at)); assert_eq!(change.handle, START);
    assert_eq!(change.pair, [6., 10.]);
    assert_eq!(editor.drag(AREA, at), None);
    assert_eq!(editor.release(), Some(Edit::Commit(change)));
    assert_eq!(editor.release(), None);
    assert_eq!(editor.display(Band::Trim), [0., 10.]);
}
fn narrow_panel_moves_named_inner_handles_off_the_trim_edges() {
    let mut next = Region { fade: region().trim, ..region() };
    let (mut editor, area) = (Editor::new(next, axis()).unwrap(), Rect { w: 8., ..AREA });
    for (edge, name, key, pair) in [
        (Edge::Min, "Fade start", Key::ArrowRight, [1., 10.]), (Edge::Max, "Fade end", Key::ArrowLeft, [1., 9.]),
    ] {
        editor.focus(Handle { edge, ..START }); assert_eq!(editor.focused().unwrap().name(), name);
        let input = key_input(key);
        let Some(Edit::Commit(change)) = editor.input(input, Hit::new(None, area)).value() else { panic!() };
        assert_eq!(change.handle.name(), name);
        assert_eq!(change.pair, pair);
        next.fade = change.pair;
        assert_eq!(editor.replace(next, axis()), Ok(None));
        assert_eq!(editor.display(Band::Trim), [0., 10.]);
    }
}
fn displayed_snap_radius_is_independent_of_device_scale() {
    for scale in [1., 2.] {
        let area = Rect { w: 100. * scale / scale, ..AREA }; for (window, physical_x, expected) in [
            ([0., 10.], 36. * scale, [4., 8.]), ([1., 6.], 52. * scale, [3.5, 7.5]),
        ] {
            let view = Axis::new(window, 3.).unwrap();
            let mut editor = fade_on_axis(region().extent, region().fade, 0.5, view).unwrap();
            editor.grid(vec![4.], 4.).unwrap(); editor.link(Band::Fade, true);
            assert!(editor.press(area, point(view.x(area, 2.))));
            assert_commit(&mut editor, area, physical_x / scale, expected);
        }
    }
}
#[case::mouse(false)] #[case::buttonless(true)] fn double_click_commits_mouse_drag_once(buttonless: bool) {
    let (mut editor, (start, at)) = (default_editor(), (Some(point(20.)), Some(point(30.))));
    let mut send = |p: PointerInput| editor.input(Input::Pointer(p), Hit::new(p.at, AREA));
    assert_eq!(send(mouse(PointerPhase::Down, start)).value(), None);
    let change = preview(send(mouse(PointerPhase::Move, at)).value());
    for button in [Button::Secondary, Button::Auxiliary] {
        for phase in [PointerPhase::Up, PointerPhase::DoubleClick] {
            let mut other = mouse(phase, at); other.button = Some(button); let outcome = send(other);
            assert_eq!(outcome.ownership(), PointerOwnership::Unchanged);
            assert_eq!(outcome.value(), None);
        }
    }
    let mut end = mouse(PointerPhase::DoubleClick, at); if buttonless { end.button = None; }
    let outcome = send(end); assert_eq!(outcome.ownership(), PointerOwnership::Release);
    assert_eq!(outcome.value(), Some(Edit::Commit(change)));
    assert!(!send(end).is_captured());
    assert_eq!(send(mouse(PointerPhase::Move, start)).value(), None);
    assert_eq!(send(mouse(PointerPhase::Up, start)).value(), None);
    assert_eq!(editor.cancel(), None);
}
#[case::implicit_up(None, PointerPhase::Up)] #[case::explicit_up(Some(Button::Primary), PointerPhase::Up)]
#[case::implicit_double(None, PointerPhase::DoubleClick)]
#[case::explicit_double(Some(Button::Primary), PointerPhase::DoubleClick)]
fn editor_primary_release_matrix(initial: Option<Button>, phase: PointerPhase) {
    let (secondary, auxiliary) = (Some(Button::Secondary), Some(Button::Auxiliary));
    for button in [secondary, auxiliary, None, Some(Button::Primary)] {
        let (mut editor, at) = (default_editor(), Some(point(30.)));
        let mut send = |p: PointerInput| editor.input(Input::Pointer(p), Hit::new(p.at, AREA));
        let mut down = mouse(PointerPhase::Down, Some(point(20.))); down.button = initial;
        assert_eq!(send(down).ownership(), PointerOwnership::Claim);
        let change = preview(send(mouse(PointerPhase::Move, at)).value()); let mut end = mouse(phase, at); end.button = button;
        let outcome = send(end); if matches!(button, None | Some(Button::Primary)) {
            assert_eq!(outcome.ownership(), PointerOwnership::Release);
            assert_eq!(outcome.value(), Some(Edit::Commit(change)));
            assert_eq!(editor.release(), None);
        } else {
            assert_eq!(outcome.ownership(), PointerOwnership::Unchanged);
            assert_eq!(outcome.value(), None);
            assert_eq!(editor.release(), Some(Edit::Commit(change)));
        }
    }
}
#[case::snap((100.1, 7., 4., false, [100., 100.8], [100.1, 100.8]))]
#[case::inclusive((100.1, 6., 4., false, [100., 100.8], [100.1, 100.8]))]
#[case::fraction((100.15, 12., 4., false, [100., 100.8], [100., 100.8]))]
#[case::upper((100.1, 0., 100., true, [100., 100.8], [100.2, 101.]))]
#[case::lower((100.1, 0., 0., true, [100.2, 101.], [100., 100.8]))]
#[case::last_tick((100.1, 0., 100., true, [100., 100.9], [100.1, 101.]))]
#[case::first_tick((100.1, 0., 0., true, [100.1, 101.], [100., 100.9]))]
#[case::width((100.1, 0., 100., false, [100., 100.1], [100.1, 100.1]))]
fn decimal_origin_preserves_grid_and_bounds(case @ (grid, radius, x, linked, fade, expected): (f64, f32, f32, bool, Pair, Pair)) {
    let extent = [100., 101.]; let view = Axis::new(extent, 100.).unwrap();
    let mut editor = fade_on_axis(extent, fade, 0.1, view).unwrap();
    editor.grid(vec![grid], radius).unwrap(); editor.link(Band::Fade, linked); editor.focus(START);
    assert!(editor.press(AREA, point(view.x(AREA, fade[0]))));
    let preview = editor.drag(AREA, point(x)); assert_eq!(editor.display(Band::Fade), expected);
    assert_eq!(preview.is_some(), fade != expected);
}
#[case::six_ulps(38.)] #[case::two_ulps(34.)] #[case::one_ulp(33.)]
fn large_origin_rejects_fractional_grid_ticks(offset: f64) {
    let (a, u) = binade(); let extent = [a, a + 100. * u]; let mut editor = fade_editor(extent, extent, 32. * u).unwrap();
    editor.grid(vec![a + offset * u], 26.).unwrap(); editor.focus(START); assert!(editor.press(AREA, point(0.)));
    assert_eq!(editor.drag(AREA, point(12.)), None);
    assert_eq!(editor.display(Band::Fade), extent);
}
#[case::six_ulps(250.)] #[case::one_ulp(255.)] fn linked_fade_requires_a_full_tick_of_room(end: f64) {
    let (a, u) = binade(); let (extent, fade) = ([a, a + end * u], [a, a + 224. * u]);
    let mut editor = linked(fade_editor(extent, fade, 32. * u).unwrap()); editor.focus(START);
    assert!(editor.press(AREA, point(0.)));
    assert_eq!(editor.drag(AREA, point(100.)), None);
    assert_eq!(editor.display(Band::Fade), fade);
}
fn linked_decimal_fade_reaches_trim_end() {
    let mut editor = linked(decimal_editor(0.1)); assert!(editor.press(AREA, point(0.)));
    editor.drag(AREA, point(100.)); assert_eq!(editor.display(Band::Fade), [0.2, 0.3]);
}
#[case::one_ulp((255., 0., 224., Edge::Max, 100., 224.))] #[case::upper((250., 0., 224., Edge::Max, 100., 224.))]
#[case::lower((250., 26., 250., Edge::Min, 0., 26.))] #[case::room((250., 0., 250., Edge::Min, 100., 224.))]
fn unlinked_fade_uses_whole_ticks_at_large_origins(case @ (bound, start, end, edge, x, expected): (f64, f64, f64, Edge, f32, f64)) {
    let (a, u) = binade(); let (extent, fade) = ([a, a + bound * u], [a + start * u, a + end * u]);
    check_unlinked(extent, fade, 32. * u, edge, x, a + expected * u);
}
#[case::upper(([0.1, 0.3], [0.1, 0.1], Edge::Max, 100., 0.3))] #[case::lower(([0.1, 0.4], [0.3, 0.3], Edge::Min, 0., 0.1))]
#[case::room(([0.1, 0.4], [0.1, 0.3], Edge::Min, 100., 0.3))]
#[case::short_upper(([100., 100.6], [100.2, 100.4], Edge::Max, 100., 100.6))]
#[case::short_lower(([100., 100.6], [100.2, 100.4], Edge::Min, 0., 100.))]
#[case::high_upper(([100., 101.], [100., 100.9], Edge::Max, 100., 101.))]
#[case::high_lower(([100., 101.], [100.1, 101.], Edge::Min, 0., 100.))]
fn unlinked_fade_reaches_decimal_bounds(case @ (extent, fade, edge, x, expected): (Pair, Pair, Edge, f32, f64)) {
    check_unlinked(extent, fade, 0.1, edge, x, expected);
}
#[case::right(([100.2, 100.4], 100., [100.4, 100.6]))]
#[case::left(([100.2, 100.4], 0., [100., 100.2]))] #[case::point(([100.2, 100.2], 67., [100.4, 100.4]))]
fn linked_fade_moves_two_decimal_ticks(case @ (fade, x, expected): (Pair, f32, Pair)) {
    let mut editor = linked(fade_editor([100., 100.6], fade, 0.1).unwrap()); editor.focus(START);
    assert!(editor.press(AREA, point(editor.frame(AREA).axis.x(AREA, fade[0]))));
    assert_commit(&mut editor, AREA, x, expected);
}
#[case::trim_collapse(Band::Trim, 0.5)] #[case::trim_distortion(Band::Trim, 1.5)]
#[case::fade_collapse(Band::Fade, 0.5)] #[case::fade_distortion(Band::Fade, 1.5)]
fn linked_drag_cancels_when_width_is_unrepresentable(band: Band, width: f64) {
    let (a, u) = binade(); let extent = [a - 32. * u, a + width.ceil() * u]; let fade = [extent[0], extent[0] + width * u];
    let trim = if band == Band::Trim { fade } else { extent };
    let mut editor = bands(extent, trim, fade, 32. * u, Axis::new(extent, a).unwrap()).unwrap();
    let handle = Handle { band, ..START }; let y = if band == Band::Trim { 15. } else { 1. };
    editor.link(band, true); editor.focus(handle); assert!(editor.press(AREA, Pt { x: 0., y }));
    assert_eq!(editor.drag(AREA, Pt { x: 100., y }), None);
    assert_eq!(editor.display(band), fade);
    assert_eq!(editor.release(), Some(Edit::Cancel(SOURCE, handle)));
}
#[case::last_valid_tick(false)] #[case::skip_invalid_grid_point(true)]
fn linked_drag_selects_a_representable_tick(snap: bool) {
    let (a, u) = binade(); let extent = [a - 64. * u, a + u]; let fade = [extent[0], extent[0] + 0.5 * u];
    let mut editor = linked(fade_on_axis(extent, fade, 32. * u, Axis::new(extent, a)?)?);
    if snap { editor.grid(vec![extent[0], a], 101.).unwrap(); }
    assert!(editor.press(AREA, point(0.)));
    let result = editor.drag(AREA, point(100.)); if snap {
        assert_eq!(result, None);
        assert_eq!(editor.release(), Some(Edit::Cancel(SOURCE, START)));
    } else {
        let change = preview(result); assert_eq!(change.pair, [a - 32. * u, a - 31.5 * u]);
        assert_eq!(editor.release(), Some(Edit::Commit(change)));
    }
}
#[case::short_drag((Band::Fade, 0., 6., [3., 4.]))] #[case::alternating_width((Band::Fade, 0., 7503., [7500., 7501.]))]
#[case::cross_binade((Band::Trim, -1000., 6502., [-2.5, -1.]))]
fn linked_drag_commits_the_last_width_preserving_tick(case @ (band, start, end, expected): (Band, f64, f64, Pair)) {
    let (a, u) = binade(); let coord = |offset: f64| a + offset * u; let extent = [coord(start), coord(end)];
    let (trim, y) = if band == Band::Trim {
        ([extent[0], coord(start + 1.5)], 15.)
    } else { (extent, 1.) };
    let fade = [extent[0], coord(start + 1.)];
    let mut editor = bands(extent, trim, fade, 1.5 * u, Axis::new(extent, a).unwrap()).unwrap();
    editor.link(band, true); editor.focus(Handle { band, ..START }); assert!(editor.press(AREA, Pt { x: 0., y }));
    let change = preview(editor.drag(AREA, Pt { y, x: 100. })); assert_eq!(change.pair, expected.map(coord));
    assert_eq!(editor.release(), Some(Edit::Commit(change)));
}
#[case::positive(1., 512.)] #[case::negative(-1., 512.)] #[case::fine(-1., 65536.)]
fn linked_drag_crosses_a_rounding_plateau(sign: f64, divisor: f64) {
    let (a, u) = binade(); let a = sign * a; let extent = [a - 2. * u, a + 2. * u];
    let (fade, press, drag, expected) = if sign > 0. { ([extent[0], a - u], 0., 37.5, [a - u, a]) }
        else { ([a + u, extent[1]], 99., 62.5, [a, a + u]) };
    let mut editor = linked(fade_on_axis(extent, fade, u / divisor, Axis::new(extent, a)?)?);
    assert!(editor.press(AREA, point(press)));
    assert_commit(&mut editor, AREA, drag, expected);
    assert_eq!(editor.release(), None);
}
#[case::midpoint(([0., 1e307], 1e305, 50., 5e306))] #[case::outside(([-1e308, 0.], 1e306, 200., 0.))]
fn extreme_axis_keeps_cursor_and_drag_finite(case @ (extent, step, x, expected): (Pair, f64, f32, f64)) {
    let midpoint = (extent[0] + extent[1]) / 2.; let axis = Axis::new(extent, midpoint).unwrap();
    assert_eq!(axis.cursor(AREA), 50.);
    assert_eq!(axis.x(AREA, extent[1]), 100.);
    if extent[0] < 0. {
        assert_eq!(axis.x(AREA, 1e308), 200.);
    }
    let mut editor = fade_on_axis(extent, extent, step, axis).unwrap(); assert!(editor.press(AREA, point(0.)));
    assert_commit(&mut editor, AREA, x, [expected, extent[1]]);
}
#[case::positive((1., 1. + 1. / 1024., 256.))] #[case::negative((-1., 1. + 1. / 1024., 256.))]
#[case::cyclic((1., 1. / 3. + 1. / 10000., 199.))]
fn linked_drag_tracks_phase_across_binades(case @ (sign, step, shift): (f64, f64, f64)) {
    let (a, u) = binade(); let (start, interval) = (a - 1024. * u, oriented(sign > 0.)); let fade = interval(start, a);
    let mut editor = linked(fade_editor(interval(start, a + 513. * u), fade, step * u)?);
    let x = if sign > 0. { 0. } else { 100. }; assert!(editor.press(AREA, point(x)));
    let cyclic = 100. * 199.5 / 1537.; let drag = if step < 1. { cyclic } else { 100. - x };
    assert_commit(&mut editor, AREA, drag, fade.map(|p| p + sign * shift * u));
}
fn linked_drag_rejects_multi_ulp_width_loss() {
    let (a, fade) = (2_f64.powi(30), [0., 1. + 2_f64.powi(-23)]); let mut editor = linked(fade_editor([0., a + 2.], fade, a)?);
    assert!(editor.press(AREA, point(0.)));
    assert_eq!(editor.drag(AREA, point(100.)), None);
    assert_eq!(editor.display(Band::Fade), fade);
    assert_eq!(editor.release(), Some(Edit::Cancel(SOURCE, START)));
}
#[case::right((75., 100., 1.))] #[case::left((25., 0., -1.))]
fn drag_reaches_small_viewport_edge(case @ (press, x, end): (f32, f32, f64)) {
    let pair = oriented(end > 0.); let interval = |power| pair(-2_f64.powi(power), end.abs());
    let mut editor = fade_editor(interval(54), interval(52), 1.)?; assert!(editor.press(AREA, point(press)));
    assert_commit(&mut editor, AREA, x, [end, end]);
}
#[case::positive(Edge::Max, 100.)] #[case::negative(Edge::Min, 0.)]
fn unlinked_drag_rejects_overflow(edge: Edge, x: f32) {
    let (a, pair) = (2_f64.powi(1023), oriented(edge == Edge::Max)); let fade = pair(0., a);
    let mut editor = fade_editor(pair(0., f64::MAX), fade, 1.5 * a)?; editor.focus(Handle { edge, ..START });
    assert!(editor.press(AREA, point(50.)));
    assert_eq!(editor.drag(AREA, point(x)), None);
    assert_eq!(editor.display(Band::Fade), fade);
}
#[case::fade_positive(Band::Fade, true, false)] #[case::fade_negative(Band::Fade, false, false)]
#[case::trim_positive(Band::Trim, true, false)] #[case::trim_negative(Band::Trim, false, false)]
#[case::grid(Band::Fade, true, true)]
fn linked_drag_preserves_the_exact_third_tick(band: Band, forward: bool, snap: bool) {
    let start = -13_510_798_882_111_492_f64; let pair = oriented(forward);
    let extent = pair(start, 1.); let fade = pair(start, start + 2.);
    let (trim, y) = if band == Band::Trim { (fade, 15.) } else { (extent, 5.) };
    let accepted = model(extent, trim, fade, 4_503_599_627_370_497.);
    let mut editor = Editor::new(accepted, Axis::new(extent, 0.)?)?; editor.link(band, true);
    let x = if forward { 0. } else { 100. }; assert!(editor.press(AREA, Pt { x, y }));
    editor.replace(accepted, Axis::new(pair(-2., 0.), 0.)?)?;
    if snap { editor.grid(vec![-1.], 10.)?; }
    let change = preview(editor.drag(AREA, Pt { x: 50., y }));
    assert_eq!(change.pair, [-1., 1.]); assert_eq!(editor.display(band), change.pair);
    assert_eq!(editor.release(), Some(Edit::Commit(change)));
}
#[case::half_ulp_positive((Edge::Min, 0., 0.5, -B + 2., 2., TWO52 - 1.5))]
#[case::half_ulp_negative((Edge::Max, 100., 0.5, -B + 2., 2., TWO52 - 1.5))]
#[case::delta_positive((Edge::Min, 0., 0.5, -B + 2., 1.5, 6_755_399_441_055_743.))]
#[case::delta_negative((Edge::Max, 100., 0.5, -B + 2., 1.5, 6_755_399_441_055_743.))]
#[case::tie_positive((Edge::Min, 0., TWO52, -B, 1. + f64::EPSILON, 6_755_399_441_055_743.))]
#[case::tie_negative((Edge::Max, 100., TWO52, -B, 1. + f64::EPSILON, 6_755_399_441_055_743.))]
fn linked_delta_ties(case @ (edge, x, start, end, step, expected): (Edge, f32, f64, f64, f64, f64)) {
    let pair = oriented(edge == Edge::Min); let editor = fade_editor(pair(start, end), pair(start, start + 1.), step)?;
    let actual = drag_linked_fade(editor, edge, x); assert_eq!(actual, pair(expected, expected + 1.));
}
fn linked_drag_resolves_delta_parity() {
    let editor = fade_editor([0., -B], F, 2. + 2. * f64::EPSILON)?; let actual = drag_linked_fade(editor, Edge::Min, 0.);
    assert_eq!(actual, [6_755_399_441_055_742., 6_755_399_441_055_743.]);
}
#[case::positive(Edge::Min, 0.)] #[case::negative(Edge::Max, 100.)]
fn linked_drag_skips_unreachable_widths(edge: Edge, x: f32) {
    let (a, w, interval) = (TWO52, S, oriented(edge == Edge::Min)); let fade = interval(a - w, a);
    let mut editor = linked(fade_editor(interval(a - w, a + w), fade, 2_f64.powi(-48))?); editor.focus(Handle { edge, ..START });
    assert!(editor.press(AREA, point(x)));
    let x = (x - 75. * 2_f32.powi(-20)).abs(); assert!(editor.drag(AREA, point(x)).is_some());
    assert_eq!(editor.display(Band::Fade), interval(a - w + 1., a + 1.));
}
fn linked_midpoint_cycle_has_no_valid_shift() {
    let mut editor = linked(fade_editor([MID[0], TWO52 + 512.], MID, 1.5)?);
    assert!(editor.press(AREA, point(0.))); assert_eq!(editor.drag(AREA, point(100.)), None);
    assert_eq!(editor.display(Band::Fade), MID);
}
#[case::large_shift(([A - 8., A], B, 1., [B - 8., B]))]
#[case::small_step(([A - 8., A], A + 1024., 1. / 1024., [A + 1016., A + 1024.]))]
#[case::snap(([A, A + 16.], B + 15., S, [B - S, B - S + 16.]))]
#[case::overflow(([0., 1.], f64::MAX, 1., [9_007_199_254_740_991., 9_007_199_254_740_992.]))]
#[case::spacing_two((F, -B + 2., 0.5 - 2_f64.powi(-40), [-B + 1., -B + 2.]))]
#[case::spacing_four((F, D + 2_000_002., 0.5 - 2_f64.powi(-26), [D + 2_000_000., D + 2_000_001.]))]
#[case::midpoint((MID, TWO52 + 512., 0.5, MID.map(|p| p + 1.)))]
#[case::offset(([-0.25, Q49 + 0.375], TWO52 + 1000., 0.5, [TWO52 - Q49 - 1., TWO52 - 0.5]))]
#[case::clamped(([0.0625, Q49 + 0.25], 4_503_599_627_386_894., 1. + 2_f64.powi(-16), [3_940_649_673_961_486., 4_503_599_627_382_798.]))]
#[case::cancellation(([-2_f64.powi(60), -2_f64.powi(60) + S], 1_099_512_021_247.749_8, 128. + 2_f64.powi(-24), [1_099_510_710_783.749_5, 1_099_511_759_359.749_5]))]
fn linked_drag_tracks_large_ticks(case @ (fade, bound, step, expected): (Pair, f64, f64, Pair)) {
    let editor = fade_editor([fade[0], bound], fade, step)?; assert_eq!(drag_linked_fade(editor, Edge::Min, 0.), expected);
    let mirror = |[a, b]: Pair| [-b, -a]; let editor = fade_editor([-bound, -fade[0]], mirror(fade), step)?;
    assert_eq!(drag_linked_fade(editor, Edge::Max, 100.), mirror(expected));
}
#[case::positive((Edge::Min, 0., 32., vec![1., 16.], [16., 24.], Band::Fade))]
#[case::negative((Edge::Max, 128., 96., vec![-16., -1.], [-24., -16.], Band::Fade))]
#[case::trim_positive((Edge::Min, 0., 0., vec![0.], [0., GAP], Band::Trim))]
#[case::trim_negative((Edge::Max, 128., 128., vec![0.], [-GAP, 0.], Band::Trim))]
fn snap_reconstructs_grid_ticks(case @ (edge, press, drag, grid, expected, band): Snap) {
    let pair = oriented(edge == Edge::Min); let extent = pair(A, 32.);
    let (trim, fade, width, radius, y) = match band {
        Band::Trim => (pair(A, GAP), pair(0., GAP), 2. * GAP, 0., 60.),
        Band::Fade => (extent, pair(A, A + 8.), 32., 32., 1.),
    };
    let area = bounds(128.); let mut editor = bands(extent, trim, fade, 8., Axis::new(extent, 0.)?)?;
    editor.link(band, band == Band::Fade); editor.focus(Handle { band, edge }); assert!(editor.press(area, Pt { x: press, y }));
    editor.replace(editor.accepted(), Axis::new(pair(0., width), 0.)?)?; editor.grid(grid, radius)?;
    assert_eq!(preview(editor.drag(area, Pt { x: drag, y })).pair, expected);
}
#[case::center(([0., 1.], 0.5, 100.))] #[case::right(([-A - 4., -A], -A - 2., 200.))]
#[case::right_midpoint(([-A - 8., -A], -A - 4., 100.))]
fn extreme_zoom_paints_bars_and_cursor(case @ (view, pos, x): (Pair, f64, f32)) {
    let (bounds, axis) = (bounds(200.), Axis::new(view, pos)?); let editor = fade_on_axis([A, -A], [0., 1.], 1., axis)?;
    let (mut list, buckets) = (DrawListBuilder::default(), [WaveBucket::from([120; 8]); 100]);
    wave(&buckets).paint(&mut list, editor.frame(bounds), builtin::skin())?;
    let drawing = list.finish(); let [command] = drawing.commands() else { panic!() };
    assert!(assert_cursor(command, x, bounds.h).commands().len() > 2);
}
#[case::opposite((Band::Trim, 0.9, 0.9, 60.))] #[case::outside((Band::Fade, 0.3, 0.3 + 1e-16, 1.))]
fn snap_rejects_invalid_endpoint(case @ (band, end, grid, y): (Band, f64, f64, f32)) {
    let mut editor = fade_editor([0., end], [0., end], 0.3)?;
    editor.grid(vec![grid], 101.)?; editor.focus(Handle { band, ..START }); let at = Pt { y, x: 0. };
    assert!(editor.press(bounds(100.), at));
    assert_eq!(editor.drag(bounds(100.), at), None);
}
#[case::left(([-1., -0.5], -0.75, true, true))] #[case::right(([0., 0.5], 0.25, false, false))]
#[case::split(([-0.5, 0.5], 0., true, false))]
fn local_bars_follow_bucket_boundary(case @ (view, cursor, left, right): (Pair, f64, bool, bool)) {
    let axis = Axis::new(view, cursor)?; let list = local_bars(A, axis); assert!(list == local_bars(-2., axis));
    assert_halves(&list, left, right);
}
#[case::positive(0.)] #[case::negative(128.)] fn trim_stays_at_last_reachable_tick(x: f32) {
    let pair = oriented(x == 0.); let expected = pair(-A + 8., -A + 16.);
    let mut editor = fade_editor(pair(-A, -A + 16.), expected, 1.)?; let (area, at) = (bounds(128.), |x| Pt { x, y: 60. });
    assert!(editor.press(area, at(x)));
    assert_eq!(preview(editor.drag(area, at(64.))).pair, expected);
    assert_eq!(editor.drag(area, at(128. - x)), None);
    assert_eq!(editor.display(Band::Trim), expected);
}
#[case::negative([-4., -2.], -3.)] #[case::to_zero([-1., 0.], -1.)] #[case::split([-1., 1.], 0.)]
fn subnormal_bars_match_normal_bars(view: Pair, cursor: f64) {
    let draw = |u: f64| {
        Axis::new(view.map(|x| x * u), cursor * u).map(|axis| local_bars(-2_f64.powi(1000), axis))
    };
    let list = draw(f64::from_bits(1))?; assert_halves(&list, true, view[1] <= 0.);
    assert!(list == draw(1.)?);
}
#[case::start((Edge::Min, 0., 3., false))] #[case::offset((Edge::Min, 3., 6., false))]
#[case::end((Edge::Max, 32., 29., false))] #[case::subnormal_positive((Edge::Min, 3., 9., true))]
#[case::subnormal_negative((Edge::Max, 29., 23., true))]
fn snap_keeps_logical_target(case @ (edge, press, drag, subnormal): (Edge, f32, f32, bool)) {
    let (u, large) = (f64::from_bits(1), 2_f64.powi(55));
    let (a, step, grid, radius) = if subnormal { (0., u, 2. * u, 7.) } else { (large, 8., large + 8., 5.) };
    let (pair, end) = (oriented(edge == Edge::Min), a + 4. * step); let extent = pair(a, end);
    let mut editor = fade_editor(extent, extent, step)?;
    editor.grid(vec![pair(grid, grid)[0]], radius)?; editor.focus(Handle { edge, ..START }); let area = bounds(32.);
    assert!(editor.press(area, point(press)));
    let expected = pair(a + step, end); assert_eq!(preview(editor.drag(area, point(drag))).pair, expected);
}
#[case::right([49., 98.], false)] #[case::left([0., 49.], true)]
fn anchored_bars_follow_bucket_boundary(view: Pair, on: bool) {
    let buckets = [WaveBucket::from([240; 8]), WaveBucket::from([0; 8])];
    let frame = wave_frame([0., 98.], Axis::new(view, view[0])?, bounds(196.)); let list = bars(wave(&buckets), frame);
    assert_halves(&list, on, on);
}
#[case::positive((Edge::Min, Key::ArrowRight, 1.))] #[case::negative((Edge::Max, Key::ArrowLeft, -1.))]
fn snap_boundary_matches_pointer(case @ (edge, key, sign): (Edge, Key<'_>, f64)) {
    let pair = oriented(edge == Edge::Min); let extent = pair(0., 6.);
    let (axis, area) = (Axis::new(extent, 0.)?, rect(8., 52., 80.)); let mut editor = fade_on_axis(extent, extent, 1., axis)?;
    editor.grid(vec![sign * 4.], 26.)?; editor.focus(Handle { edge, ..START });
    assert!(editor.press(area, point(axis.x(area, 0.))));
    let change = preview(editor.drag(area, point(axis.x(area, sign)))); assert_eq!(change.pair, pair(4., 6.));
    editor.cancel(); let input = editor.input(key_input(key), Hit::new(None, area));
    assert_eq!(input.value(), Some(Edit::Commit(change)));
}
#[case::exact((4., 3., 25., Edge::Min, [0., 3.]))]
#[case::start((10., 8., 40., Edge::Min, [0., 8.]))] #[case::end((10., 8., 60., Edge::Max, [1., 2.]))]
fn drag_survives_extreme_zoom(case @ (end, fade, x, edge, expected): (f64, f64, f32, Edge, Pair)) {
    let (area, zoom) = (bounds(100.), Axis::new([0., 1e-308], 0.)?); let mut editor = fade_editor([0., end], [1., fade], 1.)?;
    assert_eq!(editor.hit(area, point(x)), Some(Handle { edge, ..START }));
    assert!(editor.press(area, point(x)));
    assert_eq!(editor.replace(editor.accepted(), zoom)?, None);
    assert_commit(&mut editor, area, 0., expected);
}
#[case::positive(true)] #[case::negative(false)]
fn displayed_snap_boundary_matches_offset_grabs(forward: bool) {
    let pair = oriented(forward); let x = |v| if forward { v } else { 100. - v };
    for grab in [0., 1.] {
        let mut e = fade_editor(pair(0., 10.), pair(0., 8.), 0.1)?; e.grid(vec![pair(0.3, 0.3)[0]], 1.)?;
        assert!(e.press(AREA, point(x(grab)))); assert_commit(&mut e, AREA, x(grab + 4.), pair(3_f64.mul_add(0.1, 0.), 8.));
    }
}
#[case::positive((-1., -112., 16_f32.next_up(), [0., 128.]))] #[case::negative((1., 112., (-16_f32).next_down(), [-128., 0.]))]
fn drag_rejects_snap_beyond_radius(case @ (grid, press, drag, expected): (f64, f32, f32, Pair)) {
    let (extent, area) = ([-128., 128.], rect(-128., 256., 80.));
    let mut editor = fade_on_axis(extent, extent, 1., Axis::new(extent, 0.)?)?; editor.grid(vec![grid], 1.)?;
    assert!(editor.press(area, point(press)));
    assert_eq!(preview(editor.drag(area, point(drag))).pair, expected);
}
fn subnormal_viewport_paints_only_finite_visible_geometry() {
    let e = fade_on_axis([0., 4.], [1., 3.], 1., Axis::new([0., f64::from_bits(1)], 1.)?)?;
    let mut context = TextContext::new().expect("invariant: test text context is available");
    let mut text = TextMeasurer::from(&mut context); let mut list = DrawListBuilder::default();
    e.paint(&mut list, &mut text, AREA, builtin::skin(), |_, _| Ok(()))?;
    let drawing = list.finish(); let [DrawCmd::Clip { region, list }] = drawing.commands() else { panic!() };
    assert_eq!(*region, AREA); assert_eq!(list.commands().len(), 5);
    for cmd in list.commands() {
        let DrawCmd::Fill { geom: Geom::Rect(r), .. } = cmd else { panic!() };
        assert!([r.x, r.y, r.w, r.h].into_iter().all(f32::is_finite));
    }
    assert!(matches!(&list.commands()[3], DrawCmd::Fill { geom: Geom::Rect(r), .. } if r.x == AREA.x && r.w == AREA.w));
}
#[case::still(0., false)] #[case::moved(50., false)] #[case::zoom(50., true)]
fn subnormal_capture_preserves_origin(x: f32, zoom: bool) {
    let (area, fade, full) = (bounds(100.), [1., 3.], [0., 4.]);
    let mut e = fade_on_axis(full, fade, 1., Axis::new([0., f64::from_bits(1)], 0.)?)?; assert!(e.press(area, point(0.)));
    if zoom {
        e.replace(e.accepted(), Axis::new(full, 0.)?)?; assert_commit(&mut e, area, x, [3., 3.]);
    } else {
        assert_eq!(e.drag(area, point(x)), None);
        assert_eq!(e.release(), Some(Edit::Cancel(SOURCE, START)));
        assert_eq!(e.display(Band::Fade), fade);
    }
}
#[case::inclusive((29., 39., 20., 10., 0.))] #[case::outside((29., 39_f32.next_up(), 20., 10., 2.))]
#[case::zoom((7., 2., 3.5, 20., 0.))]
fn offset_snap_is_inclusive(case @ (press, drag, radius, end, expected): (f32, f32, f32, f64, f64)) {
    let (area, full) = (bounds(100.), [0., end]); let mut e = fade_on_axis(full, [1., 8.], 1., Axis::new([0., 10.], 0.)?)?;
    e.grid(vec![0.], radius)?; assert!(e.press(area, point(press)));
    if end == 20. { e.replace(e.accepted(), Axis::new(full, 0.)?)?; }
    assert_commit(&mut e, area, drag, [expected, 8.]);
}
#[case::positive((0.1, 0., 1e8))] #[case::negative((-0.1, 0., 2e8))]
#[case::middle((-0.1, 5e7, 1e8))] #[case::still((0., 99_999_995., 1e8))]
fn rounded_handle_keeps_ticks(case @ (x, start, end): (f32, f64, f64)) {
    let (area, axis, fade) = (rect(x, 100., 80.), Axis::new([0., 1e8], 0.)?, [start, end]);
    let (mut e, right) = (fade_on_axis([0., end], fade, 1., axis)?, axis.x(area, 1e8)); if x == 0. {
        assert!(e.press(area, point(100.)));
        assert_eq!(e.drag(area, point(100.)), None);
        assert_eq!(e.display(Band::Fade), fade);
    } else {
        assert!(e.press(area, point(axis.x(area, start))));
        assert_commit(&mut e, area, right, [1e8, end]);
    }
}
#[case::press((0.1, 0., 60., 90., 49., 1.))] #[case::drag((0., 0.1, 100. + 0.1, 90., 89., 1.))]
#[case::negative((0., -0.1, 100. - 0.1, 10., 0., 10.))]
fn offset_snap_uses_displayed_edge(case @ (p, d, x, end, grid, radius): (f32, f32, f32, f64, f64, f32)) {
    let mut e = fade_editor([0., 100.], [0., end], 1.)?; e.grid(vec![grid], radius)?;
    assert!(e.press(rect(p, 100., 80.), point(p + 100.)));
    assert_commit(&mut e, rect(d, 100., 80.), x, [0., grid]);
}
#[case::negative(([-4., 0.], [-3., -1.], [-f64::from_bits(1), 0.], 0., Edge::Max))]
#[case::positive(([0., 4.], [1., 3.], [0., f64::from_bits(1)], 0., Edge::Min))]
#[case::rounded(([0., 1e8], [1., 2.], [0., 1e8], 100., Edge::Max))]
fn hit_resolves_projected_ties(case @ (full, fade, view, x, edge): (Pair, Pair, Pair, f32, Edge)) {
    let mut e = fade_on_axis(full, fade, 1., Axis::new(view, 0.)?)?; let (a, p) = (rect(x, 100., 80.), point(x + 50.));
    assert_eq!(e.hit(a, p), Some(Handle { edge, ..START }));
    e.focus(Handle { edge: if edge == Edge::Max { Edge::Min } else { Edge::Max }, ..START });
    assert_eq!(e.hit(a, p), Some(Handle { edge, ..START }));
}
#[case::exact(true, 1., [0., 10.])] #[case::offset(true, 8., [1., 2.])]
#[case::mirror_exact(false, 7., [-10., 0.])] #[case::mirror_offset(false, 0., [-2., -1.])]
fn reprojection_preserves_ticks(forward: bool, press: f32, expected: Pair) {
    let (u, pair, area) = (2_f64.powi(60), oriented(forward), rect(0., 8., 20.));
    let mut e = fade_on_axis([-u, u], pair(1., 10.), 1., Axis::new(pair(0., 8.), 0.)?)?; assert!(e.press(area, point(press)));
    e.replace(e.accepted(), Axis::new([-u, u], 0.)?)?; assert_commit(&mut e, area, 4., expected);
}
#[case::half(15.)] fn exact_half_tick_rounds_away(x: f32) {
    let (mut e, area) = (fade_editor([0., 7.], [1., 6.], 1.)?, bounds(70.)); assert!(e.press(area, point(10.)));
    assert_commit(&mut e, area, x, [2., 6.]);
}
#[case::min(true, false)] #[case::max(false, false)] #[case::snap_min(true, true)] #[case::snap_max(false, true)]
fn trim_preserves_exact_third_step(forward: bool, snap: bool) {
    let pair = oriented(forward); let (full, expected) = (pair(-13_510_798_882_111_492., 0.), pair(-1., 0.));
    let accepted = model(full, full, expected, 4_503_599_627_370_497.); let mut e = Editor::new(accepted, Axis::new(full, 0.)?)?;
    if snap { e.grid(vec![if forward { -1. } else { 1. }], 10.)?; }
    assert!(e.press(AREA, Pt { x: if forward { 0. } else { 100. }, y: 15. }));
    e.replace(accepted, Axis::new(pair(-2., 0.), 0.)?)?;
    let change = preview(e.drag(AREA, Pt { x: 50., y: 15. })); assert_eq!(change.pair, expected);
    assert_eq!(e.display(Band::Trim), expected);
    assert_eq!(e.release(), Some(Edit::Commit(change)));
}
}
