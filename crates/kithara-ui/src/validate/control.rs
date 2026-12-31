use std::collections::{BTreeMap, BTreeSet};

use super::{
    binding::{
        BindingSide, binding_parts, check_binding, gestureless_write, validate_read_endpoint,
    },
    slots::{column_writes, primary, read_slots, write_slots},
};
use crate::{
    error::UiDocError,
    expand::{ControlSite, scoped_key},
    ids::{EndpointId, SourceUri},
    module::{BindingRef, ControlNode, KnobStyle, TableColumn},
    registry::{EndpointRegistry, ValueKind},
};

pub(crate) fn check_controls(
    site: ControlSite<'_>,
    origin: &SourceUri,
    endpoints: &dyn EndpointRegistry,
    kinds: &BTreeSet<String>,
) -> Result<(), UiDocError> {
    check_context_scope(site, origin)?;
    check_knob_label(site, origin)?;
    check_custom_kind(site, origin, kinds)?;
    if matches!(site.control, ControlNode::Table { .. }) {
        check_table(
            site.columns,
            site.columns_state,
            site.path,
            origin,
            endpoints,
        )?;
    }
    for (binding, kind) in read_slots(site) {
        check_binding(
            binding,
            BindingSide::Read,
            kind,
            site.path,
            origin,
            endpoints,
        )?;
    }
    if let Some(binding) = site.write
        && primary(site.control).is_none()
    {
        return Err(gestureless_write(binding, site.path, origin));
    }
    for slot in write_slots(site) {
        let Some(binding) = slot.binding else {
            continue;
        };
        check_binding(
            binding,
            slot.side,
            Some(slot.kind),
            site.path,
            origin,
            endpoints,
        )?;
    }
    for (_, binding, _, kind) in column_writes(site) {
        check_binding(
            &binding,
            BindingSide::Write,
            Some(kind),
            site.path,
            origin,
            endpoints,
        )?;
    }
    check_routing_bindings(site, origin)
}

#[cfg(feature = "render")]
pub(crate) fn check_artworks(
    site: ControlSite<'_>,
    origin: &SourceUri,
    declared: &BTreeMap<String, String>,
) -> Result<(), UiDocError> {
    for name in site.artworks.into_iter().flatten() {
        if !declared.contains_key(name) && crate::lottie::builtin_artwork(name).is_none() {
            return Err(UiDocError::UnknownArtwork {
                origin: origin.clone(),
                name: name.to_owned(),
                path: site.path.to_owned(),
            });
        }
    }
    Ok(())
}

/// Refuses a document that names an extension the application never
/// registered, so the kind a host resolves at mount is one it already has.
fn check_custom_kind(
    site: ControlSite<'_>,
    origin: &SourceUri,
    kinds: &BTreeSet<String>,
) -> Result<(), UiDocError> {
    let ControlNode::Custom { kind, .. } = site.control else {
        return Ok(());
    };
    if kinds.contains(kind) {
        return Ok(());
    }
    Err(UiDocError::UnknownCustomKind {
        origin: origin.clone(),
        path: site.path.to_owned(),
        kind: kind.clone(),
    })
}

pub(crate) fn shader_uniform_kind(
    name: &str,
    binding: &BindingRef,
    path: &str,
    origin: &SourceUri,
    endpoints: &dyn EndpointRegistry,
) -> Result<ValueKind, UiDocError> {
    let (category, id, with) = validate_read_endpoint(binding, path, origin)?;
    let Some(endpoint) = endpoints.endpoint(category, id) else {
        return Err(UiDocError::UnknownEndpoint {
            origin: origin.clone(),
            category: category.to_string(),
            id: id.0.clone(),
            path: path.to_owned(),
        });
    };
    if !matches!(
        endpoint.value,
        ValueKind::Bool | ValueKind::Scalar | ValueKind::Stereo
    ) {
        return Err(UiDocError::Shader {
            origin: origin.clone(),
            path: path.to_owned(),
            detail: format!(
                "uniform {name:?} binds {kind} endpoint {id:?}; expected Bool, Scalar, or Stereo",
                kind = endpoint.value,
                id = id.0,
            ),
        });
    }
    check_scopes(id, with, endpoint, path, origin)?;
    Ok(endpoint.value)
}

pub(super) fn check_context_scope(
    site: ControlSite<'_>,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    let ControlNode::ContextBar { scope_items, .. } = site.control else {
        return Ok(());
    };
    let enabled = !scope_items.is_empty();
    if enabled == site.scope.is_some() && enabled == site.write.is_some() {
        return Ok(());
    }
    Err(UiDocError::InvalidContextScope {
        origin: origin.clone(),
        path: site.path.to_owned(),
    })
}

fn check_routing_bindings(site: ControlSite<'_>, origin: &SourceUri) -> Result<(), UiDocError> {
    let modes = match site.control {
        ControlNode::BipolarKnob { .. } => None,
        ControlNode::DualRingKnob {
            items, off_index, ..
        }
        | ControlNode::RouteBar {
            items, off_index, ..
        } => Some((items, off_index)),
        _ => return Ok(()),
    };
    let missing = [
        ("read", site.read, true),
        ("write", site.write, true),
        ("mode", site.mode, modes.is_some()),
        ("write_mode", site.writes.mode, modes.is_some()),
    ]
    .into_iter()
    .find_map(|(field, binding, needed)| (needed && binding.is_none()).then_some(field));
    if let Some(field) = missing {
        return Err(UiDocError::MissingBinding {
            field,
            origin: origin.clone(),
            path: site.path.to_owned(),
        });
    }
    let Some((items, off)) = modes else {
        return Ok(());
    };
    let key = |binding: Option<&BindingRef>| {
        binding
            .and_then(binding_parts)
            .map(|(_, id, with)| scoped_key(&id.0, with))
    };
    let amount = [key(site.read), key(site.write)];
    let (field, detail) = if items.is_empty() {
        ("items", "names no mode".to_owned())
    } else if let Some(off) = off.filter(|off| *off >= items.len()) {
        (
            "off_index",
            format!("{off} is outside the {} modes", items.len()),
        )
    } else if amount.contains(&key(site.mode)) {
        (
            "mode",
            "must read a separate endpoint from the amount".to_owned(),
        )
    } else if amount.contains(&key(site.writes.mode)) {
        (
            "write_mode",
            "must write a separate endpoint from the amount".to_owned(),
        )
    } else {
        return Ok(());
    };
    Err(UiDocError::InvalidModes {
        field,
        detail,
        origin: origin.clone(),
        path: site.path.to_owned(),
    })
}

fn check_knob_label(site: ControlSite<'_>, origin: &SourceUri) -> Result<(), UiDocError> {
    match site.control {
        ControlNode::Knob {
            style: KnobStyle::Small,
            label: Some(_),
            ..
        } => Err(UiDocError::SmallKnobLabel {
            origin: origin.clone(),
            path: site.path.to_owned(),
        }),
        _ => Ok(()),
    }
}

pub(super) fn check_table(
    columns: &[TableColumn],
    columns_state: Option<&BindingRef>,
    path: &str,
    origin: &SourceUri,
    endpoints: &dyn EndpointRegistry,
) -> Result<(), UiDocError> {
    let Some(binding) = columns_state else {
        return Ok(());
    };
    let (category, id, with) = validate_read_endpoint(binding, path, origin)?;
    for column in columns {
        let derived = EndpointId(format!("{}.{}", id.0, column.id()));
        let Some(endpoint) = endpoints.endpoint(category, &derived) else {
            continue;
        };
        if endpoint.value != ValueKind::Bool {
            return Err(UiDocError::BindingType {
                origin: origin.clone(),
                id: derived.0,
                path: path.to_owned(),
                expected: ValueKind::Bool.to_string(),
                got: endpoint.value.to_string(),
            });
        }
        check_scopes(&derived, with, endpoint, path, origin)?;
    }
    Ok(())
}

pub(super) fn check_scopes(
    id: &EndpointId,
    with: &BTreeMap<String, String>,
    endpoint: &crate::registry::EndpointDesc,
    path: &str,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    for scope in &endpoint.scopes {
        if !with.contains_key(scope) {
            return Err(UiDocError::MissingScope {
                origin: origin.clone(),
                id: id.0.clone(),
                scope: scope.clone(),
                path: path.to_owned(),
            });
        }
    }
    for scope in with.keys() {
        if !endpoint.scopes.contains(scope) {
            return Err(UiDocError::UnknownScope {
                origin: origin.clone(),
                id: id.0.clone(),
                scope: scope.clone(),
                path: path.to_owned(),
            });
        }
    }
    Ok(())
}
