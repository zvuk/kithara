use iced::{time::Instant, window};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    draw::Pt,
    interact::{Input, PointerPhase, Scroll, ScrollAxis},
    render::{ScrollPhase, ScrollSnap, SnapMode, UiEvent, WindowCommand, WindowEdge, WriteValue},
    skin::ScrollStyle,
    source::MemResolver,
};

use super::{
    modal::{
        Holds, Page, Step, WINDOW, both, centre, compiled, laid, page, play_retained, with_retained,
    },
    press::trigger,
    rack::{app, assert_both, documents, list, probe, pt, rack_page},
};
use crate::immediate::Immediate;

fn aligned() -> Page {
    Page {
        snap: Some(
            ScrollSnap::builder()
                .axis(ScrollAxis::Vertical)
                .snap(SnapMode::Item {
                    extent: 40.0,
                    band: 0.5,
                })
                .keys(vec![7, 9, 20, 42])
                .build(),
        ),
        ..Page::default()
    }
}

#[kithara::test]
fn keyed_viewports_admit_two_contacts_before_lead_selection() {
    let resolver = page(
        "page",
        r#"Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
        Scroll(id: "a", size: (w: Fill, h: Fill), child: Spacer(id: "a0", size: (w: Fill, h: Fixed(400.0)))),
        Scroll(id: "b", size: (w: Fill, h: Fill), child: Spacer(id: "b0", size: (w: Fill, h: Fixed(400.0))))
    ])"#,
        false,
    );
    let steps = [
        down(1, pt(80.0, 170.0)),
        down(2, pt(330.0, 190.0)),
        travel(1, pt(80.0, 130.0)),
        travel(2, pt(330.0, 110.0)),
        lift(2, pt(330.0, 110.0)),
        lift(1, pt(80.0, 130.0)),
    ];
    for events in both(&resolver, aligned, &steps) {
        let releases: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                UiEvent::Scroll {
                    path,
                    phase: ScrollPhase::Release { .. },
                    position,
                } => Some((path.as_str(), position.key)),
                _ => None,
            })
            .collect();
        assert_eq!(releases, [("demo/b", 20), ("demo/a", 9)]);
    }
}

#[kithara::test]
fn keyed_pan_leaves_another_columns_captured_control_alone() {
    let resolver = page(
        "page",
        r#"Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
        Scroll(id: "a", size: (w: Fill, h: Fill), child: Column(gap: 0.0, pad: 0.0, children: [
            Knob(id: "dial", size: (w: Fixed(38.0), h: Fixed(40.0)),
                read: Model(id: "fixture.dial"), write: Parameter(id: "fixture.dial")),
            Spacer(id: "a0", size: (w: Fill, h: Fixed(400.0))),
        ])),
        Scroll(id: "b", size: (w: Fill, h: Fill), child: Spacer(id: "b0", size: (w: Fill, h: Fixed(400.0))))
    ])"#,
        false,
    );
    let dial = with_retained(&resolver, aligned(), |ui| centre(laid(ui, "demo/dial")));
    let up = pt(dial.x, dial.y - 30.0);
    let steps = [
        down(1, dial),
        down(2, pt(330.0, 190.0)),
        travel(2, pt(330.0, 110.0)),
        lift(2, pt(330.0, 110.0)),
        travel(1, up),
        lift(1, up),
    ];
    for events in both(&resolver, aligned, &steps) {
        let writes: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, UiEvent::Write { .. }))
            .collect();
        assert_eq!(writes, [&turned()], "{events:?}");
        assert!(events.iter().any(|e| matches!(e, UiEvent::Scroll { path, phase: ScrollPhase::Release { .. }, position } if path == "demo/b" && position.key == 20)));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, UiEvent::Scroll { path, .. } if path == "demo/a"))
        );
    }
}

#[kithara::test]
fn keyed_controls_defer_activation_and_give_a_drag_to_the_viewport() {
    let resolver = page(
        "page",
        r#"Scroll(id: "list", size: (w: Fill, h: Fill),
        child: Column(gap: 0.0, pad: 0.0, children: [
            Chip(id: "tile", label: "ONE", size: (w: Fill, h: Fixed(40.0)),
                read: Model(id: "fixture.open"), write: Command(id: "fixture.row0")),
            Spacer(id: "rest", size: (w: Fill, h: Fixed(80.0)))
        ]))"#,
        false,
    );
    let tiles = || {
        let mut page = aligned();
        let snap = page.snap.as_mut().expect("aligned page");
        snap.slots.insert("demo/tile".to_owned(), 7);
        snap.hold = Some(Duration::from_millis(500));
        page
    };
    let at = pt(120.0, 160.0);
    for events in both(&resolver, tiles, &tap(1, at)) {
        assert!(
            matches!(
                events.as_slice(),
                [UiEvent::Scroll {
                    phase: ScrollPhase::Tap { key: 7 },
                    ..
                }]
            ),
            "{events:?}"
        );
    }
    for events in both(&resolver, tiles, &drag(2, at, pt(120.0, 120.0))) {
        assert!(
            matches!(
                events.first(),
                Some(UiEvent::Scroll {
                    phase: ScrollPhase::Cancel { key: 7 },
                    ..
                })
            ),
            "{events:?}"
        );
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::Scroll {
                phase: ScrollPhase::Release { changed: true },
                ..
            }
        )));
        assert!(!events.iter().any(|e| matches!(e, UiEvent::Write { .. })));
    }
    let ui = compiled(&resolver);
    let mut host = Immediate::mount(tiles(), &ui, builtin::skin(), WINDOW);
    let idle = Instant::now() - Duration::from_secs(5);
    host.window_at(at, window::Event::RedrawRequested(idle));
    host.finger_at(1, PointerPhase::Down, at);
    assert!(
        host.app().published.is_empty(),
        "time before the press cannot trigger a hold"
    );
    let mut skin = builtin::skin().clone();
    skin.scroll.style = ScrollStyle::Rack;
    host.wear(&skin);
    host.finger_at(1, PointerPhase::Up, at);
    assert!(
        matches!(
            host.app().published.as_slice(),
            [UiEvent::Scroll {
                phase: ScrollPhase::Cancel { key: 7 },
                ..
            }]
        ),
        "{:?}",
        host.app().published
    );
}

const fn down(finger: u64, at: Pt) -> Step {
    Step::Touch(finger, PointerPhase::Down, at)
}

const fn travel(finger: u64, to: Pt) -> Step {
    Step::Touch(finger, PointerPhase::Move, to)
}

const fn lift(finger: u64, at: Pt) -> Step {
    Step::Touch(finger, PointerPhase::Up, at)
}

const fn tap(finger: u64, at: Pt) -> [Step; 2] {
    [down(finger, at), lift(finger, at)]
}

const fn drag(finger: u64, from: Pt, to: Pt) -> [Step; 3] {
    [down(finger, from), travel(finger, to), lift(finger, to)]
}

/// The lower half of the knob, which shows at the bottom of the rack, and the
/// point of a drag that turns it.
fn knob(resolver: &MemResolver) -> [Pt; 2] {
    let list = list();
    let dial = with_retained(resolver, app(), |ui| laid(ui, "demo/dial"));
    let grip = pt(dial.x + dial.w / 2.0, list.y + list.h - 5.0);
    [grip, pt(grip.x, grip.y - 30.0)]
}

/// The top of the left rail, and the point of a drag that takes the rack to
/// its end.
fn rail() -> [Pt; 2] {
    let list = list();
    [
        pt(list.x + 2.0, list.y + 5.0),
        pt(probe(list).x, list.y + list.h + 40.0),
    ]
}

/// What [`knob`] writes when it turns.
fn turned() -> UiEvent {
    UiEvent::Write {
        key: "fixture.dial".to_owned(),
        value: WriteValue::Scalar(f64::from(0.5_f32 + 30.0 / 140.0)),
    }
}

/// A finger on free content takes the content along. The mouse has the wheel
/// and the rails for that.
#[kithara::test]
fn a_finger_pans_a_rack_and_the_mouse_does_not() {
    let resolver = documents();
    let top = probe(list());
    let up = pt(top.x, top.y - 80.0);
    let press = Step::Click(top);

    let finger = [&drag(1, top, up)[..], &[press]].concat();
    assert_both(&resolver, &finger, &[trigger("fixture.row0")], "a finger");
    assert_both(&resolver, &[Step::Drag(top, up), press], &[], "the mouse");
}

/// A finger or a wheel on a knob turns the knob and leaves the rack where it
/// stands.
#[kithara::test]
fn a_knob_in_a_rack_turns_in_place() {
    let resolver = documents();
    let [grip, up] = knob(&resolver);
    let beside = Step::Click(pt(probe(list()).x, grip.y));

    let finger = [&drag(1, grip, up)[..], &[beside]].concat();
    assert_both(&resolver, &finger, &[turned()], "a finger");
    for events in both(&resolver, app, &[Step::Wheel(grip, -1.0), beside]) {
        assert!(
            matches!(events.as_slice(), [UiEvent::Write { key, .. }] if key == "fixture.dial"),
            "a wheel: {events:?}"
        );
    }
}

#[kithara::test]
fn a_number_in_a_rack_turns_in_place() {
    const NUMBERED: &str = r#"Scroll(id: "list", size: (w: Fill, h: Fixed(80.0)),
    child: Column(gap: 0.0, pad: 0.0, children: [
        Column(id: "number", size: (w: Fill, h: Fixed(36.0)),
            write: Parameter(id: "fixture.dial"),
            children: [Spacer(id: "value", size: Some((w: Fill, h: Fill)))]),
        Pressable(id: "row0", press: Command(id: "fixture.row0"),
            child: Spacer(id: "row0-face", size: Some((w: Fill, h: Fixed(40.0))))),
        Spacer(id: "tail", size: Some((w: Fill, h: Fixed(400.0)))),
    ]))"#;

    let resolver = page("page", NUMBERED, false);
    let value = with_retained(&resolver, app(), |ui| centre(laid(ui, "demo/value")));
    let up = pt(value.x, value.y - 60.0);
    let beside = Step::Click(pt(value.x + 40.0, value.y));
    for events in both(
        &resolver,
        app,
        &[&drag(1, value, up)[..], &[beside]].concat(),
    ) {
        assert!(
            matches!(events.as_slice(), [UiEvent::Write { key, .. }] if key == "fixture.dial"),
            "a finger: {events:?}"
        );
    }
}

/// The wheel acts where the mouse stands, wherever a finger lifted.
#[kithara::test]
fn a_finger_does_not_take_the_wheel_along() {
    let resolver = documents();
    let [grip, _] = knob(&resolver);
    with_retained(&resolver, app(), |ui| {
        let over_the_rack = Step::Click(probe(list()));
        play_retained(ui, &[over_the_rack, down(1, grip), lift(1, grip)]);
        ui.input(Input::Wheel(Scroll::Lines { x: 0.0, y: -1.0 }));
        assert_eq!(ui.app().published, []);
    });
}

/// Plays a gesture with a rail and with a knob, in a module with an engine
/// above its controls and in one without. `steps` takes the point where the
/// gesture begins and the point where it ends. Both hosts must take the
/// gesture to its end once.
fn assert_gestures(steps: impl Fn(Pt, Pt) -> Vec<Step>, what: &str) {
    let top = Step::Click(probe(list()));
    for module in ["page", "app-bar"] {
        let resolver = rack_page(module, false);
        for (control, [from, to], expected) in [
            ("a rail", rail(), trigger("fixture.row3")),
            ("a knob", knob(&resolver), turned()),
        ] {
            assert_both(
                &resolver,
                &[steps(from, to), vec![top]].concat(),
                &[expected],
                &format!("{control} in {module}, {what}"),
            );
        }
    }
}

#[kithara::test]
fn a_second_finger_leaves_the_gesture_of_the_first_alone() {
    let top = probe(list());
    assert_gestures(
        |from, to| {
            let held = [travel(1, to), lift(1, to)];
            [&[down(1, from)][..], &tap(2, top), &held].concat()
        },
        "while another finger taps",
    );
}

/// A window that lost the focus can miss the lift. The gesture under way ends,
/// and another finger can begin one. A tap shows where the rack stands in
/// between. A click would first move the pointer, and a rail follows that.
#[kithara::test]
fn a_lost_focus_ends_a_gesture() {
    let top = probe(list());
    assert_gestures(
        |from, to| {
            let lost = [down(1, from), Step::Blur, travel(1, to)];
            [&lost[..], &tap(2, top), &drag(2, from, to)].concat()
        },
        "for a new finger after a lost focus",
    );
}

/// The immediate host misses a lift that a surface above the window took. The
/// rail must not follow the finger after its next press, also when a control
/// before the window takes that press.
#[kithara::test]
fn a_new_press_ends_a_rail_drag_that_missed_its_lift() {
    let top = probe(list());
    let [start, end] = rail();
    for module in ["page", "app-bar"] {
        let resolver = rack_page(module, false);
        let field = with_retained(&resolver, app(), |ui| centre(laid(ui, "demo/query")));
        let steps = [
            &[down(1, start)][..],
            &tap(1, field),
            &[travel(1, end)],
            &tap(1, top),
            &drag(1, start, end),
            &tap(1, top),
        ];
        let [_, immediate] = both(&resolver, app, &steps.concat());
        assert_eq!(immediate, [trigger("fixture.row3")], "in {module}");
    }
}

/// Another skin gives the retained host a new tree, which has not captured the
/// finger. The rack keeps its place, but it is not held any more.
#[kithara::test]
fn a_new_tree_does_not_hold_the_rail_of_the_old_one() {
    let resolver = Holds::Listing.documents();
    let dressed = Page {
        open: true,
        redress: Some(builtin::skin()),
        ..app()
    };
    with_retained(&resolver, dressed, |ui| {
        let header = laid(ui, "demo/header-face");
        let row = centre(laid(ui, "demo/row0-face"));
        let rail = pt(header.x + 2.0, header.y + header.h + 5.0);
        let steps = [
            &[
                down(1, rail),
                Step::Escape,
                travel(1, pt(row.x, rail.y + 60.0)),
            ][..],
            &tap(1, row),
        ];
        play_retained(ui, &steps.concat());
        let expected = ["fixture.close", "fixture.row0"].map(trigger);
        assert_eq!(ui.app().published, expected);
    });
}

/// The window system follows the pointer that resizes the window, and the
/// document can miss its lift.
#[kithara::test]
fn a_window_resize_leaves_the_document_to_the_next_finger() {
    let resolver = rack_page("page", true);
    let list = list();
    let below = pt(probe(list).x, list.y + list.h + 40.0);
    assert_both(
        &resolver,
        &[down(1, pt(1.0, below.y)), down(2, below), lift(2, below)],
        &[
            UiEvent::Window(WindowCommand::Resize(WindowEdge::West)),
            trigger("fixture.page"),
        ],
        "a finger on the page after one on the window edge",
    );
}
