//! What a page draws when its clock is held, and when its clock runs.
//!
//! A window redraws a page whenever anything wakes it, and a still page has to
//! come out the same every time: two different pictures of one moment cannot be
//! told apart from a page that moved, so the cheapest oracle there is — did the
//! picture change — would be measuring the host rather than the page.
//!
//! The two questions are one instrument used both ways round, and neither is
//! worth anything without the other: a page held at one moment must draw the
//! same picture twice, and a page whose document declares motion must draw a
//! different one once its clock has run. Without the second, a host that drew
//! nothing at all would pass the first.
//!
//! Each host is asked at the last artefact this toolkit owns, and the two are
//! not the same artefact. The immediate host is read back as pixels: what it
//! hands wgpu comes out of the texture the same bytes every time, so a pixel
//! that differs is something drawn differently. The retained host is read as the
//! scene it hands Vello, because past that point the bytes stop being ours —
//! measured here, one unchanged scene rasterises to as many as six different
//! pixels from one call to the next, so pixels would report the engine's own
//! noise as the page moving.
//!
//! That choice of artefact decides which host answers which question. Both
//! answer the still one. Only the immediate host answers the moving one, because
//! a scene cannot: the visualiser page moves in a native pass that never enters
//! one. The retained host's answer to that lives in the walk beside this, asked
//! of its loop instead of its picture.
//!
//! Neither uses the software backend the walk settles its own question on: a
//! page of plain controls comes out of that one blank but for its title, so a
//! picture taken there answers nothing about a page.
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;

use crate::{capture::Shot, fixture::consts};

/// What is done to a page between one picture and the next.
#[derive(Clone, Copy, Debug)]
enum Between {
    /// Nothing at all: the still case.
    Held,
    /// The host's own clock, run for a while.
    Ticked,
}

impl Between {
    /// How many frames the moving pages are given between the two pictures. A
    /// page is free to move slowly, and this is long enough that one which
    /// moves at all has moved.
    const TICKS: usize = 30;

    /// How far the clock moves in total.
    fn elapsed(self) -> Duration {
        Duration::from_millis(consts::STRESS_TICK_MS) * whole(self.ticks())
    }

    /// How many of the gallery's frames pass.
    const fn ticks(self) -> usize {
        match self {
            Self::Held => 0,
            Self::Ticked => Self::TICKS,
        }
    }
}

/// What one host drew for one frame.
#[derive(PartialEq)]
enum Picture {
    /// Read back out of the texture, tightly packed RGBA.
    Pixels(Vec<u8>),
    /// The streams of the scene handed to the rasteriser: the path coordinates,
    /// the draw data, and the counts that say how they are grouped.
    #[cfg(feature = "masonry")]
    Scene(Vec<u32>),
}

impl Picture {
    /// How this one differs from another of the same kind, in whatever terms
    /// that kind is read in.
    fn against(&self, other: &Self) -> Option<String> {
        match (self, other) {
            (Self::Pixels(first), Self::Pixels(second)) => pixels_differ(first, second),
            #[cfg(feature = "masonry")]
            (Self::Scene(first), Self::Scene(second)) => (first != second)
                .then(|| format!("{} word(s) against {}", first.len(), second.len())),
            #[cfg(feature = "masonry")]
            _ => panic!("one host answers in one kind of picture"),
        }
    }

    fn save(&self, host: Host, page: Shot, draw: usize) {
        let rgba = match self {
            Self::Pixels(rgba) => rgba,
            #[cfg(feature = "masonry")]
            Self::Scene(_) => return,
        };
        let Some(dir) = std::env::var_os("KITHARA_UI_SCENARIO_CAPTURE") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("create steady capture directory");
        let path = dir.join(format!("steady-{}-{page}-{draw}.png", host.name()));
        let (width, height) = physical();
        kithara_ui::capture::write_png(&path, width, height, std::iter::once(rgba.as_slice()))
            .unwrap_or_else(|error| panic!("save {}: {error}", path.display()));
    }
}

/// How many pixels two readbacks disagree on, and where the first of them is.
fn pixels_differ(first: &[u8], second: &[u8]) -> Option<String> {
    let width = physical().0;
    let differing: Vec<usize> = first
        .as_chunks::<4>()
        .0
        .iter()
        .zip(second.as_chunks::<4>().0)
        .enumerate()
        .filter_map(|(index, (left, right))| (left != right).then_some(index))
        .collect();
    let first_at = whole(*differing.first()?);
    Some(format!(
        "{} pixel(s), first at {}x{}",
        differing.len(),
        first_at % width,
        first_at / width
    ))
}

/// Which host drew the pictures.
#[derive(Clone, Copy, Debug)]
enum Host {
    /// The gallery's own window: every frame rebuilds the element tree from the
    /// compiled document, lays it out and draws it.
    Immediate,
    /// The mounted tree, refreshed and repainted in place.
    #[cfg(feature = "masonry")]
    Retained,
}

impl Host {
    const fn name(self) -> &'static str {
        match self {
            Self::Immediate => "iced",
            #[cfg(feature = "masonry")]
            Self::Retained => "masonry",
        }
    }

    /// One page, drawn `draws` times, with `between` run from one draw to the
    /// next.
    fn pictures(self, page: Shot, draws: usize, between: Between) -> Vec<Picture> {
        match self {
            Self::Immediate => immediate::pictures(page, draws, between),
            #[cfg(feature = "masonry")]
            Self::Retained => retained::pictures(page, draws, between),
        }
    }
}

/// Which hosts this build can ask. The immediate one is always compiled in —
/// the gallery is an iced application — and the retained one only with the
/// feature that brings it.
const fn hosts() -> &'static [Host] {
    &[
        Host::Immediate,
        #[cfg(feature = "masonry")]
        Host::Retained,
    ]
}

/// The pixel geometry every picture here is taken at: the window's own size at
/// one pixel to the point, so a pixel that differs is something drawn
/// differently rather than something sampled differently.
fn physical() -> (u32, u32) {
    (whole_f32(consts::WIDTH), whole_f32(consts::HEIGHT))
}

fn whole(value: usize) -> u32 {
    num_traits::cast::AsPrimitive::as_(value)
}

fn whole_f32(value: f32) -> u32 {
    num_traits::cast::AsPrimitive::as_(value)
}

/// Whether something on this page draws a different picture later, taken from
/// the two that know: the page's own document, and the application that hands
/// it readings. Deliberately not the window's own answer to that question —
/// the window's answer is what drives the census, so reading it here too would
/// leave the two sides of the comparison saying the same thing and a page the
/// window wrongly left still would read as a page that was never moving.
fn moves(page: Shot) -> bool {
    let mut gallery = crate::app::Gallery::mounted();
    gallery.select(page);
    gallery.compiled().animates || gallery.reads.feeds()
}

/// The immediate host, which is the one the gallery's own window runs.
mod immediate {
    use std::{
        mem,
        sync::{LazyLock, Mutex},
    };

    use futures_lite::future::block_on;
    use iced::{
        Pixels, Size,
        advanced::{
            clipboard,
            graphics::{Shell, Viewport},
            mouse::Cursor,
            renderer::Style,
        },
        theme::Base as _,
        window,
    };
    use iced_renderer::fallback::Renderer as FallbackRenderer;
    use iced_runtime::{UserInterface, user_interface::Cache};
    use iced_wgpu::{
        Engine, Renderer as WgpuRenderer,
        wgpu::{
            Backends, DeviceDescriptor, Instance, InstanceDescriptor, RequestAdapterOptions,
            TextureFormat,
        },
    };
    use kithara_ui::render::fonts::{SANS, load_once};

    use super::{Between, Picture, Shot, physical};
    use crate::app::Message;

    /// Steps the page through the runtime's own interface, which is what the
    /// window does, and reads the texture back after every draw.
    ///
    /// The renderer and its cache live across the draws on purpose: what a
    /// window does between two frames is exactly this, and a fresh renderer
    /// each time would answer a different, easier question.
    pub(super) fn pictures(page: Shot, draws: usize, between: Between) -> Vec<Picture> {
        let mut gallery = crate::app::Gallery::mounted();
        gallery.select(page);
        let theme = crate::app::theme(gallery.skin());
        let base = theme.base();
        let logical = Size::from(crate::cli::WINDOW);
        load_once().expect("load toolkit fonts");
        let engine = shared_engine().lock().expect("gallery iced engine lock");
        let mut renderer: iced::Renderer =
            FallbackRenderer::Primary(WgpuRenderer::new(engine.clone(), SANS, Pixels(14.0)));
        let mut cache = Cache::default();
        let (width, height) = physical();
        let viewport = Viewport::with_physical_size(Size::new(width, height), 1.0);

        let pictures = (0..draws)
            .map(|draw| {
                if draw > 0 {
                    run(&mut gallery, between);
                }
                let mut interface = UserInterface::build(
                    crate::app::view(&gallery, window::Id::unique()),
                    logical,
                    mem::take(&mut cache),
                    &mut renderer,
                );
                drop(interface.update(
                    &[],
                    Cursor::Unavailable,
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut Vec::new(),
                ));
                interface.draw(
                    &mut renderer,
                    &theme,
                    &Style {
                        text_color: base.text_color,
                    },
                    Cursor::Unavailable,
                );
                cache = interface.into_cache();
                let FallbackRenderer::Primary(wgpu) = &mut renderer else {
                    panic!("this host rasterises through wgpu, which is what the window draws with")
                };
                Picture::Pixels(wgpu.screenshot(&viewport, base.background_color))
            })
            .collect();
        drop(renderer);
        // Engine clones share the primitive storage and atlas across submissions.
        drop(engine);
        pictures
    }

    /// The gallery's own clock is run by the message its subscription sends,
    /// and it subscribes for the pages that move, so a page it would leave
    /// still is left still here too. Ticking every page regardless would
    /// measure motion on the strength of the harness rather than of the window.
    fn run(gallery: &mut crate::app::Gallery, between: Between) {
        if !gallery.moves() {
            return;
        }
        for _ in 0..between.ticks() {
            drop(crate::app::update(gallery, Message::Tick));
        }
    }

    fn shared_engine() -> &'static Mutex<Engine> {
        static ENGINE: LazyLock<Mutex<Engine>> = LazyLock::new(|| {
            let instance = Instance::new(&InstanceDescriptor {
                backends: Backends::PRIMARY,
                ..InstanceDescriptor::default()
            });
            let adapter = block_on(instance.request_adapter(&RequestAdapterOptions::default()))
                .unwrap_or_else(|error| panic!("no wgpu adapter: {error}"));
            let (device, queue) = block_on(adapter.request_device(&DeviceDescriptor::default()))
                .unwrap_or_else(|error| panic!("no wgpu device: {error}"));
            Mutex::new(Engine::new(
                &adapter,
                device,
                queue,
                TextureFormat::Rgba8UnormSrgb,
                None,
                Shell::headless(),
            ))
        });
        &ENGINE
    }
}

/// The retained host.
#[cfg(feature = "masonry")]
mod retained {
    use kithara_platform::time::Duration;
    use kithara_ui::{
        app::{Config, Ui},
        builtin,
    };
    use masonry::vello::Scene;

    use super::{Between, Picture, Shot, physical};
    use crate::{
        custom, demo,
        fixture::{consts, resolver},
        host::{self, Gallery},
    };

    /// Mounts the page once and repaints it, reading back the scene it handed
    /// the rasteriser. The mount lives across the draws for the same reason the
    /// immediate host's renderer does: a page remounted between two pictures
    /// answers a different question.
    pub(super) fn pictures(page: Shot, draws: usize, between: Between) -> Vec<Picture> {
        let endpoints = demo::registry();
        let resolver = resolver();
        let kinds = custom::kinds();
        let config = Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .kinds(&kinds)
            .build();
        let (width, height) = physical();
        let mut ui = Ui::new(Gallery::default(), config, (width, height), 1.0)
            .unwrap_or_else(|error| panic!("page {} must mount: {error}", page));
        host::stand(&mut ui, page)
            .unwrap_or_else(|error| panic!("page {} must open: {error}", page));

        (0..draws)
            .map(|draw| {
                if draw > 0 {
                    run(&mut ui, between);
                }
                let frame = ui
                    .render()
                    .unwrap_or_else(|error| panic!("page {} must draw: {error}", page));
                Picture::Scene(streams(frame.scene()))
            })
            .collect()
    }

    /// The scene as the numbers that describe it: where every path goes, what
    /// every draw says, and how many of each there are. Bitwise comparable, and
    /// the last thing this toolkit decides before the rasteriser has its say.
    fn streams(scene: &Scene) -> Vec<u32> {
        let encoding = scene.encoding();
        let mut streams =
            Vec::with_capacity(encoding.path_data.len() + encoding.draw_data.len() + 3);
        streams.extend_from_slice(&encoding.path_data);
        streams.extend_from_slice(&encoding.draw_data);
        streams.extend([encoding.n_paths, encoding.n_path_segments, encoding.n_clips]);
        streams
    }

    /// The window's own loop between two frames: a still page is not stepped at
    /// all, and a moving one is stepped at the rate the window tells the pass.
    fn run(ui: &mut Ui<Gallery>, between: Between) {
        for _ in 0..between.ticks() {
            ui.frame(Duration::from_millis(consts::STRESS_TICK_MS));
        }
    }
}

#[kithara::test(timeout(Long))]
fn a_page_held_at_one_moment_rasterises_the_same_twice() {
    /// Three draws rather than two: the first is also the first time this host
    /// has drawn the page, so a difference between the second and the third
    /// separates warming up from drawing differently every time.
    const DRAWS: usize = 3;

    let unsteady: Vec<String> = hosts()
        .iter()
        .flat_map(|host| {
            Shot::all().into_iter().flat_map(move |page| {
                let shots = host.pictures(page, DRAWS, Between::Held);
                let differences: Vec<String> = shots
                    .windows(2)
                    .enumerate()
                    .filter_map(|(draw, pair)| {
                        pair[0].against(&pair[1]).map(|difference| {
                            format!(
                                "{}: {}: draw {} differs from draw {} by {difference}",
                                host.name(),
                                page,
                                draw + 1,
                                draw + 2,
                            )
                        })
                    })
                    .collect();
                if !differences.is_empty() {
                    eprintln!("steady comparison failed: {differences:#?}");
                    for (draw, shot) in shots.iter().enumerate() {
                        shot.save(*host, page, draw + 1);
                    }
                }
                differences
            })
        })
        .collect();

    assert!(
        unsteady.is_empty(),
        "these pages draw two different pictures of the same moment, so nothing can tell them \
         apart from a page that moved: {unsteady:#?}"
    );
}

/// The immediate host alone, and for two reasons that both come from the
/// artefact each host is read at.
///
/// The retained one is read as a scene, and a scene cannot answer this: the
/// visualiser page moves in a native pass that never enters one, so a page
/// genuinely animating would be reported frozen. That host's own answer to
/// this question is next door in `walk`, where a tree that has stopped
/// animating is a tree that has stopped asking the window for frames — which
/// is the same claim asked of the loop rather than of the picture.
#[kithara::test(timeout(Long))]
fn a_page_that_moves_draws_a_different_picture_once_its_clock_has_run() {
    let host = Host::Immediate;

    let frozen: Vec<String> = Shot::all()
        .into_iter()
        .filter(|page| moves(*page))
        .filter_map(|page| {
            let shots = host.pictures(page, 2, Between::Ticked);
            shots[0]
                .against(&shots[1])
                .is_none()
                .then(|| format!("{}: {}", host.name(), page))
        })
        .collect();

    assert!(
        frozen.is_empty(),
        "something on these pages moves and they then draw the same picture after {:?} of their \
         host's own clock, so nothing on them is animating: {frozen:#?}",
        Between::Ticked.elapsed(),
    );
}
