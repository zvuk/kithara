use std::{cell::RefCell, rc::Rc};

use iced::{
    Event, Pixels, Point, Size, Theme,
    advanced::{clipboard, graphics::Viewport, mouse::Cursor, renderer},
    keyboard::{
        self, Location, Modifiers,
        key::{Code, Named, Physical},
    },
    mouse::{Button, Event as Mouse},
    touch::{Event as Touch, Finger},
    window,
};
use iced_renderer::fallback::Renderer as FallbackRenderer;
use iced_runtime::{
    UserInterface,
    user_interface::{Cache, State},
};
use iced_tiny_skia::Renderer as TinySkiaRenderer;
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    compile::compile,
    draw::{DrawCmd, DrawListBuilder, Geom, Rect},
    interact::{Hit, Input, Key, Outcome, PointerOwnership},
    region::{Axis, Band, Edit, Editor},
    render::{
        Clock, Ctx, CustomSkin, UiEvent, WriteValue,
        custom::{CustomKinds, CustomWidget, Repaint, Size2, SizeLimits, TextMeasurer},
        fonts::{SANS, load_once},
        tree,
    },
    view,
};
use kithara_ui_gallery::custom::RegionDemo;

#[path = "../../../kithara-ui/tests/fixtures/region.rs"]
mod fixture;

use fixture::{AREA, REGION as INITIAL, backdrop};

use super::{ENTRY, Page, documents, moved, press, release, right};

#[derive(Debug, Default, PartialEq)]
struct Trace {
    edits: Vec<Edit>,
    frames: Vec<(Rect, Vec<f32>, String)>,
    repaint: Repaint,
}

type Log = Rc<RefCell<Trace>>;

struct Probe {
    inner: Control,
    log: Log,
    wave: bool,
}

enum Control {
    Gallery(RegionDemo),
    External(Editor),
}

fn axis() -> Axis {
    Axis::new([20., 60.], 30.).expect("valid viewport")
}

fn kinds(log: &Log, external: bool, wave: bool) -> CustomKinds {
    let output = Rc::clone(log);
    let actions = Rc::clone(log);
    let kind = if wave {
        "region-wave"
    } else {
        "region-envelope"
    };
    kithara_ui_gallery::custom::kinds().with(
        kind,
        move || Probe {
            inner: if external {
                Control::External(Editor::new(INITIAL, axis()).expect("valid region"))
            } else if wave {
                Control::Gallery(RegionDemo::wave())
            } else {
                Control::Gallery(RegionDemo::envelope())
            },
            log: Rc::clone(&output),
            wave,
        },
        move |edit| {
            actions.borrow_mut().edits.push(edit);
            UiEvent::Write {
                key: "edit".into(),
                value: WriteValue::Trigger,
            }
        },
    )
}

impl CustomWidget for Probe {
    type Action = Edit;

    fn frame(&mut self, elapsed: Duration) -> Option<Edit> {
        let mut trace = self.log.borrow_mut();
        if let Control::Gallery(demo) = &mut self.inner {
            let action = demo.frame(elapsed);
            trace.repaint = demo.repaint();
            action
        } else {
            trace.repaint = Repaint::None;
            None
        }
    }

    fn input(&mut self, input: Input<'_>, hit: Hit) -> Outcome<Edit> {
        let outcome = match &mut self.inner {
            Control::Gallery(demo) => demo.input(input, hit),
            Control::External(editor) => {
                if matches!(input, Input::KeyPressed { key: Key::Home, .. }) {
                    let mut next = INITIAL;
                    next.source.revision += 1;
                    next.fade[0] = 38.;
                    let cancel = editor
                        .replace(next, axis())
                        .expect("valid revision")
                        .expect("active preview");
                    assert!(editor.replace(INITIAL, axis()).is_err());
                    Outcome::set(cancel).with_ownership(PointerOwnership::Release)
                } else {
                    let outcome = editor.input(input, hit);
                    if let Some(Edit::Commit(change)) = outcome.value() {
                        let mut next = editor.accepted();
                        assert_eq!(change.handle.band, Band::Fade);
                        next.fade = change.pair;
                        assert_eq!(editor.replace(next, axis()), Ok(None));
                    }
                    outcome
                }
            }
        };
        let mut trace = self.log.borrow_mut();
        trace.repaint = match &self.inner {
            Control::Gallery(demo) => demo.repaint(),
            Control::External(_) if outcome.is_captured() => Repaint::NextFrame,
            Control::External(_) => trace.repaint,
        };
        outcome
    }

    fn measure(&mut self, _: &mut TextMeasurer<'_>, _: SizeLimits) -> Size2 {
        Size2::new(200., 80.)
    }

    fn paint(
        &mut self,
        list: &mut DrawListBuilder,
        text: &mut TextMeasurer<'_>,
        bounds: Rect,
        skin: &CustomSkin,
    ) {
        let mut frame = list.child();
        let style = &builtin::skins()[usize::from(!self.wave)];
        match &mut self.inner {
            Control::Gallery(demo) => demo.paint(&mut frame, text, bounds, skin),
            Control::External(editor) => editor
                .paint(&mut frame, text, bounds, style, |layer, frame| {
                    backdrop(layer, frame, style, self.wave)
                })
                .expect("matching backdrop"),
        }
        let drawing = frame.finish();
        let [DrawCmd::Clip { list: layer, .. }] = drawing.commands() else {
            panic!()
        };
        let mut label = String::new();
        let mut markers = Vec::new();
        for cmd in layer.commands() {
            match cmd {
                DrawCmd::Text { content, .. } => label = content.as_str().to_owned(),
                DrawCmd::Fill {
                    geom: Geom::Rect(r),
                    ..
                } if r.w == style.range.thumb_width && r.h == style.range.thumb_height => {
                    markers.push(r.x + r.w / 2. - bounds.x);
                }
                _ => {}
            }
        }
        self.log.borrow_mut().frames.push((bounds, markers, label));
        list.clip(bounds, drawing);
    }

    fn repaint(&self) -> Repaint {
        self.log.borrow().repaint
    }
}

#[derive(Clone, Copy)]
enum Step {
    Press,
    Move,
    Lift,
    Down,
    Right,
    Swap,
    Idle,
}

fn sequence(swap: bool) -> &'static [Step] {
    if swap {
        &[
            Step::Press,
            Step::Move,
            Step::Swap,
            Step::Lift,
            Step::Idle,
            Step::Idle,
        ]
    } else {
        &[
            Step::Press,
            Step::Move,
            Step::Lift,
            Step::Down,
            Step::Right,
            Step::Down,
            Step::Down,
            Step::Down,
            Step::Idle,
            Step::Idle,
        ]
    }
}

fn check(log: &Log, step: Step, swap: bool, index: usize) {
    let trace = log.borrow();
    let (bounds, markers, label) = trace.frames.last().expect("painted frame");
    assert_eq!((bounds.w, bounds.h), (AREA.w, AREA.h));
    let name = match index {
        3 | 4 if !swap => "Fade end",
        5 if !swap => "Trim start",
        6 if !swap => "Trim end",
        _ => "Fade start",
    };
    assert_eq!(label, name);
    let left = if index == 0 {
        50.
    } else if swap && index >= 2 {
        90.
    } else {
        55.
    };
    let right = if !swap && index >= 4 { 155. } else { 150. };
    assert_eq!(markers[..2], [left, right]);
    assert_eq!(trace.repaint, Repaint::None);
    if matches!(step, Step::Idle) {
        assert_eq!(trace.edits.len(), if swap { 2 } else { 3 });
    }
}

fn named(name: Named, code: Code) -> Event {
    let key = keyboard::Key::Named(name);
    Event::Keyboard(keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: Physical::Code(code),
        location: Location::Standard,
        modifiers: Modifiers::empty(),
        text: None,
        repeat: false,
    })
}

fn immediate(external: bool, wave: bool, swap: bool) -> Trace {
    let (registry, resolver) = documents(false);
    let ui = compile(
        ENTRY,
        &resolver,
        &registry,
        builtin::skin_doc(),
        builtin::text_doc(),
        kithara_ui_gallery::custom::config(),
        &view::EMPTY,
    )
    .expect("valid document");
    let log = Log::default();
    let widgets = kinds(&log, external, wave);
    let page = Page::default();
    load_once().expect("loaded fonts");
    let mut renderer = FallbackRenderer::Secondary(TinySkiaRenderer::new(SANS, Pixels(14.)));
    let mut cache = Cache::default();
    let y = if wave { 1. } else { 81. };
    let mut messages = Vec::new();
    for (index, step) in sequence(swap).iter().copied().enumerate() {
        let viewport = if index == 0 {
            Viewport::with_physical_size(Size::new(200, 160), 1.)
        } else {
            Viewport::with_physical_size(Size::new(400, 320), 2.)
        };
        let ctx = Ctx::new(
            &ui,
            &page,
            &view::EMPTY,
            builtin::skin().document(),
            Clock::default(),
        )
        .with_kinds(&widgets)
        .with_viewport(Some(Rect {
            x: 0.,
            y: 0.,
            w: 200.,
            h: 160.,
        }));
        let content = tree::render(&ui.root, ctx, builtin::skin());
        let mut host = UserInterface::build(content, viewport.logical_size(), cache, &mut renderer);
        let cursor = Cursor::Available(Point::new(if index == 0 { 50. } else { 55. }, y));
        let mut send = |event| {
            host.update(
                &[event],
                cursor,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            )
        };
        let redraw = || Event::Window(window::Event::RedrawRequested(iced::time::Instant::now()));
        if index == 0 {
            send(redraw());
        }
        let event = match step {
            Step::Press => press(),
            Step::Move => moved(55., y),
            Step::Lift => release(),
            Step::Down => named(Named::ArrowDown, Code::ArrowDown),
            Step::Right => right(),
            Step::Swap => named(Named::Home, Code::Home),
            Step::Idle => redraw(),
        };
        let (state, _) = send(event);
        if matches!(step, Step::Idle) {
            assert!(matches!(
                state,
                State::Updated {
                    redraw_request: window::RedrawRequest::Wait,
                    ..
                }
            ));
        }
        if !(matches!(step, Step::Idle) || swap && index == 3) {
            assert_eq!(log.borrow().repaint, Repaint::NextFrame);
            assert!(matches!(
                state,
                State::Updated {
                    redraw_request: window::RedrawRequest::NextFrame,
                    ..
                }
            ));
        }
        send(redraw());
        host.draw(
            &mut renderer,
            &Theme::Dark,
            &renderer::Style::default(),
            cursor,
        );
        check(&log, step, swap, index);
        cache = host.into_cache();
    }
    log.take()
}

#[kithara::test(timeout(Long))]
fn iced_gallery_repaints_named_handles_like_the_external_editor() {
    for wave in [true, false] {
        assert_eq!(immediate(false, wave, false), immediate(true, wave, false));
        revision(&immediate(true, wave, true));
    }
}

#[kithara::test(timeout(Long))]
#[case::escape(Named::Escape, Code::Escape, 50.)]
#[case::revision(Named::Home, Code::Home, 90.)]
fn iced_admits_a_second_touch_after_cancel(
    #[case] key: Named,
    #[case] code: Code,
    #[case] start: f32,
) {
    let point = |x| Point::new(x, 1.);
    let a = Finger(1);
    let b = Finger(2);
    let events = [
        Event::Touch(Touch::FingerPressed {
            id: a,
            position: point(50.),
        }),
        Event::Touch(Touch::FingerMoved {
            id: a,
            position: point(55.),
        }),
        named(key, code),
        Event::Touch(Touch::FingerPressed {
            id: b,
            position: point(start),
        }),
        Event::Touch(Touch::FingerMoved {
            id: b,
            position: point(start + 5.),
        }),
        Event::Touch(Touch::FingerLifted {
            id: b,
            position: point(start + 5.),
        }),
        Event::Touch(Touch::FingerLifted {
            id: a,
            position: point(55.),
        }),
    ];
    let trace = iced_trace(events.map(|event| (event, Cursor::Unavailable)));
    let [
        Edit::Preview(first),
        Edit::Cancel(source, handle),
        Edit::Preview(second),
        Edit::Commit(commit),
    ] = trace.edits.as_slice()
    else {
        panic!("{trace:?}")
    };
    assert_eq!((*source, *handle), (first.source, first.handle));
    assert_eq!(second, commit);
    assert_eq!(
        commit.source.revision,
        INITIAL.source.revision + u64::from(key == Named::Home)
    );
    assert_eq!(
        commit.pair,
        [if key == Named::Home { 39. } else { 31. }, 50.]
    );
}

fn iced_trace(events: impl IntoIterator<Item = (Event, Cursor)>) -> Trace {
    let (registry, resolver) = documents(false);
    let ui = compile(
        ENTRY,
        &resolver,
        &registry,
        builtin::skin_doc(),
        builtin::text_doc(),
        kithara_ui_gallery::custom::config(),
        &view::EMPTY,
    )
    .expect("valid document");
    let log = Log::default();
    let widgets = kinds(&log, true, true);
    let page = Page::default();
    load_once().expect("loaded fonts");
    let mut renderer = FallbackRenderer::Secondary(TinySkiaRenderer::new(SANS, Pixels(14.)));
    let ctx = Ctx::new(
        &ui,
        &page,
        &view::EMPTY,
        builtin::skin().document(),
        Clock::default(),
    )
    .with_kinds(&widgets);
    let content = tree::render(&ui.root, ctx, builtin::skin());
    let mut host = UserInterface::build(
        content,
        Size::new(200., 160.),
        Cache::default(),
        &mut renderer,
    );
    for (event, cursor) in events {
        host.update(
            &[event],
            cursor,
            &mut renderer,
            &mut clipboard::Null,
            &mut Vec::new(),
        );
    }
    log.take()
}

fn check_secondary_first(trace: &Trace) {
    let [
        Edit::Preview(first),
        Edit::Commit(commit),
        Edit::Preview(next),
    ] = trace.edits.as_slice()
    else {
        panic!("{trace:?}")
    };
    assert_eq!(first, commit);
    assert_eq!(commit.pair, [31., 50.]);
    assert_eq!(next.pair, [32., 50.]);
}

#[kithara::test(timeout(Long))]
fn iced_secondary_first_keeps_primary_until_commit() {
    let start = Cursor::Available(Point::new(50., 1.));
    let end = Cursor::Available(Point::new(55., 1.));
    let touch = |id| {
        Event::Touch(Touch::FingerPressed {
            id: Finger(id),
            position: Point::new(55., 1.),
        })
    };
    let trace = iced_trace([
        (Event::Mouse(Mouse::ButtonPressed(Button::Right)), start),
        (press(), start),
        (moved(55., 1.), end),
        (Event::Mouse(Mouse::ButtonReleased(Button::Right)), end),
        (touch(1), Cursor::Unavailable),
        (release(), end),
        (touch(2), Cursor::Unavailable),
        (
            Event::Touch(Touch::FingerMoved {
                id: Finger(2),
                position: Point::new(60., 1.),
            }),
            Cursor::Unavailable,
        ),
    ]);
    check_secondary_first(&trace);
}

fn revision(trace: &Trace) {
    let [Edit::Preview(change), Edit::Cancel(source, handle)] = trace.edits.as_slice() else {
        panic!("{trace:?}")
    };
    assert_eq!(*source, INITIAL.source);
    assert_eq!(change.source, *source);
    assert_eq!(change.handle, *handle);
}

#[cfg(feature = "masonry")]
mod retained {
    use kithara_ui::{
        app::{Config, Ui},
        draw::Pt,
        interact::{Modifiers, PointerButton, PointerId, PointerPhase, mouse},
    };

    use super::{
        super::region_documents, Duration, Input, Key, Log, Page, Repaint, Step, Trace, WriteValue,
        builtin, check, check_secondary_first, documents, kinds, kithara, revision, sequence,
    };

    fn key(key: Key<'static>) -> Input<'static> {
        Input::KeyPressed {
            key,
            modifiers: Modifiers::default(),
            text: None,
        }
    }

    fn pointer(id: u64, phase: PointerPhase, x: f32, y: f32) -> Input<'static> {
        let mut p = mouse(phase, Some(Pt { x, y }));
        p.id = PointerId::finger(id);
        Input::Pointer(p)
    }

    fn retained(external: bool, wave: bool, swap: bool) -> Trace {
        let (registry, resolver) = documents(false);
        let log = Log::default();
        let widgets = kinds(&log, external, wave);
        let config = Config::builder()
            .endpoints(&registry)
            .resolver(&resolver)
            .kinds(&widgets)
            .text(builtin::text_doc())
            .build();
        let mut ui = Ui::new(Page::default(), config, (200, 160), 1.).expect("mounted editor");
        let y = if wave { 1. } else { 81. };
        ui.scene().expect("initial scene");
        ui.input(pointer(1, PointerPhase::Down, 50., y));
        ui.input(pointer(1, PointerPhase::Move, 55., y));
        ui.resize((400, 320), 2.);
        ui.input(pointer(1, PointerPhase::Up, 55., y));
        revision(&log.take());
        for (index, step) in sequence(swap).iter().copied().enumerate() {
            let count = log.borrow().frames.len();
            let input = match step {
                Step::Press => Some(pointer(1, PointerPhase::Down, 50., y)),
                Step::Move => Some(pointer(1, PointerPhase::Move, 55., y)),
                Step::Lift => Some(pointer(1, PointerPhase::Up, 55., y)),
                Step::Down => Some(key(Key::ArrowDown)),
                Step::Right => Some(key(Key::ArrowRight)),
                Step::Swap => Some(key(Key::Home)),
                Step::Idle => None,
            };
            if let Some(input) = input {
                ui.input(input);
                if !(swap && index == 3) {
                    assert_eq!(log.borrow().repaint, Repaint::NextFrame);
                }
            }
            ui.frame(Duration::from_millis(16));
            ui.scene().expect("updated scene");
            check(&log, step, swap, index);
            if matches!(step, Step::Idle) {
                assert_eq!(count, log.borrow().frames.len());
            }
        }
        log.take()
    }

    #[kithara::test(timeout(Long))]
    fn masonry_gallery_repaints_named_handles_like_the_external_editor() {
        for wave in [true, false] {
            assert_eq!(retained(false, wave, false), retained(true, wave, false));
            revision(&retained(true, wave, true));
        }
    }

    #[kithara::test(timeout(Long))]
    fn modal_admits_a_second_finger_before_the_first_lifts() {
        let (registry, resolver) = documents(false);
        let widgets = kithara_ui_gallery::custom::kinds();
        let config = Config::builder()
            .endpoints(&registry)
            .resolver(&resolver)
            .kinds(&widgets)
            .text(builtin::text_doc())
            .build();
        let mut ui = Ui::new(Page::default(), config, (200, 160), 1.).expect("mounted modal");
        ui.scene().expect("initial scene");
        ui.input(pointer(1, PointerPhase::Down, 50., 1.));
        ui.input(pointer(1, PointerPhase::Move, 70., 1.));
        ui.frame(Duration::from_millis(16));
        ui.scene().expect("modal scene");
        assert!(ui.app().open);
        let button = ui.rect_of("demo/inside").expect("visible button");
        let x = button.x + button.w * 0.5;
        let y = button.y + button.h * 0.5;
        ui.input(pointer(2, PointerPhase::Down, x, y));
        ui.input(pointer(2, PointerPhase::Up, x, y));
        ui.input(pointer(1, PointerPhase::Up, 70., 1.));
        assert_eq!(
            ui.app().writes,
            [
                (
                    "gallery.region.preview.Fade.Min".into(),
                    WriteValue::Range(34., 50.)
                ),
                ("gallery.region.cancel.Fade.Min".into(), WriteValue::Trigger),
                ("fixture.close".into(), WriteValue::Trigger),
            ]
        );
    }

    #[kithara::test(timeout(Long))]
    fn masonry_secondary_first_keeps_primary_until_commit() {
        let (registry, resolver) = documents(false);
        let log = Log::default();
        let widgets = kinds(&log, true, true);
        let config = Config::builder()
            .endpoints(&registry)
            .resolver(&resolver)
            .kinds(&widgets)
            .text(builtin::text_doc())
            .build();
        let mut ui = Ui::new(Page::default(), config, (200, 160), 1.).expect("mounted editor");
        ui.scene().expect("initial scene");
        let event = |phase, button, x| {
            let mut input = mouse(phase, Some(Pt { x, y: 1. }));
            input.button = button;
            Input::Pointer(input)
        };
        let primary = Some(PointerButton::Primary);
        let secondary = Some(PointerButton::Secondary);
        for input in [
            event(PointerPhase::Down, secondary, 50.),
            event(PointerPhase::Down, primary, 50.),
            event(PointerPhase::Move, None, 55.),
            event(PointerPhase::Up, secondary, 55.),
            pointer(1, PointerPhase::Down, 55., 1.),
            event(PointerPhase::Up, primary, 55.),
            pointer(2, PointerPhase::Down, 55., 1.),
            pointer(2, PointerPhase::Move, 60., 1.),
        ] {
            ui.input(input);
        }
        check_secondary_first(&log.borrow());
    }

    #[kithara::test(timeout(Long))]
    #[case::secondary(Some(PointerButton::Secondary), PointerPhase::Up)]
    #[case::other_up(Some(PointerButton::Other(7)), PointerPhase::Up)]
    #[case::other_double(Some(PointerButton::Other(7)), PointerPhase::DoubleClick)]
    #[case::idle_other(Some(PointerButton::Other(7)), PointerPhase::Down)]
    #[case::buttonless(None, PointerPhase::Up)]
    fn masonry_region_drag_commits_only_on_its_own_release(
        #[case] other: Option<PointerButton>,
        #[case] phase: PointerPhase,
    ) {
        let (registry, resolver) = documents(false);
        let widgets = kithara_ui_gallery::custom::kinds();
        let config = Config::builder()
            .endpoints(&registry)
            .resolver(&resolver)
            .kinds(&widgets)
            .text(builtin::text_doc())
            .build();
        let mut ui = Ui::new(Page::default(), config, (200, 160), 1.).expect("mounted controls");
        ui.scene().expect("initial scene");
        let event = |phase, button, x, y| {
            let mut input = mouse(phase, Some(Pt { x, y }));
            input.button = button;
            input
        };
        if phase == PointerPhase::Down {
            let mut down = event(phase, other, 50., 1.);
            down.id = PointerId::finger(1);
            ui.input(Input::Pointer(down));
            ui.input(pointer(1, PointerPhase::Move, 55., 1.));
            assert!(ui.app().writes.is_empty());
        }
        let primary = other.map(|_| PointerButton::Primary);
        ui.input(Input::Pointer(event(PointerPhase::Down, primary, 50., 1.)));
        ui.input(Input::Pointer(event(PointerPhase::Move, None, 55., 1.)));
        if other.is_some() && phase != PointerPhase::Down {
            ui.input(Input::Pointer(event(PointerPhase::Down, other, 55., 1.)));
            ui.input(Input::Pointer(event(phase, other, 55., 1.)));
            assert_eq!(ui.app().writes.len(), 1);
        }
        ui.input(Input::Pointer(event(PointerPhase::Move, None, 60., 81.)));
        assert_eq!(ui.app().writes.len(), 2);
        ui.input(Input::Pointer(event(PointerPhase::Up, primary, 60., 81.)));
        assert_eq!(
            ui.app().writes,
            [
                (
                    "gallery.region.preview.Fade.Min".into(),
                    WriteValue::Range(31., 50.)
                ),
                (
                    "gallery.region.preview.Fade.Min".into(),
                    WriteValue::Range(32., 50.)
                ),
                (
                    "gallery.region.commit.Fade.Min".into(),
                    WriteValue::Range(32., 50.)
                ),
            ]
        );
    }

    #[kithara::test(timeout(Long))]
    #[case::escape(false, false)]
    #[case::escape_move_b(false, true)]
    #[case::modal_move_b(true, true)]
    fn escape_releases_the_leaf_before_the_original_pointer_lifts(
        #[case] modal: bool,
        #[case] move_b: bool,
    ) {
        let (registry, resolver) = region_documents(false, move_b);
        let widgets = kithara_ui_gallery::custom::kinds();
        let config = Config::builder()
            .endpoints(&registry)
            .resolver(&resolver)
            .kinds(&widgets)
            .text(builtin::text_doc())
            .build();
        let mut ui = Ui::new(Page::default(), config, (200, 160), 1.).expect("mounted controls");
        ui.scene().expect("initial scene");
        ui.input(pointer(1, PointerPhase::Down, 50., 1.));
        let x = if modal { 70. } else { 55. };
        ui.input(pointer(1, PointerPhase::Move, x, 1.));
        if modal {
            ui.frame(Duration::from_millis(16));
            ui.scene().expect("modal scene");
            assert!(ui.app().open);
        }
        ui.input(key(Key::Escape));
        if modal {
            ui.frame(Duration::from_millis(16));
            ui.scene().expect("closed modal");
            assert!(!ui.app().open);
        }
        ui.input(pointer(2, PointerPhase::Down, 50., 81.));
        ui.input(pointer(2, PointerPhase::Move, 60., 81.));
        if move_b {
            ui.frame(Duration::from_millis(16));
            ui.scene().expect("moved envelope");
        }
        ui.input(pointer(2, PointerPhase::Up, 60., 81.));
        ui.input(pointer(1, PointerPhase::Up, x, 1.));
        let mut expected = vec![
            (
                "gallery.region.preview.Fade.Min".into(),
                WriteValue::Range(if modal { 34. } else { 31. }, 50.),
            ),
            ("gallery.region.cancel.Fade.Min".into(), WriteValue::Trigger),
        ];
        if modal {
            expected.push(("fixture.close".into(), WriteValue::Trigger));
        }
        expected.push((
            "gallery.region.preview.Fade.Min".into(),
            WriteValue::Range(32., 50.),
        ));
        expected.push(if move_b {
            ("gallery.region.cancel.Fade.Min".into(), WriteValue::Trigger)
        } else {
            (
                "gallery.region.commit.Fade.Min".into(),
                WriteValue::Range(32., 50.),
            )
        });
        assert_eq!(ui.app().writes, expected);
    }
}
