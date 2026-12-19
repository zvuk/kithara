use kithara_platform::sync::Arc;

/// Stable identity of an image.
///
/// Two draws sharing an identity name one picture. Rasterisers can reuse one
/// texture instead of re-uploading pixels every frame.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ImageId(Arc<str>);

impl ImageId {
    /// Creates an image identity.
    #[must_use]
    pub fn new(id: &str) -> Self {
        Self(Arc::from(id))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One picture the list draws: an identity, a size, and where its pixels are.
///
/// Pixel images carry their data directly, avoiding registry lookups across
/// backends. They are
/// shared, not copied - the clone a command carries is a reference count.
/// RGBA8 is the one layout both rasterisers take without conversion, so the
/// seam names it rather than a format neither can use directly.
///
/// Device images carry no pixels. Their producer bound a texture to the
/// identity, and only the owning backend can draw it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Image {
    id: ImageId,
    rgba: Option<Arc<[u8]>>,
    height: u32,
    width: u32,
}

impl Image {
    /// Creates a picture whose pixels live on the device under this identity.
    #[must_use]
    pub const fn external(id: ImageId, width: u32, height: u32) -> Self {
        Self {
            height,
            id,
            width,
            rgba: None,
        }
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub const fn id(&self) -> &ImageId {
        &self.id
    }

    /// Creates a picture from pixels, or nothing when they do not fill the size.
    ///
    /// A short buffer is a defect in whatever produced it, not something to
    /// draw part of: every rasteriser below reads `width * height * 4` bytes.
    #[must_use]
    pub fn pixels(id: ImageId, width: u32, height: u32, rgba: Arc<[u8]>) -> Option<Self> {
        let wanted = usize::try_from(width).ok()?.checked_mul(4)?;
        let wanted = wanted.checked_mul(usize::try_from(height).ok()?)?;
        if wanted == 0 || rgba.len() != wanted {
            return None;
        }
        Some(Self {
            height,
            id,
            width,
            rgba: Some(rgba),
        })
    }

    /// The pixels, or nothing when they live on the device.
    #[must_use]
    pub fn rgba(&self) -> Option<&Arc<[u8]>> {
        self.rgba.as_ref()
    }

    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }
}
