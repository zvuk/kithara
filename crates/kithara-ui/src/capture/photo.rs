use futures_lite::future::block_on;
use iced::{
    Element, Pixels, Size, Theme,
    advanced::{
        clipboard,
        graphics::{Shell, Viewport, color::GAMMA_CORRECTION},
        mouse::Cursor,
        renderer::Style,
    },
    theme::Base as _,
};
use iced_renderer::fallback::Renderer as FallbackRenderer;
use iced_runtime::{UserInterface, user_interface::Cache};
use iced_wgpu::{
    Engine, Renderer as WgpuRenderer,
    wgpu::{
        Backends, DeviceDescriptor, Instance, InstanceDescriptor, RequestAdapterOptions,
        TextureFormat,
    },
};
use kithara_ui_capture::Geometry;
use num_traits::cast::AsPrimitive;

use crate::iced::{
    fonts::{SANS, load_once},
    screenshot::Readback,
};

/// Photographs a page through iced with no window and no display.
///
/// Uses wgpu, not the software rasteriser, because windows draw with wgpu.
/// Another engine would answer a different question than what the window shows.
pub struct Photographer {
    readback: Readback,
    renderer: iced::Renderer,
}

impl Photographer {
    /// A renderer with the toolkit's own faces registered, drawing into a
    /// texture rather than into a surface.
    ///
    /// # Errors
    /// Returns an error for a poisoned font lock or an unavailable wgpu device.
    pub fn new() -> Result<Self, String> {
        load_once()?;

        let instance = Instance::new(&InstanceDescriptor {
            backends: Backends::PRIMARY,
            ..InstanceDescriptor::default()
        });
        let adapter = block_on(instance.request_adapter(&RequestAdapterOptions::default()))
            .map_err(|error| format!("no wgpu adapter: {error}"))?;
        let (device, queue) = block_on(adapter.request_device(&DeviceDescriptor::default()))
            .map_err(|error| format!("no wgpu device: {error}"))?;
        let format = if GAMMA_CORRECTION {
            TextureFormat::Rgba8UnormSrgb
        } else {
            TextureFormat::Rgba8Unorm
        };
        let readback = Readback::new(&device, &queue, format);
        let engine = Engine::new(&adapter, device, queue, format, None, Shell::headless());
        Ok(Self {
            readback,
            renderer: FallbackRenderer::Primary(WgpuRenderer::new(engine, SANS, Pixels(14.0))),
        })
    }

    /// One page, laid out and rasterised at the frame's geometry.
    ///
    /// The runtime's own interface draws instead of a hand-rolled pass.
    /// `update` builds window-layer overlays, and `draw` resets the renderer
    /// between pages.
    ///
    /// # Errors
    /// Fails for a software renderer or an incomplete GPU readback.
    pub fn shoot<Message>(
        &mut self,
        element: Element<'_, Message, Theme, iced::Renderer>,
        theme: &Theme,
        frame: Geometry,
    ) -> Result<Vec<u8>, String> {
        let scale = AsPrimitive::<f32>::as_(frame.scale);
        let logical = Size::new(
            AsPrimitive::<f32>::as_(frame.width) / scale,
            AsPrimitive::<f32>::as_(frame.height) / scale,
        );
        let mut ui = UserInterface::build(element, logical, Cache::default(), &mut self.renderer);
        drop(ui.update(
            &[iced::Event::Window(iced::window::Event::Rescaled(scale))],
            Cursor::Unavailable,
            &mut self.renderer,
            &mut clipboard::Null,
            &mut Vec::new(),
        ));
        let base = theme.base();
        ui.draw(
            &mut self.renderer,
            theme,
            &Style {
                text_color: base.text_color,
            },
            Cursor::Unavailable,
        );
        let FallbackRenderer::Primary(renderer) = &mut self.renderer else {
            return Err("the offscreen capture must rasterise through wgpu".to_owned());
        };
        self.readback.screenshot(
            renderer,
            &Viewport::with_physical_size(Size::new(frame.width, frame.height), scale),
            base.background_color,
        )
    }
}
