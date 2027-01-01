use std::collections::BTreeMap;

use kithara_test_utils::kithara;
use kithara_ui_menu::{Command, Item, Menu, Submenu, Write};

use super::{
    paint::MenuPresenter,
    state::{HitKind, MenuHit, MenuOutcome, MenuState},
};
use crate::{
    builtin,
    draw::{Pt, Rect},
    interact::Key,
    shaping::TextContext,
};

fn write(id: &str) -> Write {
    Write {
        id: id.to_owned(),
        scope: BTreeMap::new(),
    }
}

fn command(title: &str, id: &str, is_enabled: bool) -> Command {
    Command {
        title: title.to_owned(),
        write: write(id),
        icon: None,
        shortcut: None,
        is_enabled,
    }
}

fn row(index: usize) -> MenuHit {
    MenuHit::new(0, HitKind::Row(index))
}

fn ready(menu: &Menu) -> MenuState {
    let mut state = MenuState::default();
    state.reset();
    let _ = MenuPresenter::new(menu, builtin::skin(), &mut state);
    state
}

#[kithara::test]
fn keys_open_a_submenu_choose_and_return() {
    let inner: Menu = [Item::Command(command("Low", "low", true))]
        .into_iter()
        .collect();
    let menu: Menu = [
        Item::Command(command("Play", "play", true)),
        Item::Submenu(Submenu {
            title: "EQ".to_owned(),
            icon: None,
            is_enabled: true,
            menu: inner,
        }),
    ]
    .into_iter()
    .collect();
    let mut state = ready(&menu);
    assert_eq!(state.key(Key::ArrowDown), MenuOutcome::Idle);
    assert_eq!(state.key(Key::ArrowRight), MenuOutcome::Idle);
    assert_eq!(state.path.len(), 1);
    assert_eq!(state.key(Key::Enter), MenuOutcome::Choose(write("low")));
    assert_eq!(state.key(Key::ArrowLeft), MenuOutcome::Idle);
    assert!(state.path.is_empty());
    assert_eq!(state.key(Key::Escape), MenuOutcome::Dismiss);
}

#[kithara::test]
fn keyboard_and_hits_skip_disabled_header_and_separator() {
    let menu: Menu = [
        Item::Header("Group".to_owned()),
        Item::Separator,
        Item::Command(command("Stop", "stop", false)),
        Item::Command(command("Play", "play", true)),
    ]
    .into_iter()
    .collect();
    let mut state = ready(&menu);
    assert_eq!(state.highlight, Some(3));
    assert_eq!(state.key(Key::ArrowDown), MenuOutcome::Idle);
    assert_eq!(state.highlight, Some(3));
    assert_eq!(state.press(row(2)), MenuOutcome::Idle);
    assert_eq!(state.press(row(3)), MenuOutcome::Choose(write("play")));
    let layers = layers(&menu, &mut state, 400.0, 400.0);
    let actions: Vec<_> = layers[0].hits().iter().map(|hit| *hit.action()).collect();
    assert_eq!(actions, vec![row(3)]);
}

fn layers(
    menu: &Menu,
    state: &mut MenuState,
    width: f32,
    height: f32,
) -> Vec<crate::hosts::layer::HostLayer<MenuHit>> {
    MenuPresenter::new(menu, builtin::skin(), state).layer(
        &mut TextContext::from(builtin::skin().text_resources.as_ref()),
        Pt { x: 0.0, y: 0.0 },
        Rect {
            x: 0.0,
            y: 0.0,
            w: width,
            h: height,
        },
    )
}

#[kithara::test]
fn scroll_keys_wheel_and_hover_reach_the_last_row() {
    let menu: Menu = (0..12)
        .map(|i| Item::Command(command(&i.to_string(), &i.to_string(), true)))
        .collect();
    let mut state = ready(&menu);
    let first = layers(&menu, &mut state, 240.0, 160.0);
    assert!(
        first[0]
            .hits()
            .iter()
            .any(|h| h.action().kind == HitKind::Down)
    );
    for _ in 0..5 {
        state.key(Key::ArrowDown);
    }
    let shown = layers(&menu, &mut state, 240.0, 160.0);
    assert!(shown[0].hits().iter().any(|h| *h.action() == row(5)));
    state.scroll(100.0);
    let last = layers(&menu, &mut state, 240.0, 160.0);
    assert!(last[0].hits().iter().any(|h| *h.action() == row(11)));
    assert!(
        !last[0]
            .hits()
            .iter()
            .any(|h| h.action().kind == HitKind::Down)
    );
    state.scroll(-100.0);
    state.hover(Some(MenuHit::new(0, HitKind::Down)));
    for _ in 0..12 {
        state.tick_hold();
    }
    assert_eq!(state.press(row(11)), MenuOutcome::Choose(write("11")));
}

#[kithara::test]
fn narrow_submenus_go_back_and_reflow_after_resize() {
    let menu: Menu = [Item::Submenu(Submenu {
        title: "More".to_owned(),
        icon: None,
        is_enabled: true,
        menu: [Item::Command(command("Pick", "pick", true))]
            .into_iter()
            .collect(),
    })]
    .into_iter()
    .collect();
    let mut state = ready(&menu);
    state.key(Key::ArrowRight);
    assert_eq!(layers(&menu, &mut state, 200.0, 80.0).len(), 1);
    assert!(state.in_place);
    state.hover(Some(MenuHit::new(1, HitKind::Back)));
    layers(&menu, &mut state, 200.0, 80.0);
    state.key(Key::Enter);
    assert!(state.path.is_empty());
    state.key(Key::ArrowRight);
    assert_eq!(layers(&menu, &mut state, 800.0, 400.0).len(), 2);
    let small = layers(&menu, &mut state, 200.0, 80.0);
    assert_eq!(small.len(), 1);
    assert!(small[0].bounds().w <= 200.0 && small[0].bounds().h <= 80.0);
}
