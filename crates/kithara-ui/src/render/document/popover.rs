use super::Ctx;
use crate::{
    expand::{Binding, BindingKind, ExpandedNode},
    ids::InternId,
    module::{PopoverAlign, PopoverAt},
    size::SizeSpec,
};

/// Resolved toolkit-neutral placement of one document popover.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Popover<'a> {
    pub(crate) choices: Option<Choices>,
    pub(super) flag: &'a Binding,
    pub(super) path: InternId,
    pub(super) size: Option<SizeSpec>,
    pub(super) align: PopoverAlign,
    pub(super) at: PopoverAt,
    pub(super) open: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Choices {
    pub(crate) count: usize,
    pub(crate) selected: Option<InternId>,
}

impl Choices {
    pub(super) fn detect(content: &ExpandedNode, ctx: Ctx<'_, '_>, open: bool) -> Option<Self> {
        let ExpandedNode::Column { children, .. } = content else {
            return None;
        };
        let mut group = None;
        let mut rows = Self::default();
        for child in children {
            let ExpandedNode::Pressable {
                path,
                press,
                button,
                art,
                ..
            } = child
            else {
                continue;
            };
            let active = button.as_ref()?.active.as_ref()?;
            let pair = (press.id, active.id);
            if art.is_some()
                || press.kind != BindingKind::Command
                || press.with.is_empty()
                || press.with != active.with
                || *group.get_or_insert(pair) != pair
                || !ctx.ui.views().closes_on_press(ctx.ui.route(*path))
            {
                return None;
            }
            rows.count += 1;
            if open && rows.selected.is_none() && ctx.flag(Some(active)) {
                rows.selected = Some(*path);
            }
        }
        (rows.count > 1).then_some(rows)
    }
}

impl<'a> Popover<'a> {
    /// Edge alignment against the opening geometry.
    #[must_use]
    pub const fn align(&self) -> PopoverAlign {
        self.align
    }

    /// Geometry the overlay opens from.
    #[must_use]
    pub const fn at(&self) -> PopoverAt {
        self.at
    }

    /// What [`Self::is_open`] was read from.
    ///
    /// Rebuilding hosts need only the answer above. Retained hosts re-read
    /// this flag on refresh because opening controls surface presence, not
    /// an internal content value.
    #[must_use]
    pub const fn flag(&self) -> &'a Binding {
        self.flag
    }

    /// Whether the document holds the overlay open right now.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// Event path published by the anchor.
    #[must_use]
    pub const fn path(&self) -> InternId {
        self.path
    }

    /// Effective in-flow size, inherited from the anchor.
    #[must_use]
    pub const fn size(&self) -> Option<SizeSpec> {
        self.size
    }
}
