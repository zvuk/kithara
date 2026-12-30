use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    draw::Pt,
    interact::{Input, PointerPhase, PressKind, mouse},
    render::UiEvent,
};

use super::{
    column::{Board, column, mount},
    skin,
};

const PAD: &str = r#"Pressable(id:"pad",press:Command(id:"fixture.fire"),child:Spacer(id:"face",size:Some((w:Fill,h:Fill)))),
interactions:{"pad":Press(tolerance:8.,stages:Some([(start_ms:300,interval_ms:100),(start_ms:600,interval_ms:50)]))}"#;

fn point(phase: PointerPhase) -> Input<'static> {
    Input::Pointer(mouse(phase, Some(Pt { x: 20., y: 20. })))
}

fn trace(board: &Board) -> Vec<(PressKind, u128)> {
    board
        .events
        .iter()
        .filter_map(|e| match e {
            UiEvent::Press { key, event } => {
                assert_eq!(key, "demo/pad");
                Some((event.kind, event.at.as_millis()))
            }
            _ => None,
        })
        .collect()
}

#[kithara::test]
#[case::up(PointerPhase::Up, PressKind::Up)]
#[case::cancel(PointerPhase::Cancel, PressKind::Cancel)]
fn late_frame_delivers_each_stage_and_terminal_beats_equality(
    #[case] phase: PointerPhase,
    #[case] kind: PressKind,
) {
    let ms = Duration::from_millis;
    mount(skin(), PAD, column(), |ui| {
        ui.input(point(PointerPhase::Down));
        assert_eq!(ui.next_press_deadline(), Some(ms(300)));
        ui.frame(ms(660));
        ui.frame(Duration::ZERO);
        ui.frame_with_input(ms(40), [point(PointerPhase::Move), point(phase)]);
        assert_eq!(
            trace(ui.app()),
            [
                (PressKind::Down, 0),
                (PressKind::Repeat, 300),
                (PressKind::Repeat, 400),
                (PressKind::Repeat, 500),
                (PressKind::Repeat, 600),
                (PressKind::Repeat, 650),
                (kind, 700)
            ]
        );
        assert_eq!(ui.next_press_deadline(), None);
        ui.render().unwrap_or_else(|e| panic!("final frame: {e:?}"));
        ui.complete_frame();
        ui.frame(ms(900));
        assert!(!ui.needs_frame());
        assert_eq!(ui.app().events.len(), 7);
    });
}

#[kithara::test]
fn blur_cancels_the_owner_before_a_late_release() {
    mount(skin(), PAD, column(), |ui| {
        ui.input(point(PointerPhase::Down));
        ui.frame(Duration::from_millis(100));
        ui.blur();
        ui.input(point(PointerPhase::Up));
        ui.frame(Duration::from_secs(2));
        assert_eq!(
            trace(ui.app()),
            [(PressKind::Down, 0), (PressKind::Cancel, 100)]
        );
        assert_eq!(ui.next_press_deadline(), None);
        assert_eq!(ui.app().events.len(), 2);
    });
}

fn timed_column(art: &str, probe: impl FnOnce(&mut kithara_ui::app::Ui<'_, Board>)) {
    let root = format!(
        r#"Scroll(id:"strip",size:(w:Fill,h:Fill),
        child:Column(gap:0.,pad:0.,children:[
            Pressable(id:"pad",{art}press:Command(id:"fixture.fire"),
                child:Spacer(id:"face",size:Some((w:Fill,h:Fixed(40.))))),
            Spacer(id:"tail",size:Some((w:Fill,h:Fixed(200.))))
        ])),interactions:{{"pad":Press(hold_ms:500,tolerance:8.)}}"#
    );
    let mut snap = column();
    snap.slots.insert("demo/pad".to_owned(), 0);
    snap.threshold = 6.;
    snap.hold = Some(Duration::from_millis(500));
    mount(skin(), &root, snap, probe);
}

#[kithara::test]
#[case::plain("")]
#[case::illustrated(r#"label:"Pad",art:(normal:Icon(Play),pressed:Icon(Plus)),"#)]
fn column_takeover_cancels_the_timed_child_before_hold(#[case] art: &str) {
    timed_column(art, |ui| {
        super::snap::touch(ui, 3, PointerPhase::Down, 90., 80.);
        ui.frame(Duration::from_millis(100));
        super::snap::touch(ui, 3, PointerPhase::Move, 90., 70.);
        assert_eq!(ui.next_press_deadline(), None);
        super::snap::touch(ui, 3, PointerPhase::Up, 90., 70.);
        ui.frame(Duration::from_millis(500));
        assert_eq!(
            trace(ui.app()),
            [(PressKind::Down, 0), (PressKind::Cancel, 100)],
            "{:?}",
            ui.app().events
        );
        assert_eq!(ui.next_press_deadline(), None);
        assert!(ui.app().events.iter().any(|e| matches!(
            e,
            UiEvent::Scroll {
                phase: kithara_ui::render::ScrollPhase::Motion,
                ..
            }
        )));
        assert!(
            ui.app()
                .events
                .iter()
                .all(|e| !matches!(e, UiEvent::Write { .. }))
        );
    });
}

#[kithara::test]
#[case::plain("")]
#[case::illustrated(r#"label:"Pad",art:(normal:Icon(Play),pressed:Icon(Plus)),"#)]
fn timed_column_keeps_taps_and_recognized_holds(#[case] art: &str) {
    for (ms, y, expected) in [
        (
            100,
            76.,
            [
                (PressKind::Down, 0),
                (PressKind::Up, 100),
                (PressKind::Activate, 100),
            ],
        ),
        (
            500,
            70.,
            [
                (PressKind::Down, 0),
                (PressKind::LongPress, 500),
                (PressKind::Up, 500),
            ],
        ),
    ] {
        timed_column(art, |ui| {
            super::snap::touch(ui, 3, PointerPhase::Down, 90., 80.);
            ui.frame(Duration::from_millis(ms));
            for phase in [PointerPhase::Move, PointerPhase::Up] {
                super::snap::touch(ui, 3, phase, 90., y);
            }
            assert_eq!(trace(ui.app()), expected);
            assert_eq!(ui.next_press_deadline(), None);
            assert!(
                !ui.app()
                    .events
                    .iter()
                    .any(|e| matches!(e, UiEvent::Scroll { .. }))
            );
        });
    }
}
