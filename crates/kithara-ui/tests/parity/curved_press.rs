use iced::{
    Event, Point, Theme,
    keyboard::key::{Code, Named},
    mouse::{Button, Event as MouseEvent},
    time::Instant,
    window::{self, Event::RedrawRequested},
};
use iced_runtime::user_interface::State;
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::Ui,
    builtin,
    capture::{Geometry, Offscreen, Photographer},
    draw::Pt,
    ids::SourceUri,
    interact::{
        Input, MOUSE, PointerButton, PointerId, PointerInput, PointerPhase as P,
        PressKind::{self, Activate, Cancel, DoubleActivate, Down, LongPress, Repeat, Up},
        Projection::{self, Angular, Vertical},
        ScrollAxis, mouse,
    },
    render::{
        Clock, Ctx, Published, ScrollPhase::Motion, ScrollSnap, Skin, SnapMode, UiEvent,
        WriteValue, tree,
    },
    shaping::FontPolicy,
    skin::ColorRole,
    view,
};
use num_traits::ToPrimitive;
use vello::peniko::color::palette::css::BLACK;

use super::{
    immediate::Immediate,
    press_fixture::{FADER, Fixture, Panel},
};

const MS: fn(u64) -> Duration = Duration::from_millis;
const AT: Pt = Pt { x: 60., y: 60. };
const EDGE: Pt = Pt { x: 100., ..AT };
const HELD: &str = r#"Pressable(id:"pad",label:"Pad",art:(normal:Icon(Play),pressed:Icon(Plus)),press:Command(id:"fire"),child:Spacer(id:"face",size:Some((w:Fill,h:Fill))))"#;
const HOLD: &str = r#""pad":Press(hold_ms:500,tolerance:8.)"#;
const BACK: &str = r#"Pressable(id:"back",press:Command(id:"twice"),child:Spacer(id:"under",size:Some((w:Fill,h:Fill))))"#;
const SHIFTED: &str = r#"Object(id:"cover",transform:(position:(30.,0.)),hit_region:Disk(center:(80.,20.),radius:8.),child:Pressable(id:"pad",press:Command(id:"fire"),child:Spacer(id:"face",size:Some((w:Fixed(90.),h:Fill)))))"#;
const DOUBLE: &str = r#""pad":Press(double_ms:250,tolerance:8.)"#;

fn capture(ui: &mut Ui<'_, Panel>, camera: &mut Offscreen, scale: u32) -> Vec<u8> {
    let mut pixels = Vec::new();
    let frame = ui.render().expect("render panel");
    let result = camera.rasterise(&frame, f64::from(scale), BLACK, &mut pixels);
    result.expect("rasterise panel");
    ui.complete_frame();
    pixels
}

fn centroid(pixels: &[u8], scale: u32) -> Pt {
    let width = usize::try_from(120 * scale).expect("image width");
    let pixel = |v: usize| v.to_f32().unwrap_or_else(|| panic!("pixel {v}")) + 0.5;
    let mut sum = (0., 0., 0.);
    for (i, p) in pixels.as_chunks::<4>().0.iter().enumerate() {
        if p[0] > 180 && p[1] < 110 && p[2] < 110 {
            sum.0 += pixel(i % width);
            sum.1 += pixel(i / width);
            sum.2 += 1.;
        }
    }
    assert!(sum.2 > 20., "missing handle {sum:?}");
    let divisor = sum.2 * scale.to_f32().unwrap_or_else(|| panic!("scale {scale}"));
    let (x, y) = (sum.0 / divisor, sum.1 / divisor);
    Pt { x, y }
}

#[kithara::test(timeout(Long))]
#[case::vertical(Vertical)]
#[case::angular(Angular)]
fn both_hosts_paint_the_handle_at_the_effective_fraction(#[case] projection: Projection) {
    let fixture = Fixture::fader(FADER, Some(projection));
    let compiled = fixture.compiled();
    let mut doc = builtin::skin_doc().clone();
    doc.fader.handle_color = ColorRole::Danger;
    let src = SourceUri("probe.ron".into());
    let (text, resolver) = (builtin::text_doc(), builtin::resolver());
    let resolve = Skin::resolve_with_font_policy;
    let skin = resolve(doc, text, &src, &resolver, FontPolicy::Embedded).expect("probe skin");
    let mut photo = Photographer::new().expect("photographer");
    for scale in [1, 2] {
        let side = 120 * scale;
        let geometry = Geometry {
            width: side,
            height: side,
            scale: f64::from(scale),
        };
        let panel = Panel {
            skin: Some(skin.clone()),
            ..Panel::default()
        };
        panel.level.set(f64::NAN);
        panel.missing.set(scale == 1);
        let mut ui = fixture.mount_panel(scale, panel);
        let mut camera = Offscreen::new(side, side).expect("capture surface");
        let blank = capture(&mut ui, &mut camera, scale);
        ui.app().missing.set(false);
        let arc = [(0., 100., 60.), (0.5, 60., 100.), (1., 20., 60.)];
        let edges = [(0.4, 72.36, 98.04), (0.6, 47.64, 98.04)];
        for (value, x, y) in arc.into_iter().chain(edges) {
            ui.app().level.set(value);
            ui.frame(Duration::ZERO);
            let retained = capture(&mut ui, &mut camera, scale);
            let clock = Clock::default();
            let ctx = Ctx::new(&compiled, ui.app(), &view::EMPTY, skin.document(), clock);
            let element = tree::render(&compiled.root, ctx, &skin);
            let immediate = photo.shoot(element, &Theme::Dark, geometry).expect("Iced");
            for frame in [&retained, &immediate] {
                let center = centroid(frame, scale);
                let distance = center.distance(Pt { x, y });
                assert!(distance < 1.2, "{center:?} for {value} at {scale}");
            }
        }
        for value in [None, Some(f64::NAN), Some(f64::INFINITY), Some(0.5)] {
            ui.app().missing.set(value.is_none());
            ui.app().level.set(value.unwrap_or(0.5));
            ui.frame(Duration::ZERO);
            let visible = value.is_some_and(f64::is_finite);
            assert_eq!(capture(&mut ui, &mut camera, scale) != blank, visible);
            click(&mut ui, EDGE);
            assert_eq!(ui.app().events.len(), usize::from(visible));
        }
    }
}

#[kithara::test]
#[case::vertical((Vertical, "{fader}"), [AT, EDGE, Pt { y:132., ..AT }], 0.)]
#[case::angular((Angular, "{fader}"), [AT, EDGE, Pt { y:132., ..AT }], 0.5)]
#[case::shifted((Angular, r#"Object(id:"pose",transform:(position:(20.,0.)),child:{fader})"#), [Pt { x:80., ..AT }, AT, Pt { x:80., ..AT }], 1.)]
#[case::rotated((Angular, r#"Stage(id:"layer",size:(w:Fill,h:Fill),children:[Object(id:"pose",transform:(anchor:(60.,60.),rotation:90.),child:{fader})])"#), [AT, Pt { y:100., ..AT }, AT], 0.)]
fn masked_drag(#[case] setup: (Projection, &str), #[case] points: [Pt; 3], #[case] expected: f64) {
    let (projection, root) = setup;
    let [hole, edge, end] = points;
    let fixture = Fixture::fader(root, Some(projection));
    let doc = fixture.compiled();
    let (mut iced, mut ui) = (immediate(&doc), fixture.mount());
    let taps = [(P::Down, hole), (P::Up, hole)];
    let drag = [(P::Down, edge), (P::Move, end), (P::Up, end)];
    for (i, (phase, at)) in taps.into_iter().chain(drag).enumerate() {
        ui.input(mouse_step(&mut iced, phase, at));
        assert_eq!(iced.app().events, ui.app().events, "{phase:?} {at:?}");
        if i < 2 {
            assert!(ui.app().events.is_empty());
        } else if i == 2 && root == "{fader}" {
            single_write(ui.app(), "level");
            let first = if projection == Angular { 0. } else { 0.5 };
            assert_eq!(ui.app().level.get(), first);
        }
    }
    assert_eq!(ui.app().level.get(), expected);
    assert_eq!(ui.app().events.len(), 2);
}

fn click(ui: &mut Ui<'_, Panel>, at: Pt) {
    ui.input(Input::Pointer(mouse(P::Down, Some(at))));
    ui.input(Input::Pointer(mouse(P::Up, Some(at))));
}

fn mouse_step(iced: &mut Immediate<'_, Panel>, phase: P, at: Pt) -> Input<'static> {
    match phase {
        P::Down => iced.press_at(at),
        P::Move => iced.hover_at(at),
        P::Up => iced.release_at(at),
        _ => panic!("unsupported mouse step {phase:?}"),
    };
    Input::Pointer(mouse(phase, Some(at)))
}

fn immediate(doc: &kithara_ui::compile::CompiledUi) -> Immediate<'_, Panel> {
    Immediate::mount(Panel::default(), doc, builtin::skin(), (120, 120))
}

#[kithara::test(timeout(Long))]
#[case::plain(None)]
#[case::art(Some(Panel { disable_on_down: true, ..Panel::default() }))]
fn active_and_disabled_refresh_preserve_exclusive_actions(#[case] panel: Option<Panel>) {
    let fixture = Fixture::pad(panel.is_some(), "hold_ms:500");
    let doc = fixture.compiled();
    let (mut iced, mut ui) = (immediate(&doc), fixture.mount());
    let mut camera = Offscreen::new(120, 120).expect("capture surface");
    let at = Pt { x: 40., y: 40. };
    let idle = capture(&mut ui, &mut camera, 1);
    begin(&mut iced, at);
    ui.input(mouse_step(&mut iced, P::Down, at));
    assert_eq!(idle != capture(&mut ui, &mut camera, 1), panel.is_some());
    ui.app().active.set(true);
    iced.app().active.set(true);
    ui.frame(Duration::ZERO);
    ui.input(mouse_step(&mut iced, P::Up, at));
    assert_eq!(ui.app().events, iced.app().events);
    assert!(matches!(&ui.app().events[2], UiEvent::Press {event,..} if event.kind == Activate));
    let active = capture(&mut ui, &mut camera, 1);
    if let Some(panel) = panel {
        assert_ne!(idle, active);
        ui.app().off.set(true);
        iced.app().off.set(true);
        ui.frame(Duration::ZERO);
        assert_ne!(active, capture(&mut ui, &mut camera, 1));
        iced.click_at(at);
        click(&mut ui, at);
        assert_eq!(ui.app().events, iced.app().events);
        assert_eq!(ui.app().events.len(), 4);
        let mut disabled = fixture.mount_panel(1, panel);
        disabled.input(Input::Pointer(mouse(P::Down, Some(at))));
        assert_eq!(kinds(disabled.app()), [Down, Cancel]);
    }
}

#[kithara::test]
#[case::plain("")]
#[case::illustrated(r#"label:"Pad",art:(normal:Icon(Play),pressed:Icon(Plus)),"#)]
fn column_arbitrates_before_recognition(#[case] art: &str) {
    let stage = r#"Stage(id:"layer",size:(w:Fill,h:Fill),children:[{}])"#;
    let row = r#"Row(id:"rail",write:Parameter(id:"level"),size:(w:Fill,h:Fill),gap:0.,pad:0.,children:[{}])"#;
    for parent in ["{}", stage, row] {
        let fixture = Fixture::new(&parent.replace("{}", &strip(art)), HOLD);
        let doc = fixture.compiled();
        let cancel = &[Down, Cancel][..];
        let early = [(100, 50., cancel), (100, 56., &[Down, Up, Activate][..])];
        let due = [(500, 50., &[Down, LongPress, Up][..]), (500, 54., cancel)];
        for (ms, y, expected) in early.into_iter().chain(due) {
            let mut next = slotted(Some(10));
            next.threshold = 8.;
            let panel = scroll_panel(Some(next.clone()));
            let mut iced = Immediate::mount(panel, &doc, builtin::skin(), (120, 120));
            let mut ui = fixture.mount_panel(1, scroll_panel(Some(next)));
            let finger = |phase, y| {
                let at = Some(Pt { y, ..AT });
                Input::Pointer(PointerInput::new(PointerId::finger(3), None, phase, at, 1))
            };
            let start = begin(&mut iced, AT);
            iced.finger_at(3, P::Down, AT);
            ui.input(finger(P::Down, AT.y));
            ui.frame_with_input(MS(10), [finger(P::LongPress, AT.y)]);
            for p in [ui.app(), iced.app()] {
                p.rebound.set(ms == 100);
            }
            iced.clock = Clock::new(1, MS(ms));
            if expected.contains(&LongPress) {
                iced.window_at(AT, RedrawRequested(start + MS(ms)));
                ui.frame(MS(ms - 10));
            }
            iced.finger_at(3, P::Move, Pt { y, ..AT });
            ui.frame_with_input(MS(ms) - ui.clock().elapsed, [finger(P::Move, y)]);
            if expected.contains(&Cancel) {
                for p in [ui.app(), iced.app()] {
                    assert_eq!(trace(p), [(Down, 0), (Cancel, u128::from(ms))]);
                    assert_eq!(p.events.len(), 3, "{:?}", p.events);
                    assert!(matches!(p.events[2], UiEvent::Scroll { phase: Motion, .. }));
                }
            }
            iced.finger_at(3, P::Up, Pt { y, ..AT });
            ui.input(finger(P::Up, y));
            for p in [ui.app(), iced.app()] {
                assert_eq!(kinds(p), expected, "{:?}", p.events);
                assert_eq!(scrolled(p), expected.contains(&Cancel));
            }
            assert_eq!(ui.next_press_deadline(), None);
        }
    }
}

fn begin(iced: &mut Immediate<'_, Panel>, at: Pt) -> Instant {
    let start = Instant::now() + MS(60_000);
    iced.window_at(at, RedrawRequested(start));
    start
}

fn redraw(iced: &Immediate<'_, Panel>) -> window::RedrawRequest {
    let State::Updated { redraw_request, .. } = iced.state else {
        panic!("outdated interface");
    };
    redraw_request
}

fn presses(panel: &Panel) -> impl Iterator<Item = (&str, PressKind, u128)> {
    panel.events.iter().filter_map(|e| match e {
        UiEvent::Press { key, event } => Some((key.as_str(), event.kind, event.at.as_millis())),
        _ => None,
    })
}

fn kinds(panel: &Panel) -> Vec<PressKind> {
    presses(panel).map(|(_, kind, _)| kind).collect()
}

#[kithara::test]
fn idle_redraw_does_not_age_a_new_press() {
    let doc = Fixture::pad(false, "hold_ms:500").compiled();
    let mut iced = immediate(&doc);
    let now = Instant::now();
    iced.window_at(AT, RedrawRequested(now - Duration::from_secs(2)));
    iced.press_at(AT);
    iced.window_at(AT, RedrawRequested(now));
    assert_eq!(kinds(iced.app()), [Down]);
}

fn strip(attrs: &str) -> String {
    format!(
        r#"Scroll(id:"strip",size:(w:Fill,h:Fill),child:Column(gap:0.,pad:0.,children:[Pressable(id:"pad",{attrs}press:Command(id:"fire"),child:Spacer(id:"face",size:Some((w:Fill,h:Fixed(40.))))),Spacer(id:"tail",size:Some((w:Fill,h:Fixed(200.))))]))"#
    )
}

fn scrolled(p: &Panel) -> bool {
    p.events.iter().any(|e| matches!(e, UiEvent::Scroll { .. }))
}

fn scroll_panel(replacement: Option<ScrollSnap>) -> Panel {
    Panel {
        replacement,
        snap: Some(slotted(Some(10))),
        ..Panel::default()
    }
}

fn slotted(key: Option<u64>) -> ScrollSnap {
    let (extent, band) = (40., 0.5);
    ScrollSnap::builder()
        .axis(ScrollAxis::Vertical)
        .snap(SnapMode::Item { extent, band })
        .keys(vec![10, 20, 30, 40, 50, 60])
        .hold(MS(500))
        .slots(key.into_iter().map(|id| ("demo/pad".into(), id)).collect())
        .build()
}

#[kithara::test]
#[case::pending(P::Up, 10, vec![Down, Up, Activate])]
#[case::recycled(P::Down, 20, vec![Down, Cancel])]
#[case::expired_slot(P::Up, 20, vec![Down, Up])]
#[case::recognized(P::Move, 20, vec![Down, Repeat, Cancel])]
#[case::retained(P::Move, 10, vec![Down, Repeat, Repeat, Up])]
fn remount_presses(#[case] phase: P, #[case] key: u64, #[case] expected: Vec<PressKind>) {
    let art = r#"Optional(id:"holder",hidden:Model(id:"active"),child:Object(id:"card",layer:Some("art"),child:Text(id:"title",label:"Back")))"#;
    let pad = r#""pad":Press(double_ms:250,stages:[(start_ms:100,interval_ms:100)],tolerance:8.)"#;
    let fixture = Fixture::new(&stage(art, &strip(r#"double:Command(id:"twice"),"#)), pad);
    let mut ui = fixture.mount_panel(1, scroll_panel(Some(slotted(Some(key)))));
    let event = |phase| Input::Pointer(mouse(phase, Some(AT)));
    ui.input(event(P::Down));
    if phase == P::Up {
        ui.input(event(P::Up));
    } else if phase == P::Move {
        ui.frame(MS(100));
        ui.input(Input::Pointer(mouse(P::Move, Some(Pt { y: 59., ..AT }))));
    }
    ui.app().active.set(true);
    ui.app().rebound.set(true);
    ui.frame(MS(50));
    ui.frame_with_input(MS(75), [event(P::Up)]);
    assert!(ui.take_transition_error().is_none());
    ui.frame(MS(250));
    assert_eq!(kinds(ui.app()), expected);
    assert_eq!(ui.next_press_deadline(), None);
}

#[kithara::test]
#[case::recycle(false, Some(20), false, 100)]
#[case::second_tap(true, Some(20), false, 100)]
#[case::unslot(false, None, false, 100)]
#[case::disable(false, Some(10), true, 100)]
#[case::remove(false, Some(10), false, 250)]
#[case::expired(false, Some(10), false, 251)]
fn retire_tap(#[case] tap: bool, #[case] key: Option<u64>, #[case] off: bool, #[case] at: u64) {
    let attrs = r#"label:"Pad",disabled:Model(id:"off"),art:(normal:Icon(Play),pressed:Icon(Plus)),double:Command(id:"twice"),"#;
    let fixture = Fixture::new(&strip(attrs), DOUBLE);
    let compiled = fixture.compiled();
    let other = Fixture::new(&strip(attrs).replace("fire", "twice"), DOUBLE).compiled();
    let panel = || scroll_panel(Some(slotted(key)));
    let mut iced = Immediate::mount(panel(), &compiled, builtin::skin(), (120, 120));
    let mut ui = fixture.mount_panel(1, panel());
    let start = Instant::now() + MS(60_000);
    let removed = at >= 250;
    for time in [0, 100, 150, at.max(250), 300, 401] {
        if time == at {
            for p in [ui.app(), iced.app()] {
                p.off.set(off);
                p.rebound.set(true);
                p.removed.set(removed);
            }
            if removed {
                iced.clock = Clock::new(1, MS(time));
                iced.show(&other).expect("show replacement");
            }
        }
        ui.frame(MS(time) - ui.clock().elapsed);
        iced.window_at(AT, RedrawRequested(start + MS(time)));
        if time == 0 || (time == 150 && tap) {
            iced.click_at(AT);
            click(&mut ui, AT);
        }
        let mut expected = [Down, Up].repeat(1 + usize::from(tap && time >= 150));
        let expired = (tap && time == 401) || (at > 250 && time > 250);
        expected.extend(expired.then_some(Activate));
        for panel in [ui.app(), iced.app()] {
            assert_eq!(kinds(panel), expected, "at {time}");
        }
    }
    if at > 250 {
        assert_eq!(ui.app().events, iced.app().events);
        assert!(matches!(iced.app().events.last(), Some(UiEvent::Write{key,..}) if key=="fire"));
    }
}

#[kithara::test(timeout(Long))]
#[case::recycle((false, false, 500), &[(Down, 0), (Cancel, 500)])]
#[case::disable((true, false, 500), &[(Down, 0), (Cancel, 500)])]
#[case::overdue((true, false, 501), &[(Down, 0), (LongPress, 500), (Cancel, 501)])]
#[case::remove((false, true, 500), &[(Down, 0), (Cancel, 500)])]
fn retire_active_press(#[case] setup: (bool, bool, u64), #[case] expected: &[(PressKind, u128)]) {
    let (disable, remove, ms) = setup;
    let pad = r#"label:"Pad",disabled:Model(id:"off"),art:(normal:Icon(Play),pressed:Icon(Plus)),"#;
    let f = Fixture::new(&strip(pad), HOLD);
    let doc = f.compiled();
    let other = Fixture::fader(FADER, Some(Vertical)).compiled();
    let make = || scroll_panel(Some(slotted(Some(20))));
    let mut ui = f.mount_panel(1, make());
    let mut iced = Immediate::mount(make(), &doc, builtin::skin(), (120, 120));
    let mut camera = Offscreen::new(120, 120).expect("capture surface");
    let idle = capture(&mut ui, &mut camera, 1);
    let start = begin(&mut iced, AT);
    ui.input(mouse_step(&mut iced, P::Down, AT));
    assert_ne!(idle, capture(&mut ui, &mut camera, 1));
    for panel in [ui.app(), iced.app()] {
        panel.off.set(disable);
        panel.removed.set(remove);
        panel.rebound.set(!disable && !remove);
    }
    if remove {
        iced.show(&other).expect("show replacement");
    }
    ui.frame(MS(ms));
    iced.clock = Clock::new(1, MS(ms));
    iced.window_at(AT, RedrawRequested(start + MS(ms)));
    if !disable && !remove {
        assert_eq!(idle, capture(&mut ui, &mut camera, 1));
    }
    for panel in [ui.app(), iced.app()] {
        assert_eq!(trace(panel), expected);
        assert_eq!(panel.events.len(), expected.len());
    }
    assert_eq!(ui.next_press_deadline(), None);
}

#[kithara::test]
#[case(180)]
#[case(250)]
fn double_release_only_writes_twice(#[case] ms: u64) {
    let fixture = Fixture::pad(false, "double_ms:250");
    let doc = fixture.compiled();
    let (mut iced, mut ui) = (immediate(&doc), fixture.mount());
    let start = begin(&mut iced, AT);
    for (t, phase) in [(0, P::Down), (0, P::Up), (100, P::Down), (ms, P::Up)] {
        iced.clock = Clock::new(1, MS(t));
        let step = MS(t) - ui.clock().elapsed;
        ui.frame_with_input(step, [mouse_step(&mut iced, phase, AT)]);
    }
    ui.frame(MS(500));
    iced.window_at(AT, RedrawRequested(start + MS(750)));
    assert_eq!(ui.app().events, iced.app().events);
    assert_eq!(kinds(ui.app()), [Down, Up, Down, Up, DoubleActivate]);
    assert!(
        matches!(&ui.app().events[5..], [UiEvent::Write{key,value:WriteValue::Trigger}] if key=="twice")
    );
}

#[kithara::test]
fn timed_button_keeps_focus_across_rebuilds() {
    let doc = Fixture::new(r#"Pressable(id:"pad",button:(name:"Pad"),press:Command(id:"fire"),child:Spacer(id:"face",size:Some((w:Fill,h:Fill))))"#, HOLD).compiled();
    let mut iced = immediate(&doc);
    begin(&mut iced, AT);
    iced.click_at(AT);
    for (key, code) in [(Named::Enter, Code::Enter), (Named::Space, Code::Space)] {
        assert!(iced.key_at(AT, iced::keyboard::Key::Named(key), code));
    }
    let commands = &iced.app().events[3..];
    let fire = |e: &UiEvent| matches!(e, UiEvent::Write { key, .. } if key == "fire");
    assert!(commands.len() == 3 && commands.iter().all(fire));
}

#[kithara::test]
#[case::focus_loss(true)]
#[case::rebuilds(false)]
fn retirement_preserves_action_order(#[case] blur: bool) {
    let root = r#"Column(gap:0.,pad:0.,children:[Pressable(id:"pad",press:Command(id:"fire"),double:Command(id:"twice"),child:Spacer(id:"face",size:Some((w:Fill,h:Fixed(60.))))),Pressable(id:"held",label:"Hold",disabled:Model(id:"off"),art:(normal:Icon(Play)),press:Command(id:"fire"),child:Spacer(id:"other",size:Some((w:Fill,h:Fixed(60.)))))])"#;
    let press = r#""pad":Press(double_ms:250,tolerance:8.),"held":Press(hold_ms:500,tolerance:8.)"#;
    let doc = Fixture::new(root, press).compiled();
    let mut iced = immediate(&doc);
    let held = Pt { y: 90., ..AT };
    let now = begin(&mut iced, held);
    iced.click_at(Pt { y: 30., ..AT });
    iced.press_at(held);
    if !blur {
        iced.app().off.set(true);
        for ms in [100, 300] {
            iced.clock = Clock::new(ms, MS(ms));
            iced.deliver(held.into(), &[]);
        }
        iced.window_at(held, RedrawRequested(now + MS(300)));
        let events = trace(iced.app());
        assert_eq!(events[..3], [(Down, 0), (Up, 0), (Down, 0)]);
        assert_eq!(events[3..], [(Cancel, 100), (Activate, 250)]);
        return;
    }
    iced.window_at(held, window::Event::Unfocused);
    let cancelled = [Down, Up, Down, Cancel];
    assert_eq!(kinds(iced.app()), cancelled);
    assert!(matches!(redraw(&iced), window::RedrawRequest::Wait));
    iced.release_at(held);
    iced.window_at(held, RedrawRequested(now + Duration::from_secs(2)));
    assert_eq!(kinds(iced.app()), cancelled);
    assert_eq!(iced.app().events.len(), 4);
}

#[kithara::test]
fn playback_changes_do_not_advance_press_deadlines() {
    let root = r#"Column(gap:0.,pad:0.,children:[Pressable(id:"pad",press:Command(id:"fire"),child:Spacer(id:"face",size:Some((w:Fill,h:Fixed(80.))))),Scalar(id:"position",size:Some((w:Fill,h:Fixed(20.))),read:Telemetry(id:"deck.playback.position_normalized"),format:Percent,framed:false),Scalar(id:"time",size:Some((w:Fill,h:Fixed(20.))),read:Telemetry(id:"deck.playback.position_ms"),format:Default,framed:false)])"#;
    let policy = r#""pad":Press(tolerance:8.,stages:Some([(start_ms:300,interval_ms:100)]))"#;
    let fixture = Fixture::new(root, policy);
    let doc = fixture.compiled();
    let (mut iced, mut ui) = (immediate(&doc), fixture.mount());
    let now = begin(&mut iced, AT);
    ui.input(mouse_step(&mut iced, P::Down, AT));
    for ms in [20_000., 95_000., 10_000., 60_000., 0.] {
        for panel in [ui.app(), iced.app()] {
            panel.playback_ms.set(ms);
        }
        ui.frame(Duration::ZERO);
        iced.window_at(AT, RedrawRequested(now));
        ui.render().expect("render playback");
        ui.complete_frame();
        iced.draw();
        for panel in [ui.app(), iced.app()] {
            assert_eq!(panel.position_read.take(), Some(ms / 100_000.));
            assert_eq!(panel.time_read.take(), Some(ms));
        }
        assert_eq!(ui.next_press_deadline(), Some(MS(300)));
        assert_eq!(kinds(ui.app()), [Down]);
        assert_eq!(iced.app().events, ui.app().events);
    }
    ui.frame(MS(400));
    iced.window_at(AT, RedrawRequested(now + MS(400)));
    assert_eq!(iced.app().events, ui.app().events);
    assert_eq!(trace(ui.app()), [(Down, 0), (Repeat, 300), (Repeat, 400)]);
}

fn trace(panel: &Panel) -> Vec<(PressKind, u128)> {
    presses(panel).map(|(_, kind, ms)| (kind, ms)).collect()
}

#[kithara::test]
fn secondary_click_preserves_primary_scroll_takeover() {
    let knob = r#"BipolarKnob(id:"dial",size:(w:Fixed(40.),h:Fill),read:Model(id:"level"),write:Parameter(id:"level"))"#;
    let list = strip("");
    let root = format!(r#"Row(size:(w:Fill,h:Fill),gap:0.,pad:0.,children:[{list},{knob}])"#);
    let fixture = Fixture::new(&root, r#""pad":Press(hold_ms:500,tolerance:40.)"#);
    let compiled = fixture.compiled();
    let mut iced = Immediate::mount(scroll_panel(None), &compiled, builtin::skin(), (120, 120));
    let mut ui = fixture.mount_panel(1, scroll_panel(None));
    let now = begin(&mut iced, AT);
    ui.frame(Duration::ZERO);
    ui.input(mouse_step(&mut iced, P::Down, AT));
    let down = MouseEvent::ButtonPressed(Button::Right);
    let up = MouseEvent::ButtonReleased(Button::Right);
    for (phase, event) in [(P::Down, down), (P::Up, up)] {
        iced.play(Point::new(AT.x, AT.y), &Event::Mouse(event));
        let mut pointer = mouse(phase, Some(AT));
        pointer.button = Some(PointerButton::Secondary);
        ui.input(Input::Pointer(pointer));
    }
    let moved = Pt { y: 40., ..AT };
    ui.frame(MS(100));
    iced.window_at(AT, RedrawRequested(now + MS(100)));
    ui.input(mouse_step(&mut iced, P::Move, moved));
    ui.frame(Duration::from_secs(1));
    iced.window_at(moved, RedrawRequested(now + Duration::from_secs(1)));
    assert!(matches!(redraw(&iced), window::RedrawRequest::Wait));
    assert_eq!(ui.next_press_deadline(), None);
    for panel in [ui.app(), iced.app()] {
        assert_eq!(trace(panel), [(Down, 0), (Cancel, 100)]);
        assert!(scrolled(panel));
    }
    for (phase, y) in [(P::Down, 60.), (P::Move, 95.), (P::Up, 95.)] {
        let at = Pt { x: 100., y };
        iced.finger_at(1, phase, at);
        let finger = PointerInput::new(PointerId::finger(1), None, phase, Some(at), 1);
        ui.input(Input::Pointer(finger));
    }
    assert_ne!(iced.app().level.get(), 0.);
    assert_eq!(iced.app().level.get(), ui.app().level.get());
}

#[kithara::test]
#[case::cancel(P::Cancel)]
#[case::distant(P::DoubleClick)]
fn second_contact_preserves_unmatched_single(#[case] end: P) {
    let fixture = Fixture::pad(false, "double_ms:250");
    let mut ui = fixture.mount();
    let second = Pt { x: 80., ..AT };
    click(&mut ui, AT);
    let contact = |phase| {
        let event = mouse(phase, Some(second));
        Input::Pointer(PointerInput { clicks: 2, ..event })
    };
    ui.frame_with_input(MS(100), [contact(P::Down)]);
    ui.frame_with_input(MS(20), [contact(end)]);
    assert_eq!(ui.next_press_deadline(), Some(MS(250)));
    ui.frame(MS(130));
    assert_eq!(trace(ui.app()).last(), Some(&(Activate, 250)));
}

#[kithara::test]
#[case::slotted(Some(10))]
#[case::unslotted(None)]
fn repeat_owner_keeps_its_lift_after_another_down(#[case] key: Option<u64>) {
    let policy = r#""pad":Press(stages:[(start_ms:100,interval_ms:100)],tolerance:8.)"#;
    let doc = Fixture::new(&strip(""), policy).compiled();
    let mut panel = scroll_panel(None);
    panel.snap = Some(slotted(key));
    let mut iced = Immediate::mount(panel, &doc, builtin::skin(), (120, 120));
    let start = begin(&mut iced, AT);
    iced.finger_at(1, P::Down, AT);
    iced.window_at(AT, RedrawRequested(start + MS(100)));
    iced.finger_at(1, P::Move, Pt { y: 40., ..AT });
    iced.finger_at(2, P::Down, Pt { y: 150., ..AT });
    iced.finger_at(1, P::Up, AT);
    iced.window_at(AT, RedrawRequested(start + MS(300)));
    assert_eq!(kinds(iced.app()), [Down, Repeat, Up]);
}

fn stage(back: &str, top: &str) -> String {
    format!(r#"Stage(id:"layer",size:(w:Fill,h:Fill),children:[{back},{top}])"#)
}

fn single_write(panel: &Panel, expected: &str) {
    assert!(matches!(panel.events.as_slice(), [UiEvent::Write{key,..}] if key==expected));
}

#[kithara::test]
#[case::plain(Fixture::pad(false, ""), AT)]
#[case::art(Fixture::pad(true, ""), AT)]
#[case::translated(Fixture::new(&stage(BACK, SHIFTED), HOLD), Pt { x: 110., y: 20. })]
fn a_release_delivers_one_command_after_the_lifecycle(#[case] fixture: Fixture, #[case] at: Pt) {
    let doc = fixture.compiled();
    let (mut iced, mut ui) = (immediate(&doc), fixture.mount());
    ui.frame(MS(10));
    iced.clock = Clock::new(1, MS(10));
    begin(&mut iced, at);
    iced.click_at(at);
    click(&mut ui, at);
    let events = &iced.app().events;
    assert_eq!(&ui.app().events, events);
    assert_eq!(trace(iced.app()), [(Down, 10), (Up, 10), (Activate, 10)]);
    assert_eq!(events.len(), 4);
    for e in &events[..3] {
        assert!(matches!(e, UiEvent::Press{key,event} if key=="demo/pad" && event.contact==MOUSE));
    }
    assert!(matches!(&events[3],UiEvent::Write{key,value:WriteValue::Trigger} if key=="fire"));
}

#[kithara::test]
#[case(250)]
#[case(251)]
fn replacement_settles_expired_view_writes(#[case] ms: u64) {
    let root = r#"Popover(id:"popup",open:View(id:"menu"),align:Start,anchor:Pressable(id:"pad",press:View(id:"menu"),double:Command(id:"twice"),child:Spacer(id:"face",size:Some((w:Fill,h:Fill)))),content:Spacer(id:"body",size:Some((w:Fill,h:Fixed(32.)))))"#;
    let fixture = Fixture::new(root, DOUBLE);
    let (doc, next) = (fixture.compiled(), fixture.compiled());
    let mut iced = immediate(&doc);
    let start = begin(&mut iced, AT);
    iced.click_at(AT);
    iced.clock = Clock::new(1, MS(ms));
    iced.show(&next).expect("show replacement");
    iced.window_at(AT, RedrawRequested(start + MS(ms)));
    assert_eq!(iced.view().flag("demo/menu"), ms > 250);
}

#[kithara::test]
fn overlapping_layers_respect_masks_and_press_order() {
    let nested = format!(r#"Pressable(id:"pad",press:Command(id:"fire"),child:{FADER})"#);
    let narrow = nested.replace("w:Fill", "w:Fixed(90.)");
    let translated = format!(r#"Object(id:"cover",transform:(position:(30.,0.)),child:{narrow})"#);
    let inner = r#"child:Object(id:"inner",transform:(position:(-30.,0.)),child:Fader"#;
    let counter = translated.replace("child:Fader", inner) + ")";
    for (pad, at) in [(HELD, AT), (&counter, Pt { x: 110., ..AT })] {
        let doc = Fixture::new(&stage(BACK, pad), HOLD).compiled();
        let mut iced = immediate(&doc);
        iced.click_at(at);
        assert_eq!(kinds(iced.app()), [Down, Up, Activate]);
    }
    for (pad, x) in [(nested, 100.), (translated, 110.)] {
        let doc = Fixture::new(&stage(BACK, &pad), HOLD).compiled();
        let mut iced = immediate(&doc);
        iced.click_at(Pt { x, ..AT });
        single_write(iced.app(), "level");
    }
    let shifted = r#"Object(id:"cover",transform:(position:(30.,0.)),child:Fader(id:"level",size:Some((w:Fixed(90.),h:Fill)),read:Model(id:"level"),write:Parameter(id:"level")))"#;
    let check = |back: &str, top: &str, point, expected: &str| {
        let doc = Fixture::fader(&stage(back, top), Some(Angular)).compiled();
        let mut iced = immediate(&doc);
        iced.click_at(point);
        single_write(iced.app(), expected);
    };
    check(BACK, shifted, Pt { x: 110., ..AT }, "level");
    check(BACK, FADER, AT, "twice");
    let disk = "hit_region:Disk(center:(60.,60.),radius:20.)";
    for mask in ["decorative:true", disk] {
        let cover = |child: &str| format!(r#"Object(id:"cover",{mask},child:{child})"#);
        check(BACK, &cover(FADER), EDGE, "twice");
        check(FADER, &cover(BACK), EDGE, "level");
    }
}

#[kithara::test]
#[case::ordinary(None)]
#[case::curved(Some(Angular))]
fn only_visible_faders_block_lower_commands(#[case] projection: Option<Projection>) {
    let fixture = Fixture::fader(&stage(BACK, FADER), projection);
    let mut ui = fixture.mount();
    let levels = [None, Some(0.5), Some(f64::NAN), None];
    let keys = ["twice", "level", "twice", "twice"];
    for (i, (value, key)) in levels.into_iter().zip(keys).enumerate() {
        ui.app().missing.set(value.is_none());
        ui.app().level.set(value.unwrap_or_default());
        ui.frame(Duration::ZERO);
        click(&mut ui, EDGE);
        assert_eq!(ui.app().events.len(), i + 1);
        assert!(matches!(ui.app().events.last(), Some(UiEvent::Write { key:k,.. }) if k==key));
    }
}

#[kithara::test]
fn changing_focus_preserves_a_deferred_tap() {
    let doc = Fixture::new(&format!(r#"Stage(id:"layer",size:(w:Fill,h:Fill),children:[Column(pad:0.,gap:0.,children:[Pressable(id:"pad",press:Command(id:"fire"),double:Command(id:"twice"),child:Spacer(id:"face",size:Some((w:Fill,h:Fixed(60.))))),{BACK}])])"#), DOUBLE).compiled();
    let mut iced = immediate(&doc);
    let start = begin(&mut iced, AT);
    iced.click_at(Pt { y: 30., ..AT });
    iced.clock = Clock::new(1, MS(100));
    iced.click_at(Pt { y: 90., ..AT });
    iced.window_at(AT, RedrawRequested(start + MS(250)));
    assert_eq!(trace(iced.app()), [(Down, 0), (Up, 0), (Activate, 250)]);
    assert!(
        matches!(&iced.app().events[2..], [UiEvent::Write{key:a,..}, UiEvent::Press{..}, UiEvent::Write{key:b,..}] if a=="twice" && b=="fire")
    );
}

#[kithara::test]
#[case::ordinary(None, FADER.to_owned())]
#[case::hosted(None, stage(BACK, FADER))]
#[case::curved(Some(Angular), FADER.to_owned())]
fn replaced_fader_drops_the_old_drag(#[case] mode: Option<Projection>, #[case] root: String) {
    let doc = Fixture::fader(&root, mode).compiled();
    let gain = root.replace(r#"Parameter(id:"level")"#, r#"Parameter(id:"gain")"#);
    let next = Fixture::fader(&gain, mode).compiled();
    let mut iced = immediate(&doc);
    iced.press_at(EDGE);
    iced.show(&next).expect("show replacement");
    iced.hover_at(Pt { x: 20., ..AT });
    iced.release_at(AT);
    single_write(iced.app(), "level");
}

#[kithara::test]
fn modal_delivers_down_before_redraw_and_schedules_hold() {
    let root = format!(
        r#"Modal(id:"modal",open:Model(id:"active"),close:Command(id:"twice"),content:{HELD})"#
    );
    let doc = Fixture::new(&root, HOLD).compiled();
    let mut iced = immediate(&doc);
    iced.app().active.set(true);
    let now = Instant::now();
    iced.window_at(AT, RedrawRequested(now - Duration::from_secs(2)));
    let press = Event::Mouse(MouseEvent::ButtonPressed(Button::Left));
    let (events, captured) = iced.deliver(AT.into(), &[press]);
    assert!(captured);
    assert!(
        matches!(events.as_slice(), [Published::Host(UiEvent::Press {event,..})] if event.kind == Down)
    );
    iced.window_at(AT, RedrawRequested(now));
    assert!(iced.app().events.is_empty());
    assert!(matches!(redraw(&iced), window::RedrawRequest::At(_)));
}

#[kithara::test]
fn adaptive_resize_cancels_the_hidden_press() {
    let doc = Fixture::new(&format!(r#"Adaptive(id:"bank",measure:Width,size:(w:Fill,h:Fill),base:{HELD},steps:[(from:180.,node:Spacer(id:"wide",size:Some((w:Fill,h:Fill))))])"#), HOLD).compiled();
    let mut iced = immediate(&doc);
    iced.finger_at(1, P::Down, AT);
    assert_eq!(kinds(iced.app()), [Down]);
    iced.clock = Clock::new(1, MS(100));
    iced.resize((240, 120));
    let now = Instant::now();
    iced.window_at(AT, RedrawRequested(now));
    assert_eq!(trace(iced.app()), [(Down, 0), (Cancel, 100)]);
    assert!(matches!(redraw(&iced), window::RedrawRequest::Wait));
    iced.resize((120, 120));
    iced.finger_at(2, P::Down, AT);
    iced.finger_at(2, P::Cancel, AT);
    iced.finger_at(1, P::Up, AT);
    iced.window_at(AT, RedrawRequested(now + Duration::from_secs(1)));
    assert_eq!(kinds(iced.app()), [Down, Cancel].repeat(2));
}

#[kithara::test]
fn modal_orders_overdue_activations_by_deadline() {
    let root = r#"Modal(id:"modal",open:Model(id:"active"),close:Command(id:"twice"),content:Column(gap:0.,pad:0.,children:[Pressable(id:"a",label:"A",art:(normal:Icon(Play),pressed:Icon(Plus)),press:Command(id:"fire"),double:Command(id:"twice"),child:Spacer(id:"first",size:Some((w:Fill,h:Fixed(60.))))),Pressable(id:"b",label:"B",art:(normal:Icon(Play),pressed:Icon(Plus)),press:Command(id:"fire"),double:Command(id:"twice"),child:Spacer(id:"second",size:Some((w:Fill,h:Fixed(60.))))) ]))"#;
    let policy = r#""a":Press(double_ms:250,tolerance:8.),"b":Press(double_ms:250,tolerance:8.)"#;
    let doc = Fixture::new(root, policy).compiled();
    let mut iced = immediate(&doc);
    iced.app().active.set(true);
    let start = begin(&mut iced, AT);
    let frame = |ms| RedrawRequested(start + MS(ms));
    iced.click_at(Pt { x: 60., y: 90. });
    iced.window_at(AT, frame(100));
    iced.click_at(Pt { x: 60., y: 30. });
    iced.window_at(AT, frame(400));
    let events: Vec<_> = presses(iced.app()).collect();
    let (a, b) = ("demo/a", "demo/b");
    let taps = [(b, Down, 0), (b, Up, 0), (a, Down, 100), (a, Up, 100)];
    let actions = [(b, Activate, 250), (a, Activate, 350)];
    assert_eq!(events, taps.into_iter().chain(actions).collect::<Vec<_>>());
    assert_eq!(redraw(&iced), window::RedrawRequest::Wait);
}

#[kithara::test]
#[case::redraw(true, "hold_ms:500")]
#[case::release(false, "hold_ms:20")]
fn rebuild_preserves_press_time(#[case] draw: bool, #[case] hold: &str) {
    let doc = Fixture::pad(false, hold).compiled();
    let mut iced = immediate(&doc);
    let start = draw.then(|| begin(&mut iced, AT));
    iced.press_at(AT);
    iced.clock = Clock::new(1, MS(10));
    iced.deliver(Point::new(AT.x, AT.y), &[]);
    if let Some(start) = start {
        iced.window_at(AT, RedrawRequested(start + MS(600)));
        iced.release_at(AT);
        assert_eq!(trace(iced.app()), [(Down, 0), (LongPress, 500), (Up, 600)]);
    } else {
        iced.clock = Clock::new(2, MS(40));
        iced.release_at(AT);
        assert_eq!(kinds(iced.app()), [Down, LongPress, Up]);
    }
}

#[kithara::test]
#[case(true)]
#[case(false)]
fn batched_mouse_motion_disarms_press(#[case] separate: bool) {
    let doc = Fixture::pad(false, "hold_ms:500").compiled();
    let mut iced = immediate(&doc);
    let moved = |position| Event::Mouse(MouseEvent::CursorMoved { position });
    let up = Event::Mouse(MouseEvent::ButtonReleased(Button::Left));
    let mut batch = vec![moved(Point::new(80., 60.)), moved(AT.into()), up];
    if separate {
        iced.press_at(AT);
    } else {
        batch.insert(1, Event::Mouse(MouseEvent::ButtonPressed(Button::Left)));
    }
    let (events, _) = iced.deliver(AT.into(), &batch);
    let mut actual = kinds(iced.app());
    actual.extend(events.into_iter().filter_map(|e| match e {
        Published::Host(UiEvent::Press { event, .. }) => Some(event.kind),
        _ => None,
    }));
    assert_eq!(actual, [Down, Up]);
    assert_eq!(redraw(&iced), window::RedrawRequest::NextFrame);
    iced.window_at(AT, RedrawRequested(Instant::now() + Duration::from_secs(1)));
    assert_eq!(kinds(iced.app()).len(), usize::from(separate));
    assert!(matches!(redraw(&iced), window::RedrawRequest::Wait));
}
