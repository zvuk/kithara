//! Native offscreen iced rendering with host-visible readback.

use std::{iter, sync::mpsc};

use iced::{Color, advanced::graphics::Viewport};
use iced_wgpu::{
    Renderer,
    wgpu::{
        BufferDescriptor, BufferTransition, BufferUsages, BufferUses, COPY_BYTES_PER_ROW_ALIGNMENT,
        CommandEncoderDescriptor, Device, Extent3d, MapMode, PollType, Queue, TexelCopyBufferInfo,
        TexelCopyBufferLayout, Texture, TextureDescriptor, TextureDimension, TextureFormat,
        TextureUsages, TextureViewDescriptor,
    },
};

/// Device and queue used to read an iced frame into packed RGBA8 pixels.
pub struct Readback {
    device: Device,
    format: TextureFormat,
    queue: Queue,
}

impl Readback {
    /// Uses the same device, queue, and format as the iced renderer's engine.
    #[must_use]
    pub fn new(device: &Device, queue: &Queue, format: TextureFormat) -> Self {
        Self {
            device: device.clone(),
            format,
            queue: queue.clone(),
        }
    }

    /// Makes Vulkan transfer writes visible to host reads before mapping.
    fn read(&self, texture: &Texture) -> Result<Vec<u8>, String> {
        let unpadded = texture.width() * 4;
        let padded = unpadded.div_ceil(COPY_BYTES_PER_ROW_ALIGNMENT) * COPY_BYTES_PER_ROW_ALIGNMENT;
        let buffer = self.device.create_buffer(&BufferDescriptor {
            label: Some("kithara-iced.readback"),
            size: u64::from(padded) * u64::from(texture.height()),
            usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&CommandEncoderDescriptor::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            TexelCopyBufferInfo {
                buffer: &buffer,
                layout: TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(texture.height()),
                },
            },
            texture.size(),
        );
        encoder.transition_resources(
            iter::once(BufferTransition {
                buffer: &buffer,
                state: BufferUses::MAP_READ,
            }),
            iter::empty(),
        );
        let index = self.queue.submit([encoder.finish()]);
        let slice = buffer.slice(..);
        let (tx, rx) = mpsc::channel();
        slice.map_async(MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        self.device
            .poll(PollType::Wait {
                submission_index: Some(index),
                timeout: None,
            })
            .map_err(|error| format!("poll screenshot: {error}"))?;
        rx.try_recv()
            .map_err(|error| format!("screenshot map callback did not complete: {error}"))?
            .map_err(|error| format!("map screenshot: {error}"))?;
        let mapped = slice.get_mapped_range();
        let capacity = usize::try_from(u64::from(unpadded) * u64::from(texture.height()))
            .map_err(|error| format!("screenshot byte count: {error}"))?;
        let mut pixels = Vec::with_capacity(capacity);
        for row in mapped.chunks_exact(padded as usize) {
            pixels.extend_from_slice(&row[..unpadded as usize]);
        }
        drop(mapped);
        buffer.unmap();
        Ok(pixels)
    }

    /// Draws the current frame and waits until its pixels are visible to the host.
    ///
    /// # Errors
    /// Fails for an invalid size or format, a failed GPU wait, or a failed map.
    pub fn screenshot(
        &self,
        renderer: &mut Renderer,
        viewport: &Viewport,
        background: Color,
    ) -> Result<Vec<u8>, String> {
        let size = viewport.physical_size();
        let limit = self.device.limits().max_texture_dimension_2d;
        if size.width == 0 || size.height == 0 || size.width > limit || size.height > limit {
            return Err(format!(
                "invalid screenshot size {}x{}",
                size.width, size.height
            ));
        }
        if !matches!(
            self.format,
            TextureFormat::Rgba8Unorm | TextureFormat::Rgba8UnormSrgb
        ) {
            return Err("screenshot requires an RGBA8 engine format".to_owned());
        }
        let texture = self.device.create_texture(&TextureDescriptor {
            label: Some("kithara-iced.offscreen"),
            size: Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: self.format,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        renderer.present(
            Some(background),
            self.format,
            &texture.create_view(&TextureViewDescriptor::default()),
            viewport,
        );
        self.read(&texture)
    }
}
