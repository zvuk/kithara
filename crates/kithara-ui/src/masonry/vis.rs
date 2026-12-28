use masonry::{
    kurbo::Rect,
    vello::wgpu::{self, LoadOp, StoreOp},
};
use num_traits::ToPrimitive;

use crate::hosts::{
    shader::{
        UniformSlot, UniformSlotLabels, WgslPipelineConfig, fragment_uniform_layout,
        uniform_buffer_slot, wgsl_render_pipeline,
    },
    vis::{SHADER, Uniforms, VisFrame},
};

/// One retained visualiser draw in logical window coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct VisDeclaration {
    frame: VisFrame,
    rect: [f64; 4],
    clip: Option<Rect>,
}

impl VisDeclaration {
    pub(crate) fn clipped(mut self, clip: Rect) -> Option<Self> {
        let [left, top, right, bottom] = self.rect;
        if !clip.is_finite()
            || clip
                .intersect(Rect::new(left, top, right, bottom))
                .is_zero_area()
        {
            return None;
        }
        self.clip = Some(clip);
        Some(self)
    }

    pub(crate) fn logical(frame: VisFrame, rect: [f64; 4]) -> Option<Self> {
        if rect.iter().any(|value| !value.is_finite()) || rect[2] <= rect[0] || rect[3] <= rect[1] {
            return None;
        }
        Some(Self {
            frame,
            rect,
            clip: None,
        })
    }

    fn physical_rect(self, scale: f64, target: [u32; 2]) -> Option<(Uniforms, [f64; 4])> {
        if !scale.is_finite() || scale <= 0.0 || target.contains(&0) {
            return None;
        }
        let [left, top, right, bottom] = self.rect;
        if right <= left || bottom <= top {
            return None;
        }

        let physical = [left * scale, top * scale, right * scale, bottom * scale];
        if physical.iter().any(|value| !value.is_finite()) {
            return None;
        }
        let origin = [physical_f32(physical[0])?, physical_f32(physical[1])?];
        let resolution = [
            physical_f32((right - left) * scale)?,
            physical_f32((bottom - top) * scale)?,
        ];

        let surface = Rect::new(0.0, 0.0, f64::from(target[0]), f64::from(target[1]));
        let limit = self.clip.map_or(surface, |clip| {
            surface.intersect(Rect::new(
                (clip.x0 * scale).ceil(),
                (clip.y0 * scale).ceil(),
                (clip.x1 * scale).floor(),
                (clip.y1 * scale).floor(),
            ))
        });
        let clipped = [
            physical[0].max(limit.x0),
            physical[1].max(limit.y0),
            physical[2].min(limit.x1),
            physical[3].min(limit.y1),
        ];
        if clipped[2] <= clipped[0] || clipped[3] <= clipped[1] {
            return None;
        }
        Some((Uniforms::new(self.frame, origin, resolution), clipped))
    }

    fn prepare(self, scale: f64, target: [u32; 2]) -> Option<PreparedDraw> {
        let (uniforms, clipped) = self.physical_rect(scale, target)?;
        Some(PreparedDraw {
            uniforms,
            scissor: scissor(clipped)?,
        })
    }
}

fn scissor(clipped: [f64; 4]) -> Option<[u32; 4]> {
    let x0 = clipped[0].round().to_u32()?;
    let y0 = clipped[1].round().to_u32()?;
    let x1 = clipped[2].round().to_u32()?;
    let y1 = clipped[3].round().to_u32()?;
    let width = x1.checked_sub(x0)?;
    let height = y1.checked_sub(y0)?;
    (width > 0 && height > 0).then_some([x0, y0, width, height])
}

fn physical_f32(value: f64) -> Option<f32> {
    value
        .to_f32()
        .filter(|converted| converted.is_finite() && (*converted != 0.0 || value == 0.0))
}

struct PreparedDraw {
    uniforms: Uniforms,
    scissor: [u32; 4],
}

/// Thin wgpu 26 pass for retained visualiser declarations.
#[non_exhaustive]
pub struct VisPass {
    bind_group_layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
    draws: Vec<PreparedDraw>,
    slots: Vec<UniformSlot<wgpu::BindGroup, wgpu::Buffer>>,
}

impl VisPass {
    /// Builds the retained pass for the Vello intermediate target format.
    #[must_use]
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let bind_group_layout =
            fragment_uniform_layout!(wgpu, device, "kithara_ui.vis.retained.bind_group_layout");
        let pipeline = wgsl_render_pipeline!(
            wgpu,
            device,
            &bind_group_layout,
            format,
            WgslPipelineConfig {
                alpha_blend: false,
                labels: [
                    "kithara_ui.vis.retained.pipeline_layout",
                    "kithara_ui.vis.retained.shader",
                    "kithara_ui.vis.retained.pipeline",
                ],
                source: SHADER,
            }
        );
        Self {
            bind_group_layout,
            pipeline,
            draws: Vec::new(),
            slots: Vec::new(),
        }
    }

    /// Converts logical declarations at `scale`, clips their scissors to the
    /// physical target size, and draws them after Vello.
    ///
    /// Everything here is CPU work: filtering, preparing, writing uniforms and
    /// recording the pass. The submitted commands are timed by whoever fences
    /// the queue, which is a different measurement and a different scenario.
    pub fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target: &wgpu::TextureView,
        declarations: &[VisDeclaration],
        scale: f64,
        target_size: [u32; 2],
    ) {
        self.draws.clear();
        self.draws.extend(
            declarations
                .iter()
                .filter_map(|declaration| declaration.prepare(scale, target_size)),
        );
        if self.draws.is_empty() {
            return;
        }
        while self.slots.len() < self.draws.len() {
            let (buffer, bind_group) = uniform_buffer_slot!(
                wgpu,
                device,
                &self.bind_group_layout,
                Uniforms::BUFFER_SIZE,
                UniformSlotLabels {
                    bind_group: "kithara_ui.vis.retained.bind_group",
                    buffer: "kithara_ui.vis.retained.uniforms",
                }
            );
            self.slots.push(UniformSlot { bind_group, buffer });
        }
        for (draw, slot) in self.draws.iter().zip(&self.slots) {
            queue.write_buffer(&slot.buffer, 0, &draw.uniforms.bytes());
        }

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("kithara_ui.vis.retained.encoder"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("kithara_ui.vis.retained.pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: LoadOp::Load,
                        store: StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(&self.pipeline);
            for (draw, slot) in self.draws.iter().zip(&self.slots) {
                let [x, y, width, height] = draw.scissor;
                pass.set_scissor_rect(x, y, width, height);
                pass.set_bind_group(0, &slot.bind_group, &[]);
                pass.draw(0..3, 0..1);
            }
        }
        queue.submit([encoder.finish()]);
    }
}

#[cfg(test)]
mod declaration_tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        app::{App, Config, Ui},
        builtin,
        hosts::vis::fixture,
        ids::SourceUri,
        registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
        render::{ReadValue, Reads, Skin, StereoLevels, UiEvent},
        shaping::FontPolicy,
        skin::ScrollStyle,
        source::MemResolver,
    };

    struct Visualiser(Skin);

    impl Reads for Visualiser {
        fn get(&self, key: &str) -> Option<ReadValue<'_>> {
            match key {
                "vis.preset" => Some(ReadValue::Scalar(1.0)),
                "player.output.levels" => Some(ReadValue::Stereo(StereoLevels {
                    l: 0.5,
                    r: 0.5,
                    volume: 1.0,
                })),
                _ => None,
            }
        }
    }

    impl App for Visualiser {
        fn document(&self) -> &str {
            "vis.klayout.ron"
        }

        fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
            with(self)
        }

        fn skin(&self) -> &Skin {
            &self.0
        }

        fn update(&mut self, _: UiEvent) {}
    }

    #[kithara::test]
    #[case::plain(ScrollStyle::Plain, [200, 40, 300, 160])]
    #[case::rack(ScrollStyle::Rack, [228, 40, 272, 160])]
    fn native_scissor_obeys_the_fit_and_the_scroll_clip(
        #[case] style: ScrollStyle,
        #[case] expected: [u32; 4],
    ) {
        let mut registry = MapEndpoints::default();
        registry.insert(
            EndpointCategory::Model,
            "vis.preset",
            EndpointDesc::new(ValueKind::Scalar),
        );
        let mut resolver = MemResolver::default();
        resolver.insert(
            "vis.klayout.ron",
            r#"(schema:"kithara.layout",version:1,id:"page",
            viewport:(design_size:(100.0,100.0),fit:Contain),
            root:Module(instance:"demo",source:"vis.kmodule.ron",size:(w:Fill,h:Fill)))"#,
        );
        resolver.insert("vis.kmodule.ron", r#"(schema:"kithara.module",version:1,id:"scope",chrome:Plain,
            root:Stage(id:"stage",size:(w:Fill,h:Fill),children:[
                Placed(id:"offset",at:(25.0,10.0),child:Scroll(id:"list",size:(w:Fixed(100.0),h:Fixed(40.0)),
                    child:Vis(id:"visual",size:(w:Fill,h:Fixed(100.0)),read:Model(id:"vis.preset"))))
            ]))"#);
        let mut skin = Skin::resolve_with_font_policy(
            builtin::skin_doc().clone(),
            builtin::text_doc(),
            &SourceUri("fixture:vis".into()),
            &builtin::resolver(),
            FontPolicy::Embedded,
        )
        .expect("resolve the embedded skin");
        skin.scroll.style = style;
        skin.scroll.rack.lane = 7.0;
        let mut ui = Ui::new(
            Visualiser(skin),
            Config::builder()
                .endpoints(&registry)
                .resolver(&resolver)
                .text(builtin::text_doc())
                .build(),
            (600, 400),
            2.0,
        )
        .expect("mount the visualiser");
        let frame = ui.render().expect("render the visualiser");
        let [vis] = frame.vis() else {
            panic!("expected one native visualiser");
        };
        let draw = vis
            .prepare(2.0, [600, 400])
            .expect("prepare the visible visualiser");
        assert_eq!(draw.scissor, expected);
        assert_eq!(
            draw.uniforms.bytes(),
            Uniforms::new(vis.frame, [200.0, 40.0], [400.0, 400.0]).bytes()
        );
    }

    fn declaration(rect: [f64; 4]) -> VisDeclaration {
        VisDeclaration {
            clip: None,
            rect,
            frame: fixture::frame(0.75, 1.25, 2),
        }
    }

    #[kithara::test]
    fn fractional_geometry_keeps_exact_uniforms_and_snaps_both_scissor_corners_nearest() {
        let declaration = declaration([1.6, 2.6, 7.4, 8.4]);
        let draw = declaration
            .prepare(1.0, [100, 100])
            .expect("valid fractional geometry must prepare");

        assert_eq!(
            draw.uniforms.bytes(),
            Uniforms::new(declaration.frame, [1.6, 2.6], [5.8, 5.8]).bytes()
        );
        assert_eq!(draw.scissor, [2, 3, 5, 5]);
    }

    #[kithara::test]
    fn a_fractional_clip_coincident_with_the_leaf_stays_inside_its_edges() {
        let vis = declaration([10.25, 20.25, 30.75, 40.75]);
        let outer = Rect::new(10.25, 20.25, 30.75, 40.75);
        let draw = vis
            .clipped(outer)
            .expect("clip intersects the leaf")
            .prepare(1.0, [100, 100])
            .expect("prepare the clipped leaf");
        assert_eq!(draw.scissor, [11, 21, 19, 19]);
        assert_eq!(
            vis.prepare(1.0, [100, 100])
                .expect("prepare the unclipped leaf")
                .scissor,
            [10, 20, 21, 21]
        );
    }

    #[kithara::test]
    fn offscreen_geometry_clips_exactly_before_nearest_corner_snapping() {
        let declaration = declaration([-2.5, 1.6, 7.4, 10.0]);
        let draw = declaration
            .prepare(1.0, [6, 8])
            .expect("a partially visible declaration must prepare");

        assert_eq!(
            draw.uniforms.bytes(),
            Uniforms::new(declaration.frame, [-2.5, 1.6], [9.9, 8.4]).bytes()
        );
        assert_eq!(draw.scissor, [0, 2, 6, 6]);
    }

    #[kithara::test]
    fn invalid_or_empty_declarations_do_not_prepare() {
        for scale in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(
                declaration([0.0, 0.0, 10.0, 10.0])
                    .prepare(scale, [20, 20])
                    .is_none()
            );
        }
        for rect in [
            [0.0, 0.0, 0.0, 10.0],
            [0.0, 0.0, 10.0, 0.0],
            [10.0, 0.0, 0.0, 10.0],
            [0.0, 10.0, 10.0, 0.0],
            [f64::NAN, 0.0, 10.0, 10.0],
            [f64::NEG_INFINITY, 0.0, 10.0, 10.0],
        ] {
            assert!(declaration(rect).prepare(1.0, [20, 20]).is_none());
            assert!(VisDeclaration::logical(declaration(rect).frame, rect).is_none());
        }
        assert!(
            declaration([21.0, 0.0, 30.0, 10.0])
                .prepare(1.0, [20, 20])
                .is_none()
        );
        assert!(
            declaration([0.0, 0.0, f64::from(f32::MAX), 10.0])
                .prepare(2.0, [20, 20])
                .is_none()
        );
        assert!(
            declaration([0.0, 0.0, f64::MIN_POSITIVE, 10.0])
                .prepare(1.0, [20, 20])
                .is_none()
        );
        assert!(
            declaration([0.1, 0.1, 0.4, 0.4])
                .prepare(1.0, [20, 20])
                .is_none()
        );
        assert!(
            declaration([0.0, 0.0, 10.0, 10.0])
                .prepare(1.0, [0, 20])
                .is_none()
        );
    }
}

#[cfg(all(test, feature = "gpu"))]
mod tests {
    use kithara_test_utils::kithara;
    use masonry::vello::wgpu::BufferUses;

    use super::*;
    use crate::hosts::vis::fixture;

    #[kithara::test(timeout(Long))]
    fn retained_pass_changes_only_pixels_inside_the_leaf_scissor() {
        const SIDE: u32 = 64;
        const ROW_BYTES: u32 = SIDE * 4;
        const CLEAR: [u8; 4] = [0, 0, 0, 255];

        let instance = crate::backends::vello_instance();
        let adapter =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
                .expect("this lane runs where a graphics device exists");
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("the adapter must provide a device");
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("kithara_ui.vis.retained.test.target"),
            size: wgpu::Extent3d {
                width: SIDE,
                height: SIDE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut clear = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let _pass = clear.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("kithara_ui.vis.retained.test.clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: LoadOp::Clear(wgpu::Color::BLACK),
                        store: StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
        }
        queue.submit([clear.finish()]);

        let mut pass = VisPass::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        pass.render(
            &device,
            &queue,
            &view,
            &[
                VisDeclaration::logical(fixture::frame(1.0, 0.5, 0), [16.0, 16.0, 48.0, 48.0])
                    .expect("the test rectangle must be valid"),
            ],
            1.0,
            [SIDE, SIDE],
        );

        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("kithara_ui.vis.retained.test.readback"),
            size: u64::from(ROW_BYTES * SIDE),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut copy = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        copy.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(ROW_BYTES),
                    rows_per_image: Some(SIDE),
                },
            },
            wgpu::Extent3d {
                width: SIDE,
                height: SIDE,
                depth_or_array_layers: 1,
            },
        );
        copy.transition_resources(
            std::iter::once(wgpu::BufferTransition {
                buffer: &readback,
                state: BufferUses::MAP_READ,
            }),
            std::iter::empty(),
        );
        queue.submit([copy.finish()]);
        readback.slice(..).map_async(wgpu::MapMode::Read, |result| {
            result.expect("the retained readback must map");
        });
        device
            .poll(wgpu::PollType::Wait)
            .expect("the retained queue must drain");
        let pixels = readback.slice(..).get_mapped_range();
        let pixel = |x: u32, y: u32| {
            let offset = ((y * SIDE + x) * 4) as usize;
            &pixels[offset..offset + 4]
        };

        let mut changed_inside = false;
        for y in 0..SIDE {
            for x in 0..SIDE {
                if (16..48).contains(&x) && (16..48).contains(&y) {
                    changed_inside |= pixel(x, y) != CLEAR;
                } else {
                    assert_eq!(
                        pixel(x, y),
                        CLEAR,
                        "the Vis pass changed a pixel outside its scissor at ({x}, {y})"
                    );
                }
            }
        }
        assert!(changed_inside, "the Vis rectangle was not drawn");
        drop(pixels);
        readback.unmap();
    }
}
