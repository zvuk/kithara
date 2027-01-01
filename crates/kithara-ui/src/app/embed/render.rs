use kithara_ui_draw::{DrawListBuilder, PoolStats, Pt, Rect, Rgba, Transform, replay};
use kithara_ui_shaping::TextContext;
use masonry::{
    kurbo::{Affine, Point},
    vello::Scene,
};
use num_traits::cast::AsPrimitive;

use super::{super::Frame, App, RunError, Skin, Ui, mount::logical_viewport};
use crate::{
    backends::{VelloBackend, affine},
    consts,
    masonry::retained::mount::local_point,
    render::{
        custom::AxisValue,
        geometry::{LayoutGeometry, PlacedArea},
    },
};

impl<'config, Application> Ui<'config, Application>
where
    Application: App,
{
    /// Accessible readings in keyboard order for a visible pair.
    #[must_use]
    pub fn axes(&self, path: &str) -> Option<[AxisValue; 2]> {
        self.state.axes(self.root.root(), path)
    }

    /// The page a target that has nothing behind it is cleared to.
    ///
    /// A document paints its own panels and leaves the rest of the rectangle to
    /// whoever owns it. A window leaves the rest to the desktop it stands on.
    /// That is what makes a rounded corner a corner at all. A capture has no
    /// desktop behind it, so it stands the document on the skin's own page.
    pub fn background(&self) -> Rgba {
        let skin = &self.built_from.1;
        skin.rgba(skin.layout.page_background)
    }

    /// Current allocation-reuse counters for this mounted document.
    #[must_use]
    pub fn draw_pool_stats(&self) -> PoolStats {
        self.screens.shown().draw_pool_stats()
    }

    /// Draws the document in physical pixels. Prepare [`crate::masonry::shader::ShaderPass`],
    /// bind [`Frame::external_images`], run the shaders, rasterize the Vello scene,
    /// then run [`crate::masonry::vis::VisPass`] on the same target.
    ///
    /// # Errors
    /// Returns [`RunError`] when the paint pass fails.
    pub fn render(&mut self) -> Result<Frame, RunError> {
        let (mut scene, access) = self
            .root
            .redraw()
            .map_err(|error| RunError::Host(error.to_string()))?;
        if let Some((text, pill)) = self.hovered_hint() {
            paint_hint(&mut scene, &self.built_from.1, &text, pill);
        }
        let shaders = self.root.shader_declarations();
        let vis = self.root.vis_declarations();
        let external_images = self.root.external_images();
        let scene = if (self.scale - 1.0).abs() < f64::EPSILON {
            scene
        } else {
            let mut scaled = Scene::new();
            scaled.append(&scene, Some(Affine::scale(self.scale)));
            scaled
        };
        Ok(Frame::new(scene, external_images, shaders, vis, access))
    }

    /// Draws the current document through the same single paint path as
    /// [`Self::render`] and returns only its Vello scene.
    ///
    /// # Errors
    /// Returns [`RunError`] when the paint pass fails.
    pub fn scene(&mut self) -> Result<Scene, RunError> {
        self.render().map(Into::into)
    }
}

impl<Application: App> Ui<'_, Application> {
    /// The hint text attached to the control at `path`, when it declares one.
    #[must_use]
    pub fn hint_of(&self, path: &str) -> Option<String> {
        self.root
            .hint_of(self.state.visible_widget_id(self.root.root(), path)?)
    }

    /// The visible hint text and pill rect shown under the pointer,
    /// when hovering a control that declares a hint.
    #[must_use]
    pub fn hovered_hint(&self) -> Option<(String, Rect)> {
        let (text, anchor) = self.root.hovered_hint(&self.state.hinted())?;
        let viewport = logical_viewport(self.size, self.scale);
        let pill = hint_pill(&self.built_from.1, &text, anchor, viewport);
        Some((text, pill))
    }

    /// The colour the control at `path` writes its text in right now.
    ///
    /// What a flag lights is a value the document reads. It is not a shape the
    /// control stands in. A harness reads that value the same way it reads a
    /// rect: by the path the document gave the control.
    #[cfg(feature = "capture")]
    pub fn ink_of(&self, path: &str) -> Option<Rgba> {
        self.root
            .ink_of(self.state.visible_widget_id(self.root.root(), path)?)
    }

    /// The solved geometry of the mounted document: the viewport this host was
    /// given, and the split and module rectangles its layout stands in.
    ///
    /// The host mounts every split and module the document walk names. It
    /// records the widgets they became. This reads those widgets' placed boxes
    /// back out of the tree. That is the same answer [`Self::rect_of`] gives a
    /// named control. A node the room never reached is stashed and is not part
    /// of this source layout, so it is left out. [`crate::render::LayoutPreview`]
    /// draws what this answers.
    pub fn layout_geometry(&self) -> LayoutGeometry {
        let viewport = match self.root.design() {
            None => logical_viewport(self.size, self.scale),
            Some(design) => {
                let Some(fit) = design.fit else {
                    return LayoutGeometry::new(
                        Rect {
                            x: 0.0,
                            y: 0.0,
                            w: 0.0,
                            h: 0.0,
                        },
                        Vec::new(),
                    );
                };
                fit.bounds()
            }
        };
        let areas = self
            .state
            .placed()
            .into_iter()
            .filter_map(|(kind, id)| {
                let widget = self.root.root().get_widget(id)?;
                let ctx = widget.ctx();
                let bounds = ctx
                    .window_transform()
                    .transform_rect_bbox(ctx.size().to_rect());
                (!widget.ctx().is_stashed()).then(|| {
                    PlacedArea::new(
                        kind,
                        Rect {
                            x: bounds.x0.as_(),
                            y: bounds.y0.as_(),
                            w: (bounds.x1 - bounds.x0).as_(),
                            h: (bounds.y1 - bounds.y0).as_(),
                        },
                    )
                })
            })
            .collect();
        LayoutGeometry::new(viewport, areas)
    }

    fn displayed(&self, path: &str, layout: Affine) -> Affine {
        let Some((parent, pose)) = self.presentation.geometry(path) else {
            return layout;
        };
        let parent = affine(parent);
        parent * affine(pose) * parent.inverse() * layout
    }

    /// Maps a logical window point to the displayed control's local space.
    #[must_use]
    pub fn local_point(&self, path: &str, at: Pt) -> Option<Pt> {
        let widget = self
            .root
            .root()
            .get_widget(self.state.visible_widget_id(self.root.root(), path)?)?;
        let ctx = widget.ctx();
        if ctx.is_stashed() {
            return None;
        }
        local_point(
            self.displayed(path, ctx.window_transform()),
            Point::new(at.x.into(), at.y.into()),
        )
    }

    /// Resolves one control's document path to the rect its layout gave it, in
    /// the same logical units [`Self::input`] takes a point in.
    ///
    /// A harness names a control by its path and acts at the rect this returns.
    /// It does not compute a pixel by hand. A scenario clicks the control, and a
    /// capture photographs it. A control a hidden block stashed takes an empty
    /// box.
    pub fn rect_of(&self, path: &str) -> Option<Rect> {
        let id = self.state.visible_widget_id(self.root.root(), path)?;
        let widget = self.root.root().get_widget(id)?;
        let bounds = self
            .displayed(path, widget.ctx().window_transform())
            .transform_rect_bbox(widget.ctx().size().to_rect());
        let corner = Rect {
            x: bounds.x0.as_(),
            y: bounds.y0.as_(),
            w: 0.0,
            h: 0.0,
        };
        if widget.ctx().is_stashed() {
            return Some(corner);
        }
        Some(Rect {
            w: (bounds.x1 - bounds.x0).as_(),
            h: (bounds.y1 - bounds.y0).as_(),
            ..corner
        })
    }
}

fn hint_pill(skin: &Skin, label: &str, anchor: Rect, viewport: Rect) -> Rect {
    let mut text = TextContext::from(skin.text_resources.as_ref());
    let cased = skin.nav.text.cased(label);
    let run = text.shape(&cased, skin.nav.text, None);
    let w = (run.width() + consts::HINT_PAD_X * 2.0).ceil();
    let h = (run.height() + consts::HINT_PAD_Y * 2.0).ceil();
    let max_x = (viewport.w - w).max(0.0);
    let max_y = (viewport.h - h).max(0.0);
    let x = (anchor.x + anchor.w + consts::HINT_GAP)
        .clamp(0.0, max_x)
        .round();
    let y = (anchor.y + (anchor.h - h) / 2.0).clamp(0.0, max_y).round();
    Rect { x, y, w, h }
}

fn paint_hint(scene: &mut Scene, skin: &Skin, label: &str, pill: Rect) {
    let mut text = TextContext::from(skin.text_resources.as_ref());
    let cased = skin.nav.text.cased(label);
    let run = text.shape(&cased, skin.nav.text, None);
    let pop = skin.pop;
    let border_width = pop.frame.border_width;
    let inset = border_width / 2.0;
    let mut list = DrawListBuilder::default();
    list.fill_rounded_rect(pill, pop.frame.radius, skin.rgba(pop.background));
    list.stroke_rounded_rect(
        Rect {
            x: pill.x + inset,
            y: pill.y + inset,
            w: (pill.w - border_width).max(0.0),
            h: (pill.h - border_width).max(0.0),
        },
        pop.frame.radius,
        skin.rgba(pop.frame.border),
        border_width,
    );
    list.text(
        &run,
        &cased,
        Transform::translate(Pt {
            x: pill.x + consts::HINT_PAD_X,
            y: pill.y + (pill.h - run.height()) / 2.0,
        }),
        skin.rgba(skin.nav.text.color),
    );
    replay(&list.finish(), &mut VelloBackend::new(scene));
}
