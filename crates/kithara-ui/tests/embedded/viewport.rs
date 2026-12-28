use std::{cell::RefCell, rc::Rc};

use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Config, Handled, RenderRootSignal, RunError, Ui},
    builtin,
    draw::{DrawListBuilder, Pt, Rect, Rgba},
    error::UiDocError,
    interact::{
        Hit, Input, Key, Modifiers, Outcome, PointerId, PointerOwnership, PointerPhase, Scroll,
        mouse,
    },
    layout::{GeometryError, Insets},
    module::IconName,
    registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
    render::{
        CustomSkin, ReadValue, Reads, Skin, StereoLevels, TreeRow, UiEvent, WindowCommand,
        WriteValue,
        custom::{CustomKinds, CustomWidget, Size2, SizeLimits, TextMeasurer},
    },
    skin::ScrollStyle,
    source::MemResolver,
};
#[cfg(any(feature = "capture", feature = "capture-masonry"))]
use {kithara_ui::capture::Offscreen, vello::peniko::Color};

const CASES: [(&str, f32, f32); 8] = [
    ("disk", 50.0, 50.0),
    ("disk", 60.0, 50.0),
    ("base", 62.0, 50.0),
    ("path", 20.0, 20.0),
    ("east", 70.0, 50.0),
    ("south", 50.0, 80.0),
    ("path", 90.0, 50.0),
    ("base", 2.0, 2.0),
];

const SAFE: Insets = Insets::new(20.0, 0.0, 10.0, 0.0);

fn keyboard(bottom: f32) -> Insets {
    Insets::new(0.0, 0.0, bottom, 0.0)
}

#[derive(Default)]
struct Page {
    skin: Option<Skin>,
    actions: Vec<String>,
    values: Vec<f64>,
    phase: f64,
}

impl Reads for Page {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        match endpoint {
            "fixture.reverse" => Some(ReadValue::Scalar(1.0 - self.phase)),
            "fixture.phase" => Some(ReadValue::Scalar(self.phase)),
            "fixture.flag" => Some(ReadValue::Bool(false)),
            "fixture.level" => Some(ReadValue::Scalar(0.5)),
            "player.output.levels" => Some(ReadValue::Stereo(StereoLevels {
                l: 0.3,
                r: 0.7,
                volume: 0.5,
            })),
            "fixture.query" => Some(ReadValue::Text("")),
            "fixture.tracks" => Some(ReadValue::Table(&super::TRACKS)),
            "fixture.tree" => Some(ReadValue::Tree(
                &[TreeRow {
                    label: "Folder",
                    count: None,
                    expanded: None,
                    page: true,
                    icon: IconName::Folder,
                    muted: false,
                    selected: false,
                    depth: 0,
                }; 8],
            )),
            _ => None,
        }
    }
}

impl App for Page {
    fn document(&self) -> &str {
        "one.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        self.skin.as_ref().unwrap_or_else(|| super::skin())
    }

    fn tick(&mut self) {
        self.phase = 1.0;
    }

    fn update(&mut self, event: UiEvent) {
        if let UiEvent::Write { key, value } = event {
            if let WriteValue::Scalar(scalar) = value {
                self.values.push(scalar);
            }
            self.actions.push(key);
        }
    }
}

type Trace = Rc<RefCell<Vec<(&'static str, PointerPhase, Option<Pt>)>>>;

struct Pad {
    id: &'static str,
    trace: Trace,
}

impl CustomWidget for Pad {
    type Action = &'static str;

    fn input(&mut self, input: Input<'_>, hit: Hit) -> Outcome<Self::Action> {
        let Input::Pointer(pointer) = input else {
            return Outcome::IGNORED;
        };
        self.trace
            .borrow_mut()
            .push((self.id, pointer.phase, hit.at()));
        match pointer.phase {
            PointerPhase::Down => Outcome::set(self.id).with_ownership(PointerOwnership::Claim),
            PointerPhase::Up | PointerPhase::Cancel => {
                Outcome::captured().with_ownership(PointerOwnership::Release)
            }
            _ => Outcome::captured(),
        }
    }

    fn measure(&mut self, _: &mut TextMeasurer<'_>, _: SizeLimits) -> Size2 {
        Size2::new(100.0, 100.0)
    }

    fn paint(
        &mut self,
        list: &mut DrawListBuilder,
        _: &mut TextMeasurer<'_>,
        _: Rect,
        _: &CustomSkin,
    ) {
        if self.id == "sheet" {
            list.fill_rect(
                Rect {
                    x: -40.0,
                    y: -40.0,
                    w: 280.0,
                    h: 180.0,
                },
                Rgba {
                    r: 1.0,
                    g: 0.0,
                    b: 0.0,
                    a: 1.0,
                },
            );
        }
    }
}

struct Fixture {
    resolver: MemResolver,
    endpoints: MapEndpoints,
    kinds: CustomKinds,
    trace: Trace,
}

impl Fixture {
    fn new(engine: bool) -> Self {
        Self::layers(engine.then_some("VuStereo"))
    }

    fn animated(engine: bool) -> Self {
        let mut fixture = Self::new(engine);
        for (category, key) in [
            (EndpointCategory::Model, "fixture.phase"),
            (EndpointCategory::Model, "fixture.reverse"),
            (EndpointCategory::Model, "fixture.level"),
            (EndpointCategory::Parameter, "fixture.level"),
        ] {
            fixture
                .endpoints
                .insert(category, key, EndpointDesc::new(ValueKind::Scalar));
        }
        fixture
    }

    fn assert_release(&self, id: &str) {
        let trace = self.trace.borrow();
        assert_eq!(trace.len(), 2);
        assert_eq!((trace[0].0, trace[0].1), (id, PointerPhase::Down));
        assert_eq!((trace[1].0, trace[1].1), (id, PointerPhase::Up));
    }

    fn layers(meter: Option<&str>) -> Self {
        const LAYERS: [(&str, &str); 5] = [
            ("base", "Rect(x:0.0, y:0.0, w:100.0, h:100.0)"),
            ("disk", "Disk(center:(50.0,50.0), radius:10.0)"),
            (
                "path",
                r#"Path(rule:EvenOdd, data:"M5 5 H95 V95 H5 Z M35 35 H65 V65 H35 Z")"#,
            ),
            (
                "south",
                "AnnularSector(center:(50.0,50.0), inner:20.0, outer:40.0, start:90.0, end:180.0)",
            ),
            (
                "east",
                "AnnularSector(center:(50.0,50.0), inner:20.0, outer:40.0, start:0.0, end:90.0)",
            ),
        ];

        let (mut endpoints, mut resolver) = super::documents();
        endpoints.insert(
            EndpointCategory::Telemetry,
            "player.output.levels",
            EndpointDesc::new(ValueKind::Stereo),
        );
        let trace = Trace::default();
        let mut kinds = CustomKinds::default();
        let mut layers = String::new();
        for (id, shape) in LAYERS.into_iter().chain([("sheet", "")]) {
            let events = Rc::clone(&trace);
            kinds = kinds.with(
                id,
                move || Pad {
                    id,
                    trace: Rc::clone(&events),
                },
                |key| UiEvent::Write {
                    key: format!("fixture.{key}"),
                    value: WriteValue::Trigger,
                },
            );
            if id == "sheet" {
                layers.push_str(r#"Object(id:"cover", decorative:true, child:Stage(id:"cover-stage", size:(w:Fill,h:Fill), children:[
                    Custom(id:"sheet", kind:"sheet", size:(w:Fill,h:Fill))
                ]))"#);
                continue;
            }
            endpoints.insert(
                EndpointCategory::Command,
                &format!("fixture.{id}"),
                EndpointDesc::new(ValueKind::Trigger),
            );
            let size = "(w:Fixed(100.0), h:Fixed(100.0))";
            let child = meter.map_or_else(
                || format!(r#"Custom(id:"{id}", kind:"{id}", size:{size})"#),
                |meter| {
                    endpoints.insert(
                        EndpointCategory::Parameter,
                        &format!("fixture.{id}"),
                        EndpointDesc::new(ValueKind::Scalar),
                    );
                    format!(
                        r#"{meter}(id:"{id}", size:{size}, read:Telemetry(id:"player.output.levels"), write:Parameter(id:"fixture.{id}"))"#
                    )
                },
            );
            layers.push_str(&format!(
                r#"Object(id:"move-{id}", transform:(position:(50.0,0.0)),
                child:Object(id:"turn-{id}", transform:(anchor:(50.0,50.0), rotation:90.0),
                hit_region:{shape}, child:{child})),"#
            ));
        }
        resolver.insert(
            "one.klayout.ron",
            r#"(schema:"kithara.layout", version:1, id:"demo",
            viewport:(design_size:(200.0,100.0), fit:Contain),
            root:Module(instance:"demo", source:"one.kmodule.ron", size:(w:Fill,h:Fill)))"#,
        );
        resolver.insert(
            "one.kmodule.ron",
            &format!(
                r#"(schema:"kithara.module", version:1, id:"gallery-knobs", chrome:Plain,
            root:Stage(id:"stage", size:(w:Fill,h:Fill), children:[{layers}]))"#
            ),
        );
        Self {
            resolver,
            endpoints,
            kinds,
            trace,
        }
    }

    fn mount(&self, scale: u32) -> Ui<'_, Page> {
        let mut ui = self
            .start(scale)
            .unwrap_or_else(|error| panic!("mount viewport: {error}"));
        ui.set_insets(SAFE, keyboard(80.0))
            .unwrap_or_else(|error| panic!("apply insets: {error}"));
        present(&mut ui);
        ui
    }

    fn start(&self, scale: u32) -> Result<Ui<'_, Page>, RunError> {
        self.start_page(scale, Page::default())
    }

    fn start_page(&self, scale: u32, page: Page) -> Result<Ui<'_, Page>, RunError> {
        Ui::new(
            page,
            Config::builder()
                .endpoints(&self.endpoints)
                .resolver(&self.resolver)
                .text(builtin::text_doc())
                .kinds(&self.kinds)
                .build(),
            (500 * scale, 400 * scale),
            f64::from(scale),
        )
    }
}

fn present(ui: &mut Ui<'_, Page>) {
    ui.render()
        .unwrap_or_else(|error| panic!("render viewport: {error}"));
    ui.complete_frame();
}

fn window(x: f32, y: f32) -> Pt {
    Pt {
        x: (150.0 - y) * 2.5,
        y: 45.0 + x * 2.5,
    }
}

fn send(ui: &mut Ui<'_, Page>, phase: PointerPhase, at: Pt) -> Handled {
    ui.input(Input::Pointer(mouse(phase, Some(at))))
}

fn close(at: Pt, x: f32, y: f32) {
    assert!(
        (at.x - x).abs() < 0.0001 && (at.y - y).abs() < 0.0001,
        "{at:?} vs {x},{y}"
    );
}

#[kithara::test]
fn both_routes_select_the_same_local_target_before_capture() {
    for scale in [2, 4] {
        let mut retained = Vec::<Pt>::new();
        for meter in [None, Some("VuStereo"), Some("VuVertical")] {
            let fixture = Fixture::layers(meter);
            let mut ui = fixture.mount(scale);
            assert_eq!(
                ui.rect_of("demo/sheet"),
                Some(Rect {
                    x: 0.0,
                    y: 45.0,
                    w: 500.0,
                    h: 250.0
                })
            );
            assert_eq!(
                ui.layout_geometry().viewport,
                ui.rect_of("demo/sheet").unwrap()
            );
            assert_eq!(
                send(&mut ui, PointerPhase::Down, Pt { x: 250.0, y: 30.0 }),
                Handled::No
            );
            for (index, (owner, x, y)) in CASES.into_iter().enumerate() {
                let at = window(x, y);
                let path = format!("demo/{owner}");
                close(ui.local_point(&path, at).unwrap(), x, y);
                assert_eq!(send(&mut ui, PointerPhase::Down, at), Handled::Yes);
                send(&mut ui, PointerPhase::Up, at);
                assert_eq!(
                    ui.app().actions.len(),
                    index + 1,
                    "{meter:?} {scale} {owner}"
                );
                assert_eq!(ui.app().actions[index], format!("fixture.{owner}"));
            }
            if let Some(meter) = meter {
                assert_eq!(ui.app().values.len(), CASES.len());
                for (&value, point) in ui.app().values.iter().zip(&retained) {
                    let (actual, expected) = if meter == "VuStereo" {
                        (value * 100.0, point.x)
                    } else {
                        ((1.0 - value) * 100.0, point.y)
                    };
                    assert!(
                        (actual - f64::from(expected)).abs() < 0.0001,
                        "{meter} at {scale}x: {actual} vs {point:?}"
                    );
                }
            } else {
                for (id, phase, point) in fixture.trace.borrow().iter() {
                    if *phase == PointerPhase::Down {
                        let (owner, x, y) = CASES[retained.len()];
                        assert_eq!(*id, owner);
                        close(point.unwrap(), x, y);
                        retained.push(point.unwrap());
                    }
                }
                assert_eq!(retained.len(), CASES.len());
            }
            present(&mut ui);
            assert!(!ui.needs_frame());
        }
    }
}

#[kithara::test]
fn a_captured_contact_crosses_a_hole_and_releases_outside_the_clip() {
    let fixture = Fixture::new(false);
    let mut ui = fixture.mount(2);
    send(&mut ui, PointerPhase::Down, window(20.0, 20.0));
    send(&mut ui, PointerPhase::Move, window(50.0, 50.0));
    send(&mut ui, PointerPhase::Up, Pt { x: 250.0, y: 1.0 });
    let trace = fixture.trace.borrow();
    assert_eq!(trace.len(), 3);
    for ((id, phase, _), expected) in
        trace
            .iter()
            .zip([PointerPhase::Down, PointerPhase::Move, PointerPhase::Up])
    {
        assert_eq!((*id, *phase), ("path", expected));
    }
    close(trace[1].2.unwrap(), 50.0, 50.0);
}

#[kithara::test]
fn occlusion_cancels_once_and_a_late_release_cannot_reach_the_restored_view() {
    let fixture = Fixture::new(false);
    let mut ui = fixture.mount(2);
    let at = window(50.0, 50.0);
    send(&mut ui, PointerPhase::Down, at);
    ui.set_insets(SAFE, keyboard(380.0)).unwrap();
    assert_eq!(
        &*fixture.trace.borrow(),
        &[
            ("disk", PointerPhase::Down, Some(Pt { x: 50.0, y: 50.0 })),
            ("disk", PointerPhase::Cancel, None)
        ]
    );
    present(&mut ui);
    assert_eq!(send(&mut ui, PointerPhase::Down, at), Handled::No);
    ui.set_insets(SAFE, keyboard(80.0)).unwrap();
    present(&mut ui);
    send(&mut ui, PointerPhase::Up, at);
    assert_eq!(fixture.trace.borrow().len(), 2);
    send(&mut ui, PointerPhase::Down, at);
    assert_eq!(ui.app().actions.len(), 2);
}

#[kithara::test]
fn invalid_fields_are_refused_before_mount() {
    let mut fixture = Fixture::new(false);
    assert!(matches!(
        fixture.start(0),
        Err(RunError::Geometry(GeometryError {
            field: "device_scale",
            ..
        }))
    ));
    for (node, field) in [
        (
            r#"Object(id:"a", child:Object(id:"b", transform:(scale:(0.0,1.0)), child:Spacer(id:"leaf")))"#,
            "transform.scale.x",
        ),
        (
            r#"Object(id:"a", hit_region:Disk(center:(0.0,0.0),radius:NaN), child:Spacer(id:"leaf"))"#,
            "hit_region.radius",
        ),
    ] {
        fixture.resolver.insert(
            "one.kmodule.ron",
            &format!(r#"(schema:"kithara.module",version:1,id:"plain",chrome:Plain,root:{node})"#),
        );
        assert!(
            matches!(fixture.start(2),Err(RunError::Document(UiDocError::Geometry{source,..})) if source.field == field)
        );
    }
    fixture.resolver.insert(
        "one.kmodule.ron",
        r#"(schema:"kithara.module",version:1,id:"plain",chrome:Plain,
        root:Object(id:"outer",transform:(scale:(1e-25,1.0)),
            child:Object(id:"inner",transform:(scale:(1e-25,1.0)),
            child:Custom(id:"base",kind:"base",size:(w:Fill,h:Fill)))))"#,
    );
    assert!(matches!(
        fixture.start(2),
        Err(RunError::Geometry(GeometryError {
            field: "transform",
            ..
        }))
    ));
    fixture.resolver.insert("one.klayout.ron",r#"(schema:"kithara.layout",version:1,id:"bad",viewport:(design_size:(0.0,100.0)),root:Module(instance:"demo",source:"one.kmodule.ron"))"#);
    assert!(
        matches!(fixture.start(2),Err(RunError::Document(UiDocError::Geometry{source,..})) if source.field == "design_size.width")
    );
}

#[kithara::test(
    timeout(Long),
    cfg(any(feature = "capture", feature = "capture-masonry"))
)]
fn both_routes_clip_the_same_physical_pixels_after_occlusion() {
    let red = [255, 0, 0, 255];
    let blue = [0, 0, 255, 255];
    for scale in [2_u32, 4] {
        let width = 500 * scale;
        let mut target = Offscreen::new(width, 400 * scale).unwrap();
        let mut rgba = Vec::new();
        for engine in [false, true] {
            let fixture = Fixture::new(engine);
            let mut ui = fixture.mount(scale);
            for (bottom, left, top, right, low) in
                [(80.0, 0, 45, 500, 295), (140.0, 10, 20, 490, 260)]
            {
                ui.set_insets(SAFE, keyboard(bottom)).unwrap();
                let frame = ui.render().unwrap();
                target
                    .rasterise(
                        &frame,
                        f64::from(scale),
                        Color::from_rgba8(0, 0, 255, 255),
                        &mut rgba,
                    )
                    .unwrap();
                ui.complete_frame();
                let pixel = |x: u32, y: u32| {
                    let i = usize::try_from((y * width + x) * 4).unwrap();
                    &rgba[i..i + 4]
                };
                let mid = width / 2;
                assert_eq!(pixel(mid, top * scale - 1), blue);
                assert_eq!(pixel(mid, top * scale), red);
                assert_eq!(pixel(mid, low * scale - 1), red);
                assert_eq!(pixel(mid, low * scale), blue);
                if left > 0 {
                    assert_eq!(pixel(left * scale - 1, 100 * scale), blue);
                    assert_eq!(pixel(left * scale, 100 * scale), red);
                    assert_eq!(pixel(right * scale - 1, 100 * scale), red);
                    assert_eq!(pixel(right * scale, 100 * scale), blue);
                }
                assert!(!ui.needs_frame());
            }
            ui.set_insets(SAFE, keyboard(380.0)).unwrap();
            let frame = ui.render().unwrap();
            target
                .rasterise(
                    &frame,
                    f64::from(scale),
                    Color::from_rgba8(0, 0, 255, 255),
                    &mut rgba,
                )
                .unwrap();
            let (pixels, rest) = rgba.as_chunks::<4>();
            assert!(rest.is_empty());
            assert!(pixels.iter().all(|pixel| *pixel == blue));
        }
    }
}

#[kithara::test]
fn a_singular_frame_preserves_the_last_valid_map_and_capture() {
    let mut fixture = Fixture::animated(false);
    let track =
        r#"transform:(scale:(1e-25,1.0)),to:(scale:(1.0,1.0)),phase:Model(id:"fixture.reverse")"#;
    fixture.resolver.insert(
        "one.kmodule.ron",
        &format!(
            r#"(schema:"kithara.module",version:1,id:"plain",chrome:Plain,
        root:Object(id:"outer",{track},child:Object(id:"inner",{track},
            child:Custom(id:"base",kind:"base",size:(w:Fill,h:Fill)))))"#
        ),
    );
    let mut ui = fixture.mount(2);
    let at = window(50.0, 50.0);
    let before = ui.rect_of("demo/base").unwrap();
    assert_eq!(send(&mut ui, PointerPhase::Down, at), Handled::Yes);
    ui.frame(Duration::from_millis(16));
    assert_eq!(ui.rect_of("demo/base"), Some(before));
    send(&mut ui, PointerPhase::Up, at);
    fixture.assert_release("base");
}

#[kithara::test]
#[case::retained(false, true)]
#[case::engine(true, true)]
#[case::sibling(false, false)]
fn only_an_ancestor_mask_cancels_a_stationary_leaf(#[case] engine: bool, #[case] ancestor: bool) {
    let mut fixture = Fixture::animated(engine);
    let leaf = if engine {
        r#"Fader(id:"level",size:(w:Fixed(100.0),h:Fixed(100.0)),read:Model(id:"fixture.level"),write:Parameter(id:"fixture.level"))"#
    } else {
        r#"Custom(id:"level",kind:"disk",size:(w:Fixed(100.0),h:Fixed(100.0)))"#
    };
    let mask = |child: &str| {
        format!(
            r#"Object(id:"mask",to:(position:(10.0,0.0)),phase:Model(id:"fixture.phase"),
        hit_region:Rect(x:0.0,y:0.0,w:100.0,h:100.0),child:{child})"#
        )
    };
    let children = if ancestor {
        mask(&format!(
            r#"Object(id:"counter",to:(position:(-10.0,0.0)),phase:Model(id:"fixture.phase"),child:{leaf})"#
        ))
    } else {
        format!("{},{leaf}", mask(r#"Spacer(id:"other")"#))
    };
    fixture.resolver.insert(
        "one.kmodule.ron",
        &format!(
            r#"(schema:"kithara.module",version:1,id:"gallery-knobs",chrome:Plain,
        root:Stage(id:"stage",size:(w:Fill,h:Fill),children:[{children}]))"#
        ),
    );
    let mut ui = fixture.mount(2);
    let mut at = Pt { x: 125.0, y: 120.0 };
    if engine {
        assert_eq!(send(&mut ui, PointerPhase::Down, at), Handled::No);
        send(&mut ui, PointerPhase::Up, at);
        assert!(ui.app().actions.is_empty());
        at = Pt { x: 187.5, y: 170.0 };
        close(ui.local_point("demo/level", at).unwrap(), 75.0, 50.0);
    }
    let before = ui.rect_of("demo/level").unwrap();
    assert_eq!(send(&mut ui, PointerPhase::Down, at), Handled::Yes);
    assert_eq!(ui.app().actions.len(), 1);
    ui.frame(Duration::from_millis(16));
    assert_eq!(ui.rect_of("demo/level"), Some(before));
    if !ancestor {
        send(&mut ui, PointerPhase::Up, at);
        fixture.assert_release("disk");
        return;
    }
    if !engine {
        assert!(matches!(
            fixture.trace.borrow().as_slice(),
            [
                ("disk", PointerPhase::Down, _),
                ("disk", PointerPhase::Cancel, None)
            ]
        ));
    }
    send(&mut ui, PointerPhase::Move, Pt { x: 210.0, y: 225.0 });
    send(&mut ui, PointerPhase::Up, at);
    assert_eq!(ui.app().actions.len(), 1);
}

#[kithara::test]
fn the_engine_tracks_a_rotated_drag_through_a_hole_until_the_fit_changes() {
    let mut fixture = Fixture::animated(true);
    fixture.resolver.insert("one.kmodule.ron",r#"(schema:"kithara.module",version:1,id:"gallery-knobs",chrome:Plain,
        root:Stage(id:"stage",size:(w:Fill,h:Fill),children:[
            Object(id:"rotated", transform:(position:(50.0,0.0),anchor:(50.0,50.0),rotation:90.0),
                hit_region:Path(data:"M0 0 H100 V100 H0 Z M35 35 H65 V65 H35 Z",rule:EvenOdd),
                child:Fader(id:"level",size:(w:Fixed(100.0),h:Fixed(100.0)),read:Model(id:"fixture.level"),write:Parameter(id:"fixture.level")))
        ]))"#);
    let mut ui = fixture.mount(2);
    let center = window(50.0, 50.0);
    assert_eq!(send(&mut ui, PointerPhase::Down, center), Handled::No);
    assert_eq!(
        send(&mut ui, PointerPhase::Down, window(75.0, 50.0)),
        Handled::Yes
    );
    assert_eq!(send(&mut ui, PointerPhase::Move, center), Handled::Yes);
    assert!(
        matches!(ui.app().values.as_slice(), [first,mid] if *first > 0.7 && (*mid-0.5).abs() < 0.0001)
    );
    ui.set_insets(SAFE, keyboard(140.0)).unwrap();
    present(&mut ui);
    send(&mut ui, PointerPhase::Move, window(20.0, 50.0));
    send(&mut ui, PointerPhase::Up, center);
    assert_eq!(ui.app().values.len(), 2);
}

#[kithara::test]
fn an_invalid_or_unchanged_inset_does_not_replace_the_map() {
    let fixture = Fixture::new(false);
    let mut ui = fixture.mount(2);
    let at = window(50.0, 50.0);
    send(&mut ui, PointerPhase::Down, at);
    ui.set_insets(Insets::new(20.0, 0.0, 15.0, 0.0), keyboard(80.0))
        .unwrap();
    assert!(matches!(
        ui.set_insets(SAFE, keyboard(f32::NAN)),
        Err(RunError::Geometry(GeometryError {
            field: "keyboard.bottom",
            ..
        }))
    ));
    assert!(matches!(
        ui.try_resize((1000, 800), -1.0),
        Err(RunError::Geometry(GeometryError {
            field: "device_scale",
            ..
        }))
    ));
    send(&mut ui, PointerPhase::Up, at);
    fixture.assert_release("disk");
}

fn caret(ui: &mut Ui<'_, Page>) -> [f64; 4] {
    ui.take_platform_signals()
        .into_iter()
        .rev()
        .find_map(|signal| {
            if let RenderRootSignal::ImeMoved(at, size) = signal {
                Some([at.x, at.y, size.width, size.height])
            } else {
                None
            }
        })
        .unwrap_or_else(|| panic!("no caret signal"))
}

#[kithara::test]
fn the_focused_caret_tracks_the_displayed_fit_without_another_press() {
    let mut fixture = Fixture::new(true);
    fixture.resolver.insert(
        "one.kmodule.ron",
        r#"(schema:"kithara.module",version:1,id:"gallery-knobs",chrome:Plain,
        root:Tree(id:"tree",size:(w:Fill,h:Fill),read:Model(id:"fixture.tree"),
            query:Model(id:"fixture.query"),write_query:Command(id:"fixture.query")))"#,
    );
    for dpi in [2, 4] {
        let mut ui = fixture.mount(dpi);
        let at = Pt {
            x: (super::skin().tree.search_icon_width + 10.0) * 2.5,
            y: 45.0 + super::skin().tree.search_height * 1.25,
        };
        for phase in [PointerPhase::Move, PointerPhase::Down, PointerPhase::Up] {
            send(&mut ui, phase, at);
        }
        assert!(ui.editing_text());
        let [x, y, w, h] = caret(&mut ui);
        assert!(w < 10.0 && h > 0.0 && h < 250.0);
        ui.set_insets(SAFE, keyboard(140.0)).unwrap();
        present(&mut ui);
        let ratio = 2.4 / 2.5;
        for (now, expected) in caret(&mut ui).into_iter().zip([
            10.0 + x * ratio,
            20.0 + (y - 45.0) * ratio,
            w * ratio,
            h * ratio,
        ]) {
            assert!((now - expected).abs() < 0.001, "{now} vs {expected}");
        }
    }
}

#[kithara::test]
fn a_resize_validates_the_new_surface_before_replacing_a_held_map() {
    let fixture = Fixture::new(false);
    let mut ui = fixture.mount(2);
    let at = window(50.0, 50.0);
    let bounds = ui.rect_of("demo/disk");
    send(&mut ui, PointerPhase::Down, at);
    assert!(matches!(
        ui.try_resize((1000, 800), f64::MIN_POSITIVE),
        Err(RunError::Geometry(_))
    ));
    assert_eq!(fixture.trace.borrow().len(), 1);
    assert_eq!(ui.rect_of("demo/disk"), bounds);
    ui.try_resize((2000, 1600), 4.0).unwrap();
    present(&mut ui);
    assert_eq!(ui.rect_of("demo/disk"), bounds);
    assert!(matches!(
        fixture.trace.borrow().as_slice(),
        [
            ("disk", PointerPhase::Down, _),
            ("disk", PointerPhase::Cancel, None)
        ]
    ));
    send(&mut ui, PointerPhase::Up, at);
    assert_eq!(fixture.trace.borrow().len(), 2);
}

#[kithara::test]
fn an_ancestor_scroll_clip_filters_both_routes() {
    for engine in [false, true] {
        let mut fixture = Fixture::new(engine);
        let pad = if engine {
            r#"Chip(id:"disk", label:"X", size:(w:Fill,h:Fixed(100.0)), read:Model(id:"fixture.flag"), write:Command(id:"fixture.disk"))"#
        } else {
            r#"Custom(id:"disk",kind:"disk",size:(w:Fill,h:Fixed(100.0)))"#
        };
        fixture.resolver.insert(
            "one.kmodule.ron",
            &format!(
                r#"(schema:"kithara.module",version:1,id:"gallery-knobs",chrome:Plain,
            root:Stage(id:"stack",size:(w:Fill,h:Fill),children:[
                Custom(id:"base",kind:"base",size:(w:Fill,h:Fill)),
                Scroll(id:"list",size:(w:Fill,h:Fixed(40.0)),child:Column(gap:0.0,pad:0.0,children:[
                    Object(id:"mask",hit_region:Disk(center:(100.0,50.0),radius:48.0),child:{pad})
                ]))
            ]))"#
            ),
        );
        let mut ui = fixture.mount(2);
        for y in [70.0, 30.0] {
            for phase in [PointerPhase::Down, PointerPhase::Up] {
                send(
                    &mut ui,
                    phase,
                    Pt {
                        x: 250.0,
                        y: 45.0 + y * 2.5,
                    },
                );
            }
        }
        assert_eq!(ui.app().actions, ["fixture.base", "fixture.disk"]);
    }
}

#[kithara::test]
fn a_new_finger_holds_its_capture_after_another_contact_was_cancelled() {
    let fixture = Fixture::new(false);
    let mut ui = fixture.mount(2);
    let at = window(50.0, 50.0);
    let finger = |id, phase| {
        let mut pointer = mouse(phase, Some(at));
        pointer.id = PointerId::finger(id);
        Input::Pointer(pointer)
    };
    ui.input(finger(1, PointerPhase::Down));
    ui.set_insets(SAFE, keyboard(380.0)).unwrap();
    ui.set_insets(SAFE, keyboard(80.0)).unwrap();
    present(&mut ui);
    ui.input(finger(2, PointerPhase::Down));
    assert_eq!(ui.input(finger(3, PointerPhase::Down)), Handled::No);
    ui.input(finger(1, PointerPhase::Up));
    ui.input(finger(2, PointerPhase::Up));
    let phases: Vec<_> = fixture
        .trace
        .borrow()
        .iter()
        .map(|(_, phase, _)| *phase)
        .collect();
    assert_eq!(
        phases,
        [
            PointerPhase::Down,
            PointerPhase::Cancel,
            PointerPhase::Down,
            PointerPhase::Up
        ]
    );
}

#[kithara::test]
fn suspension_forgets_a_finger_without_capture() {
    let fixture = Fixture::new(false);
    let mut ui = fixture.mount(2);
    let finger = |id, phase, at| {
        let mut pointer = mouse(phase, Some(at));
        pointer.id = PointerId::finger(id);
        Input::Pointer(pointer)
    };
    let outside = Pt { x: 250.0, y: 30.0 };
    assert_eq!(
        ui.input(finger(1, PointerPhase::Down, outside)),
        Handled::No
    );
    ui.set_insets(SAFE, keyboard(380.0)).unwrap();
    assert_eq!(ui.input(finger(1, PointerPhase::Up, outside)), Handled::No);
    ui.set_insets(SAFE, keyboard(80.0)).unwrap();
    present(&mut ui);
    assert_eq!(
        ui.input(finger(2, PointerPhase::Down, window(50.0, 50.0))),
        Handled::Yes
    );
    assert_eq!(ui.app().actions, ["fixture.disk"]);
}

#[kithara::test]
#[case::retained(false)]
#[case::engine(true)]
fn a_parent_mask_uses_its_own_frame(#[case] engine: bool) {
    let mut fixture = Fixture::new(engine);
    let leaf = if engine {
        r#"Chip(id:"base", label:"X", size:(w:Fixed(40.0),h:Fixed(40.0)), read:Model(id:"fixture.flag"), write:Command(id:"fixture.base"))"#
    } else {
        r#"Custom(id:"base", kind:"base", size:(w:Fixed(40.0),h:Fixed(40.0)))"#
    };
    for (left, expected) in [(0.0, Handled::No), (20.0, Handled::Yes)] {
        fixture.resolver.insert("one.kmodule.ron", &format!(r#"(schema:"kithara.module",version:1,id:"gallery-knobs",chrome:Plain,
            root:Stage(id:"stage",size:(w:Fill,h:Fill),children:[
                Object(id:"outer",hit_region:Rect(x:{left:?},y:0.0,w:10.0,h:10.0),
                child:Object(id:"inner",transform:(position:(20.0,0.0)),hit_region:Rect(x:0.0,y:0.0,w:10.0,h:10.0),child:{leaf}))
            ]))"#));
        let mut ui = fixture.mount(2);
        let at = Pt {
            x: 25.0 * 2.5,
            y: 45.0 + 5.0 * 2.5,
        };
        close(ui.local_point("demo/base", at).unwrap(), 5.0, 5.0);
        assert_eq!(send(&mut ui, PointerPhase::Down, at), expected);
        send(&mut ui, PointerPhase::Up, at);
        assert_eq!(
            ui.app().actions.len(),
            usize::from(expected == Handled::Yes)
        );
    }
}

#[kithara::test]
#[case::drag(r#"WindowDrag(id:"chrome",size:(w:Fill,h:Fill))"#, WindowCommand::Drag)]
#[case::title(
    r#"TitleBar(id:"chrome",label:"Title",size:(w:Fill,h:Fill))"#,
    WindowCommand::Drag
)]
#[case::controls(
    r#"WindowControls(id:"chrome",style:CloseWide,size:(w:Fill,h:Fill))"#,
    WindowCommand::Close
)]
fn window_chrome_respects_the_document_hit(#[case] chrome: &str, #[case] command: WindowCommand) {
    let mut fixture = Fixture::new(false);
    for (policy, active) in [
        ("", true),
        ("decorative:true,", false),
        (
            r#"hit_region:Path(rule:EvenOdd,data:"M0 0 H200 V100 H0 Z M5 5 H195 V95 H5 Z"),"#,
            false,
        ),
    ] {
        let stage = format!(r#"Stage(id:"top",size:(w:Fill,h:Fill),children:[{chrome}])"#);
        for child in [chrome, &stage] {
            fixture.resolver.insert(
                "one.kmodule.ron",
                &format!(
                    r#"(schema:"kithara.module",version:1,id:"plain",chrome:Plain,
                root:Stage(id:"stack", size:(w:Fill,h:Fill),children:[
                    Custom(id:"base",kind:"base",size:(w:Fill,h:Fill)),
                    Object(id:"mask",{policy}child:{child})
                ]))"#
                ),
            );
            let mut ui = fixture.mount(2);
            let at = Pt { x: 17.5, y: 170.0 };
            send(&mut ui, PointerPhase::Down, at);
            send(&mut ui, PointerPhase::Up, at);
            let commands = ui.take_window_commands();
            assert_eq!(
                commands.as_slice(),
                active.then_some(command).as_slice(),
                "{child} {policy}"
            );
            if active {
                assert!(ui.app().actions.is_empty());
            } else {
                assert_eq!(ui.app().actions, ["fixture.base"]);
            }
        }
    }
}

#[kithara::test]
#[case::tree(r#"Tree(id:"rows",size:(w:Fill,h:Fill),read:Model(id:"fixture.tree"))"#)]
#[case::table(r#"Table(id:"rows",size:(w:Fill,h:Fill),read:Model(id:"fixture.tracks"),columns:[(id:"title",label:"Title",style:Primary,width:180.0)])"#)]
fn a_cutout_does_not_hover_rows(#[case] rows: &str) {
    let mut fixture = Fixture::new(true);
    fixture.resolver.insert(
        "one.kmodule.ron",
        &format!(
            r#"(schema:"kithara.module",version:1,id:"gallery-knobs",chrome:Plain,
        root:Object(id:"mask",hit_region:Rect(x:0.0,y:0.0,w:100.0,h:100.0),child:{rows}))"#
        ),
    );
    let mut ui = fixture.mount(2);
    let idle = ui.scene().unwrap().encoding().draw_data.clone();
    for phase in [PointerPhase::Leave, PointerPhase::Cancel] {
        send(&mut ui, PointerPhase::Move, Pt { x: 375.0, y: 170.0 });
        assert!(ui.scene().unwrap().encoding().draw_data == idle);
        send(&mut ui, PointerPhase::Move, Pt { x: 125.0, y: 170.0 });
        assert!(ui.scene().unwrap().encoding().draw_data != idle);
        ui.input(Input::Pointer(mouse(phase, None)));
        assert!(ui.scene().unwrap().encoding().draw_data == idle);
    }
}

fn rack_fixture(policy: &str) -> Fixture {
    let mut fixture = Fixture::new(false);
    fixture.resolver.insert(
        "one.kmodule.ron",
        &format!(r#"(schema:"kithara.module",version:1,id:"plain",chrome:Plain,
        root:Object(id:"mask",{policy}child:Scroll(id:"rack",size:(w:Fill,h:Fill),child:Column(gap:0.0,pad:0.0,children:[
            Custom(id:"base",kind:"base",size:(w:Fill,h:Fixed(100.0))),
            Spacer(id:"rest",size:(w:Fill,h:Fixed(200.0)))
        ]))))"#),
    );
    fixture
}

fn mount_rack(fixture: &Fixture) -> Ui<'_, Page> {
    let mut skin = super::skin().clone();
    skin.scroll.style = ScrollStyle::Rack;
    let mut ui = fixture
        .start_page(
            2,
            Page {
                skin: Some(skin),
                ..Page::default()
            },
        )
        .expect("mount the rack fixture");
    present(&mut ui);
    ui
}

#[kithara::test]
fn cancellation_preserves_the_next_uncaptured_lead_and_wheel_position() {
    let fixture = rack_fixture("");
    let mut ui = mount_rack(&fixture);
    let at = window(50.0, 50.0);
    let outside = Pt { x: 250.0, y: 30.0 };
    let finger = |id, phase, point| {
        let mut pointer = mouse(phase, Some(point));
        pointer.id = PointerId::finger(id);
        Input::Pointer(pointer)
    };
    assert_eq!(ui.input(finger(1, PointerPhase::Down, at)), Handled::Yes);
    ui.set_insets(SAFE, keyboard(380.0)).unwrap();
    ui.set_insets(SAFE, keyboard(80.0)).unwrap();
    present(&mut ui);
    assert_eq!(
        ui.input(finger(2, PointerPhase::Down, outside)),
        Handled::No
    );
    assert_eq!(ui.input(finger(3, PointerPhase::Down, at)), Handled::No);
    ui.input(finger(2, PointerPhase::Up, outside));
    send(&mut ui, PointerPhase::Move, at);
    let before = ui.rect_of("demo/base").unwrap();
    assert_eq!(
        ui.input(Input::Wheel(Scroll::Lines { x: 0.0, y: -1.0 })),
        Handled::Yes
    );
    assert!(ui.rect_of("demo/base").unwrap().y < before.y);
}

#[kithara::test]
#[case::decorative("decorative:true,")]
#[case::hole(
    "hit_region:AnnularSector(center:(100.0,50.0),inner:25.0,outer:45.0,start:0.0,end:180.0),"
)]
fn an_excluded_rack_cannot_take_page_down(#[case] policy: &str) {
    let fixture = rack_fixture(policy);
    let mut ui = mount_rack(&fixture);
    let before = ui.rect_of("demo/base").unwrap();
    let at = Pt {
        x: 250.0,
        y: before.y + 125.0,
    };
    send(&mut ui, PointerPhase::Down, at);
    send(&mut ui, PointerPhase::Up, at);
    assert!(fixture.trace.borrow().is_empty());
    ui.input(Input::KeyPressed {
        key: Key::PageDown,
        modifiers: Modifiers::default(),
        text: None,
    });
    assert_eq!(ui.rect_of("demo/base"), Some(before));
}

#[kithara::test]
fn page_down_cancels_the_held_rack_child_before_relayout() {
    let fixture = rack_fixture("");
    let mut ui = mount_rack(&fixture);
    let before = ui.rect_of("demo/base").unwrap();
    let at = Pt {
        x: 250.0,
        y: before.y + 20.0,
    };
    assert_eq!(send(&mut ui, PointerPhase::Down, at), Handled::Yes);
    let key = |key| Input::KeyPressed {
        key,
        modifiers: Modifiers::default(),
        text: None,
    };
    assert_eq!(ui.input(key(Key::Home)), Handled::Yes);
    assert_eq!(fixture.trace.borrow().len(), 1);
    assert_eq!(ui.input(key(Key::PageDown)), Handled::Yes);
    assert_eq!(
        fixture.trace.borrow().last(),
        Some(&("base", PointerPhase::Cancel, None))
    );
    assert!(ui.rect_of("demo/base").unwrap().y < before.y);
    send(&mut ui, PointerPhase::Up, at);
    assert_eq!(fixture.trace.borrow().len(), 2);
}
