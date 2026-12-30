use kithara_platform::time::Duration;

use super::{Axis, AxisValue, Size2, SizeLimits, TextMeasurer};
use crate::{
    draw::{DrawListBuilder, Rect},
    interact::{Hit, Input, Outcome},
    render::skin::CustomSkin,
};

/// Frame scheduling requested by custom content.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum Repaint {
    /// Paint only when external state invalidates the widget.
    #[default]
    None,
    /// Request one animation frame and then return to external invalidation.
    NextFrame,
    /// Keep requesting animation frames until the widget changes this declaration.
    Continuous,
}

/// Public drawing and intrinsic-measurement contract for hosted content.
///
/// Intrinsic measurement applies only on axes declared `Shrink`. A
/// `Fill` axis receives the resolved rectangle in [`Self::paint`].
/// Aspect-preserving content must letterbox inside that rectangle. The
/// host never stretches or compensates.
pub trait CustomWidget: 'static {
    type Action: std::fmt::Debug + Send + 'static;

    /// Whether focusing this component must start a platform input-method
    /// session. Only the retained host asks; iced owns that session in the
    /// immediate host.
    fn accepts_text_input(&self) -> bool {
        false
    }

    /// Independently addressable readings in focus order.
    fn axes(&self) -> Option<[AxisValue; 2]> {
        None
    }

    /// Looks up a device picture painted by this component.
    ///
    /// The retained Vello host borrows this declaration while replaying the
    /// component's draw list. CPU pictures require no declaration. The host that
    /// submits the resulting scene owns texture readiness, binding and lifetime;
    /// returning a declaration does not establish that its pixels are ready.
    #[cfg(feature = "masonry")]
    fn external_image(
        &self,
        _id: &crate::draw::ImageId,
    ) -> Option<&crate::masonry::external::ExternalImageDeclaration> {
        None
    }

    /// Selects the axis that receives keyboard steps.
    fn focus_axis(&mut self, _axis: Axis) {}

    /// Advances retained component state and returns at most one typed action.
    ///
    /// This hook is the egress for actions recognised while drawing or by a
    /// consumer-owned signal such as a long-press recognizer. The host invokes
    /// it only from its normal animation-frame lifecycle.
    fn frame(&mut self, _elapsed: Duration) -> Option<Self::Action> {
        None
    }

    /// Whether this point belongs to the widget during retained hit testing.
    fn hit_test(&self, hit: Hit) -> bool {
        hit.over()
    }

    /// Handles one neutral input event in the component's local hit space.
    fn input(&mut self, _input: Input<'_>, _hit: Hit) -> Outcome<Self::Action> {
        Outcome::IGNORED
    }

    fn measure(&mut self, text: &mut TextMeasurer<'_>, limits: SizeLimits) -> Size2;

    /// Appends drawing commands for the resolved local rectangle.
    ///
    /// The dressing arrives at draw time, not construction. Extensions
    /// keep no stale copy after the host switches skins.
    fn paint(
        &mut self,
        list: &mut DrawListBuilder,
        text: &mut TextMeasurer<'_>,
        bounds: Rect,
        skin: &CustomSkin,
    );

    fn repaint(&self) -> Repaint {
        Repaint::None
    }

    /// Restores the readings of the same control after a remount.
    fn restore_axes(&mut self, _axes: [AxisValue; 2]) {}
}

pub(crate) struct MappedCustom<Widget, Map> {
    map: Map,
    widget: Widget,
}

impl<Widget, Map> MappedCustom<Widget, Map> {
    pub(crate) const fn new(widget: Widget, map: Map) -> Self {
        Self { map, widget }
    }
}

impl<Action, Widget, Map> CustomWidget for MappedCustom<Widget, Map>
where
    Widget: CustomWidget,
    Map: Fn(Widget::Action) -> Action + 'static,
    Action: std::fmt::Debug + Send + 'static,
{
    type Action = Action;

    delegate::delegate! {
        to self.widget {
            fn accepts_text_input(&self) -> bool;
            fn hit_test(&self, hit: Hit) -> bool;
            fn axes(&self) -> Option<[AxisValue; 2]>;
            fn focus_axis(&mut self, axis: Axis);
            fn restore_axes(&mut self, axes: [AxisValue; 2]);
            #[cfg(feature = "masonry")]
            fn external_image(
                &self,
                id: &crate::draw::ImageId,
            ) -> Option<&crate::masonry::external::ExternalImageDeclaration>;
            fn measure(&mut self, text: &mut TextMeasurer<'_>, limits: SizeLimits) -> Size2;
            #[expr($.map(&self.map))]
            fn input(&mut self, input: Input<'_>, hit: Hit) -> Outcome<Action>;
            #[expr($.map(&self.map))]
            fn frame(&mut self, elapsed: Duration) -> Option<Action>;
            fn paint(
                &mut self,
                list: &mut DrawListBuilder,
                text: &mut TextMeasurer<'_>,
                bounds: Rect,
                skin: &CustomSkin,
            );
            fn repaint(&self) -> Repaint;
        }
    }
}
