use kithara_platform::time::Duration;
use kithara_test_utils::kithara;

use super::{App, Config, Reads, Skin, Ui, UiEvent};
use crate::{
    builtin,
    draw::Pt,
    interact::{Input, PointerId, PointerInput, PointerPhase, ScrollAxis, mouse},
    registry::MapEndpoints,
    render::{ReadValue, ScrollPhase, ScrollSnap, SnapMode},
    source::MemResolver,
};

struct Column {
    snap: ScrollSnap,
    phases: Vec<ScrollPhase>,
}

impl Reads for Column {
    fn get(&self, _: &str) -> Option<ReadValue<'_>> {
        None
    }

    fn scroll(&self, _: &str) -> Option<&ScrollSnap> {
        Some(&self.snap)
    }
}

impl App for Column {
    fn document(&self) -> &str {
        "layout.ron"
    }

    fn reads<R>(&self, f: impl FnOnce(&dyn Reads) -> R) -> R {
        f(self)
    }

    fn skin(&self) -> &Skin {
        builtin::skin()
    }

    fn update(&mut self, event: UiEvent) {
        if let UiEvent::Scroll { phase, .. } = event {
            self.phases.push(phase);
        }
    }
}

#[kithara::test]
#[case::coasting(0)]
#[case::before_release(250)]
fn native_input_preserves_coast_time(#[case] delay: u64) {
    let ms = Duration::from_millis;
    let mut resolver = MemResolver::default();
    resolver.insert("layout.ron",r#"(schema:"kithara.layout",version:1,id:"page",resize_edges:false,root:Module(instance:"demo",source:"module.ron",size:(w:Fill,h:Fill)))"#);
    resolver.insert("module.ron",r#"(schema:"kithara.module",version:1,id:"page",chrome:Plain,root:Scroll(id:"strip",size:(w:Fill,h:Fill),child:Spacer(id:"rows",size:Some((w:Fill,h:Fixed(240.))))))"#);
    let endpoints = MapEndpoints::default();
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(&resolver)
        .text(builtin::text_doc())
        .build();
    let snap = ScrollSnap::builder()
        .axis(ScrollAxis::Vertical)
        .snap(SnapMode::Item {
            extent: 40.,
            band: 0.5,
        })
        .keys(vec![0, 1, 2, 3, 4, 5])
        .max_coast(ms(240))
        .build();
    let mut ui = Ui::new(
        Column {
            snap,
            phases: Vec::new(),
        },
        config,
        (240, 160),
        1.,
    )
    .unwrap_or_else(|e| panic!("mount: {e:?}"));
    ui.frame(Duration::ZERO);
    ui.render()
        .unwrap_or_else(|e| panic!("initial frame: {e:?}"));
    ui.complete_frame();
    let end = if delay == 0 { 40. } else { 80. };
    for (phase, y) in [
        (PointerPhase::Down, 140.),
        (PointerPhase::Move, end),
        (PointerPhase::Up, end),
    ] {
        if phase == PointerPhase::Move {
            ui.frame(ms(200));
        } else if phase == PointerPhase::Up {
            ui.advance_input(ms(delay));
        }
        ui.input(Input::Pointer(PointerInput::new(
            PointerId::finger(1),
            None,
            phase,
            Some(Pt { y, x: 90. }),
            1,
        )));
    }
    assert!(matches!(
        ui.app().phases.last(),
        Some(ScrollPhase::Release { .. })
    ));
    if delay > 0 {
        ui.frame(ms(1));
        assert!(matches!(ui.app().phases.last(), Some(ScrollPhase::Motion)));
        assert_eq!(ui.clock().elapsed, ms(201 + delay));
        return;
    }
    for step in 1..=16 {
        ui.advance_input(ms(15));
        ui.input(Input::Pointer(mouse(
            PointerPhase::Move,
            Some(Pt { x: 90., y: 40. }),
        )));
        ui.frame(ms(1));
        assert_eq!(ui.clock().elapsed, ms(200 + step * 16));
    }
    assert!(
        matches!(ui.app().phases.last(), Some(ScrollPhase::Rest { .. })),
        "{:?}",
        ui.app().phases
    );
}
