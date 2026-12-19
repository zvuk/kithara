use std::mem;

use iced::{
    Pixels, Size,
    advanced::{clipboard, mouse::Cursor, renderer::Style},
    window,
    window::RedrawRequest,
};
use iced_renderer::fallback::Renderer as FallbackRenderer;
use iced_runtime::{
    UserInterface,
    user_interface::{Cache, State},
};
use iced_tiny_skia::Renderer as TinySkiaRenderer;
use kithara_test_utils::kithara;
use kithara_ui::render::fonts::{SANS, load_once};

use crate::{
    app::Message,
    capture::Shot,
    cli::Host,
    sections::{self, Page},
};

/// How many frames a page is given to stop asking.
///
/// A page that settles at all settles in one or two: the retained tree lays
/// out, paints, and goes quiet. This is far past that, so a page still asking
/// here is asking forever rather than finishing late.
const FRAMES: usize = 32;

/// Toolkit name for reporting a page that never settles. The flag names the
/// host; the failure names the drawing.
fn toolkit(host: Host) -> &'static str {
    match host {
        Host::Immediate => "iced",
        #[cfg(feature = "masonry")]
        Host::Retained => "masonry",
    }
}

/// What one page did when it was left alone.
struct Walked {
    /// Whether the page's document says it draws a different picture later.
    animates: bool,
    /// Whether the window would still be drawing this page unprompted.
    asking: bool,
}

/// Steps one page on the named host with nothing touching it.
fn walk(host: Host, page: Shot) -> Walked {
    match host {
        Host::Immediate => immediate::walk(page),
        #[cfg(feature = "masonry")]
        Host::Retained => retained::walk(page),
    }
}

/// The immediate host, which is the one the gallery's own window runs.
pub(super) mod immediate {
    use iced::theme::Base as _;

    use super::{
        Cache, Cursor, FRAMES, FallbackRenderer, Message, Pixels, SANS, Shot, Size, Style,
        TinySkiaRenderer, UserInterface, Walked, clipboard, load_once, mem, window,
    };

    /// Steps the page through the runtime interface: build from document,
    /// apply pending work, draw, and check redraw requests.
    ///
    /// The software backend rasterises it. Loop settlement is the same on
    /// either backend, so machines without a GPU can still run the walk.
    pub(super) fn walk(page: Shot) -> Walked {
        let mut gallery = crate::app::Gallery::mounted();
        gallery.select(page);
        let animates = gallery.compiled().animates;
        let theme = crate::app::theme(gallery.skin());
        let text_color = theme.base().text_color;
        let logical = Size::from(crate::cli::WINDOW);
        let mut renderer = renderer();
        let mut cache = Cache::default();
        let mut asking = true;
        for _ in 0..FRAMES {
            // The window ticks only the pages that move, which is what the
            // gallery's subscription does. A page ticked regardless would be
            // measured moving on the strength of the harness rather than of
            // the page.
            if gallery.moves() {
                drop(crate::app::update(&mut gallery, Message::Tick));
            }
            let mut interface = UserInterface::build(
                crate::app::view(&gallery, window::Id::unique()),
                logical,
                mem::take(&mut cache),
                &mut renderer,
            );
            let (state, _statuses) = interface.update(
                &[],
                Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            );
            interface.draw(
                &mut renderer,
                &theme,
                &Style { text_color },
                Cursor::Unavailable,
            );
            cache = interface.into_cache();
            if !super::redraw_asked(&state) {
                asking = false;
                break;
            }
        }

        Walked { animates, asking }
    }

    /// A renderer with the gallery's own faces registered, drawing into memory.
    pub(in crate::checks) fn renderer() -> iced::Renderer {
        load_once().expect("load toolkit fonts");

        FallbackRenderer::Secondary(TinySkiaRenderer::new(SANS, Pixels(14.0)))
    }
}

/// The retained host.
#[cfg(feature = "masonry")]
mod retained {
    use kithara_platform::time::Duration;
    use kithara_ui::{
        app::{App, Config, Ui},
        builtin,
        compile::compile,
        render::{Reads, Skin, UiEvent},
        view::ViewState,
    };

    use super::{FRAMES, Shot, Walked};
    use crate::{
        custom, demo,
        fixture::{consts, resolver},
        host::{self, Gallery},
        sections,
    };

    /// The gallery with its own clock held unless the page says it moves.
    ///
    /// The window ticks once per frame, so changing app readings would test
    /// the harness instead of the document. This matches the immediate walk.
    /// What a fed page does is a separate question, asked separately.
    struct Still {
        gallery: Gallery,
        ticks: bool,
    }

    impl App for Still {
        fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
            self.gallery.reads(with)
        }

        fn tick(&mut self) {
            if self.ticks {
                self.gallery.tick();
            }
        }

        delegate::delegate! {
            to self.gallery {
                fn document(&self) -> &str;
                fn skin(&self) -> &Skin;
                fn turned(&mut self, view: &ViewState);
                fn update(&mut self, event: UiEvent);
            }
        }
    }

    /// Steps one page with nothing touching it.
    ///
    /// Mirrors the window loop without a window. The window draws only when
    /// the tree changes, and requests another frame only when asked. Missing
    /// either keeps dead pages alive.
    pub(super) fn walk(page: Shot) -> Walked {
        walked(page, false)
    }

    /// Steps one page with the application feeding it every frame, which is
    /// what the window does.
    #[cfg(test)]
    pub(super) fn fed(page: Shot) -> Walked {
        walked(page, true)
    }

    fn walked(page: Shot, ticks: bool) -> Walked {
        let endpoints = demo::registry();
        let resolver = resolver();
        let kinds = custom::kinds();
        let config = Config::builder()
            .endpoints(&endpoints)
            .resolver(&resolver)
            .text(builtin::text_doc())
            .kinds(&kinds)
            .build();
        let size = (
            num_traits::cast::AsPrimitive::<u32>::as_(consts::WIDTH),
            num_traits::cast::AsPrimitive::<u32>::as_(consts::HEIGHT),
        );
        // Read from the document rather than from the host, so the two sides of
        // the comparison come from two places: what the page says, and what the
        // window then does about it.
        let animates = compile(
            sections::entry(),
            &resolver,
            &endpoints,
            builtin::skin_doc(),
            builtin::text_doc(),
            custom::config(),
            &page.standing(),
        )
        .unwrap_or_else(|error| panic!("page {} must compile: {error}", page))
        .animates;
        let still = Still {
            gallery: Gallery::default(),
            ticks: ticks || animates,
        };
        let mut ui = Ui::new(still, config, size, 1.0)
            .unwrap_or_else(|error| panic!("page {} must mount: {error}", page));
        host::stand(&mut ui, page)
            .unwrap_or_else(|error| panic!("page {} must open: {error}", page));
        // One frame at sixty a second, which is what the window tells the pass.
        let frame = Duration::from_millis(16);
        // The window asks for the first frame itself, once the surface is up.
        let mut asking = true;
        for _ in 0..FRAMES {
            ui.frame(frame);
            if !ui.needs_frame() {
                asking = false;
                break;
            }
            ui.render()
                .unwrap_or_else(|error| panic!("page {} must draw: {error}", page));
            if !ui.complete_frame() {
                asking = false;
                break;
            }
        }

        Walked { animates, asking }
    }
}

/// Whether a widget asked iced's runtime to come back with another frame.
/// Here the window chooses between redrawing and sleeping. That defines
/// "still asking" on this host.
fn redraw_asked(state: &State) -> bool {
    match state {
        State::Outdated
        | State::Updated {
            redraw_request: RedrawRequest::NextFrame | RedrawRequest::At(_),
            ..
        } => true,
        State::Updated {
            redraw_request: RedrawRequest::Wait,
            ..
        } => false,
    }
}

/// Which hosts this build can walk. The immediate one is always compiled in -
/// the gallery is an iced application - and the retained one only with the
/// feature that brings it.
const fn hosts() -> &'static [Host] {
    &[
        Host::Immediate,
        #[cfg(feature = "masonry")]
        Host::Retained,
    ]
}

/// The empty spin: the window never sleeps and nothing on the page moves.
#[kithara::test(timeout(Long))]
fn no_page_asks_for_frames_its_document_never_declared() {
    let spinning: Vec<String> = hosts()
        .iter()
        .flat_map(|host| {
            Shot::all().into_iter().filter_map(move |page| {
                let walked = walk(*host, page);
                (walked.asking && !walked.animates).then(|| format!("{}: {}", toolkit(*host), page))
            })
        })
        .collect();

    assert!(
        spinning.is_empty(),
        "these pages ask the window for a frame forever with nothing on them declared to move, so \
         the loop never sleeps and every other page waits behind them: {spinning:?}"
    );
}

/// The other way round from the empty spin: a page the application keeps
/// feeding has to ask for the frame after it.
///
/// No document declares app-driven readings. A window honouring only
/// declarations draws on unrelated events and freezes between them, moving
/// only under a travelling mouse.
#[cfg(feature = "masonry")]
#[kithara::test(timeout(Long))]
fn a_page_the_application_keeps_feeding_asks_for_the_frame_after_it() {
    let page = Shot::all()
        .into_iter()
        .find(|page| page.tab == "stress")
        .expect("the gallery must hold the stress page");
    assert!(
        retained::fed(page).asking,
        "the stress page draws readings the application moves every frame, so the window has to \
         come back for the frame after it"
    );
}

/// The other direction: a page that says it moves and stops asking has stopped
/// animating, and only an unrelated event will move it again.
///
/// Retained host only. Here the mounted tree requests frames, so stopping
/// stops animating. Immediate hosts use external ticks for declared motion;
/// every message redraws while `redraw_request` stays `Wait`, so "not asking"
/// means nothing. `page_perf` fingerprints moving-page frames on both hosts
/// to check real redraws.
#[cfg(feature = "masonry")]
#[kithara::test(timeout(Long))]
fn every_page_that_declares_motion_keeps_asking_for_frames() {
    let stalled: Vec<String> = Shot::all()
        .into_iter()
        .filter_map(|page| {
            let walked = walk(Host::Retained, page);
            (walked.animates && !walked.asking).then(|| page.to_string())
        })
        .collect();

    assert!(
        stalled.is_empty(),
        "these pages say something on them moves and then stop asking the window for frames, so \
         they animate only while something unrelated keeps waking it — a mouse crossing the \
         window, and nothing when it stops: {stalled:?}"
    );
}

/// Every page the gallery shows is walked, so a page added tomorrow is checked
/// rather than only photographed.
#[kithara::test]
fn every_tab_the_gallery_shows_is_walked() {
    let walked: Vec<Page> = Shot::all().into_iter().map(|page| page.tab).collect();

    let missing: Vec<Page> = sections::pages()
        .iter()
        .copied()
        .filter(|tab| !walked.contains(tab))
        .collect();

    assert!(missing.is_empty(), "tabs never walked: {missing:?}");
}
