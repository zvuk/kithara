//! Shared offscreen Vello device, target, and render-pass setup.

use futures_lite::future::block_on;
#[cfg(test)]
use vello::wgpu::TextureViewDescriptor;
use vello::{
    AaConfig, AaSupport, RenderParams, Renderer, RendererOptions, Scene,
    peniko::Color,
    wgpu::{
        Device, DeviceDescriptor, Extent3d, Queue, RequestAdapterOptions, Texture,
        TextureDescriptor, TextureDimension, TextureFormat, TextureUsages, TextureView,
    },
};

#[cfg(test)]
use super::read_back;
use super::vello_instance;

/// Positive width/height for an offscreen Vello target.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PassSize {
    pub(crate) height: u32,
    pub(crate) width: u32,
}

impl PassSize {
    /// Returns `None` when either edge is empty.
    #[must_use]
    pub(crate) const fn new(width: u32, height: u32) -> Option<Self> {
        if width == 0 || height == 0 {
            None
        } else {
            Some(Self { height, width })
        }
    }
}

/// How an offscreen target is labelled and which attachments it accepts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TargetSpec {
    pub(crate) label: &'static str,
    pub(crate) render_attachment: bool,
    pub(crate) size: PassSize,
}

/// Scene, view, and clear colour for one Vello `render_to_texture` submit.
pub(crate) struct RenderPassSpec<'a> {
    pub(crate) base: Color,
    pub(crate) scene: &'a Scene,
    pub(crate) size: PassSize,
    pub(crate) view: &'a TextureView,
}

/// Scene and clear colour for an offscreen render that ends in a CPU readback.
#[cfg(test)]
pub(crate) struct SceneRgbaSpec<'a> {
    pub(crate) base: Color,
    pub(crate) scene: &'a Scene,
    pub(crate) size: PassSize,
}

/// Opens a headless wgpu device for offscreen Vello work.
///
/// # Errors
/// Fails when the machine offers no adapter or device.
pub(crate) fn request_device() -> Result<(Device, Queue), String> {
    let instance = vello_instance();
    let adapter = block_on(instance.request_adapter(&RequestAdapterOptions::default()))
        .map_err(|error| format!("no wgpu adapter: {error}"))?;
    block_on(adapter.request_device(&DeviceDescriptor::default()))
        .map_err(|error| format!("no wgpu device: {error}"))
}

/// Builds the area-only Vello renderer used by conformance and capture.
///
/// # Errors
/// Fails when Vello cannot initialise its GPU pipelines.
pub(crate) fn area_renderer(device: &Device) -> Result<Renderer, String> {
    Renderer::new(
        device,
        RendererOptions {
            use_cpu: false,
            antialiasing_support: AaSupport::area_only(),
            num_init_threads: None,
            pipeline_cache: None,
        },
    )
    .map_err(|error| format!("vello renderer: {error}"))
}

/// Allocates an RGBA8 offscreen texture for Vello storage and optional passes.
pub(crate) fn create_target(device: &Device, spec: TargetSpec) -> Texture {
    let mut usage = TextureUsages::STORAGE_BINDING | TextureUsages::COPY_SRC;
    if spec.render_attachment {
        usage |= TextureUsages::RENDER_ATTACHMENT;
    }
    device.create_texture(&TextureDescriptor {
        label: Some(spec.label),
        size: Extent3d {
            width: spec.size.width,
            height: spec.size.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format: TextureFormat::Rgba8Unorm,
        usage,
        view_formats: &[],
    })
}

/// Renders `spec.scene` into `spec.view` with area antialiasing.
///
/// # Errors
/// Fails when Vello cannot complete `render_to_texture`.
pub(crate) fn render_wgpu_pass(
    renderer: &mut Renderer,
    device: &Device,
    queue: &Queue,
    spec: &RenderPassSpec<'_>,
) -> Result<(), String> {
    renderer
        .render_to_texture(
            device,
            queue,
            spec.scene,
            spec.view,
            &RenderParams {
                base_color: spec.base,
                width: spec.size.width,
                height: spec.size.height,
                antialiasing_method: AaConfig::Area,
            },
        )
        .map_err(|error| format!("render_to_texture: {error}"))
}

/// Renders `spec.scene` into a fresh target and reads tightly packed RGBA8.
///
/// # Errors
/// Fails when the scene cannot render or pixels cannot be read back.
#[cfg(test)]
pub(crate) fn render_scene_rgba(
    renderer: &mut Renderer,
    device: &Device,
    queue: &Queue,
    spec: &SceneRgbaSpec<'_>,
) -> Result<Vec<u8>, String> {
    let texture = create_target(
        device,
        TargetSpec {
            label: "kithara-ui.offscreen",
            render_attachment: false,
            size: spec.size,
        },
    );
    let view = texture.create_view(&TextureViewDescriptor::default());
    render_wgpu_pass(
        renderer,
        device,
        queue,
        &RenderPassSpec {
            base: spec.base,
            scene: spec.scene,
            size: spec.size,
            view: &view,
        },
    )?;
    let mut rgba = Vec::new();
    read_back(
        device,
        queue,
        &texture,
        (spec.size.width, spec.size.height),
        &mut rgba,
    )?;
    Ok(rgba)
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn pass_size_rejects_empty_edges() {
        assert_eq!(PassSize::new(0, 8), None);
        assert_eq!(PassSize::new(8, 0), None);
        assert_eq!(
            PassSize::new(8, 8),
            Some(PassSize {
                height: 8,
                width: 8
            })
        );
    }

    #[kithara::test]
    fn target_spec_preserves_attachment_flag() {
        let size = PassSize::new(4, 4).expect("non-empty");
        let with_pass = TargetSpec {
            size,
            label: "with-pass",
            render_attachment: true,
        };
        let storage_only = TargetSpec {
            size,
            label: "storage",
            render_attachment: false,
        };
        assert!(with_pass.render_attachment);
        assert!(!storage_only.render_attachment);
        assert_eq!(with_pass.size, storage_only.size);
    }
}
