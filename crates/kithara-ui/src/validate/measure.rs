use std::collections::BTreeSet;

use super::{module::walk_module, path::NodePath};
use crate::{
    error::UiDocError,
    ids::{NodeId, SourceUri},
    module::{AdaptiveStep, ControlNode, Measure, MeasureAxis},
    size::{Dim, SizeSpec},
};

pub(super) fn check_adaptive_steps(
    id: &NodeId,
    steps: &[AdaptiveStep],
    path: &NodePath,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    check_thresholds(id, steps.iter().map(|step| step.from), path, origin)
}

/// Every threshold a set of steps declares, in the order the document wrote
/// them. Taken as an iterator so a caller reads them straight off its own
/// steps instead of copying them into a list this only walks once.
pub(super) fn check_thresholds(
    id: &NodeId,
    steps: impl IntoIterator<Item = f32>,
    path: &NodePath,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    let mut below = f32::NEG_INFINITY;
    for (index, from) in steps.into_iter().enumerate() {
        if from <= below || !from.is_finite() {
            return Err(UiDocError::AdaptiveStepOrder {
                from,
                index,
                origin: origin.clone(),
                path: path.render(),
            });
        }
        below = from;
    }
    if !below.is_finite() {
        return Err(UiDocError::AdaptiveWithoutSteps {
            origin: origin.clone(),
            id: id.0.clone(),
            path: path.render(),
        });
    }
    Ok(())
}

pub(super) fn check_measured_box(
    axis: MeasureAxis,
    size: Option<SizeSpec>,
    path: &NodePath,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    let declared = size.map(|size| match axis {
        MeasureAxis::Width => size.w,
        MeasureAxis::Height => size.h,
    });
    if matches!(declared, Some(dim) if dim != Dim::Shrink) {
        return Ok(());
    }
    Err(UiDocError::UnmeasuredAxis {
        origin: origin.clone(),
        path: path.render(),
        axis: axis.name(),
    })
}

pub(super) fn check_adaptive_measure(
    id: &NodeId,
    measure: &Measure,
    size: Option<SizeSpec>,
    path: &NodePath,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    match (measure.axis(), size) {
        (Some(axis), size) => check_measured_box(axis, size, path, origin),
        (None, None) => Ok(()),
        (None, Some(_)) => Err(UiDocError::MeasuredBoxWithoutAxis {
            origin: origin.clone(),
            id: id.0.clone(),
            path: path.render(),
        }),
    }
}

pub(super) fn walk_branches(
    base: &ControlNode,
    steps: &[AdaptiveStep],
    path: &NodePath,
    origin: &SourceUri,
    seen: &mut BTreeSet<String>,
) -> Result<(), UiDocError> {
    let branches = std::iter::once((None, base)).chain(
        steps
            .iter()
            .enumerate()
            .map(|(index, step)| (Some(index), &step.node)),
    );
    walk_exclusive_branches(branches, seen, |(index, node), claimed| {
        let branch = index.map_or_else(
            || path.push("base"),
            |index| path.push(format!("steps[{index}]")),
        );
        walk_module(node, &branch, origin, claimed, Sibling::Only)
    })
}

/// Walks mutually exclusive adaptive/tab branches against a shared prior claim
/// set, then unions what each branch claimed.
pub(super) fn walk_exclusive_branches<B, F>(
    branches: impl IntoIterator<Item = B>,
    seen: &mut BTreeSet<String>,
    mut walk: F,
) -> Result<(), UiDocError>
where
    F: FnMut(B, &mut BTreeSet<String>) -> Result<(), UiDocError>,
{
    let taken = seen.clone();
    for branch in branches {
        let mut claimed = taken.clone();
        walk(branch, &mut claimed)?;
        seen.extend(claimed);
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Sibling {
    Among,
    Measured,
    Only,
}

impl Sibling {
    const fn laid_out_among_siblings(self) -> bool {
        matches!(self, Self::Among | Self::Measured)
    }
}

pub(super) fn check_block_position(
    id: &NodeId,
    path: &NodePath,
    origin: &SourceUri,
    sibling: Sibling,
) -> Result<(), UiDocError> {
    if sibling.laid_out_among_siblings() {
        return Ok(());
    }
    Err(UiDocError::RootBlock {
        origin: origin.clone(),
        id: id.0.clone(),
        path: path.render(),
    })
}

pub(super) fn check_reveal(
    from: f32,
    until: Option<f32>,
    path: &NodePath,
    origin: &SourceUri,
    sibling: Sibling,
) -> Result<(), UiDocError> {
    if sibling != Sibling::Measured {
        return Err(UiDocError::UnmeasuredReveal {
            origin: origin.clone(),
            path: path.render(),
        });
    }
    if !from.is_finite() || from < 0.0 {
        return Err(UiDocError::RevealThreshold {
            from,
            origin: origin.clone(),
            path: path.render(),
        });
    }
    match until {
        Some(until) if !until.is_finite() || until <= from => Err(UiDocError::RevealBand {
            from,
            until,
            origin: origin.clone(),
            path: path.render(),
        }),
        _ => Ok(()),
    }
}
