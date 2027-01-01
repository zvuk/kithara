use kithara_test_utils::kithara;
use kithara_ui::{
    app::{Config, Ui},
    builtin,
    capture::Offscreen,
};
use masonry::vello::peniko::Color;
use num_traits::cast::AsPrimitive;

use crate::{
    capture::Shot,
    custom, demo,
    fixture::{consts, resolver},
    host::{self, Gallery},
};

#[kithara::test(timeout(Long))]
fn every_page_paints_over_the_whole_window() {
    let width: u32 = AsPrimitive::<u32>::as_(consts::WIDTH);
    let height: u32 = AsPrimitive::<u32>::as_(consts::HEIGHT);
    let endpoints = demo::registry();
    let resolver = resolver();
    let kinds = custom::kinds();
    let config = Config::builder()
        .endpoints(&endpoints)
        .resolver(&resolver)
        .text(builtin::text_doc())
        .kinds(&kinds)
        .settings(custom::config())
        .build();
    let mut off = Offscreen::new(width, height)
        .unwrap_or_else(|error| panic!("the pages must rasterise: {error}"));
    // Every page is the same geometry, so one buffer serves the whole walk.
    let mut rgba = Vec::new();

    let bare: Vec<String> = Shot::all()
        .into_iter()
        .filter_map(|page| {
            let mut ui = Ui::new(Gallery::default(), config, (width, height), 1.0)
                .unwrap_or_else(|error| panic!("page {} must mount: {error}", page));
            host::stand(&mut ui, page)
                .unwrap_or_else(|error| panic!("page {} must open: {error}", page));
            let frame = ui
                .render()
                .unwrap_or_else(|error| panic!("page {} must draw: {error}", page));
            off.rasterise(&frame, 1.0, Color::TRANSPARENT, &mut rgba)
                .unwrap_or_else(|error| panic!("page {} must rasterise: {error}", page));
            let stride: usize = AsPrimitive::<usize>::as_(width);
            let pixels = rgba.len() / 4;
            let bare: Vec<(usize, u8)> = rgba
                .as_chunks::<4>()
                .0
                .iter()
                .map(|pixel| pixel[3])
                .enumerate()
                .filter(|(_, alpha)| *alpha != u8::MAX)
                .collect();
            let (first, thinnest) = bare.first().copied()?;
            Some(format!(
                "{}: {} of {pixels} pixel(s), first at {}x{} showing through at alpha {thinnest}",
                page,
                bare.len(),
                first % stride,
                first / stride,
            ))
        })
        .collect();

    assert!(
        bare.is_empty(),
        "these pages leave part of the window unpainted, and the window has no ground of its own, \
         so what shows there is the desktop behind the application: {bare:#?}"
    );
}
