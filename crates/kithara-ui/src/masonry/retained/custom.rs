use masonry::{
    accesskit::{Action as AccessAction, ActionData, CustomAction, Node as AccessNode},
    core::{AccessEvent, ErasedAction, EventCtx},
};

use super::{CustomWidget, MasonryHost, MasonryNode, leaf::Leaf, mount::NodeLayout, node::Node};
pub(crate) use crate::render::custom::{Repaint, widget::MappedCustom};
use crate::{
    hosts::solve::{Length, Size},
    interact::{Input, Key, Modifiers},
    render::{
        CustomSkin,
        custom::{Axis, AxisValue},
    },
    shaping::TextContext,
};

/// One action on its way out of this host, still typed but no longer named.
#[derive(Debug)]
pub(crate) struct HostAction(ErasedAction);

impl HostAction {
    pub(crate) fn new<Action>(action: Action) -> Self
    where
        Action: std::fmt::Debug + Send + 'static,
    {
        Self(Box::new(action))
    }

    pub(crate) fn downcast<Action>(self) -> Result<Action, Self>
    where
        Action: std::fmt::Debug + Send + 'static,
    {
        self.0.downcast().map(|action| *action).map_err(Self)
    }

    delegate::delegate! {
        to self.0 {
            pub(crate) fn type_name(&self) -> &'static str;
        }
    }
}

impl<Action> MasonryHost<'_, Action>
where
    Action: std::fmt::Debug + Send + 'static,
{
    /// Dress custom leaves at mount. Installed paths have no skin kind.
    pub(crate) fn custom_leaf(
        &self,
        widget: Box<dyn CustomWidget<Action = HostAction>>,
        kind: Option<&str>,
        declared: Size<Length>,
    ) -> MasonryNode<Action> {
        MasonryNode::document(
            NodeLayout::Leaf(Leaf::Custom {
                widget,
                skin: kind.map_or_else(CustomSkin::default, |kind| self.skin.custom(kind).clone()),
                text: Box::new(TextContext::from(self.skin.text_resources.as_ref())),
                pictures: Vec::new(),
            }),
            declared,
            Vec::new(),
            false,
            None,
            None,
        )
    }

    /// Keep installed content addressable by its document path.
    pub(in crate::masonry) fn installed(
        &self,
        widget: Box<dyn CustomWidget<Action = HostAction>>,
        path: &str,
        declared: Size<Length>,
    ) -> MasonryNode<Action> {
        let mut output = self.custom_leaf(widget, None, declared);
        output.watch_custom(path);
        output
    }
}

impl Node {
    pub(crate) fn axes(&self) -> Option<[AxisValue; 2]> {
        let NodeLayout::Leaf(Leaf::Custom { widget, .. }) = &self.layout else {
            return None;
        };
        widget.axes()
    }

    pub(super) fn axis_action(&mut self, ctx: &mut EventCtx<'_>, event: &AccessEvent) {
        let Some(Leaf::Custom { widget, .. }) = self.layout.leaf() else {
            return;
        };
        if ctx.is_disabled() || widget.axes().is_none() {
            return;
        }
        let key = match (&event.action, &event.data) {
            (AccessAction::CustomAction, Some(ActionData::CustomAction(id @ (0 | 1)))) => {
                widget.focus_axis(if *id == 0 { Axis::First } else { Axis::Second });
                ctx.request_focus();
                ctx.request_render();
                ctx.request_anim_frame();
                ctx.request_accessibility_update();
                ctx.set_handled();
                return;
            }
            (AccessAction::Increment, _) => Key::ArrowRight,
            (AccessAction::Decrement, _) => Key::ArrowLeft,
            _ => return,
        };
        let input = Input::KeyPressed {
            key,
            modifiers: Modifiers::default(),
            text: None,
        };
        if self.leaf_text_input(ctx, input) {
            ctx.request_focus();
        }
    }
}

pub(super) fn describe_axes(node: &mut AccessNode, axes: [AxisValue; 2]) {
    for axis in axes {
        if axis.focused {
            node.set_label(axis.name);
            node.set_numeric_value(axis.value.into());
            node.set_numeric_value_step(axis.step.into());
        }
        node.push_custom_action(CustomAction {
            id: i32::from(axis.axis == Axis::Second),
            description: format!("{} {}", axis.name, axis.value).into(),
        });
    }
    node.set_min_numeric_value(0.0);
    node.set_max_numeric_value(1.0);
    node.add_action(AccessAction::CustomAction);
    node.add_action(AccessAction::Increment);
    node.add_action(AccessAction::Decrement);
}
