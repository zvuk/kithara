//! The studio photographed through iced with no window.

use std::rc::Rc;

use iced::Theme;
use kithara::ui::{
    builtin,
    capture::{Geometry, Photographer, Stage},
    compile::CompiledUi,
    render::{Clock, Ctx, tree},
    view,
};
use num_traits::cast::AsPrimitive;

use super::{
    fixture::{self, Fixture},
    page::{Page, PoolSample, pooled},
};
use crate::{
    gui::{
        theme::kithara_theme,
        ui::{self, package::Package},
    },
    theme::Palette,
};

/// The studio drawn by iced into a texture, one layout at a time.
pub(super) struct Immediate {
    pub(super) pools: String,
    geometry: Geometry,
    open: Option<(Page, CompiledUi, Fixture)>,
    photographer: Photographer,
    package: Rc<Package>,
    theme: Theme,
    pixels: Vec<u8>,
}

impl Immediate {
    pub(super) fn new(geometry: Geometry) -> Result<Self, String> {
        Ok(Self {
            geometry,
            open: None,
            package: fixture::package()?,
            photographer: Photographer::new()?,
            pixels: Vec::new(),
            pools: String::new(),
            theme: kithara_theme(&Palette::default().into()),
        })
    }
}

impl Stage for Immediate {
    type Page = Page;

    fn geometry(&self) -> Geometry {
        self.geometry
    }

    fn shoot(&mut self) -> Result<&[u8], String> {
        let (page, compiled, reads) = self
            .open
            .as_ref()
            .ok_or_else(|| "no layout is open: turn to one before photographing".to_owned())?;
        let skin = builtin::skin();
        let draw = || {
            tree::render(
                &compiled.root,
                Ctx::new(
                    compiled,
                    reads,
                    &view::EMPTY,
                    skin.document(),
                    Clock::default(),
                )
                .with_viewport(Some(::kithara::ui::geom::Rect {
                    x: 0.0,
                    y: 0.0,
                    w: (f64::from(self.geometry.width) / self.geometry.scale).as_(),
                    h: (f64::from(self.geometry.height) / self.geometry.scale).as_(),
                })),
                skin,
            )
        };
        self.pixels = self
            .photographer
            .shoot(draw(), &self.theme, self.geometry)?;
        let first = compiled.draw_pool_stats();
        drop(
            self.photographer
                .shoot(draw(), &self.theme, self.geometry)?,
        );
        let sample = PoolSample {
            first,
            second: compiled.draw_pool_stats(),
        };
        pooled(&mut self.pools, *page, &sample)?;
        Ok(&self.pixels)
    }

    fn tick(&mut self) {}

    fn turn(&mut self, page: &Page) -> Result<(), String> {
        let compiled = ui::compile_ui(page.layout)
            .map_err(|error| format!("compile {}: {error}", self.package.document(page.layout)))?;
        let reads = Fixture::new(*page, Rc::clone(&self.package))?;
        self.open = Some((*page, compiled, reads));
        Ok(())
    }
}
