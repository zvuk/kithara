use crate::{module::DualRingSelector, mount::Control, size::SizeSpec, skin::SkinDoc};

/// A ring for an amount around a disc for a mode.
pub(crate) struct DualRingKnob {
    pub(crate) selector: DualRingSelector,
}

/// A bar for an amount beside one button for each mode.
#[derive(kithara_derive::Control)]
#[control(size = skin.route_bar.size)]
pub(crate) struct RouteBar;

impl Control for DualRingKnob {
    fn size(&self, skin: &SkinDoc) -> SizeSpec {
        match self.selector {
            DualRingSelector::Step => skin.dual_ring_knob.step_size,
            DualRingSelector::Menu => skin.dual_ring_knob.size,
        }
    }
}

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) mod host {
    use crate::{
        atoms::route::{DualRingKnob as Dial, RouteBar as Bar, RouteData, amount_of, mode_of},
        expand::Binding,
        hosts::controls::{Draws, Reading},
        ids::InternId,
        module::DualRingSelector,
        render::{ReadValue, Skin, document::Ctx},
    };

    /// The mode beside an amount.
    #[derive(Clone, Copy)]
    pub(crate) struct Route<'a> {
        pub(crate) disabled: Option<&'a Binding>,
        pub(crate) items: &'a [InternId],
        pub(crate) mode: &'a Binding,
        pub(crate) off: Option<usize>,
    }

    pub(crate) struct DualRingKnob<'a> {
        pub(crate) route: Route<'a>,
        pub(crate) selector: DualRingSelector,
        pub(crate) title: Option<InternId>,
    }

    pub(crate) struct RouteBar<'a> {
        pub(crate) route: Route<'a>,
    }

    pub(crate) fn amount(value: Option<&ReadValue<'_>>) -> Option<f32> {
        match value? {
            ReadValue::Scalar(value) => amount_of(*value),
            _ => None,
        }
    }

    impl Route<'_> {
        fn data(&self, read: Reading<'_>) -> RouteData {
            RouteData {
                amount: amount(read.value),
                disabled: read.ctx.flag(self.disabled),
                items: self
                    .items
                    .iter()
                    .map(|item| read.ctx.ui.resolve(*item).to_owned())
                    .collect(),
                mode: self.selected(read.ctx),
                off: self.off,
            }
        }

        pub(crate) fn selected(&self, ctx: Ctx<'_, '_>) -> Option<usize> {
            mode_of(ctx.read(self.mode).as_ref(), self.items.len())
        }
    }

    impl Draws for DualRingKnob<'_> {
        type Painter = Dial;

        fn data(&self, read: Reading<'_>) -> Option<RouteData> {
            Some(self.route.data(read))
        }

        fn painter(&self, skin: &Skin) -> Dial {
            Dial::new(self.selector == DualRingSelector::Step, skin)
        }
    }

    impl Draws for RouteBar<'_> {
        type Painter = Bar;

        fn data(&self, read: Reading<'_>) -> Option<RouteData> {
            Some(self.route.data(read))
        }

        fn painter(&self, skin: &Skin) -> Bar {
            Bar::new(skin)
        }
    }
}
