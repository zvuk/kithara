use std::collections::HashMap;

use kithara_platform::sync::{Arc, Weak};

use crate::draw::{Image, ImageId};

struct Uploaded<Handle> {
    pixels: Weak<[u8]>,
    size: [u32; 2],
    handle: Handle,
}

/// Native uploads for each live pixel allocation, including repeated image IDs.
pub(crate) struct Uploads<Handle> {
    images: HashMap<ImageId, Vec<Uploaded<Handle>>>,
}

impl<Handle> Default for Uploads<Handle> {
    fn default() -> Self {
        Self {
            images: HashMap::new(),
        }
    }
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
        self.images.retain(|_, entries| {
            entries.retain(|entry| entry.pixels.strong_count() > 0);
            !entries.is_empty()
        });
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
}
