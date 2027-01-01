use std::collections::HashMap;

use kithara_platform::sync::{Arc, Weak};

use crate::draw::{Image, ImageId};
#[cfg(any(feature = "iced", feature = "masonry"))]
use crate::render::ArtBackend;

struct Uploaded<Handle> {
    pixels: Weak<[u8]>,
    size: [u32; 2],
    handle: Handle,
}

/// Native uploads for each live pixel allocation, including repeated image IDs.
#[derive_where::derive_where(Default)]
pub(crate) struct Uploads<Handle> {
    images: HashMap<ImageId, Vec<Uploaded<Handle>>>,
}

impl<Handle: Clone> Uploads<Handle> {
    pub(crate) fn get(
        &mut self,
        image: &Image,
        build: impl FnOnce(&[u8]) -> Handle,
    ) -> Option<Handle> {
        let rgba = image.rgba()?;
        let pixels = Arc::downgrade(rgba);
        let size = [image.width(), image.height()];
        if let Some(entry) = self.images.get(image.id()).and_then(|entries| {
            entries
                .iter()
                .find(|entry| entry.size == size && entry.pixels.ptr_eq(&pixels))
        }) {
            return Some(entry.handle.clone());
        }
        self.trim();
        let handle = build(rgba);
        self.images
            .entry(image.id().clone())
            .or_default()
            .push(Uploaded {
                pixels,
                size,
                handle: handle.clone(),
            });
        Some(handle)
    }

    pub(crate) fn trim(&mut self) {
        self.images.retain(|_, entries| {
            entries.retain(|entry| entry.pixels.strong_count() > 0);
            !entries.is_empty()
        });
    }
}

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) fn trim(backend: ArtBackend) {
    match backend {
        #[cfg(feature = "iced")]
        ArtBackend::Iced => super::iced_canvas::UPLOADED.with_borrow_mut(Uploads::trim),
        #[cfg(feature = "vello")]
        ArtBackend::Vello => super::vello::backend::UPLOADED.with_borrow_mut(Uploads::trim),
        #[cfg(not(all(feature = "iced", feature = "vello")))]
        _ => {}
    }
}
