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
    pub(super) content: &'a ExpandedNode,
    pub(super) flag: &'a Binding,
    pub(super) path: InternId,
    pub(super) size: Option<SizeSpec>,
    pub(super) align: PopoverAlign,
    pub(super) at: PopoverAt,
    pub(super) open: bool,
}

impl<'a> Popover<'a> {
    pub(crate) fn choices(&self) -> Option<impl Iterator<Item = (InternId, &'a Binding)>> {
        let ExpandedNode::Column { children, .. } = self.content else {
            return None;
        };
        let rows = children.iter().filter_map(|row| match row {
            ExpandedNode::Pressable {
                path,
                press,
                button: Some(button),
                art: None,
                ..
            } if press.kind == BindingKind::Command => Some((*path, button.active.as_ref()?)),
            _ => None,
        });
        rows.clone().nth(1)?;
        Some(rows)
    }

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
