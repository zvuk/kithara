use std::sync::OnceLock;

use bytemuck::cast_slice;
use iced::{
    Point, Rectangle, Size, Vector,
    advanced::{
        graphics::{
            Image, Viewport,
            mesh::{Mesh, SolidVertex2D},
        },
        image::Handle,
    },
    widget::canvas::Frame,
};
use iced_wgpu::{
    Geometry, Primitive, Renderer,
    primitive::Pipeline,
    wgpu::{
        self, BindingResource, BlendState, BufferUsages, ColorWrites, CommandEncoderDescriptor,
        Device, FilterMode, IndexFormat, MultisampleState, Operations, PipelineCompilationOptions,
        PrimitiveState, PrimitiveTopology, Queue, RenderPassDescriptor, SamplerDescriptor,
        TextureDimension, TextureFormat, TextureUsages, TextureView, TextureViewDescriptor,
        VertexStepMode,
        util::{BufferInitDescriptor, DeviceExt as _, TextureDataOrder},
    },
};
use kithara_platform::sync::Arc;
use num_traits::cast::AsPrimitive;

use super::iced_canvas::{layer_ranges, ordered};
use crate::{
    draw::{DrawCmd, Pt, Rect, ink, union},
    render::presentation::{Group, LayerState},
    shaping::TextResources,
};

mod consts {
    pub(super) const SAMPLER_BINDING: u32 = 2;
    pub(super) const QUAD_VERTICES: u32 = 4;
}

#[derive(Debug)]
pub(crate) struct Composite {
    refused: Arc<OnceLock<()>>,
    runs: Vec<(Rect, Vec<Mesh>, Vec<Image>)>,
    largest: u32,
    clip: Rectangle,
    source: Rectangle,
    params: [f32; 8],
    prepared: OnceLock<(wgpu::BindGroup, Rectangle<u32>)>,
}

impl Composite {
    pub(crate) fn new(
        renderer: &Renderer,
        group: &Group,
        resources: &TextResources,
        bounds: Rectangle,
        clip: Rectangle,
        state: LayerState,
    ) -> Self {
        let pose = state.pose.matrix();
        let stage = Rectangle::with_size(bounds.size());
        let source = group.picture.iter().fold(Rect::from(stage), |area, part| {
            let Some(mut region) = ink(&part.list) else {
                return area;
            };
            region.x += part.bounds.x;
            region.y += part.bounds.y;
            union(area, region)
        });
        let (x, y) = (source.x.floor(), source.y.floor());
        let w = (source.x + source.w).ceil() - x;
        let h = (source.y + source.h).ceil() - y;
        let origin = pose.apply(Pt { x, y });
        let params = [
            pose.xx * w / bounds.width,
            pose.xy * h / bounds.width,
            origin.x / bounds.width,
            state.opacity,
            pose.yx * w / bounds.height,
            pose.yy * h / bounds.height,
            origin.y / bounds.height,
            0.0,
        ];
        let mut runs: Vec<(Rect, Vec<Mesh>, Vec<Image>)> = Vec::new();
        let mut largest = 0;
        for part in group.picture.iter() {
            let mut offset = part.bounds;
            offset.x -= x;
            offset.y -= y;
            let leaf = Rect::from(Rectangle::with_size(Size::new(offset.w, offset.h)));
            let region = ink(&part.list).map_or(leaf, |ink| union(leaf, ink));
            largest = largest.max(image_limit(part.list.commands()));
            for range in layer_ranges(&part.list) {
                let mut frame = Frame::new(renderer, Size::new(w, h));
                ordered(&part.list.commands()[range], &mut frame, resources, region);
                if let Geometry::Live {
                    mut meshes, images, ..
                } = frame.into_geometry()
                {
                    meshes.iter_mut().for_each(super::linear::linearize);
                    runs.push((offset, meshes, images));
                }
            }
        }
        Self {
            runs,
            largest,
            clip,
            source: Rectangle::new(Point::new(x, y), Size::new(w, h)),
            params,
            prepared: OnceLock::new(),
            refused: group.refused.clone(),
        }
    }
}

fn image_limit(commands: &[DrawCmd]) -> u32 {
    commands
        .iter()
        .map(|cmd| match cmd {
            DrawCmd::Image { image, .. } if image.rgba().is_some() => {
                image.width().max(image.height())
            }
            DrawCmd::Image { .. } => u32::MAX,
            DrawCmd::Clip { list, .. } => image_limit(list.commands()),
            _ => 0,
        })
        .max()
        .unwrap_or_default()
}

fn buffer(device: &Device, contents: &[u8], usage: BufferUsages) -> wgpu::Buffer {
    device.create_buffer_init(&BufferInitDescriptor {
        label: None,
        contents,
        usage,
    })
}

fn scissor(local: Rectangle, offset: Rect, clip: Rectangle, scale: f32) -> Option<Rectangle<u32>> {
    (local.intersection(&(clip + Vector::new(offset.x, offset.y)))? * scale).snap()
}

fn texture(
    width: u32,
    height: u32,
    format: TextureFormat,
    usage: TextureUsages,
) -> wgpu::TextureDescriptor<'static> {
    wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format,
        usage: usage | TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    }
}

pub(crate) struct Program {
    pipeline: wgpu::RenderPipeline,
    mesh: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    format: TextureFormat,
}

impl Pipeline for Program {
    fn new(device: &Device, _: &Queue, format: TextureFormat) -> Self {
        let make = |source, buffers: &[wgpu::VertexBufferLayout<'_>]| {
            let topology = if buffers.is_empty() {
                PrimitiveTopology::TriangleStrip
            } else {
                PrimitiveTopology::TriangleList
            };
            let shader = device.create_shader_module(source);
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("presentation"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: None,
                    buffers,
                    compilation_options: PipelineCompilationOptions::default(),
                },
                primitive: PrimitiveState {
                    topology,
                    ..PrimitiveState::default()
                },
                depth_stencil: None,
                multisample: MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: None,
                    compilation_options: PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                        write_mask: ColorWrites::ALL,
                    })],
                }),
                multiview: None,
                cache: None,
            })
        };
        let solid = wgpu::VertexBufferLayout {
            array_stride: size_of::<SolidVertex2D>().as_(),
            step_mode: VertexStepMode::Vertex,
            attributes: &wgpu::vertex_attr_array![0=>Float32x2,1=>Float32x4],
        };
        Self {
            pipeline: make(wgpu::include_wgsl!("group.wgsl"), &[]),
            mesh: make(wgpu::include_wgsl!("mesh.wgsl"), &[solid]),
            format,
            sampler: device.create_sampler(&SamplerDescriptor {
                mag_filter: FilterMode::Linear,
                min_filter: FilterMode::Linear,
                ..SamplerDescriptor::default()
            }),
        }
    }

    fn trim(&mut self) {}
}

impl Program {
    fn bind(&self, device: &Device, view: Option<&TextureView>, params: &[f32]) -> wgpu::BindGroup {
        let buffer = buffer(device, cast_slice(params), BufferUsages::UNIFORM);
        let binding = |binding, resource| wgpu::BindGroupEntry { binding, resource };
        let uniform = binding(0, buffer.as_entire_binding());
        let sampler = BindingResource::Sampler(&self.sampler);
        let (pipeline, entries): (_, &[_]) = match view {
            None => (&self.mesh, &[uniform]),
            Some(view) => (
                &self.pipeline,
                &[
                    uniform,
                    binding(1, BindingResource::TextureView(view)),
                    binding(consts::SAMPLER_BINDING, sampler),
                ],
            ),
        };
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries,
        })
    }

    fn images(
        &self,
        device: &Device,
        queue: &Queue,
        pass: &mut wgpu::RenderPass<'_>,
        images: &[Image],
        placement: (Rectangle, Rect, f32),
    ) {
        let (local, offset, scale) = placement;
        for item in images {
            let Image::Raster {
                image,
                bounds: rect,
                clip_bounds,
            } = item
            else {
                continue;
            };
            let Handle::Rgba {
                width,
                height,
                pixels,
                ..
            } = &image.handle
            else {
                continue;
            };
            let Some(clip) = scissor(local, offset, *clip_bounds, scale) else {
                continue;
            };
            let format = if self.format.is_srgb() {
                TextureFormat::Rgba8UnormSrgb
            } else {
                TextureFormat::Rgba8Unorm
            };
            let texture = device.create_texture_with_data(
                queue,
                &texture(*width, *height, format, TextureUsages::empty()),
                TextureDataOrder::LayerMajor,
                pixels,
            );
            let (sin, cos) = image.rotation.0.sin_cos();
            let (w, h) = (local.width, local.height);
            let (xx, yx) = (rect.width * cos, rect.width * sin);
            let (xy, yy) = (-rect.height * sin, rect.height * cos);
            let params = [
                xx / w,
                xy / w,
                (offset.x + rect.center_x() - (xx + xy) * 0.5) / w,
                image.opacity,
                yx / h,
                yy / h,
                (offset.y + rect.center_y() - (yx + yy) * 0.5) / h,
                1.0,
            ];
            let view = texture.create_view(&TextureViewDescriptor::default());
            let binding = self.bind(device, Some(&view), &params);
            pass.set_pipeline(&self.pipeline);
            pass.set_scissor_rect(clip.x, clip.y, clip.width, clip.height);
            pass.set_bind_group(0, &binding, &[]);
            pass.draw(0..consts::QUAD_VERTICES, 0..1);
        }
    }

    fn raster(
        &self,
        device: &Device,
        queue: &Queue,
        group: &Composite,
        scale: f32,
        size: (u32, u32),
    ) -> TextureView {
        let bounds = group.source;
        let (width, height) = size;
        let desc = texture(width, height, self.format, TextureUsages::RENDER_ATTACHMENT);
        let view = device
            .create_texture(&desc)
            .create_view(&TextureViewDescriptor::default());
        let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor::default());
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                depth_slice: None,
                ops: Operations::default(),
            })],
            ..RenderPassDescriptor::default()
        });
        let local = Rectangle::with_size(bounds.size());
        for &(offset, ref meshes, ref images) in &group.runs {
            let placement = [offset.x, offset.y, bounds.width, bounds.height];
            let bind = self.bind(device, None, &placement);
            for mesh in meshes {
                let Some(clip) = scissor(local, offset, mesh.clip_bounds(), scale) else {
                    continue;
                };
                let Mesh::Solid { buffers, .. } = mesh else {
                    unreachable!("linearized mesh")
                };
                let indices = mesh.indices();
                if indices.is_empty() {
                    continue;
                }
                let vertices = cast_slice(&buffers.vertices);
                let count = indices.len().as_();
                let vertices = buffer(device, vertices, BufferUsages::VERTEX);
                let indices = buffer(device, cast_slice(indices), BufferUsages::INDEX);
                pass.set_pipeline(&self.mesh);
                pass.set_bind_group(0, &bind, &[]);
                pass.set_scissor_rect(clip.x, clip.y, clip.width, clip.height);
                pass.set_vertex_buffer(0, vertices.slice(..));
                pass.set_index_buffer(indices.slice(..), IndexFormat::Uint32);
                pass.draw_indexed(0..count, 0, 0..1);
            }
            self.images(device, queue, &mut pass, images, (local, offset, scale));
        }
        drop(pass);
        queue.submit([encoder.finish()]);
        view
    }
}

impl Primitive for Composite {
    type Pipeline = Program;

    fn draw(&self, program: &Program, pass: &mut wgpu::RenderPass<'_>) -> bool {
        if self.refused.get().is_some() {
            return false;
        }
        if let Some((binding, clip)) = self.prepared.get() {
            pass.set_scissor_rect(clip.x, clip.y, clip.width, clip.height);
            pass.set_pipeline(&program.pipeline);
            pass.set_bind_group(0, binding, &[]);
            pass.draw(0..consts::QUAD_VERTICES, 0..1);
        }
        true
    }

    fn prepare(
        &self,
        program: &mut Program,
        device: &Device,
        queue: &Queue,
        bounds: &Rectangle,
        viewport: &Viewport,
    ) {
        let scale = viewport.scale_factor();
        let Some(clip) = bounds
            .intersection(&self.clip)
            .and_then(|rect| (rect * scale).snap())
        else {
            return;
        };
        let size: (u32, u32) = (
            (self.source.width * scale).ceil().as_(),
            (self.source.height * scale).ceil().as_(),
        );
        let limit = device.limits().max_texture_dimension_2d;
        if size.0.min(size.1) == 0 || size.0.max(size.1).max(self.largest) > limit {
            self.refused.get_or_init(|| ());
            return;
        }
        let view = program.raster(device, queue, self, scale, size);
        let binding = program.bind(device, Some(&view), &self.params);
        self.prepared.get_or_init(|| (binding, clip));
    }
}
