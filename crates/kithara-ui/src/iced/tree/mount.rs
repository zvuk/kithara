use iced::{alignment::Horizontal, mouse::Interaction, widget, widget::Space};

use super::{
    geometry::Rendered,
    panel::{context_bar, table, tree, vis},
    window::{titlebar, window_controls},
};
use crate::{
    draw::Transform,
    hosts::{
        controls::{Draws, Grip, Reading},
        picker::PickerMenu,
    },
    iced::{
        controls::{Gesture, Paint},
        immediate::{Custom, MiniWave, Text},
        paint::PainterLength,
        picker::{paint::PickerPaint, picker},
        shader,
        tree::Widget,
        window::WindowSurface,
    },
    module::{DualRingSelector, TextAlign},
    mount,
    mount::{
        badge::{deck_tag::host::DeckTag, status_dot::host::StatusDot},
        deck::{summary::host::Summary, wave::host::Wave},
        label::{glyph::host::Glyph, select::host::Select},
        panel::{
            context_bar::host::ContextBar, lottie::host::Lottie, shader::host::Shader,
            sprite::host::Sprite, table::host::Table, tree::host::Tree,
        },
        scalar::{
            bipolar_knob::host::BipolarKnob,
            crossfader::host::Crossfader,
            fader::host::Fader,
            knob::host::Knob,
            route::host::{DualRingKnob, RouteBar},
        },
        window::title_bar::host::TitleBar,
    },
    render::{InputOwner, ReadValue, Skin, document::Ctx},
};

/// How one built-in control becomes an element of the immediate-mode tree.
///
/// Every control builds itself. The host walks the document and passes each
/// control the same context instead of keeping a central table.
pub(crate) trait ViewControl {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a>;
}

/// What a control is handed when it mounts: the document it was read from, the
/// value behind it, and who owns the pointer over it.
pub(crate) struct Cx<'a, 'ctx, 'value> {
    pub(super) skin: &'a Skin,
    pub(super) path: &'a str,
    pub(super) slot_path: &'a str,
    pub(super) scope: &'a str,
    pub(super) ctx: Ctx<'a, 'ctx>,
    pub(super) owner: InputOwner,
    pub(super) takes_focus: bool,
    pub(super) stretch: bool,
    pub(super) value: Option<&'value ReadValue<'ctx>>,
    /// Every enclosing object's pose, folded into the box this control paints
    /// into. Identity for a control no object wraps.
    pub(super) transform: Transform,
}

impl ViewControl for mount::Drag {
    fn view<'a>(&self, _cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        Rendered::leading(WindowSurface::drag().view())
    }
}

impl ViewControl for TitleBar {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        Rendered::leading(titlebar(self.label, cx.ctx.ui, cx.skin))
    }
}

impl ViewControl for mount::Controls {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        Rendered::leading(window_controls(self.style, cx.skin))
    }
}

impl ViewControl for mount::label::text::host::Text<'_> {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        Rendered::new(
            Text::builder()
                .transform(cx.transform)
                .maybe_recording(cx.ctx.presentation.and_then(|p| p.recording(cx.slot_path)))
                .stretch(cx.stretch)
                .align(self.align)
                .hide_when_active(self.hide_when_active)
                .maybe_elide(self.elide)
                .style(self.style)
                .maybe_value(cx.value)
                .maybe_label(self.label.map(|id| cx.ctx.ui.resolve(id)))
                .maybe_color(cx.ctx.color_role(self.color))
                .maybe_active_color(self.active_color)
                .active(cx.ctx.flag(self.active))
                .maybe_font(self.font)
                .maybe_weight(self.weight)
                .skin(cx.skin)
                .build()
                .view(),
            horizontal(self.align),
        )
    }
}

impl ViewControl for Select<'_> {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        painted(self, cx)
    }
}

impl ViewControl for Glyph<'_> {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        painted(self, cx)
    }
}

impl ViewControl for StatusDot<'_> {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        painted(self, cx)
    }
}

impl ViewControl for DeckTag<'_> {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        painted(self, cx)
    }
}

impl ViewControl for Fader {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        painted(&self.bound(cx.ctx.ui, cx.path), cx)
    }
}

impl ViewControl for Knob<'_> {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        painted(self, cx)
    }
}

impl ViewControl for BipolarKnob<'_> {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        painted(self, cx)
    }
}

impl ViewControl for DualRingKnob<'_> {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        let dial = painted(self, cx);
        if self.selector != DualRingSelector::Menu {
            return dial;
        }
        let ui = cx.ctx.ui;
        let items = self.route.items.iter().map(|item| ui.resolve(*item));
        let title = self.title.map(|title| ui.resolve(title).to_owned());
        let menu = PickerMenu::marked(cx.skin, title);
        let paint = PickerPaint::new(items.collect(), self.route.selected(cx.ctx), cx.skin, menu);
        dial.map(|dial| picker(cx.path, paint, InputOwner::Engine, dial, |face| face))
    }
}

impl ViewControl for RouteBar<'_> {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        painted(self, cx)
    }
}

impl ViewControl for Crossfader<'_> {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        painted(self, cx)
    }
}

/// The wave draws identically on both hosts. Only the immediate host handles
/// loop and zoom gestures when the document allows pointer input. Reconciling that with the retained host's plan is the gesture
/// census, not this.
impl ViewControl for Wave<'_> {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        if cx.owner == InputOwner::Engine {
            return painted(self, cx);
        }
        let Some(data) = self.data(reading(cx)) else {
            return Rendered::leading(Space::new().into());
        };
        Rendered::leading(
            MiniWave::builder()
                .path(cx.path)
                .style(self.style)
                .data(data)
                .skin(cx.skin)
                .build()
                .view(),
        )
    }
}

impl ViewControl for mount::Vis {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        Rendered::leading(vis(cx.value, cx.ctx))
    }
}

impl ViewControl for Shader<'_> {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        Rendered::leading(shader::view(self.spec, cx.path, cx.ctx))
    }
}

impl ViewControl for mount::panel::custom::host::Custom {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        Rendered::leading(
            Custom::new(cx.ctx.ui.resolve(self.kind), cx.ctx.kinds, cx.skin)
                .posed(cx.path, cx.slot_path, cx.transform)
                .into(),
        )
    }
}

impl ViewControl for Table<'_> {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        Rendered::leading(table(cx, self))
    }
}

impl ViewControl for mount::Search {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        let query = match cx.value {
            Some(ReadValue::Text(query)) => *query,
            _ => "",
        };
        Rendered::leading(crate::iced::immediate::search_bar(
            cx.path, query, cx.skin, cx.owner,
        ))
    }
}

impl ViewControl for Tree<'_> {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        Rendered::leading(tree(cx.path, self, cx.value, cx.ctx, cx.skin, cx.owner))
    }
}

impl ViewControl for ContextBar<'_> {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        let Some(data) = self.data(reading(cx)) else {
            return Rendered::leading(Space::new().into());
        };
        Rendered::leading(context_bar(
            cx,
            (self.scope_items, self.scope),
            self.painter(cx.skin),
            data,
        ))
    }
}

/// Mounts a control that draws itself, adding nothing to the picture.
pub(crate) fn painted<'a, Control>(control: &Control, cx: &Cx<'a, '_, '_>) -> Rendered<'a>
where
    Control: Draws,
    Control::Painter: PainterLength + 'static,
{
    let Some(data) = control.data(reading(cx)) else {
        return Rendered::leading(Space::new().into());
    };
    let grip = control.grip(cx.skin, &data);
    let index_event = control.index_event();
    let mut paint = Paint::pooled(
        control.painter(cx.skin),
        data,
        cx.skin,
        &cx.ctx.ui.draw_buffers,
    )
    .stretch(cx.stretch)
    .recording(cx.ctx.presentation.and_then(|p| p.recording(cx.slot_path)))
    .posed(cx.transform);
    paint.binding = matches!(&grip, Grip::Drag(_)).then_some(&cx.ctx.ui.views().routes);
    let element = if cx.owner == InputOwner::Leaf {
        Gesture::with_grip(cx.path, paint, grip, index_event)
    } else if !cx.takes_focus && matches!(grip, Grip::None) {
        paint.view()
    } else {
        widget::mouse_area(paint.view())
            .interaction(Interaction::Idle)
            .into()
    };
    Rendered::leading(element)
}

/// What a control is handed when it decides what to draw, from what this host
/// was handed when it mounted one.
fn reading<'a, 'ctx, 'value>(cx: &'a Cx<'a, 'ctx, 'value>) -> Reading<'a>
where
    'ctx: 'a,
    'value: 'a,
{
    Reading {
        ctx: cx.ctx,
        scope: cx.scope,
        skin: cx.skin,
        value: cx.value,
    }
}

fn horizontal(align: TextAlign) -> Horizontal {
    match align {
        TextAlign::Start => Horizontal::Left,
        TextAlign::Center => Horizontal::Center,
        TextAlign::End => Horizontal::Right,
    }
}

impl ViewControl for mount::Preset {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        painted(self, cx)
    }
}

impl ViewControl for Summary {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        painted(self, cx)
    }
}

impl ViewControl for Lottie<'_> {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        painted(self, cx)
    }
}

impl ViewControl for Sprite {
    fn view<'a>(&self, cx: &Cx<'a, '_, '_>) -> Rendered<'a> {
        painted(self, cx)
    }
}
