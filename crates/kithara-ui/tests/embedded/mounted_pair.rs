use kithara_test_utils::kithara;
use kithara_ui::{
    app::Ui,
    draw::{Pt, Rect},
    interact::{Input, Key, PointerButton, PointerId, PointerInput, PointerPhase, mouse},
    render::{
        UiEvent, WriteValue,
        custom::{Axis, CustomKinds, Half, PairAction, Size2, Surface, TwoAxis},
    },
};
use masonry::accesskit::{Action, ActionData, ActionRequest, Role};

use super::pair_host::{MODULE, Panel, frame, mount, point, send, switch, write};

fn area() -> Surface {
    Surface::rectangle(Size2::new(140.0, 100.0), [5.0; 4], Size2::new(10.0, 10.0)).expect("area")
}

pub(super) fn arc() -> TwoAxis {
    let band = area()
        .semicircle(Half::Upper, Pt { x: 70.0, y: 70.0 }, 20.0, 60.0, Some(10.0))
        .expect("band");
    TwoAxis::new(7, ["Angle", "Radius"], [0.5; 2], 0.25, band).expect("arc")
}

pub(super) fn rectangle() -> TwoAxis {
    TwoAxis::new(8, ["X", "Y"], [0.5; 2], 0.25, area()).expect("rectangle")
}

pub(super) fn map(action: PairAction) -> UiEvent {
    match action {
        PairAction::Preview(_, [x, y]) => write("preview", x, y),
        PairAction::Commit(_, [x, y]) => write("commit", x, y),
        PairAction::Cancel(_, [x, y]) => write("cancel", x, y),
        _ => panic!("unexpected action"),
    }
}

fn kinds() -> CustomKinds {
    CustomKinds::default()
        .with("two-axis", arc, map)
        .with("two-axis-rect", rectangle, map)
}

fn diagonal() -> [UiEvent; 3] {
    [
        write("preview", 0.0, 0.0),
        write("preview", 1.0, 1.0),
        write("commit", 1.0, 1.0),
    ]
}

fn commit_corner(ui: &mut Ui<'_, Panel>, rect: Rect) {
    for phase in [PointerPhase::Down, PointerPhase::Up] {
        send(ui, rect, phase, 130.0, 10.0);
    }
}

fn values(ui: &Ui<'_, Panel>) -> [f32; 2] {
    ui.axes("demo/rect").expect("rectangle").map(|a| a.value)
}

const ADAPTIVE: &str = r#"(schema:"kithara.module",version:1,id:"panel",chrome:Plain,
    root:Adaptive(id:"bank",measure:Width,size:(w:Fill,h:Fill),
    base:Custom(id:"rect",kind:"two-axis-rect",size:(w:Fixed(140.0),h:Fixed(100.0))),
    steps:[(from:400.0,node:Custom(id:"rect",kind:"two-axis-rect",
        size:(w:Fixed(140.0),h:Fixed(100.0))))]))"#;

#[kithara::test]
#[case::ordinary(MODULE)]
#[case::repeated(ADAPTIVE)]
fn skin_switch_restores_commit_and_cancels_only_the_live_preview(#[case] module: &str) {
    mount(&kinds(), module, |ui| {
        let rect = ui.rect_of("demo/rect").expect("rectangle");
        commit_corner(ui, rect);
        switch(ui);
        assert_eq!(values(ui), [1.0, 0.0]);
        let trace = ["preview", "commit"].map(|key| write(key, 1.0, 0.0));
        assert_eq!(ui.app().events, trace);
        send(ui, rect, PointerPhase::Down, 70.0, 50.0);
        switch(ui);
        assert_eq!(values(ui), [1.0, 0.0]);
        assert_eq!(ui.app().events.last(), Some(&write("cancel", 1.0, 0.0)));
        send(ui, rect, PointerPhase::Up, 70.0, 50.0);
        let trace = [write("preview", 0.5, 0.5), write("cancel", 1.0, 0.0)];
        assert_eq!(ui.app().events[2..], trace);
    });
}

#[kithara::test]
fn access_actions_select_and_step_the_second_axis() {
    mount(&kinds(), MODULE, |ui| {
        ui.set_access_tree(true).expect("enable access");
        let (_, tree) = ui.render().expect("frame").split();
        let tree = tree.expect("access tree");
        let (target, slider) = tree
            .nodes
            .into_iter()
            .find(|(_, node)| node.role() == Role::Slider && node.label() == Some("X"))
            .expect("rectangle");
        let select = Some(ActionData::CustomAction(1));
        for (action, data) in [(Action::CustomAction, select), (Action::Increment, None)] {
            assert!(slider.supports_action(action));
            ui.access_action(ActionRequest {
                action,
                target,
                data,
            })
            .expect("axis action");
        }
        assert_eq!(ui.app().events, [write("commit", 0.5, 0.75)]);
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
                ui.input(super::key_press(key));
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
        let rect = ui.axes("demo/rect").expect("rectangle");
        assert!(rect.iter().all(|a| !a.focused));
    });
}

fn finger(id: u64, phase: PointerPhase, rect: Rect) -> Input<'static> {
    let at = Some(point(rect, rect.w * 0.5, rect.h * 0.5));
    let id = PointerId::finger(id);
    Input::Pointer(PointerInput::new(id, None, phase, at, 1))
}

#[kithara::test(timeout(Long))]
fn escape_and_blur_admit_a_new_finger_before_the_old_one_lifts() {
    for escape in [true, false] {
        mount(&kinds(), MODULE, |ui| {
            let rect = ui.rect_of("demo/rect").expect("rectangle");
            ui.input(finger(1, PointerPhase::Down, rect));
            if escape {
                ui.input(super::key_press(Key::Escape));
            } else {
                ui.blur();
            }
            ui.input(finger(2, PointerPhase::Down, rect));
            ui.input(finger(1, PointerPhase::Up, rect));
            ui.input(finger(2, PointerPhase::Up, rect));
            let trace = ["preview", "cancel", "preview", "commit"];
            assert_eq!(ui.app().events, trace.map(|key| write(key, 0.5, 0.5)));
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
        let close = UiEvent::Write {
            key: "fixture.close".into(),
            value: WriteValue::Trigger,
        };
        let trace = [write("preview", 0.5, 0.5), write("cancel", 0.5, 0.5), close];
        assert_eq!(ui.app().events, trace);
    });
}

#[kithara::test(timeout(Long))]
#[case::mouse(true)]
#[case::buttonless(false)]
fn double_click_admits_a_finger_that_lifts_without_coordinates(#[case] explicit: bool) {
    mount(&kinds(), MODULE, |ui| {
        let rect = ui.rect_of("demo/rect").expect("rectangle");
        send(ui, rect, PointerPhase::Down, 10.0, 10.0);
        let at = Some(point(rect, 130.0, 90.0));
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
        send(ui, rect, PointerPhase::Move, 10.0, 10.0);
        ui.input(finger(2, PointerPhase::Down, rect));
        let up = PointerInput::new(PointerId::finger(2), None, PointerPhase::Up, None, 1);
        ui.input(Input::Pointer(up));
        let start = write("preview", 0.0, 0.0);
        let end = write("commit", 1.0, 1.0);
        let [preview, commit] = ["preview", "commit"].map(|key| write(key, 0.5, 0.5));
        assert_eq!(ui.app().events, [start, end, preview, commit]);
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
        commit_corner(ui, rect);
        ui.input(finger(1, PointerPhase::Down, rect));
        ui.app().open.set(true);
        frame(ui);
        assert_eq!(ui.axes("demo/rect"), None);
        let trace = [write("preview", 0.5, 0.5), write("cancel", 1.0, 0.0)];
        assert_eq!(ui.app().events[2..], trace);
        ui.input(finger(1, PointerPhase::Up, rect));
        if remount {
            switch(ui);
            assert_eq!(ui.axes("demo/rect"), None);
        }
        ui.app().open.set(false);
        frame(ui);
        assert_eq!(values(ui), [1.0, 0.0]);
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
        ui.input(super::key_press(Key::Escape));
        ui.input(finger(2, PointerPhase::Down, b));
        ui.app().open.set(true);
        frame(ui);
        assert_eq!(ui.rect_of("demo/a"), Some(a));
        assert_ne!(ui.rect_of("demo/b").expect("moved").x, b.x);
        ui.input(finger(2, PointerPhase::Up, b));
        let trace = ["preview", "cancel", "preview", "cancel"];
        assert_eq!(ui.app().events, trace.map(|key| write(key, 0.5, 0.5)));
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
            let mut input = mouse(phase, Some(point(rect, 70.0, 50.0)));
            input.button = Some(PointerButton::Other(7));
            ui.input(Input::Pointer(input));
            assert_eq!(ui.app().events, [write("preview", 0.0, 0.0)]);
        }
        send(ui, rect, PointerPhase::Move, 130.0, 90.0);
        assert_eq!(ui.app().events.last(), Some(&write("preview", 1.0, 1.0)));
        send(ui, rect, PointerPhase::Up, 130.0, 90.0);
        assert_eq!(ui.app().events, diagonal());
    });
}

#[kithara::test]
#[case::primary(Some(PointerButton::Primary))]
#[case::buttonless(None)]
fn unsupported_down_leaves_the_next_pointer_free_to_drag(#[case] button: Option<PointerButton>) {
    mount(&kinds(), MODULE, |ui| {
        let rect = ui.rect_of("demo/rect").expect("rectangle");
        let start = Some(point(rect, 10.0, 10.0));
        let end = Some(point(rect, 130.0, 90.0));
        let mut input = mouse(PointerPhase::Down, start);
        input.button = Some(PointerButton::Other(7));
        ui.input(Input::Pointer(input));
        assert!(ui.app().events.is_empty());
        for (phase, changed, at) in [
            (PointerPhase::Down, button, start),
            (PointerPhase::Move, None, end),
            (PointerPhase::Up, button, end),
        ] {
            let id = PointerId::finger(2);
            ui.input(Input::Pointer(PointerInput::new(id, changed, phase, at, 1)));
        }
        assert_eq!(ui.app().events, diagonal());
    });
}
