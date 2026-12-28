use kithara_platform::sync::Arc;
use num_traits::ToPrimitive;

use super::{ArtBackend, ArtFailure};
use crate::{
    draw::{
        self, Caps, DrawListBuilder, Needs, Outline, Paint, Pt, Rect, Rgba, Stop, Stops, SvgError,
        Unsupported, Verb,
    },
    error::UiDocError,
    lottie::{Artwork, emit},
    module::ArtRef,
    render::{Pictures, Sheet},
    skin::{IconPaint, SkinDoc},
    source::{SourceResolver, UiConfig},
};

#[derive(Default, Debug, PartialEq)]
pub(crate) struct Assets {
    pub(crate) iced_refusal: Option<Unsupported>,
    pub(crate) pictures: Pictures,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Vector {
    outline: Outline,
    paint: Paint,
}

mod consts {
    use super::{Pt, Rect};

    pub(super) const UNIT: Rect = Rect {
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
    };
    pub(super) const CENTER: Pt = Pt { x: 0.5, y: 0.5 };
    pub(super) const RADIUS: f32 = 0.5;
}

fn rgba(bytes: [u8; 4]) -> Rgba {
    let [r, g, b, a] = bytes.map(|value| f32::from(value) / f32::from(u8::MAX));
    Rgba { r, g, b, a }
}

impl Vector {
    pub(crate) fn draw(&self, list: &mut DrawListBuilder, bounds: Rect) {
        let path = self.outline.placed_with(list, bounds);
        let paint = match self.paint {
            Paint::Radial { stops, .. } => Paint::Radial {
                center: Pt {
                    x: bounds.x + bounds.w / 2.0,
                    y: bounds.y + bounds.h / 2.0,
                },
                radius: bounds.w.min(bounds.h) / 2.0,
                stops,
            },
            other => other,
        };
        list.fill_path(path, paint);
    }

    pub(crate) fn try_new(svg: &str, paint: IconPaint) -> Result<Self, ArtFailure> {
        let outline = draw::outline(svg)?;
        let inside = |point: Pt| (0.0..=1.0).contains(&point.x) && (0.0..=1.0).contains(&point.y);
        if !outline
            .placed(consts::UNIT)
            .verbs()
            .iter()
            .all(|verb| match *verb {
                Verb::MoveTo(to) | Verb::LineTo(to) => inside(to),
                Verb::QuadTo { control, to } => inside(control) && inside(to),
                Verb::CurveTo { first, second, to } => {
                    inside(first) && inside(second) && inside(to)
                }
                Verb::Close => true,
            })
        {
            return Err(SvgError::Coordinate.into());
        }
        let paint = match paint {
            IconPaint::Solid(color) => Paint::Solid(rgba(color)),
            IconPaint::Radial { inner, outer } => Paint::Radial {
                center: consts::CENTER,
                radius: consts::RADIUS,
                stops: Stops::new(&[
                    Stop {
                        offset: 0.0,
                        color: rgba(inner),
                    },
                    Stop {
                        offset: 1.0,
                        color: rgba(outer),
                    },
                ])?,
            },
        };
        Ok(Self { outline, paint })
    }
}

fn resolve<T, S: AsRef<[u8]>>(
    cached: Option<&(usize, Arc<T>)>,
    config: &UiConfig,
    load: impl FnOnce() -> Result<S, UiDocError>,
    decode: impl FnOnce(&S) -> Result<T, ArtFailure>,
) -> Result<(usize, Arc<T>), ArtFailure> {
    if let Some((bytes, asset)) = cached {
        if *bytes > config.limits.max_bytes {
            return Err(ArtFailure::Limit);
        }
        return Ok((*bytes, Arc::clone(asset)));
    }
    let resource = load().map_err(Box::new)?;
    let bytes = resource.as_ref().len();
    if bytes > config.limits.max_bytes {
        return Err(ArtFailure::Limit);
    }
    Ok((bytes, Arc::new(decode(&resource)?)))
}

impl Assets {
    fn accept(&mut self, list: DrawListBuilder, caps: Caps) -> Result<(), ArtFailure> {
        let needs = Needs::from(&list.finish());
        caps.accepts(needs)?;
        if self.iced_refusal.is_none() {
            self.iced_refusal = ArtBackend::Iced.caps().accepts(needs).err();
        }
        Ok(())
    }

    pub(super) fn admit(
        &mut self,
        image: &ArtRef,
        skin: &SkinDoc,
        resolver: &dyn SourceResolver,
        config: &UiConfig,
    ) -> Result<(), ArtFailure> {
        let caps = config.art_backend.caps();
        match image {
            #[cfg(any(feature = "iced", feature = "masonry"))]
            ArtRef::Icon(icon) => {
                icon.mark().ok_or(ArtFailure::Missing)?;
            }
            #[cfg(not(any(feature = "iced", feature = "masonry")))]
            ArtRef::Icon(_) => {}
            ArtRef::Outline(name) => {
                if !self.pictures.outlines.contains_key(name) {
                    let icon = skin.icons.get(name).ok_or(ArtFailure::Missing)?;
                    let cached = skin
                        .resolved
                        .0
                        .as_ref()
                        .and_then(|pictures| pictures.outlines.get(name));
                    let vector = resolve(
                        cached,
                        config,
                        || resolver.load(None, &icon.source).map(|svg| svg.text),
                        |svg| Vector::try_new(svg, icon.paint),
                    )?;
                    let mut list = DrawListBuilder::default();
                    vector.1.draw(&mut list, consts::UNIT);
                    self.accept(list, caps)?;
                    self.pictures.outlines.insert(name.clone(), vector);
                }
            }
            ArtRef::Sprite { sheet, frame } => {
                self.sprite(sheet, *frame, skin, resolver, config)?;
            }
            ArtRef::Artwork(name) => {
                if !self.pictures.artworks.contains_key(name) {
                    let source = skin.artworks.get(name).ok_or(ArtFailure::Missing)?;
                    let cached = skin
                        .resolved
                        .0
                        .as_ref()
                        .and_then(|pictures| pictures.artworks.get(name));
                    let art = resolve(
                        cached,
                        config,
                        || resolver.bytes(None, source).map(|resource| resource.bytes),
                        |bytes| Ok(Artwork::parse(bytes)?),
                    )?;
                    self.animation(&art.1, caps, config.limits.max_nodes)?;
                    self.pictures.artworks.insert(name.clone(), art);
                }
            }
        }
        Ok(())
    }

    fn animation(&mut self, art: &Artwork, caps: Caps, limit: usize) -> Result<(), ArtFailure> {
        let composition = art.composition();
        let span = composition.frames.end - composition.frames.start;
        let count = span
            .ceil()
            .to_usize()
            .filter(|n| (1..=limit).contains(n))
            .ok_or(ArtFailure::Limit)?;
        for index in 0..count {
            let mut list = DrawListBuilder::default();
            let frame = composition.frames.start + index.to_f64().ok_or(ArtFailure::Limit)?;
            emit(composition, frame, &mut list)?;
            self.accept(list, caps)?;
        }
        Ok(())
    }

    fn sprite(
        &mut self,
        sheet: &str,
        frame: usize,
        skin: &SkinDoc,
        resolver: &dyn SourceResolver,
        config: &UiConfig,
    ) -> Result<(), ArtFailure> {
        let spec = skin.pictures.sheets.get(sheet).ok_or(ArtFailure::Missing)?;
        let count = spec
            .rows
            .checked_mul(spec.columns)
            .and_then(|n| n.to_usize())
            .ok_or(ArtFailure::Limit)?;
        if frame >= count {
            return Err(ArtFailure::Frame { frame, count });
        }
        if count > config.limits.max_nodes {
            return Err(ArtFailure::Limit);
        }
        if !self.pictures.sheets.contains_key(sheet) {
            let cached = skin
                .resolved
                .0
                .as_ref()
                .and_then(|pictures| pictures.sheets.get(sheet));
            let loaded = resolve(
                cached,
                config,
                || {
                    resolver
                        .bytes(None, &spec.source)
                        .map(|resource| resource.bytes)
                },
                |bytes| Ok(Sheet::cut(sheet, bytes, spec.columns, spec.rows)?),
            )?;
            self.pictures.sheets.insert(sheet.to_owned(), loaded);
        }
        let image = self
            .pictures
            .sheet(sheet)
            .and_then(|value| value.frame(frame))
            .ok_or(ArtFailure::Frame { frame, count })?;
        let mut list = DrawListBuilder::default();
        list.image(image.clone(), consts::UNIT);
        self.accept(list, config.art_backend.caps())
    }
}
