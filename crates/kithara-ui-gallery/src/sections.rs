use std::sync::LazyLock;

use kithara_ui::{
    builtin,
    compile::{CompiledUi, compile},
    source::UiConfig,
    view::{PageStanding, ViewState},
};

use crate::fixture;

/// What a page's nav item, the screen's tabs and a photograph of it call it.
pub type Page = &'static str;

pub const MODULES: Page = "modules";
/// The state the nav turns. It is named at the top of the screen, so the nav
/// item in one module turns the tabs in another.
pub const PAGE: &str = "page";
/// The state the modules page turns between its demos.
pub const MODULE: &str = "module";

mod consts {
    pub(super) const SCREEN: &str = "gallery";
}

#[must_use]
pub fn entry() -> &'static str {
    fixture::document(consts::SCREEN)
}

#[must_use]
pub fn first() -> Page {
    declared().first
}

#[must_use]
pub fn pages() -> &'static [Page] {
    &declared().pages
}

#[must_use]
pub fn modules() -> &'static [Page] {
    &declared().modules
}

#[must_use]
pub fn named(slug: &str) -> Option<Page> {
    pages().iter().copied().find(|page| *page == slug)
}

struct Declared {
    first: Page,
    modules: Vec<Page>,
    pages: Vec<Page>,
}

/// The pages the screen offers, read off the screen itself.
///
/// A screen compiles only its active page. Opening it lists all pages while
/// building the first. Standing at the modules page lists its demos while
/// building the first demo.
///
/// # Panics
/// Panics when the shipped screen does not compile or offers no pages, which
/// is a broken checkout rather than a runtime condition.
fn declared() -> &'static Declared {
    static DECLARED: LazyLock<Declared> = LazyLock::new(|| {
        let opened = screen(&ViewState::default());
        let mut at = ViewState::default();
        at.stand(PAGE, MODULES);
        Declared {
            first: leak(standing(&opened, PAGE).initial.clone()),
            modules: offered(&screen(&at), MODULE),
            pages: offered(&opened, PAGE),
        }
    });

    &DECLARED
}

fn screen(view: &ViewState) -> CompiledUi {
    compile(
        entry(),
        &fixture::resolver(),
        &crate::demo::registry(),
        builtin::skin_doc(),
        builtin::text_doc(),
        &UiConfig::default(),
        view,
    )
    .unwrap_or_else(|error| panic!("the gallery screen must compile: {error}"))
}

fn offered(ui: &CompiledUi, state: &str) -> Vec<Page> {
    standing(ui, state)
        .offered
        .iter()
        .cloned()
        .map(leak)
        .collect()
}

fn standing<'a>(ui: &'a CompiledUi, state: &str) -> &'a PageStanding {
    ui.views()
        .pages()
        .get(state)
        .unwrap_or_else(|| panic!("the gallery screen turns a state {state}"))
}

fn leak(page: String) -> Page {
    page.leak()
}
