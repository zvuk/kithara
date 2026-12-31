use std::{
    fmt,
    sync::{OnceLock, Weak},
};

use bytemuck::cast_slice;
use iced::{
    Rectangle,
    advanced::{
        graphics::{Image, Viewport, geometry::frame::Backend as _, mesh::Mesh},
        image::Handle,
    },
};
use iced_wgpu::{
    Primitive,
    geometry::{Frame, Geometry},
    primitive::Pipeline,
    wgpu::{
        self, BindingResource, BlendState, BufferUsages, Color, ColorWrites,
        CommandEncoderDescriptor, Device, FilterMode, IndexFormat, LoadOp, MultisampleState,
        PipelineCompilationOptions, PrimitiveState, PrimitiveTopology, Queue, RenderPassDescriptor,
        SamplerDescriptor, StoreOp, TextureDimension, TextureFormat, TextureUsages, TextureView,
        TextureViewDescriptor, VertexStepMode,
        util::{BufferInitDescriptor, DeviceExt as _, TextureDataOrder},
    },
};
use kithara_platform::sync::Arc;
use num_traits::cast::AsPrimitive;

use super::iced_canvas::{layer_ranges, ordered};
use crate::{
    draw::{Rect, Transform, ink, union},
    render::presentation::Part,
    shaping::TextResources,
};

mod consts {
    pub(super) const MESH_STRIDE: u64 = 24;
    pub(super) const GRADIENT_STRIDE: u64 = 104;
    pub(super) const UNIFORM_BINDING: u32 = 2;
    pub(super) const QUAD_VERTICES: u32 = 4;
}

pub(crate) struct Composite {
    pub(crate) refused: Arc<OnceLock<()>>,
    list: Arc<Vec<Part>>,
    resources: Arc<TextResources>,
    clip: Rectangle,
    params: [f32; 8],
    prepared: OnceLock<(wgpu::BindGroup, Rectangle<u32>)>,
}

impl fmt::Debug for Composite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Composite")
            .field("clip", &self.clip)
            .finish_non_exhaustive()
    }
}

impl Composite {
    pub(crate) fn new(
        list: Arc<Vec<Part>>,
        resources: Arc<TextResources>,
        bounds: Rectangle,
        clip: Rectangle,
        pose: Transform,
        opacity: f32,
    ) -> Self {
        let params = [
            pose.xx,
            pose.xy * bounds.height / bounds.width,
            pose.dx / bounds.width,
            opacity,
            pose.yx * bounds.width / bounds.height,
            pose.yy,
            pose.dy / bounds.height,
            0.0,
        ];
        Self {
            list,
            resources,
            clip,
            params,
            prepared: OnceLock::new(),
            refused: Arc::default(),
        }
    }
}

struct Cached {
    list: Weak<Vec<Part>>,
    size: (u32, u32),
    uniform: wgpu::Buffer,
    binding: wgpu::BindGroup,
}

pub(crate) struct Program {
    pipeline: wgpu::RenderPipeline,
    mesh: wgpu::RenderPipeline,
    gradient: wgpu::RenderPipeline,
    image: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    format: TextureFormat,
    cache: Vec<Cached>,
}

impl Pipeline for Program {
    fn new(device: &Device, _: &Queue, format: TextureFormat) -> Self {
        let make = |source, buffers: &[wgpu::VertexBufferLayout<'_>], topology, blend| {
            let shader = device.create_shader_module(source);
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("presentation"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vertex"),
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
                    entry_point: Some("fragment"),
                    compilation_options: PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(blend),
                        write_mask: ColorWrites::ALL,
                    })],
                }),
                multiview: None,
                cache: None,
            })
        };
        let pipeline = make(
            wgpu::include_wgsl!("group.wgsl"),
            &[],
            PrimitiveTopology::TriangleStrip,
            BlendState::PREMULTIPLIED_ALPHA_BLENDING,
        );
        let mesh = make(
            wgpu::include_wgsl!("mesh.wgsl"),
            &[wgpu::VertexBufferLayout {
                array_stride: consts::MESH_STRIDE,
                step_mode: VertexStepMode::Vertex,
                attributes: &wgpu::vertex_attr_array![0=>Float32x2,1=>Float32x4],
            }],
            PrimitiveTopology::TriangleList,
            BlendState::ALPHA_BLENDING,
        );
        let gradient = make(
            wgpu::include_wgsl!("gradient.wgsl"),
            &[wgpu::VertexBufferLayout {
                array_stride: consts::GRADIENT_STRIDE,
                step_mode: VertexStepMode::Vertex,
                attributes: &wgpu::vertex_attr_array![0=>Float32x2,1=>Uint32x4,2=>Uint32x4,3=>Uint32x4,4=>Uint32x4,5=>Uint32x4,6=>Float32x4],
            }],
            PrimitiveTopology::TriangleList,
            BlendState::PREMULTIPLIED_ALPHA_BLENDING,
        );
        let image = make(
            wgpu::include_wgsl!("group.wgsl"),
            &[],
            PrimitiveTopology::TriangleStrip,
            BlendState::ALPHA_BLENDING,
        );
        Self {
            pipeline,
            mesh,
            gradient,
            image,
            format,
            cache: Vec::new(),
            sampler: device.create_sampler(&SamplerDescriptor {
                mag_filter: FilterMode::Linear,
                min_filter: FilterMode::Linear,
                ..SamplerDescriptor::default()
            }),
        }
    }

    fn trim(&mut self) {
        self.cache.retain(|entry| entry.list.strong_count() > 0);
    }
}

impl Program {
    fn bind(
        &self,
        device: &Device,
        pipeline: &wgpu::RenderPipeline,
        view: &TextureView,
        params: &[f32; 8],
    ) -> (wgpu::Buffer, wgpu::BindGroup) {
        let buffer = device.create_buffer_init(&BufferInitDescriptor {
            label: Some("presentation"),
            contents: cast_slice(params),
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
        });
        let binding = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("presentation"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::TextureView(view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: consts::UNIFORM_BINDING,
                    resource: buffer.as_entire_binding(),
                },
            ],
        });
        (buffer, binding)
    }

    fn images(
        &self,
        device: &Device,
        queue: &Queue,
        pass: &mut wgpu::RenderPass<'_>,
        images: Vec<Image>,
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
            } = image.handle
            else {
                continue;
            };
            let Some(clip) = local
                .intersection(&Rectangle {
                    x: clip_bounds.x + offset.x,
                    y: clip_bounds.y + offset.y,
                    ..clip_bounds
                })
                .and_then(|rect| (rect * scale).snap())
            else {
                continue;
            };
            let format = if self.format.is_srgb() {
                TextureFormat::Rgba8UnormSrgb
            } else {
                TextureFormat::Rgba8Unorm
            };
            let texture = device.create_texture_with_data(
                queue,
                &wgpu::TextureDescriptor {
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
                    usage: TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                },
                TextureDataOrder::LayerMajor,
                &pixels,
            );
            let (sin, cos) = image.rotation.0.sin_cos();
            let (w, h) = (local.width, local.height);
            let (xx, xy, yx, yy) = (
                rect.width * cos,
                -rect.height * sin,
                rect.width * sin,
                rect.height * cos,
            );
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
            let (_, binding) = self.bind(
                device,
                &self.image,
                &texture.create_view(&TextureViewDescriptor::default()),
                &params,
            );
            pass.set_pipeline(&self.image);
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
        bounds: Rectangle,
        scale: f32,
        size: (u32, u32),
    ) -> TextureView {
        let (width, height) = size;
        let view = device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("presentation"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: self.format,
                usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&TextureViewDescriptor::default());
        let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor::default());
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: LoadOp::Clear(Color::TRANSPARENT),
                    store: StoreOp::Store,
                },
            })],
            ..RenderPassDescriptor::default()
        });
        let local = Rectangle::with_size(bounds.size());
        for part in group.list.iter() {
            let offset = part.bounds;
            let leaf = Rect {
                x: 0.0,
                y: 0.0,
                ..offset
            };
            let region = ink(&part.list).map_or(leaf, |bounds| union(leaf, bounds));
            for range in layer_ranges(&part.list) {
                let mut frame = Frame::new(local);
                ordered(
                    &part.list.commands()[range],
                    &mut frame,
                    &group.resources,
                    region,
                );
                let Geometry::Live { meshes, images, .. } = frame.into_geometry() else {
                    continue;
                };
                for mesh in meshes {
                    let clip_bounds = mesh.clip_bounds();
                    let Some(clip) = local
                        .intersection(&Rectangle {
                            x: clip_bounds.x + offset.x,
                            y: clip_bounds.y + offset.y,
                            ..clip_bounds
                        })
                        .and_then(|rect| (rect * scale).snap())
                    else {
                        continue;
                    };
                    let buffer = |contents: &[u8], usage| {
                        device.create_buffer_init(&BufferInitDescriptor {
                            label: None,
                            contents,
                            usage,
                        })
                    };
                    let (vertices, indices) = match mesh {
                        Mesh::Solid { mut buffers, .. } => {
                            for vertex in &mut buffers.vertices {
                                vertex.position[0] = (vertex.position[0] + offset.x) / bounds.width;
                                vertex.position[1] =
                                    (vertex.position[1] + offset.y) / bounds.height;
                            }
                            pass.set_pipeline(&self.mesh);
                            (
                                buffer(cast_slice(&buffers.vertices), BufferUsages::VERTEX),
                                buffers.indices,
                            )
                        }
                        Mesh::Gradient { buffers, .. } => {
                            let params = [offset.x, offset.y, bounds.width, bounds.height];
                            let uniform = buffer(cast_slice(&params), BufferUsages::UNIFORM);
                            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                                label: None,
                                layout: &self.gradient.get_bind_group_layout(0),
                                entries: &[wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: uniform.as_entire_binding(),
                                }],
                            });
                            pass.set_pipeline(&self.gradient);
                            pass.set_bind_group(0, &bind, &[]);
                            (
                                buffer(cast_slice(&buffers.vertices), BufferUsages::VERTEX),
                                buffers.indices,
                            )
                        }
                    };
                    if indices.is_empty() {
                        continue;
                    }
                    let count = indices.len().as_();
                    let indices = buffer(cast_slice(&indices), BufferUsages::INDEX);
                    pass.set_scissor_rect(clip.x, clip.y, clip.width, clip.height);
                    pass.set_vertex_buffer(0, vertices.slice(..));
                    pass.set_index_buffer(indices.slice(..), IndexFormat::Uint32);
                    pass.draw_indexed(0..count, 0, 0..1);
                }
                self.images(device, queue, &mut pass, images, (local, offset, scale));
            }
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
            (bounds.width * scale).ceil().as_(),
            (bounds.height * scale).ceil().as_(),
        );
        if size.0.max(size.1) > device.limits().max_texture_dimension_2d {
            self.refused.get_or_init(|| ());
            return;
        }
        let list = Arc::downgrade(&self.list);
        program
            .cache
            .retain(|entry| !entry.list.ptr_eq(&list) || entry.size == size);
        let binding = if let Some(entry) =
            program.cache.iter().find(|entry| entry.list.ptr_eq(&list))
        {
            queue.write_buffer(&entry.uniform, 0, cast_slice(&self.params));
            entry.binding.clone()
        } else {
            let view = program.raster(device, queue, self, *bounds, scale, size);
            let (uniform, binding) = program.bind(device, &program.pipeline, &view, &self.params);
            program.cache.push(Cached {
                list,
                size,
                uniform,
                binding: binding.clone(),
            });
            binding
        };
        self.prepared.get_or_init(|| (binding, clip));
    }
}
