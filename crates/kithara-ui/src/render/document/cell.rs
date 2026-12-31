use super::Host;
use crate::{
    expand::{Binding, ExpandedNode, MeasureSpec},
    layout::Axis,
    size::{Dim, SizeSpec, Snapshot, effective_size, stands},
    skin::SkinDoc,
};

/// The band of room a cell stands in: from this much room on the measured
/// axis, and until that much. An open ceiling means it never goes away again.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct Band {
    pub until: Option<f32>,
    pub from: f32,
}

impl Band {
    /// A cell that names no band stands in every room its flow is given.
    pub const ALWAYS: Self = Self {
        from: 0.0,
        until: None,
    };

    #[must_use]
    pub const fn new(from: f32, until: Option<f32>) -> Self {
        Self { until, from }
    }

    /// Whether this cell stands in the room its flow turned out to have.
    #[must_use]
    pub fn stands(self, room: f32) -> bool {
        stands(self.from, self.until, room)
    }
}

#[non_exhaustive]
pub struct SplitMount<T> {
    pub band: Band,
    /// What the document reads to know this cell is hidden, when the cell is a
    /// block at all. A host that mounts a hidden cell keeps the binding and
    /// reads it again; one that leaves it out never sees the cell.
    pub block: Option<Binding>,
    pub size: SizeSpec,
    pub output: T,
    /// Its share of the room among the cells standing beside it.
    pub weight: f32,
}

#[non_exhaustive]
pub struct StageMount<T> {
    pub block: Option<Binding>,
    /// Whether it stands above the stage rather than in it, taking no room
    /// there.
    pub floats: bool,
    pub output: T,
}

#[non_exhaustive]
pub struct GroupMount<T> {
    pub band: Band,
    pub block: Option<Binding>,
    /// What it needs on the flow's own axis, when it names a floor.
    pub minimum: Option<f32>,
    /// The most it takes on the flow's own axis, when it names a ceiling.
    pub maximum: Option<f32>,
    /// Whether it stands above the flow rather than in it, taking no room and
    /// no gap there.
    pub floats: bool,
    pub output: T,
}

/// Branches selected by available room or a retained model reading.
/// The base branch stands below the first threshold.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Measured {
    pub measure: MeasureSpec,
    pub size: SizeSpec,
    /// The room each branch after the first stands from, in document order.
    pub steps: Vec<f32>,
}

impl Measured {
    /// Which branch stands in this much room, as an index into the branches.
    #[must_use]
    pub fn branch(&self, room: f32) -> usize {
        self.steps
            .iter()
            .rposition(|from| *from <= room)
            .map_or(0, |index| index + 1)
    }
}

pub(super) fn main_bounds(
    node: &ExpandedNode,
    axis: Axis,
    skin: &SkinDoc,
    snapshot: &dyn Snapshot,
) -> (Option<f32>, Option<f32>) {
    let Some(size) = effective_size(node, skin, snapshot) else {
        return (None, None);
    };
    let dim = match axis {
        Axis::Horizontal => size.w,
        Axis::Vertical => size.h,
    };
    match dim {
        Dim::Range { min, max } => (Some(min), max),
        _ => (None, None),
    }
}

pub(super) fn mount_measured_branches<H, T>(
    host: &mut H,
    measure: MeasureSpec,
    size: SizeSpec,
    base: &T,
    steps: &[(f32, T)],
    mut mount: impl FnMut(usize, &T, &mut H) -> H::Output,
) -> H::Output
where
    H: Host,
{
    let branches = std::iter::once(base)
        .chain(steps.iter().map(|(_, step)| step))
        .enumerate()
        .map(|(index, child)| mount(index, child, host))
        .collect();
    let steps = steps.iter().map(|(from, _)| *from).collect();
    host.measured(
        Measured {
            measure,
            size,
            steps,
        },
        branches,
    )
}
