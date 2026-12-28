use std::cell::Cell;

use futures_lite::future::block_on;
use iced::{
    Pixels, Size, Theme,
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
    Engine, Renderer,
    wgpu::{
        Backends, DeviceDescriptor, Instance, InstanceDescriptor, RequestAdapterOptions,
        TextureFormat,
    },
};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Config, Ui},
    builtin,
    capture::Offscreen,
    compile::{CompiledUi, compile},
    ids::SourceUri,
    module::{ChromeStyle, ControlNode, WaveStyle, parse_module},
    registry::{EndpointCategory, EndpointDesc, ValueKind},
    render::{
        Clock, Ctx, ReadValue, Readback, Reads, Skin, WaveBands, WaveBucket, WaveformView,
        fonts::{SANS, load_once},
        tree,
    },
    shaping::FontPolicy,
    source::UiConfig,
    view,
};
use num_traits::cast::AsPrimitive;
use vello::peniko::color::palette::css::BLACK;

use super::{BUCKET_COUNT, HostBackend, ScrollApp, ScrollFixture, ZOOM, even_full_buckets, luma};

const WIDTH: u32 = 640;

fn fixture(engine: bool) -> ScrollFixture {
    let mut fixture = ScrollFixture::new();
    let mut deck = parse_module(
        include_str!("../../../kithara-app/assets/ui/modules/app-deck.kmodule.ron"),
        &SourceUri("app-deck.kmodule.ron".to_owned()),
    )
    .expect("shipped deck parses");
    assert!(
        deck.drop.is_some(),
        "app-deck owns input through its drop host"
    );
    let ControlNode::Column { mut children, .. } = deck.root else {
        panic!("app-deck root is a column");
    };
    let wave = children.remove(0);
    assert!(matches!(
        wave,
        ControlNode::Wave {
            style: WaveStyle::Hero,
            ..
        }
    ));
    // Keep the shipped hero and hosting metadata; isolate it from transport controls.
    deck.root = ron::from_str(&format!(
        "Row(pad: Some(12.0), children: [{}])",
        ron::to_string(&wave).expect("hero serializes")
    ))
    .expect("offset hero parses");
    if !engine {
        deck.drop = None;
        deck.chrome = ChromeStyle::Plain;
    }
    fixture.resolver.insert(
        "module.ron",
        &ron::to_string(&deck).expect("deck serializes"),
    );
    fixture.resolver.insert(
        "layout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "retina",
            root: Module(instance: "deck", source: "module.ron", with: {"deck": "a"}))"#,
    );
    for (category, id, kind) in [
        (
            EndpointCategory::Telemetry,
            "deck.playback.waveform",
            ValueKind::Waveform,
        ),
        (EndpointCategory::Model, "deck.view.zoom", ValueKind::Scalar),
        (
            EndpointCategory::Command,
            "deck.transport.seek_normalized",
            ValueKind::Scalar,
        ),
        (
            EndpointCategory::Command,
            "deck.queue.load",
            ValueKind::Record,
        ),
    ] {
        fixture
            .endpoints
            .insert(category, id, EndpointDesc::new(kind).with_scope("deck"));
    }
    fixture
}

fn renderer() -> (iced::Renderer, Readback) {
    load_once().expect("fonts load");
    let instance = Instance::new(&InstanceDescriptor {
        backends: Backends::PRIMARY,
        ..InstanceDescriptor::default()
    });
    let adapter =
        block_on(instance.request_adapter(&RequestAdapterOptions::default())).expect("GPU adapter");
    let (device, queue) =
        block_on(adapter.request_device(&DeviceDescriptor::default())).expect("GPU device");
    let format = if GAMMA_CORRECTION {
        TextureFormat::Rgba8UnormSrgb
    } else {
        TextureFormat::Rgba8Unorm
    };
    let readback = Readback::new(&device, &queue, format);
    (
        FallbackRenderer::Primary(Renderer::new(
            Engine::new(&adapter, device, queue, format, None, Shell::headless()),
            SANS,
            Pixels(14.0),
        )),
        readback,
    )
}

enum RetinaTarget<'a> {
    Iced {
        app: Box<ScrollApp>,
        compiled: Box<CompiledUi>,
        readback: Readback,
        renderer: Box<iced::Renderer>,
        cache: Cache,
    },
    Vello {
        retained: Box<Ui<'a, ScrollApp>>,
        offscreen: Box<Offscreen>,
    },
}

impl<'a> RetinaTarget<'a> {
    fn new(
        backend: HostBackend,
        fixture: &'a ScrollFixture,
        app: ScrollApp,
        scale: u32,
        height: u32,
    ) -> Self {
        match backend {
            HostBackend::Iced => {
                let compiled = compile(
                    "layout.ron",
                    &fixture.resolver,
                    &fixture.endpoints,
                    app.skin().document(),
                    builtin::text_doc(),
                    &UiConfig::default(),
                    &view::EMPTY,
                )
                .expect("hero compiles");
                let (renderer, readback) = renderer();
                Self::Iced {
                    app: Box::new(app),
                    compiled: Box::new(compiled),
                    readback,
                    renderer: Box::new(renderer),
                    cache: Cache::default(),
                }
            }
            HostBackend::Vello => {
                let retained = Ui::new(
                    app,
                    Config::builder()
                        .endpoints(&fixture.endpoints)
                        .resolver(&fixture.resolver)
                        .text(builtin::text_doc())
                        .build(),
                    (WIDTH * scale, height * scale),
                    f64::from(scale),
                )
                .expect("retained UI mounts");
                let offscreen =
                    Offscreen::new(WIDTH * scale, height * scale).expect("Vello target");
                Self::Vello {
                    retained: Box::new(retained),
                    offscreen: Box::new(offscreen),
                }
            }
        }
    }

    fn render_frame(
        &mut self,
        frame: u32,
        position: f64,
        scale: u32,
        height: u32,
        pixels: &mut Vec<u8>,
    ) {
        match self {
            Self::Iced {
                app,
                compiled,
                readback,
                renderer,
                cache,
            } => {
                app.position.set(position);
                let element = tree::render(
                    &compiled.root,
                    Ctx::new(
                        compiled,
                        app.as_ref(),
                        &view::EMPTY,
                        app.skin().document(),
                        Clock::default(),
                    )
                    .with_viewport(Some(kithara_ui::geom::Rect {
                        x: 0.0,
                        y: 0.0,
                        w: WIDTH.as_(),
                        h: height.as_(),
                    })),
                    app.skin(),
                );
                let mut ui = UserInterface::build(
                    element,
                    Size::new(WIDTH.as_(), height.as_()),
                    std::mem::take(cache),
                    renderer.as_mut(),
                );
                let events = if frame == 2 || frame == 6 {
                    vec![iced::Event::Window(iced::window::Event::Rescaled(
                        scale.as_(),
                    ))]
                } else if frame == 5 {
                    vec![iced::Event::Window(iced::window::Event::Rescaled(1.0))]
                } else {
                    Vec::new()
                };
                drop(ui.update(
                    &events,
                    Cursor::Unavailable,
                    renderer.as_mut(),
                    &mut clipboard::Null,
                    &mut Vec::new(),
                ));
                let base = Theme::Dark.base();
                ui.draw(
                    renderer.as_mut(),
                    &Theme::Dark,
                    &Style {
                        text_color: base.text_color,
                    },
                    Cursor::Unavailable,
                );
                *cache = ui.into_cache();
                let FallbackRenderer::Primary(gpu) = renderer.as_mut() else {
                    panic!("real wgpu required");
                };
                *pixels = readback
                    .screenshot(
                        gpu,
                        &Viewport::with_physical_size(
                            Size::new(WIDTH * scale, height * scale),
                            scale.as_(),
                        ),
                        base.background_color,
                    )
                    .expect("iced retina readback");
            }
            Self::Vello {
                retained,
                offscreen,
            } => {
                retained.app().position.set(position);
                retained.frame(Duration::from_millis(16));
                let scene = retained.render().expect("retained frame");
                retained.complete_frame();
                offscreen
                    .rasterise(&scene, f64::from(scale), BLACK, pixels)
                    .expect("Vello pixels");
            }
        }
    }
}

#[kithara::test(timeout(Long))]
#[case::iced_engine_2x(HostBackend::Iced, true, 2, 320)]
#[case::iced_engine_3x(HostBackend::Iced, true, 3, 320)]
#[case::iced_engine_tall_3x(HostBackend::Iced, true, 3, 1100)]
#[case::iced_leaf_2x(HostBackend::Iced, false, 2, 320)]
#[case::iced_leaf_3x(HostBackend::Iced, false, 3, 320)]
#[case::vello_engine_2x(HostBackend::Vello, true, 2, 320)]
#[case::vello_engine_3x(HostBackend::Vello, true, 3, 320)]
#[case::vello_engine_tall_3x(HostBackend::Vello, true, 3, 1100)]
#[case::vello_leaf_2x(HostBackend::Vello, false, 2, 320)]
#[case::vello_leaf_3x(HostBackend::Vello, false, 3, 320)]
fn retina_scrolling_keeps_bars_on_every_frame(
    #[case] backend: HostBackend,
    #[case] engine: bool,
    #[case] scale: u32,
    #[case] height: u32,
) {
    let fixture = fixture(engine);
    let app = ScrollApp::new(
        even_full_buckets(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
    );
    assert_eq!(app.skin().wave.bar_width, 3.0);
    assert_eq!(app.skin().wave.bar_gap, 1.0);
    assert!(height - 24 >= 253);
    let mut target = RetinaTarget::new(backend, &fixture, app, scale, height);
    let mut pixels = Vec::new();
    for frame in 0..8 {
        let position = 0.48 + f64::from(frame) * 0.0001;
        target.render_frame(frame, position, scale, height, &mut pixels);
        let stride = usize::try_from(WIDTH * scale).unwrap();
        for row_y in [height / 4, height / 2 + 8, height - 24] {
            let y = usize::try_from(row_y * scale).unwrap();
            let row: Vec<_> = (400 * scale..600 * scale)
                .map(|x| {
                    let at = (y * stride + usize::try_from(x).unwrap()) * 4;
                    luma(&pixels[at..at + 3])
                })
                .collect();
            let low = row.iter().copied().fold(f64::INFINITY, f64::min);
            let high = row.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            assert!(
                high - low > 30.0,
                "{backend:?} engine={engine} @{scale}x frame={frame} row={row_y}: bars disappeared ({low}..{high})"
            );
        }
    }
}

struct DualDeckReads {
    skin: Skin,
    deck_a: Vec<WaveBucket>,
    deck_b: Vec<WaveBucket>,
    position: Cell<f64>,
}

impl DualDeckReads {
    fn new(deck_a: Vec<WaveBucket>, deck_b: Vec<WaveBucket>) -> Self {
        let origin = SourceUri("dual-deck-test.kskin.ron".to_owned());
        let skin = Skin::resolve_with_font_policy(
            builtin::skin_doc().clone(),
            builtin::text_doc(),
            &origin,
            &builtin::resolver(),
            FontPolicy::Embedded,
        )
        .expect("skin resolves");
        Self {
            skin,
            deck_a,
            deck_b,
            position: Cell::new(0.48),
        }
    }
}

impl Reads for DualDeckReads {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let (id, scope) = endpoint
            .split_once('@')
            .map_or((endpoint, ""), |(id, scope)| (id, scope));
        match id {
            "deck.playback.waveform" => Some(ReadValue::Waveform(WaveformView {
                bands: WaveBands::Three,
                buckets: if scope == "deck=b" {
                    &self.deck_b
                } else {
                    &self.deck_a
                },
                revision: 1,
                beats: &[],
                downbeats: &[],
                unready: &[],
                bpm: Some(120.0),
                r#loop: None,
                cues: &[],
            })),
            "deck.playback.position_normalized" => Some(ReadValue::Scalar(self.position.get())),
            "deck.view.zoom" => Some(ReadValue::Scalar(f64::from(ZOOM))),
            "deck.track.title" => Some(ReadValue::Text("Switch Fixture")),
            "deck.track.source_kind" => Some(ReadValue::Text("file")),
            _ => None,
        }
    }
}

fn row_contrast(pixels: &[u8], stride: usize, scale: u32, row_y: u32) -> f64 {
    let y = usize::try_from(row_y * scale).expect("row index");
    let row: Vec<_> = (400 * scale..600 * scale)
        .map(|x| {
            let at = (y * stride + usize::try_from(x).expect("column index")) * 4;
            luma(&pixels[at..at + 3])
        })
        .collect();
    let low = row.iter().copied().fold(f64::INFINITY, f64::min);
    let high = row.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    high - low
}

#[kithara::test(timeout(Long))]
#[case::iced_engine_2x(true)]
#[case::iced_leaf_2x(false)]
fn retina_source_switch_with_equal_revision_renders_new_waveform(#[case] engine: bool) {
    let mut fix = fixture(engine);
    fix.resolver.insert(
        "layout_a.ron",
        r#"(schema: "kithara.layout", version: 1, id: "retina-a",
            root: Module(instance: "deck", source: "module.ron", with: {"deck": "a"}))"#,
    );
    fix.resolver.insert(
        "layout_b.ron",
        r#"(schema: "kithara.layout", version: 1, id: "retina-b",
            root: Module(instance: "deck", source: "module.ron", with: {"deck": "b"}))"#,
    );
    let deck_a = vec![
        WaveBucket {
            left: [255, 166, 166, 89],
            right: [0; 4],
        };
        BUCKET_COUNT
    ];
    let deck_b = vec![
        WaveBucket {
            left: [0; 4],
            right: [255, 166, 166, 89],
        };
        BUCKET_COUNT
    ];
    let app = DualDeckReads::new(deck_a, deck_b);
    let compiled_a = compile(
        "layout_a.ron",
        &fix.resolver,
        &fix.endpoints,
        app.skin.document(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
    .expect("layout_a compiles");
    let compiled_b = compile(
        "layout_b.ron",
        &fix.resolver,
        &fix.endpoints,
        app.skin.document(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
    .expect("layout_b compiles");

    let scale = 2_u32;
    let height = 320_u32;
    let (mut renderer, readback) = renderer();
    let mut cache = Cache::default();
    let stride = usize::try_from(WIDTH * scale).unwrap();
    let mut render = |compiled: &CompiledUi, rescale: bool| {
        let element = tree::render(
            &compiled.root,
            Ctx::new(
                compiled,
                &app,
                &view::EMPTY,
                app.skin.document(),
                Clock::default(),
            )
            .with_viewport(Some(kithara_ui::geom::Rect {
                x: 0.0,
                y: 0.0,
                w: WIDTH.as_(),
                h: height.as_(),
            })),
            &app.skin,
        );
        let mut ui = UserInterface::build(
            element,
            Size::new(WIDTH.as_(), height.as_()),
            std::mem::take(&mut cache),
            &mut renderer,
        );
        let events = if rescale {
            vec![iced::Event::Window(iced::window::Event::Rescaled(
                scale.as_(),
            ))]
        } else {
            Vec::new()
        };
        drop(ui.update(
            &events,
            Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut Vec::new(),
        ));
        let base = Theme::Dark.base();
        ui.draw(
            &mut renderer,
            &Theme::Dark,
            &Style {
                text_color: base.text_color,
            },
            Cursor::Unavailable,
        );
        cache = ui.into_cache();
        let FallbackRenderer::Primary(gpu) = &mut renderer else {
            panic!("real wgpu required");
        };
        readback
            .screenshot(
                gpu,
                &Viewport::with_physical_size(
                    Size::new(WIDTH * scale, height * scale),
                    scale.as_(),
                ),
                base.background_color,
            )
            .expect("iced retina readback")
    };

    let frame0 = render(&compiled_a, true);
    assert!(
        row_contrast(&frame0, stride, scale, 100) > 30.0,
        "deck A upper half must show bars"
    );
    assert!(
        row_contrast(&frame0, stride, scale, 220) < 1.0,
        "deck A lower half must be blank"
    );

    let frame1 = render(&compiled_b, false);
    assert!(
        row_contrast(&frame1, stride, scale, 100) < 1.0,
        "deck B upper half must be blank after source switch (engine={engine})"
    );
    assert!(
        row_contrast(&frame1, stride, scale, 220) > 30.0,
        "deck B lower half must show bars after source switch (engine={engine})"
    );

    app.position.set(0.4801);
    let frame2 = render(&compiled_b, false);
    assert!(row_contrast(&frame2, stride, scale, 100) < 1.0);
    assert!(row_contrast(&frame2, stride, scale, 220) > 30.0);
}

#[kithara::test(timeout(Long))]
#[case::vello_2x(HostBackend::Vello)]
#[case::iced_2x(HostBackend::Iced)]
fn fractional_object_translation_has_no_tile_seam(#[case] backend: HostBackend) {
    let mut fix = fixture(true);
    let mut deck = parse_module(
        include_str!("../../../kithara-app/assets/ui/modules/app-deck.kmodule.ron"),
        &SourceUri("app-deck.kmodule.ron".to_owned()),
    )
    .expect("shipped deck parses");
    let ControlNode::Column { mut children, .. } = deck.root else {
        panic!("app-deck root is a column");
    };
    let wave = children.remove(0);
    deck.root = ron::from_str(&format!(
        r#"Row(pad: Some(0.0), children: [Object(id: "shift", transform: (position: (0.0, 0.25)), child: {})])"#,
        ron::to_string(&wave).expect("hero serializes")
    ))
    .expect("shifted hero parses");
    fix.resolver.insert(
        "module.ron",
        &ron::to_string(&deck).expect("deck serializes"),
    );

    let scale = 2_u32;
    let height = 520_u32;
    let buckets = vec![
        WaveBucket {
            left: [255, 0, 0, 0],
            right: [255, 0, 0, 0],
        };
        BUCKET_COUNT
    ];
    let app = ScrollApp::new(buckets, Vec::new(), Vec::new(), Vec::new(), None);
    let compiled = compile(
        "layout.ron",
        &fix.resolver,
        &fix.endpoints,
        app.skin().document(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
    .expect("shifted hero compiles");
    let mut retained = Ui::new(
        app,
        Config::builder()
            .endpoints(&fix.endpoints)
            .resolver(&fix.resolver)
            .text(builtin::text_doc())
            .build(),
        (WIDTH * scale, height * scale),
        f64::from(scale),
    )
    .expect("retained UI mounts");
    let pixels = match backend {
        HostBackend::Iced => {
            let (mut renderer, readback) = renderer();
            let mut cache = Cache::default();
            let element = tree::render(
                &compiled.root,
                Ctx::new(
                    &compiled,
                    retained.app(),
                    &view::EMPTY,
                    retained.app().skin().document(),
                    Clock::default(),
                )
                .with_viewport(Some(kithara_ui::geom::Rect {
                    x: 0.0,
                    y: 0.0,
                    w: WIDTH.as_(),
                    h: height.as_(),
                })),
                retained.app().skin(),
            );
            let mut ui = UserInterface::build(
                element,
                Size::new(WIDTH.as_(), height.as_()),
                cache,
                &mut renderer,
            );
            let events = [iced::Event::Window(iced::window::Event::Rescaled(
                scale.as_(),
            ))];
            drop(ui.update(
                &events,
                Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            ));
            let base = Theme::Dark.base();
            ui.draw(
                &mut renderer,
                &Theme::Dark,
                &Style {
                    text_color: base.text_color,
                },
                Cursor::Unavailable,
            );
            cache = ui.into_cache();
            let _ = cache;
            let FallbackRenderer::Primary(gpu) = &mut renderer else {
                panic!("real wgpu required");
            };
            readback
                .screenshot(
                    gpu,
                    &Viewport::with_physical_size(
                        Size::new(WIDTH * scale, height * scale),
                        scale.as_(),
                    ),
                    base.background_color,
                )
                .expect("iced retina readback")
        }
        HostBackend::Vello => {
            let mut offscreen =
                Offscreen::new(WIDTH * scale, height * scale).expect("Vello target");
            let mut out = Vec::new();
            retained.frame(Duration::from_millis(16));
            let scene = retained.render().expect("retained frame");
            retained.complete_frame();
            offscreen
                .rasterise(&scene, f64::from(scale), BLACK, &mut out)
                .expect("Vello pixels");
            out
        }
    };

    let stride = usize::try_from(WIDTH * scale).unwrap();
    let sample_y = 200_usize;
    let bar_x = (400 * usize::try_from(scale).unwrap()..600 * usize::try_from(scale).unwrap())
        .max_by(|&a, &b| {
            let la = luma(&pixels[(sample_y * stride + a) * 4..(sample_y * stride + a) * 4 + 3]);
            let lb = luma(&pixels[(sample_y * stride + b) * 4..(sample_y * stride + b) * 4 + 3]);
            la.total_cmp(&lb)
        })
        .expect("bar column exists");
    let baseline =
        luma(&pixels[(sample_y * stride + bar_x) * 4..(sample_y * stride + bar_x) * 4 + 3]);
    assert!(
        baseline > 30.0,
        "column {bar_x} must be inside a bright bar"
    );

    for y in (140_usize..514_usize).chain(527_usize..1020_usize) {
        let at = (y * stride + bar_x) * 4;
        let lum = luma(&pixels[at..at + 3]);
        assert!(
            (lum - baseline).abs() <= 2.0,
            "{backend:?} seam at row y={y} col={bar_x}: luma={lum:.2} vs baseline={baseline:.2}",
        );
    }
}
