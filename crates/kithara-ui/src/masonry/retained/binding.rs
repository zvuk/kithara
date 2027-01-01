use std::{cell::Cell, ops::Range, rc::Rc};

use masonry::core::{LayoutCtx, Widget, WidgetMut, WidgetPod};

use super::{
    Repaint,
    custom::HostAction,
    leaf::Leaf,
    mount::{Design, NodeLayout},
    node::{Detent, Faces, Node},
    picker::HostedEngine,
    spot::Spot,
};
use crate::{
    draw::{Pt, Rgba, Transform},
    hosts::{solve::Limits, vis::VisFrame},
    layout::FrameCorners,
    masonry::{external::ExternalImageDeclaration, shader::ShaderDeclaration},
    module::HitRegion,
    render::ReadValue,
};

impl Node {
    pub(crate) fn child_spot(ctx: &mut LayoutCtx<'_>, child: &mut WidgetPod<Self>) -> Option<Pt> {
        let (node, _raw) = ctx.get_raw_mut(child);
        node.spot_at()
    }

    pub(crate) fn close_entry(mut widget: WidgetMut<'_, dyn Widget>) {
        let mut node = widget.downcast::<Self>();
        if node.widget.detent.as_mut().is_some_and(Detent::close) {
            node.ctx.request_render();
        }
    }

    /// What the mount sets on a node, and what a refresh sets on it afterwards.
    ///
    /// These setters hold the node's own state, not computed values. Only
    /// the tree builder and render root call them. Keeping them separate
    /// from widget behaviour marks that boundary.
    pub(crate) fn constrain_input(
        &mut self,
        mask: Option<(HitRegion, Rc<Cell<Transform>>)>,
        decorative: bool,
    ) {
        self.decorative |= decorative;
        self.masks.extend(mask);
    }

    pub(crate) const fn design(&self) -> Option<Design> {
        if let NodeLayout::Design(design) = &self.layout {
            Some(*design)
        } else {
            None
        }
    }

    /// What the render root reads from a node after paint to declare to
    /// the host. Includes its shader target, Vis frame, and device pictures.
    pub(crate) fn external_images(&self) -> &[ExternalImageDeclaration] {
        match &self.layout {
            NodeLayout::Leaf(leaf) => leaf.external_images(),
            NodeLayout::Flex(_)
            | NodeLayout::Measured(..)
            | NodeLayout::Scroll(_)
            | NodeLayout::Design(_)
            | NodeLayout::Stage(_)
            | NodeLayout::Rows(_)
            | NodeLayout::Stack => &[],
        }
    }

    pub(crate) fn hidden_rows(
        ctx: &mut LayoutCtx<'_>,
        child: &mut WidgetPod<Self>,
        next: Option<f32>,
    ) -> f32 {
        let (node, mut raw) = ctx.get_raw_mut(child);
        let NodeLayout::Rows(hidden) = &mut node.layout else {
            unreachable!("the viewport wraps its rows")
        };
        if let Some(next) = next {
            *hidden = next;
            raw.request_layout();
        }
        *hidden
    }

    pub(crate) fn invalidate(mut widget: WidgetMut<'_, dyn Widget>) {
        let mut node = widget.downcast::<Self>();
        node.ctx.request_render();
        if node
            .widget
            .layout
            .leaf()
            .is_some_and(|leaf| leaf.repaint() != Repaint::None)
        {
            node.ctx.request_anim_frame();
        }
    }

    /// Whether the host must declare this node. True for a leaf with its
    /// own draw pass, or a custom widget whose pictures can live on device.
    pub(crate) const fn is_native(&self) -> bool {
        matches!(
            &self.layout,
            NodeLayout::Leaf(Leaf::Custom { .. } | Leaf::Shader(_))
        )
    }

    pub(crate) const fn is_section_rows(&self) -> bool {
        matches!(self.layout, NodeLayout::Rows(_))
    }

    pub(crate) fn mark_pointer_target(&mut self) {
        self.pointer_target = true;
    }

    pub(crate) fn move_spot(&mut self, at: Pt) -> bool {
        self.spot.as_mut().is_some_and(|spot| spot.move_to(at))
    }

    pub(crate) fn moved(&self, transform: Transform) -> bool {
        self.transform != transform
    }

    /// Records the pose the document now gives this node, and answers whether
    /// that moved it. The caller hands the same pose to Masonry as the node's
    /// transform; the node keeps it to refuse the pointer while it has no
    /// inverse. A pose changes nothing the layout measured.
    pub(crate) fn place(&mut self, transform: Transform) -> bool {
        let moved = self.moved(transform);
        self.transform = transform;
        moved
    }

    pub(crate) fn set_child_limits(
        ctx: &mut LayoutCtx<'_>,
        child: &mut WidgetPod<Self>,
        limits: Limits,
    ) {
        let (node, mut raw) = ctx.get_raw_mut(child);
        if node.limits != Some(limits) {
            node.limits = Some(limits);
            raw.request_layout();
        }
    }

    /// Tells the content of a window which columns its rails leave clear.
    pub(crate) fn set_clear(
        ctx: &mut LayoutCtx<'_>,
        child: &mut WidgetPod<Self>,
        clear: Range<f32>,
    ) {
        ctx.get_raw_mut(child).0.clear = Some(clear);
    }

    pub(crate) fn set_design(&mut self, design: Design) {
        self.layout = NodeLayout::Design(design);
    }

    pub(crate) fn set_detent(&mut self, detent: Detent) {
        self.detent = Some(detent);
    }

    pub(crate) fn set_engine(&mut self, engine: Rc<HostedEngine>) {
        self.engine = Some(engine);
    }

    pub(crate) const fn set_faces(&mut self, faces: Faces) {
        self.lit = Some(faces);
    }

    pub(crate) fn set_hint(&mut self, hint: Option<String>) -> bool {
        let changed = self.hint != hint;
        self.hint = hint;
        changed
    }

    pub(crate) const fn set_hover_fill(&mut self, fill: Rgba) {
        self.hover_fill = Some(fill);
    }

    pub(crate) fn set_pressed(&mut self, pressed: bool) -> bool {
        self.button
            .as_mut()
            .is_some_and(|button| button.pressed.replace(pressed) != Some(pressed))
    }

    pub(crate) fn set_primary(&mut self, primary: Box<dyn Fn() -> HostAction>) {
        self.primary = Some(primary);
    }

    pub(crate) const fn set_round(&mut self, round: FrameCorners, radius: f32) {
        self.round = round;
        self.radius = radius;
    }

    pub(crate) fn set_spot(&mut self, spot: Spot) {
        self.spot = Some(spot);
    }

    pub(crate) fn shader_declaration(&self) -> Option<ShaderDeclaration> {
        match &self.layout {
            NodeLayout::Leaf(leaf) => leaf.shader_declaration(),
            NodeLayout::Flex(_)
            | NodeLayout::Measured(..)
            | NodeLayout::Scroll(_)
            | NodeLayout::Design(_)
            | NodeLayout::Stage(_)
            | NodeLayout::Rows(_)
            | NodeLayout::Stack => None,
        }
    }

    /// Shows the value an engine just published for this node's control, without
    /// waiting for the rebuild that follows the gesture.
    pub(crate) fn show_live(&mut self, value: &ReadValue<'_>) -> bool {
        if let Some(detent) = &mut self.detent {
            detent.show(value);
        }
        self.layout.leaf().is_some_and(|leaf| leaf.set_read(value))
    }

    pub(crate) fn spot_at(&self) -> Option<Pt> {
        self.spot.as_ref().map(Spot::at)
    }

    pub(crate) fn tint_background(&mut self, color: Rgba, on: bool) -> bool {
        if let Some(faces) = &mut self.lit {
            faces.lit.background = Some(color);
        }
        self.light(on)
    }

    pub(crate) fn tint_text(
        &mut self,
        role: crate::skin::ColorRole,
        color: Rgba,
        on: bool,
        active_uses_base: bool,
    ) -> bool {
        self.layout
            .leaf()
            .is_some_and(|leaf| leaf.tint_text(role, color, on, active_uses_base))
    }

    pub(crate) fn vis_frame(&self) -> Option<VisFrame> {
        match &self.layout {
            NodeLayout::Leaf(Leaf::Vis(vis)) => vis.frame(),
            NodeLayout::Leaf(
                Leaf::Empty
                | Leaf::Control(_)
                | Leaf::Text { .. }
                | Leaf::Custom { .. }
                | Leaf::Shader(_),
            )
            | NodeLayout::Flex(_)
            | NodeLayout::Measured(..)
            | NodeLayout::Scroll(_)
            | NodeLayout::Design(_)
            | NodeLayout::Stage(_)
            | NodeLayout::Rows(_)
            | NodeLayout::Stack => None,
        }
    }
}
