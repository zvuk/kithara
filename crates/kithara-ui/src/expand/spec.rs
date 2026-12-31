use super::{
    Binding, ColorSpec, ControlSpec, CrossfaderSide, HintSpec,
    binding_subst::{
        intern_binding, intern_optional_binding, intern_optional_text, intern_text, intern_texts,
        resolve_text_key,
    },
    machine::{Context, Expander},
    site::ExtraBindings,
};
use crate::{
    error::UiDocError,
    ids::{InternId, Interner, SourceUri},
    module::{
        BindingRef, ColorSource, ControlNode, CrossfaderSide as DeclaredSide, HintSource,
        TableColumn, TableFrame,
    },
    shader::{self, ShaderUniform},
    validate,
};

macro_rules! req_label {
    ($context:expr, $machine:expr, $text:expr, $path:expr) => {
        intern_text($context, $machine.interner, $text, $path, &$context.origin)?
    };
}

macro_rules! opt_label {
    ($context:expr, $machine:expr, $text:expr, $path:expr) => {
        optional_text($context, $machine, $text, $path)?
    };
}

pub(super) fn control_spec(
    context: &Context<'_>,
    control: &ControlNode,
    extra: &ExtraBindings,
    path: &str,
    machine: &mut Expander<'_, '_>,
) -> Result<Option<ControlSpec>, UiDocError> {
    let spec = match control {
        ControlNode::Glyph { .. } => glyph_spec(context, machine, control, extra, path),
        ControlNode::Shader { source, .. } => shader_spec(context, machine, source, extra, path),
        ControlNode::Custom { kind, .. } => Ok(ControlSpec::Custom {
            kind: machine.interner.intern(kind, &context.origin)?,
        }),
        ControlNode::Lottie { .. } => lottie_spec(context, machine, control, extra, path),
        ControlNode::Sprite { sheet, seconds, .. } => Ok(ControlSpec::Sprite {
            sheet: req_label!(context, machine, sheet, path),
            seconds: *seconds,
        }),
        ControlNode::TitleBar { label, .. } => Ok(ControlSpec::TitleBar {
            label: req_label!(context, machine, label, path),
        }),
        ControlNode::Text { .. } => text_spec(context, machine, control, extra, path),
        ControlNode::Wave { style, .. } => Ok(ControlSpec::Wave {
            style: *style,
            zoom: intern_optional_binding(machine.interner, extra.zoom.as_ref(), &context.origin)?,
        }),
        ControlNode::Table { .. } => table_spec(context, machine, control, extra, path),
        ControlNode::Search { .. } => Ok(ControlSpec::Search),
        ControlNode::Tree { .. } => Ok(ControlSpec::Tree {
            query: optional_binding(context, machine, extra.query.as_ref())?,
            search: extra.query.is_some() || extra.writes.query.is_some(),
            toggle: extra.writes.toggle.is_some(),
        }),
        ControlNode::ContextBar { scope_items, .. } => Ok(ControlSpec::ContextBar {
            scope_items: intern_texts(
                context,
                machine.interner,
                scope_items,
                path,
                &context.origin,
            )?,
            scope: intern_optional_binding(
                machine.interner,
                extra.scope.as_ref(),
                &context.origin,
            )?,
        }),
        ControlNode::Segmented { items, .. } => {
            let items = context.param(items, path)?;
            Ok(ControlSpec::Segmented {
                items: intern_texts(context, machine.interner, &items, path, &context.origin)?,
            })
        }
        ControlNode::Select { label, options, .. } => Ok(ControlSpec::Select {
            label: req_label!(context, machine, label, path),
            options: intern_texts(context, machine.interner, options, path, &context.origin)?,
        }),
        ControlNode::StatusDot {
            label,
            dot_size,
            tone,
            active_tone,
            ..
        } => Ok(ControlSpec::StatusDot {
            label: req_label!(context, machine, label, path),
            dot_size: *dot_size,
            tone: *tone,
            active_tone: *active_tone,
            active: optional_binding(context, machine, extra.active.as_ref())?,
        }),
        ControlNode::Swatch { role, label, .. } => Ok(ControlSpec::Swatch {
            role: *role,
            label: req_label!(context, machine, label, path),
        }),
        ControlNode::DeckTag { .. } => deck_tag_spec(context, machine, control, extra, path),
        _ => return scalar_spec(context, control, extra, path, machine),
    };
    spec.map(Some)
}

fn scalar_spec(
    context: &Context<'_>,
    control: &ControlNode,
    extra: &ExtraBindings,
    path: &str,
    machine: &mut Expander<'_, '_>,
) -> Result<Option<ControlSpec>, UiDocError> {
    let spec = match control {
        ControlNode::Knob {
            label,
            style,
            origin,
            ..
        } => Ok(ControlSpec::Knob {
            label: optional_text(context, machine, label.as_deref(), path)?,
            style: *style,
            origin: *origin,
            resets: extra.writes.reset.is_some(),
            disabled: optional_binding(context, machine, extra.disabled.as_ref())?,
            hint: intern_hint(context, machine, extra.hint.as_ref(), path)?,
        }),
        ControlNode::BipolarKnob { .. } => bipolar_spec(context, machine, control, extra, path),
        ControlNode::DualRingKnob {
            selector,
            title,
            items,
            off_index,
            ..
        } => Ok(ControlSpec::DualRingKnob {
            selector: *selector,
            title: optional_text(context, machine, title.as_deref(), path)?,
            mode: mode_binding(context, machine, extra, path)?,
            items: intern_texts(context, machine.interner, items, path, &context.origin)?,
            off: *off_index,
            disabled: optional_binding(context, machine, extra.disabled.as_ref())?,
            hint: intern_hint(context, machine, extra.hint.as_ref(), path)?,
        }),
        ControlNode::RouteBar {
            items, off_index, ..
        } => Ok(ControlSpec::RouteBar {
            mode: mode_binding(context, machine, extra, path)?,
            items: intern_texts(context, machine.interner, items, path, &context.origin)?,
            off: *off_index,
            disabled: optional_binding(context, machine, extra.disabled.as_ref())?,
            hint: intern_hint(context, machine, extra.hint.as_ref(), path)?,
        }),
        ControlNode::Crossfader { .. } => crossfader_spec(context, machine, control, extra),
        _ => return caption_spec(context, control, path, machine),
    };
    spec.map(Some)
}

fn bipolar_spec(
    context: &Context<'_>,
    machine: &mut Expander<'_, '_>,
    control: &ControlNode,
    extra: &ExtraBindings,
    path: &str,
) -> Result<ControlSpec, UiDocError> {
    let ControlNode::BipolarKnob {
        label, dot, codes, ..
    } = control
    else {
        unreachable!("only bipolar knobs reach their compiler");
    };
    Ok(ControlSpec::BipolarKnob {
        label: optional_text(context, machine, label.as_deref(), path)?,
        dot: *dot,
        codes: match codes {
            Some([left, centre, right]) => Some([
                req_label!(context, machine, left, path),
                req_label!(context, machine, centre, path),
                req_label!(context, machine, right, path),
            ]),
            None => None,
        },
        presses: extra.writes.press.is_some(),
        disabled: optional_binding(context, machine, extra.disabled.as_ref())?,
        hint: intern_hint(context, machine, extra.hint.as_ref(), path)?,
    })
}

fn shader_spec(
    context: &Context<'_>,
    machine: &mut Expander<'_, '_>,
    source: &str,
    extra: &ExtraBindings,
    path: &str,
) -> Result<ControlSpec, UiDocError> {
    let loaded =
        context
            .set
            .shader(&context.origin, source)
            .ok_or_else(|| UiDocError::NotFound {
                origin: context.origin.clone(),
                rel: source.to_owned(),
            })?;
    let fields = extra
        .uniforms
        .iter()
        .map(|(name, _)| name.clone())
        .collect::<Vec<String>>();
    let uniforms = extra
        .uniforms
        .iter()
        .map(|(name, binding)| {
            Ok(ShaderUniform {
                kind: validate::shader_uniform_kind(
                    name,
                    binding,
                    path,
                    &context.origin,
                    machine.endpoints,
                )?,
                name: machine.interner.intern(name, &context.origin)?,
                read: intern_binding(machine.interner, binding, &context.origin)?,
            })
        })
        .collect::<Result<Vec<_>, UiDocError>>()?;
    Ok(ControlSpec::Shader(shader::compile(
        machine.shaders,
        &loaded.text,
        &loaded.uri,
        path,
        uniforms,
        &fields,
    )?))
}

fn glyph_spec(
    context: &Context<'_>,
    machine: &mut Expander<'_, '_>,
    control: &ControlNode,
    extra: &ExtraBindings,
    path: &str,
) -> Result<ControlSpec, UiDocError> {
    let ControlNode::Glyph {
        icon,
        active_icon,
        style,
        active_color,
        ..
    } = control
    else {
        unreachable!("glyph_spec is called only for a glyph")
    };
    Ok(ControlSpec::Glyph {
        icon: context.param(icon, path)?,
        active_icon: context.optional_param(active_icon.as_ref(), path)?,
        style: *style,
        color: intern_optional_color(machine.interner, extra.color.as_ref(), &context.origin)?,
        active_color: context.optional_param(active_color.as_ref(), path)?,
        active: optional_binding(context, machine, extra.active.as_ref())?,
    })
}

fn text_spec(
    context: &Context<'_>,
    machine: &mut Expander<'_, '_>,
    control: &ControlNode,
    extra: &ExtraBindings,
    path: &str,
) -> Result<ControlSpec, UiDocError> {
    let ControlNode::Text {
        elide,
        style,
        label,
        align,
        active_color,
        hide_when_active,
        font,
        weight,
        ..
    } = control
    else {
        unreachable!("text_spec is called only for text")
    };
    Ok(ControlSpec::Text {
        elide: *elide,
        style: *style,
        label: optional_text(context, machine, label.as_deref(), path)?,
        color: intern_optional_color(machine.interner, extra.color.as_ref(), &context.origin)?,
        active_color: *active_color,
        hide_when_active: *hide_when_active,
        active: optional_binding(context, machine, extra.active.as_ref())?,
        align: *align,
        font: context.optional_param(font.as_ref(), path)?,
        weight: context.optional_param(weight.as_ref(), path)?,
        hint: intern_hint(context, machine, extra.hint.as_ref(), path)?,
    })
}

pub(in crate::expand) fn intern_hint(
    context: &Context<'_>,
    machine: &mut Expander<'_, '_>,
    hint: Option<&HintSource>,
    path: &str,
) -> Result<Option<HintSpec>, UiDocError> {
    hint.map(|hint| match hint {
        HintSource::Text(text) => {
            intern_text(context, machine.interner, text, path, &context.origin).map(HintSpec::Text)
        }
        HintSource::Read(read) => {
            intern_binding(machine.interner, read, &context.origin).map(HintSpec::Read)
        }
    })
    .transpose()
}

fn crossfader_spec(
    context: &Context<'_>,
    machine: &mut Expander<'_, '_>,
    control: &ControlNode,
    extra: &ExtraBindings,
) -> Result<ControlSpec, UiDocError> {
    let ControlNode::Crossfader { ticks, .. } = control else {
        unreachable!("crossfader_spec is called only for a crossfader")
    };
    Ok(ControlSpec::Crossfader {
        ticks: *ticks,
        left: intern_side(context, machine, extra.sides[0].as_ref())?,
        right: intern_side(context, machine, extra.sides[1].as_ref())?,
    })
}

fn mode_binding(
    context: &Context<'_>,
    machine: &mut Expander<'_, '_>,
    extra: &ExtraBindings,
    path: &str,
) -> Result<Binding, UiDocError> {
    optional_binding(context, machine, extra.mode.as_ref())?.ok_or_else(|| {
        UiDocError::MissingBinding {
            origin: context.origin.clone(),
            path: path.to_owned(),
            field: "mode",
        }
    })
}

fn intern_side(
    context: &Context<'_>,
    machine: &mut Expander<'_, '_>,
    side: Option<&DeclaredSide>,
) -> Result<Option<CrossfaderSide>, UiDocError> {
    let Some(side) = side else {
        return Ok(None);
    };
    Ok(Some(CrossfaderSide {
        deck: side.deck,
        master: optional_binding(context, machine, side.master.as_ref())?,
        active: optional_binding(context, machine, side.active.as_ref())?,
    }))
}

fn deck_tag_spec(
    context: &Context<'_>,
    machine: &mut Expander<'_, '_>,
    control: &ControlNode,
    extra: &ExtraBindings,
    path: &str,
) -> Result<ControlSpec, UiDocError> {
    let ControlNode::DeckTag { deck, .. } = control else {
        unreachable!("deck_tag_spec is called only for a deck tag")
    };
    Ok(ControlSpec::DeckTag {
        deck: context.param(deck, path)?,
        master: optional_binding(context, machine, extra.master.as_ref())?,
        active: optional_binding(context, machine, extra.active.as_ref())?,
    })
}

fn caption_spec(
    context: &Context<'_>,
    control: &ControlNode,
    path: &str,
    machine: &mut Expander<'_, '_>,
) -> Result<Option<ControlSpec>, UiDocError> {
    let spec = match control {
        ControlNode::NavItem {
            label,
            hint,
            icon,
            style,
            ..
        } => ControlSpec::NavItem {
            label: req_label!(context, machine, label, path),
            hint: opt_label!(context, machine, hint.as_deref(), path),
            icon: context.param(icon, path)?,
            style: *style,
        },
        ControlNode::TabLarge { label, side, .. } => ControlSpec::TabLarge {
            label: req_label!(context, machine, label, path),
            side: *side,
        },
        ControlNode::Button {
            label,
            icon,
            active_label,
            style,
            frame,
            ..
        } => ControlSpec::Button {
            label: req_label!(context, machine, label, path),
            icon: context.optional_param(icon.as_ref(), path)?,
            active_label: opt_label!(context, machine, active_label.as_deref(), path),
            style: *style,
            frame: *frame,
        },
        ControlNode::Bpm { placeholder, .. } => ControlSpec::Bpm {
            placeholder: opt_label!(context, machine, placeholder.as_deref(), path),
        },
        ControlNode::Fader { style, label, .. } => ControlSpec::Fader {
            style: *style,
            label: opt_label!(context, machine, label.as_deref(), path),
        },
        ControlNode::Cell {
            label, highlighted, ..
        } => ControlSpec::Cell {
            label: opt_label!(context, machine, label.as_deref(), path),
            highlighted: *highlighted,
        },
        ControlNode::Readout {
            label,
            tone,
            framed,
            ..
        } => ControlSpec::Readout {
            label: opt_label!(context, machine, label.as_deref(), path),
            tone: *tone,
            framed: *framed,
        },
        ControlNode::Chip { label, style, .. } => ControlSpec::Chip {
            label: req_label!(context, machine, label, path),
            style: *style,
        },
        _ => return Ok(fixed_control_spec(control)),
    };
    Ok(Some(spec))
}

fn lottie_spec(
    context: &Context<'_>,
    machine: &mut Expander<'_, '_>,
    control: &ControlNode,
    extra: &ExtraBindings,
    path: &str,
) -> Result<ControlSpec, UiDocError> {
    let ControlNode::Lottie {
        artwork,
        active_artwork,
        seconds,
        ..
    } = control
    else {
        unreachable!("lottie_spec is called only for an artwork")
    };
    Ok(ControlSpec::Lottie {
        artwork: intern_text(context, machine.interner, artwork, path, &context.origin)?,
        active_artwork: intern_optional_text(
            context,
            machine.interner,
            active_artwork.as_deref(),
            path,
            &context.origin,
        )?,
        active: optional_binding(context, machine, extra.active.as_ref())?,
        seconds: *seconds,
    })
}

fn fixed_control_spec(control: &ControlNode) -> Option<ControlSpec> {
    match control {
        ControlNode::DeckSummary { style, .. } => Some(ControlSpec::DeckSummary { style: *style }),
        ControlNode::Brand { .. } => Some(ControlSpec::Brand),
        ControlNode::Spacer { .. } => Some(ControlSpec::Spacer),
        ControlNode::Divider { .. } => Some(ControlSpec::Divider),
        ControlNode::PresetSelector { .. } => Some(ControlSpec::PresetSelector),
        ControlNode::SettingsButton { .. } => Some(ControlSpec::SettingsButton),
        ControlNode::WindowDrag { .. } => Some(ControlSpec::WindowDrag),
        ControlNode::WindowControls { style, .. } => {
            Some(ControlSpec::WindowControls { style: *style })
        }
        ControlNode::Time { .. } => Some(ControlSpec::Time),
        ControlNode::Scalar { format, framed, .. } => Some(ControlSpec::Scalar {
            format: *format,
            framed: *framed,
        }),
        ControlNode::Vis { .. } => Some(ControlSpec::Vis),

        ControlNode::PortalMap { .. } => Some(ControlSpec::PortalMap),
        ControlNode::Range { .. } => Some(ControlSpec::Range),
        ControlNode::Toggle { .. } => Some(ControlSpec::Toggle),
        ControlNode::Checkbox { .. } => Some(ControlSpec::Checkbox),
        ControlNode::Meter { .. } => Some(ControlSpec::Meter),
        ControlNode::VuStereo { style, .. } => Some(ControlSpec::VuStereo { style: *style }),
        ControlNode::VuVertical { ticks, style, .. } => Some(ControlSpec::VuVertical {
            ticks: *ticks,
            style: *style,
        }),
        ControlNode::Row { .. }
        | ControlNode::Adaptive { .. }
        | ControlNode::Column { .. }
        | ControlNode::Scroll { .. }
        | ControlNode::Include { .. }
        | ControlNode::Object { .. }
        | ControlNode::Optional { .. }
        | ControlNode::Popover { .. }
        | ControlNode::Modal { .. }
        | ControlNode::Reveal { .. }
        | ControlNode::Placed { .. }
        | ControlNode::Pressable { .. }
        | ControlNode::Stage { .. }
        | ControlNode::Slot { .. }
        | ControlNode::Glyph { .. }
        | ControlNode::Crossfader { .. }
        | ControlNode::TitleBar { .. }
        | ControlNode::Text { .. }
        | ControlNode::NavItem { .. }
        | ControlNode::TabLarge { .. }
        | ControlNode::Button { .. }
        | ControlNode::Bpm { .. }
        | ControlNode::Fader { .. }
        | ControlNode::Wave { .. }
        | ControlNode::Shader { .. }
        | ControlNode::Custom { .. }
        | ControlNode::Lottie { .. }
        | ControlNode::Sprite { .. }
        | ControlNode::Table { .. }
        | ControlNode::Search { .. }
        | ControlNode::Tree { .. }
        | ControlNode::ContextBar { .. }
        | ControlNode::Segmented { .. }
        | ControlNode::Select { .. }
        | ControlNode::StatusDot { .. }
        | ControlNode::Swatch { .. }
        | ControlNode::DeckTag { .. }
        | ControlNode::Cell { .. }
        | ControlNode::Readout { .. }
        | ControlNode::Chip { .. }
        | ControlNode::Knob { .. }
        | ControlNode::BipolarKnob { .. }
        | ControlNode::DualRingKnob { .. }
        | ControlNode::RouteBar { .. } => None,
    }
}

fn optional_text(
    context: &Context<'_>,
    machine: &mut Expander<'_, '_>,
    label: Option<&str>,
    path: &str,
) -> Result<Option<InternId>, UiDocError> {
    intern_optional_text(context, machine.interner, label, path, &context.origin)
}

fn optional_binding(
    context: &Context<'_>,
    machine: &mut Expander<'_, '_>,
    binding: Option<&BindingRef>,
) -> Result<Option<Binding>, UiDocError> {
    intern_optional_binding(machine.interner, binding, &context.origin)
}

pub(in crate::expand) fn intern_optional_color(
    interner: &mut Interner,
    source: Option<&ColorSource>,
    origin: &SourceUri,
) -> Result<Option<ColorSpec>, UiDocError> {
    source
        .map(|source| source.try_map(|read| intern_binding(interner, read, origin)))
        .transpose()
}

fn table_spec(
    context: &Context<'_>,
    machine: &mut Expander<'_, '_>,
    control: &ControlNode,
    extra: &ExtraBindings,
    path: &str,
) -> Result<ControlSpec, UiDocError> {
    let ControlNode::Table {
        columns,
        footer,
        padding_left,
        padding_right,
        ..
    } = control
    else {
        unreachable!("table_spec is called only for a table")
    };
    let columns = context
        .optional_param(columns.as_ref(), path)?
        .unwrap_or_default();
    let frame = TableFrame::new(*padding_left, *padding_right, *footer);
    let mut resolved: Vec<TableColumn> = Vec::with_capacity(columns.len());
    for (index, column) in columns.iter().enumerate() {
        let label = resolve_text_key(
            context.text,
            column.label(),
            &context.origin,
            &format!("{path}/columns/{index}/label"),
        )?;
        let mut resolved_column = TableColumn::new(
            column.id(),
            label,
            column.style(),
            column.width(),
            column.flexible(),
        );
        if let Some(write) = column.write() {
            resolved_column = resolved_column.with_write(context.substitute(write, path)?);
        }
        resolved.push(resolved_column);
    }
    Ok(ControlSpec::Table {
        columns: resolved,
        status: intern_optional_binding(machine.interner, extra.status.as_ref(), &context.origin)?,
        frame,
        columns_state: intern_optional_binding(
            machine.interner,
            extra.columns_state.as_ref(),
            &context.origin,
        )?,
        width: intern_optional_binding(
            machine.interner,
            extra.writes.width.as_ref(),
            &context.origin,
        )?,
    })
}
