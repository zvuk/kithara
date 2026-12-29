use std::{cell::RefCell, rc::Rc};

use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::Ui,
    draw::Pt,
    interact::{Input, Key, PointerId, PointerInput, PointerPhase, ScrollAxis, mouse},
    render::{
        ScrollPhase, ScrollSnap, SnapMode, UiEvent, WriteValue,
        custom::{CustomKinds, PairAction},
    },
};

use super::{
    column::{Board, mount_with},
    mounted_pair::{arc, map, rectangle},
    pair_host::{point, write},
    skin,
};

fn send(ui: &mut Ui<'_, Board>, phase: PointerPhase, x: f32, y: f32) {
    ui.input(Input::Pointer(mouse(phase, Some(Pt { x, y }))));
}

fn finger(ui: &mut Ui<'_, Board>, id: u64, phase: PointerPhase, at: Pt) {
    let pointer = PointerInput::new(PointerId::finger(id), None, phase, Some(at), 1);
    ui.input(Input::Pointer(pointer));
}

fn advance(ui: &mut Ui<'_, Board>, elapsed: Duration) {
    ui.frame(elapsed);
    ui.render().expect("layout");
    ui.complete_frame();
}

fn offset(ui: &Ui<'_, Board>) -> f32 {
    ui.scroll_position("demo/strip")
        .expect("mounted page")
        .offset
}

fn assert_edit(trace: &[PairAction], dy: f32, cancel: bool, previews: usize) {
    if dy == 70.0 {
        assert_eq!(trace, [PairAction::Activate(7)]);
        return;
    }
    let (end, edits) = trace.split_last().expect("terminal action");
    assert_eq!(edits.len(), previews);
    for edit in edits {
        assert!(matches!(edit, PairAction::Preview(7, _)));
    }
    assert!(matches!(
        (cancel, end),
        (true, PairAction::Cancel(7, _)) | (false, PairAction::Commit(7, _))
    ));
}

const STRIP: &str = r#"Scroll(id:"strip",size:(w:Fill,h:Fill),
    child:Row(size:(w:Fixed(480.0),h:Fill),pad:0.0,gap:0.0,children:[
        Custom(id:"pad",kind:"pair",size:(w:Fixed(140.0),h:Fixed(100.0))),
        Spacer(id:"space",size:Some((w:Fixed(340.0),h:Fill)))]))"#;

fn pages() -> ScrollSnap {
    ScrollSnap::builder()
        .axis(ScrollAxis::Horizontal)
        .snap(SnapMode::Page)
        .keys(vec![1, 2])
        .build()
}

#[kithara::test]
#[case::same(1, "commit")]
#[case::moved(2, "cancel")]
fn release_in_the_selection_frame(#[case] page: u64, #[case] end: &str) {
    let kinds = CustomKinds::default().with("pair", rectangle, map);
    mount_with(skin(), STRIP, pages(), &kinds, |ui| {
        let at = point(ui.rect_of("demo/pad").expect("pad"), 70.0, 50.0);
        send(ui, PointerPhase::Down, at.x, at.y);
        let mut next = pages();
        next.selected = Some(page);
        ui.app().replace.set(Some(next));
        let up = Input::Pointer(mouse(PointerPhase::Up, Some(at)));
        ui.frame_with_input(Duration::ZERO, [up]);
        let trace = ["preview", end].map(|key| write(key, 0.5, 0.5));
        assert_eq!(ui.app().events, trace);
    });
}

#[kithara::test]
fn the_page_moves_only_on_free_swipes() {
    let actions = Rc::new(RefCell::new(Vec::new()));
    let record = Rc::clone(&actions);
    let kinds = CustomKinds::default().with("pair", arc, move |action| {
        record.borrow_mut().push(action);
        UiEvent::Write {
            key: "fixture.pair".into(),
            value: WriteValue::Trigger,
        }
    });
    mount_with(skin(), STRIP, pages(), &kinds, |ui| swipes(ui, &actions));
}

fn swipes(ui: &mut Ui<'_, Board>, actions: &RefCell<Vec<PairAction>>) {
    let bounds = ui.rect_of("demo/pad").expect("visible pad");
    let x = bounds.x + 70.0;
    for (dy, blur) in [(30.0, false), (70.0, false), (30.0, true)] {
        let y = bounds.y + dy;
        send(ui, PointerPhase::Down, x, y);
        if dy == 70.0 {
            assert_eq!(*actions.borrow(), [PairAction::Activate(7)]);
        }
        if dy == 30.0 {
            send(ui, PointerPhase::Move, x, bounds.y + 70.0);
            let preview = PairAction::Preview(7, [0.5, 0.0]);
            assert_eq!(actions.borrow().last(), Some(&preview));
            assert_eq!(offset(ui), 0.0);
        }
        for key in [Key::ArrowRight, Key::PageDown, Key::End] {
            ui.input(super::key_press(key));
            assert_eq!(offset(ui), 0.0);
        }
        send(ui, PointerPhase::Move, -40.0, y);
        assert_eq!(offset(ui), 0.0);
        if blur {
            ui.blur();
            let trace = actions.borrow();
            assert!(matches!(trace.last(), Some(PairAction::Cancel(7, _))));
            assert_eq!(offset(ui), 0.0);
        }
        send(ui, PointerPhase::Up, -40.0, y);
        assert_eq!(offset(ui), 0.0);
        assert_edit(&actions.take(), dy, blur, 3);
    }
    send(ui, PointerPhase::Down, x, bounds.y + 30.0);
    ui.input(super::key_press(Key::Escape));
    assert_edit(&actions.take(), 30.0, true, 1);
    let free = point(bounds, 120.0, 90.0);
    let edit = point(bounds, 70.0, 30.0);
    finger(ui, 1, PointerPhase::Down, edit);
    finger(ui, 2, PointerPhase::Down, free);
    let end = point(bounds, 20.0, 90.0);
    finger(ui, 2, PointerPhase::Move, end);
    advance(ui, Duration::from_millis(500));
    finger(ui, 2, PointerPhase::Up, end);
    assert_eq!(offset(ui), 0.0);
    assert_eq!(*actions.borrow(), [PairAction::Preview(7, [0.5; 2])]);
    finger(ui, 1, PointerPhase::Up, edit);
    assert_edit(&actions.take(), 30.0, false, 1);
    for (dy, cancel) in [(30.0, false), (30.0, true), (70.0, false)] {
        send(ui, PointerPhase::Down, free.x, free.y);
        send(ui, PointerPhase::Move, free.x - 20.0, free.y);
        send(ui, PointerPhase::Up, free.x - 20.0, free.y);
        advance(ui, Duration::ZERO);
        let frozen = offset(ui);
        assert!(frozen > 0.0 && frozen < 50.0);
        let rect = ui.rect_of("demo/pad").expect("coasting pad");
        let at = point(rect, 70.0, dy);
        send(ui, PointerPhase::Down, at.x, at.y);
        let start = ui.app().events.len();
        for _ in 0..2 {
            advance(ui, Duration::from_millis(500));
            assert_eq!(offset(ui), frozen);
            assert_eq!(ui.rect_of("demo/pad"), Some(rect));
        }
        let scrolled = |event: &UiEvent| matches!(event, UiEvent::Scroll { .. });
        assert!(!ui.app().events[start..].iter().any(scrolled));
        if cancel {
            ui.input(super::key_press(Key::Escape));
        }
        send(ui, PointerPhase::Up, at.x, at.y);
        assert_edit(&actions.take(), dy, cancel, 1);
        for _ in 0..2 {
            advance(ui, Duration::from_millis(500));
        }
        assert_eq!(offset(ui), 0.0);
        let rests = ui.app().events[start..]
            .iter()
            .filter_map(|event| match event {
                UiEvent::Scroll {
                    phase: ScrollPhase::Rest { changed },
                    ..
                } => Some(*changed),
                _ => None,
            });
        assert!(rests.eq([false]));
    }
    send(ui, PointerPhase::Down, free.x, free.y);
    send(ui, PointerPhase::Move, free.x - 200.0, free.y);
    assert_eq!(offset(ui), 200.0);
    send(ui, PointerPhase::Up, free.x - 200.0, free.y);
    ui.frame(Duration::from_millis(500));
    ui.render().expect("settled");
    assert_eq!(offset(ui), 240.0);
    assert!(actions.borrow().is_empty());
}
