//! The studio capture itself: two layouts through both hosts, written as two
//! sets the parity lane compares.
use std::{
    env,
    fs::write,
    path::{Path, PathBuf},
    rc::Rc,
};

use ::kithara::ui::{
    app::Config,
    capture::{Film, shoot_set},
    source::UiConfig,
};
use kithara_test_utils::kithara;

use super::{
    fixture,
    immediate::Immediate,
    page::{Page, studio},
    retained::Retained,
};
use crate::gui::ui::cache::DeckLayout;

#[kithara::test(timeout(Long))]
fn studio_capture_writes_both_hosts() {
    let Some(dir) = env::var_os("KITHARA_STUDIO_CAPTURE").map(PathBuf::from) else {
        return;
    };
    capture(&dir, "ov")
        .and_then(|()| capture(&dir.join("master"), "master"))
        .unwrap_or_else(|error| panic!("studio capture failed: {error}"));
}

fn capture(dir: &Path, front: &'static str) -> Result<(), String> {
    let geometry = studio();
    let pages = [DeckLayout::Single, DeckLayout::Dual]
        .into_iter()
        .map(|layout| Page { layout, front });
    let film = Film::stills(pages.collect());

    let mut immediate = Immediate::new(geometry)?;
    let iced_dir = dir.join("iced");
    shoot_set(&mut immediate, &film, &iced_dir)?;
    write(iced_dir.join("draw-pools.txt"), &immediate.pools)
        .map_err(|error| format!("write iced draw-pools.txt: {error}"))?;

    let package = fixture::package()?;
    let ui_config = crate::gui::menu::prepared(&UiConfig::default());
    let config = Config::builder()
        .endpoints(package.registry())
        .resolver(package.resolver())
        .text(package.text())
        .settings(&ui_config)
        .build();
    let mut retained = Retained::new(Rc::clone(&package), config, geometry)?;
    let masonry_dir = dir.join("masonry");
    shoot_set(&mut retained, &film, &masonry_dir)?;
    write(masonry_dir.join("draw-pools.txt"), &retained.pools)
        .map_err(|error| format!("write masonry draw-pools.txt: {error}"))?;
    write(masonry_dir.join("layout.txt"), &retained.layout)
        .map_err(|error| format!("write masonry layout.txt: {error}"))
}
