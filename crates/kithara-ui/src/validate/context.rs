use std::collections::BTreeSet;

use crate::{
    error::UiDocError,
    ids::SourceUri,
    module::{ContextMenu, ControlNode},
};

pub(crate) fn check_context_tree(
    node: &ControlNode,
    origin: &SourceUri,
    menus: &BTreeSet<String>,
) -> Result<(), UiDocError> {
    check_declared(node.context(), origin, menus, node)?;
    match node {
        ControlNode::Row { children, .. }
        | ControlNode::Column { children, .. }
        | ControlNode::Stage { children, .. } => children
            .iter()
            .try_for_each(|child| check_context_tree(child, origin, menus)),
        ControlNode::Slot { default, .. } => default
            .iter()
            .try_for_each(|child| check_context_tree(child, origin, menus)),
        ControlNode::Adaptive { base, steps, .. } => {
            check_context_tree(base, origin, menus)?;
            steps
                .iter()
                .try_for_each(|step| check_context_tree(&step.node, origin, menus))
        }
        ControlNode::Popover {
            anchor, content, ..
        } => {
            check_context_tree(anchor, origin, menus)?;
            check_context_tree(content, origin, menus)
        }
        ControlNode::Scroll { child, section, .. } => {
            check_context_tree(child, origin, menus)?;
            if let Some(section) = section {
                check_context_tree(&section.header, origin, menus)?;
                check_context_tree(&section.rows, origin, menus)?;
            }
            Ok(())
        }
        ControlNode::Reveal { child, .. }
        | ControlNode::Optional { child, .. }
        | ControlNode::Pressable { child, .. }
        | ControlNode::Object { child, .. }
        | ControlNode::Placed { child, .. }
        | ControlNode::Modal { content: child, .. } => check_context_tree(child, origin, menus),
        _ => Ok(()),
    }
}

fn check_declared(
    declared: Option<&ContextMenu>,
    origin: &SourceUri,
    menus: &BTreeSet<String>,
    node: &ControlNode,
) -> Result<(), UiDocError> {
    let Some(declared) = declared else {
        return Ok(());
    };
    let path = match node {
        ControlNode::Row { id, .. } | ControlNode::Column { id, .. } => {
            id.as_ref().map(|id| id.0.clone())
        }
        ControlNode::Pressable { id, .. } | ControlNode::Knob { id, .. } => Some(id.0.clone()),
        _ => node.leaf_id().map(|id| id.0.clone()),
    }
    .unwrap_or_else(|| "root".to_owned());
    if !menus.contains(&declared.menu) {
        return Err(UiDocError::UnknownContextMenu {
            origin: origin.clone(),
            path: path.clone(),
            menu: declared.menu.clone(),
        });
    }
    if declared.hold_ms == Some(0) {
        return Err(UiDocError::InvalidContextHold {
            origin: origin.clone(),
            path,
            hold_ms: 0,
        });
    }
    Ok(())
}
