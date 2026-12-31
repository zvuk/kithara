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

/// The state of each pane, in the order of [`Modules::ALL`].
pub(in crate::gui) type States = [Visibility; Modules::ALL.len()];

/// Panes the menu can switch off. The bar and the decks carry the controls the
/// app cannot run without, so only these leave the layout.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(in crate::gui) struct Modules {
    off: BTreeSet<&'static str>,
    requested: &'static str,
    #[field(get, vis = "pub(in crate::gui)")]
    count: String,
}

impl Modules {
    pub(in crate::gui) const ALL: [&'static str; 5] = ["ov", "mix", "lib", "cpu", "master"];
    /// The members of the overview band, in the order of its tabs.
    const BAND: [&'static str; 2] = ["ov", "master"];

    fn count_label(on: usize) -> String {
        format!("{on} OF {}", Self::ALL.len())
    }

    /// The member the band shows while MASTER has room: the requested tab, or
    /// MASTER when the overview is off.
    pub(in crate::gui) fn front(&self) -> &'static str {
        if self.is_on(Self::BAND[0]) {
            self.requested
        } else {
            Self::BAND[1]
        }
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

    pub(in crate::gui) fn request_front(&mut self, module: &str) {
        if let Some(member) = Self::BAND.into_iter().find(|member| *member == module) {
            self.requested = member;
        }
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
            requested: Self::BAND[0],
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
