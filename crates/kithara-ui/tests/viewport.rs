#![cfg(feature = "masonry")]

use std::{cell::RefCell, rc::Rc, sync::LazyLock};

use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Config, Handled, Ui},
    builtin,
    draw::{DrawListBuilder, Pt, Rect, Rgba},
    ids::SourceUri,
    interact::{Hit, Input, Outcome, PointerOwnership, PointerPhase, mouse},
    layout::{Fit, Insets, Viewport},
    registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
    render::{
        CustomSkin, ReadValue, Reads, Skin, StereoLevels, UiEvent, WriteValue,
        custom::{CustomKinds, CustomWidget, Size2, SizeLimits, TextMeasurer},
    },
    shaping::FontPolicy,
    source::MemResolver,
};

#[derive(Clone, Copy)]
struct InsetCase {
    keyboard: Insets,
    safe: Insets,
    edges: [u16; 4],
    scale: f32,
}

impl InsetCase {
    fn bounds(self) -> Rect {
        let [left, top, right, bottom] = self.edges;
        Rect {
            x: f32::from(left),
            y: f32::from(top),
            w: f32::from(right - left),
            h: f32::from(bottom - top),
        }
    }
}

#[derive(Clone, Copy)]
struct Profile {
    states: &'static [InsetCase],
    design: (f32, f32),
    origin: (f32, f32),
    surface: (u32, u32),
    occluded: Insets,
    padding: Insets,
}

const BASIC: Profile = Profile {
    states: &[
        InsetCase {
            keyboard: Insets::new(0.0, 0.0, 68.0, 0.0),
            safe: Insets::new(20.0, 8.0, 16.0, 8.0),
            edges: [36, 24, 324, 408],
            scale: 0.375,
        },
        InsetCase {
            keyboard: Insets::new(0.0, 0.0, 196.0, 0.0),
            safe: Insets::new(20.0, 8.0, 16.0, 8.0),
            edges: [84, 24, 276, 280],
            scale: 0.25,
        },
        InsetCase {
            keyboard: Insets::new(0.0, 0.0, 0.0, 0.0),
            safe: Insets::new(16.0, 80.0, 16.0, 80.0),
            edges: [84, 112, 276, 368],
            scale: 0.25,
        },
    ],
    design: (768.0, 1024.0),
    origin: (120.0, 180.0),
    surface: (360, 480),
    occluded: Insets::new(0.0, 0.0, 460.0, 0.0),
    padding: Insets::new(4.0, 4.0, 4.0, 4.0),
};

const MINI_480: Profile = Profile {
    states: &[
        InsetCase {
            keyboard: Insets::new(0.0, 0.0, 92.0, 0.0),
            safe: Insets::new(20.0, 10.0, 12.0, 10.0),
            edges: [40, 20, 280, 380],
            scale: 0.75,
        },
        InsetCase {
            keyboard: Insets::new(0.0, 0.0, 212.0, 0.0),
            safe: Insets::new(20.0, 10.0, 12.0, 10.0),
            edges: [80, 20, 240, 260],
            scale: 0.5,
        },
    ],
    design: (320.0, 480.0),
    origin: (80.0, 100.0),
    surface: (320, 480),
    occluded: Insets::new(0.0, 0.0, 460.0, 0.0),
    padding: Insets::new(0.0, 0.0, 8.0, 0.0),
};

const MINI_568: Profile = Profile {
    states: &[
        InsetCase {
            keyboard: Insets::new(0.0, 0.0, 90.0, 0.0),
            safe: Insets::new(44.0, 0.0, 34.0, 0.0),
            edges: [40, 48, 280, 474],
            scale: 0.75,
        },
        InsetCase {
            keyboard: Insets::new(0.0, 0.0, 232.0, 0.0),
            safe: Insets::new(44.0, 0.0, 34.0, 0.0),
            edges: [80, 48, 240, 332],
            scale: 0.5,
        },
    ],
    design: (320.0, 568.0),
    origin: (80.0, 140.0),
    surface: (320, 568),
    occluded: Insets::new(0.0, 0.0, 520.0, 0.0),
    padding: Insets::new(4.0, 0.0, 4.0, 0.0),
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    Retained,
    EngineHorizontal,
    EngineVertical,
}

impl Route {
    const fn meter(self) -> Option<&'static str> {
        match self {
            Self::Retained => None,
            Self::EngineHorizontal => Some("VuStereo"),
            Self::EngineVertical => Some("VuVertical"),
        }
    }
}

#[derive(Clone, Copy)]
struct ReplayStep {
    inset: InsetCase,
    route: Route,
    scale: u32,
}

fn skin() -> &'static Skin {
    static SKIN: LazyLock<Skin> = LazyLock::new(|| {
        Skin::resolve_with_font_policy(
            builtin::skin_doc().clone(),
            builtin::text_doc(),
            &SourceUri("fixture:viewport-probe".into()),
            &builtin::resolver(),
            FontPolicy::Embedded,
        )
        .unwrap_or_else(|error| panic!("probe skin failed to resolve: {error}"))
    });
    &SKIN
}

#[derive(Default)]
struct ConsumerApp {
    actions: Vec<String>,
    values: Vec<f64>,
}

impl Reads for ConsumerApp {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        (endpoint == "player.output.levels").then_some(ReadValue::Stereo(StereoLevels {
            l: 0.3,
            r: 0.7,
            volume: 0.5,
        }))
    }
}

impl App for ConsumerApp {
    fn document(&self) -> &str {
        "probe.klayout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        skin()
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
        bounds: Rect,
        _: &CustomSkin,
    ) {
        if self.id == "sheet" {
            list.fill_rect(
                Rect {
                    x: bounds.x - 40.0,
                    y: bounds.y - 40.0,
                    w: bounds.w + 80.0,
                    h: bounds.h + 80.0,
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

struct ProbeFixture {
    kinds: CustomKinds,
    endpoints: MapEndpoints,
    resolver: MemResolver,
    profile: Profile,
    trace: Trace,
}

impl ProbeFixture {
    fn assert_occlusion_cycle(&self, ui: &mut Ui<'_, ConsumerApp>, route: Route) {
        let first = self.profile.states[0];
        ui.set_insets(first.safe, first.keyboard)
            .unwrap_or_else(|error| panic!("restore first inset: {error}"));
        present(ui);
        let before_trace = self.trace.borrow().len();
        let before_actions = ui.app().actions.len();
        let before_values = ui.app().values.len();
        let at = window_point(self.profile, first, 50.0, 50.0);
        let moved = window_point(self.profile, first, 70.0, 50.0);
        assert_eq!(send(ui, PointerPhase::Down, at), Handled::Yes);
        assert_eq!(ui.app().actions.len(), before_actions + 1);
        assert_eq!(ui.app().actions[before_actions], "fixture.disk");
        ui.set_insets(first.safe, self.profile.occluded)
            .unwrap_or_else(|error| panic!("occlude viewport: {error}"));
        if route == Route::Retained {
            assert_eq!(
                &self.trace.borrow()[before_trace..],
                &[
                    ("disk", PointerPhase::Down, Some(Pt { x: 50.0, y: 50.0 })),
                    ("disk", PointerPhase::Cancel, None),
                ]
            );
        }
        present(ui);
        assert_eq!(
            ui.layout_geometry().viewport,
            Rect {
                x: 0.0,
                y: 0.0,
                w: 0.0,
                h: 0.0,
            }
        );
        assert_eq!(send(ui, PointerPhase::Move, moved), Handled::No);
        assert_eq!(send(ui, PointerPhase::Down, at), Handled::No);
        assert!(!ui.needs_frame());
        ui.set_insets(first.safe, first.keyboard)
            .unwrap_or_else(|error| panic!("restore after occlusion: {error}"));
        present(ui);
        assert_eq!(send(ui, PointerPhase::Up, at), Handled::No);
        if route == Route::Retained {
            assert_eq!(
                send(ui, PointerPhase::Move, Pt { x: 4.0, y: 4.0 }),
                Handled::No
            );
            assert_eq!(self.trace.borrow().len(), before_trace + 2);
        } else {
            send(ui, PointerPhase::Move, moved);
            assert_eq!(ui.app().values.len(), before_values + 1);
        }
        assert_eq!(ui.app().actions.len(), before_actions + 1);
        assert_eq!(send(ui, PointerPhase::Down, at), Handled::Yes);
        assert_eq!(send(ui, PointerPhase::Up, at), Handled::Yes);
        assert_eq!(ui.app().actions.len(), before_actions + 2);
        assert_eq!(ui.app().actions[before_actions + 1], "fixture.disk");
        if route == Route::Retained {
            assert_eq!(self.trace.borrow().len(), before_trace + 4);
        } else {
            assert_eq!(ui.app().values.len(), before_values + 2);
        }
        present(ui);
        assert!(!ui.needs_frame());
    }

    fn build(profile: Profile, route: Route) -> Self {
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

        let mut endpoints = MapEndpoints::default();
        endpoints.insert(
            EndpointCategory::Telemetry,
            "player.output.levels",
            EndpointDesc::new(ValueKind::Stereo),
        );
        endpoints.insert(
            EndpointCategory::Parameter,
            "fixture.meter",
            EndpointDesc::new(ValueKind::Scalar),
        );
        let trace = Trace::default();
        let mut kinds = CustomKinds::default();
        let mut layers = String::new();
        let (ox, oy) = profile.origin;
        for (id, shape) in LAYERS {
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
            endpoints.insert(
                EndpointCategory::Command,
                &format!("fixture.{id}"),
                EndpointDesc::new(ValueKind::Trigger),
            );
            let size = "(w:Fixed(100.0), h:Fixed(100.0))";
            let child = route.meter().map_or_else(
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
                r#"Object(id:"move-{id}", transform:(position:({ox:?},{oy:?})),
                child:Object(id:"turn-{id}", transform:(anchor:(50.0,50.0), rotation:90.0),
                hit_region:{shape}, child:{child})),"#
            ));
        }
        let sheet_trace = Rc::clone(&trace);
        kinds = kinds.with(
            "sheet",
            move || Pad {
                id: "sheet",
                trace: Rc::clone(&sheet_trace),
            },
            |key| UiEvent::Write {
                key: format!("fixture.{key}"),
                value: WriteValue::Trigger,
            },
        );
        layers.push_str(
            r#"Object(id:"cover", decorative:true, child:Stage(id:"cover-stage", size:(w:Fill,h:Fill), children:[
                VuStereo(id:"meter", size:(w:Fill,h:Fill), read:Telemetry(id:"player.output.levels"), write:Parameter(id:"fixture.meter")),
                Custom(id:"sheet", kind:"sheet", size:(w:Fill,h:Fill))
            ]))"#,
        );
        let mut resolver = MemResolver::default();
        let (dw, dh) = profile.design;
        let pad = profile.padding;
        resolver.insert(
            "probe.klayout.ron",
            &format!(
                r#"(schema:"kithara.layout", version:1, id:"probe",
                viewport:(design_size:({dw:?},{dh:?}), fit:Contain,
                    insets:(top:{:?}, right:{:?}, bottom:{:?}, left:{:?})),
                root:Module(instance:"demo", source:"probe.kmodule.ron", size:(w:Fill,h:Fill)))"#,
                pad.top, pad.right, pad.bottom, pad.left
            ),
        );
        resolver.insert(
            "probe.kmodule.ron",
            &format!(
                r#"(schema:"kithara.module", version:1, id:"probe-layers", chrome:Plain,
                root:Stage(id:"stage", size:(w:Fill,h:Fill), children:[{layers}]))"#
            ),
        );
        Self {
            kinds,
            endpoints,
            resolver,
            profile,
            trace,
        }
    }

    fn mount(&self, scale: u32, inset: InsetCase) -> Ui<'_, ConsumerApp> {
        let mut ui = Ui::new(
            ConsumerApp::default(),
            Config::builder()
                .endpoints(&self.endpoints)
                .resolver(&self.resolver)
                .text(builtin::text_doc())
                .kinds(&self.kinds)
                .build(),
            (
                self.profile.surface.0 * scale,
                self.profile.surface.1 * scale,
            ),
            f64::from(scale),
        )
        .unwrap_or_else(|error| panic!("mount viewport probe: {error}"));
        ui.set_insets(inset.safe, inset.keyboard)
            .unwrap_or_else(|error| panic!("apply probe insets: {error}"));
        present(&mut ui);
        ui
    }

    fn replay_state(
        &self,
        ui: &mut Ui<'_, ConsumerApp>,
        step: ReplayStep,
        expected_points: &mut Vec<Pt>,
    ) {
        const CASES: [(&str, f32, f32); 9] = [
            ("disk", 50.0, 50.0),
            ("disk", 60.0, 50.0),
            ("base", 62.0, 50.0),
            ("path", 20.0, 20.0),
            ("east", 70.0, 50.0),
            ("south", 50.0, 80.0),
            ("path", 90.0, 50.0),
            ("path", 20.0, 50.0),
            ("base", 2.0, 2.0),
        ];

        let bounds = step.inset.bounds();
        let viewport = Viewport::new(self.profile.design, Fit::Contain, self.profile.padding);
        let physical = (
            self.profile.surface.0 * step.scale,
            self.profile.surface.1 * step.scale,
        );
        let resolved = viewport
            .resolve(
                physical,
                f64::from(step.scale),
                step.inset.safe,
                step.inset.keyboard,
            )
            .unwrap_or_else(|error| panic!("resolve viewport: {error}"))
            .expect("expected visible fitted viewport");
        assert_eq!(resolved.bounds(), bounds);
        assert_eq!(resolved.transform().xx, step.inset.scale);
        assert_eq!(ui.layout_geometry().viewport, bounds);
        assert_eq!(ui.rect_of("demo/sheet"), Some(bounds));
        let outside = Pt {
            x: bounds.x + bounds.w * 0.5,
            y: bounds.y * 0.5,
        };
        assert_eq!(send(ui, PointerPhase::Down, outside), Handled::No);
        let action_start = ui.app().actions.len();
        let value_start = ui.app().values.len();
        let trace_start = self.trace.borrow().len();
        for (index, (owner, x, y)) in CASES.into_iter().enumerate() {
            let at = window_point(self.profile, step.inset, x, y);
            let path = format!("demo/{owner}");
            let local = ui.local_point(&path, at).expect("missing local point");
            assert_close(local, x, y);
            assert_eq!(send(ui, PointerPhase::Down, at), Handled::Yes);
            send(ui, PointerPhase::Up, at);
            assert_eq!(ui.app().actions.len(), action_start + index + 1);
            assert_eq!(
                ui.app().actions[action_start + index],
                format!("fixture.{owner}")
            );
        }
        match step.route {
            Route::Retained => {
                let trace = self.trace.borrow();
                let slice = &trace[trace_start..];
                let (pairs, rest) = slice.as_chunks::<2>();
                assert!(rest.is_empty());
                assert_eq!(pairs.len(), CASES.len());
                for (pair, (owner, x, y)) in pairs.iter().zip(CASES) {
                    assert_eq!((pair[0].0, pair[0].1), (owner, PointerPhase::Down));
                    assert_eq!((pair[1].0, pair[1].1), (owner, PointerPhase::Up));
                    let pt = pair[0].2.expect("missing down point");
                    assert_close(pt, x, y);
                    expected_points.push(pt);
                }
            }
            Route::EngineHorizontal | Route::EngineVertical => {
                let values = &ui.app().values[value_start..];
                assert_eq!(values.len(), CASES.len());
                for (&value, point) in values.iter().zip(expected_points.as_slice()) {
                    let (actual, expected) = if step.route == Route::EngineHorizontal {
                        (value * 100.0, point.x)
                    } else {
                        ((1.0 - value) * 100.0, point.y)
                    };
                    assert!(
                        (actual - f64::from(expected)).abs() < 0.0001,
                        "engine local point mismatch at {}x: {actual} vs {point:?}",
                        step.scale
                    );
                }
            }
        }
        assert!(
            !ui.app()
                .actions
                .iter()
                .any(|key| key == "fixture.meter" || key == "fixture.sheet")
        );
        present(ui);
        assert!(!ui.needs_frame());
    }
}

fn present(ui: &mut Ui<'_, ConsumerApp>) {
    ui.render()
        .unwrap_or_else(|error| panic!("render viewport probe: {error}"));
    ui.complete_frame();
}

fn send(ui: &mut Ui<'_, ConsumerApp>, phase: PointerPhase, at: Pt) -> Handled {
    ui.input(Input::Pointer(mouse(phase, Some(at))))
}

fn window_point(profile: Profile, inset: InsetCase, lx: f32, ly: f32) -> Pt {
    let bounds = inset.bounds();
    let design_x = profile.origin.0 + (100.0 - ly);
    let design_y = profile.origin.1 + lx;
    Pt {
        x: bounds.x + inset.scale * design_x,
        y: bounds.y + inset.scale * design_y,
    }
}

fn assert_close(actual: Pt, x: f32, y: f32) {
    assert!(
        (actual.x - x).abs() < 0.0001 && (actual.y - y).abs() < 0.0001,
        "point mismatch: {actual:?} vs ({x}, {y})"
    );
}

#[kithara::test]
#[case::basic(BASIC)]
#[case::mini_480(MINI_480)]
#[case::mini_568(MINI_568)]
fn both_routes_match_across_profiles_scales_and_insets(#[case] profile: Profile) {
    for scale in [2_u32, 4] {
        let mut retained_by_state = vec![Vec::<Pt>::new(); profile.states.len()];
        for route in [
            Route::Retained,
            Route::EngineHorizontal,
            Route::EngineVertical,
        ] {
            let fixture = ProbeFixture::build(profile, route);
            let mut ui = fixture.mount(scale, profile.states[0]);
            for (state_idx, &inset) in profile.states.iter().enumerate() {
                if state_idx > 0 {
                    ui.set_insets(inset.safe, inset.keyboard)
                        .unwrap_or_else(|error| panic!("update probe insets: {error}"));
                    present(&mut ui);
                }
                fixture.replay_state(
                    &mut ui,
                    ReplayStep {
                        inset,
                        route,
                        scale,
                    },
                    &mut retained_by_state[state_idx],
                );
            }
            fixture.assert_occlusion_cycle(&mut ui, route);
        }
    }
}

#[kithara::test]
fn captured_drag_crosses_hole_and_clip_without_retargeting_on_both_routes() {
    let inset = BASIC.states[0];
    let start = window_point(BASIC, inset, 20.0, 20.0);
    let hole = window_point(BASIC, inset, 50.0, 50.0);
    let after = window_point(BASIC, inset, 80.0, 20.0);
    let outside = Pt { x: 4.0, y: 4.0 };
    for scale in [2_u32, 4] {
        for route in [Route::Retained, Route::EngineHorizontal] {
            let fixture = ProbeFixture::build(BASIC, route);
            let mut ui = fixture.mount(scale, inset);
            assert_eq!(send(&mut ui, PointerPhase::Down, start), Handled::Yes);
            assert_eq!(send(&mut ui, PointerPhase::Move, hole), Handled::Yes);
            assert_eq!(send(&mut ui, PointerPhase::Up, outside), Handled::Yes);
            match route {
                Route::Retained => {
                    assert_eq!(send(&mut ui, PointerPhase::Move, outside), Handled::No);
                    {
                        let trace = fixture.trace.borrow();
                        assert_eq!(trace.len(), 3);
                        for ((id, phase, _), expected) in trace.iter().zip([
                            PointerPhase::Down,
                            PointerPhase::Move,
                            PointerPhase::Up,
                        ]) {
                            assert_eq!((*id, *phase), ("path", expected));
                        }
                        assert_close(trace[1].2.expect("missing captured move point"), 50.0, 50.0);
                    }
                    assert_eq!(send(&mut ui, PointerPhase::Down, hole), Handled::Yes);
                    assert_eq!(send(&mut ui, PointerPhase::Up, hole), Handled::Yes);
                    let trace = fixture.trace.borrow();
                    assert_eq!(trace.len(), 5);
                    assert_eq!((trace[3].0, trace[3].1), ("disk", PointerPhase::Down));
                    assert_eq!((trace[4].0, trace[4].1), ("disk", PointerPhase::Up));
                }
                Route::EngineHorizontal => {
                    send(&mut ui, PointerPhase::Move, after);
                    assert_eq!(ui.app().actions, ["fixture.path", "fixture.path"]);
                    assert_eq!(ui.app().values.len(), 2);
                    assert!((ui.app().values[0] - 0.2).abs() < 0.0001);
                    assert!((ui.app().values[1] - 0.5).abs() < 0.0001);
                    assert_eq!(send(&mut ui, PointerPhase::Down, hole), Handled::Yes);
                    assert_eq!(send(&mut ui, PointerPhase::Up, hole), Handled::Yes);
                    assert_eq!(
                        ui.app().actions,
                        ["fixture.path", "fixture.path", "fixture.disk"]
                    );
                    assert_eq!(ui.app().values.len(), 3);
                    assert!((ui.app().values[2] - 0.5).abs() < 0.0001);
                }
                Route::EngineVertical => {}
            }
            present(&mut ui);
            assert!(!ui.needs_frame());
        }
    }
}

#[cfg(any(feature = "capture", feature = "capture-masonry"))]
mod capture_probe {
    use kithara_ui::{app::Ui, capture::Offscreen, layout::Insets};
    use vello::peniko::Color;

    use super::{ConsumerApp, ProbeFixture, Profile, Route};

    fn assert_rgba_edges(rgba: &[u8], width: u32, scale: u32, edges: [u16; 4]) {
        let red = [255, 0, 0, 255];
        let blue = [0, 0, 255, 255];
        let left = u32::from(edges[0]) * scale;
        let top = u32::from(edges[1]) * scale;
        let right = u32::from(edges[2]) * scale;
        let bottom = u32::from(edges[3]) * scale;
        let mid_x = (left + right) / 2;
        let mid_y = (top + bottom) / 2;
        let pixel = |x: u32, y: u32| {
            let index = usize::try_from((y * width + x) * 4)
                .unwrap_or_else(|error| panic!("pixel index overflow: {error}"));
            &rgba[index..index + 4]
        };
        assert_eq!(pixel(mid_x, top - 1), blue);
        assert_eq!(pixel(mid_x, top), red);
        assert_eq!(pixel(mid_x, bottom - 1), red);
        assert_eq!(pixel(mid_x, bottom), blue);
        assert_eq!(pixel(left - 1, mid_y), blue);
        assert_eq!(pixel(left, mid_y), red);
        assert_eq!(pixel(right - 1, mid_y), red);
        assert_eq!(pixel(right, mid_y), blue);
    }

    struct CaptureSurface {
        target: Offscreen,
        rgba: Vec<u8>,
        scale: u32,
        width: u32,
    }

    impl CaptureSurface {
        fn build(surface: (u32, u32), scale: u32) -> Self {
            let width = surface.0 * scale;
            let height = surface.1 * scale;
            let target = Offscreen::new(width, height)
                .unwrap_or_else(|error| panic!("offscreen surface failed: {error}"));
            Self {
                target,
                rgba: Vec::new(),
                scale,
                width,
            }
        }

        fn capture_insets(&mut self, ui: &mut Ui<'_, ConsumerApp>, safe: Insets, keyboard: Insets) {
            ui.set_insets(safe, keyboard)
                .unwrap_or_else(|error| panic!("apply capture insets: {error}"));
            let frame = ui
                .render()
                .unwrap_or_else(|error| panic!("render capture frame: {error}"));
            self.target
                .rasterise(
                    &frame,
                    f64::from(self.scale),
                    Color::from_rgba8(0, 0, 255, 255),
                    &mut self.rgba,
                )
                .unwrap_or_else(|error| panic!("rasterise capture frame: {error}"));
            ui.complete_frame();
            assert!(!ui.needs_frame());
        }
    }

    pub(super) fn capture_profile_clip_edges(profile: Profile) {
        let blue = [0, 0, 255, 255];
        for scale in [2_u32, 4] {
            let mut surface = CaptureSurface::build(profile.surface, scale);
            for route in [Route::Retained, Route::EngineHorizontal] {
                let fixture = ProbeFixture::build(profile, route);
                let mut ui = fixture.mount(scale, profile.states[0]);
                for &inset in profile.states {
                    surface.capture_insets(&mut ui, inset.safe, inset.keyboard);
                    assert_rgba_edges(&surface.rgba, surface.width, scale, inset.edges);
                }
                let first = profile.states[0];
                surface.capture_insets(&mut ui, first.safe, profile.occluded);
                let (pixels, rest) = surface.rgba.as_chunks::<4>();
                assert!(rest.is_empty());
                assert!(pixels.iter().all(|pixel| *pixel == blue));
                surface.capture_insets(&mut ui, first.safe, first.keyboard);
                assert_rgba_edges(&surface.rgba, surface.width, scale, first.edges);
            }
        }
    }
}

#[kithara::test(
    timeout(Long),
    cfg(any(feature = "capture", feature = "capture-masonry"))
)]
fn basic_profile_matches_rgba_clip_edges_on_both_routes() {
    capture_probe::capture_profile_clip_edges(BASIC);
}

#[kithara::test(
    timeout(Long),
    cfg(any(feature = "capture", feature = "capture-masonry"))
)]
fn mini_480_profile_matches_rgba_clip_edges_on_both_routes() {
    capture_probe::capture_profile_clip_edges(MINI_480);
}

#[kithara::test(
    timeout(Long),
    cfg(any(feature = "capture", feature = "capture-masonry"))
)]
fn mini_568_profile_matches_rgba_clip_edges_on_both_routes() {
    capture_probe::capture_profile_clip_edges(MINI_568);
}
