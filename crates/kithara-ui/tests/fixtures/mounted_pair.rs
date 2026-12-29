#[path = "pair_host.rs"]
mod pair_host;

use kithara_test_utils::kithara;
use kithara_ui::{
    draw::{Pt, Rect},
    interact::{
        Input, Key, Modifiers, PointerButton, PointerId, PointerInput, PointerPhase, mouse,
    },
    render::{
        UiEvent, WriteValue,
        custom::{Axis, CustomKinds, Half, PairAction, Size2, Surface, TwoAxis},
    },
};

use self::pair_host::{frame, mount, send, switch, write};

fn example(rectangle: bool) -> TwoAxis {
    let area = Surface::rectangle(Size2::new(140.0, 100.0), [5.0; 4], Size2::new(10.0, 10.0))
        .expect("area");
    if rectangle {
        TwoAxis::new(8, ["X", "Y"], [0.5; 2], 0.25, area).expect("rectangle")
    } else {
        TwoAxis::new(
            7,
            ["Angle", "Radius"],
            [0.5; 2],
            0.25,
            area.semicircle(Half::Upper, Pt { x: 70.0, y: 70.0 }, 20.0, 60.0, Some(10.0))
                .expect("band"),
        )
        .expect("arc")
    }
}

fn map(action: PairAction) -> UiEvent {
    match action {
        PairAction::Preview(_, [x, y]) => write("preview", x, y),
        PairAction::Commit(_, [x, y]) => write("commit", x, y),
        PairAction::Cancel(_, [x, y]) => write("cancel", x, y),
        _ => panic!("unexpected action"),
    }
}

fn kinds() -> CustomKinds {
    CustomKinds::default()
        .with("two-axis", || example(false), map)
        .with("two-axis-rect", || example(true), map)
}

const MODULE: &str = r#"(schema:"kithara.module",version:1,id:"panel",chrome:Plain,
root:Row(pad:0.0,gap:0.0,children:[
Custom(id:"pair",kind:"two-axis",size:(w:Fixed(140.0),h:Fixed(100.0))),
Custom(id:"rect",kind:"two-axis-rect",size:(w:Fixed(140.0),h:Fixed(100.0)))]))"#;

#[kithara::test]
fn skin_switch_restores_commit_and_cancels_only_the_live_preview() {
    mount(&kinds(), MODULE, |ui| {
        let rect = ui.rect_of("demo/rect").expect("rectangle");
        for phase in [PointerPhase::Down, PointerPhase::Up] {
            send(ui, rect, phase, 130.0, 10.0);
        }
        switch(ui);
        assert_eq!(
            ui.axes("demo/rect").expect("committed").map(|a| a.value),
            [1.0, 0.0]
        );
        assert_eq!(
            ui.app().events,
            [write("preview", 1.0, 0.0), write("commit", 1.0, 0.0)]
        );
        send(ui, rect, PointerPhase::Down, 70.0, 50.0);
        switch(ui);
        assert_eq!(
            ui.axes("demo/rect").expect("restored").map(|a| a.value),
            [1.0, 0.0]
        );
        assert_eq!(ui.app().events.last(), Some(&write("cancel", 1.0, 0.0)));
        send(ui, rect, PointerPhase::Up, 70.0, 50.0);
        assert_eq!(
            ui.app().events[2..],
            [write("preview", 0.5, 0.5), write("cancel", 1.0, 0.0)]
        );
    });
}

#[kithara::test]
fn only_the_focused_axis_steps_in_a_mounted_pair() {
    mount(&kinds(), MODULE, |ui| {
        for (path, names) in [
            ("demo/rect", ["X", "Y"]),
            ("demo/pair", ["Angle", "Radius"]),
        ] {
            let rect = ui.rect_of(path).expect("pair");
            let y = if path == "demo/rect" { 50.0 } else { 30.0 };
            for phase in [PointerPhase::Down, PointerPhase::Up] {
                send(ui, rect, phase, 70.0, y);
            }
            let start = ui.app().events.len();
            for key in [Key::ArrowRight, Key::Space, Key::ArrowDown] {
                ui.input(Input::KeyPressed {
                    key,
                    modifiers: Modifiers::default(),
                    text: None,
                });
            }
            assert_eq!(
                ui.app().events[start..],
                [write("commit", 0.75, 0.5), write("commit", 0.75, 0.75)]
            );
            let axes = ui.axes(path).expect("accessible pair");
            assert_eq!(
                axes.map(|a| (a.axis, a.name, a.value, a.step, a.focused)),
                [
                    (Axis::First, names[0], 0.75, 0.25, false),
                    (Axis::Second, names[1], 0.75, 0.25, true)
                ]
            );
        }
        assert!(
            ui.axes("demo/rect")
                .expect("rectangle")
                .iter()
                .all(|a| !a.focused)
        );
    });
}

fn finger(id: u64, phase: PointerPhase, rect: Rect) -> Input<'static> {
    let at = Pt {
        x: rect.x + rect.w * 0.5,
        y: rect.y + rect.h * 0.5,
    };
    Input::Pointer(PointerInput::new(
        PointerId::finger(id),
        None,
        phase,
        Some(at),
        1,
    ))
}

#[kithara::test(timeout(Long))]
fn escape_and_blur_admit_a_new_finger_before_the_old_one_lifts() {
    for escape in [true, false] {
        mount(&kinds(), MODULE, |ui| {
            let rect = ui.rect_of("demo/rect").expect("rectangle");
            ui.input(finger(1, PointerPhase::Down, rect));
            if escape {
                ui.input(Input::KeyPressed {
                    key: Key::Escape,
                    modifiers: Modifiers::default(),
                    text: None,
                });
            } else {
                ui.blur();
            }
            ui.input(finger(2, PointerPhase::Down, rect));
            ui.input(finger(1, PointerPhase::Up, rect));
            ui.input(finger(2, PointerPhase::Up, rect));
            assert_eq!(
                ui.app().events,
                [
                    write("preview", 0.5, 0.5),
                    write("cancel", 0.5, 0.5),
                    write("preview", 0.5, 0.5),
                    write("commit", 0.5, 0.5)
                ]
            );
        });
    }
}

#[kithara::test(timeout(Long))]
fn modal_retires_the_pair_once_and_accepts_a_different_finger() {
    let module = r#"(schema:"kithara.module",version:1,id:"panel",chrome:Plain,
    root:Column(size:(w:Fill,h:Fill),gap:0.0,pad:0.0,children:[
        Modal(id:"veil",open:Model(id:"fixture.open"),close:Command(id:"fixture.close"),
        content:Column(id:"surface",size:(w:Fixed(60.0),h:Fixed(40.0)),gap:0.0,pad:0.0,children:[
            Button(id:"inside",label:"Close",write:Command(id:"fixture.close"),size:(w:Fill,h:Fill))])),
        Custom(id:"rect",kind:"two-axis-rect",size:(w:Fixed(140.0),h:Fixed(100.0)))]))"#;
    mount(&kinds(), module, |ui| {
        let rect = ui.rect_of("demo/rect").expect("rectangle");
        ui.input(finger(1, PointerPhase::Down, rect));
        ui.app().open.set(true);
        frame(ui);
        let button = ui.rect_of("demo/inside").expect("button");
        ui.input(finger(2, PointerPhase::Down, button));
        ui.input(finger(2, PointerPhase::Up, button));
        ui.input(finger(1, PointerPhase::Up, rect));
        assert_eq!(
            ui.app().events,
            [
                write("preview", 0.5, 0.5),
                write("cancel", 0.5, 0.5),
                UiEvent::Write {
                    key: "fixture.close".into(),
                    value: WriteValue::Trigger
                }
            ]
        );
    });
}

#[kithara::test(timeout(Long))]
#[case::mouse(true)]
#[case::buttonless(false)]
fn double_click_admits_a_finger(#[case] explicit: bool) {
    mount(&kinds(), MODULE, |ui| {
        let rect = ui.rect_of("demo/rect").expect("rectangle");
        send(ui, rect, PointerPhase::Down, 10.0, 10.0);
        let at = Some(Pt {
            x: rect.x + 130.0,
            y: rect.y + 90.0,
        });
        for button in [PointerButton::Secondary, PointerButton::Auxiliary] {
            let mut foreign = mouse(PointerPhase::Up, at);
            foreign.button = Some(button);
            ui.input(Input::Pointer(foreign));
        }
        let mut end = mouse(PointerPhase::DoubleClick, at);
        if !explicit {
            end.button = None;
        }
        ui.input(Input::Pointer(end));
        ui.input(finger(2, PointerPhase::Down, rect));
        assert_eq!(
            ui.app().events,
            [
                write("preview", 0.0, 0.0),
                write("commit", 1.0, 1.0),
                write("preview", 0.5, 0.5)
            ]
        );
    });
}

#[kithara::test(timeout(Long))]
#[case::same_skin(false)]
#[case::new_skin(true)]
fn hiding_a_captured_leaf_delivers_cancel_once(#[case] remount: bool) {
    let module = r#"(schema:"kithara.module",version:1,id:"panel",chrome:Plain,
    root:Column(pad:0.0,gap:0.0,children:[Optional(id:"holder",hidden:Model(id:"fixture.open"),
    child:Custom(id:"rect",kind:"two-axis-rect",size:(w:Fixed(140.0),h:Fixed(100.0))))]))"#;
    mount(&kinds(), module, |ui| {
        let rect = ui.rect_of("demo/rect").expect("rectangle");
        for phase in [PointerPhase::Down, PointerPhase::Up] {
            send(ui, rect, phase, 130.0, 10.0);
        }
        ui.input(finger(1, PointerPhase::Down, rect));
        ui.app().open.set(true);
        frame(ui);
        assert_eq!(ui.axes("demo/rect"), None);
        assert_eq!(
            ui.app().events[2..],
            [write("preview", 0.5, 0.5), write("cancel", 1.0, 0.0)]
        );
        ui.input(finger(1, PointerPhase::Up, rect));
        if remount {
            switch(ui);
            assert_eq!(ui.axes("demo/rect"), None);
        }
        ui.app().open.set(false);
        frame(ui);
        assert_eq!(
            ui.axes("demo/rect").expect("visible").map(|a| a.value),
            [1.0, 0.0]
        );
        assert_eq!(ui.app().events.len(), 4);
    });
}

#[kithara::test(timeout(Long))]
fn escape_transfers_geometry_tracking_to_the_next_pair() {
    let module = r#"(schema:"kithara.module",version:1,id:"panel",chrome:Plain,
    root:Row(pad:0.0,gap:0.0,children:[
        Custom(id:"a",kind:"two-axis-rect",size:(w:Fixed(140.0),h:Fixed(100.0))),
        Optional(id:"gap",hidden:Model(id:"fixture.open"),
            child:Spacer(id:"space",size:Some((w:Fixed(40.0),h:Fixed(100.0))))),
        Custom(id:"b",kind:"two-axis-rect",size:(w:Fixed(140.0),h:Fixed(100.0)))]))"#;
    mount(&kinds(), module, |ui| {
        let a = ui.rect_of("demo/a").expect("first");
        let b = ui.rect_of("demo/b").expect("second");
        ui.input(finger(1, PointerPhase::Down, a));
        ui.input(Input::KeyPressed {
            key: Key::Escape,
            modifiers: Modifiers::default(),
            text: None,
        });
        ui.input(finger(2, PointerPhase::Down, b));
        ui.app().open.set(true);
        frame(ui);
        assert_eq!(ui.rect_of("demo/a"), Some(a));
        assert_ne!(ui.rect_of("demo/b").expect("moved").x, b.x);
        ui.input(finger(2, PointerPhase::Up, b));
        assert_eq!(
            ui.app().events,
            [
                write("preview", 0.5, 0.5),
                write("cancel", 0.5, 0.5),
                write("preview", 0.5, 0.5),
                write("cancel", 0.5, 0.5),
            ]
        );
    });
}

#[kithara::test]
#[case::up(PointerPhase::Up)]
#[case::double_click(PointerPhase::DoubleClick)]
fn unsupported_buttons_preserve_the_primary_drag(#[case] end: PointerPhase) {
    mount(&kinds(), MODULE, |ui| {
        let rect = ui.rect_of("demo/rect").expect("rectangle");
        send(ui, rect, PointerPhase::Down, 10.0, 10.0);
        for phase in [PointerPhase::Down, end] {
            let mut input = mouse(
                phase,
                Some(Pt {
                    x: rect.x + 70.0,
                    y: rect.y + 50.0,
                }),
            );
            input.button = Some(PointerButton::Other(7));
            ui.input(Input::Pointer(input));
            assert_eq!(ui.app().events, [write("preview", 0.0, 0.0)]);
        }
        send(ui, rect, PointerPhase::Move, 130.0, 90.0);
        assert_eq!(ui.app().events.last(), Some(&write("preview", 1.0, 1.0)));
        send(ui, rect, PointerPhase::Up, 130.0, 90.0);
        assert_eq!(
            ui.app().events,
            [
                write("preview", 0.0, 0.0),
                write("preview", 1.0, 1.0),
                write("commit", 1.0, 1.0)
            ]
        );
    });
}

#[kithara::test]
#[case::primary(Some(PointerButton::Primary))]
#[case::buttonless(None)]
fn unsupported_down_leaves_the_next_pointer_free_to_drag(#[case] button: Option<PointerButton>) {
    mount(&kinds(), MODULE, |ui| {
        let rect = ui.rect_of("demo/rect").expect("rectangle");
        let start = Some(Pt {
            x: rect.x + 10.0,
            y: rect.y + 10.0,
        });
        let end = Some(Pt {
            x: rect.x + 130.0,
            y: rect.y + 90.0,
        });
        let mut input = mouse(PointerPhase::Down, start);
        input.button = Some(PointerButton::Other(7));
        ui.input(Input::Pointer(input));
        assert!(ui.app().events.is_empty());
        for (phase, changed, at) in [
            (PointerPhase::Down, button, start),
            (PointerPhase::Move, None, end),
            (PointerPhase::Up, button, end),
        ] {
            ui.input(Input::Pointer(PointerInput::new(
                PointerId::finger(2),
                changed,
                phase,
                at,
                1,
            )));
        }
        assert_eq!(
            ui.app().events,
            [
                write("preview", 0.0, 0.0),
                write("preview", 1.0, 1.0),
                write("commit", 1.0, 1.0)
            ]
        );
    });
}

#[kithara::test]
fn a_repeated_adaptive_pair_keeps_its_commit_across_skin_remount() {
    let module = r#"(schema:"kithara.module",version:1,id:"panel",chrome:Plain,
    root:Adaptive(id:"bank",measure:Width,size:(w:Fill,h:Fill),
    base:Custom(id:"rect",kind:"two-axis-rect",size:(w:Fixed(140.0),h:Fixed(100.0))),
    steps:[(from:400.0,node:Custom(id:"rect",kind:"two-axis-rect",
        size:(w:Fixed(140.0),h:Fixed(100.0))))]))"#;
    mount(&kinds(), module, |ui| {
        let rect = ui.rect_of("demo/rect").expect("second occurrence");
        for phase in [PointerPhase::Down, PointerPhase::Up] {
            send(ui, rect, phase, 130.0, 10.0);
        }
        switch(ui);
        assert_eq!(
            ui.axes("demo/rect")
                .expect("restored pair")
                .map(|axis| axis.value),
            [1.0, 0.0]
        );
        assert_eq!(
            ui.app().events,
            [write("preview", 1.0, 0.0), write("commit", 1.0, 0.0)]
        );
    });
}
