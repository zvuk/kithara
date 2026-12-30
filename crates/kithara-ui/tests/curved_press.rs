#![cfg(feature = "iced")]
#[path = "fixtures/press.rs"]
mod fixture;

use fixture::{Fixture, Panel};
use iced::{
    Event, Point, Size,
    advanced::{clipboard, mouse::Cursor},
    mouse::{Button, Event as Mouse},
    time::Instant,
    window,
};
use iced_renderer::fallback::Renderer as Fallback;
use iced_runtime::{UserInterface, user_interface::Cache};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    error::UiDocError,
    interact::{CurveError, MOUSE, PressError, PressKind},
    module::ModuleDoc,
    render::{Clock, Ctx, UiEvent, WriteValue, fonts, tree},
    view::ViewState,
};
#[cfg(feature = "masonry")]
use kithara_ui::{
    draw::Pt,
    interact::{Input, PointerPhase, mouse},
};

#[kithara::test]
#[case::legacy("")]
#[case::timed(r#"interactions: {"pad": Press(hold_ms: Some(500), tolerance: 4.0)},"#)]
fn module_round_trip_preserves_press_recognition(#[case] declaration: &str) {
    let source = format!(
        r#"(schema: "kithara.module", version: 1, id: "panel", {declaration}
        root: Pressable(id: "pad", press: Command(id: "play"), child: Spacer(id: "face")))"#
    );
    let doc: ModuleDoc =
        ron::from_str(&source).unwrap_or_else(|e| panic!("valid press document: {e:?}"));
    let encoded = ron::to_string(&doc).unwrap_or_else(|e| panic!("serialize module: {e:?}"));
    assert_eq!(encoded.contains("interactions"), !declaration.is_empty());
    assert_eq!(ron::from_str::<ModuleDoc>(&encoded), Ok(doc));
}

#[kithara::test]
fn invalid_declarations_fail_before_mount() {
    assert!(matches!(
        Fixture::curve(false, 0.).compile(),
        Err(UiDocError::Curve {
            source: CurveError::Radius,
            ..
        })
    ));
    assert!(matches!(
        Fixture::pad(false, "hold_ms:0").compile(),
        Err(UiDocError::Press {
            source: PressError::Hold,
            ..
        })
    ));
    for key in ["pad", "missing"] {
        let doc = Fixture::new(
            r#"Spacer(id:"pad")"#,
            &format!(r#""{key}":Press(tolerance:0.)"#),
        );
        assert!(matches!(
            doc.compile(),
            Err(UiDocError::InteractionTarget { .. })
        ));
    }
}

fn immediate(fixture: &Fixture, events: &[Mouse], at: Point) -> Vec<UiEvent> {
    let ui = fixture
        .compile()
        .unwrap_or_else(|e| panic!("compile document: {e:?}"));
    let mut panel = Panel::default();
    let mut view = ViewState::default();
    let mut renderer = Fallback::Secondary(iced_tiny_skia::Renderer::new(
        fonts::SANS,
        iced::Pixels(14.),
    ));
    let mut cache = Cache::default();
    let start = Instant::now() + Duration::from_secs(60);
    for event in std::iter::once(Event::Window(window::Event::RedrawRequested(start)))
        .chain(events.iter().copied().map(Event::Mouse))
    {
        let ctx = Ctx::new(
            &ui,
            &panel,
            &view,
            builtin::skin_doc(),
            Clock::new(1, Duration::from_millis(10)),
        );
        let element = tree::render(&ui.root, ctx, builtin::skin());
        let mut interface =
            UserInterface::build(element, Size::new(120., 120.), cache, &mut renderer);
        let mut published = Vec::new();
        let _ = interface.update(
            &[event],
            Cursor::Available(at),
            &mut renderer,
            &mut clipboard::Null,
            &mut published,
        );
        cache = interface.into_cache();
        for item in published {
            if let Some(event) = ui.views().settle(item, &panel, &mut view) {
                panel.receive(event);
            }
        }
    }
    panel.events
}

fn click(doc: &Fixture, at: Point) -> Vec<UiEvent> {
    immediate(
        doc,
        &[
            Mouse::ButtonPressed(Button::Left),
            Mouse::ButtonReleased(Button::Left),
        ],
        at,
    )
}

#[kithara::test]
#[case::plain(false)]
#[case::art(true)]
fn a_release_delivers_one_command_after_the_lifecycle(#[case] art: bool) {
    let doc = Fixture::pad(art, "");
    let events = click(&doc, Point::new(40., 40.));
    assert_eq!(events.len(), 4, "{events:?}");
    for (event, kind) in events
        .iter()
        .zip([PressKind::Down, PressKind::Up, PressKind::Activate])
    {
        assert!(
            matches!(event,UiEvent::Press{key,event} if key=="demo/pad" && event.contact==MOUSE && event.kind==kind && event.at==Duration::from_millis(10))
        );
    }
    assert!(matches!(&events[3],UiEvent::Write{key,value:WriteValue::Trigger} if key=="fire"));
    #[cfg(feature = "masonry")]
    {
        let mut ui = doc.mount(1);
        ui.frame(Duration::from_millis(10));
        for phase in [PointerPhase::Down, PointerPhase::Up] {
            ui.input(Input::Pointer(mouse(phase, Some(Pt { x: 40., y: 40. }))));
        }
        assert_eq!(ui.app().events, events);
    }
}

#[kithara::test]
#[case::vertical(false, 0.5)]
#[case::angular(true, 0.)]
fn only_the_ring_admits_a_scalar_edit(#[case] angular: bool, #[case] expected: f64) {
    let doc = Fixture::curve(angular, 40.);
    assert!(click(&doc, Point::new(60., 60.)).is_empty());
    assert_eq!(
        click(&doc, Point::new(100., 60.)),
        [UiEvent::Write {
            key: "level".to_owned(),
            value: WriteValue::Scalar(expected)
        }]
    );
}
