use masonry::{
    app::RenderRoot,
    core::{Widget, WidgetId},
};

use super::{super::retained::node::Node, document::MasonryState};
use crate::render::custom::AxisValue;

impl MasonryState {
    pub(crate) fn axes(&self, root: &RenderRoot, path: &str) -> Option<[AxisValue; 2]> {
        let id = self.visible_widget_id(root, path)?;
        let mut axes = root
            .get_widget(id)
            .filter(|widget| !widget.ctx().is_stashed())?
            .downcast::<Node>()?
            .axes()?;
        for axis in &mut axes {
            axis.focused &= root.focused_widget() == Some(id);
        }
        Some(axes)
    }

    pub(crate) fn remember_axes(&self, source: &Self, root: &RenderRoot) {
        *self.axes.borrow_mut() = source
            .paths
            .borrow()
            .keys()
            .filter_map(|path| {
                let widget = root.get_widget(source.visible_widget_id(root, path)?)?;
                Some((path.clone(), widget.downcast::<Node>()?.axes()?))
            })
            .collect();
    }

    pub(in crate::masonry) fn replacement_id(
        &self,
        id: WidgetId,
        next: &Self,
        root: &RenderRoot,
    ) -> Option<WidgetId> {
        let paths = self.paths.borrow();
        let (path, _) = paths.iter().find(|(_, ids)| ids.contains(&id))?;
        next.visible_widget_id(root, path)
    }

    pub(crate) fn focusable_id(&self, root: &RenderRoot, path: &str) -> Option<WidgetId> {
        self.widget_ids(path).into_iter().rev().find(|id| {
            root.get_widget(*id).is_some_and(|widget| {
                !widget.ctx().is_stashed()
                    && widget
                        .downcast::<Node>()
                        .is_some_and(|node| node.inner().accepts_focus())
            })
        })
    }

    pub(crate) fn path_for(&self, id: WidgetId) -> Option<String> {
        self.paths
            .borrow()
            .iter()
            .find(|(_, ids)| ids.contains(&id))
            .map(|(path, _)| path.clone())
    }

    pub(crate) fn tag_path(&self, path: &str, id: WidgetId) {
        self.paths
            .borrow_mut()
            .entry(path.to_owned())
            .or_default()
            .push(id);
    }

    pub(crate) fn visible_widget_id(&self, root: &RenderRoot, path: &str) -> Option<WidgetId> {
        self.widget_ids(path)
            .into_iter()
            .rev()
            .find(|id| {
                root.get_widget(*id)
                    .is_some_and(|widget| !widget.ctx().is_stashed())
            })
            .or_else(|| self.widget_id(path))
    }
}
