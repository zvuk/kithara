//! Host-neutral WGSL pipeline pieces expanded against a toolkit `$wgpu` ident.

/// Uniform buffer and bind group slot backed by a toolkit GPU backend.
#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) struct UniformSlot<G, B> {
    pub(crate) bind_group: G,
    pub(crate) buffer: B,
}

/// Labels for a uniform buffer and the bind group that exposes it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct UniformSlotLabels {
    pub(crate) bind_group: &'static str,
    pub(crate) buffer: &'static str,
}

/// Source, labels, and blend choice for a fullscreen-triangle WGSL pipeline.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct WgslPipelineConfig<'a> {
    pub(crate) alpha_blend: bool,
    pub(crate) labels: [&'static str; 3],
    pub(crate) source: &'a str,
}

#[cfg(feature = "iced")]
mod consts {
    /// WGSL that samples a bound 2D image across a fullscreen triangle.
    pub(crate) const COMPOSITE_WGSL: &str = r#"
@group(0) @binding(0) var image_sampler: sampler;
@group(0) @binding(1) var image: texture_2d<f32>;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VertexOutput {
    let x = f32((vertex_index << 1u) & 2u);
    let y = f32(vertex_index & 2u);
    var output: VertexOutput;
    output.position = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    output.uv = vec2<f32>(x, y);
    return output;
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    return textureSample(image, image_sampler, input.uv);
}
"#;
}

#[cfg(feature = "iced")]
pub(crate) use consts::COMPOSITE_WGSL;

/// Builds a fragment-visible uniform bind-group layout against `$wgpu`.
macro_rules! fragment_uniform_layout {
    ($wgpu:ident, $device:expr, $label:expr) => {
        $device.create_bind_group_layout(&$wgpu::BindGroupLayoutDescriptor {
            label: Some($label),
            entries: &[$wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: $wgpu::ShaderStages::FRAGMENT,
                ty: $wgpu::BindingType::Buffer {
                    ty: $wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        })
    };
}

pub(crate) use fragment_uniform_layout;

/// Allocates a uniform buffer and bind group against `$wgpu`.
macro_rules! uniform_buffer_slot {
    ($wgpu:ident, $device:expr, $layout:expr, $size:expr, $labels:expr) => {{
        let labels: $crate::hosts::shader::UniformSlotLabels = $labels;
        let buffer = $device.create_buffer(&$wgpu::BufferDescriptor {
            label: Some(labels.buffer),
            size: $size,
            usage: $wgpu::BufferUsages::UNIFORM | $wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = $device.create_bind_group(&$wgpu::BindGroupDescriptor {
            layout: $layout,
            label: Some(labels.bind_group),
            entries: &[$wgpu::BindGroupEntry {
                binding: 0,
                resource: buffer.as_entire_binding(),
            }],
        });
        (buffer, bind_group)
    }};
}

pub(crate) use uniform_buffer_slot;

/// Builds a fullscreen-triangle render pipeline against `$wgpu`.
///
/// `$config` is a [`WgslPipelineConfig`]; `$format` stays at the call site so
/// each host keeps its own wgpu `TextureFormat` type.
macro_rules! wgsl_render_pipeline {
    ($wgpu:ident, $device:expr, $bind_group_layout:expr, $format:expr, $config:expr) => {{
        let config: $crate::hosts::shader::WgslPipelineConfig<'_> = $config;
        let [layout_label, shader_label, pipeline_label] = config.labels;
        let blend = config
            .alpha_blend
            .then_some($wgpu::BlendState::ALPHA_BLENDING);
        let layout = $device.create_pipeline_layout(&$wgpu::PipelineLayoutDescriptor {
            label: Some(layout_label),
            bind_group_layouts: &[$bind_group_layout],
            push_constant_ranges: &[],
        });
        let shader = $device.create_shader_module($wgpu::ShaderModuleDescriptor {
            label: Some(shader_label),
            source: $wgpu::ShaderSource::Wgsl(config.source.into()),
        });
        $device.create_render_pipeline(&$wgpu::RenderPipelineDescriptor {
            label: Some(pipeline_label),
            layout: Some(&layout),
            vertex: $wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: $wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: $wgpu::PrimitiveState {
                topology: $wgpu::PrimitiveTopology::TriangleList,
                ..$wgpu::PrimitiveState::default()
            },
            depth_stencil: None,
            multisample: $wgpu::MultisampleState::default(),
            fragment: Some($wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: $wgpu::PipelineCompilationOptions::default(),
                targets: &[Some($wgpu::ColorTargetState {
                    format: $format,
                    blend,
                    write_mask: $wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        })
    }};
}

pub(crate) use wgsl_render_pipeline;

#[cfg(any(feature = "iced", feature = "masonry"))]
macro_rules! fullscreen_triangle_pass {
    ($wgpu:ident, $encoder:expr, $view:expr, $pipeline:expr, $bind_group:expr, $label:expr) => {{
        let mut pass = $encoder.begin_render_pass(&$wgpu::RenderPassDescriptor {
            label: Some($label),
            color_attachments: &[Some($wgpu::RenderPassColorAttachment {
                view: $view,
                resolve_target: None,
                depth_slice: None,
                ops: $wgpu::Operations {
                    load: $wgpu::LoadOp::Clear($wgpu::Color::TRANSPARENT),
                    store: $wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        pass.set_pipeline($pipeline);
        pass.set_bind_group(0, $bind_group, &[]);
        pass.draw(0..3, 0..1);
    }};
}

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) use fullscreen_triangle_pass;

#[cfg(any(feature = "iced", feature = "masonry"))]
macro_rules! rgba8_texture {
    ($wgpu:ident, $device:expr, $size:expr, $usage:expr, $label:expr) => {
        $device.create_texture(&$wgpu::TextureDescriptor {
            label: Some($label),
            size: $wgpu::Extent3d {
                width: $size[0],
                height: $size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: $wgpu::TextureDimension::D2,
            format: $wgpu::TextureFormat::Rgba8Unorm,
            usage: $usage,
            view_formats: &[],
        })
    };
}

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(crate) use rgba8_texture;

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[cfg(feature = "iced")]
    #[kithara::test]
    fn composite_wgsl_exposes_fullscreen_sample_entry_points() {
        assert!(COMPOSITE_WGSL.contains("fn vs_main"));
        assert!(COMPOSITE_WGSL.contains("fn fs_main"));
        assert!(COMPOSITE_WGSL.contains("textureSample"));
        assert!(COMPOSITE_WGSL.contains("image_sampler"));
    }

    #[kithara::test]
    fn pipeline_config_preserves_labels_and_blend_flag() {
        let config = WgslPipelineConfig {
            alpha_blend: true,
            labels: ["layout", "module", "pipeline"],
            source: "fn vs_main() {}",
        };
        assert!(config.alpha_blend);
        assert_eq!(config.labels[1], "module");
        assert!(config.source.contains("vs_main"));
    }
}
