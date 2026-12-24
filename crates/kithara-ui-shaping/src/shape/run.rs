use crate::GlyphFace;

/// A positioned glyph in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct Glyph {
    pub x: f32,
    pub y: f32,
    pub id: u32,
}

/// A stretch of a shaped run drawn with one resolved face.
#[derive(Clone, Debug, PartialEq)]
pub struct GlyphSegment {
    face: GlyphFace,
    glyphs: Vec<Glyph>,
    normalized_coords: Vec<i16>,
}

impl GlyphSegment {
    pub(super) const fn new(
        face: GlyphFace,
        normalized_coords: Vec<i16>,
        glyphs: Vec<Glyph>,
    ) -> Self {
        Self {
            face,
            glyphs,
            normalized_coords,
        }
    }

    #[must_use]
    pub const fn face(&self) -> &GlyphFace {
        &self.face
    }

    #[must_use]
    pub fn glyphs(&self) -> &[Glyph] {
        &self.glyphs
    }

    #[must_use]
    pub fn normalized_coords(&self) -> &[i16] {
        &self.normalized_coords
    }
}

/// A measured, positioned run of text at one size, segmented by face.
#[derive(Clone, Debug, PartialEq)]
pub struct GlyphRun {
    segments: Vec<GlyphSegment>,
    height: f32,
    size: f32,
    width: f32,
}

impl GlyphRun {
    pub(super) const fn new(
        segments: Vec<GlyphSegment>,
        height: f32,
        size: f32,
        width: f32,
    ) -> Self {
        Self {
            segments,
            height,
            size,
            width,
        }
    }

    #[must_use]
    pub const fn height(&self) -> f32 {
        self.height
    }

    #[must_use]
    pub fn segments(&self) -> &[GlyphSegment] {
        &self.segments
    }

    #[must_use]
    pub const fn size(&self) -> f32 {
        self.size
    }

    #[must_use]
    pub const fn width(&self) -> f32 {
        self.width
    }
}
