use kithara_platform::{sync::Arc, time::Duration};
use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Config, Ui},
    builtin,
    capture::Offscreen,
    compile::{CompiledUi, compile},
    draw::{Pt, Rect, Unsupported},
    error::UiDocError,
    ids::SourceUri,
    interact::{
        Input, Key, MOUSE, Modifiers, PointerInput, PointerPhase, Scroll,
        masonry::masonry_text_event,
    },
    module::{ArtState, ViewSet},
    registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
    render::{
        ArtBackend, ArtFailure, Clock, Ctx, Published, ReadValue, Reads, Skin, UiEvent, WriteValue,
        document,
        masonry::{MasonryHost, MasonryRoot},
    },
    shaping::FontPolicy,
    skin::parse_skin_over,
    source::{MemResolver, UiConfig},
    view,
};
use masonry::{
    accesskit::Role,
    app::{RenderRootOptions, WindowSizePolicy},
    core::{TextEvent, WindowEvent},
    dpi::{PhysicalPosition, PhysicalSize},
    theme::default_property_set,
    ui_events::pointer::{
        PointerButton, PointerButtonEvent, PointerEvent, PointerId, PointerInfo, PointerState,
        PointerType,
    },
};
use num_traits::ToPrimitive;
use png::{ColorType, Encoder};
use vello::peniko::color::palette::css::TRANSPARENT;
#[cfg(feature = "capture")]
use {
    crate::{
        immediate::Immediate,
        shared::{collect_rows, renderer},
    },
    iced::{
        Color, Size, Theme,
        advanced::{
            layout::{Layout, Limits},
            widget::Tree,
        },
        keyboard::{
            self,
            key::{Code, Named},
        },
        theme::Palette,
    },
    kithara_ui::{
        capture::{Geometry, Photographer},
        render::tree,
    },
};

const WIDTH: u32 = 64;
const HEIGHT: u32 = 64;
const BOUNDS: Rect = Rect {
    x: 0.0,
    y: 0.0,
    w: 64.0,
    h: 64.0,
};
const PATH: &str = "demo/go";
const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const CLEAR: [u8; 4] = [0; 4];
const SVG: &str =
    r#"<svg viewBox="0 0 8 8"><path fill-rule="evenodd" d="M0 0H8V8H0Z M2 2H6V6H2Z"/></svg>"#;

fn strip() -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = Encoder::new(&mut bytes, 16, 8);
    encoder.set_color(ColorType::Rgba);
    let mut writer = encoder.write_header().expect("valid RGBA strip dimensions");
    let mut pixels = Vec::new();
    for y in 0..8 {
        for x in 0..16 {
            pixels.extend(if x < 8 {
                RED
            } else if (10..14).contains(&x) && (2..6).contains(&y) {
                CLEAR
            } else {
                GREEN
            });
        }
    }
    writer.write_image_data(&pixels).expect("two 8 by 8 frames");
    writer.finish().expect("complete in-memory PNG");
    bytes
}

#[derive(Clone)]
struct Panel {
    skin: Skin,
    active: bool,
    events: Vec<UiEvent>,
    overlays: Vec<Skin>,
}

impl Reads for Panel {
    fn get(&self, key: &str) -> Option<ReadValue<'_>> {
        match key {
            "active" => Some(ReadValue::Bool(self.active)),
            "selected" => Some(ReadValue::Text("north")),
            _ => None,
        }
    }
}

impl App for Panel {
    fn document(&self) -> &str {
        "layout.ron"
    }

    fn reads<R>(&self, f: impl FnOnce(&dyn Reads) -> R) -> R {
        f(self)
    }

    fn skin(&self) -> &Skin {
        &self.skin
    }

    fn update(&mut self, event: UiEvent) {
        self.events.push(event);
        if let Some(next) = self.overlays.pop() {
            self.skin = next;
        } else {
            self.active = !self.active;
        }
    }
}

struct Fixture {
    resolver: MemResolver,
    endpoints: MapEndpoints,
    panel: Panel,
}

impl Fixture {
    fn new() -> Self {
        let mut resolver = builtin::resolver();
        resolver.insert(
            "layout.ron",
            r#"(schema: "kithara.layout", version: 1, id: "art",
            root: Module(instance: "demo", source: "module.ron"))"#,
        );
        resolver.insert("module.ron", r#"(schema: "kithara.module", version: 1, id: "art", chrome: Plain,
            root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [
                Toggle(id: "go", label: "Start", read: Model(id: "active"), write: Command(id: "switch"),
                    size: (w: Fixed(64.0), h: Fixed(64.0)),
                    art: (normal: Outline("ring"), active: Sprite(sheet: "strip", frame: 1),
                    pressed: Outline("press"))) ]))"#);
        resolver.insert("skin/ring.svg", SVG);
        resolver.insert_bytes("skin/strip.png", &strip());
        let origin = SourceUri("skin/base.ron".into());
        let document = parse_skin_over(
            builtin::skin_doc(),
            r#"(schema: "kithara.skin", version: 1,
            id: "panel", pictures: {"strip": (source: "strip.png", columns: 2, rows: 1)},
            icons: {"ring": (source: "ring.svg", paint: Solid((255, 0, 0, 255))),
                    "press": (source: "ring.svg", paint: Solid((0, 0, 255, 255)))})"#,
            &origin,
        )
        .expect("valid panel skin");
        let skin = Skin::resolve_with_font_policy(
            document,
            builtin::text_doc(),
            &origin,
            &resolver,
            FontPolicy::Embedded,
        )
        .expect("the panel fixture supplies its fonts and sheet");
        let mut endpoints = MapEndpoints::default();
        endpoints.insert(
            EndpointCategory::Model,
            "active",
            EndpointDesc::new(ValueKind::Bool),
        );
        endpoints.insert(
            EndpointCategory::Command,
            "switch",
            EndpointDesc::new(ValueKind::Trigger),
        );
        Self {
            resolver,
            endpoints,
            panel: Panel {
                skin,
                active: false,
                events: Vec::new(),
                overlays: Vec::new(),
            },
        }
    }

    fn compile(&self, backend: ArtBackend) -> Result<CompiledUi, UiDocError> {
        compile(
            "layout.ron",
            &self.resolver,
            &self.endpoints,
            self.panel.skin.document(),
            builtin::text_doc(),
            &UiConfig::builder().art_backend(backend).build(),
            &view::EMPTY,
        )
    }

    fn ctx<'a>(&'a self, compiled: &'a CompiledUi) -> Ctx<'a, 'a> {
        Ctx::new(
            compiled,
            &self.panel,
            &view::EMPTY,
            self.panel.skin.document(),
            Clock::default(),
        )
    }

    fn mount(&self) -> Ui<'_, Panel> {
        Ui::new(
            self.panel.clone(),
            Config::builder()
                .resolver(&self.resolver)
                .endpoints(&self.endpoints)
                .text(builtin::text_doc())
                .build(),
            (WIDTH, HEIGHT),
            1.0,
        )
        .expect("the panel fits the fixture viewport")
    }

    fn overlay(&self, include_ring: bool) -> Skin {
        let origin = SourceUri("skin/override.ron".into());
        let mut doc = parse_skin_over(
            self.panel.skin.document(),
            r#"(schema:"kithara.skin", version:1,
            id:"panel", tab_large:(height:45.0), icons: {"ring":(source:"ring.svg",paint:Solid((0,0,255,255)))})"#,
            &origin,
        )
        .expect("valid tab and outline override");
        if !include_ring {
            doc.icons.remove("ring");
        }
        Skin::resolve_with_font_policy(
            doc,
            builtin::text_doc(),
            &origin,
            &self.resolver,
            FontPolicy::Embedded,
        )
        .expect("the overlay inherits the loaded sheet")
    }

    fn radial(&mut self) {
        let origin = SourceUri("skin/overlay.ron".into());
        let doc = parse_skin_over(self.panel.skin.document(), r#"(schema:"kithara.skin", version:1,
            id:"radial", icons: {"press":(source:"ring.svg",paint:Radial(inner:(255,0,0,255),outer:(0,0,255,255)))})"#,&origin).expect("valid radial override");
        self.panel.skin = Skin::resolve_with_font_policy(
            doc,
            builtin::text_doc(),
            &origin,
            &self.resolver,
            FontPolicy::Embedded,
        )
        .expect("the radial override uses the panel resources");
    }

    fn retained(&self, compiled: &CompiledUi) -> MasonryRoot<Published> {
        let ctx = self.ctx(compiled);
        let host = MasonryHost::new(ctx, &self.panel.skin);
        let node = document::render(&compiled.root, ctx, host);
        MasonryRoot::new(
            node,
            RenderRootOptions {
                default_properties: Arc::new(default_property_set()),
                use_system_fonts: false,
                size_policy: WindowSizePolicy::User,
                size: PhysicalSize::new(WIDTH, HEIGHT),
                scale_factor: 1.0,
                test_font: None,
            },
        )
        .expect("valid retained root and viewport")
    }

    fn root(&mut self, root: &str) {
        self.resolver.insert(
            "module.ron",
            &format!(r#"(schema:"kithara.module",version:1,id:"panel",chrome:Plain,root:{root})"#),
        );
    }

    fn sectors(reverse: bool) -> Self {
        let mut fixture = Self::new();
        let north = r#"(key:"north",label:"Upper",art:(normal:Icon(Play),active:Icon(Pause),pressed:Outline("ring")),
            hit:AnnularSector(center:(32.0,32.0),inner:8.0,outer:32.0,start:180.0,sweep:180.0))"#;
        let south = r#"(key:"south",label:"Lower",art:(normal:Icon(Lock),active:Icon(Plus),pressed:Outline("press")),
            hit:AnnularSector(center:(32.0,32.0),inner:8.0,outer:32.0,start:0.0,sweep:180.0))"#;
        let [first, second] = if reverse {
            [south, north]
        } else {
            [north, south]
        };
        fixture.resolver.insert(
            "module.ron",
            &format!(
                r#"(schema:"kithara.module",version:1,id:"sectors",chrome:Plain,
            root: Segmented(id:"go",size:(w:Fixed(64.0),h:Fixed(64.0)),
            read:Model(id:"selected"),write:Command(id:"pick"),segments:[{first},{second}]))"#
            ),
        );
        fixture.endpoints.insert(
            EndpointCategory::Model,
            "selected",
            EndpointDesc::new(ValueKind::Text),
        );
        fixture.endpoints.insert(
            EndpointCategory::Command,
            "pick",
            EndpointDesc::new(ValueKind::Text),
        );
        fixture
    }
}

fn pixel(pixels: &[u8], rect: Rect, x: usize, y: usize) -> [u8; 4] {
    let row = rect.y.to_usize().expect("visible row") + y;
    let column = rect.x.to_usize().expect("visible column") + x;
    let offset = (row * WIDTH.to_usize().expect("fixture width fits usize") + column) * 4;
    pixels[offset..offset + 4]
        .try_into()
        .expect("one RGBA pixel")
}

fn check(compiled: &CompiledUi, panel: &Panel, rect: Rect, pixels: &[u8], active: bool) {
    assert_eq!(rect, BOUNDS);
    let frame = Ctx::new(
        compiled,
        panel,
        &view::EMPTY,
        panel.skin.document(),
        Clock::default(),
    )
    .control_art(PATH)
    .expect("the panel has one illustrated control");
    assert_eq!(frame.label(0), Some("Start"));
    assert_eq!(
        frame
            .image(0, false)
            .expect("the toggle has a normal image")
            .0,
        if active {
            ArtState::Active
        } else {
            ArtState::Normal
        }
    );
    assert_eq!(pixel(pixels, rect, 8, 32), if active { GREEN } else { RED });
    assert_eq!(pixel(pixels, rect, 32, 32), CLEAR);
    if active {
        assert_eq!(
            panel.events,
            [UiEvent::Write {
                key: "switch".into(),
                value: WriteValue::Trigger
            }]
        );
    } else {
        assert!(panel.events.is_empty());
    }
}

fn capture(ui: &mut Ui<'_, Panel>, camera: &mut Offscreen) -> Vec<u8> {
    ui.frame(Duration::from_millis(16));
    let frame = ui.render().expect("the mounted panel can draw");
    ui.complete_frame();
    let mut pixels = Vec::new();
    camera
        .rasterise(&frame, 1.0, TRANSPARENT, &mut pixels)
        .expect("the offscreen surface matches the panel");
    pixels
}

fn pointer(ui: &mut Ui<'_, Panel>, rect: Rect, phase: PointerPhase) {
    let at = Pt {
        x: rect.x + 8.0,
        y: rect.y + rect.h / 2.0,
    };
    ui.input(Input::Pointer(PointerInput::new(
        MOUSE,
        None,
        phase,
        Some(at),
        1,
    )));
}

#[kithara::test(timeout(Long))]
fn retained_control_replays_outline_and_rgba_frame() {
    let fixture = Fixture::new();
    let compiled = fixture.compile(ArtBackend::Vello).unwrap();
    let mut ui = fixture.mount();
    let mut camera = Offscreen::new(WIDTH, HEIGHT).unwrap();
    let normal = capture(&mut ui, &mut camera);
    let rect = ui.rect_of(PATH).unwrap();
    check(&compiled, ui.app(), rect, &normal, false);
    for phase in [PointerPhase::Move, PointerPhase::Down, PointerPhase::Up] {
        pointer(&mut ui, rect, phase);
    }
    let active = capture(&mut ui, &mut camera);
    assert_eq!(ui.rect_of(PATH), Some(rect));
    check(&compiled, ui.app(), rect, &active, true);
}

#[kithara::test(timeout(Long))]
fn vello_replays_the_pressed_radial_refused_by_iced() {
    let mut fixture = Fixture::new();
    fixture.radial();
    let UiDocError::ControlArt(error) = fixture.compile(ArtBackend::Iced).unwrap_err() else {
        panic!()
    };
    assert_eq!(error.state, ArtState::Pressed);
    assert!(matches!(
        error.source,
        ArtFailure::Unsupported(Unsupported::RadialGradient)
    ));
    let mut ui = fixture.mount();
    let mut camera = Offscreen::new(WIDTH, HEIGHT).unwrap();
    let _ = capture(&mut ui, &mut camera);
    let rect = ui.rect_of(PATH).unwrap();
    pointer(&mut ui, rect, PointerPhase::Move);
    pointer(&mut ui, rect, PointerPhase::Down);
    let pixels = capture(&mut ui, &mut camera);
    let rim = pixel(&pixels, rect, 4, 32);
    let inside = pixel(&pixels, rect, 12, 32);
    assert_eq!(pixel(&pixels, rect, 32, 32), CLEAR);
    assert!(
        rim[2] > inside[2] && inside[0] > rim[0] && rim[3] == 255,
        "{rim:?} {inside:?}"
    );
}

#[kithara::test(timeout(Long), cfg(feature = "capture"))]
fn iced_control_replays_outline_and_rgba_frame() {
    let fixture = Fixture::new();
    let compiled = fixture.compile(ArtBackend::Iced).unwrap();
    let skin = &fixture.panel.skin;
    let mut ui = Immediate::mount(fixture.panel.clone(), &compiled, skin, (WIDTH, HEIGHT));
    let mut camera = Photographer::new().unwrap();
    let theme = Theme::custom(
        "Clear",
        Palette {
            background: Color::TRANSPARENT,
            ..Theme::Dark.palette()
        },
    );
    let viewport = Size::new(WIDTH.to_f32().unwrap(), HEIGHT.to_f32().unwrap());
    let mut previous = None;
    for active in [false, true] {
        if active {
            let rect: Rect = previous.unwrap();
            assert!(ui.click_at(Pt {
                x: rect.x + 8.0,
                y: rect.y + 32.0
            }));
        }
        let ctx = Ctx::new(
            &compiled,
            ui.app(),
            &view::EMPTY,
            skin.document(),
            Clock::default(),
        );
        let mut element = tree::render(&compiled.root, ctx, skin);
        let mut state = Tree::new(element.as_widget());
        let layout = element.as_widget_mut().layout(
            &mut state,
            &renderer(),
            &Limits::new(Size::ZERO, viewport),
        );
        let mut rows = Vec::new();
        collect_rows(Layout::new(&layout), &mut rows);
        let rect = rows
            .into_iter()
            .find(|r| (r.w, r.h) == (64.0, 64.0))
            .unwrap();
        if let Some(before) = previous.replace(rect) {
            assert_eq!(rect, before);
        }
        let pixels = camera
            .shoot(
                element,
                &theme,
                Geometry {
                    width: WIDTH,
                    height: HEIGHT,
                    scale: 1.0,
                },
            )
            .unwrap();
        check(&compiled, ui.app(), rect, &pixels, active);
    }
}

#[kithara::test(timeout(Long))]
fn a_failed_overlay_keeps_the_live_image_and_a_valid_revision_replaces_it() {
    let mut fixture = Fixture::new();
    fixture.panel.overlays = vec![fixture.overlay(true), fixture.overlay(false)];
    let mut ui = fixture.mount();
    let mut camera = Offscreen::new(WIDTH, HEIGHT).unwrap();
    let initial = capture(&mut ui, &mut camera);
    let rect = ui.rect_of(PATH).unwrap();
    assert_eq!(pixel(&initial, rect, 8, 32), RED);
    for expected in [RED, [0, 0, 255, 255]] {
        for phase in [PointerPhase::Move, PointerPhase::Down, PointerPhase::Up] {
            pointer(&mut ui, rect, phase);
        }
        let pixels = capture(&mut ui, &mut camera);
        assert_eq!(pixel(&pixels, rect, 8, 32), expected);
        assert_eq!(pixel(&pixels, rect, 32, 32), CLEAR);
    }
    assert_eq!(ui.app().events.len(), 2);
}

const CENTER: Pt = Pt { x: 32.0, y: 32.0 };
const SOUTH: Pt = Pt { x: 32.0, y: 56.0 };

fn selections(keys: &[&str]) -> Vec<UiEvent> {
    keys.iter()
        .map(|key| UiEvent::Write {
            key: "pick".into(),
            value: WriteValue::Text((*key).into()),
        })
        .collect()
}

#[kithara::test(timeout(Long))]
fn retained_sectors_use_the_pressed_key_for_keyboard_focus() {
    for reverse in [false, true] {
        let fixture = Fixture::sectors(reverse);
        let mut ui = fixture.mount();
        ui.frame(Duration::from_millis(16));
        let _ = ui.render().unwrap();
        ui.complete_frame();
        assert_eq!(ui.rect_of(PATH), Some(BOUNDS));
        for point in [CENTER, SOUTH] {
            for phase in [PointerPhase::Move, PointerPhase::Down, PointerPhase::Up] {
                ui.input(Input::Pointer(PointerInput::new(
                    MOUSE,
                    None,
                    phase,
                    Some(point),
                    1,
                )));
            }
        }
        assert_eq!(ui.app().events, selections(&["south"]));
        for key in [Key::Enter, Key::ArrowRight] {
            ui.input(Input::KeyPressed {
                key,
                text: None,
                modifiers: Modifiers::default(),
            });
        }
        assert_eq!(ui.app().events, selections(&["south", "south", "north"]));
    }
}

#[kithara::test(timeout(Long), cfg(feature = "capture"))]
fn iced_sectors_use_the_pressed_key_for_keyboard_focus() {
    for reverse in [false, true] {
        let fixture = Fixture::sectors(reverse);
        let compiled = fixture.compile(ArtBackend::Iced).unwrap();
        let mut ui = Immediate::mount(
            fixture.panel.clone(),
            &compiled,
            &fixture.panel.skin,
            (WIDTH, HEIGHT),
        );
        ui.click_at(CENTER);
        assert!(ui.app().events.is_empty());
        assert!(ui.click_at(SOUTH));
        assert_eq!(ui.app().events, selections(&["south"]));
        for (key, code) in [
            (Named::Enter, Code::Enter),
            (Named::ArrowRight, Code::ArrowRight),
        ] {
            assert!(ui.key_at(SOUTH, keyboard::Key::Named(key), code));
        }
        assert_eq!(ui.app().events, selections(&["south", "south", "north"]));
    }
}

#[kithara::test(timeout(Long), cfg(feature = "capture"))]
fn a_held_sector_keeps_its_key_when_the_slot_changes() {
    let fixture = Fixture::sectors(false);
    let first = fixture.compile(ArtBackend::Iced).unwrap();
    let next = Fixture::sectors(true).compile(ArtBackend::Iced).unwrap();
    for (point, expected) in [
        (SOUTH, selections(&["south"])),
        (Pt { x: 32.0, y: 8.0 }, Vec::new()),
    ] {
        let mut ui = Immediate::mount(
            fixture.panel.clone(),
            &first,
            &fixture.panel.skin,
            (WIDTH, HEIGHT),
        );
        ui.hover_at(SOUTH);
        assert!(ui.press_at(SOUTH));
        ui.show(&next).unwrap();
        ui.hover_at(point);
        assert!(ui.app().events.is_empty());
        ui.release_at(point);
        assert_eq!(ui.app().events, expected);
    }
}

#[kithara::test(timeout(Long), cfg(feature = "capture"))]
fn keyboard_focus_follows_the_key_across_a_live_reorder() {
    let fixture = Fixture::sectors(false);
    let first = fixture.compile(ArtBackend::Iced).unwrap();
    let next = Fixture::sectors(true).compile(ArtBackend::Iced).unwrap();
    let mut ui = Immediate::mount(
        fixture.panel.clone(),
        &first,
        &fixture.panel.skin,
        (WIDTH, HEIGHT),
    );
    assert!(ui.click_at(SOUTH));
    ui.show(&next).unwrap();
    ui.hover_at(CENTER);
    assert_eq!(ui.app().events, selections(&["south"]));
    assert!(ui.key_at(CENTER, keyboard::Key::Named(Named::Enter), Code::Enter));
    assert_eq!(ui.app().events, selections(&["south", "south"]));
}

#[kithara::test(timeout(Long))]
fn the_access_tree_keeps_one_named_button_when_its_state_changes() {
    let mut fixture = Fixture::new();
    fixture.resolver.insert(
        "module.ron",
        r#"(schema:"kithara.module",version:1,id:"labels",chrome:Plain,
        root:Button(id:"go",label:"Start",active_label:"Stop",read:Model(id:"active"),
            disabled:Model(id:"active"),write:Command(id:"switch"),
            art:(normal:Icon(Play),active:Icon(Pause),disabled:Icon(Lock))))"#,
    );
    let compiled = fixture.compile(ArtBackend::Vello).unwrap();
    let skin = &fixture.panel.skin;
    let mut root = fixture.retained(&compiled);
    root.handle_window_event(WindowEvent::EnableAccessTree)
        .unwrap();
    let mut previous = None;
    for (active, label) in [(false, "Start"), (true, "Stop")] {
        let mut panel = fixture.panel.clone();
        panel.active = active;
        root.refresh(Ctx::new(
            &compiled,
            &panel,
            &view::EMPTY,
            skin.document(),
            Clock::default(),
        ));
        let update = root.redraw().unwrap().1.unwrap();
        let buttons: Vec<_> = update
            .nodes
            .iter()
            .filter(|(_, node)| node.role() == Role::Button)
            .collect();
        assert_eq!(buttons.len(), 1, "{label}");
        let (id, button) = buttons[0];
        assert_eq!(button.label(), Some(label));
        assert_eq!(button.is_disabled(), active);
        if let Some(first) = previous.replace(*id) {
            assert_eq!(first, *id);
        }
    }
}

#[kithara::test(timeout(Long))]
fn set_after_a_rejected_skin_uses_the_mounted_tab_metrics() {
    let mut fixture = Fixture::new();
    fixture.root(
        r#"Column(size:(w:Fill,h:Fill),pad:0.0,gap:0.0,children:[
        Button(id:"go",label:"Go",size:(w:Fill,h:Fixed(20.0)),write:Command(id:"switch"),
               art:(normal:Outline("ring"))),
        TabLarge(id:"tab",label:"Tab",read:View(id:"open"),write:View(id:"open"))])"#,
    );
    let rejected = fixture.overlay(false);
    let height = fixture.panel.skin.tab_large.height;
    assert_ne!(height, rejected.tab_large.height);
    fixture.panel.overlays.push(rejected);
    let mut ui = fixture.mount();
    ui.render().unwrap();
    let tab = ui.rect_of("demo/tab").unwrap();
    assert_eq!(tab.h, height);
    let go = ui.rect_of(PATH).unwrap();
    for phase in [PointerPhase::Move, PointerPhase::Down, PointerPhase::Up] {
        pointer(&mut ui, go, phase);
    }
    assert_eq!(ui.app().events.len(), 1);
    assert_ne!(ui.app().skin().tab_large.height, height);
    ui.set("demo/open", ViewSet::On).unwrap();
    ui.render().unwrap();
    assert!(ui.view().flag("demo/open"));
    assert_eq!(ui.rect_of("demo/tab"), Some(tab));
}

fn two_revisions() -> Fixture {
    let mut fixture = Fixture::new();
    let origin = SourceUri("skin/more.ron".into());
    let json = include_str!("../fixtures/artwork.json");
    fixture
        .resolver
        .insert_bytes("skin/a.json", json.as_bytes());
    fixture.resolver.insert_bytes(
        "skin/b.json",
        json.replace("\"w\": 64", "\"w\": 96").as_bytes(),
    );
    let doc = parse_skin_over(
        fixture.panel.skin.document(),
        r#"(schema:"kithara.skin",version:1,id:"more",
        pictures:{"wide":(source:"strip.png",columns:1,rows:1)},
        artworks:{"a":"a.json","b":"b.json"})"#,
        &origin,
    )
    .expect("valid sheet and animation declarations");
    fixture.panel.skin = Skin::resolve_with_font_policy(
        doc,
        builtin::text_doc(),
        &origin,
        &fixture.resolver,
        FontPolicy::Embedded,
    )
    .expect("the fixture supplies both animation revisions");
    fixture
}

#[kithara::test(timeout(Long))]
#[case::outline(r#"Outline("ring")"#, r#"Outline("press")"#)]
#[case::sprite(r#"Sprite(sheet:"strip",frame:0)"#, r#"Sprite(sheet:"wide",frame:0)"#)]
#[case::artwork(r#"Artwork("a")"#, r#"Artwork("b")"#)]
fn refresh_draws_the_new_asset_at_the_same_path(#[case] first: &str, #[case] next: &str) {
    let mut fixture = two_revisions();
    let [old, new] = [first, next].map(|image| {
        fixture.root(&format!(
            r#"Button(id:"go",label:"Go",size:(w:Fill,h:Fill),art:(normal:{image}))"#
        ));
        fixture.compile(ArtBackend::Vello).unwrap()
    });
    let mut root = fixture.retained(&old);
    let before = root.redraw().unwrap().0;
    let expected = fixture.retained(&new).redraw().unwrap().0;
    let (a, b) = (before.encoding(), expected.encoding());
    assert!(
        a.draw_data != b.draw_data || a.path_data != b.path_data || a.transforms != b.transforms
    );
    root.refresh(fixture.ctx(&new));
    let after = root.redraw().unwrap().0;
    assert_eq!(after.encoding().draw_data, b.draw_data);
    assert_eq!(after.encoding().path_data, b.path_data);
    assert_eq!(after.encoding().transforms, b.transforms);
}

#[kithara::test(timeout(Long))]
#[case::bound_base(true)]
#[case::bound_step(false)]
fn adaptive_buttons_only_write_from_the_bound_branch(#[case] bound_base: bool) {
    let mut fixture = Fixture::new();
    let bound = r#"Button(id:"go",label:"Go",write:Command(id:"switch"))"#;
    let plain = r#"Button(id:"go",label:"Go")"#;
    let (base, step) = if bound_base {
        (bound, plain)
    } else {
        (plain, bound)
    };
    fixture.root(&format!(
        r#"Adaptive(id:"bank",measure:Width,size:(w:Fill,h:Fill),base:{base},
        steps:[(from:80.0,node:{step})])"#
    ));
    let mut ui = fixture.mount();
    for (width, writes) in [(64, bound_base), (96, !bound_base)] {
        ui.resize((width, HEIGHT), 1.0);
        ui.render().unwrap();
        let rect = ui.rect_of(PATH).unwrap();
        let before = ui.app().events.len();
        for phase in [PointerPhase::Move, PointerPhase::Down, PointerPhase::Up] {
            pointer(&mut ui, rect, phase);
        }
        assert_eq!(ui.app().events.len(), before + usize::from(writes));
    }
}

#[kithara::test(timeout(Long))]
fn adaptive_siblings_keep_their_own_picture_and_write() {
    let mut fixture = Fixture::new();
    fixture.endpoints.insert(
        EndpointCategory::Command,
        "wide",
        EndpointDesc::new(ValueKind::Trigger),
    );
    fixture.root(r#"Adaptive(id:"bank",measure:Width,size:(w:Fill,h:Fill),
        base:Button(id:"go",size:(w:Fill,h:Fill),label:"First",write:Command(id:"switch"),art:(normal:Outline("ring"))),
        steps:[(from:80.0,node:Button(id:"go",size:(w:Fill,h:Fill),label:"Second",write:Command(id:"wide"),art:(normal:Outline("press")))),
        (from:112.0,node:Button(id:"go",size:(w:Fill,h:Fill),label:"Plain",write:Command(id:"switch"))),
        (from:144.0,node:Button(id:"go",size:(w:Fill,h:Fill),label:"Last",write:Command(id:"wide")))])"#);
    let mut ui = fixture.mount();
    for (width, color, command) in [
        (64, Some(RED), "switch"),
        (96, Some([0, 0, 255, 255]), "wide"),
        (128, None, "switch"),
        (160, None, "wide"),
    ] {
        ui.resize((width, HEIGHT), 1.0);
        let mut camera = Offscreen::new(width, HEIGHT).unwrap();
        let pixels = capture(&mut ui, &mut camera);
        let rect = ui.rect_of(PATH).unwrap();
        let offset = (32 * width.to_usize().unwrap() + width.to_usize().unwrap() / 2 - 24) * 4;
        let actual = &pixels[offset..offset + 4];
        if let Some(expected) = color {
            assert_eq!(actual, expected);
        } else {
            assert_ne!(actual, RED);
            assert_ne!(actual, [0, 0, 255, 255]);
        }
        let before = ui.app().events.len();
        for phase in [PointerPhase::Move, PointerPhase::Down, PointerPhase::Up] {
            pointer(&mut ui, rect, phase);
        }
        let expected = UiEvent::Write {
            key: command.into(),
            value: WriteValue::Trigger,
        };
        assert_eq!(ui.app().events.len(), before + 1);
        assert_eq!(ui.app().events.last(), Some(&expected));
        #[cfg(feature = "capture")]
        {
            let compiled = fixture.compile(ArtBackend::Iced).unwrap();
            let mut iced = Immediate::mount(
                fixture.panel.clone(),
                &compiled,
                &fixture.panel.skin,
                (width, HEIGHT),
            );
            assert!(iced.click_at(CENTER));
            assert_eq!(iced.app().events, [expected]);
        }
    }
}

#[kithara::test(timeout(Long))]
fn an_illustrated_tab_shrinks_to_its_label_and_accepts_a_click() {
    let mut fixture = Fixture::new();
    let mut tab = |art: &str| {
        fixture.root(&format!(
            r#"Row(size:(w:Fill,h:Fill),gap:0.0,pad:0.0,children:[
            TabLarge(id:"go",label:"Go",read:Model(id:"active"),write:Command(id:"switch"){art}),
            Spacer(id:"rest",size:(w:Fill,h:Fill))])"#
        ));
        let mut ui = fixture.mount();
        ui.render().unwrap();
        let rect = ui.rect_of(PATH).unwrap();
        assert!(rect.w > 0.0 && rect.h > 0.0, "{rect:?}");
        let at = Pt {
            x: rect.x + rect.w / 2.0,
            y: rect.y + rect.h / 2.0,
        };
        for phase in [PointerPhase::Move, PointerPhase::Down, PointerPhase::Up] {
            ui.input(Input::Pointer(PointerInput::new(
                MOUSE,
                None,
                phase,
                Some(at),
                1,
            )));
        }
        assert_eq!(ui.app().events.len(), 1);
        rect
    };
    assert_eq!(tab(""), tab(",art:(normal:Icon(Play))"));
}

fn south_button() -> PointerButtonEvent {
    PointerButtonEvent {
        pointer: PointerInfo {
            pointer_id: PointerId::new(1),
            persistent_device_id: None,
            pointer_type: PointerType::Mouse,
        },
        button: Some(PointerButton::Primary),
        state: PointerState {
            position: PhysicalPosition::new(f64::from(SOUTH.x), f64::from(SOUTH.y)),
            count: 1,
            scale_factor: 1.0,
            ..PointerState::default()
        },
    }
}

fn press_south(root: &mut MasonryRoot<Published>) {
    root.redraw().expect("the segments have a layout");
    root.handle_pointer_event(PointerEvent::Down(south_button()))
        .expect("the lower sector accepts a pointer press");
}

#[kithara::test]
#[case::focus(false)]
#[case::resize(true)]
fn direct_root_flushes_cancel_before_the_next_press(#[case] resize: bool) {
    use kithara_ui::interact::PressKind::{Cancel, Down};
    let mut f = Fixture::new();
    f.root(r#"Column(gap:0.,pad:0.,children:[Pressable(id:"top",press:Command(id:"switch"),child:Spacer(id:"a",size:Some((w:Fill,h:Fixed(32.))))),Pressable(id:"go",press:Command(id:"switch"),child:Spacer(id:"b",size:Some((w:Fill,h:Fixed(32.))))) ]),interactions:{"go":Press(hold_ms:500,tolerance:8.)}"#);
    let doc = f.compile(ArtBackend::Vello).expect("two press targets");
    let mut root = f.retained(&doc);
    press_south(&mut root);
    if resize {
        root.handle_window_event(WindowEvent::Resize(PhysicalSize::new(65, 64)))
            .expect("resize");
    } else {
        for focused in [false, true] {
            root.handle_text_event(TextEvent::WindowFocusChange(focused))
                .expect("window focus");
        }
    }
    let mut top = south_button();
    top.state.position.y = 8.;
    root.handle_pointer_event(PointerEvent::Down(top))
        .expect("top press");
    let events = root.take_actions();
    let [first, second, third] = events.as_slice() else {
        panic!("expected Down, Cancel and activation, got {events:?}");
    };
    assert!(matches!(first, Published::Host(UiEvent::Press{event,..}) if event.kind == Down));
    assert!(matches!(second, Published::Host(UiEvent::Press{event,..}) if event.kind == Cancel));
    assert!(matches!(third, Published::Gesture{path,..} if path == "demo/top"));
}

#[kithara::test]
fn direct_root_advances_stationary_presses() {
    use kithara_ui::interact::PressKind::{Activate, Cancel, LongPress, Repeat};
    let stages = "stages:[(start_ms:300,interval_ms:100)]";
    for (policy, release, disable, expected) in [
        ("hold_ms:500", false, None, vec![LongPress]),
        ("hold_ms:500", false, Some(500), vec![Cancel]),
        ("hold_ms:500", false, Some(501), vec![LongPress, Cancel]),
        (stages, false, None, vec![Repeat; 4]),
        ("double_ms:250", true, None, vec![Activate]),
    ] {
        let mut f = Fixture::new();
        let extra = if release {
            r#"double:Command(id:"switch"),"#
        } else if disable.is_some() {
            r#"label:"Hold",art:(normal:Outline("ring")),disabled:Model(id:"active"),"#
        } else {
            ""
        };
        f.root(&format!(r#"Pressable(id:"go",press:Command(id:"switch"),{extra}child:Spacer(id:"face",size:Some((w:Fill,h:Fill)))),interactions:{{"go":Press({policy},tolerance:8.)}}"#));
        let doc = f.compile(ArtBackend::Vello).expect("valid timed control");
        let mut root = f.retained(&doc);
        press_south(&mut root);
        if release {
            root.handle_pointer_event(PointerEvent::Up(south_button()))
                .expect("release the first tap");
        }
        let _ = root.take_actions();
        assert!(root.next_press_deadline().is_some());
        let elapsed = Duration::from_millis(disable.unwrap_or(660));
        f.panel.active = disable.is_some();
        if release {
            assert!(!root.fire_due(Duration::from_millis(250), false));
        } else {
            let mut ctx = f.ctx(&doc);
            ctx.clock = Clock::new(1, elapsed);
            root.refresh(ctx);
        }
        root.handle_window_event(WindowEvent::AnimFrame(elapsed))
            .expect("advance stationary deadlines");
        let events = root.take_actions().into_iter().filter_map(|e| match e {
            Published::Host(UiEvent::Press { event, .. }) => Some(event.kind),
            _ => None,
        });
        assert_eq!(events.collect::<Vec<_>>(), expected);
    }
}

#[kithara::test(timeout(Long))]
fn a_pressed_segment_repaints_by_key_before_another_pointer_event() {
    let fixture = Fixture::sectors(false);
    let first = fixture.compile(ArtBackend::Vello).unwrap();
    let next = Fixture::sectors(true).compile(ArtBackend::Vello).unwrap();
    let mut root = fixture.retained(&first);
    press_south(&mut root);
    root.refresh(fixture.ctx(&next));
    let mut expected = fixture.retained(&next);
    let idle = expected.redraw().unwrap().0;
    press_south(&mut expected);
    let pressed = expected.redraw().unwrap().0;
    assert_ne!(idle.encoding().draw_data, pressed.encoding().draw_data);
    assert_eq!(
        root.redraw().unwrap().0.encoding().draw_data,
        pressed.encoding().draw_data
    );
}

#[kithara::test(timeout(Long))]
fn accesskit_names_the_focused_key_while_selection_lags() {
    let fixture = Fixture::sectors(false);
    let compiled = fixture.compile(ArtBackend::Vello).unwrap();
    let mut root = fixture.retained(&compiled);
    root.handle_window_event(WindowEvent::EnableAccessTree)
        .unwrap();
    press_south(&mut root);
    let update = root.redraw().unwrap().1.unwrap();
    let (_, button) = update
        .nodes
        .iter()
        .find(|(id, _)| *id == update.focus)
        .unwrap();
    assert_eq!(button.label(), Some("Lower"));
    root.handle_pointer_event(PointerEvent::Up(south_button()))
        .unwrap();
    for label in ["Upper", "Lower"] {
        root.handle_text_event(
            masonry_text_event(Input::KeyPressed {
                key: Key::ArrowRight,
                text: None,
                modifiers: Modifiers::default(),
            })
            .unwrap(),
        )
        .unwrap();
        let update = root.redraw().unwrap().1.unwrap();
        let (_, button) = update
            .nodes
            .iter()
            .find(|(id, _)| *id == update.focus)
            .unwrap();
        assert_eq!(button.label(), Some(label));
    }
}

#[kithara::test(timeout(Long))]
#[case::outline(r#"Outline("ring")"#, "skin/ring.svg")]
#[case::sheet(r#"Sprite(sheet:"strip",frame:1)"#, "skin/strip.png")]
#[case::animation(r#"Artwork("a")"#, "skin/a.json")]
fn resolved_assets_survive_a_changed_source_during_admission(
    #[case] image: &str,
    #[case] source: &str,
) {
    let mut fixture = two_revisions();
    fixture.root(&format!(
        r#"Button(id:"go",label:"Go",art:(normal:Icon(Play),pressed:{image}))"#
    ));
    let origin = SourceUri("skin/more.ron".into());
    let document = fixture.panel.skin.document().clone();
    let config = UiConfig::builder().art_backend(ArtBackend::Vello).build();
    let resolve = |fixture: &Fixture| {
        Skin::resolve_for_layout(
            document.clone(),
            builtin::text_doc(),
            &origin,
            &fixture.resolver,
            "layout.ron",
            &fixture.endpoints,
            &config,
        )
    };
    let layout_skin = resolve(&fixture).unwrap().0;
    fixture.compile(ArtBackend::Vello).unwrap();
    fixture.resolver.insert(source, "broken");
    fixture.resolver.insert_bytes(source, b"broken");
    fixture.compile(ArtBackend::Vello).unwrap();
    fixture.panel.skin = layout_skin;
    fixture.compile(ArtBackend::Vello).unwrap();
    let standalone = Skin::resolve(
        document.clone(),
        builtin::text_doc(),
        &origin,
        &fixture.resolver,
    );
    assert!(matches!(
        standalone,
        Err(UiDocError::Picture { .. } | UiDocError::Artwork { .. })
    ));
    let error = resolve(&fixture).unwrap_err();
    let UiDocError::ControlArt(error) = error else {
        panic!("{error:?}")
    };
    assert_eq!(error.path, PATH);
    assert_eq!(error.state, ArtState::Pressed);
    assert_eq!(error.backend, ArtBackend::Vello);
    assert!(matches!(
        error.source,
        ArtFailure::Sheet(_) | ArtFailure::Artwork(_) | ArtFailure::Outline(_)
    ));
    fixture.mount().render().unwrap();
}

#[kithara::test(timeout(Long))]
#[case::button(r#"Button(id:"go",label:"Go",write:Command(id:"switch"),"#)]
#[case::toggle(r#"Toggle(id:"go",label:"Go",read:Model(id:"active"),write:Command(id:"switch"),"#)]
#[case::tab(r#"TabLarge(id:"go",label:"Go",read:Model(id:"active"),write:Command(id:"switch"),"#)]
#[case::pressable(
    r#"Pressable(id:"go",press:Command(id:"switch"),child:Spacer(id:"face",size:(w:Fill,h:Fill)),"#
)]
#[case::segmented(r#"Segmented(id:"go",items:["One","Two"],"#)]
fn disabled_requires_control_artwork(#[case] control: &str) {
    let mut fixture = Fixture::new();
    fixture.root(&format!(r#"{control}disabled:Model(id:"active"))"#));
    assert!(matches!(
        fixture.compile(ArtBackend::Vello),
        Err(UiDocError::DisabledWithoutArt { path, .. }) if path == PATH
    ));
}

#[kithara::test(timeout(Long), cfg(feature = "capture"))]
fn iced_refuses_a_vello_only_revision_before_mount() {
    let mut fixture = Fixture::new();
    let compatible = fixture.compile(ArtBackend::Vello).unwrap();
    let live = fixture.panel.clone();
    fixture.radial();
    let compiled = fixture.compile(ArtBackend::Vello).unwrap();
    let mut ui = Immediate::mount(live.clone(), &compatible, &live.skin, (WIDTH, HEIGHT));
    assert!(ui.press_at(CENTER));
    assert!(ui.app().active);
    assert!(matches!(
        tree::try_render(&compiled.root, fixture.ctx(&compiled), &fixture.panel.skin),
        Err(kithara_ui::render::presentation::AdmissionError::Image(
            Unsupported::RadialGradient
        ))
    ));
    assert_eq!(ui.show(&compiled), Err(Unsupported::RadialGradient));
    assert!(std::ptr::eq(ui.ui(), &compatible));
    ui.release_at(CENTER);
    assert!(ui.click_at(CENTER));
    assert_eq!(ui.app().events.len(), 2);
    assert!(!ui.app().active);
}

#[kithara::test(timeout(Long))]
fn a_shrink_button_reserves_room_for_its_artwork() {
    let mut fixture = Fixture::new();
    fixture.root(
        r#"Row(size:(w:Fill,h:Fill),pad:0.0,gap:0.0,children:[
        Button(id:"go",size:(w:Shrink,h:Fixed(24.0)),label:"Go",art:(normal:Icon(Play))),
        Spacer(id:"rest",size:(w:Fill,h:Fill))])"#,
    );
    let mut ui = fixture.mount();
    ui.render().unwrap();
    let rect = ui.rect_of(PATH).unwrap();
    assert!(rect.w >= rect.h && rect.h == 24.0, "{rect:?}");
}

fn adaptive_node(node: &str, kind: ValueKind) -> Fixture {
    let mut fixture = Fixture::new();
    fixture.panel.active = true;
    for key in ["first", "second"] {
        fixture
            .endpoints
            .insert(EndpointCategory::Command, key, EndpointDesc::new(kind));
    }
    fixture.endpoints.insert(
        EndpointCategory::Model,
        "point",
        EndpointDesc::new(ValueKind::Point),
    );
    fixture.root(&format!(
        r#"Adaptive(id:"bank",measure:Width,size:(w:Fill,h:Fill),base:{},
        steps:[(from:48.0,node:{})])"#,
        node.replace("TARGET", "first"),
        node.replace("TARGET", "second")
    ));
    fixture
}

fn mouse(ui: &mut Ui<'_, Panel>, at: Pt, phase: PointerPhase) {
    ui.input(Input::Pointer(PointerInput::new(
        MOUSE,
        None,
        phase,
        Some(at),
        1,
    )));
}

fn escape(ui: &mut Ui<'_, Panel>) {
    ui.input(Input::KeyPressed {
        key: Key::Escape,
        text: None,
        modifiers: Modifiers::default(),
    });
}

#[kithara::test(timeout(Long))]
fn adaptive_popover_dismisses_its_own_flag() {
    let fixture = adaptive_node(
        r#"Popover(id:"go",open:View(id:"TARGET"),align:Start,
        anchor:Pressable(id:"show",press:View(id:"TARGET"),child:Spacer(id:"face",size:(w:Fill,h:Fill))),
        content:Spacer(id:"menu",size:(w:Fixed(16.0),h:Fixed(16.0))))"#,
        ValueKind::Trigger,
    );
    let mut ui = fixture.mount();
    ui.set("demo/first", ViewSet::On).unwrap();
    ui.set("demo/second", ViewSet::On).unwrap();
    ui.render().unwrap();
    escape(&mut ui);
    #[cfg(feature = "capture")]
    {
        let compiled = fixture.compile(ArtBackend::Iced).unwrap();
        let mut iced = Immediate::mount(
            fixture.panel.clone(),
            &compiled,
            &fixture.panel.skin,
            (WIDTH, HEIGHT),
        );
        iced.click_at(CENTER);
        assert!(iced.view().flag("demo/second"));
        iced.key_at(CENTER, keyboard::Key::Named(Named::Escape), Code::Escape);
        assert!(!iced.view().flag("demo/second"));
    }
    assert!(ui.view().flag("demo/first"));
    assert!(!ui.view().flag("demo/second"));
}

#[kithara::test(timeout(Long))]
fn adaptive_modal_dispatches_its_own_close() {
    let fixture = adaptive_node(
        r#"Modal(id:"go",open:Model(id:"active"),close:Command(id:"TARGET"),
        content:Spacer(id:"body",size:(w:Fixed(24.0),h:Fixed(24.0))))"#,
        ValueKind::Trigger,
    );
    let mut ui = fixture.mount();
    ui.render().unwrap();
    escape(&mut ui);
    let expected = [UiEvent::Write {
        key: "second".into(),
        value: WriteValue::Trigger,
    }];
    #[cfg(feature = "capture")]
    {
        let compiled = fixture.compile(ArtBackend::Iced).unwrap();
        let mut iced = Immediate::mount(
            fixture.panel.clone(),
            &compiled,
            &fixture.panel.skin,
            (WIDTH, HEIGHT),
        );
        iced.key_at(CENTER, keyboard::Key::Named(Named::Escape), Code::Escape);
        assert_eq!(iced.app().events, expected);
    }
    assert_eq!(ui.app().events, expected);
}

#[kithara::test(timeout(Long))]
fn adaptive_placed_dispatches_its_own_drag() {
    let fixture = adaptive_node(
        r#"Stage(id:"scene",size:(w:Fill,h:Fill),children:[
        Placed(id:"go",at:(0.0,0.0),read:Model(id:"point"),write:Command(id:"TARGET"),
        child:Spacer(id:"sprite",size:(w:Fixed(48.0),h:Fixed(48.0))))])"#,
        ValueKind::Point,
    );
    let mut ui = fixture.mount();
    ui.render().unwrap();
    mouse(&mut ui, CENTER, PointerPhase::Move);
    mouse(&mut ui, CENTER, PointerPhase::Down);
    mouse(&mut ui, SOUTH, PointerPhase::Move);
    mouse(&mut ui, SOUTH, PointerPhase::Up);
    let check = |events: &[UiEvent]| {
        assert!(!events.is_empty());
        for event in events {
            assert!(
                matches!(event, UiEvent::Write { key, value: WriteValue::Point(_) } if key == "second"),
                "{event:?}"
            );
        }
    };
    #[cfg(feature = "capture")]
    {
        let compiled = fixture.compile(ArtBackend::Iced).unwrap();
        let mut iced = Immediate::mount(
            fixture.panel.clone(),
            &compiled,
            &fixture.panel.skin,
            (WIDTH, HEIGHT),
        );
        iced.press_at(CENTER);
        iced.hover_at(SOUTH);
        iced.release_at(SOUTH);
        check(&iced.app().events);
    }
    check(&ui.app().events);
}

#[kithara::test(timeout(Long))]
#[case("Row")]
#[case("Column")]
fn adaptive_container_dispatches_its_own_step(#[case] group: &str) {
    let fixture = adaptive_node(
        &format!(
            r#"{group}(id:"go",size:(w:Fill,h:Fill),pad:0.0,gap:0.0,
        write:Command(id:"TARGET"),children:[Spacer(id:"face",size:(w:Fill,h:Fill))])"#
        ),
        ValueKind::Scalar,
    );
    let mut ui = fixture.mount();
    ui.render().unwrap();
    mouse(&mut ui, CENTER, PointerPhase::Move);
    ui.input(Input::Wheel(Scroll::Lines { x: 0.0, y: -1.0 }));
    let check = |events: &[UiEvent]| {
        assert!(
            matches!(events, [UiEvent::Write { key, value: WriteValue::Step(_) }] if key == "second"),
            "{events:?}"
        );
    };
    check(&ui.app().events);
    #[cfg(feature = "capture")]
    {
        let compiled = fixture.compile(ArtBackend::Iced).unwrap();
        let mut iced = Immediate::mount(
            fixture.panel.clone(),
            &compiled,
            &fixture.panel.skin,
            (WIDTH, HEIGHT),
        );
        iced.wheel_at(CENTER, -1.0);
        check(&iced.app().events);
    }
}

#[kithara::test(timeout(Long), cfg(feature = "capture"))]
#[case::pointer_only(false)]
#[case::button(true)]
fn illustrated_pressable_keyboard_activation(#[case] button: bool) {
    let mut fixture = Fixture::new();
    let role = if button {
        r#"button:(name:"Launch"),"#
    } else {
        ""
    };
    fixture.root(&format!(
        r#"Pressable(id:"go",label:"Go",press:Command(id:"switch"),{role}
        art:(normal:Icon(Play)),child:Spacer(id:"face",size:Some((w:Fill,h:Fill))))"#
    ));
    let compiled = fixture.compile(ArtBackend::Iced).unwrap();
    let mut iced = Immediate::mount(
        fixture.panel.clone(),
        &compiled,
        &fixture.panel.skin,
        (WIDTH, HEIGHT),
    );
    let retained = fixture.compile(ArtBackend::Vello).unwrap();
    let mut root = fixture.retained(&retained);
    root.handle_window_event(WindowEvent::EnableAccessTree)
        .unwrap();
    press_south(&mut root);
    root.handle_pointer_event(PointerEvent::Up(south_button()))
        .unwrap();
    let update = root.redraw().unwrap().1.unwrap();
    let focused = update.nodes.iter().any(|(id, node)| {
        *id == update.focus && node.label() == Some(if button { "Launch" } else { "Go" })
    });
    assert_eq!(root.take_actions().len(), 1);
    assert!(iced.click_at(SOUTH));
    assert_eq!(iced.app().events.len(), 1);
    for (key, named, code) in [
        (Key::Enter, Named::Enter, Code::Enter),
        (Key::Space, Named::Space, Code::Space),
    ] {
        for (modifiers, flags, plain) in [
            (Modifiers::default(), keyboard::Modifiers::empty(), true),
            (
                Modifiers::new(true, false, false, false),
                keyboard::Modifiers::ALT,
                false,
            ),
            (
                Modifiers::new(false, true, false, false),
                keyboard::Modifiers::CTRL,
                false,
            ),
            (
                Modifiers::new(false, false, true, false),
                keyboard::Modifiers::LOGO,
                false,
            ),
            (
                Modifiers::new(false, false, false, true),
                keyboard::Modifiers::SHIFT,
                true,
            ),
        ] {
            for (repeat, first) in [(true, false), (false, true), (false, false)] {
                let mut event = masonry_text_event(Input::KeyPressed {
                    key,
                    modifiers,
                    text: None,
                })
                .unwrap();
                if let TextEvent::Keyboard(event) = &mut event {
                    event.repeat = repeat;
                }
                root.handle_text_event(event).unwrap();
                let before = iced.app().events.len();
                iced.play(
                    iced::Point::new(SOUTH.x, SOUTH.y),
                    &iced::Event::Keyboard(keyboard::Event::KeyPressed {
                        key: keyboard::Key::Named(named),
                        modified_key: keyboard::Key::Named(named),
                        physical_key: keyboard::key::Physical::Code(code),
                        location: keyboard::Location::Standard,
                        modifiers: flags,
                        text: None,
                        repeat,
                    }),
                );
                let expected = usize::from(button && plain && first);
                assert_eq!(
                    (root.take_actions().len(), iced.app().events.len() - before),
                    (expected, expected),
                    "{key:?} {flags:?} repeat={repeat} first={first}"
                );
            }
            root.handle_text_event(
                masonry_text_event(Input::KeyReleased { key, modifiers }).unwrap(),
            )
            .unwrap();
            iced.play(
                iced::Point::new(SOUTH.x, SOUTH.y),
                &iced::Event::Keyboard(keyboard::Event::KeyReleased {
                    key: keyboard::Key::Named(named),
                    modified_key: keyboard::Key::Named(named),
                    physical_key: keyboard::key::Physical::Code(code),
                    location: keyboard::Location::Standard,
                    modifiers: flags,
                }),
            );
        }
    }
    assert_eq!(focused, button);
}

#[kithara::test(timeout(Long), cfg(feature = "capture"))]
#[case::button_enter(Key::Enter, Named::Enter, Code::Enter, false)]
#[case::button_space(Key::Space, Named::Space, Code::Space, false)]
#[case::pointer_enter(Key::Enter, Named::Enter, Code::Enter, true)]
#[case::pointer_space(Key::Space, Named::Space, Code::Space, true)]
fn illustrated_pressable_accepts_a_fresh_press_after_blur(
    #[case] key: Key,
    #[case] named: Named,
    #[case] code: Code,
    #[case] pointer_only: bool,
) {
    let mut fixture = Fixture::new();
    let sibling = if pointer_only {
        r#"Pressable(id:"other",press:Command(id:"switch"),child:Spacer(id:"target",size:Some((w:Fill,h:Fixed(24.0)))))"#
    } else {
        r#"Button(id:"other",label:"Other",size:(w:Fill,h:Fixed(24.0)),write:Command(id:"switch"))"#
    };
    let column = format!(
        r#"Column(size:(w:Fill,h:Fill),pad:0.0,gap:0.0,children:[
        {sibling},
        Pressable(id:"go",label:"Go",press:Command(id:"switch"),button:(name:"Go"),
        art:(normal:Icon(Play)),child:Spacer(id:"face",size:Some((w:Fill,h:Fill))))])"#,
    );
    if pointer_only {
        fixture.root(&format!(
            r#"Stage(id:"stage",size:Some((w:Fill,h:Fill)),children:[{column}])"#
        ));
    } else {
        fixture.root(&column);
    }
    let mut ui = fixture.mount();
    ui.render().unwrap();
    let compiled = fixture.compile(ArtBackend::Iced).unwrap();
    let mut iced = Immediate::mount(
        fixture.panel.clone(),
        &compiled,
        &fixture.panel.skin,
        (WIDTH, HEIGHT),
    );
    let other = Pt { x: 32.0, y: 12.0 };
    let modifiers = Modifiers::default();
    for at in [SOUTH, other, SOUTH] {
        for phase in [PointerPhase::Move, PointerPhase::Down, PointerPhase::Up] {
            mouse(&mut ui, at, phase);
        }
        assert!(iced.click_at(at));
        let before = (ui.app().events.len(), iced.app().events.len());
        if at == other {
            ui.input(Input::KeyReleased { key, modifiers });
            iced.play(
                iced::Point::new(at.x, at.y),
                &iced::Event::Keyboard(keyboard::Event::KeyReleased {
                    key: keyboard::Key::Named(named),
                    modified_key: keyboard::Key::Named(named),
                    physical_key: keyboard::key::Physical::Code(code),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                }),
            );
        }
        ui.input(Input::KeyPressed {
            key,
            text: None,
            modifiers,
        });
        iced.key_down_at(at, keyboard::Key::Named(named), code);
        assert_eq!(
            (
                ui.app().events.len() - before.0,
                iced.app().events.len() - before.1
            ),
            if at == other { (0, 0) } else { (1, 1) },
            "{key:?} after {before:?}"
        );
    }
}

#[kithara::test(timeout(Long), cfg(feature = "capture"))]
#[case::cancel(false)]
#[case::keyboard(true)]
fn illustrated_pressable_breaks_the_click_sequence(#[case] keyboard: bool) {
    let mut fixture = Fixture::new();
    fixture.endpoints.insert(
        EndpointCategory::Command,
        "reset",
        EndpointDesc::new(ValueKind::Trigger),
    );
    fixture.root(
        r#"Pressable(id:"go",label:"Go",button:(name:"Launch"),
        press:Command(id:"switch"),double:Command(id:"reset"),
        art:(normal:Icon(Play)),child:Spacer(id:"face",size:Some((w:Fill,h:Fill))))"#,
    );
    let compiled = fixture.compile(ArtBackend::Iced).unwrap();
    let mut ui = Immediate::mount(
        fixture.panel.clone(),
        &compiled,
        &fixture.panel.skin,
        (WIDTH, HEIGHT),
    );
    if keyboard {
        assert!(ui.click_at(SOUTH));
        assert!(ui.key_at(SOUTH, keyboard::Key::Named(Named::Enter), Code::Enter));
    } else {
        assert!(ui.finger_at(1, PointerPhase::Down, SOUTH));
        ui.finger_at(1, PointerPhase::Cancel, SOUTH);
    }
    assert!(ui.click_at(SOUTH));
    assert_eq!(ui.app().events.len(), if keyboard { 3 } else { 2 });
    assert!(ui.app().events.iter().all(|event| matches!(
        event, UiEvent::Write { key, value: WriteValue::Trigger } if key == "switch"
    )));
}
