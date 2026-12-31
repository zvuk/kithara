use std::mem;

use crate::{compile::CompiledUi, view::ViewState};

/// Whether one compiled screen is the one this view stands at.
///
/// Matches a screen to its shown pages. An unset state selects the
/// initial `Tabs` page. Mount state and returning to the first page
/// share one screen.
fn fits(view: &ViewState, ui: &CompiledUi) -> bool {
    let views = ui.views();
    views.pages().iter().all(|(state, at)| {
        at.shown
            .as_deref()
            .is_none_or(|shown| views.standing(view, state) == Some(shown))
    })
}

/// The compiled screens one host keeps while its document turns between pages.
///
/// Each page owns a document, and [`crate::ids::InternId`] belongs to
/// its compiled screen. The cache stores whole screens, including the
/// active one. Revisiting a cached page is free; full caches drop the
/// least recently shown screen.
pub struct Screens {
    shown: CompiledUi,
    kept: Vec<CompiledUi>,
    limit: usize,
}

impl Screens {
    #[must_use]
    pub const fn new(limit: usize, shown: CompiledUi) -> Self {
        Self {
            limit,
            shown,
            kept: Vec::new(),
        }
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn candidate<E>(
        &self,
        view: &ViewState,
        build: impl FnOnce() -> Result<CompiledUi, E>,
    ) -> Result<Option<CompiledUi>, E> {
        if fits(view, &self.shown) {
            return Ok(None);
        }
        self.kept
            .iter()
            .find(|ui| fits(view, ui))
            .cloned()
            .map_or_else(|| build().map(Some), |ui| Ok(Some(ui)))
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn install(&mut self, view: &ViewState, ui: CompiledUi) {
        self.kept.retain(|kept| !fits(view, kept));
        self.replace(ui);
    }

    fn replace(&mut self, ui: CompiledUi) {
        self.kept.push(mem::replace(&mut self.shown, ui));
        while self.kept.len() > self.limit.saturating_sub(1) {
            self.kept.remove(0);
        }
    }

    /// Shows one screen and drops every page kept for the one before it.
    ///
    /// A screen kept answers for the document and skin it was compiled
    /// against. Another document, or another skin, measures its pages
    /// differently, so what was kept answers for nothing.
    pub fn reset(&mut self, shown: CompiledUi) {
        self.kept.clear();
        self.shown = shown;
    }

    /// Shows the screen this view stands at, compiling it only when no screen
    /// kept already shows those pages, and answers whether the screen changed.
    ///
    /// # Errors
    /// Returns whatever compiling the screen returned.
    pub fn show<E, Build>(&mut self, view: &ViewState, build: Build) -> Result<bool, E>
    where
        Build: FnOnce() -> Result<CompiledUi, E>,
    {
        if fits(view, &self.shown) {
            return Ok(false);
        }
        let ui = match self.kept.iter().position(|kept| fits(view, kept)) {
            Some(index) => self.kept.remove(index),
            None => build()?,
        };
        self.replace(ui);
        Ok(true)
    }

    #[must_use]
    pub const fn shown(&self) -> &CompiledUi {
        &self.shown
    }
}
