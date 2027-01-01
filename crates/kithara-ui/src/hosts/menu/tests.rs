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

fn command(title: &str, id: &str, enabled: bool) -> Command {
    Command {
        title: title.to_owned(),
        write: write(id),
        icon: None,
        shortcut: None,
        enabled,
    }
}

fn row(index: usize) -> MenuHit {
    MenuHit::new(0, HitKind::Row(index))
}

fn ready(menu: &Menu) -> MenuState {
    let mut state = MenuState::default();
    state.open();
    let _ = MenuPresenter::new(menu, builtin::skin(), &mut state);
    state
}

#[kithara::test]
fn press_chooses_an_enabled_command_and_ignores_a_disabled_row() {
    let menu: Menu = [
        Item::Command(command("Play", "play", true)),
        Item::Command(command("Stop", "stop", false)),
    ]
    .into_iter()
    .collect();
    let mut state = ready(&menu);
    assert_eq!(state.press(row(0)), MenuOutcome::Choose(write("play")));
    assert_eq!(state.press(row(1)), MenuOutcome::Idle);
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
            enabled: true,
            menu: inner,
        }),
    ]
    .into_iter()
    .collect();
    let mut state = ready(&menu);
    assert_eq!(state.key(Key::ArrowDown), MenuOutcome::Idle);
    assert_eq!(state.key(Key::ArrowRight), MenuOutcome::Idle);
    assert_eq!(state.path, vec![1]);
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
    let skin = builtin::skin();
    let mut text = TextContext::from(skin.text_resources.as_ref());
    let layers = MenuPresenter::new(&menu, skin, &mut state).layer(
        &mut text,
        Pt { x: 16.0, y: 16.0 },
        Rect {
            x: 0.0,
            y: 0.0,
            w: 400.0,
            h: 400.0,
        },
    );
    let actions: Vec<_> = layers[0].hits().iter().map(|hit| *hit.action()).collect();
    assert_eq!(actions, vec![row(3)]);
}
