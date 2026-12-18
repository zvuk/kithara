use std::collections::BTreeSet;

use kithara::ui::render::{ReadValue, Reads, Scope};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::gui) enum Visibility {
    Shown,
    Off,
    NoRoom,
}

impl Visibility {
    pub(in crate::gui) const fn label(self) -> &'static str {
        match self {
            Self::Shown => "shown",
            Self::Off => "off",
            Self::NoRoom => "no room",
        }
    }
}

/// Panes the menu can switch off. The bar and the decks carry the controls the
/// app cannot run without, so only these three leave the layout.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(in crate::gui) struct Modules {
    off: BTreeSet<&'static str>,
    #[field(get, vis = "pub(in crate::gui)")]
    count: String,
}

impl Modules {
    const ALL: [&'static str; 4] = ["ov", "mix", "lib", "cpu"];

    fn count_label(on: usize) -> String {
        format!("{on} OF {}", Self::ALL.len())
    }

    pub(in crate::gui) fn is_on(&self, module: &str) -> bool {
        Self::key(module).is_some_and(|key| !self.off.contains(key))
    }

    fn key(module: &str) -> Option<&'static str> {
        Self::ALL.into_iter().find(|key| *key == module)
    }

    pub(in crate::gui) fn on(&self) -> usize {
        Self::ALL.len() - self.off.len()
    }

    pub(in crate::gui) fn state(&self, module: &str, placed: bool) -> Visibility {
        if !self.is_on(module) {
            Visibility::Off
        } else if placed {
            Visibility::Shown
        } else {
            Visibility::NoRoom
        }
    }

    pub(in crate::gui) fn toggle(&mut self, module: &str) {
        let Some(key) = Self::key(module) else {
            return;
        };
        if !self.off.remove(key) {
            self.off.insert(key);
        }
        self.count = Self::count_label(self.on());
    }
}

impl Default for Modules {
    fn default() -> Self {
        Self {
            off: BTreeSet::new(),
            count: Self::count_label(Self::ALL.len()),
        }
    }
}

impl Reads for Modules {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let (id, scope) = Scope::split(endpoint);
        (id == "ui.module.hidden")
            .then(|| ReadValue::Bool(!scope.get("module").is_some_and(|module| self.is_on(module))))
    }
}
