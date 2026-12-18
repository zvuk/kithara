//! Test-only renderer construction shared by the Iced host's test suites.

use iced::{Pixels, Renderer};
use iced_renderer::fallback::Renderer as FallbackRenderer;
use iced_tiny_skia::Renderer as TinySkiaRenderer;

use super::fonts::{SANS, load_once};

/// Creates a fresh `TinySkia` renderer with loaded SANS at 14 pixels.
pub(super) fn headless_renderer() -> Renderer {
    load_once().expect("load toolkit fonts");

    FallbackRenderer::Secondary(TinySkiaRenderer::new(SANS, Pixels(14.0)))
}
