use std::{cell::RefCell, rc::Rc};

use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Config, Ui},
    builtin,
    draw::Pt,
    ids::SourceUri,
    interact::{Input, Key, Modifiers, PointerId, PointerInput, PointerPhase, ScrollAxis, mouse},
    registry::MapEndpoints,
    render::{
        ReadValue, Reads, ScrollPhase, ScrollSnap, Skin, SnapMode, UiEvent, WriteValue,
        custom::{CustomKinds, Half, PairAction, Size2, Surface, TwoAxis},
    },
    shaping::FontPolicy,
    source::MemResolver,
};

struct Pages {
    snap: ScrollSnap,
    skin: Skin,
    events: RefCell<Vec<UiEvent>>,
}

impl Reads for Pages {
    fn get(&self, _: &str) -> Option<ReadValue<'_>> {
        None
    }

    fn scroll(&self, _: &str) -> Option<&ScrollSnap> {
        Some(&self.snap)
    }
}

impl App for Pages {
    fn document(&self) -> &str {
        "page.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        &self.skin
    }

    fn update(&mut self, event: UiEvent) {
        self.events.get_mut().push(event);
    }
}

fn control() -> TwoAxis {
    let area = Surface::rectangle(Size2::new(140.0, 100.0), [5.0; 4], Size2::new(10.0, 10.0))
        .and_then(|area| {
            area.semicircle(Half::Upper, Pt { x: 70.0, y: 70.0 }, 20.0, 60.0, Some(10.0))
        })
        .expect("upper band");
    TwoAxis::new(7, ["Angle", "Radius"], [0.5, 0.5], 0.25, area).expect("pair")
}

fn send(ui: &mut Ui<'_, Pages>, phase: PointerPhase, x: f32, y: f32) {
    ui.input(Input::Pointer(mouse(phase, Some(Pt { x, y }))));
}

fn finger(ui: &mut Ui<'_, Pages>, id: u64, phase: PointerPhase, at: Pt) {
    ui.input(Input::Pointer(PointerInput::new(
        PointerId::finger(id),
        None,
        phase,
        Some(at),
        1,
    )));
}

fn advance(ui: &mut Ui<'_, Pages>, elapsed: Duration) {
    ui.frame(elapsed);
    ui.render().expect("layout");
    ui.complete_frame();
}

fn offset(ui: &Ui<'_, Pages>) -> f32 {
    ui.scroll_position("demo/strip")
        .expect("mounted page")
        .offset
}

#[kithara::test]
fn the_page_moves_only_on_free_swipes() {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "page.klayout.ron",
        r#"(schema:"kithara.layout",version:1,id:"page",resize_edges:false,
        root:Module(instance:"demo",source:"page.kmodule.ron",size:(w:Fill,h:Fill)))"#,
    );
    resolver.insert("page.kmodule.ron",r#"(schema:"kithara.module",version:1,id:"page",chrome:Plain,
        root:Scroll(id:"strip",size:(w:Fill,h:Fill),child:Row(size:(w:Fixed(480.0),h:Fill),pad:0.0,gap:0.0,children:[
        Custom(id:"pad",kind:"pair",size:(w:Fixed(140.0),h:Fixed(100.0))),
        Spacer(id:"space",size:Some((w:Fixed(340.0),h:Fill)))])))"#);
    let actions = Rc::new(RefCell::new(Vec::new()));
    let record = Rc::clone(&actions);
    let kinds = CustomKinds::default().with("pair", control, move |action| {
        record.borrow_mut().push(action);
        UiEvent::Write {
            key: "fixture.pair".into(),
            value: WriteValue::Trigger,
        }
    });
    let endpoints = MapEndpoints::default();
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(&resolver)
        .kinds(&kinds)
        .text(builtin::text_doc())
        .build();
    let skin = Skin::resolve_with_font_policy(
        builtin::skin_doc().clone(),
        builtin::text_doc(),
        &SourceUri("fixture:pair".to_owned()),
        &builtin::resolver(),
        FontPolicy::Embedded,
    )
    .expect("skin");
    let pages = Pages {
        snap: ScrollSnap::builder()
            .axis(ScrollAxis::Horizontal)
            .snap(SnapMode::Page)
            .keys(vec![1, 2])
            .build(),
        skin,
        events: RefCell::default(),
    };
    let mut ui = Ui::new(pages, config, (240, 160), 1.0).expect("pager");
    ui.frame(Duration::ZERO);
    ui.render().expect("layout");
    ui.complete_frame();
    let bounds = ui.rect_of("demo/pad").expect("visible pad");
    let x = bounds.x + 70.0;
    for (dy, blur) in [(30.0, false), (70.0, false), (30.0, true)] {
        let y = bounds.y + dy;
        send(&mut ui, PointerPhase::Down, x, y);
        if dy == 70.0 {
            assert_eq!(*actions.borrow(), [PairAction::Activate(7)]);
        }
        if dy == 30.0 {
            send(&mut ui, PointerPhase::Move, x, bounds.y + 70.0);
            assert_eq!(
                actions.borrow().last(),
                Some(&PairAction::Preview(7, [0.5, 0.0]))
            );
            assert_eq!(offset(&ui), 0.0);
        }
        for key in [Key::ArrowRight, Key::PageDown, Key::End] {
            ui.input(Input::KeyPressed {
                key,
                modifiers: Modifiers::default(),
                text: None,
            });
            assert_eq!(offset(&ui), 0.0);
        }
        send(&mut ui, PointerPhase::Move, -40.0, y);
        assert_eq!(offset(&ui), 0.0);
        if blur {
            ui.blur();
            assert!(matches!(
                actions.borrow().last(),
                Some(PairAction::Cancel(7, _))
            ));
            assert_eq!(offset(&ui), 0.0);
        }
        send(&mut ui, PointerPhase::Up, -40.0, y);
        assert_eq!(offset(&ui), 0.0);
        let trace = actions.take();
        if dy == 70.0 {
            assert_eq!(trace, [PairAction::Activate(7)]);
        } else {
            assert!(
                matches!(
                    trace.as_slice(),
                    [
                        PairAction::Preview(7, _),
                        PairAction::Preview(7, _),
                        PairAction::Preview(7, _),
                        _
                    ]
                ),
                "{trace:?}"
            );
            assert!(matches!(
                (blur, trace.last()),
                (true, Some(PairAction::Cancel(7, _))) | (false, Some(PairAction::Commit(7, _)))
            ));
        }
    }
    send(&mut ui, PointerPhase::Down, x, bounds.y + 30.0);
    ui.input(Input::KeyPressed {
        key: Key::Escape,
        modifiers: Modifiers::default(),
        text: None,
    });
    assert!(matches!(
        actions.take().as_slice(),
        [PairAction::Preview(7, _), PairAction::Cancel(7, _)]
    ));
    let free = Pt {
        x: bounds.x + 120.0,
        y: bounds.y + 90.0,
    };
    let edit = Pt {
        x,
        y: bounds.y + 30.0,
    };
    finger(&mut ui, 1, PointerPhase::Down, edit);
    finger(&mut ui, 2, PointerPhase::Down, free);
    finger(
        &mut ui,
        2,
        PointerPhase::Move,
        Pt {
            x: free.x - 100.0,
            ..free
        },
    );
    advance(&mut ui, Duration::from_millis(500));
    finger(
        &mut ui,
        2,
        PointerPhase::Up,
        Pt {
            x: free.x - 100.0,
            ..free
        },
    );
    assert_eq!(offset(&ui), 0.0);
    assert!(matches!(
        actions.borrow().as_slice(),
        [PairAction::Preview(7, _)]
    ));
    finger(&mut ui, 1, PointerPhase::Up, edit);
    assert!(matches!(
        actions.take().as_slice(),
        [PairAction::Preview(7, _), PairAction::Commit(7, _)]
    ));
    for (dy, cancel) in [(30.0, false), (30.0, true), (70.0, false)] {
        send(&mut ui, PointerPhase::Down, free.x, free.y);
        send(&mut ui, PointerPhase::Move, free.x - 20.0, free.y);
        send(&mut ui, PointerPhase::Up, free.x - 20.0, free.y);
        advance(&mut ui, Duration::ZERO);
        let frozen = offset(&ui);
        assert!(frozen > 0.0 && frozen < 50.0);
        let rect = ui.rect_of("demo/pad").expect("coasting pad");
        let at = Pt {
            x: rect.x + 70.0,
            y: rect.y + dy,
        };
        send(&mut ui, PointerPhase::Down, at.x, at.y);
        ui.app().events.borrow_mut().clear();
        for _ in 0..2 {
            advance(&mut ui, Duration::from_millis(500));
            assert_eq!(offset(&ui), frozen);
            assert_eq!(ui.rect_of("demo/pad"), Some(rect));
        }
        assert!(
            ui.app()
                .events
                .borrow()
                .iter()
                .all(|event| !matches!(event, UiEvent::Scroll { .. }))
        );
        if cancel {
            ui.input(Input::KeyPressed {
                key: Key::Escape,
                modifiers: Modifiers::default(),
                text: None,
            });
        }
        send(&mut ui, PointerPhase::Up, at.x, at.y);
        let trace = actions.take();
        if dy == 70.0 {
            assert_eq!(trace, [PairAction::Activate(7)]);
        } else {
            assert!(matches!(trace.as_slice(), [PairAction::Preview(7, _), _]));
            assert!(matches!(
                (cancel, trace.last()),
                (true, Some(PairAction::Cancel(7, _))) | (false, Some(PairAction::Commit(7, _)))
            ));
        }
        for _ in 0..2 {
            advance(&mut ui, Duration::from_millis(500));
        }
        assert_eq!(offset(&ui), 0.0);
        let events = ui.app().events.borrow();
        let rests = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    UiEvent::Scroll {
                        phase: ScrollPhase::Rest { .. },
                        ..
                    }
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(rests.len(), 1);
        assert!(matches!(
            rests[0],
            UiEvent::Scroll {
                phase: ScrollPhase::Rest { changed: false },
                ..
            }
        ));
    }
    send(&mut ui, PointerPhase::Down, free.x, free.y);
    send(&mut ui, PointerPhase::Move, free.x - 200.0, free.y);
    assert_eq!(offset(&ui), 200.0);
    send(&mut ui, PointerPhase::Up, free.x - 200.0, free.y);
    ui.frame(Duration::from_millis(500));
    ui.render().expect("settled");
    assert_eq!(offset(&ui), 240.0);
    assert!(actions.borrow().is_empty());
}
