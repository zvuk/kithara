use std::collections::BTreeMap;

use kithara::ui::{
    menu::{Command, Item, Menu, Radio, Write},
    source::UiConfig,
};

use crate::{deck::EqMode, gui::app::Kithara};

pub(crate) mod consts {
    pub(crate) const MENUS: [&str; 3] = ["eq", "module-header", "reset"];
}

pub(crate) fn prepared(config: &UiConfig) -> UiConfig {
    let mut prepared = config.clone();
    prepared
        .context_menus
        .extend(consts::MENUS.into_iter().map(str::to_owned));
    prepared
}

pub(crate) fn answer(
    state: &Kithara,
    menu: &str,
    scope: &BTreeMap<String, String>,
) -> Option<Menu> {
    match menu {
        "eq" => eq_menu(state, scope),
        "module-header" => module_header_menu(scope),
        "reset" => reset_menu(scope),
        _ => None,
    }
}

fn eq_menu(state: &Kithara, scope: &BTreeMap<String, String>) -> Option<Menu> {
    scope.get("deck")?;
    let selected = match state.snapshot.eq_mode {
        EqMode::ThreeBand => "3",
        EqMode::FourBand => "4",
    };
    let mut menu = Menu::new();
    menu.push(Item::Header("EQUALIZER".to_owned()));
    menu.push(eq_radio(scope, "3 BAND", "3", selected));
    menu.push(eq_radio(scope, "4 BAND", "4", selected));
    Some(menu)
}

fn eq_radio(scope: &BTreeMap<String, String>, title: &str, bands: &str, selected: &str) -> Item {
    Item::Radio(Radio {
        command: command(title, "deck.eq.mode", with_pair(scope, "bands", bands)),
        is_selected: bands == selected,
    })
}

fn module_header_menu(scope: &BTreeMap<String, String>) -> Option<Menu> {
    let module = scope.get("module")?;
    let mut menu = Menu::new();
    menu.push(Item::Command(command(
        "Hide module",
        "ui.module.toggle",
        with_pair(scope, "module", module),
    )));
    Some(menu)
}

fn reset_menu(scope: &BTreeMap<String, String>) -> Option<Menu> {
    let mut written = scope.clone();
    let id = written.remove("id")?;
    let mut menu = Menu::new();
    menu.push(Item::Command(command("Reset", &id, written)));
    Some(menu)
}

fn command(title: &str, id: &str, scope: BTreeMap<String, String>) -> Command {
    Command {
        title: title.to_owned(),
        write: Write {
            id: id.to_owned(),
            scope,
        },
        icon: None,
        shortcut: None,
        is_enabled: true,
    }
}

fn with_pair(
    scope: &BTreeMap<String, String>,
    name: &str,
    value: &str,
) -> BTreeMap<String, String> {
    let mut next = scope.clone();
    next.insert(name.to_owned(), value.to_owned());
    next
}

#[cfg(test)]
mod tests {
    use ::kithara::platform::sync::Arc;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::gui::test_fixture;

    fn state() -> Kithara {
        let runtime = test_fixture::runtime();
        let (package, library) =
            test_fixture::mount(None, Vec::new()).expect("the shipped package mounts");
        test_fixture::mounted(package, library, runtime.handle())
    }

    fn scope(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn radios(menu: &Menu) -> (&Radio, &Radio) {
        match menu.items() {
            [Item::Header(_), Item::Radio(three), Item::Radio(four)] => (three, four),
            _ => panic!("the eq menu holds a header and two radio rows"),
        }
    }

    fn only_command(menu: &Menu) -> &Command {
        match menu.items() {
            [Item::Command(command)] => command,
            _ => panic!("the menu holds one command"),
        }
    }

    #[kithara::test]
    fn an_unknown_menu_id_answers_none() {
        let state = state();
        assert!(answer(&state, "missing", &BTreeMap::new()).is_none());
    }

    #[kithara::test]
    fn the_eq_menu_marks_the_current_mode_and_keeps_the_request_scope() {
        let mut state = state();
        let request = scope(&[("deck", "a")]);

        let three = answer(&state, "eq", &request).expect("a deck scope answers the eq menu");
        let (three_band, four_band) = radios(&three);
        assert_eq!(state.snapshot.eq_mode, EqMode::ThreeBand);
        assert!(three_band.is_selected);
        assert!(!four_band.is_selected);
        assert_eq!(three_band.command.write.id, "deck.eq.mode");
        assert_eq!(
            three_band.command.write.scope,
            scope(&[("bands", "3"), ("deck", "a")])
        );

        Arc::make_mut(&mut state.snapshot).eq_mode = EqMode::FourBand;
        let four = answer(&state, "eq", &request).expect("a deck scope answers the eq menu");
        let (three_band, four_band) = radios(&four);
        assert!(!three_band.is_selected);
        assert!(four_band.is_selected);
        assert!(answer(&state, "eq", &BTreeMap::new()).is_none());
    }

    #[kithara::test]
    fn the_module_header_menu_needs_a_module_pair_and_writes_the_toggle() {
        let state = state();
        let request = scope(&[("module", "cpu")]);
        let menu = answer(&state, "module-header", &request)
            .expect("a module scope answers the module-header menu");
        let command = only_command(&menu);
        assert_eq!(command.write.id, "ui.module.toggle");
        assert_eq!(command.write.scope, request);
        assert!(answer(&state, "module-header", &BTreeMap::new()).is_none());
    }

    #[kithara::test]
    fn the_reset_menu_takes_the_id_pair_as_the_write_id() {
        let state = state();
        let request = scope(&[("deck", "a"), ("id", "deck.eq.high")]);
        let menu = answer(&state, "reset", &request).expect("an id scope answers the reset menu");
        let command = only_command(&menu);
        assert_eq!(command.write.id, "deck.eq.high");
        assert_eq!(command.write.scope, scope(&[("deck", "a")]));
        assert!(answer(&state, "reset", &scope(&[("deck", "a")])).is_none());
    }
}
