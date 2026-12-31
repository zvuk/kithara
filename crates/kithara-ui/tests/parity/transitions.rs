use iced::{
    Color, Event, Point, Size, Theme,
    advanced::{clipboard, mouse::Cursor},
    mouse,
    theme::Palette,
};
use iced_runtime::{UserInterface, user_interface::Cache};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::App,
    builtin,
    capture::{Geometry, Offscreen, Photographer},
    compile::compile,
    draw::Pt,
    interact::{Input, PointerPhase, mouse as pointer_mouse},
    registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
    render::{
        Ctx, Published,
        presentation::{AdmissionError, Presentation, TransitionError},
        tree,
    },
    source::UiConfig,
    view,
};
use vello::peniko::Color as Clear;

use crate::shared::renderer;

#[path = "../support/transition.rs"]
mod fixture;

fn left(pixels: &[u8], scale: usize) -> usize {
    pixels
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .filter(|(_, p)| p[3] > 45)
        .map(|(i, _)| i % (128 * scale) / scale)
        .min()
        .expect("visible glyph")
}

#[kithara::test(timeout(Long))]
fn shared_glyphs_follow_the_same_clock_on_both_hosts() {
    let resolver = fixture::documents();
    let endpoints = MapEndpoints::default();
    let mut ui = fixture::mount(&resolver, &endpoints);
    ui.render().expect("initial layout");
    ui.complete_frame();
    ui.frame(Duration::ZERO);
    let mut presentation = Presentation::new();
    let mut camera = Photographer::new().unwrap();
    let mut raster = Offscreen::new(128, 64).unwrap();
    let theme = Theme::custom(
        "Clear",
        Palette {
            background: Color::TRANSPARENT,
            ..Theme::Dark.palette()
        },
    );
    let mut start = None;
    for (page, elapsed, offset) in [
        (0, 0, 0),
        (1, 0, 0),
        (1, 100, 10),
        (1, 100, 20),
        (1, 100, 30),
        (1, 100, 40),
    ] {
        let scale = if offset >= 20 { 2_u16 } else { 1 };
        let (width, height) = (128 * u32::from(scale), 64 * u32::from(scale));
        if offset == 20 {
            ui.try_resize((width, height), scale.into()).unwrap();
            raster = Offscreen::new(width, height).unwrap();
        }
        ui.app().selected.set(page);
        if page != 0 {
            ui.frame(Duration::from_millis(elapsed));
        }
        assert!(ui.take_transition_error().is_none());
        let frame = ui.render().unwrap();
        let mut pixels = Vec::new();
        raster
            .rasterise(&frame, scale.into(), Clear::TRANSPARENT, &mut pixels)
            .unwrap();
        let app = ui.app();
        let skin = app.skin();
        let doc = compile(
            app.document(),
            &resolver,
            &endpoints,
            skin.document(),
            builtin::text_doc(),
            &UiConfig::default(),
            &view::EMPTY,
        )
        .unwrap();
        let ctx = Ctx::new(&doc, app, &view::EMPTY, skin.document(), ui.clock());
        let element =
            tree::try_present(&doc.root, ctx, skin, &presentation, app.transition()).unwrap();
        let photo = camera
            .shoot(
                element,
                &theme,
                Geometry {
                    width,
                    height,
                    scale: scale.into(),
                },
            )
            .unwrap();
        let current = [left(&pixels, scale.into()), left(&photo, scale.into())];
        let initial = start.get_or_insert(current);
        for (x, base) in current.into_iter().zip(*initial) {
            assert!(x.abs_diff(base + offset) <= 1);
        }
        for rgba in [&pixels, &photo] {
            assert!(rgba.as_chunks::<4>().0.iter().all(|p| p[3] <= 128));
        }
        assert_eq!(
            presentation.try_complete_frame().unwrap(),
            ui.complete_frame(),
            "page={page}, offset={offset}"
        );
    }
}

#[kithara::test(timeout(Long))]
fn a_moving_button_only_activates_at_its_displayed_position() {
    let mut resolver = fixture::documents();
    for (page, x) in [("first", 0), ("second", 40)] {
        let other = if page == "first" {
            r#",Object(id:"other",layer:Some("next"),transform:(position:(80.0,0.0)),
        child:Button(id:"next",label:"Next",write:Command(id:"fixture.next"),size:(w:Fixed(32.0),h:Fixed(48.0))))"#
        } else {
            ""
        };
        resolver.insert(&format!("{page}.module.ron"),&format!(r#"(schema:"kithara.module",version:1,id:"buttons",chrome:Plain,
            root:Stage(id:"deck",size:Some((w:Fill,h:Fill)),children:[
            Object(id:"card",layer:Some("art"),transform:(position:({x}.0,0.0)),
            child:Button(id:"fire",label:"Go",write:Command(id:"fixture.fire"),size:(w:Fixed(64.0),h:Fixed(48.0)))){other}]))"#));
    }
    let mut endpoints = MapEndpoints::default();
    endpoints.insert(
        EndpointCategory::Command,
        "fixture.next",
        EndpointDesc::new(ValueKind::Trigger),
    );
    endpoints.insert(
        EndpointCategory::Command,
        "fixture.fire",
        EndpointDesc::new(ValueKind::Trigger),
    );
    let mut ui = fixture::mount(&resolver, &endpoints);
    let mut presentation = Presentation::new();
    let mut camera = Photographer::new().unwrap();
    let mut renderer = renderer();
    let mut cache = Cache::default();
    for (page, elapsed) in [(0, 0), (1, 0), (1, 200)] {
        ui.app().selected.set(page);
        ui.frame(Duration::from_millis(elapsed));
        ui.render().unwrap();
        ui.complete_frame();
        let app = ui.app();
        let skin = app.skin();
        let doc = compile(
            app.document(),
            &resolver,
            &endpoints,
            skin.document(),
            builtin::text_doc(),
            &UiConfig::default(),
            &view::EMPTY,
        )
        .unwrap();
        let ctx = Ctx::new(&doc, app, &view::EMPTY, skin.document(), ui.clock());
        let build = || {
            tree::try_present(&doc.root, ctx, skin, &presentation, app.transition())
                .expect("valid stage")
        };
        camera
            .shoot(
                build(),
                &Theme::Dark,
                Geometry {
                    width: 128,
                    height: 64,
                    scale: 1.,
                },
            )
            .unwrap();
        presentation.try_complete_frame().unwrap();
        let element =
            tree::try_present(&doc.root, ctx, skin, &presentation, app.transition()).unwrap();
        let mut interface =
            UserInterface::build(element, Size::new(128., 64.), cache, &mut renderer);
        let mut published = Vec::new();
        if page == 0 || elapsed == 200 {
            let clicks = if page == 0 {
                [(6., 1), (86., 2)]
            } else {
                [(6., 0), (76., 1)]
            };
            for (x, count) in clicks {
                let position = Point::new(x, 24.);
                let events = [
                    mouse::Event::CursorMoved { position },
                    mouse::Event::ButtonPressed(mouse::Button::Left),
                    mouse::Event::ButtonReleased(mouse::Button::Left),
                ]
                .map(Event::Mouse);
                let _ = interface.update(
                    &events,
                    Cursor::Available(position),
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut published,
                );
                assert_eq!(published.len(), count, "Iced at {x}");
                if page == 0 {
                    let expected = if count == 1 { "demo/fire" } else { "demo/next" };
                    assert!(
                        matches!(published.last(),Some(Published::Gesture{path,..}) if path==expected)
                    );
                }
            }
        }
        cache = interface.into_cache();
        if page == 0 {
            for (x, key) in [(6., "fixture.fire"), (86., "fixture.next")] {
                for phase in [PointerPhase::Move, PointerPhase::Down, PointerPhase::Up] {
                    ui.input(Input::Pointer(pointer_mouse(phase, Some(Pt { x, y: 24. }))));
                }
                assert_eq!(ui.app().last.as_deref(), Some(key));
            }
        }
    }
    for (x, count) in [(6., 2), (76., 3)] {
        for phase in [PointerPhase::Move, PointerPhase::Down, PointerPhase::Up] {
            ui.input(Input::Pointer(pointer_mouse(phase, Some(Pt { x, y: 24. }))));
        }
        assert_eq!(ui.app().actions, count, "Masonry at {x}");
    }
}

#[kithara::test]
fn an_identity_layer_cannot_bypass_composition_with_native_search() {
    let mut resolver = fixture::documents();
    resolver.insert(
        "bad.module.ron",
        r#"(schema:"kithara.module",version:1,id:"search",chrome:Plain,
    root:Stage(id:"deck",size:Some((w:Fill,h:Fill)),children:[
    Object(id:"card",layer:Some("art"),layer_opacity:Some(0.0),
    child:Search(id:"query",read:Model(id:"fixture.query"),write:Command(id:"fixture.query")))]))"#,
    );
    let mut endpoints = MapEndpoints::default();
    for kind in [EndpointCategory::Command, EndpointCategory::Model] {
        endpoints.insert(kind, "fixture.query", EndpointDesc::new(ValueKind::Text));
    }
    let ui = fixture::mount(&resolver, &endpoints);
    let skin = ui.app().skin();
    let doc = compile(
        "bad.ron",
        &resolver,
        &endpoints,
        skin.document(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
    .unwrap();
    let ctx = Ctx::new(&doc, ui.app(), &view::EMPTY, skin.document(), ui.clock());
    assert!(matches!(
        tree::try_render(&doc.root, ctx, skin),
        Err(AdmissionError::Plan(TransitionError::Unsupported {
            operation: "layer content",
            ..
        }))
    ));
}
