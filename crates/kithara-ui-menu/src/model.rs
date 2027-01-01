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

/// One item that delivers a write when it is chosen.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Command {
    pub title: String,
    pub write: Write,
    pub icon: Option<IconId>,
    pub shortcut: Option<Shortcut>,
    pub enabled: bool,
}

/// One item that shows a check mark and delivers a write.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Check {
    pub command: Command,
    pub checked: bool,
}

/// One item of a group where one choice is selected.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Radio {
    pub command: Command,
    pub selected: bool,
}

/// One item that opens another menu.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Submenu {
    pub title: String,
    pub icon: Option<IconId>,
    pub enabled: bool,
    pub menu: Menu,
}

/// One row of a menu.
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
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Menu {
    items: Vec<Item>,
}

impl Menu {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            items: Vec::<Item>::new(),
        }
    }

    pub fn push(&mut self, item: Item) {
        self.items.push(item);
    }

    #[must_use]
    pub fn items(&self) -> &[Item] {
        &self.items
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

impl FromIterator<Item> for Menu {
    fn from_iter<T: IntoIterator<Item = Item>>(iter: T) -> Self {
        Self {
            items: iter.into_iter().collect(),
        }
    }
}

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
            enabled: true,
        }
    }

    #[kithara::test]
    fn push_and_from_iter_keep_drawing_order() {
        let rows = [
            Item::Separator,
            Item::Header("Deck".to_owned()),
            Item::Command(command("EQ", "deck.eq.mode")),
        ];
        let mut menu = Menu::new();
        for item in rows.clone() {
            menu.push(item);
        }
        assert_eq!(Menu::from_iter(rows), menu);
        assert_eq!(menu.len(), 3);
        assert!(!menu.is_empty());
    }

    #[kithara::test]
    fn every_item_kind_clones_equal() {
        let item = Item::Check(Check {
            command: command("Loop", "deck.loop"),
            checked: true,
        });
        assert_eq!(item.clone(), item);
        assert_eq!(Item::Separator.clone(), Item::Separator);
    }
}
