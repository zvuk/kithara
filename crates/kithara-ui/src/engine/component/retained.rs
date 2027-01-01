use kithara_platform::{sync::Arc, time::Instant};

use super::{
    activation::ActivationComponent,
    crossing::CrossingComponent,
    item::ItemComponent,
    picker::{PickerComponent, PickerSnapshot},
    route::RouteComponent,
    scalar::ScalarComponent,
    scroll::ScrollComponent,
    segmented::SegmentedComponent,
    text_input::{TextInputComponent, TextInputSnapshot},
    wave::HeroWaveComponent,
};
#[cfg(feature = "masonry")]
use crate::atoms::scroll_thumb::ThumbUse;
use crate::{
    draw::Rect,
    engine::model::{Descriptor, EngineEvent, Kind},
    interact::{
        CursorShape, Hit, Hover, Input, InputMethodRequest, Outcome, PointerOwnership,
        PointerPhase,
        recognizers::{Scalar, Track},
    },
};

pub(crate) trait Component {
    fn blur(&mut self) {}
    fn cancel_pointer(&mut self) {}
    fn captures_pointer(&self) -> bool;
    fn cursor(&self, hit: &Hit) -> CursorShape;

    fn event_path(&self) -> &str {
        self.path()
    }

    fn focusable(&self) -> bool {
        false
    }

    fn handle(
        &mut self,
        input: Input<'_>,
        hit: &Hit,
        index: Option<usize>,
        now: Instant,
    ) -> (Outcome<EngineEvent>, Option<&'static str>);

    fn handle_key(&mut self, _input: Input<'_>) -> (Outcome<EngineEvent>, Option<&'static str>) {
        (Outcome::IGNORED, None)
    }

    fn kind(&self) -> Kind;
    fn path(&self) -> &str;
}

pub(crate) enum RetainedComponent {
    Scalar(ScalarComponent),
    Activation(ActivationComponent),
    Crossing(CrossingComponent),
    Segmented(SegmentedComponent),
    Picker(PickerComponent),
    Route(Box<RouteComponent>),
    TextInput(TextInputComponent),
    Scroll(ScrollComponent),
    Item(ItemComponent),
    HeroWave(HeroWaveComponent),
}

impl RetainedComponent {
    pub(in crate::engine) fn blur(&mut self) {
        self.component_mut().blur();
    }

    pub(in crate::engine) fn cancel_pointer(&mut self) {
        self.component_mut().cancel_pointer();
    }

    #[cfg(feature = "iced")]
    pub(crate) fn cancel_scalar(&mut self) {
        if let Self::Scalar(scalar) = self {
            scalar.cancel_pointer();
        }
    }

    fn component(&self) -> &dyn Component {
        match self {
            Self::Scalar(component) => component,
            Self::Activation(component) => component,
            Self::Crossing(component) => component,
            Self::Segmented(component) => component,
            Self::Picker(component) => component,
            Self::Route(component) => component.as_ref(),
            Self::TextInput(component) => component,
            Self::Scroll(component) => component,
            Self::Item(component) => component,
            Self::HeroWave(component) => component,
        }
    }

    fn component_mut(&mut self) -> &mut dyn Component {
        match self {
            Self::Scalar(component) => component,
            Self::Activation(component) => component,
            Self::Crossing(component) => component,
            Self::Segmented(component) => component,
            Self::Picker(component) => component,
            Self::Route(component) => component.as_mut(),
            Self::TextInput(component) => component,
            Self::Scroll(component) => component,
            Self::Item(component) => component,
            Self::HeroWave(component) => component,
        }
    }

    /// Whether this component stands for the control that the descriptor states.
    /// A change of binding ends the gesture even when the path stays the same.
    pub(in crate::engine) fn continues(&self, descriptor: &Descriptor) -> bool {
        self.path() == descriptor.path()
            && self.kind() == descriptor.kind()
            && match (self, descriptor) {
                (Self::Scalar(component), Descriptor::Knob { owner, .. }) => {
                    component.turns(owner.as_ref())
                }
                (Self::Route(component), Descriptor::Route { owner, .. }) => {
                    component.turns(owner.as_ref())
                }
                (_, Descriptor::Activation { policy, .. }) => match (self.timed(), policy) {
                    (Some(t), Some(next)) => Arc::ptr_eq(&t.policy, next),
                    (None, None) => true,
                    _ => false,
                },
                _ => true,
            }
    }

    pub(in crate::engine) fn cursor(&self, hit: &Hit) -> CursorShape {
        self.component().cursor(hit)
    }

    pub(in crate::engine) fn handle(
        &mut self,
        input: Input<'_>,
        hit: &Hit,
        index: Option<usize>,
        now: Instant,
    ) -> (Outcome<EngineEvent>, Option<&'static str>) {
        let had_pointer = self.captures_pointer();
        let (outcome, child) = self.component_mut().handle(input, hit, index, now);
        if matches!(
            input,
            Input::Pointer(pointer)
                if pointer.phase == PointerPhase::Cancel
                    || (pointer.phase == PointerPhase::DoubleClick && !pointer.is_other_button())
        ) && !matches!(self, Self::Scalar(_))
            && self.timed().is_none()
        {
            self.cancel_pointer();
        }
        let ownership = match (had_pointer, self.captures_pointer()) {
            (false, true) => PointerOwnership::Claim,
            (true, false) => PointerOwnership::Release,
            _ => PointerOwnership::Unchanged,
        };
        (outcome.with_ownership(ownership), child)
    }

    pub(in crate::engine) fn handle_key(
        &mut self,
        input: Input<'_>,
    ) -> (Outcome<EngineEvent>, Option<&'static str>) {
        self.component_mut().handle_key(input)
    }

    pub(in crate::engine) fn holds_selection(&self) -> bool {
        match self {
            Self::Activation(c) => c.timed.is_none() && c.captures_pointer(),
            Self::Route(component) => component.holds_selection(),
            _ => false,
        }
    }

    pub(in crate::engine) fn input_method(&self, area: Rect) -> Option<InputMethodRequest<'_>> {
        if let Self::TextInput(component) = self {
            Some(component.input_method(area))
        } else {
            None
        }
    }

    pub(in crate::engine) fn picker_snapshot(&self) -> Option<PickerSnapshot> {
        match self {
            Self::Picker(component) => Some(component.snapshot()),
            Self::Route(component) => component.menu_snapshot(),
            _ => None,
        }
    }

    pub(crate) fn pressed_item_index(&self) -> Option<usize> {
        if let Self::Item(component) = self {
            component.pressed_index()
        } else {
            None
        }
    }

    pub(in crate::engine) fn reconcile(self, descriptor: Descriptor) -> Self {
        let next = descriptor.into();
        match (self, next) {
            (Self::Scalar(component), Self::Scalar(next)) => {
                Self::Scalar(component.reconcile(next))
            }
            (Self::HeroWave(component), Self::HeroWave(next)) => {
                Self::HeroWave(component.reconcile(next))
            }
            (Self::Scroll(component), Self::Scroll(next)) => {
                Self::Scroll(component.reconcile(next))
            }
            (Self::Picker(component), Self::Picker(next)) => {
                Self::Picker(component.reconcile(next))
            }
            (Self::Route(component), Self::Route(next)) => {
                Self::Route(Box::new(component.reconcile(*next)))
            }
            (Self::TextInput(component), Self::TextInput(next)) => {
                Self::TextInput(component.reconcile(next))
            }
            (Self::Item(component), Self::Item(next)) => Self::Item(component.reconcile(next)),
            (Self::Crossing(component), Self::Crossing(_)) => Self::Crossing(component),
            (Self::Activation(component), Self::Activation(next)) => {
                Self::Activation(component.reconcile(next))
            }
            (_, next) => next,
        }
    }

    pub(in crate::engine) fn scroll_offset(&self) -> Option<f32> {
        if let Self::Scroll(component) = self {
            Some(component.offset())
        } else {
            None
        }
    }

    #[cfg(feature = "masonry")]
    pub(in crate::engine) fn scroll_thumb(&self, over: bool, now: Instant) -> Option<ThumbUse> {
        if let Self::Scroll(component) = self {
            Some(component.thumb_use(over, now))
        } else {
            None
        }
    }

    pub(in crate::engine) fn select_all(&mut self) {
        if let Self::TextInput(component) = self {
            component.select_all();
        }
    }

    pub(in crate::engine) fn set_scroll_viewport(&mut self, area: Rect) {
        if let Self::Scroll(component) = self {
            component.set_viewport(area);
        }
    }

    pub(crate) fn text_input_snapshot(&self, focused: bool) -> Option<TextInputSnapshot> {
        if let Self::TextInput(component) = self {
            Some(component.snapshot(focused))
        } else {
            None
        }
    }

    pub(crate) fn timed(&self) -> Option<&super::activation::Timed> {
        match self {
            Self::Activation(c) => c.timed.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn timed_mut(&mut self) -> Option<(&str, &mut super::activation::Timed)> {
        match self {
            Self::Activation(c) => Some((&c.path, c.timed.as_deref_mut()?)),
            _ => None,
        }
    }

    delegate::delegate! {
        to self {
            #[expr($.path())]
            #[call(component)]
            pub(crate) fn path(&self) -> &str;
            #[expr($.kind())]
            #[call(component)]
            pub(crate) fn kind(&self) -> Kind;
            #[expr($.event_path())]
            #[call(component)]
            pub(in crate::engine) fn event_path(&self) -> &str;
            #[expr($.captures_pointer())]
            #[call(component)]
            pub(in crate::engine) fn captures_pointer(&self) -> bool;
            #[expr($.focusable())]
            #[call(component)]
            pub(in crate::engine) fn focusable(&self) -> bool;
        }
    }
}

impl From<Descriptor> for RetainedComponent {
    fn from(descriptor: Descriptor) -> Self {
        match descriptor {
            Descriptor::Activation {
                path,
                press,
                policy,
            } => Self::Activation(ActivationComponent::new(path, press).with_policy(policy)),
            Descriptor::Crossing { path } => Self::Crossing(CrossingComponent::new(path)),
            Descriptor::Segmented { path, item_count } => {
                Self::Segmented(SegmentedComponent::new(path, item_count))
            }
            Descriptor::Picker {
                path,
                item_count,
                selected,
            } => Self::Picker(PickerComponent::new(path, item_count, selected)),
            Descriptor::TextInput {
                path,
                query,
                layout,
            } => Self::TextInput(TextInputComponent::new(path, query, layout)),
            Descriptor::Scroll { path, config } => Self::Scroll(ScrollComponent::new(path, config)),
            Descriptor::Item {
                target,
                path,
                count,
            } => Self::Item(ItemComponent::new(target, path, count)),
            Descriptor::ColumnDivider {
                path,
                scalar,
                current,
            } => Self::Scalar(ScalarComponent::new(
                path,
                Kind::ColumnDivider,
                scalar,
                None,
                Some(current),
            )),
            Descriptor::Fader {
                path,
                scalar,
                drag_step,
            } => Self::Scalar(ScalarComponent::new(
                path,
                Kind::Fader,
                scalar,
                drag_step,
                None,
            )),
            Descriptor::Crossfader { path } => Self::Scalar(ScalarComponent::new(
                path,
                Kind::Crossfader,
                Scalar::builder()
                    .track(Track::AbsoluteHorizontal)
                    .hover(Hover::new(CursorShape::ResizeH))
                    .build(),
                None,
                None,
            )),
            Descriptor::Knob { path, knob, owner } => {
                Self::Scalar(ScalarComponent::knob(path, knob, owner))
            }
            Descriptor::Route { path, route, owner } => {
                Self::Route(Box::new(RouteComponent::new(path, route, owner)))
            }
            Descriptor::StereoMeter { path } => Self::Scalar(ScalarComponent::new(
                path,
                Kind::StereoMeter,
                Scalar::builder()
                    .track(Track::AbsoluteHorizontal)
                    .hover(Hover::new(CursorShape::ResizeH))
                    .build(),
                None,
                None,
            )),
            Descriptor::VerticalVu { path } => Self::Scalar(ScalarComponent::new(
                path,
                Kind::VerticalVu,
                Scalar::builder()
                    .track(Track::AbsoluteVertical)
                    .hover(Hover::new(CursorShape::ResizeV))
                    .build(),
                None,
                None,
            )),
            Descriptor::Wave { path } => Self::Scalar(ScalarComponent::new(
                path,
                Kind::Wave,
                Scalar::builder()
                    .track(Track::HorizontalClick)
                    .hover(Hover::new(CursorShape::Pointer))
                    .build(),
                None,
                None,
            )),
            Descriptor::HeroWave {
                path,
                scale,
                progress,
                visible,
                wheel_positive,
                wheel_non_positive,
            } => Self::HeroWave(HeroWaveComponent::new(
                path,
                scale,
                progress,
                visible,
                wheel_positive,
                wheel_non_positive,
            )),
        }
    }
}
