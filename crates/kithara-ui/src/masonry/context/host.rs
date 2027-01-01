use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use masonry::core::WidgetId;

use crate::hosts::context::Surface;

#[derive(Clone, Default)]
pub(crate) struct ContextMenuHost {
    pub(crate) surface: Rc<RefCell<Surface>>,
    pub(crate) layer: Rc<Cell<Option<WidgetId>>>,
}
