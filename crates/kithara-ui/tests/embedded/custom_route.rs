//! The low-level retained route for external applications:
//! `MasonryHost::with_custom`, `MasonryRoot`, and actions from
//! `MasonryRoot::take_actions`, driven only through public API.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use kithara_platform::{sync::Arc, time::Duration};
use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    compile::{CompiledUi, compile},
    draw::{DrawListBuilder, Pt, Rect},
    error::UiDocError,
    ids::SourceUri,
    interact::{
        Hit, Input, MOUSE, Outcome, PointerButton, PointerId, PointerInput, PointerOwnership,
        PointerPhase,
    },
    module::Pose,
    registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
    render::{
        CustomSkin, Published, ReadValue, Reads, Skin,
        custom::{PairAction, Surface, TwoAxis},
        document,
        document::{Clock, Ctx},
        masonry::{
            CustomWidget, MasonryHost, MasonryRoot, Repaint, Size2, SizeLimits, TextMeasurer,
        },
    },
    shaping::FontPolicy,
    source::{MemResolver, UiConfig},
    view,
};
use masonry::{
    app::{RenderRootOptions, WindowSizePolicy},
    core::WindowEvent,
    dpi::{PhysicalPosition, PhysicalSize},
    theme::default_property_set,
    ui_events::pointer::{
        PointerButton as MasonryButton, PointerButtonEvent, PointerButtons, PointerEvent,
        PointerId as MasonryPointerId, PointerInfo, PointerState, PointerType, PointerUpdate,
    },
};

const INSIDE: (f64, f64) = (10.0, 50.0);

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Probe {
    Pair(PairAction),
    Pressed { by: PointerId, label: String },
    Held { by: PointerId, label: String },
}

#[derive(Debug, PartialEq)]
pub(super) enum Out {
    Document(Published),
    Probe(Probe),
}

struct Presser {
    seen: Rc<RefCell<Vec<PointerInput>>>,
    owner: Option<PointerId>,
    held: Duration,
    reported: bool,
}

impl Presser {
    fn new(seen: &Rc<RefCell<Vec<PointerInput>>>) -> Self {
        Self {
            seen: Rc::clone(seen),
            owner: None,
            held: Duration::ZERO,
            reported: false,
        }
    }

    fn release(&mut self) -> Outcome<Probe> {
        self.owner = None;
        self.held = Duration::ZERO;
        self.reported = false;
        Outcome::captured().with_ownership(PointerOwnership::Release)
    }
}

impl CustomWidget for Presser {
    type Action = Probe;

    fn frame(&mut self, elapsed: Duration) -> Option<Probe> {
        const LONG_PRESS: Duration = Duration::from_millis(500);

        let by = self.owner?;
        self.held += elapsed;
        if self.reported || self.held < LONG_PRESS {
            return None;
        }
        self.reported = true;
        Some(Probe::Held {
            by,
            label: format!("held {} ms", self.held.as_millis()),
        })
    }

    fn input(&mut self, input: Input<'_>, hit: Hit) -> Outcome<Probe> {
        let Input::Pointer(pointer) = input else {
            return Outcome::IGNORED;
        };
        self.seen.borrow_mut().push(pointer);
        match (pointer.phase, self.owner) {
            (PointerPhase::Down, None) if hit.inside().is_some() => {
                self.owner = Some(pointer.id);
                Outcome::captured().with_ownership(PointerOwnership::Claim)
            }
            (PointerPhase::Up | PointerPhase::DoubleClick, Some(owner)) if owner == pointer.id => {
                let finished = !self.reported;
                let _ = self.release();
                if finished {
                    Outcome::set(Probe::Pressed {
                        by: owner,
                        label: format!("{:?} x{}", pointer.button, pointer.clicks),
                    })
                } else {
                    Outcome::captured()
                }
            }
            (PointerPhase::Cancel, Some(owner)) if owner == pointer.id => self.release(),
            (_, Some(_)) => Outcome::captured(),
            (_, None) => Outcome::IGNORED,
        }
    }

    fn measure(&mut self, _text: &mut TextMeasurer<'_>, _limits: SizeLimits) -> Size2 {
        Size2::new(40.0, 40.0)
    }

    fn paint(
        &mut self,
        _list: &mut DrawListBuilder,
        _text: &mut TextMeasurer<'_>,
        _bounds: Rect,
        _skin: &CustomSkin,
    ) {
    }

    fn repaint(&self) -> Repaint {
        if self.owner.is_some() && !self.reported {
            Repaint::Continuous
        } else {
            Repaint::None
        }
    }
}

const SQUASH: &str = "fixture.squash";

#[derive(Default)]
pub(super) struct Squash {
    phase: Cell<f64>,
}

impl Reads for Squash {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        (endpoint == SQUASH).then(|| ReadValue::Scalar(self.phase.get()))
    }
}

fn ctx<'a>(ui: &'a CompiledUi, reads: &'a Squash) -> Ctx<'a, 'a> {
    Ctx::new(
        ui,
        reads,
        &view::EMPTY,
        builtin::skin_doc(),
        Clock::default(),
    )
}

pub(super) const SLOT: &str =
    r#"Spacer(id: "custom", size: Some((w: Fixed(40.0), h: Fixed(40.0))))"#;

pub(super) fn document(custom: &str) -> CompiledUi {
    try_document(custom).unwrap_or_else(|error| panic!("the route fixture must compile: {error}"))
}

fn try_document(custom: &str) -> Result<CompiledUi, UiDocError> {
    let mut resolver = MemResolver::default();
    resolver.insert(
        "route.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "route",
            root: Module(instance: "demo", source: "route.kmodule.ron", size: (w: Fill, h: Fill)))"#,
    );
    resolver.insert(
        "route.kmodule.ron",
        &format!(
            r#"(schema: "kithara.module", version: 1, id: "route", chrome: Plain,
            root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [{custom}]))"#
        ),
    );
    let mut endpoints = MapEndpoints::default();
    endpoints.insert(
        EndpointCategory::Model,
        SQUASH,
        EndpointDesc::new(ValueKind::Scalar),
    );
    compile(
        "route.klayout.ron",
        &resolver,
        &endpoints,
        builtin::skin_doc(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
}

pub(super) fn skin() -> Skin {
    Skin::resolve_with_font_policy(
        builtin::skin_doc().clone(),
        builtin::text_doc(),
        &SourceUri("fixture:custom-route".to_owned()),
        &builtin::resolver(),
        FontPolicy::Embedded,
    )
    .unwrap_or_else(|error| panic!("the route skin must resolve: {error}"))
}

pub(super) fn mounted<Widget>(
    ui: &CompiledUi,
    skin: &Skin,
    reads: &Squash,
    widget: Widget,
) -> MasonryRoot<Out>
where
    Widget: CustomWidget<Action = Probe>,
{
    mount_with(ui, skin, reads, widget, Out::Probe)
}

fn mount_with<Widget: CustomWidget>(
    ui: &CompiledUi,
    skin: &Skin,
    reads: &Squash,
    widget: Widget,
    map: impl Fn(Widget::Action) -> Out + 'static,
) -> MasonryRoot<Out> {
    let ctx = ctx(ui, reads);
    let host =
        MasonryHost::map_actions(ctx, skin, Out::Document).with_custom("demo/custom", widget, map);
    let node = document::render(&ui.root, ctx, host);
    let mut root = MasonryRoot::new(
        node,
        RenderRootOptions {
            default_properties: Arc::new(default_property_set()),
            use_system_fonts: false,
            size_policy: WindowSizePolicy::User,
            size: PhysicalSize::new(200, 120),
            scale_factor: 1.0,
            test_font: None,
        },
    )
    .unwrap_or_else(|error| panic!("the route must mount: {error}"));
    root.redraw()
        .unwrap_or_else(|error| panic!("the route must lay out: {error}"));
    root
}

fn info(id: u64) -> PointerInfo {
    let pointer_id = MasonryPointerId::new(id);
    PointerInfo {
        pointer_id,
        persistent_device_id: None,
        pointer_type: if pointer_id.is_some_and(MasonryPointerId::is_primary_pointer) {
            PointerType::Mouse
        } else {
            PointerType::Touch
        },
    }
}

fn state((x, y): (f64, f64), pressed: Option<MasonryButton>, count: u8) -> PointerState {
    let mut buttons = PointerButtons::new();
    if let Some(button) = pressed {
        buttons.insert(button);
    }
    PointerState {
        position: PhysicalPosition::new(x, y),
        buttons,
        count,
        scale_factor: 1.0,
        ..PointerState::default()
    }
}

fn down(id: u64, at: (f64, f64), button: MasonryButton, count: u8) -> PointerEvent {
    PointerEvent::Down(PointerButtonEvent {
        state: state(at, Some(button), count),
        button: Some(button),
        pointer: info(id),
    })
}

fn up(id: u64, at: (f64, f64), button: MasonryButton, count: u8) -> PointerEvent {
    PointerEvent::Up(PointerButtonEvent {
        state: state(at, None, count),
        button: Some(button),
        pointer: info(id),
    })
}

fn moved(id: u64, at: (f64, f64)) -> PointerEvent {
    PointerEvent::Move(PointerUpdate {
        pointer: info(id),
        current: state(at, None, 1),
        coalesced: Vec::new(),
        predicted: Vec::new(),
    })
}

fn send(root: &mut MasonryRoot<Out>, events: impl IntoIterator<Item = PointerEvent>) {
    for event in events {
        root.handle_pointer_event(event)
            .unwrap_or_else(|error| panic!("pointer input must remain typed: {error}"));
    }
}

fn identities(seen: &Rc<RefCell<Vec<PointerInput>>>) -> Vec<(PointerId, PointerPhase)> {
    seen.borrow()
        .iter()
        .map(|input| (input.id, input.phase))
        .collect()
}

/// Masonry numbers its pointers from one, the primary pointer being one; the
/// neutral model numbers them from zero, the mouse being zero.
#[kithara::test]
fn every_pointer_reaches_the_widget_under_its_own_identity() {
    let (ui, skin) = (document(SLOT), skin());
    let seen = Rc::new(RefCell::new(Vec::new()));
    let mut root = mounted(&ui, &skin, &Squash::default(), Presser::new(&seen));

    send(
        &mut root,
        [
            down(1, INSIDE, MasonryButton::Primary, 1),
            up(1, INSIDE, MasonryButton::Primary, 1),
            down(7, INSIDE, MasonryButton::Primary, 1),
            up(7, INSIDE, MasonryButton::Primary, 1),
        ],
    );

    assert_eq!(
        identities(&seen),
        [
            (MOUSE, PointerPhase::Down),
            (MOUSE, PointerPhase::Up),
            (PointerId::finger(5), PointerPhase::Down),
            (PointerId::finger(5), PointerPhase::Up),
        ],
    );
    assert_eq!(
        root.take_actions(),
        [
            Out::Probe(Probe::Pressed {
                by: MOUSE,
                label: "Some(Primary) x1".to_owned(),
            }),
            Out::Probe(Probe::Pressed {
                by: PointerId::finger(5),
                label: "Some(Primary) x1".to_owned(),
            }),
        ],
        "each press must leave as the consumer's own action, payload intact"
    );
}

#[kithara::test]
fn buttons_and_click_counts_arrive_as_the_platform_reported_them() {
    let (ui, skin) = (document(SLOT), skin());
    let seen = Rc::new(RefCell::new(Vec::new()));
    let mut root = mounted(&ui, &skin, &Squash::default(), Presser::new(&seen));

    send(
        &mut root,
        [
            down(4, INSIDE, MasonryButton::Secondary, 1),
            up(4, INSIDE, MasonryButton::Secondary, 1),
            down(4, INSIDE, MasonryButton::Primary, 2),
            up(4, INSIDE, MasonryButton::Primary, 2),
        ],
    );

    let seen = seen
        .borrow()
        .iter()
        .map(|input| (input.id, input.phase, input.button, input.clicks))
        .collect::<Vec<_>>();
    assert_eq!(
        seen,
        [
            (
                PointerId::finger(2),
                PointerPhase::Down,
                Some(PointerButton::Secondary),
                1
            ),
            (
                PointerId::finger(2),
                PointerPhase::Up,
                Some(PointerButton::Secondary),
                1
            ),
            (
                PointerId::finger(2),
                PointerPhase::Down,
                Some(PointerButton::Primary),
                2
            ),
            (
                PointerId::finger(2),
                PointerPhase::DoubleClick,
                Some(PointerButton::Primary),
                2
            ),
        ],
    );
    assert_eq!(
        root.take_actions(),
        [
            Out::Probe(Probe::Pressed {
                by: PointerId::finger(2),
                label: "Some(Secondary) x1".to_owned(),
            }),
            Out::Probe(Probe::Pressed {
                by: PointerId::finger(2),
                label: "Some(Primary) x2".to_owned(),
            }),
        ],
    );
}

#[kithara::test]
fn a_cancelled_capture_ends_and_no_other_pointer_completes_it() {
    const OUTSIDE: (f64, f64) = (150.0, 50.0);

    let (ui, skin) = (document(SLOT), skin());
    let seen = Rc::new(RefCell::new(Vec::new()));
    let mut root = mounted(&ui, &skin, &Squash::default(), Presser::new(&seen));

    send(
        &mut root,
        [
            down(3, INSIDE, MasonryButton::Primary, 1),
            moved(3, OUTSIDE),
            moved(5, OUTSIDE),
            PointerEvent::Cancel(info(3)),
            down(5, OUTSIDE, MasonryButton::Primary, 1),
            up(5, OUTSIDE, MasonryButton::Primary, 1),
        ],
    );

    assert_eq!(
        identities(&seen),
        [
            (PointerId::finger(1), PointerPhase::Down),
            (PointerId::finger(1), PointerPhase::Move),
            (PointerId::finger(3), PointerPhase::Move),
            (PointerId::finger(1), PointerPhase::Cancel),
        ],
        "the captured widget sees both pointers while it holds one, then nothing off its box"
    );
    assert!(
        root.take_actions().is_empty(),
        "neither a cancel nor a foreign pointer completes the press"
    );
}

#[kithara::test]
fn a_held_press_reports_its_long_press_from_the_frame_loop() {
    let (ui, skin) = (document(SLOT), skin());
    let seen = Rc::new(RefCell::new(Vec::new()));
    let mut root = mounted(&ui, &skin, &Squash::default(), Presser::new(&seen));

    send(&mut root, [down(2, INSIDE, MasonryButton::Primary, 1)]);
    for _ in 0..4 {
        root.handle_window_event(WindowEvent::AnimFrame(Duration::from_millis(200)))
            .unwrap_or_else(|error| panic!("frames must remain typed: {error}"));
    }
    send(&mut root, [up(2, INSIDE, MasonryButton::Primary, 1)]);

    assert_eq!(
        root.take_actions(),
        [Out::Probe(Probe::Held {
            by: PointerId::finger(0),
            label: "held 600 ms".to_owned(),
        })],
        "the long press leaves once, from the frame that crossed the threshold, and its release completes nothing"
    );
}

/// Where the identity-posed slot's box stands in the window: the row centres
/// its one 40 by 40 child in the window's 120-pixel height.
const ORIGIN: Pt = Pt { x: 0.0, y: 40.0 };

struct Spot {
    pressed: Rc<RefCell<Vec<Pt>>>,
}

impl CustomWidget for Spot {
    type Action = Probe;

    fn input(&mut self, input: Input<'_>, hit: Hit) -> Outcome<Probe> {
        match (input, hit.inside()) {
            (
                Input::Pointer(PointerInput {
                    phase: PointerPhase::Down,
                    ..
                }),
                Some(at),
            ) => {
                self.pressed.borrow_mut().push(at);
                Outcome::captured()
            }
            _ => Outcome::IGNORED,
        }
    }

    fn measure(&mut self, _text: &mut TextMeasurer<'_>, _limits: SizeLimits) -> Size2 {
        Size2::new(40.0, 40.0)
    }

    fn paint(
        &mut self,
        _list: &mut DrawListBuilder,
        _text: &mut TextMeasurer<'_>,
        _bounds: Rect,
        _skin: &CustomSkin,
    ) {
    }
}

fn posed(pose: &Pose) -> String {
    format!(
        "Object(id: \"posed\", transform: (position: ({:?}, {:?}), anchor: ({:?}, {:?}), \
         scale: ({:?}, {:?}), rotation: {:?}), child: {SLOT})",
        pose.position.0,
        pose.position.1,
        pose.anchor.0,
        pose.anchor.1,
        pose.scale.0,
        pose.scale.1,
        pose.rotation,
    )
}

fn pose(position: (f32, f32), anchor: (f32, f32), scale: (f32, f32), rotation: f32) -> Pose {
    let mut pose = Pose::default();
    pose.position = position;
    pose.anchor = anchor;
    pose.scale = scale;
    pose.rotation = rotation;
    pose
}

#[kithara::test]
#[case::unposed(pose((0.0, 0.0), (0.0, 0.0), (1.0, 1.0), 0.0))]
#[case::moved(pose((60.0, -20.0), (0.0, 0.0), (1.0, 1.0), 0.0))]
#[case::scaled(pose((0.0, 0.0), (20.0, 20.0), (2.0, 0.5), 0.0))]
#[case::turned(pose((0.0, 0.0), (20.0, 20.0), (1.0, 1.0), 90.0))]
#[case::all_at_once(pose((15.0, 5.0), (10.0, 30.0), (1.5, 1.5), 30.0))]
fn a_posed_widget_is_hit_where_it_was_painted(#[case] pose: Pose) {
    const LOCAL: Pt = Pt { x: 30.0, y: 10.0 };
    let (ui, skin) = (document(&posed(&pose)), skin());
    let pressed = Rc::new(RefCell::new(Vec::new()));
    let mut root = mounted(
        &ui,
        &skin,
        &Squash::default(),
        Spot {
            pressed: Rc::clone(&pressed),
        },
    );
    let shown = pose.matrix().apply(LOCAL);
    let at = (f64::from(ORIGIN.x + shown.x), f64::from(ORIGIN.y + shown.y));

    send(&mut root, [down(1, at, MasonryButton::Primary, 1)]);

    let pressed = pressed.borrow();
    assert_eq!(
        pressed.len(),
        1,
        "the press at {at:?} must reach the widget"
    );
    assert!(
        (pressed[0].x - LOCAL.x).abs() < 1.0e-3 && (pressed[0].y - LOCAL.y).abs() < 1.0e-3,
        "the widget must be pressed at {LOCAL:?}, the point it painted there, not {:?}",
        pressed[0]
    );
}

#[kithara::test]
fn a_pose_without_an_inverse_is_refused_rather_than_hit() {
    let flat = pose((0.0, 0.0), (20.0, 20.0), (0.0, 1.0), 0.0);
    let error = try_document(&posed(&flat)).unwrap_err();
    assert!(matches!(error, UiDocError::Geometry {path, source,..}
        if path.contains("posed") && source.field == "transform.scale.x"));
}

#[kithara::test]
#[case::flat_start((0.0, 1.0), (1.0, 1.0), "transform.scale.x")]
#[case::flat_end((1.0, 1.0), (1.0, 0.0), "transform.scale.y")]
#[case::flip_x((-1.0, 1.0), (2.0, 1.0), "transform.scale.x")]
#[case::flip_y((1.0, 2.0), (1.0, -1.0), "transform.scale.y")]
fn an_interactive_track_must_stay_invertible(
    #[case] from: (f32, f32),
    #[case] to: (f32, f32),
    #[case] field: &str,
) {
    let track = |decorative| {
        format!(
            r#"Object(id:"moving", decorative:{decorative}, transform:(scale:{from:?}),
           to:(scale:{to:?}), phase:Model(id:"{SQUASH}"), child:{SLOT})"#
        )
    };
    assert!(
        matches!(try_document(&track(false)), Err(UiDocError::Geometry {path, source,..})
        if path.contains("moving") && source.field == field)
    );
    assert!(try_document(&track(true)).is_ok());
}

#[kithara::test]
fn replacing_a_held_map_cancels_before_the_next_pointer_event() {
    let (ui, skin) = (
        document(&format!(
            "Object(id: \"moving\", to: (position: (8.0, 0.0)), \
             phase: Model(id: \"{SQUASH}\"), child: {SLOT})"
        )),
        skin(),
    );
    let reads = Squash::default();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let mut root = mounted(&ui, &skin, &reads, Presser::new(&seen));
    send(&mut root, [down(3, INSIDE, MasonryButton::Primary, 1)]);
    root.refresh(ctx(&ui, &reads));
    assert_eq!(
        identities(&seen),
        [(PointerId::finger(1), PointerPhase::Down)]
    );
    reads.phase.set(1.0);
    root.refresh(ctx(&ui, &reads));
    let expected = [
        (PointerId::finger(1), PointerPhase::Down),
        (PointerId::finger(1), PointerPhase::Cancel),
    ];
    assert_eq!(identities(&seen), expected);
    assert!(root.root().pointer_capture_target().is_none());
    send(&mut root, [up(3, INSIDE, MasonryButton::Primary, 1)]);
    assert_eq!(identities(&seen), expected);
    assert!(root.take_actions().is_empty());
}

#[kithara::test]
#[case::primary(Some(MasonryButton::Primary), Some(MasonryButton::Primary))]
#[case::buttonless_release(Some(MasonryButton::Primary), None)]
#[case::buttonless_press(None, Some(MasonryButton::Primary))]
fn translated_scaled_pair_commits_once_and_returns_to_idle(
    #[case] press: Option<MasonryButton>,
    #[case] release: Option<MasonryButton>,
) {
    let transform = pose((20.0, 5.0), (0.0, 0.0), (2.0, 1.5), 0.0);
    let ui = document(&posed(&transform));
    let area =
        Surface::rectangle(Size2::new(40.0, 40.0), [3.0; 4], Size2::new(4.0, 4.0)).expect("area");
    let control = TwoAxis::new(9, ["X", "Y"], [0.5, 0.5], 0.1, area).expect("control");
    let mut root = mount_with(&ui, &skin(), &Squash::default(), control, |action| {
        Out::Probe(Probe::Pair(action))
    });
    let at = |n| {
        let p = transform.matrix().apply(Pt { x: n, y: n });
        (f64::from(ORIGIN.x + p.x), f64::from(ORIGIN.y + p.y))
    };
    send(
        &mut root,
        [
            PointerEvent::Down(PointerButtonEvent {
                state: state(at(5.0), press, 1),
                button: press,
                pointer: info(1),
            }),
            moved(1, at(20.0)),
            down(1, at(20.0), MasonryButton::Secondary, 1),
            up(1, at(20.0), MasonryButton::Secondary, 1),
            down(1, at(20.0), MasonryButton::Auxiliary, 1),
            up(1, at(20.0), MasonryButton::Auxiliary, 1),
            moved(1, at(80.0)),
            PointerEvent::Up(PointerButtonEvent {
                state: state(at(80.0), None, 1),
                button: release,
                pointer: info(1),
            }),
        ],
    );
    assert_eq!(
        root.take_actions(),
        [
            PairAction::Preview(9, [0.0, 0.0]),
            PairAction::Preview(9, [0.5, 0.5]),
            PairAction::Preview(9, [1.0, 1.0]),
            PairAction::Commit(9, [1.0, 1.0])
        ]
        .map(|action| Out::Probe(Probe::Pair(action)))
    );
    assert!(super::custom_frames::run(&mut root) <= 2);
    assert!(!root.needs_frame());
    assert!(root.root().pointer_capture_target().is_none());
    send(&mut root, [down(2, at(20.0), MasonryButton::Primary, 1)]);
    assert_eq!(
        root.take_actions(),
        [Out::Probe(Probe::Pair(PairAction::Preview(9, [0.5, 0.5])))]
    );
}

#[path = "../fixtures/mounted_pair.rs"]
mod mounted_pair;
