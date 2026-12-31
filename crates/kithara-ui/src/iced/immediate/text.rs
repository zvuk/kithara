use iced::{
    Element, Length, Rectangle, Renderer, Size, Theme,
    advanced::{
        Widget as IcedWidget,
        layout::{self, Layout, Node},
        mouse, renderer,
        widget::{
            Operation, Tree,
            tree::{State, Tag},
        },
    },
    widget::Space,
};
use kithara_ui_shaping::Elision;

use super::cache::{MarkReplay, mark_and_replay};
use crate::{
    draw::{DrawList, DrawListBuilder, Rect, Rgba, Transform},
    iced::{
        controls::{PaintState, Probe, record},
        paint::text::Text as TextAtom,
        tree::Widget,
    },
    module::{TextAlign, TextStyle},
    render::{Published, ReadValue, Skin},
    skin::{ColorRole, FontFamily, FontWeight, TextRoleSkin},
};

#[derive(bon::Builder)]
pub(crate) struct Text<'value, 'data, 'skin> {
    #[builder(default)]
    transform: Transform,
    recording: Option<crate::render::presentation::Recording>,
    elide: Option<Elision>,
    skin: &'skin Skin,
    active_color: Option<ColorRole>,
    color: Option<ColorRole>,
    font: Option<FontFamily>,
    label: Option<&'data str>,
    value: Option<&'value ReadValue<'data>>,
    weight: Option<FontWeight>,
    style: TextStyle,
    active: bool,
    stretch: bool,
    align: TextAlign,
    hide_when_active: bool,
}

impl<'a, 'value, 'data, 'skin> Widget<'a> for Text<'value, 'data, 'skin>
where
    'skin: 'a,
{
    fn view(self) -> Element<'a, Published> {
        let value = match self.value {
            Some(ReadValue::Text(value)) => Some(*value),
            _ => self.label,
        };
        let Some(value) = value else {
            return Space::new().into();
        };
        let role = self
            .skin
            .text_role(self.style, self.color, self.active_color, self.active)
            .faced(self.font, self.weight, self.elide);
        let content = role.cased(value).into_owned();
        let padding_x = match self.style {
            TextStyle::VisFooter => self.skin.vis.footer_padding_x,
            TextStyle::VisMeta => self.skin.vis.index_padding_x,
            TextStyle::VisTitle => self.skin.vis.name_padding_x,
            _ => 0.0,
        };
        Painted {
            content,
            padding_x,
            role,
            transform: self.transform,
            recording: self.recording,
            align: self.align,
            hidden: self.active && self.hide_when_active,
            width: if self.stretch {
                Length::Fill
            } else {
                Length::Shrink
            },
            skin: self.skin,
        }
        .into()
    }
}

struct Painted<'skin> {
    transform: Transform,
    recording: Option<crate::render::presentation::Recording>,
    align: TextAlign,
    hidden: bool,
    width: Length,
    skin: &'skin Skin,
    content: String,
    role: TextRoleSkin,
    padding_x: f32,
}

/// All inputs that define a paragraph's picture: text, shaping role, padding,
/// role colour, and layout box.
///
/// Stores the role color, not the whole skin. `Content` is generic so probes
/// borrow text and only misses copy it.
#[derive(PartialEq)]
struct TextKey<Content> {
    align: TextAlign,
    content: Content,
    bounds: Rect,
    transform: Transform,
    colour: Rgba,
    role: TextRoleSkin,
    padding_x: f32,
}

type Words = TextKey<String>;

impl Words {
    fn probe(&self) -> TextKey<&str> {
        TextKey {
            align: self.align,
            bounds: self.bounds,
            transform: self.transform,
            colour: self.colour,
            content: &self.content,
            padding_x: self.padding_x,
            role: self.role,
        }
    }
}

impl Probe for TextKey<&str> {
    type Key = Words;

    fn holds(&self, key: &Self::Key) -> bool {
        *self == key.probe()
    }

    fn keep(self) -> Self::Key {
        TextKey {
            align: self.align,
            bounds: self.bounds,
            transform: self.transform,
            colour: self.colour,
            content: self.content.to_owned(),
            padding_x: self.padding_x,
            role: self.role,
        }
    }
}

impl Painted<'_> {
    fn key(&self, bounds: Rect) -> TextKey<&str> {
        TextKey {
            bounds,
            align: self.align,
            transform: self.transform,
            colour: self.skin.rgba(self.role.color),
            content: &self.content,
            padding_x: self.padding_x,
            role: self.role,
        }
    }

    fn list(&self, state: &PaintState<Words>, bounds: Rect) -> DrawList {
        state.shaped(self.skin.text_resources.as_ref(), |text| {
            let mut builder = DrawListBuilder::default();
            builder.transformed(self.transform, |list| {
                TextAtom::new(&self.content, self.role, self.padding_x, self.skin)
                    .paint(list, text, bounds, self.align)
            });
            builder.finish()
        })
    }
}

impl IcedWidget<Published, Theme, Renderer> for Painted<'_> {
    /// Words are drawn as outlines through the canvas, so tessellating them is
    /// the most expensive thing on a page of prose. Like painted controls,
    /// paragraphs cache their draw list and reuse geometry.
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        if self.hidden || bounds.width < 1.0 || bounds.height < 1.0 {
            return;
        }
        let state = tree.state.downcast_ref::<PaintState<Words>>();
        if let Some(recording) = &self.recording {
            let local = Rect {
                x: 0.0,
                y: 0.0,
                w: bounds.width,
                h: bounds.height,
            };
            state.mark(self.key(local), || self.list(state, local));
            record(state, recording, bounds, self.transform);
            return;
        }
        mark_and_replay(
            &mut MarkReplay {
                paint: state,
                renderer,
                text_resources: self.skin.text_resources.as_ref(),
                layout_bounds: bounds,
                paint_bounds: bounds,
            },
            |local| self.key(local),
            |local| self.list(state, local),
        );
    }

    fn layout(&mut self, tree: &mut Tree, _renderer: &Renderer, limits: &layout::Limits) -> Node {
        let state = tree.state.downcast_mut::<PaintState<Words>>();
        let (width, height) = state.shaped(self.skin.text_resources.as_ref(), |text| {
            TextAtom::new(&self.content, self.role, self.padding_x, self.skin)
                .measure(text, limits.max().width)
        });
        Node::new(limits.resolve(self.width, Length::Fill, Size::new(width, height)))
    }

    fn operate(
        &mut self,
        _tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if !self.hidden {
            operation.text(None, layout.bounds(), &self.content);
        }
    }

    fn size(&self) -> Size<Length> {
        Size::new(self.width, Length::Fill)
    }

    fn state(&self) -> State {
        State::new(PaintState::<Words>::default())
    }

    fn tag(&self) -> Tag {
        Tag::of::<PaintState<Words>>()
    }
}

impl<'a> From<Painted<'a>> for Element<'a, Published> {
    fn from(painted: Painted<'a>) -> Self {
        Self::new(painted)
    }
}

#[cfg(test)]
mod cached {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{builtin, iced::controls::Marked};

    mod consts {
        use super::*;

        pub(super) const BOX: Rect = Rect {
            h: 20.0,
            w: 160.0,
            x: 0.0,
            y: 0.0,
        };
    }

    fn frame(state: &PaintState<Words>, content: &str, skin: &Skin) -> Marked {
        let painted = Painted {
            transform: Transform::IDENTITY,
            recording: None,
            align: TextAlign::Start,
            hidden: false,
            width: Length::Shrink,
            content: content.to_owned(),
            padding_x: 0.0,
            role: skin.text_role(TextStyle::Body, None, None, false),
            skin,
        };
        state.mark(painted.key(consts::BOX), || {
            painted.list(state, consts::BOX)
        })
    }

    #[kithara::test]
    fn unchanged_words_are_not_drawn_again() {
        let skin = builtin::skin();
        let state = PaintState::default();

        assert_eq!(
            frame(&state, "ZVUK", skin),
            Marked::Changed,
            "the first frame draws"
        );
        assert_eq!(
            frame(&state, "ZVUK", skin),
            Marked::Kept,
            "words that did not change must cost nothing to draw"
        );
    }

    #[kithara::test]
    fn changed_words_draw_again() {
        let skin = builtin::skin();
        let state = PaintState::default();

        frame(&state, "ZVUK", skin);

        assert_eq!(
            frame(&state, "LOCAL", skin),
            Marked::Changed,
            "a paragraph must not be left showing the words it no longer says"
        );
    }
}
