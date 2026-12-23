//! Native offscreen iced rendering with host-visible readback.

use std::{iter, sync::mpsc};

use iced::{Color, advanced::graphics::Viewport};
use iced_wgpu::{
    Renderer,
    wgpu::{
        Buffer, BufferDescriptor, BufferTransition, BufferUsages, BufferUses,
        COPY_BYTES_PER_ROW_ALIGNMENT, CommandEncoderDescriptor, Device, Extent3d, MapMode,
        PollType, Queue, TexelCopyBufferInfo, TexelCopyBufferLayout, Texture, TextureDescriptor,
        TextureDimension, TextureFormat, TextureUsages, TextureViewDescriptor,
    },
};

/// Device and queue used to read an iced frame into packed RGBA8 pixels.
pub(crate) struct Readback {
    device: Device,
    format: TextureFormat,
    queue: Queue,
}

impl Readback {
    /// Uses the same device, queue, and format as the iced renderer's engine.
    #[must_use]
    pub(crate) fn new(device: &Device, queue: &Queue, format: TextureFormat) -> Self {
        Self {
            device: device.clone(),
            format,
            queue: queue.clone(),
        }
    }

    /// Makes Vulkan transfer writes visible to host reads before mapping.
    ///
    /// Owned RGBA pixels outlive the GPU mapping and renderer.
    fn read(&self, texture: &Texture, buffer: &Buffer, padded: u32) -> Result<Vec<u8>, String> {
        let unpadded = texture.width() * 4;
        let mut encoder = self
            .device
            .create_command_encoder(&CommandEncoderDescriptor::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            TexelCopyBufferInfo {
                buffer,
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
                buffer,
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
        let byte_count = usize::try_from(u64::from(unpadded) * u64::from(texture.height()))
            .map_err(|error| format!("screenshot byte count: {error}"))?;
        let mut pixels: Vec<[u8; 4]> = Vec::with_capacity(byte_count / 4);
        for row in mapped.chunks_exact(padded as usize) {
            pixels.extend_from_slice(row[..unpadded as usize].as_chunks::<4>().0);
        }
        drop(mapped);
        buffer.unmap();
        Ok(pixels.into_flattened())
    }

    /// Draws the current frame and waits until its pixels are visible to the host.
    ///
    /// # Errors
    /// Fails for an invalid size or format, a failed GPU wait, or a failed map.
    pub(crate) fn screenshot(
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
        let padded =
            (size.width * 4).div_ceil(COPY_BYTES_PER_ROW_ALIGNMENT) * COPY_BYTES_PER_ROW_ALIGNMENT;
        let buffer_size = u64::from(padded) * u64::from(size.height);
        let buffer_limit = self.device.limits().max_buffer_size;
        if buffer_size > buffer_limit {
            return Err(format!(
                "screenshot buffer needs {buffer_size} bytes, device max_buffer_size is {buffer_limit}"
            ));
        }
        let buffer = self.device.create_buffer(&BufferDescriptor {
            label: Some("kithara-iced.readback"),
            size: buffer_size,
            usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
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
        self.read(&texture, &buffer, padded)
    }
}

#[cfg(feature = "capture")]
pub(crate) mod capture {
    use super::{Color, Device, Queue, Renderer, TextureFormat, Viewport};

    /// Reads an iced frame into packed RGBA8 pixels.
    pub struct Readback(super::Readback);

    impl Readback {
        /// Uses the same device, queue, and format as the renderer's engine.
        #[must_use]
        pub fn new(device: &Device, queue: &Queue, format: TextureFormat) -> Self {
            Self(super::Readback::new(device, queue, format))
        }

        /// Draws a frame and waits until its pixels are visible to the host.
        ///
        /// # Errors
        /// Fails for an invalid size or format, a failed GPU wait, or a failed map.
        pub fn screenshot(
            &self,
            renderer: &mut Renderer,
            viewport: &Viewport,
            background: Color,
        ) -> Result<Vec<u8>, String> {
            self.0.screenshot(renderer, viewport, background)
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_lite::future::block_on;
    use iced::{
        Font, Pixels, Size,
        advanced::graphics::{Shell, color::GAMMA_CORRECTION},
    };
    use iced_wgpu::{
        Engine,
        wgpu::{
            Backends, DeviceDescriptor, ErrorFilter, Instance, InstanceDescriptor, Limits,
            RequestAdapterOptions,
        },
    };
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test(timeout(Long))]
    fn padded_readback_respects_custom_buffer_limit() {
        const LIMIT: u64 = 8 * 1024 * 1024;
        const WIDTH: u32 = 257;
        const HEIGHT: u32 = 6554;
        let instance = Instance::new(&InstanceDescriptor {
            backends: Backends::PRIMARY,
            ..InstanceDescriptor::default()
        });
        let adapter = block_on(instance.request_adapter(&RequestAdapterOptions::default()))
            .expect("adapter for screenshot buffer limit test");
        let (device, queue) = block_on(adapter.request_device(&DeviceDescriptor {
            required_limits: Limits {
                max_buffer_size: LIMIT,
                ..Limits::default()
            },
            ..DeviceDescriptor::default()
        }))
        .expect("device with a custom buffer limit");
        assert!(u64::from(WIDTH) * u64::from(HEIGHT) * 4 < device.limits().max_buffer_size);
        let format = if GAMMA_CORRECTION {
            TextureFormat::Rgba8UnormSrgb
        } else {
            TextureFormat::Rgba8Unorm
        };
        let readback = Readback::new(&device, &queue, format);
        let engine = Engine::new(
            &adapter,
            device.clone(),
            queue,
            format,
            None,
            Shell::headless(),
        );
        let mut renderer = Renderer::new(engine, Font::DEFAULT, Pixels(14.0));
        device.push_error_scope(ErrorFilter::Validation);
        let result = readback.screenshot(
            &mut renderer,
            &Viewport::with_physical_size(Size::new(WIDTH, HEIGHT), 1.0),
            Color::BLACK,
        );
        let validation = block_on(device.pop_error_scope());
        assert!(
            validation.is_none(),
            "invalid screenshot reached wgpu validation: {validation:?}"
        );
        let error = result.expect_err("padded readback must respect the device buffer limit");
        assert!(
            error.contains("max_buffer_size"),
            "unexpected error: {error}"
        );
        assert!(
            error.contains("8389120"),
            "padded allocation missing from error: {error}"
        );
    }
}
