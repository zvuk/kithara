use std::{cell::RefCell, rc::Rc};

use iced::{
    Renderer, Theme,
    advanced::overlay::{self as overlays, Nested},
};

#[cfg(target_arch = "wasm32")]
use super::browser;
use super::overlay;
use crate::{
    hosts::context::Surface,
    render::{Published, Skin},
};

#[derive(Default)]
pub(crate) struct Held {
    pub(super) surface: RefCell<Surface>,
    pub(super) focus: RefCell<Option<String>>,
    pub(crate) cancel: std::cell::Cell<bool>,
    pub(crate) fresh: std::cell::Cell<bool>,
    pub(super) closed: std::cell::Cell<bool>,
    #[cfg(target_arch = "wasm32")]
    browser: RefCell<Option<browser::Suppression>>,
}

#[cfg(target_arch = "wasm32")]
fn attach_browser(held: &Held) {
    let mut browser = held.browser.borrow_mut();
    if browser.is_none() {
        *browser = browser::attach();
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn attach_browser(_: &Held) {}

pub(crate) fn layer<'a>(
    child: Option<overlays::Element<'a, Published, Theme, Renderer>>,
    held: Rc<Held>,
    skin: &'a Skin,
) -> overlays::Element<'a, Published, Theme, Renderer> {
    attach_browser(&held);
    held.surface.borrow_mut().layout(skin);
    overlays::Element::new(Box::new(overlay::Menu {
        held,
        skin,
        child: RefCell::new(child.map(Nested::new)),
    }))
}
