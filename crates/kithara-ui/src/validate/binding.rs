use std::collections::BTreeMap;

use super::control::check_scopes;
use crate::{
    error::UiDocError,
    ids::{EndpointId, SourceUri, StateId},
    module::{BindingRef, ControlNode},
    registry::{EndpointCategory, EndpointRegistry, ValueKind},
};

pub(in crate::validate) mod consts {
    use super::*;

    pub(in crate::validate) const BLOCK_HIDDEN: ValueKind = ValueKind::Bool;
}

#[derive(Clone, Copy)]
pub(super) enum BindingSide {
    Read,
    Write,
    ModelWrite,
}

macro_rules! match_inert {
    ($scrutinee:expr => $on_inert:expr, $($arm:pat => $value:expr),+ $(,)?) => {
        match $scrutinee {
            ControlNode::Include { .. }
            | ControlNode::Reveal { .. }
            | ControlNode::Scroll { .. }
            | ControlNode::Stage { .. }
            | ControlNode::Brand { .. }
            | ControlNode::Spacer { .. }
            | ControlNode::Divider { .. }
            | ControlNode::WindowDrag { .. }
            | ControlNode::TitleBar { .. }
            | ControlNode::WindowControls { .. }
            | ControlNode::Glyph { .. }
            | ControlNode::StatusDot { .. }
            | ControlNode::Swatch { .. }
            | ControlNode::DeckTag { .. }
            | ControlNode::Cell { .. }
            | ControlNode::Custom { .. }
            | ControlNode::Shader { .. } => $on_inert,
            $($arm => $value,)+
        }
    };
}

pub(super) use match_inert;

pub(crate) const fn read_kind(control: &ControlNode) -> Option<ValueKind> {
    match_inert!(
        control => None,
        ControlNode::Pressable { .. }
        | ControlNode::PresetSelector { .. }
        | ControlNode::SettingsButton { .. }
        | ControlNode::Select { .. }
        | ControlNode::Slot { select: None, .. } => None,
        ControlNode::DeckSummary { .. }
        | ControlNode::Row { .. }
        | ControlNode::Column { .. }
        | ControlNode::Text { .. }
        | ControlNode::Readout { .. }
        | ControlNode::Search { .. }
        | ControlNode::ContextBar { .. }
        | ControlNode::Slot {
            select: Some(_), ..
        } => Some(ValueKind::Text),
        ControlNode::Optional { .. } => Some(consts::BLOCK_HIDDEN),
        ControlNode::Popover { .. }
        | ControlNode::Modal { .. }
        | ControlNode::Button { .. }
        | ControlNode::NavItem { .. }
        | ControlNode::TabLarge { .. }
        | ControlNode::Toggle { .. }
        | ControlNode::Checkbox { .. }
        | ControlNode::Chip { .. } => Some(ValueKind::Bool),
        ControlNode::Adaptive { .. }
        | ControlNode::Time { .. }
        | ControlNode::Scalar { .. }
        | ControlNode::Meter { .. }
        | ControlNode::Sprite { .. }
        | ControlNode::Lottie { .. }
        | ControlNode::Object { .. }
        | ControlNode::Crossfader { .. }
        | ControlNode::Fader { .. }
        | ControlNode::Knob { .. }
        | ControlNode::Segmented { .. }
        | ControlNode::Vis { .. } => Some(ValueKind::Scalar),
        ControlNode::Bpm { .. } | ControlNode::Wave { .. } => Some(ValueKind::Waveform),
        ControlNode::PortalMap { .. } => Some(ValueKind::PortalMap),
        ControlNode::Range { .. } => Some(ValueKind::Range),
        ControlNode::Table { .. } => Some(ValueKind::Table),
        ControlNode::Tree { .. } => Some(ValueKind::Tree),
        ControlNode::VuStereo { .. } | ControlNode::VuVertical { .. } => Some(ValueKind::Stereo),
        ControlNode::Placed { .. } => Some(ValueKind::Point),
    )
}

/// The endpoint one binding addresses: the vocabulary it belongs to, its name,
/// and the scopes the document filled in.
pub(super) type BindingParts<'a> = (
    EndpointCategory,
    &'a EndpointId,
    &'a BTreeMap<String, String>,
);

/// The endpoint one binding addresses, or nothing when it addresses no
/// endpoint at all.
///
/// A [`BindingRef::View`] and a [`BindingRef::Page`] name state the view keeps
/// for itself, which no application declares and no registry can answer for, so
/// they have no parts of this shape.
pub(super) const fn binding_parts(binding: &BindingRef) -> Option<BindingParts<'_>> {
    match binding {
        BindingRef::Command { id, with } => Some((EndpointCategory::Command, id, with)),
        BindingRef::Parameter { id, with } => Some((EndpointCategory::Parameter, id, with)),
        BindingRef::Telemetry { id, with } => Some((EndpointCategory::Telemetry, id, with)),
        BindingRef::Model { id, with } => Some((EndpointCategory::Model, id, with)),
        BindingRef::View { .. } | BindingRef::Page { .. } => None,
    }
}

/// A view binding names no endpoint, so what is checked is the side it sits on:
/// state reads as a bool, whether it is a flag standing on or a page the state
/// stands at, and is written by a press. A page state named without a page
/// reads as the text of the page it stands at, and a write to it is refused.
fn check_view(
    id: &StateId,
    binding: &BindingRef,
    side: BindingSide,
    expected_kind: Option<ValueKind>,
    path: &str,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    let wrong = |detail: String| UiDocError::BindingDirection {
        detail,
        origin: origin.clone(),
        id: id.0.clone(),
        path: path.to_owned(),
    };
    let wanted = match (binding, side) {
        (BindingRef::Page { name: None, .. }, BindingSide::Read) => ValueKind::Text,
        (BindingRef::Page { name: None, .. }, BindingSide::Write | BindingSide::ModelWrite) => {
            return Err(wrong("a page state is written at a page name".to_owned()));
        }
        (_, BindingSide::Read) => ValueKind::Bool,
        (_, BindingSide::Write | BindingSide::ModelWrite) => ValueKind::Trigger,
    };
    match expected_kind {
        Some(kind) if kind == wanted => Ok(()),
        Some(kind) => Err(wrong(format!("view state reads as {wanted}, not {kind}"))),
        None => Err(wrong("control does not support this side".to_owned())),
    }
}

pub(super) fn check_binding(
    binding: &BindingRef,
    side: BindingSide,
    expected_kind: Option<ValueKind>,
    path: &str,
    origin: &SourceUri,
    endpoints: &dyn EndpointRegistry,
) -> Result<(), UiDocError> {
    if let BindingRef::View { id, .. } | BindingRef::Page { id, .. } = binding {
        return check_view(id, binding, side, expected_kind, path, origin);
    }
    let (category, id, with) = if matches!(side, BindingSide::Read) {
        validate_read_endpoint(binding, path, origin)?
    } else {
        let Some((category, id, with)) = binding_parts(binding) else {
            unreachable!("the view binding is answered above")
        };
        let allowed = matches!(
            (side, category),
            (
                BindingSide::Write,
                EndpointCategory::Command | EndpointCategory::Parameter
            ) | (
                BindingSide::ModelWrite,
                EndpointCategory::Command | EndpointCategory::Parameter | EndpointCategory::Model
            )
        );
        if !allowed {
            return Err(UiDocError::BindingDirection {
                origin: origin.clone(),
                id: id.0.clone(),
                path: path.to_owned(),
                detail: format!("{category} endpoint is not allowed on this side"),
            });
        }
        (category, id, with)
    };
    let Some(endpoint) = endpoints.endpoint(category, id) else {
        return Err(UiDocError::UnknownEndpoint {
            origin: origin.clone(),
            category: category.to_string(),
            id: id.0.clone(),
            path: path.to_owned(),
        });
    };
    let Some(expected_kind) = expected_kind else {
        return Err(UiDocError::BindingDirection {
            origin: origin.clone(),
            id: id.0.clone(),
            path: path.to_owned(),
            detail: "control does not support this side".to_owned(),
        });
    };
    if expected_kind != endpoint.value {
        return Err(UiDocError::BindingType {
            origin: origin.clone(),
            id: id.0.clone(),
            path: path.to_owned(),
            expected: expected_kind.to_string(),
            got: endpoint.value.to_string(),
        });
    }
    check_scopes(id, with, endpoint, path, origin)
}

/// Resolves a read-side endpoint binding, refusing view state and write-only
/// categories with the same diagnostics the slot checks raise.
pub(super) fn validate_read_endpoint<'a>(
    binding: &'a BindingRef,
    path: &str,
    origin: &SourceUri,
) -> Result<BindingParts<'a>, UiDocError> {
    let Some((category, id, with)) = binding_parts(binding) else {
        return Err(UiDocError::BindingDirection {
            origin: origin.clone(),
            id: view_id(binding).to_owned(),
            path: path.to_owned(),
            detail: "view state is not allowed on this side".to_owned(),
        });
    };
    if !matches!(
        category,
        EndpointCategory::Parameter | EndpointCategory::Telemetry | EndpointCategory::Model
    ) {
        return Err(UiDocError::BindingDirection {
            origin: origin.clone(),
            id: id.0.clone(),
            path: path.to_owned(),
            detail: format!("{category} endpoint is not allowed on this side"),
        });
    }
    Ok((category, id, with))
}

/// The refusal of a write declared on a control that makes no gesture: the
/// census records a write only for a gesture, so nothing would ever deliver it.
pub(super) fn gestureless_write(
    binding: &BindingRef,
    path: &str,
    origin: &SourceUri,
) -> UiDocError {
    let id = binding_parts(binding).map_or_else(|| view_id(binding), |(_, id, _)| id.0.as_str());
    UiDocError::BindingDirection {
        origin: origin.clone(),
        id: id.to_owned(),
        path: path.to_owned(),
        detail:
            "control makes no gesture, so a write on it is never delivered; wrap it in a Pressable"
                .to_owned(),
    }
}

fn view_id(binding: &BindingRef) -> &str {
    match binding {
        BindingRef::View { id, .. } | BindingRef::Page { id, .. } => &id.0,
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use kithara_test_utils::kithara;

    use super::*;
    use crate::ids::{EndpointId, StateId};

    fn origin() -> SourceUri {
        SourceUri("test.module.ron".into())
    }

    #[kithara::test]
    fn validate_read_endpoint_accepts_parameter() {
        let binding = BindingRef::Parameter {
            id: EndpointId("deck.gain".into()),
            with: BTreeMap::new(),
        };
        let (category, id, _) =
            validate_read_endpoint(&binding, "root/fader", &origin()).expect("parameter reads");
        assert_eq!(category, EndpointCategory::Parameter);
        assert_eq!(id.0, "deck.gain");
    }

    #[kithara::test]
    fn validate_read_endpoint_rejects_command() {
        let binding = BindingRef::Command {
            id: EndpointId("deck.play".into()),
            with: BTreeMap::new(),
        };
        let error = validate_read_endpoint(&binding, "root/button", &origin()).unwrap_err();
        assert!(matches!(
            error,
            UiDocError::BindingDirection {
                id,
                ..
            } if id == "deck.play"
        ));
    }

    #[kithara::test]
    fn validate_read_endpoint_rejects_view() {
        let binding = BindingRef::View {
            id: StateId("open".into()),
            set: crate::module::ViewSet::Toggle,
            invert: false,
        };
        let error = validate_read_endpoint(&binding, "root/optional", &origin()).unwrap_err();
        assert!(matches!(
            error,
            UiDocError::BindingDirection {
                id,
                detail,
                ..
            } if id == "open" && detail.contains("view state")
        ));
    }
}
