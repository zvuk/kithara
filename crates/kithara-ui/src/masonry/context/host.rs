use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use masonry::core::WidgetId;

use crate::hosts::context::Surface;

#[derive(Clone, Default)]
pub(crate) struct ContextMenuHost {
    pub(crate) surface: Rc<RefCell<Surface>>,
    layer: Rc<Cell<Option<WidgetId>>>,
}

impl ContextMenuHost {
    pub(crate) fn set_layer(&self, id: WidgetId) {
        self.layer.set(Some(id));
    }
    pub(crate) fn layer_id(&self) -> Option<WidgetId> {
        self.layer.get()
    }
    pub(crate) fn is_open(&self) -> bool {
        self.surface.borrow().is_open()
    }
    pub(crate) fn open_context(&self) -> Option<crate::render::OpenContext> {
        self.surface.borrow().open.clone()
    }
    pub(crate) fn deadline(&self) -> Option<kithara_platform::time::Duration> {
        self.surface.borrow().deadline()
    }
}
