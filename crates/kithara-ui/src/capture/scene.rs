use masonry::vello::{
    Renderer,
    peniko::Color,
    wgpu::{Device, Queue, Texture, TextureFormat, TextureViewDescriptor},
};

use crate::{
    app::Frame,
    backends::{
        PassSize, RenderPassSpec, TargetSpec, area_renderer, create_target, read_back,
        render_wgpu_pass, request_device,
    },
    masonry::{external::Placeholders, shader::ShaderPass, vis::VisPass},
};

/// A wgpu device with no surface, plus the Vello renderer that targets it.
///
/// This is what photographs the retained host: it draws the same scene a
/// window would and reads the pixels back, so a headless machine can compare
/// the two hosts page by page.
pub struct Offscreen {
    device: Device,
    placeholders: Placeholders,
    queue: Queue,
    renderer: Renderer,
    shaders: ShaderPass,
    texture: Texture,
    vis: VisPass,
    height: u32,
    width: u32,
}

impl Offscreen {
    /// # Errors
    /// Fails when the machine offers no wgpu adapter or device, or when Vello
    /// cannot build its renderer.
    pub fn new(width: u32, height: u32) -> Result<Self, String> {
        let size = PassSize::new(width, height)
            .ok_or_else(|| format!("offscreen target rejected empty size {width}x{height}"))?;
        let (device, queue) = request_device()?;
        let renderer = area_renderer(&device)?;
        let texture = create_target(
            &device,
            TargetSpec {
                size,
                label: "kithara-capture",
                render_attachment: true,
            },
        );
        let shaders = ShaderPass::new(&device);
        let vis = VisPass::new(&device, TextureFormat::Rgba8Unorm);
        Ok(Self {
            device,
            queue,
            renderer,
            shaders,
            texture,
            vis,
            height,
            width,
            placeholders: Placeholders::default(),
        })
    }

    /// Rasterises tightly packed RGBA into caller-owned `out`, reused across pages.
    /// `base` is the skin's window colour; another clear colour differs from the
    /// other host wherever a document leaves its rectangle bare.
    ///
    /// # Errors
    /// Fails when the scene cannot render or pixels cannot be read back.
    pub fn rasterise(
        &mut self,
        frame: &Frame,
        scale: f64,
        base: Color,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        let view = self.texture.create_view(&TextureViewDescriptor::default());
        self.shaders.render(
            &self.device,
            &self.queue,
            &mut self.renderer,
            frame.shaders(),
        );
        self.placeholders
            .bind(&self.device, &mut self.renderer, frame.external_images());
        let size = PassSize {
            height: self.height,
            width: self.width,
        };
        render_wgpu_pass(
            &mut self.renderer,
            &self.device,
            &self.queue,
            &RenderPassSpec {
                base,
                scene: frame.scene(),
                size,
                view: &view,
            },
        )?;
        self.vis.render(
            &self.device,
            &self.queue,
            &view,
            frame.vis(),
            scale,
            [self.width, self.height],
        );

        read_back(
            &self.device,
            &self.queue,
            &self.texture,
            (self.width, self.height),
            out,
        )
    }
}
