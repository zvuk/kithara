use std::collections::BTreeSet;

use super::{
    binding::{BindingSide, check_binding},
    measure::{
        Sibling, check_adaptive_measure, check_block_position, check_measured_box, check_reveal,
        check_thresholds, walk_branches,
    },
    path::{NodePath, check_block_id, check_id},
    placed::{check_placement, placements},
};
use crate::{
    error::UiDocError,
    ids::{NodeId, SourceUri},
    layout::GeometryError,
    module::{ControlNode, LayerClip, ModuleDoc, Pose},
    registry::{EndpointRegistry, ValueKind},
};

pub(crate) fn check_module_id(doc: &ModuleDoc, origin: &SourceUri) -> Result<(), UiDocError> {
    check_id(&doc.id.0, origin)?;
    if doc.id.0.contains('.') {
        return Err(UiDocError::InvalidId {
            origin: origin.clone(),
            id: doc.id.0.clone(),
            reason: "module id addresses its collapsed state and must not contain '.'".to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn check_module_node_ids(doc: &ModuleDoc, origin: &SourceUri) -> Result<(), UiDocError> {
    let mut seen = BTreeSet::new();
    walk_module(
        &doc.root,
        &NodePath::default(),
        origin,
        &mut seen,
        Sibling::Among,
    )
}

pub(crate) fn check_module_root(doc: &ModuleDoc, origin: &SourceUri) -> Result<(), UiDocError> {
    let ControlNode::Optional { id, .. } = &doc.root else {
        return Ok(());
    };
    let here = NodePath::default().push(format!("Optional({id})"));
    check_block_position(id, &here, origin, Sibling::Only)
}

pub(super) fn claim(
    id: &str,
    path: &NodePath,
    origin: &SourceUri,
    seen: &mut BTreeSet<String>,
) -> Result<(), UiDocError> {
    if !seen.insert(id.to_owned()) {
        return Err(UiDocError::DuplicateId {
            origin: origin.clone(),
            id: id.to_owned(),
            path: path.render(),
        });
    }
    Ok(())
}

pub(super) fn record(
    id: &str,
    path: &NodePath,
    origin: &SourceUri,
    seen: &mut BTreeSet<String>,
) -> Result<(), UiDocError> {
    check_id(id, origin)?;
    claim(id, path, origin, seen)
}

pub(super) fn record_block(
    id: &NodeId,
    path: &NodePath,
    origin: &SourceUri,
    seen: &mut BTreeSet<String>,
) -> Result<(), UiDocError> {
    check_block_id(&id.0, origin)?;
    claim(&id.0, path, origin, seen)
}

/// A stage and what stands in it.
///
/// Names and walks each placement, checking it against its magnet's
/// scene. Other stage children are walked where declared.
fn walk_stage(
    id: &NodeId,
    children: &[ControlNode],
    path: &NodePath,
    origin: &SourceUri,
    seen: &mut BTreeSet<String>,
) -> Result<(), UiDocError> {
    let here = path.push(format!("Stage({id})"));
    record(&id.0, &here, origin, seen)?;
    let scene = placements(children);
    for (index, child) in children.iter().enumerate() {
        let at = here.push(format!("[{index}]"));
        let ControlNode::Placed {
            id,
            read,
            write,
            magnet,
            child,
            ..
        } = child
        else {
            walk_module(child, &at, origin, seen, Sibling::Among)?;
            continue;
        };
        let here = at.push(format!("Placed({id})"));
        record(&id.0, &here, origin, seen)?;
        check_placement(
            read.as_ref(),
            write.as_ref(),
            magnet.as_ref(),
            &scene,
            &here,
            origin,
        )?;
        walk_module(child, &here, origin, seen, Sibling::Only)?;
    }
    Ok(())
}

pub(super) fn walk_module(
    node: &ControlNode,
    path: &NodePath,
    origin: &SourceUri,
    seen: &mut BTreeSet<String>,
    sibling: Sibling,
) -> Result<(), UiDocError> {
    match node {
        ControlNode::Row { .. } | ControlNode::Column { .. } => {
            walk_group(node, path, origin, seen)
        }
        ControlNode::Reveal { .. } => walk_reveal(node, path, origin, seen, sibling),
        ControlNode::Include { id, .. } => {
            record(&id.0, &path.push(format!("Include({id})")), origin, seen)
        }
        ControlNode::Adaptive {
            id,
            measure,
            size,
            base,
            steps,
        } => {
            let here = claim_node("Adaptive", id, (path, origin), seen)?;
            check_adaptive_measure(id, measure, *size, &here, origin)?;
            check_thresholds(id, steps.iter().map(|step| step.from), &here, origin)?;
            walk_branches(base, steps, &here, origin, seen)
        }
        ControlNode::Optional { .. } => walk_optional(node, path, origin, seen, sibling),
        ControlNode::Popover {
            id,
            anchor,
            content,
            ..
        } => {
            let here = claim_node("Popover", id, (path, origin), seen)?;
            walk_module(anchor, &here, origin, seen, Sibling::Only)?;
            walk_module(content, &here, origin, seen, Sibling::Only)
        }
        ControlNode::Modal { id, content, .. } => {
            walk_named_child("Modal", id, content, (path, origin, seen))
        }
        ControlNode::Pressable { id, child, .. } => {
            walk_named_child("Pressable", id, child, (path, origin, seen))
        }
        ControlNode::Scroll { .. } => walk_scroll(node, path, origin, seen),
        ControlNode::Object {
            id,
            layer,
            layer_clip,
            layer_opacity,
            hit_region,
            decorative,
            transform,
            to,
            phase,
            motion,
            child,
        } => {
            let here = claim_node("Object", id, (path, origin), seen)?;
            one_driver(phase.is_some(), motion.is_some(), &here, origin)?;
            let invalid = |source| UiDocError::Geometry {
                origin: origin.clone(),
                path: here.render(),
                source,
            };
            validate_layer(layer.as_deref(), *layer_clip, *layer_opacity).map_err(invalid)?;
            transform
                .validate_track(to.as_ref(), !decorative)
                .map_err(invalid)?;
            if let Some(region) = hit_region {
                region.validate().map_err(invalid)?;
            }
            single_box(transform, to.as_ref(), child, &here, origin)?;
            walk_module(child, &here, origin, seen, Sibling::Only)
        }
        ControlNode::Stage { id, children, .. } => walk_stage(id, children, path, origin, seen),
        ControlNode::Placed { id, .. } => Err(UiDocError::PlacedOutsideStage {
            origin: origin.clone(),
            path: path.push(format!("Placed({id})")).render(),
        }),
        ControlNode::Slot { id, default, .. } => walk_slot(id, default, path, origin, seen),
        leaf => {
            let Some(id) = leaf.leaf_id() else {
                unreachable!("structural ControlNode variants are matched above");
            };
            record(&id.0, &path.push(format!("Control({id})")), origin, seen)
        }
    }
}

fn walk_group(
    node: &ControlNode,
    path: &NodePath,
    origin: &SourceUri,
    seen: &mut BTreeSet<String>,
) -> Result<(), UiDocError> {
    let (ControlNode::Row {
        id,
        size,
        measure,
        write,
        reset,
        entry,
        children,
        ..
    }
    | ControlNode::Column {
        id,
        size,
        measure,
        write,
        reset,
        entry,
        children,
        ..
    }) = node
    else {
        unreachable!("walk_group only receives rows or columns")
    };
    if id.is_none() && write.is_some() {
        return Err(UiDocError::UnaddressedSurface {
            origin: origin.clone(),
            path: path.render(),
        });
    }
    if entry.is_some() && (write.is_none() || reset.is_some()) {
        return Err(UiDocError::UnwritableEntry {
            origin: origin.clone(),
            path: path.render(),
        });
    }
    let here = match id {
        Some(id) => {
            let here = path.push(format!("Group({id})"));
            record(&id.0, &here, origin, seen)?;
            here
        }
        None => path.clone(),
    };
    let among = match measure {
        Some(axis) => {
            check_measured_box(*axis, *size, &here, origin)?;
            Sibling::Measured
        }
        None => Sibling::Among,
    };
    for (index, child) in children.iter().enumerate() {
        walk_module(child, &here.push(format!("[{index}]")), origin, seen, among)?;
    }
    Ok(())
}

fn walk_reveal(
    node: &ControlNode,
    path: &NodePath,
    origin: &SourceUri,
    seen: &mut BTreeSet<String>,
    sibling: Sibling,
) -> Result<(), UiDocError> {
    let ControlNode::Reveal { from, until, child } = node else {
        unreachable!("walk_reveal only receives reveals")
    };
    let here = path.push("Reveal");
    check_reveal(*from, *until, &here, origin, sibling)?;
    walk_module(child, &here, origin, seen, Sibling::Only)
}

fn claim_node(
    kind: &str,
    id: &NodeId,
    path: (&NodePath, &SourceUri),
    seen: &mut BTreeSet<String>,
) -> Result<NodePath, UiDocError> {
    let (path, origin) = path;
    let here = path.push(format!("{kind}({id})"));
    record(&id.0, &here, origin, seen)?;
    Ok(here)
}

fn walk_named_child(
    kind: &str,
    id: &NodeId,
    child: &ControlNode,
    at: (&NodePath, &SourceUri, &mut BTreeSet<String>),
) -> Result<(), UiDocError> {
    let (path, origin, seen) = at;
    let here = claim_node(kind, id, (path, origin), seen)?;
    walk_module(child, &here, origin, seen, Sibling::Only)
}

fn walk_scroll(
    node: &ControlNode,
    path: &NodePath,
    origin: &SourceUri,
    seen: &mut BTreeSet<String>,
) -> Result<(), UiDocError> {
    let ControlNode::Scroll {
        id, child, section, ..
    } = node
    else {
        unreachable!("walk_scroll only receives scroll nodes")
    };
    let here = claim_node("Scroll", id, (path, origin), seen)?;
    walk_module(child, &here, origin, seen, Sibling::Only)?;
    if let Some(section) = section {
        walk_module(&section.header, &here, origin, seen, Sibling::Only)?;
        walk_module(&section.rows, &here, origin, seen, Sibling::Only)?;
    }
    Ok(())
}

fn walk_optional(
    node: &ControlNode,
    path: &NodePath,
    origin: &SourceUri,
    seen: &mut BTreeSet<String>,
    sibling: Sibling,
) -> Result<(), UiDocError> {
    let ControlNode::Optional { id, child, .. } = node else {
        unreachable!("walk_optional only receives optional nodes")
    };
    let here = path.push(format!("Optional({id})"));
    check_block_position(id, &here, origin, sibling)?;
    record_block(id, &here, origin, seen)?;
    walk_module(child, &here, origin, seen, Sibling::Only)
}

fn walk_slot(
    id: &NodeId,
    default: &[ControlNode],
    path: &NodePath,
    origin: &SourceUri,
    seen: &mut BTreeSet<String>,
) -> Result<(), UiDocError> {
    let here = path.push(format!("Slot({id})"));
    record(&id.0, &here, origin, seen)?;
    for (index, child) in default.iter().enumerate() {
        walk_module(
            child,
            &here.push(format!("[{index}]")),
            origin,
            seen,
            Sibling::Among,
        )?;
    }
    Ok(())
}

/// One pose, one thing driving it.
///
/// A motion computes a phase rather than replacing it. Setting both
/// yields two values for one scalar with no clear winner. Rejecting
/// here keeps rendering deterministic.
pub(super) fn one_driver(
    phase: bool,
    motion: bool,
    path: &NodePath,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    if phase && motion {
        return Err(UiDocError::ObjectDrivenTwice {
            origin: origin.clone(),
            path: path.render(),
        });
    }
    Ok(())
}

/// What a pose can reach.
///
/// Translation applies to any subtree because every box shifts equally.
/// Rotation and scale require one box, or group children would turn
/// separately. Controls with native passes or finished lists reject all
/// poses because their picture would not move.
pub(super) fn single_box(
    transform: &Pose,
    to: Option<&Pose>,
    child: &ControlNode,
    path: &NodePath,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    let travels = to.is_some_and(|to| !to.is_still());
    if transform.is_still() && !travels {
        return Ok(());
    }
    if let Some(child) = native_pass(child) {
        return Err(UiDocError::ObjectNative {
            child,
            origin: origin.clone(),
            path: path.render(),
        });
    }
    let turns = transform.turns() || to.is_some_and(Pose::turns);
    let group = match child {
        _ if !turns => return Ok(()),
        ControlNode::Row { .. } => "Row",
        ControlNode::Column { .. } => "Column",
        ControlNode::Stage { .. } => "Stage",
        ControlNode::Slot { .. } => "Slot",
        ControlNode::Scroll { .. } => "Scroll",
        ControlNode::Popover { .. } => "Popover",
        ControlNode::Modal { .. } => "Modal",
        ControlNode::Include { .. } => "Include",
        _ => return Ok(()),
    };
    Err(UiDocError::ObjectGroup {
        origin: origin.clone(),
        path: path.render(),
        child: group,
    })
}

pub(super) const fn native_pass(child: &ControlNode) -> Option<&'static str> {
    match child {
        ControlNode::Shader { .. } => Some("Shader"),
        ControlNode::Vis { .. } => Some("Vis"),
        ControlNode::Table { .. } => Some("Table"),
        ControlNode::Search { .. } => Some("Search"),
        ControlNode::Tree { .. } => Some("Tree"),
        _ => None,
    }
}

pub(crate) fn check_module_bindings(
    doc: &ModuleDoc,
    origin: &SourceUri,
    endpoints: &dyn EndpointRegistry,
) -> Result<(), UiDocError> {
    for (binding, side, kind, path) in [
        (
            doc.footer.as_ref(),
            BindingSide::Read,
            ValueKind::Text,
            "root/footer",
        ),
        (
            doc.drop.as_ref().map(|drop| &drop.write),
            BindingSide::Write,
            ValueKind::Record,
            "root/drop",
        ),
        (
            doc.collapse.as_ref(),
            BindingSide::Write,
            ValueKind::Trigger,
            "root/collapse",
        ),
    ] {
        if let Some(binding) = binding {
            check_binding(binding, side, Some(kind), path, origin, endpoints)?;
        }
    }
    Ok(())
}

fn validate_layer(
    layer: Option<&str>,
    layer_clip: Option<LayerClip>,
    layer_opacity: Option<f32>,
) -> Result<(), GeometryError> {
    if layer.is_some_and(|s| s.trim().is_empty())
        || (layer.is_none() && (layer_clip.is_some() || layer_opacity.is_some()))
    {
        return Err(GeometryError { field: "layer" });
    }
    let opacity = layer_opacity.unwrap_or(1.0);
    GeometryError::check((0.0..=1.0).contains(&opacity), "layer_opacity")?;
    GeometryError::check(layer_clip.is_none_or(LayerClip::valid), "layer_clip")
}
