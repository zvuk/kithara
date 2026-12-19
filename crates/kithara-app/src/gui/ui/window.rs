use iced::Size;

use super::{cache::DeckLayout, modules::Modules};

pub(in crate::gui) mod consts {
    use super::*;

    /// Window size in logical pixels the app opens at.
    pub(in crate::gui) const WINDOW_SIZE: Size = Size {
        width: 1280.0,
        height: 760.0,
    };

    /// The least window the settings modal stands whole in: its own least
    /// size plus the room a modal keeps from every edge of the window.
    pub(in crate::gui) const SETTINGS_SIZE_MIN: Size = Size {
        width: 360.0 + kithara::ui::MODAL_MARGIN * 2.0,
        height: 320.0 + kithara::ui::MODAL_MARGIN * 2.0,
    };
}

/// What the menu says about the window this app runs: the layout it draws and
/// the size and module count it draws them at.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(in crate::gui) struct WindowState {
    #[field(get(copy), vis = "pub(in crate::gui)")]
    size: Size,
    #[field(get, vis = "pub(in crate::gui)")]
    caption: String,
    #[field(get, vis = "pub(in crate::gui)")]
    title: String,
    #[field(get, vis = "pub(in crate::gui)")]
    chrome_hidden: bool,
}

impl WindowState {
    pub(in crate::gui) fn refresh(&mut self, layout: DeckLayout, modules: &Modules) {
        self.title = format!("WINDOW 1 \u{b7} {}", layout.label());
        self.caption = format!(
            "{} \u{d7} {} \u{b7} {} MOD.",
            self.size.width.round(),
            self.size.height.round(),
            modules.on()
        );
    }

    pub(in crate::gui) const fn set_chrome_hidden(&mut self, hidden: bool) {
        self.chrome_hidden = hidden;
    }

    pub(in crate::gui) const fn set_size(&mut self, size: Size) {
        self.size = size;
    }
}

impl Default for WindowState {
    fn default() -> Self {
        let mut state = Self {
            size: consts::WINDOW_SIZE,
            title: String::new(),
            caption: String::new(),
            chrome_hidden: false,
        };
        state.refresh(DeckLayout::default(), &Modules::default());
        state
    }
}
