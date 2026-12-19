use iced::{
    Size,
    advanced::{
        layout::{Layout, Limits},
        widget::Tree,
    },
};
use kithara_test_utils::kithara;
use kithara_ui::{
    draw::Rect,
    render::{Clock, Ctx, Skin, tree},
    view,
};
use num_traits::cast::AsPrimitive;

use super::{
    fixture::{CONTROL, CensusReads, Fixture, HEIGHT, WIDTH, skin},
    table::CONTROL_CENSUS,
};
use crate::shared::{renderer, snapped};

/// The box the retained host laid a control into.
fn retained_box(control: &str, skin: &Skin) -> Rect {
    let fixture = Fixture::new(control);
    fixture
        .mount(skin)
        .rect_of(CONTROL)
        .unwrap_or_else(|| panic!("the retained host must mount {control} as a leaf"))
}

/// The box the immediate host laid the same control into.
///
/// The hosts count nodes differently. The retained host mounts one sized
/// widget; the immediate host wraps the element in a sized container. Walking
/// single-child nodes reaches the shared surface. Stopping at the first split
/// keeps `Tree` measured as that surface.
fn immediate_box(control: &str, skin: &Skin) -> Rect {
    let ui = Fixture::new(control).compiled();
    let reads = CensusReads;
    let mut element = tree::render(
        &ui.root,
        Ctx::new(&ui, &reads, &view::EMPTY, skin.document(), Clock::default()).with_viewport(Some(
            Rect {
                x: 0.0,
                y: 0.0,
                w: WIDTH.as_(),
                h: HEIGHT.as_(),
            },
        )),
        skin,
    );
    let mut state = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut state,
        &renderer(),
        &Limits::new(Size::ZERO, Size::new(WIDTH.as_(), HEIGHT.as_())),
    );
    let mut layout = Layout::new(&node);
    loop {
        let mut children = layout.children();
        let Some(only) = children.next() else { break };
        if children.next().is_some() {
            break;
        }
        layout = only;
    }
    let bounds = layout.bounds();
    Rect {
        x: bounds.x,
        y: bounds.y,
        w: bounds.width,
        h: bounds.height,
    }
}

/// A button given a box paints all of it, on both hosts.
///
/// Shipped `Button` declarations set a size, which the census above skips.
/// The retained host mounts one widget of that box. The immediate host wraps
/// the button in a sized container. If the element asks for label width, it
/// paints narrower than its box.
#[kithara::test]
fn a_button_given_a_box_paints_all_of_it_on_both_hosts() {
    let skin = skin();
    let control = r#"Button(id: "control", label: "PLAY", size: (w: Fixed(72.0), h: Fixed(28.0)), read: Model(id: "ui.menu.open"))"#;

    assert_eq!(
        snapped(immediate_box(control, &skin)),
        snapped(retained_box(control, &skin)),
        "the two hosts paint a button given the same box differently"
    );
}

/// Both hosts lay the same control into the same box.
///
/// The control owner answers each declared box once. Both mounts read that
/// value before converting it: immediate wraps the element, retained settles
/// row shares. A census over all controls keeps both reading that one
/// answer instead of duplicating tables.
#[kithara::test]
fn every_control_is_laid_out_into_the_same_box_on_both_hosts() {
    let skin = skin();

    let mut retained = Vec::new();
    let mut immediate = Vec::new();
    for (name, _, control) in CONTROL_CENSUS {
        retained.push(format!(
            "{name}: {:?}",
            snapped(retained_box(control, &skin))
        ));
        immediate.push(format!(
            "{name}: {:?}",
            snapped(immediate_box(control, &skin))
        ));
    }

    assert_eq!(
        retained, immediate,
        "the two hosts lay the same control into different boxes"
    );
}

/// A dimension the document states answers over the box on both hosts.
///
/// Each control mounts once as authored and once with a stated size. Both
/// hosts derive the same box from that size, overriding the skin default.
#[kithara::test]
fn a_stated_dimension_answers_alike_on_both_hosts() {
    let skin = skin();
    let control = r#"SettingsButton(id: "control", size: (w: Fixed(40.0), h: Fixed(24.0)))"#;

    let stated = retained_box(control, &skin);
    assert_eq!(
        snapped(immediate_box(control, &skin)),
        snapped(stated),
        "the two hosts answer a stated dimension differently"
    );
    assert_eq!(
        (stated.w, stated.h),
        (40.0, 24.0),
        "the stated dimension must answer over the box the skin gives it"
    );
}
