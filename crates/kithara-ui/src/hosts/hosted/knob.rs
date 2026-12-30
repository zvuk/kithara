use std::{cell::Cell, rc::Rc};

use super::plan::words;
use crate::{
    atoms::route::{BarParts, Disc, mode_of},
    draw::{Pt, Rect},
    engine::{Descriptor, KnobInput, KnobOwner, OwnedInput, RouteInput, Target, Travel},
    expand::{Binding, ControlSpec},
    hosts::picker::{Menu, PickerMenu},
    interact::Hit,
    module::DualRingSelector,
    mount::scalar::knob::host::sample,
    render::{ControlAction, ReadValue, Skin, document::Ctx},
    shaping::TextContext,
};

/// A knob and what drives it.
///
/// The value, the mode and the inert flag are live state. A retained host
/// re-reads them in place, so the next gesture starts from the value the knob
/// shows.
#[derive(Clone, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct KnobPlan {
    #[field(get, vis = "pub(super)")]
    path: String,
    disabled: Option<Binding>,
    read: Option<Binding>,
    owner: Option<KnobOwner>,
    inert: Cell<bool>,
    input: Cell<KnobInput>,
    route: Option<Box<RoutePlan>>,
}

/// The mode that a control selects beside its amount.
#[derive(Clone)]
struct RoutePlan {
    face: RouteFace,
    items: Vec<String>,
    mode: Cell<Option<usize>>,
    /// The mode that keeps the amount as it stands.
    off: Option<usize>,
    read: Binding,
}

#[derive(Clone)]
enum RouteFace {
    Dial {
        disc: Disc,
        touch_slop: f32,
        menu: Option<Rc<PickerMenu>>,
    },
    Bar {
        parts: BarParts,
        /// Where each mode has its button.
        paths: Vec<String>,
    },
}

impl RoutePlan {
    fn new(face: RouteFace, (read, off): (&Binding, Option<usize>), items: Vec<String>) -> Self {
        Self {
            face,
            items,
            mode: Cell::new(None),
            off,
            read: read.clone(),
        }
    }

    /// Reads the mode. Answers whether it changed.
    fn follow(&self, ctx: Ctx<'_, '_>) -> bool {
        let mode = mode_of(ctx.read(&self.read).as_ref(), self.items.len());
        self.mode.replace(mode) != mode
    }

    fn locks(&self) -> bool {
        self.mode.get() == self.off
    }
}

impl KnobPlan {
    pub(super) fn append_descriptors(&self, descriptors: &mut Vec<Descriptor>) {
        if self.inert.get() {
            return;
        }
        let owner = self.owner.clone();
        let input =
            (!self.route.as_deref().is_some_and(RoutePlan::locks)).then(|| self.input.get());
        if let Some(RoutePlan {
            face:
                RouteFace::Dial {
                    disc,
                    touch_slop,
                    menu,
                },
            items,
            mode,
            ..
        }) = self.route.as_deref()
        {
            let route = RouteInput {
                amount: input,
                disc: *disc,
                mode: mode.get(),
                modes: items.len(),
                selector: if menu.is_some() {
                    DualRingSelector::Menu
                } else {
                    DualRingSelector::Step
                },
                touch_slop: *touch_slop,
            };
            descriptors.push(Descriptor::route(self.path.clone(), route, owner));
            return;
        }
        descriptors.extend(input.map(|input| Descriptor::knob(self.path.clone(), input, owner)));
        if let Some(RoutePlan {
            face: RouteFace::Bar { paths, .. },
            ..
        }) = self.route.as_deref()
        {
            descriptors.extend(
                paths.iter().enumerate().map(|(index, path)| {
                    Descriptor::select(path.clone(), self.path.clone(), index)
                }),
            );
        }
    }

    /// The parts a hand can take, each with its own box.
    pub(crate) fn append_targets<'a>(
        &'a self,
        bounds: Rect,
        point: Option<Pt>,
        targets: &mut Vec<Target<'a>>,
    ) {
        if self.is_inert() {
            targets.push(Target::native(&self.path, Hit::new(point, bounds)));
            return;
        }
        let own = match self.route.as_ref().map(|route| &route.face) {
            Some(RouteFace::Bar { parts, paths }) => {
                let (bar, modes) = parts.split(bounds);
                targets.extend(
                    paths
                        .iter()
                        .zip(modes)
                        .map(|(path, mode)| Target::new(path, Hit::new(point, mode))),
                );
                bar
            }
            Some(RouteFace::Dial { disc, .. }) => disc.bounds(bounds),
            None => bounds,
        };
        targets.push(Target::new(&self.path, Hit::new(point, own)));
    }

    /// An absent or invalid read disables both parts.
    fn follow(&self, value: Option<ReadValue<'_>>, ctx: Ctx<'_, '_>) -> bool {
        let input = self.input.get();
        let next = match value {
            Some(ReadValue::Scalar(position)) if input.owned.is_some() => input.at(position),
            value if input.owned.is_none() => {
                sample(value.as_ref()).map(|current| KnobInput { current, ..input })
            }
            _ => None,
        };
        if let Some(next) = next {
            self.input.set(next);
        }
        let mut inert = next.is_none() || ctx.flag(self.disabled.as_ref());
        let mut changed = false;
        if let Some(route) = &self.route {
            changed = route.follow(ctx);
            inert |= route.mode.get().is_none();
        }
        changed | (self.inert.replace(inert) != inert)
    }

    pub(super) const fn is_inert(&self) -> bool {
        self.inert.get()
    }

    pub(super) fn menu(&self) -> Option<Menu<'_>> {
        let RoutePlan {
            face: RouteFace::Dial {
                menu: Some(menu), ..
            },
            items,
            #[cfg(feature = "masonry")]
            mode,
            ..
        } = self.route.as_deref()?
        else {
            return None;
        };
        Some(Menu {
            items,
            look: menu,
            path: &self.path,
            #[cfg(feature = "masonry")]
            selected: mode.get(),
        })
    }

    pub(super) fn reread(&self, ctx: Ctx<'_, '_>) -> bool {
        self.follow(self.read.as_ref().and_then(|read| ctx.read(read)), ctx)
    }

    pub(super) fn resolved(
        path: &str,
        spec: &ControlSpec,
        read: Option<&Binding>,
        value: Option<ReadValue<'_>>,
        ctx: Ctx<'_, '_>,
        skin: &Skin,
    ) -> Option<Self> {
        let (input, route, disabled) = match spec {
            ControlSpec::Knob {
                disabled, resets, ..
            } => {
                let input = KnobInput {
                    current: 0.0,
                    travel: Travel::Up {
                        range: skin.knob.drag_range,
                        fine: skin.knob.fine_drag,
                    },
                    key_step: skin.knob.wheel_step,
                    wheel_step: skin.knob.wheel_step,
                    owner_resets: *resets,
                    owned: None,
                };
                (input, None, disabled)
            }
            ControlSpec::BipolarKnob {
                disabled, presses, ..
            } => {
                let metrics = skin.bipolar_knob;
                let input = KnobInput {
                    current: KnobInput::RESET,
                    travel: Travel::Up {
                        range: metrics.drag_range,
                        fine: skin.knob.fine_drag,
                    },
                    key_step: metrics.step / 2.0,
                    wheel_step: metrics.step / 2.0,
                    owner_resets: false,
                    owned: Some(OwnedInput {
                        detent: Some(metrics.detent),
                        presses: *presses,
                        value: 0.0,
                    }),
                };
                (input, None, disabled)
            }
            ControlSpec::DualRingKnob {
                selector,
                title,
                mode,
                items,
                off,
                disabled,
                ..
            } => {
                let metrics = skin.dual_ring_knob;
                let travel = Travel::Up {
                    range: metrics.drag_range,
                    fine: skin.knob.fine_drag,
                };
                let steps = *selector == DualRingSelector::Step;
                let face = RouteFace::Dial {
                    disc: Disc::new(skin, steps),
                    touch_slop: metrics.touch_slop,
                    menu: (!steps).then(|| {
                        let title = title.map(|title| ctx.ui.resolve(title).to_owned());
                        Rc::new(PickerMenu::marked(skin, title))
                    }),
                };
                let route = RoutePlan::new(face, (mode, *off), words(items, ctx));
                let input = amount_input(travel, metrics.step, metrics.wheel_step);
                (input, Some(Box::new(route)), disabled)
            }
            ControlSpec::RouteBar {
                mode,
                items,
                off,
                disabled,
                ..
            } => {
                let metrics = skin.route_bar;
                let items = words(items, ctx);
                let mut text = TextContext::from(skin.text_resources.as_ref());
                let face = RouteFace::Bar {
                    parts: BarParts::new(
                        &mut text,
                        (&metrics, &skin.segmented.frame),
                        items.iter().map(String::as_str),
                    ),
                    paths: (0..items.len())
                        .map(|index| format!("{path}/mode/{index}"))
                        .collect(),
                };
                let route = RoutePlan::new(face, (mode, *off), items);
                let input = amount_input(Travel::Across, metrics.step, metrics.wheel_step);
                (input, Some(Box::new(route)), disabled)
            }
            _ => return None,
        };
        let plan = Self {
            path: path.to_owned(),
            disabled: disabled.clone(),
            read: read.cloned(),
            owner: read
                .filter(|_| input.owned.is_some())
                .map(|read| KnobOwner {
                    amount: ctx.ui.resolve(read.key).to_owned(),
                    mode: route
                        .as_ref()
                        .map(|plan| ctx.ui.resolve(plan.read.key).to_owned()),
                    write: ctx
                        .ui
                        .views()
                        .endpoint(path, &ControlAction::SetScalar(0.0))
                        .map(str::to_owned),
                    write_mode: ctx
                        .ui
                        .views()
                        .endpoint(path, &ControlAction::SelectIndex(0))
                        .map(str::to_owned),
                }),
            inert: Cell::new(false),
            input: Cell::new(input),
            route,
        };
        plan.follow(value, ctx);
        Some(plan)
    }
}

/// A turn of an amount from 0 to 1.
const fn amount_input(travel: Travel, key_step: f32, wheel_step: f32) -> KnobInput {
    KnobInput {
        current: 0.0,
        travel,
        key_step,
        wheel_step,
        owner_resets: false,
        owned: Some(OwnedInput {
            detent: None,
            presses: false,
            value: 0.0,
        }),
    }
}
