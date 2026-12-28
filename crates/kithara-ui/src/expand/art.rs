use super::{
    binding_subst::{intern_optional_binding, resolve_text_key, substitute},
    machine::Context,
};
use crate::{
    error::UiDocError,
    ids::Interner,
    module::{ArtRef, BindingRef, ControlNode, Segment, StateArt},
    param::Param,
    render::{ControlArt, document::Presses},
};

pub(super) fn presentation(
    context: &Context<'_>,
    node: &ControlNode,
    path: &str,
    (read, disabled): (Option<&BindingRef>, Option<&BindingRef>),
    interner: &mut Interner,
) -> Result<Option<ControlArt>, UiDocError> {
    let mut mixed = false;
    let (mut items, keyed) = match node {
        ControlNode::Segmented {
            segments, items, ..
        } if !segments.is_empty() => {
            mixed = !matches!(items, Param::Fixed(values) if values.is_empty());
            (segments.clone(), true)
        }
        ControlNode::Button {
            art: Some(art),
            label,
            ..
        }
        | ControlNode::Toggle {
            art: Some(art),
            label,
            ..
        }
        | ControlNode::TabLarge {
            art: Some(art),
            label,
            ..
        }
        | ControlNode::Pressable {
            art: Some(art),
            label,
            ..
        } => (
            vec![Segment {
                key: path.to_owned(),
                label: label.clone(),
                art: *art.clone(),
                hit: None,
            }],
            false,
        ),
        _ => return Ok(None),
    };
    let origin = &context.origin;
    let resolve = |value: &str| substitute(&context.args, origin, value, path);
    let label = |value: &str| -> Result<String, UiDocError> {
        Ok(resolve_text_key(context.text, &resolve(value)?, origin, path)?.to_owned())
    };
    for item in &mut items {
        if keyed {
            item.key = resolve(&item.key)?;
        }
        item.label = label(&item.label)?;
        resolve_images(&mut item.art, &resolve)?;
    }
    let active_label = match node {
        ControlNode::Button {
            active_label: Some(value),
            ..
        } => Some(label(value)?),
        _ => None,
    };
    let presses = match node {
        ControlNode::Pressable {
            secondary,
            double,
            button,
            ..
        } => Presses {
            keys: button.is_some(),
            secondary: secondary.is_some(),
            double: double.is_some(),
        },
        _ => Presses {
            keys: true,
            ..Presses::default()
        },
    };
    Ok(Some(ControlArt {
        items,
        keyed,
        mixed,
        active_label,
        presses,
        read: intern_optional_binding(interner, read, origin)?,
        disabled: intern_optional_binding(interner, disabled, origin)?,
    }))
}

fn resolve_images(
    art: &mut StateArt,
    resolve: &impl Fn(&str) -> Result<String, UiDocError>,
) -> Result<(), UiDocError> {
    for image in [
        Some(&mut art.normal),
        art.active.as_mut(),
        art.pressed.as_mut(),
        art.disabled.as_mut(),
    ]
    .into_iter()
    .flatten()
    {
        match image {
            ArtRef::Icon(_) => {}
            ArtRef::Outline(name) | ArtRef::Artwork(name) | ArtRef::Sprite { sheet: name, .. } => {
                *name = resolve(name)?;
            }
        }
    }
    Ok(())
}
