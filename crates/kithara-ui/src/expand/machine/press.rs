use super::{
    super::{
        ButtonSpec, HintSpec,
        binding_subst::{intern_optional_binding, intern_text},
        site::ExtraBindings,
        spec::intern_hint,
    },
    expander::{Context, Expander},
};
use crate::{error::UiDocError, module::Interaction};

pub(super) fn pressable_about(
    context: &Context<'_>,
    machine: &mut Expander<'_, '_>,
    name: Option<&str>,
    extra: &ExtraBindings,
    path: &str,
) -> Result<(Option<ButtonSpec>, Option<HintSpec>), UiDocError> {
    let button = name
        .map(|name| {
            Ok::<_, UiDocError>(ButtonSpec {
                active: intern_optional_binding(
                    machine.interner,
                    extra.active.as_ref(),
                    &context.origin,
                )?,
                name: intern_text(context, machine.interner, name, path, &context.origin)?,
            })
        })
        .transpose()?;
    Ok((
        button,
        intern_hint(context, machine, extra.hint.as_ref(), path)?,
    ))
}

mod consts {
    pub(super) const DOUBLE_MS: u64 = 300;
    pub(super) const TOLERANCE: f32 = 8.0;
}

pub(super) fn contextual(double: bool) -> Interaction {
    Interaction::Press {
        hold_ms: None,
        stages: None,
        double_ms: double.then_some(consts::DOUBLE_MS),
        tolerance: consts::TOLERANCE,
    }
}
