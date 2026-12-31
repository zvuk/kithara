use std::cell::Cell;

use crate::{
    engine::{Descriptor, KnobInput, SignedInput},
    expand::Binding,
    mount::scalar::knob::host::sample,
    render::{ReadValue, Skin, document::Ctx},
};

/// A retained knob reads its current value and availability before input.
#[derive(Clone, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct KnobPlan {
    #[field(get, vis = "pub(super)")]
    path: String,
    disabled: Option<Binding>,
    read: Option<Binding>,
    /// The endpoint a signed dial turns.
    owner: Option<String>,
    inert: Cell<bool>,
    input: Cell<KnobInput>,
}

impl KnobPlan {
    pub(super) fn descriptor(&self) -> Option<Descriptor> {
        (!self.inert.get())
            .then(|| Descriptor::knob(self.path.clone(), self.input.get(), self.owner.clone()))
    }

    /// Takes the value the owner reports. A dial without a value it can show has
    /// nothing to turn, so it is inert.
    fn follow(&self, value: Option<ReadValue<'_>>, ctx: Ctx<'_, '_>) -> bool {
        let input = self.input.get();
        let next = match value {
            Some(ReadValue::Scalar(position)) if input.signed.is_some() => input.at(position),
            value => sample(value.as_ref()).map(|current| KnobInput { current, ..input }),
        };
        if let Some(next) = next {
            self.input.set(next);
        }
        let inert = next.is_none() || ctx.flag(self.disabled.as_ref());
        self.inert.replace(inert) != inert
    }

    pub(super) fn input(owner_resets: bool, skin: &Skin) -> KnobInput {
        KnobInput {
            owner_resets,
            current: 0.0,
            drag_range: skin.knob.drag_range,
            fine_drag: skin.knob.fine_drag,
            step: skin.knob.wheel_step,
            signed: None,
        }
    }

    pub(super) const fn is_inert(&self) -> bool {
        self.inert.get()
    }

    pub(super) fn reread(&self, ctx: Ctx<'_, '_>) -> bool {
        self.follow(self.read.as_ref().and_then(|read| ctx.read(read)), ctx)
    }

    pub(super) fn resolved(
        path: &str,
        input: KnobInput,
        (disabled, read): (Option<&Binding>, Option<&Binding>),
        value: Option<ReadValue<'_>>,
        ctx: Ctx<'_, '_>,
    ) -> Self {
        let plan = Self {
            path: path.to_owned(),
            disabled: disabled.cloned(),
            read: read.cloned(),
            owner: read
                .filter(|_| input.signed.is_some())
                .map(|read| ctx.ui.resolve(read.key).to_owned()),
            inert: Cell::new(false),
            input: Cell::new(input),
        };
        plan.follow(value, ctx);
        plan
    }

    /// The travel is half as long as the domain, and so is a step.
    pub(super) fn signed_input(presses: bool, skin: &Skin) -> KnobInput {
        let metrics = skin.bipolar_knob;
        KnobInput {
            current: KnobInput::RESET,
            drag_range: metrics.drag_range,
            fine_drag: skin.knob.fine_drag,
            step: metrics.step / 2.0,
            owner_resets: false,
            signed: Some(SignedInput {
                presses,
                detent: metrics.detent,
                position: 0.0,
            }),
        }
    }
}
