use iced::{Color, Theme};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::App,
    builtin,
    capture::{Geometry, Offscreen, Photographer},
    compile::{CompiledUi, compile},
    draw::Pt,
    interact::{Input, PointerPhase, mouse as pointer_mouse},
    registry::MapEndpoints,
    render::{
        Ctx,
        presentation::{AdmissionError, InputPolicy, LayerKey, Presentation, TransitionError},
        tree,
    },
    source::{MemResolver, UiConfig},
    view,
};
use vello::peniko::Color as Clear;

use crate::immediate::Immediate;

#[path = "../support/transition.rs"]
mod fixture;

fn document(name: &str, resolver: &MemResolver, endpoints: &MapEndpoints) -> CompiledUi {
    let (skin, text) = (builtin::skin().document(), builtin::text_doc());
    let config = UiConfig::default();
    compile(name, resolver, endpoints, skin, text, &config, &view::EMPTY)
        .expect("compile card stage")
}

fn geometry(scale: u16) -> Geometry {
    Geometry {
        width: 128 * u32::from(scale),
        height: 64 * u32::from(scale),
        scale: scale.into(),
    }
}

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
    let (resolver, endpoints) = fixture::documents(false);
    let mut ui = fixture::mount(&resolver, &endpoints);
    let docs = ["first.ron", "second.ron"].map(|name| document(name, &resolver, &endpoints));
    let presentation = Presentation::new();
    let mut camera = Photographer::new().unwrap();
    let mut raster = Offscreen::new(128, 64).unwrap();
    let mut palette = Theme::Dark.palette();
    palette.background = Color::TRANSPARENT;
    let theme = Theme::custom("Clear", palette);
    let mut start = None;
    for (i, step) in [0, 8000, 100, 100, 100, 1000].into_iter().enumerate() {
        let page = usize::from(i != 0);
        let offset = i.saturating_sub(1) * 10;
        let scale = if offset >= 20 { 2_u16 } else { 1 };
        let Geometry { width, height, .. } = geometry(scale);
        if offset == 20 {
            ui.try_resize((width, height), scale.into()).unwrap();
            raster = Offscreen::new(width, height).unwrap();
        }
        ui.app().selected.set(page);
        ui.frame(Duration::from_millis(step));
        assert!(page == 0 || ui.needs_frame());
        assert!(ui.take_transition_error().is_none());
        let frame = ui.render().unwrap();
        assert!(offset < 40 || ui.needs_frame());
        let mut pixels = Vec::new();
        raster
            .rasterise(&frame, scale.into(), Clear::TRANSPARENT, &mut pixels)
            .unwrap();
        let app = ui.app();
        let skin = app.skin();
        let doc = &docs[page];
        let ctx = Ctx::new(doc, app, &view::EMPTY, skin.document(), ui.clock());
        let element =
            tree::try_present(&doc.root, ctx, skin, &presentation, app.transition()).unwrap();
        let photo = camera.shoot(element, &theme, geometry(scale)).unwrap();
        let current = [left(&pixels, scale.into()), left(&photo, scale.into())];
        let initial = start.get_or_insert(current);
        for (x, base) in current.into_iter().zip(*initial) {
            assert!(x.abs_diff(base + offset) <= 1);
        }
        for rgba in [&pixels, &photo] {
            assert!(rgba.as_chunks::<4>().0.iter().all(|p| p[3] <= 128));
        }
        let pending = presentation.try_complete_frame().unwrap();
        assert_eq!(pending, ui.complete_frame());
        assert_eq!(pending, page == 1 && offset < 40);
    }
    for _ in 0..2 {
        ui.frame(Duration::ZERO);
        assert!(!ui.needs_frame());
        assert_eq!(ui.next_transition_deadline(), None);
    }
}

#[kithara::test(timeout(Long))]
fn a_moving_button_only_activates_at_its_displayed_position() {
    let (resolver, endpoints) = fixture::documents(true);
    let mut ui = fixture::mount(&resolver, &endpoints);
    let docs = ["first.ron", "second.ron"].map(|name| document(name, &resolver, &endpoints));
    let mut camera = Photographer::new().unwrap();
    let mut iced = Immediate::mount(fixture::pages(), &docs[0], builtin::skin(), (128, 64));
    for (page, elapsed) in [(0, 0), (1, 0), (1, 200)] {
        ui.app().selected.set(page);
        ui.frame(Duration::from_millis(elapsed));
        ui.render().unwrap();
        ui.complete_frame();
        iced.app().selected.set(page);
        iced.show(&docs[page]).unwrap();
        iced.clock = ui.clock();
        let element = iced.element();
        camera.shoot(element, &Theme::Dark, geometry(1)).unwrap();
        iced.presentation.try_complete_frame().unwrap();
        let clicks: &[(f32, usize)] = match (page, elapsed) {
            (0, _) => &[(6., 1), (86., 2)],
            (_, 200) => &[(6., 0), (76., 1)],
            _ => &[],
        };
        let before = ui.app().actions;
        for &(x, count) in clicks {
            let at = Pt { x, y: 24. };
            iced.click_at(at);
            for phase in [PointerPhase::Move, PointerPhase::Down, PointerPhase::Up] {
                ui.input(Input::Pointer(pointer_mouse(phase, Some(at))));
            }
            for app in [ui.app(), iced.app()] {
                assert_eq!(app.actions, before + count, "page {page} at {x}");
                if page == 0 {
                    let keys = ["fixture.fire", "fixture.next"];
                    assert_eq!(app.last.as_deref(), Some(keys[count - 1]));
                }
            }
        }
    }
}

#[kithara::test(timeout(Long))]
fn navigation_and_a_rejected_rebuild_release_the_lead() {
    let (resolver, endpoints) = fixture::documents(true);
    let [a, b] = ["first.ron", "second.ron"].map(|name| document(name, &resolver, &endpoints));
    let mut app = fixture::pages();
    let mut next = app.rule.tracks[0].clone();
    next.key = LayerKey::try_new("next").unwrap();
    next.input = InputPolicy::Navigation;
    app.rule.tracks.push(next);
    let mut iced = Immediate::mount(app, &a, builtin::skin(), (128, 64));
    let mut camera = Photographer::new().unwrap();
    for page in [0, 1] {
        iced.app().selected.set(page);
        let element = iced.element();
        camera.shoot(element, &Theme::Dark, geometry(1)).unwrap();
        iced.presentation.try_complete_frame().unwrap();
    }
    let at = |x| Pt { x, y: 24. };
    for (id, x) in [(4, 124.), (5, 6.), (6, 86.)] {
        iced.finger_at(id, PointerPhase::Down, at(x));
    }
    assert_eq!(iced.app().actions, 0);
    iced.finger_at(4, PointerPhase::Up, at(124.));
    iced.finger_at(1, PointerPhase::Down, at(6.));
    iced.finger_at(1, PointerPhase::Move, at(156.));
    iced.finger_at(2, PointerPhase::Down, at(86.));
    iced.finger_at(1, PointerPhase::Up, at(6.));
    assert_eq!(iced.app().last.as_deref(), Some("fixture.next"));
    iced.app().selected.set(0);
    iced.show(&b).unwrap();
    iced.finger_at(2, PointerPhase::Up, at(86.));
    iced.finger_at(3, PointerPhase::Down, at(6.));
    iced.finger_at(3, PointerPhase::Up, at(6.));
    assert_eq!(iced.app().actions, 2);
    iced.draw();
    iced.presentation.try_complete_frame().unwrap_err();
    iced.app().selected.set(1);
    iced.show(&a).unwrap();
    iced.touch_at(at(6.));
    assert_eq!(iced.app().last.as_deref(), Some("fixture.fire"));
    assert_eq!(iced.app().actions, 4);
}

#[kithara::test]
fn an_identity_layer_cannot_bypass_composition_with_native_search() {
    let (mut resolver, endpoints) = fixture::documents(false);
    resolver.insert(
        "bad.module.ron",
        r#"(schema:"kithara.module",version:1,id:"search",chrome:Plain,
    root:Stage(id:"deck",size:Some((w:Fill,h:Fill)),children:[
    Object(id:"card",layer:Some("art"),layer_opacity:Some(0.0),
    child:Search(id:"query",read:Model(id:"fixture.query"),write:Command(id:"fixture.query")))]))"#,
    );
    let ui = fixture::mount(&resolver, &endpoints);
    let skin = ui.app().skin();
    let doc = document("bad.ron", &resolver, &endpoints);
    let ctx = Ctx::new(&doc, ui.app(), &view::EMPTY, skin.document(), ui.clock());
    let missing = tree::try_render(&doc.root, ctx, skin);
    assert!(matches!(
        missing,
        Err(AdmissionError::Image(kithara_ui::draw::Unsupported::Group))
    ));
    assert!(matches!(
        tree::try_present(&doc.root, ctx, skin, &Presentation::new(), None).map_err(|e| e.cause),
        Err(AdmissionError::Plan(TransitionError::Unsupported {
            operation: "layer content",
            ..
        }))
    ));
}
