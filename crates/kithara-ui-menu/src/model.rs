use std::collections::BTreeMap;

/// The scoped write an item delivers when it is chosen.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Write {
    /// Stable command id, such as `deck.eq.mode`.
    pub id: String,
    /// Scope pairs the command id is qualified by, such as `deck` and `a`.
    pub scope: BTreeMap<String, String>,
}

/// The shortcut hint drawn after an item title.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Shortcut(pub String);

/// The icon an item shows in the leading column.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IconId(pub String);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Command {
    pub title: String,
    pub write: Write,
    pub icon: Option<IconId>,
    pub shortcut: Option<Shortcut>,
    pub is_enabled: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Check {
    pub command: Command,
    pub is_checked: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Radio {
    pub command: Command,
    pub is_selected: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Submenu {
    pub title: String,
    pub icon: Option<IconId>,
    pub is_enabled: bool,
    pub menu: Menu,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Item {
    Command(Command),
    Check(Check),
    Radio(Radio),
    Submenu(Submenu),
    Separator,
    /// A group label that takes no press and delivers no write.
    Header(String),
}

/// The items a context menu holds, in drawing order.
pub type Menu = Vec<Item>;

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    fn command(title: &str, id: &str) -> Command {
        Command {
            title: title.to_owned(),
            write: Write {
                id: id.to_owned(),
                scope: BTreeMap::new(),
            },
            icon: None,
            shortcut: None,
            is_enabled: true,
        }
    }

    #[kithara::test]
    fn push_and_from_iter_keep_drawing_order() {
        let rows = [
            Item::Separator,
            Item::Header("Deck".to_owned()),
            Item::Command(command("EQ", "deck.eq.mode")),
            Item::Check(Check {
                command: command("Loop", "deck.loop"),
                is_checked: true,
            }),
        ];
        let mut menu = Menu::new();
        for item in rows.clone() {
            menu.push(item);
        }
        assert_eq!(Menu::from_iter(rows), menu);
        assert_eq!(menu.len(), 4);
        assert!(!menu.is_empty());
    }
}
