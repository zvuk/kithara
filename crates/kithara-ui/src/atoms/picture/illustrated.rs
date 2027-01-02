#![forbid(unsafe_code)]

use std::{cell::Cell, rc::Rc};

use kithara_platform::sync::Arc;
use num_traits::cast::AsPrimitive;

use super::{
    lottie::{Lottie, Standing},
    sprite::{Fit, fitted},
};
use crate::{
    atoms::{
        button::VisualState,
        icon::mark::Marked,
        painter::{ControlPainter, IndexedVisual},
        tab::TabLarge,
    },
    draw::{DrawListBuilder, Rect, Rgba},
    expand::ControlSpec,
    hosts::{
        controls::{Grip, IndexEvent, PainterLength, declared_box},
        solve::{Length, Size, declared},
    },
    interact::Hit,
    module::ArtRef,
    render::{ArtFrame, Skin},
    shaping::TextContext,
    size::SizeSpec,
    skin::TextRoleSkin,
};

#[derive(Clone, PartialEq)]
pub(crate) struct Illustrated {
    pub(crate) pressed: Option<Rc<Cell<bool>>>,
    tab: Option<TabLarge>,
    icon_box: f32,
    label: TextRoleSkin,
    size: Size<Length>,
    tint: Rgba,
}

impl Illustrated {
    pub(crate) fn new(skin: &Skin, spec: Option<&ControlSpec>, size: Option<SizeSpec>) -> Self {
        let size = spec.map_or_else(
            || declared(size.unwrap_or(SizeSpec::FILL)),
            |control| declared_box(control, size, skin),
        );
        Self {
            pressed: None,
            tab: match spec {
                Some(ControlSpec::TabLarge { side, .. }) => Some(TabLarge::new(*side, skin)),
                _ => None,
            },
            icon_box: skin.nav.icon_box,
            label: skin.nav.text,
            tint: skin.rgba(skin.nav.text.color),
            size,
        }
    }

    fn image(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        frame: &ArtFrame,
        bounds: Rect,
        image: &ArtRef,
    ) {
        let side = bounds.w.min(bounds.h);
        let square = Rect {
            x: bounds.x + (bounds.w - side) / 2.0,
            y: bounds.y + (bounds.h - side) / 2.0,
            w: side,
            h: side,
        };
        let images = &frame.library.assets;
        match image {
            ArtRef::Icon(icon) => {
                if let Some(mark) = icon.mark() {
                    Marked::new(mark, side).centred(list, text, square, self.tint);
                }
            }
            ArtRef::Outline(name) => images.pictures.outlines[name].1.draw(list, square),
            ArtRef::Sprite { sheet, frame } => {
                if let Some(image) = images
                    .pictures
                    .sheet(sheet)
                    .and_then(|sheet| sheet.frame(*frame))
                {
                    list.image(image.clone(), fitted(image, bounds, Fit::Contain));
                }
            }
            ArtRef::Artwork(name) => {
                let artwork = &images.pictures.artworks[name].1;
                let composition = artwork.composition();
                let span = composition.frames.end - composition.frames.start;
                let position = (frame.seconds * composition.frame_rate).rem_euclid(span);
                let data = Standing {
                    artwork: Some(Arc::clone(artwork)),
                    frame: composition.frames.start + position.floor(),
                };
                Lottie.draw(list, text, &data, bounds, VisualState::Idle);
            }
        }
    }

    pub(crate) fn input(frame: &ArtFrame) -> (Grip, Option<IndexEvent<ArtFrame>>) {
        if frame.control.keyed {
            (
                Grip::Index {
                    count: frame.control.items().len(),
                },
                Some(ArtFrame::activate),
            )
        } else {
            (Grip::Press, None)
        }
    }
}

impl PainterLength for Illustrated {
    fn length(&self) -> Size<Length> {
        self.size
    }
}

impl ControlPainter for Illustrated {
    type Data = ArtFrame;

    const READS_POINTER: bool = true;

    fn artwork(data: &ArtFrame) -> Option<&ArtFrame> {
        Some(data)
    }

    fn draw(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &ArtFrame,
        bounds: Rect,
        state: VisualState,
    ) {
        if let Some((_, image)) = data.image(0, state == VisualState::Pressed) {
            self.image(list, text, data, bounds, image);
        }
    }

    fn draw_indexed(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &ArtFrame,
        bounds: Rect,
        visual: IndexedVisual,
    ) {
        for index in 0..data.control.items().len() {
            let pressed = visual.pressed_origin == Some(index) && visual.hovered == Some(index);
            if let Some((_, image)) = data.image(index, pressed) {
                self.image(list, text, data, data.bounds(bounds, index), image);
            }
        }
    }

    fn index_at(&self, data: &ArtFrame, hit: &Hit, _count: usize) -> Option<usize> {
        data.index_at(hit.area(), hit.at()?)
    }

    fn measure(&self, text: &mut TextContext, data: &ArtFrame) -> Size {
        if let Some(tab) = &self.tab {
            let (width, height) = tab.intrinsic_size(text, &data.control.items()[0].label);
            return Size::new(width, height);
        }
        let items = data.control.items();
        let count: f32 = items.len().as_();
        let side = match self.size.height {
            Length::Fixed(height) => height,
            _ => self.icon_box,
        };
        let width = if self.size.width == Length::Shrink {
            items
                .iter()
                .map(|item| text.shape(&item.label, self.label, None).width())
                .fold(side, f32::max)
                * count
        } else {
            side * count
        };
        Size::new(width, side)
    }

    fn visual(&self, state: VisualState) -> VisualState {
        match self.pressed.as_deref().map(Cell::get) {
            Some(true) => VisualState::Pressed,
            Some(false) => VisualState::Idle,
            None => state,
        }
    }
}
