use std::collections::BTreeMap;

use iced::{
    Element, Length, Rectangle,
    mouse::Cursor,
    wgpu,
    wgpu::{
        BindingResource, BindingType, Color, FilterMode, LoadOp, SamplerBindingType,
        SamplerDescriptor, ShaderStages, StoreOp, TextureDimension, TextureFormat,
        TextureSampleType, TextureUsages, TextureViewDescriptor, TextureViewDimension,
    },
    widget::{Space, shader, shader::Shader},
};
use kithara_platform::sync::Arc;
use num_traits::cast::AsPrimitive as _;

use crate::{
    draw::ImageId,
    hosts::shader::{
        COMPOSITE_WGSL, ShaderFrame, UniformSlotLabels, WgslPipelineConfig,
        fragment_uniform_layout, logical_extent, uniform_buffer_slot, wgsl_render_pipeline,
    },
    render::{Published, document::Ctx},
    shader::ShaderSpec,
};

pub(crate) fn view<'a>(spec: &ShaderSpec, path: &str, ctx: Ctx<'_, '_>) -> Element<'a, Published> {
    let frame = match ShaderFrame::read(spec, path, &ctx, ctx.ui) {
        Ok(frame) => frame,
        Err(error) => {
            tracing::error!(%error, "document shader did not produce a frame");
            return Space::new().into();
        }
    };
    Shader::new(Program(frame))
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

#[derive(Clone, Debug)]
struct Program(ShaderFrame);

impl shader::Program<Published> for Program {
    type Primitive = Primitive;
    type State = ();

    fn draw(&self, _state: &Self::State, _cursor: Cursor, _bounds: Rectangle) -> Self::Primitive {
        Primitive(self.0.clone())
    }
}

#[derive(Debug)]
struct Primitive(ShaderFrame);

impl shader::Primitive for Primitive {
    type Pipeline = Pipeline;

    /// The immediate host draws the document shader in two passes: this one
    /// pastes the offscreen image [`Self::prepare`] filled. The retained host
    /// has no counterpart - it hands Vello the same image and Vello composites
    /// it - so this cost belongs to the split, not to either host being slower.
    fn draw(&self, pipeline: &Self::Pipeline, render_pass: &mut wgpu::RenderPass<'_>) -> bool {
        let Some(slot) = pipeline.slots.get(self.0.image()) else {
            return true;
        };
        render_pass.set_pipeline(&pipeline.composite);
        render_pass.set_bind_group(0, &slot.texture_bind_group, &[]);
        render_pass.draw(0..3, 0..1);
        true
    }

    /// Resolves the program, the image slot and the uniforms for this frame,
    /// then runs the document's own fragment into that image.
    ///
    /// The two halves are timed apart: everything up to the uniform write is
    /// bookkeeping this host does per frame, and [`offscreen`] is the shader
    /// itself. Folding them together would report a slow shader for a slow
    /// lookup. The outer label encloses the inner one, so the bookkeeping is
    /// their difference, not the outer number.
    fn prepare(
        &self,
        pipeline: &mut Self::Pipeline,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bounds: &Rectangle,
        _viewport: &shader::Viewport,
    ) {
        let Some(size) = logical_extent(bounds.width, bounds.height) else {
            pipeline.slots.remove(self.0.image());
            return;
        };
        let source = self.0.source();
        if !pipeline.programs.contains_key(source) {
            pipeline.programs.insert(
                source.clone(),
                program_pipeline(device, &pipeline.uniform_layout, source),
            );
        }
        let slot = pipeline
            .slots
            .entry(self.0.image().clone())
            .or_insert_with(|| {
                Slot::new(
                    device,
                    &pipeline.uniform_layout,
                    &pipeline.texture_layout,
                    &pipeline.sampler,
                    source.clone(),
                    self.0.uniform_byte_len(),
                    size,
                )
            });
        if slot.source != *source || slot.uniform_size != self.0.uniform_byte_len() {
            *slot = Slot::new(
                device,
                &pipeline.uniform_layout,
                &pipeline.texture_layout,
                &pipeline.sampler,
                source.clone(),
                self.0.uniform_byte_len(),
                size,
            );
        } else if slot.size != size {
            slot.resize(device, &pipeline.texture_layout, &pipeline.sampler, size);
        }
        let Some(program) = pipeline.programs.get(source) else {
            return;
        };
        let viewport: [f32; 2] = [size[0].as_(), size[1].as_()];
        self.0.write_uniforms(viewport, &mut slot.uniform_bytes);
        queue.write_buffer(&slot.uniform_buffer, 0, &slot.uniform_bytes);
        offscreen(device, queue, program, slot);
    }
}

/// Runs one document fragment into the slot's own texture, on its own submit.
fn offscreen(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    program: &wgpu::RenderPipeline,
    slot: &Slot,
) {
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("kithara_ui.shader.iced.encoder"),
    });
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("kithara_ui.shader.iced.pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &slot.texture_view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: LoadOp::Clear(Color::TRANSPARENT),
                    store: StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        pass.set_pipeline(program);
        pass.set_bind_group(0, &slot.uniform_bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
    queue.submit([encoder.finish()]);
}

struct Pipeline {
    programs: BTreeMap<Arc<str>, wgpu::RenderPipeline>,
    slots: BTreeMap<ImageId, Slot>,
    texture_layout: wgpu::BindGroupLayout,
    uniform_layout: wgpu::BindGroupLayout,
    composite: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
}

impl shader::Pipeline for Pipeline {
    fn new(device: &wgpu::Device, _queue: &wgpu::Queue, format: TextureFormat) -> Self {
        let uniform_layout = uniform_layout(device);
        let texture_layout = texture_layout(device);
        let sampler = device.create_sampler(&SamplerDescriptor {
            label: Some("kithara_ui.shader.iced.sampler"),
            mag_filter: FilterMode::Linear,
            min_filter: FilterMode::Linear,
            ..SamplerDescriptor::default()
        });
        let composite = composite_pipeline(device, &texture_layout, format);
        Self {
            composite,
            sampler,
            texture_layout,
            uniform_layout,
            programs: BTreeMap::new(),
            slots: BTreeMap::new(),
        }
    }
}

struct Slot {
    source: Arc<str>,
    texture_bind_group: wgpu::BindGroup,
    uniform_bind_group: wgpu::BindGroup,
    uniform_buffer: wgpu::Buffer,
    texture_view: wgpu::TextureView,
    uniform_bytes: Vec<u8>,
    size: [u32; 2],
    uniform_size: usize,
}

impl Slot {
    fn new(
        device: &wgpu::Device,
        uniform_layout: &wgpu::BindGroupLayout,
        texture_layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        source: Arc<str>,
        uniform_size: usize,
        size: [u32; 2],
    ) -> Self {
        let (uniform_buffer, uniform_bind_group) = uniform_buffer_slot!(
            wgpu,
            device,
            uniform_layout,
            uniform_size.as_(),
            UniformSlotLabels {
                bind_group: "kithara_ui.shader.iced.uniform_bind_group",
                buffer: "kithara_ui.shader.iced.uniforms",
            }
        );
        let (texture_view, texture_bind_group) = texture(
            device,
            texture_layout,
            sampler,
            size,
            "kithara_ui.shader.iced.image",
        );
        Self {
            size,
            source,
            texture_bind_group,
            texture_view,
            uniform_bind_group,
            uniform_buffer,
            uniform_bytes: Vec::with_capacity(uniform_size),
            uniform_size,
        }
    }

    fn resize(
        &mut self,
        device: &wgpu::Device,
        texture_layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        size: [u32; 2],
    ) {
        (self.texture_view, self.texture_bind_group) = texture(
            device,
            texture_layout,
            sampler,
            size,
            "kithara_ui.shader.iced.image",
        );
        self.size = size;
    }
}

fn uniform_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    fragment_uniform_layout!(wgpu, device, "kithara_ui.shader.iced.uniform_layout")
}

fn texture_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("kithara_ui.shader.iced.texture_layout"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: ShaderStages::FRAGMENT,
                ty: BindingType::Sampler(SamplerBindingType::Filtering),
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: ShaderStages::FRAGMENT,
                ty: BindingType::Texture {
                    sample_type: TextureSampleType::Float { filterable: true },
                    view_dimension: TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
        ],
    })
}

fn program_pipeline(
    device: &wgpu::Device,
    uniform_layout: &wgpu::BindGroupLayout,
    source: &str,
) -> wgpu::RenderPipeline {
    wgsl_render_pipeline!(
        wgpu,
        device,
        uniform_layout,
        TextureFormat::Rgba8Unorm,
        WgslPipelineConfig {
            alpha_blend: false,
            labels: ["kithara_ui.shader.iced.program"; 3],
            source,
        }
    )
}

fn composite_pipeline(
    device: &wgpu::Device,
    texture_layout: &wgpu::BindGroupLayout,
    format: TextureFormat,
) -> wgpu::RenderPipeline {
    wgsl_render_pipeline!(
        wgpu,
        device,
        texture_layout,
        format,
        WgslPipelineConfig {
            alpha_blend: true,
            labels: ["kithara_ui.shader.iced.composite"; 3],
            source: COMPOSITE_WGSL,
        }
    )
}

fn texture(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    size: [u32; 2],
    label: &'static str,
) -> (wgpu::TextureView, wgpu::BindGroup) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format: TextureFormat::Rgba8Unorm,
        usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let view = texture.create_view(&TextureViewDescriptor::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        layout,
        label: Some(label),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: BindingResource::Sampler(sampler),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: BindingResource::TextureView(&view),
            },
        ],
    });
    (view, bind_group)
}
