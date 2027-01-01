//! Which branches mount for axis and read measures, and which cells stand.
use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    compile::{CompiledUi, compile},
    expand::{Binding, ControlSpec},
    geom::Transform,
    ids::InternId,
    module::MeasureAxis,
    render::{
        Clock, InputOwner, ReadValue, Reads,
        document::{
            Band, Ctx, Group, GroupMount, Host, Measured, Modal, Module, PlacedMount, Popover,
            render,
        },
    },
    size::{Dim, SizeSpec},
    source::UiConfig,
    view,
};

use crate::mount::{flatten, pass_through_mounts};

#[derive(Debug, PartialEq)]
enum Mount<'a> {
    Control(&'a str, InputOwner),
    Plan(Measured),
}

struct Spy<'a>(&'a CompiledUi);

impl<'a> Host for Spy<'a> {
    type Output = Vec<Mount<'a>>;

    fn control(
        &mut self,
        path: InternId,
        _spec: &ControlSpec,
        _read: Option<&Binding>,
        owner: InputOwner,
        _size: Option<SizeSpec>,
        _transform: Transform,
    ) -> Self::Output {
        vec![Mount::Control(self.0.resolve(path), owner)]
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

    fn measured(&mut self, plan: Measured, branches: Vec<Self::Output>) -> Self::Output {
        let mut mounted = flatten(branches);
        mounted.push(Mount::Plan(plan));
        mounted
    }

    fn modal(
        &mut self,
        _modal: Modal<'_>,
        _content: &mut dyn FnMut(&mut Self) -> Self::Output,
    ) -> Self::Output {
        Vec::new()
    }

    fn module(&mut self, _module: Module<'_>, content: Option<Self::Output>) -> Self::Output {
        content.unwrap_or_default()
    }

    fn placed(&mut self, _placement: PlacedMount<'_>, child: Self::Output) -> Self::Output {
        child
    }

    fn popover(
        &mut self,
        _popover: Popover<'_>,
        anchor: Self::Output,
        _content: &mut dyn FnMut(&mut Self) -> Self::Output,
    ) -> Self::Output {
        anchor
    }

    pass_through_mounts!();
}

struct Frame {
    hidden: bool,
    measure: Option<f64>,
}

impl Reads for Frame {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        match endpoint {
            "ui.set.recording" => Some(ReadValue::Bool(self.hidden)),
            "deck.view.zoom" => self.measure.map(ReadValue::Scalar),
            _ => None,
        }
    }
}

/// Expansion records the hosted include at `[1, 0]` because the adaptive
/// branches share an address. Mounting adds a branch index, so the engine
/// takes over at branch zero only if the bank kept its sibling index.
fn bank(measure: &str) -> CompiledUi {
    let mut resolver = builtin::resolver();
    resolver.insert(
        "bank.klayout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "bank-document",
            root: Module(instance: "page", source: "modules/bank.kmodule.ron"))"#,
    );
    resolver.insert(
        "modules/bank.kmodule.ron",
        &format!(
            r#"(schema: "kithara.module", version: 1, id: "bank",
                root: Row(id: "strip", children: [
                    Optional(id: "extra", hidden: Model(id: "ui.set.recording"),
                        child: Knob(id: "first")),
                    Adaptive(id: "bank", measure: {measure},
                        base: Row(id: "base", children: [
                            Include(id: "host", source: "host.kmodule.ron"),
                        ]),
                        steps: [
                            (from: 100.0, node: Knob(id: "mid")),
                            (from: 200.0, node: Knob(id: "high")),
                        ]),
                ]))"#
        ),
    );
    resolver.insert(
        "modules/host.kmodule.ron",
        r#"(schema: "kithara.module", version: 1, id: "gallery-knobs",
            root: Knob(id: "low"))"#,
    );
    compile(
        "bank.klayout.ron",
        &resolver,
        &kithara_ui::mock::player_registry(),
        builtin::skin_doc(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
    .unwrap_or_else(|error| panic!("the fixture must compile: {error}"))
}

fn mounts(ui: &CompiledUi, hidden: bool, measure: Option<f64>) -> Vec<Mount<'_>> {
    render(
        &ui.root,
        Ctx::new(
            ui,
            &Frame { hidden, measure },
            &view::EMPTY,
            builtin::skin_doc(),
            Clock::default(),
        ),
        Spy(ui),
    )
}

fn measured() -> Measured {
    let ui = bank("Width, size: Some((w: Fill, h: Shrink))");
    let mut mounted = mounts(&ui, true, None);
    let Some(Mount::Plan(plan)) = mounted.pop() else {
        panic!("the bank must hand its host exactly one measured plan");
    };
    assert_eq!(plan.size, SizeSpec::new(Dim::Fill, Dim::Shrink));
    assert_eq!(plan.measure, MeasureAxis::Width.into());
    assert_eq!(
        mounted,
        [
            Mount::Control("page/host/low", InputOwner::Engine),
            Mount::Control("page/mid", InputOwner::Leaf),
            Mount::Control("page/high", InputOwner::Leaf),
        ]
    );
    plan
}

#[kithara::test]
fn a_read_measure_mounts_only_the_selected_branch_at_zero_each_frame() {
    let ui = bank(r#"Read(Model(id: "deck.view.zoom"))"#);
    let first = Mount::Control("page/first", InputOwner::Leaf);
    let low = Mount::Control("page/host/low", InputOwner::Engine);
    assert_eq!(mounts(&ui, false, None), [first, low]);
    assert_eq!(
        mounts(&ui, true, Some(200.0)),
        [Mount::Control("page/high", InputOwner::Engine)]
    );
    assert_eq!(
        mounts(&ui, false, Some(100.0)),
        [
            Mount::Control("page/first", InputOwner::Leaf),
            Mount::Control("page/mid", InputOwner::Engine),
        ]
    );
}

/// A threshold is reached at its own value, not past it.
#[kithara::test]
fn a_branch_stands_from_the_room_it_names() {
    let measured = measured();

    assert_eq!(measured.branch(99.0), 0);
    assert_eq!(measured.branch(100.0), 1);
    assert_eq!(measured.branch(199.0), 1);
    assert_eq!(measured.branch(200.0), 2);
}

/// An axis nobody bounded takes the last branch, which is the widest one.
#[kithara::test]
fn an_unbounded_axis_takes_the_last_branch() {
    assert_eq!(measured().branch(f32::INFINITY), 2);
}

/// A cell that names no band never goes away.
#[kithara::test]
fn an_unnamed_band_stands_in_every_room() {
    assert!(Band::ALWAYS.stands(0.0));
    assert!(Band::ALWAYS.stands(f32::INFINITY));
}

/// A band starts at the room it names and stops below its ceiling.
#[kithara::test]
fn a_band_starts_at_its_floor() {
    let band = Band::new(100.0, Some(200.0));

    assert!(!band.stands(99.0));
    assert!(band.stands(100.0));
}

#[kithara::test]
fn a_band_stops_below_its_ceiling() {
    let band = Band::new(100.0, Some(200.0));

    assert!(band.stands(199.0));
    assert!(!band.stands(200.0));
}
