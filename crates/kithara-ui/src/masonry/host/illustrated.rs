use std::rc::Rc;

use super::document::MasonryHost;
use crate::{
    atoms::picture::illustrated::Illustrated,
    draw::Transform,
    expand::ControlSpec,
    hosts::{controls::PainterLength, hosted::HostedControlPlan},
    ids::InternId,
    masonry::{
        refresh,
        retained::{MasonryNode, controls::Painted},
    },
    render::ArtFrame,
    size::SizeSpec,
};

impl<Action> MasonryHost<'_, Action>
where
    Action: std::fmt::Debug + Send + 'static,
{
    pub(super) fn mount_illustrated(
        &mut self,
        path: InternId,
        frame: ArtFrame,
        spec: Option<&ControlSpec>,
        size: Option<SizeSpec>,
        transform: Transform,
    ) -> MasonryNode<Action> {
        let name = self.ctx.ui.resolve(path);
        let skin = self.skin.at(name);
        let mut painter = Illustrated::new(skin, spec, size);
        let declared = painter.length();
        let (grip, event) = Illustrated::input(&frame);
        let route = self.ctx.ui.route(path).to_owned();
        let plan = self.ctx.ui.press_policy(&route).map(|policy| {
            HostedControlPlan::illustrated(
                &route,
                policy,
                &frame,
                &mut painter,
                Transform::IDENTITY,
            )
        });
        let leaf = Painted::pooled(painter, frame, skin, &self.ctx.ui.draw_buffers)
            .refreshing(refresh::illustrated(name.to_owned()));
        let leaf = if plan.is_some() {
            leaf
        } else {
            leaf.interactive(grip, route, Rc::clone(&self.map_event), event)
        };
        let mut output = MasonryNode::control_leaf(leaf, declared);
        if let Some(plan) = plan {
            output.add_engine_control(plan, true);
            output.host_engine(Rc::clone(&self.map_event), skin);
        }
        output.place(transform);
        output.watch_snapshot();
        if self.ctx.ui.driven {
            output.watch_placement(path);
        }
        self.state.tag_path(name, output.widget_id());
        output
    }
}
