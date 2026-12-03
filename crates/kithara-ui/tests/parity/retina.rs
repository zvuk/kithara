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
use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Config, Ui},
    builtin,
    capture::Offscreen,
    compile::compile,
    ids::SourceUri,
    module::{ChromeStyle, ControlNode, WaveStyle, parse_module},
    registry::{EndpointCategory, EndpointDesc, ValueKind},
    render::{
        Clock,
        fonts::{SANS, load_once},
        tree,
    },
    source::UiConfig,
    view,
};
use num_traits::cast::AsPrimitive;
use vello::peniko::color::palette::css::BLACK;

use super::{HostBackend, ScrollApp, ScrollFixture, even_full_buckets};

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
    fixture.resolver.insert("layout.ron",
        r#"(schema: "kithara.layout", version: 1, id: "retina",
            root: Module(instance: "deck", source: "module.ron", with: {"deck": "a", "letter": "A"}))"#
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

fn renderer() -> iced::Renderer {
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
    FallbackRenderer::Primary(Renderer::new(
        Engine::new(&adapter, device, queue, format, None, Shell::headless()),
        SANS,
        Pixels(14.0),
    ))
}

#[kithara::test]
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
    let mut retained = Ui::new(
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
    let mut renderer = renderer();
    let mut cache = Cache::default();
    let mut offscreen = Offscreen::new(WIDTH * scale, height * scale).expect("Vello target");
    let mut pixels = Vec::new();
    for frame in 0..8 {
        retained
            .app()
            .position
            .set(0.48 + f64::from(frame) * 0.0001);
        match backend {
            HostBackend::Iced => {
                let element = tree::render(
                    &compiled.root,
                    &compiled,
                    retained.app(),
                    &view::EMPTY,
                    retained.app().skin(),
                    Clock::default(),
                    None,
                );
                let mut ui = UserInterface::build(
                    element,
                    Size::new(WIDTH.as_(), height.as_()),
                    std::mem::take(&mut cache),
                    &mut renderer,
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
                pixels = gpu.screenshot(
                    &Viewport::with_physical_size(
                        Size::new(WIDTH * scale, height * scale),
                        scale.as_(),
                    ),
                    base.background_color,
                );
            }
            HostBackend::Vello => {
                retained.frame(kithara_platform::time::Duration::from_millis(16));
                let scene = retained.render().expect("retained frame");
                retained.complete_frame();
                offscreen
                    .rasterise(&scene, f64::from(scale), BLACK, &mut pixels)
                    .expect("Vello pixels");
            }
        }
        let stride = usize::try_from(WIDTH * scale).unwrap();
        for row_y in [height / 4, height / 2 + 8, height - 24] {
            let y = usize::try_from(row_y * scale).unwrap();
            let row: Vec<_> = (400 * scale..600 * scale)
                .map(|x| {
                    let at = (y * stride + usize::try_from(x).unwrap()) * 4;
                    super::luma(&pixels[at..at + 3])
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
