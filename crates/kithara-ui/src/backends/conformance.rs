use vello::{
    Scene,
    peniko::Color as VelloColor,
    wgpu::{Device, Queue},
};

use super::{PassSize, SceneRgbaSpec, area_renderer, render_scene_rgba, request_device};

pub(crate) struct Rasteriser {
    device: Device,
    queue: Queue,
    renderer: vello::Renderer,
}

impl Rasteriser {
    pub(crate) fn new() -> Result<Self, String> {
        let (device, queue) = request_device()?;
        let renderer = area_renderer(&device)?;
        Ok(Self {
            device,
            queue,
            renderer,
        })
    }

    pub(crate) fn rasterise_at(
        &mut self,
        scene: &Scene,
        size: (u32, u32),
        base: VelloColor,
    ) -> Result<Vec<u8>, String> {
        let size = PassSize::new(size.0, size.1)
            .ok_or_else(|| format!("offscreen target rejected empty size {}x{}", size.0, size.1))?;
        render_scene_rgba(
            &mut self.renderer,
            &self.device,
            &self.queue,
            &SceneRgbaSpec { base, scene, size },
        )
    }
}

#[cfg(feature = "iced")]
mod iced_parity {
    use std::sync::{LazyLock, Mutex};

    use futures_lite::future::block_on;
    use iced::{
        Color, Pixels, Size, Vector,
        advanced::{
            Renderer as _,
            graphics::{Shell, Viewport, color::GAMMA_CORRECTION, geometry::Renderer as _},
        },
        widget::canvas::Frame,
    };
    use iced_renderer::fallback::Renderer as FallbackRenderer;
    use iced_wgpu::{Engine, Renderer as WgpuRenderer, wgpu as wgpu_iced};
    use kithara_test_utils::kithara;
    use num_traits::cast::cast;
    use vello::{Scene, kurbo::Affine, peniko::color::palette::css::BLACK};

    use super::{
        super::{VelloBackend, replay_ordered},
        Rasteriser,
    };
    use crate::{
        backends::finish,
        builtin,
        draw::{
            DrawList, DrawListBuilder, FillRule, LineCap, LineJoin, Paint, Path, Pen, Pt, Rect,
            Rgba, Stop, Stops, Verb, replay,
        },
        iced::{
            fonts::{SANS, load_once},
            screenshot::Readback,
        },
    };

    /// The one fixture both backends are asked to paint.
    mod consts {
        use super::{Pt, Rect, Rgba};

        /// A box whose four right angles the join shapes.
        pub(super) const CORNER: Rect = Rect {
            h: 40.0,
            w: 40.0,
            x: 24.0,
            y: 24.0,
        };

        pub(super) const HOLE: Rect = Rect {
            h: 16.0,
            w: 16.0,
            x: 24.0,
            y: 24.0,
        };

        /// What the clip contains: white, so every channel is high.
        pub(super) const INK: Rgba = Rgba {
            a: 1.0,
            b: 1.0,
            g: 1.0,
            r: 1.0,
        };

        pub(super) const INSIDE: Rect = Rect {
            h: 20.0,
            w: 20.0,
            x: 22.0,
            y: 22.0,
        };

        /// How wide the pen is when a test asks about its ends and corners. Wide
        /// enough that what a cap or a join adds is several pixels across.
        pub(super) const NIB: f32 = 12.0;

        /// Where the control sits on it. A widget almost never starts at the
        /// window's origin, and the defect this module exists for only appears when
        /// it does not.
        pub(super) const ORIGIN: (f32, f32) = (24.0, 24.0);

        /// The outer square of a ring, and the square that must be a hole in it.
        pub(super) const OUTER: Rect = Rect {
            h: 48.0,
            w: 48.0,
            x: 8.0,
            y: 8.0,
        };

        /// The clip, and a rectangle wholly inside it.
        pub(super) const REGION: Rect = Rect {
            h: 40.0,
            w: 40.0,
            x: 12.0,
            y: 12.0,
        };

        /// A line whose free ends the cap shapes.
        pub(super) const RULE: (Pt, Pt) = (Pt { x: 20.0, y: 8.0 }, Pt { x: 40.0, y: 8.0 });

        /// The surface they paint into. Narrow enough that every width the two
        /// rasterisers and the sampler ask for converts exactly.
        pub(super) const SURFACE: (u16, u16) = (96, 96);

        /// What is drawn under it, outside any clip: red, so a single channel tells
        /// which of the two won.
        pub(super) const UNDER: Rgba = Rgba {
            a: 1.0,
            b: 0.0,
            g: 0.0,
            r: 1.0,
        };
    }

    /// A control that fills its box and then draws inside a clip. Every real
    /// control uses this order, so backends must preserve it.
    fn clipped() -> DrawList {
        let mut list = DrawListBuilder::default();
        list.fill_rect(consts::REGION, consts::UNDER);
        let mut inner = DrawListBuilder::default();
        inner.fill_rect(consts::INSIDE, consts::INK);
        list.clip(consts::REGION, inner.finish());
        list.finish()
    }

    fn square(rect: Rect) -> [Verb; 5] {
        [
            Verb::MoveTo(Pt {
                x: rect.x,
                y: rect.y,
            }),
            Verb::LineTo(Pt {
                x: rect.x + rect.w,
                y: rect.y,
            }),
            Verb::LineTo(Pt {
                x: rect.x + rect.w,
                y: rect.y + rect.h,
            }),
            Verb::LineTo(Pt {
                x: rect.x,
                y: rect.y + rect.h,
            }),
            Verb::Close,
        ]
    }

    /// A square with a square hole, both wound the same way. Only the even-odd rule
    /// makes the middle a hole; under the default it is more ink. An
    /// authored icon is exactly this shape, which is why the rule travels with the
    /// outline rather than being assumed by a backend.
    fn ring() -> DrawList {
        let mut verbs = Vec::from(square(consts::OUTER));
        verbs.extend(square(consts::HOLE));
        let mut list = DrawListBuilder::default();
        list.fill_path(Path::new(FillRule::EvenOdd, verbs), consts::INK);
        list.finish()
    }

    /// Dark at one end of the ramp and light at the other.
    fn stops() -> Stops {
        Stops::new(&[
            Stop {
                color: consts::UNDER,
                offset: 0.0,
            },
            Stop {
                color: consts::INK,
                offset: 1.0,
            },
        ])
        .unwrap_or_else(|error| panic!("a two-stop ramp is valid: {error}"))
    }

    /// One shape filled with a ramp that runs left to right, black to white. A
    /// backend that drops the ramp paints one flat colour, and both ends read the
    /// same.
    fn ramped() -> DrawList {
        let mut list = DrawListBuilder::default();
        list.fill_rect(
            consts::OUTER,
            Paint::Linear {
                from: Pt {
                    x: consts::OUTER.x,
                    y: consts::OUTER.y,
                },
                stops: stops(),
                to: Pt {
                    x: consts::OUTER.x + consts::OUTER.w,
                    y: consts::OUTER.y,
                },
            },
        );
        list.finish()
    }

    /// A plain rectangle and, over it, one filled with a ramp out from its centre.
    ///
    /// The plain rectangle makes refusal visible. A backend that only skips
    /// unsupported commands still paints it, while rejecting the list paints
    /// neither.
    fn radial() -> DrawList {
        let mut list = DrawListBuilder::default();
        list.fill_rect(consts::REGION, consts::UNDER);
        list.fill_rect(
            consts::OUTER,
            Paint::Radial {
                center: Pt {
                    x: consts::OUTER.x + consts::OUTER.w / 2.0,
                    y: consts::OUTER.y + consts::OUTER.h / 2.0,
                },
                radius: consts::OUTER.w / 2.0,
                stops: stops(),
            },
        );
        list.finish()
    }

    /// Dark at the ramp's start and light at its end, in the same shape.
    fn ramp_runs_across(rgba: &[u8]) -> bool {
        let middle = consts::OUTER.y + consts::OUTER.h / 2.0;
        let near = sample(rgba, consts::OUTER.x + 2.0, middle);
        let far = sample(rgba, consts::OUTER.x + consts::OUTER.w - 2.0, middle);
        near < 64 && far > 192
    }

    /// A pen that keeps a stroke inside its geometry: ends cut flush, corners
    /// flattened.
    fn flush() -> Pen {
        Pen::new(consts::NIB).with_join(LineJoin::Bevel)
    }

    /// A pen that reaches past it: ends rounded off, corners carried to a point.
    fn reaching() -> Pen {
        Pen::new(consts::NIB).with_cap(LineCap::Round)
    }

    /// A line and a box, both stroked with the same pen. Nothing else separates one
    /// pen from another here: same geometry, same width, same colour.
    fn shaped(pen: Pen) -> DrawList {
        let mut list = DrawListBuilder::default();
        list.stroke_line(consts::RULE.0, consts::RULE.1, consts::INK, pen);
        list.stroke_rounded_rect(consts::CORNER, 0.0, consts::INK, pen);
        list.finish()
    }

    /// Ink past the line's last point - where only a round cap reaches.
    fn marks_past_its_end(rgba: &[u8]) -> bool {
        let reach = consts::NIB / 3.0;
        sample(rgba, consts::RULE.1.x + reach, consts::RULE.1.y) > 128
    }

    /// Ink out at the box's outer corner - where only a mitred join reaches.
    fn marks_past_its_corner(rgba: &[u8]) -> bool {
        let reach = consts::NIB / 3.0;
        sample(rgba, consts::CORNER.x - reach, consts::CORNER.y - reach) > 128
    }

    /// Dark at the centre and light out at the rim, in the same shape.
    fn ramp_runs_outward(rgba: &[u8]) -> bool {
        let center = consts::OUTER.x + consts::OUTER.w / 2.0;
        let middle = consts::OUTER.y + consts::OUTER.h / 2.0;
        sample(rgba, center, middle) < 64
            && sample(rgba, center + consts::OUTER.w / 2.0 - 1.0, middle) > 192
    }

    /// Nothing at all reached the pixels.
    fn surface_is_untouched(rgba: &[u8]) -> bool {
        rgba.as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| *pixel == [0, 0, 0, 255])
    }

    /// The green channel where the surface was asked about, or zero off-surface.
    fn sample(rgba: &[u8], x: f32, y: f32) -> u8 {
        let x = pixel_index(consts::ORIGIN.0 + x);
        let y = pixel_index(consts::ORIGIN.1 + y);
        rgba.get((y * usize::from(consts::SURFACE.0) + x) * 4 + 1)
            .copied()
            .unwrap_or_default()
    }

    /// The pixel a fixture coordinate lands in. All sampled coordinates derive
    /// from constants above. A failed conversion means the fixture is wrong,
    /// not off-surface.
    fn pixel_index(coordinate: f32) -> usize {
        cast(coordinate)
            .unwrap_or_else(|| panic!("the fixture must sample the surface, not at {coordinate}"))
    }

    /// Ink on the ring itself, and nothing in the hole.
    fn ring_has_a_hole(rgba: &[u8]) -> bool {
        let middle = consts::HOLE.y + consts::HOLE.h / 2.0;
        sample(rgba, consts::OUTER.x + 4.0, middle) > 128
            && sample(rgba, consts::HOLE.x + consts::HOLE.w / 2.0, middle) < 128
    }

    /// Whether the clip's contents won the centre pixel. The base rectangle is
    /// red and the clipped one white. High green confirms the clipped rectangle
    /// is on top in list order.
    fn clip_is_on_top(rgba: &[u8]) -> bool {
        sample(
            rgba,
            consts::INSIDE.x + consts::INSIDE.w / 2.0,
            consts::INSIDE.y + consts::INSIDE.h / 2.0,
        ) > 128
    }

    fn through_vello(list: &DrawList) -> Vec<u8> {
        let mut control = Scene::new();
        replay(list, &mut VelloBackend::new(&mut control));
        let mut scene = Scene::new();
        scene.append(
            &control,
            Some(Affine::translate((
                f64::from(consts::ORIGIN.0),
                f64::from(consts::ORIGIN.1),
            ))),
        );
        rasterise(&scene).unwrap_or_else(|error| panic!("vello must rasterise: {error}"))
    }

    #[kithara::test(timeout(Long))]
    fn vello_paints_what_a_clip_contains() {
        let rgba = through_vello(&clipped());
        assert!(
            clip_is_on_top(&rgba),
            "the Vello backend painted its own geometry over what the clip contained: rgba={rgba:02x?}"
        );
    }

    #[kithara::test(timeout(Long))]
    fn vello_leaves_the_hole_an_outline_asked_for() {
        let rgba = through_vello(&ring());
        let middle = consts::HOLE.y + consts::HOLE.h / 2.0;
        assert!(
            ring_has_a_hole(&rgba),
            "the Vello backend ignored the outline's fill rule: ring={}, hole={}",
            sample(&rgba, consts::OUTER.x + 4.0, middle),
            sample(&rgba, consts::HOLE.x + consts::HOLE.w / 2.0, middle)
        );
    }

    #[kithara::test(timeout(Long))]
    fn vello_runs_a_ramp_across_the_shape_it_fills() {
        assert!(
            ramp_runs_across(&through_vello(&ramped())),
            "the Vello backend flattened the ramp"
        );
    }

    #[kithara::test(timeout(Long))]
    fn vello_ramps_a_radial_out_from_the_centre_it_was_given() {
        assert!(
            ramp_runs_outward(&through_vello(&radial())),
            "the Vello backend flattened the radial ramp"
        );
    }

    /// iced has no radial gradient, so the honest answer is nothing - including the
    /// plain rectangle underneath, which it could have drawn perfectly well. Half a
    /// picture is a picture the list never described.
    #[kithara::test(timeout(Long))]
    fn iced_refuses_a_list_holding_a_ramp_it_cannot_draw() {
        assert!(
            surface_is_untouched(&through_iced(&radial())),
            "the iced backend painted part of a list it cannot draw whole"
        );
    }

    /// A pen that cuts flush and bevels stops at its geometry; one that rounds its
    /// ends and mitres its corners reaches past it. Cap and join are tested
    /// separately to catch backends that honor one and drop the other.
    #[kithara::test(timeout(Long))]
    fn vello_shapes_a_stroke_the_way_the_pen_asked() {
        let flush = through_vello(&shaped(flush()));
        let reaching = through_vello(&shaped(reaching()));

        assert!(
            !marks_past_its_end(&flush),
            "vello: a flush end reached out"
        );
        assert!(
            !marks_past_its_corner(&flush),
            "vello: a bevelled corner reached out"
        );
        assert!(
            marks_past_its_end(&reaching),
            "vello: a round end stopped short"
        );
        assert!(
            marks_past_its_corner(&reaching),
            "vello: a mitred corner stopped short"
        );
    }

    #[kithara::test(timeout(Long))]
    fn iced_shapes_a_stroke_the_way_the_pen_asked() {
        let flush = through_iced(&shaped(flush()));
        let reaching = through_iced(&shaped(reaching()));

        assert!(!marks_past_its_end(&flush), "iced: a flush end reached out");
        assert!(
            !marks_past_its_corner(&flush),
            "iced: a bevelled corner reached out"
        );
        assert!(
            marks_past_its_end(&reaching),
            "iced: a round end stopped short"
        );
        assert!(
            marks_past_its_corner(&reaching),
            "iced: a mitred corner stopped short"
        );
    }

    #[kithara::test(timeout(Long))]
    fn iced_runs_a_ramp_across_the_shape_it_fills() {
        assert!(
            ramp_runs_across(&through_iced(&ramped())),
            "the iced backend flattened the ramp"
        );
    }

    #[kithara::test(timeout(Long))]
    fn iced_linear_gradient_quarters_preserve_the_authored_fraction() {
        let rgba = through_iced(&ramped());
        let middle = consts::OUTER.y + consts::OUTER.h / 2.0;
        for fraction in [0.25, 0.75] {
            let x = consts::OUTER.x + consts::OUTER.w * fraction;
            let expected: u8 =
                cast(((x + 0.5 - consts::OUTER.x) / consts::OUTER.w * 255.0).round())
                    .expect("the reference fraction is inside RGBA8");
            let actual = sample(&rgba, x, middle);
            assert!(
                actual.abs_diff(expected) <= 1,
                "{actual}, expected {expected}"
            );
        }
    }

    #[kithara::test(timeout(Long))]
    #[case::opaque([0.0, 0.25, 0.75, 1.0], [1.0; 4], [[128,128,0], [0,191,64], [0,64,191], [128,128,255]])]
    #[case::alpha([0.0, 0.25, 0.75, 1.0], [1.0, 0.5, 1.0, 0.25], [[128,64,0], [0,96,64], [0,32,191], [32,32,159]])]
    #[case::coincident([0.0, 0.5, 0.5, 1.0], [1.0; 4], [[191,64,0], [64,191,0], [64,64,255], [191,191,255]])]
    fn iced_linear_gradients_preserve_stop_intervals_and_premultiplied_alpha(
        #[case] offsets: [f32; 4],
        #[case] alpha: [f32; 4],
        #[case] expected: [[u8; 3]; 4],
    ) {
        let colors = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [1.0; 3]];
        let stops: Vec<_> = colors
            .into_iter()
            .enumerate()
            .map(|(i, [r, g, b])| Stop {
                offset: offsets[i],
                color: Rgba {
                    r,
                    g,
                    b,
                    a: alpha[i],
                },
            })
            .collect();
        let mut list = DrawListBuilder::default();
        list.fill_rect(
            consts::OUTER,
            Paint::Linear {
                from: Pt {
                    x: consts::OUTER.x + 0.5,
                    y: consts::OUTER.y,
                },
                to: Pt {
                    x: consts::OUTER.x + consts::OUTER.w + 0.5,
                    y: consts::OUTER.y,
                },
                stops: Stops::new(&stops).unwrap(),
            },
        );
        let rgba = through_iced(&list.finish());
        for (fraction, expected) in [0.125, 0.375, 0.625, 0.875].into_iter().zip(expected) {
            let x = pixel_index(consts::ORIGIN.0 + consts::OUTER.x + consts::OUTER.w * fraction);
            let y = pixel_index(consts::ORIGIN.1 + consts::OUTER.y + consts::OUTER.h / 2.0);
            let at = (y * usize::from(consts::SURFACE.0) + x) * 4;
            for (channel, expected) in expected.into_iter().enumerate() {
                assert!(
                    rgba[at + channel].abs_diff(expected) <= 1,
                    "fraction {fraction}: {:?}, expected channel {channel}={expected}",
                    &rgba[at..at + 4]
                );
            }
        }
    }

    #[kithara::test(timeout(Long))]
    fn iced_leaves_the_hole_an_outline_asked_for() {
        assert!(
            ring_has_a_hole(&through_iced(&ring())),
            "the iced backend ignored the outline's fill rule"
        );
    }

    #[kithara::test(timeout(Long))]
    fn iced_paints_what_a_clip_contains() {
        let rgba = through_iced(&clipped());
        let x = pixel_index(consts::ORIGIN.0 + consts::INSIDE.x + consts::INSIDE.w / 2.0);
        let y = pixel_index(consts::ORIGIN.1 + consts::INSIDE.y + consts::INSIDE.h / 2.0);
        let at = (y * usize::from(consts::SURFACE.0) + x) * 4;
        assert!(
            clip_is_on_top(&rgba),
            "the iced backend painted its own geometry over what the clip contained: centre={:?}, bytes={}",
            rgba.get(at..at + 4),
            rgba.len()
        );
    }

    #[kithara::test]
    fn an_unwritten_readback_is_not_an_untouched_surface() {
        assert!(!surface_is_untouched(&[0; 4]));
        assert!(surface_is_untouched(&[0, 0, 0, 255]));
    }

    #[kithara::test(timeout(Long))]
    fn iced_readback_returns_the_current_complete_frame() {
        let empty = DrawListBuilder::default().finish();
        let blank = through_iced(&empty);
        let painted = through_iced(&ramped());
        let cleared = through_iced(&empty);
        let bytes = usize::from(consts::SURFACE.0) * usize::from(consts::SURFACE.1) * 4;
        for pixels in [&blank, &painted, &cleared] {
            assert_eq!(pixels.len(), bytes);
            assert_eq!(&pixels[..4], &[0, 0, 0, 255]);
            assert!(
                pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| pixel[3] == 255)
            );
        }
        assert!(surface_is_untouched(&blank));
        assert!(ramp_runs_across(&painted));
        assert_eq!(cleared, blank);
    }

    fn headless_iced_engine() -> (Engine, Readback) {
        let instance = wgpu_iced::Instance::new(&wgpu_iced::InstanceDescriptor {
            backends: wgpu_iced::Backends::PRIMARY,
            ..wgpu_iced::InstanceDescriptor::default()
        });
        let adapter =
            block_on(instance.request_adapter(&wgpu_iced::RequestAdapterOptions::default()))
                .expect("iced must give a wgpu adapter");
        tracing::info!(adapter = ?adapter.get_info(), "iced conformance adapter");
        let (device, queue) =
            block_on(adapter.request_device(&wgpu_iced::DeviceDescriptor::default()))
                .expect("iced must give a wgpu device");
        let format = if GAMMA_CORRECTION {
            wgpu_iced::TextureFormat::Rgba8UnormSrgb
        } else {
            wgpu_iced::TextureFormat::Rgba8Unorm
        };
        let readback = Readback::new(&device, &queue, format);
        (
            Engine::new(&adapter, device, queue, format, None, Shell::headless()),
            readback,
        )
    }

    fn through_iced(list: &DrawList) -> Vec<u8> {
        static ENGINE: LazyLock<Mutex<(Engine, Readback)>> =
            LazyLock::new(|| Mutex::new(headless_iced_engine()));

        load_once().expect("load toolkit fonts");
        let skin = builtin::skin();
        let surface = Size::new(f32::from(consts::SURFACE.0), f32::from(consts::SURFACE.1));
        let guard = ENGINE.lock().expect("conformance iced engine lock");
        let (engine, readback) = &*guard;
        let mut renderer: iced::Renderer =
            FallbackRenderer::Primary(WgpuRenderer::new(engine.clone(), SANS, Pixels(14.0)));
        let mut frame = Frame::new(&renderer, surface);
        replay_ordered(list, &mut frame, skin.text_resources.as_ref());
        let geometry = finish(frame.into_geometry());
        renderer.with_translation(
            Vector::new(consts::ORIGIN.0, consts::ORIGIN.1),
            |renderer| {
                renderer.draw_geometry(geometry);
            },
        );
        let FallbackRenderer::Primary(wgpu) = &mut renderer else {
            panic!("iced must draw through wgpu in conformance")
        };
        let pixels = readback
            .screenshot(
                wgpu,
                &Viewport::with_physical_size(
                    Size::new(u32::from(consts::SURFACE.0), u32::from(consts::SURFACE.1)),
                    1.0,
                ),
                Color::from_rgb(0.0, 0.0, 0.0),
            )
            .expect("iced conformance readback must complete");
        drop(renderer);
        drop(guard);
        pixels
    }

    /// A wgpu device with no surface, and one scene rasterised through it.
    fn rasterise(scene: &Scene) -> Result<Vec<u8>, String> {
        static RASTERISER: LazyLock<Result<Mutex<Rasteriser>, String>> =
            LazyLock::new(|| Rasteriser::new().map(Mutex::new));

        let mut guard = RASTERISER
            .as_ref()
            .map_err(Clone::clone)?
            .lock()
            .unwrap_or_else(|error| panic!("vello conformance rasteriser lock: {error}"));
        guard.rasterise_at(
            scene,
            (u32::from(consts::SURFACE.0), u32::from(consts::SURFACE.1)),
            BLACK,
        )
    }
}
