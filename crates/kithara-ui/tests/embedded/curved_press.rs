use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    draw::Pt,
    interact::{
        Input, PointerPhase as P,
        PressKind::{self, Activate, Cancel, Down, LongPress, Repeat, Up},
        mouse,
    },
    render::{ScrollPhase, UiEvent},
};

use super::{
    column::{Board, column, mount},
    skin,
    snap::{advance, touch},
};

const PAD: &str = r#"Pressable(id:"pad",press:Command(id:"fixture.fire"),child:Spacer(id:"face",size:Some((w:Fill,h:Fill)))),
interactions:{"pad":Press(tolerance:8.,stages:Some([(start_ms:300,interval_ms:100),(start_ms:600,interval_ms:50)]))}"#;

fn point(phase: P) -> Input<'static> {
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
#[case::up(P::Up, Up)]
#[case::cancel(P::Cancel, Cancel)]
fn late_frame_delivers_each_stage_and_terminal_beats_equality(
    #[case] phase: P,
    #[case] kind: PressKind,
) {
    let ms = Duration::from_millis;
    mount(skin(), PAD, column(), |ui| {
        ui.input(point(P::Down));
        assert_eq!(ui.next_press_deadline(), Some(ms(300)));
        ui.frame(ms(660));
        ui.frame(Duration::ZERO);
        ui.frame_with_input(ms(40), [point(P::Move), point(phase)]);
        assert_eq!(
            trace(ui.app()),
            [
                (Down, 0),
                (Repeat, 300),
                (Repeat, 400),
                (Repeat, 500),
                (Repeat, 600),
                (Repeat, 650),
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
        ui.input(point(P::Down));
        ui.frame(Duration::from_millis(100));
        ui.blur();
        ui.input(point(P::Up));
        assert!(!advance(ui, 2000));
        assert!(!ui.needs_frame());
        assert_eq!(trace(ui.app()), [(Down, 0), (Cancel, 100)]);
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
fn column_preserves_child_until_takeover(#[case] art: &str) {
    for (ms, y, expected) in [
        (100, 70., &[(Down, 0), (Cancel, 100)][..]),
        (100, 76., &[(Down, 0), (Up, 100), (Activate, 100)]),
        (500, 70., &[(Down, 0), (LongPress, 500), (Up, 500)]),
    ] {
        timed_column(art, |ui| {
            touch(ui, 3, P::Down, 90., 80.);
            ui.frame(Duration::from_millis(ms));
            touch(ui, 3, P::Move, 90., y);
            let taken = expected[1].0 == Cancel;
            if taken {
                assert_eq!(ui.next_press_deadline(), None);
            }
            touch(ui, 3, P::Up, 90., y);
            if taken {
                ui.frame(Duration::from_millis(500));
            }
            assert_eq!(trace(ui.app()), expected);
            assert_eq!(ui.next_press_deadline(), None);
            for event in &ui.app().events {
                match event {
                    UiEvent::Scroll { .. } => assert!(taken),
                    UiEvent::Write { .. } => assert!(!taken),
                    _ => {}
                }
            }
            if taken {
                assert!(matches!(
                    ui.app().events[2],
                    UiEvent::Scroll {
                        phase: ScrollPhase::Motion,
                        ..
                    }
                ));
            }
        });
    }
}
