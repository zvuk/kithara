use std::rc::Rc;

use super::{
    super::retained::{
        MasonryNode,
        mount::{NodeLayout, Viewport},
    },
    document::MasonryHost,
};
use crate::{
    hosts::{scroll::Bar, solve::declared},
    ids::InternId,
    render::Reads,
    size::SizeSpec,
};

impl<Action: std::fmt::Debug + Send + 'static> MasonryHost<'_, Action> {
    /// Preserve the child's height inside the scroll viewport.
    pub(super) fn mount_scroll(
        &self,
        id: InternId,
        child: MasonryNode<Action>,
        section: Option<[MasonryNode<Action>; 2]>,
        size: Option<SizeSpec>,
    ) -> MasonryNode<Action> {
        let declared = size.map_or_else(|| child.declared(), declared);
        let path = self.ctx.ui.resolve(id);
        let view = self.state.window(path);
        let snap = self.ctx.scroll(path);
        view.borrow_mut().bind(path, snap);
        let bar = Bar::new(self.skin.at(path));
        let mut children = vec![child];
        if let Some([header, rows]) = section {
            let mut clipped = MasonryNode::document(
                NodeLayout::Rows(0.0),
                rows.declared(),
                vec![rows],
                false,
                None,
                None,
            );
            clipped.hide_overflow(0.0);
            children.extend([header, clipped]);
        }
        let mut output = MasonryNode::document(
            NodeLayout::Scroll(Viewport::new(bar, Rc::clone(&view))),
            declared,
            children,
            false,
            None,
            None,
        );
        output.hide_overflow(if snap.is_some() { 0.0 } else { bar.rail() });
        if snap.is_some() {
            output.align_scroll(path, self.state.clone(), view, Rc::clone(&self.map_event));
        }
        self.state.tag_path(path, output.widget_id());
        if snap.is_some() || bar.rack() {
            output.hold_keys();
        }
        output
    }
}
