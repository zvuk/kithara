use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    compile::{CompiledUi, compile},
    expand::{Binding, ControlSpec},
    geom::{Pt, Transform},
    ids::InternId,
    registry::{EndpointCategory, EndpointDesc, ValueKind},
    render::{
        Clock, InputOwner, ReadValue, Reads,
        document::{
            Ctx, Group, GroupMount, Host, Measured, Modal, Module, PlacedMount, Popover, render,
        },
    },
    size::SizeSpec,
    source::UiConfig,
    view,
};

use crate::mount::{flatten, pass_through_mounts};

#[derive(Debug, PartialEq)]
struct Placed {
    path: String,
    transform: Transform,
}

struct Spy<'a> {
    ui: &'a CompiledUi,
}

impl Host for Spy<'_> {
    type Output = Vec<Placed>;

    fn control(
        &mut self,
        path: InternId,
        _spec: &ControlSpec,
        _read: Option<&Binding>,
        _owner: InputOwner,
        _size: Option<SizeSpec>,
        transform: Transform,
    ) -> Self::Output {
        vec![Placed {
            path: self.ui.resolve(path).to_owned(),
            transform,
        }]
    }

    fn group(
        &mut self,
        _group: Group<'_>,
        children: Vec<GroupMount<Self::Output>>,
    ) -> Self::Output {
        flatten(children.into_iter().map(|cell| cell.output))
    }

    fn hosted(
        &mut self,
        _node: &kithara_ui::expand::ExpandedNode,
        child: Self::Output,
        _pose: Transform,
    ) -> Self::Output {
        child
    }

    fn measured(&mut self, _plan: Measured, branches: Vec<Self::Output>) -> Self::Output {
        flatten(branches)
    }

    fn module(&mut self, _module: Module<'_>, content: Option<Self::Output>) -> Self::Output {
        content.unwrap_or_default()
    }

    fn placed(&mut self, _placement: PlacedMount<'_>, child: Self::Output) -> Self::Output {
        child
    }

    fn popover(
        &mut self,
        popover: Popover<'_>,
        mut anchor: Self::Output,
        content: &mut dyn FnMut(&mut Self) -> Self::Output,
    ) -> Self::Output {
        if popover.is_open() {
            anchor.extend(content(self));
        }
        anchor
    }

    fn modal(
        &mut self,
        modal: Modal<'_>,
        content: &mut dyn FnMut(&mut Self) -> Self::Output,
    ) -> Self::Output {
        if modal.is_open() {
            content(self)
        } else {
            Vec::new()
        }
    }

    pass_through_mounts!();
}

struct Phase(Option<f64>);

impl Reads for Phase {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        match endpoint {
            "gallery.phase" | "gallery.clock" => self.0.map(ReadValue::Scalar),
            _ => None,
        }
    }
}

fn registry() -> kithara_ui::mock::MapEndpoints {
    let mut registry = kithara_ui::mock::player_registry();
    for id in ["gallery.phase", "gallery.clock"] {
        registry.insert(
            EndpointCategory::Model,
            id,
            EndpointDesc::new(ValueKind::Scalar),
        );
    }
    registry
}

fn document(root: &str) -> CompiledUi {
    let mut resolver = builtin::resolver();
    resolver.insert(
        "object.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "object-document",
            root: Module(instance: "page", source: "modules/object.kmodule.ron"))"#,
    );
    resolver.insert(
        "modules/object.kmodule.ron",
        &format!(r#"(schema: "kithara.module", version: 1, id: "object", root: {root})"#),
    );
    compile(
        "object.klayout.ron",
        &resolver,
        &registry(),
        builtin::skin_doc(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
    .unwrap_or_else(|error| panic!("the fixture must compile: {error}"))
}

fn placed(root: &str, reads: &Phase) -> Vec<Placed> {
    let ui = document(root);

    render(
        &ui.root,
        Ctx::new(
            &ui,
            reads,
            &view::EMPTY,
            builtin::skin_doc(),
            Clock::default(),
        ),
        Spy { ui: &ui },
    )
}

fn only(root: &str, reads: &Phase) -> Transform {
    let placed = placed(root, reads);
    let [one] = placed.as_slice() else {
        panic!("the fixture mounts one control, not {placed:?}");
    };
    one.transform
}

const STILL: Phase = Phase(None);

#[kithara::test]
fn a_control_no_object_wraps_is_left_where_it_was() {
    let alone = only(r#"Text(id: "leaf")"#, &STILL);

    assert!(alone.is_identity());
}

#[kithara::test]
fn an_object_offsets_the_control_it_wraps() {
    let moved = only(
        r#"Object(id: "shift", transform: (position: (10.0, 4.0)), child: Text(id: "leaf"))"#,
        &STILL,
    );

    assert_eq!(moved, Transform::translate(Pt { x: 10.0, y: 4.0 }));
}

#[kithara::test]
fn nested_objects_compose_into_one_offset() {
    let moved = only(
        r#"Object(id: "outer", transform: (position: (10.0, 0.0)),
            child: Object(id: "inner", transform: (position: (0.0, 4.0)),
                child: Text(id: "leaf")))"#,
        &STILL,
    );

    assert_eq!(moved, Transform::translate(Pt { x: 10.0, y: 4.0 }));
}

#[kithara::test]
fn two_controls_under_one_moved_object_carry_the_same_offset() {
    let placed = placed(
        r#"Object(id: "shift", transform: (position: (10.0, 0.0)),
            child: Row(children: [Text(id: "one"), Text(id: "two")]))"#,
        &STILL,
    );

    let [first, second] = placed.as_slice() else {
        panic!("the fixture mounts two controls, not {placed:?}");
    };
    assert_eq!(first.transform, second.transform);
}

const TRACK: &str = r#"Object(id: "travel",
    to: (position: (100.0, 0.0)),
    phase: Model(id: "gallery.phase"),
    child: Text(id: "leaf"))"#;

#[kithara::test]
fn the_start_of_a_track_leaves_the_control_alone() {
    assert!(only(TRACK, &Phase(Some(0.0))).is_identity());
}

#[kithara::test]
fn the_end_of_a_track_puts_the_control_at_the_far_pose() {
    assert_eq!(
        only(TRACK, &Phase(Some(1.0))),
        Transform::translate(Pt { x: 100.0, y: 0.0 })
    );
}

#[kithara::test]
fn moving_the_endpoint_moves_the_control() {
    assert_ne!(
        only(TRACK, &Phase(Some(0.25))),
        only(TRACK, &Phase(Some(0.75)))
    );
}

#[kithara::test]
fn a_track_with_no_answer_sits_at_its_written_pose() {
    assert!(only(TRACK, &STILL).is_identity());
}

const RUN: &str = r#"Object(id: "travel",
    to: (position: (100.0, 0.0)),
    motion: (clock: Model(id: "gallery.clock"), duration: 4.0),
    child: Text(id: "leaf"))"#;

#[kithara::test]
fn a_motion_starts_where_the_document_wrote_it() {
    assert!(only(RUN, &Phase(Some(0.0))).is_identity());
}

#[kithara::test]
fn a_motion_turns_seconds_into_the_distance_travelled() {
    assert_eq!(
        only(RUN, &Phase(Some(1.0))),
        Transform::translate(Pt { x: 25.0, y: 0.0 })
    );
}

#[kithara::test]
fn a_motion_that_runs_once_arrives_at_its_duration() {
    assert_eq!(
        only(RUN, &Phase(Some(4.0))),
        Transform::translate(Pt { x: 100.0, y: 0.0 })
    );
}

#[kithara::test]
fn a_motion_that_arrived_never_moves_again() {
    assert_eq!(
        only(RUN, &Phase(Some(4.0))),
        only(RUN, &Phase(Some(3600.0)))
    );
}

#[kithara::test]
fn a_motion_with_no_clock_answer_sits_at_its_written_pose() {
    assert!(only(RUN, &STILL).is_identity());
}

#[kithara::test]
fn a_document_with_no_motion_mounts_the_same_at_any_time() {
    const STILL_PAGE: &str = r#"Row(children: [
        Text(id: "plain"),
        Object(id: "shift", transform: (position: (10.0, 4.0)), child: Text(id: "posed")),
    ])"#;

    assert_eq!(
        placed(STILL_PAGE, &Phase(Some(0.0))),
        placed(STILL_PAGE, &Phase(Some(3600.0)))
    );
}

#[kithara::test]
fn a_document_with_a_motion_mounts_differently_as_the_clock_runs() {
    assert_ne!(
        placed(RUN, &Phase(Some(1.0))),
        placed(RUN, &Phase(Some(2.0)))
    );
}

#[kithara::test]
fn a_document_that_places_nothing_off_an_endpoint_is_not_driven() {
    assert!(
        !document(
            r#"Object(id: "shift", transform: (position: (10.0, 4.0)), child: Text(id: "leaf"))"#
        )
        .driven
    );
}

#[kithara::test]
fn a_far_pose_with_nothing_driving_it_is_not_driven() {
    assert!(
        !document(r#"Object(id: "half", to: (position: (100.0, 0.0)), child: Text(id: "leaf"))"#)
            .driven
    );
}

#[kithara::test]
fn a_document_with_a_phase_is_driven() {
    assert!(document(TRACK).driven);
}

#[kithara::test]
fn a_document_with_a_motion_is_driven() {
    assert!(document(RUN).driven);
}

const HOSTED: &str = r#"Object(id: "travel",
    to: (position: (100.0, 0.0)),
    motion: (clock: Model(id: "ui.clock.seconds"), duration: 4.0),
    child: Text(id: "leaf"))"#;

struct Silent;

impl Reads for Silent {
    fn get(&self, _endpoint: &str) -> Option<ReadValue<'_>> {
        None
    }
}

fn at(clock: Clock) -> Transform {
    let ui = document(HOSTED);
    let placed = render(
        &ui.root,
        Ctx::new(&ui, &Silent, &view::EMPTY, builtin::skin_doc(), clock),
        Spy { ui: &ui },
    );
    let [one] = placed.as_slice() else {
        panic!("the fixture mounts one control, not {placed:?}");
    };
    one.transform
}

#[kithara::test]
fn a_document_binds_to_the_host_clock_without_the_application_declaring_it() {
    let _ = document(HOSTED);
}

#[kithara::test]
fn an_application_that_answers_nothing_still_sees_the_motion_start_where_it_was_written() {
    assert!(at(Clock::default()).is_identity());
}

#[kithara::test]
fn running_the_host_clock_moves_an_object_the_application_knows_nothing_about() {
    assert_ne!(
        at(Clock::new(60, Duration::from_secs(1))),
        Transform::IDENTITY
    );
}

#[kithara::test]
fn the_same_clock_twice_puts_the_object_at_the_same_pose() {
    let clock = Clock::new(90, Duration::from_millis(1500));
    assert_eq!(at(clock), at(clock));
}

#[kithara::test]
fn the_frame_count_does_not_reach_the_document() {
    let elapsed = Duration::from_millis(1500);
    assert_eq!(at(Clock::new(90, elapsed)), at(Clock::new(37, elapsed)));
}

#[kithara::test]
fn keyed_stage_keeps_the_object_pose_and_local_bounds() {
    let ui = document(
        r#"Stage(id:"deck",children:[Object(id:"cover",layer:Some("art"),layer_clip:Some((x:0.,y:0.,w:40.,h:32.)),layer_opacity:Some(0.5),transform:(position:(20.,0.)),child:Text(id:"leaf"))])"#,
    );
    let skin = builtin::skin();
    let reads = Phase(None);
    let ctx = Ctx::new(&ui, &reads, &view::EMPTY, skin.document(), Clock::default());
    let objects = render(&ui.root, ctx, Spy { ui: &ui });
    assert_eq!(objects[0].transform.dx, 20.);
}
