#[path = "../../../../kithara-ui/tests/support/column.rs"]
mod column;

use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    self as ui,
    app::{App, Config, Ui},
    builtin,
    draw::Pt,
    interact::{Input, PointerId, PointerInput, PointerPhase},
    render::{Reads, ScrollPhase, ScrollPosition, Skin, UiEvent},
};

use crate::{DemoReads, Shot, custom, demo, host, resolver, sections};

struct Sample {
    reads: DemoReads,
    skin: &'static Skin,
    events: Vec<UiEvent>,
}

impl App for Sample {
    fn document(&self) -> &'static str {
        sections::entry()
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(&self.reads)
    }

    fn skin(&self) -> &Skin {
        self.skin
    }

    fn update(&mut self, event: UiEvent) {
        self.events.push(event);
    }
}

#[kithara::test(timeout(Long))]
fn the_gallery_preserves_the_external_column_bounds_and_actions_in_two_skins() {
    let endpoints = demo::registry();
    let resolver = resolver();
    let kinds = custom::kinds();
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(&resolver)
        .text(builtin::text_doc())
        .kinds(&kinds)
        .settings(custom::config())
        .build();
    let skins = demo::reads::skins();
    assert_ne!(skins[0].id(), skins[1].id());
    for skin in &skins[..2] {
        let sample = Sample {
            skin,
            reads: DemoReads::default(),
            events: Vec::new(),
        };
        let mut ui = Ui::new(sample, config, (1300, 720), 1.0).expect("mount the gallery");
        host::stand(
            &mut ui,
            Shot {
                tab: "fill",
                module: None,
            },
        )
        .expect("open Fill");
        ui.render().expect("draw the first aligned item");
        let gallery = measure(&mut ui, "fill/snap", |app| &app.events);
        column::mount(
            skin,
            r#"Scroll(id: "snap", size: (w: Fill, h: Fill),
            child: Spacer(id: "rows", size: Some((w: Fill, h: Fixed(240.0)))))"#,
            column::column(),
            |external| {
                let reference = measure(external, "demo/snap", |app| &app.events);
                assert_eq!(gallery, reference);
            },
        );
        let bounds = ui.rect_of("fill/snap").expect("visible column");
        let selected = ui.rect_of("fill/fifth").expect("fifth row");
        assert_eq!(selected.y + selected.h * 0.5, bounds.y + bounds.h * 0.5);
    }
}

#[derive(Debug, PartialEq)]
struct Measurement {
    size: (f32, f32),
    trace: Vec<(ScrollPhase, ScrollPosition)>,
}

fn measure<A: App>(
    ui: &mut Ui<'_, A>,
    path: &str,
    events: impl Fn(&A) -> &[UiEvent],
) -> Measurement {
    let bounds = ui.rect_of(path).expect("visible column");

    let finger = |phase, y| {
        Input::Pointer(PointerInput::new(
            PointerId::finger(4),
            None,
            phase,
            Some(Pt {
                x: bounds.x + bounds.w * 0.5,
                y: bounds.y + y,
            }),
            1,
        ))
    };
    ui.input(finger(PointerPhase::Down, 140.0));
    ui.frame(Duration::from_millis(200));
    ui.input(finger(PointerPhase::Move, 40.0));
    ui.input(finger(PointerPhase::Up, 40.0));
    ui.frame(Duration::from_millis(240));
    ui.render().expect("draw the settled item");
    let trace: Vec<_> = events(ui.app())
        .iter()
        .filter_map(|event| match event {
            UiEvent::Scroll {
                path: source,
                phase,
                position,
            } if source == path => Some((*phase, *position)),
            _ => None,
        })
        .collect();
    assert_eq!(trace.len(), 3);
    Measurement {
        size: (bounds.w, bounds.h),
        trace,
    }
}
