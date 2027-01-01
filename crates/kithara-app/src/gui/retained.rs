use std::rc::Rc;

use iced::{Size, window::Id};
use kithara::{
    platform::sync::Arc,
    ui::{
        app,
        app::{App, Config, RunError},
        menu::Menu,
        render::{ContextRequest, Reads, Skin, UiEvent, Walk},
        source::UiConfig,
    },
};
use num_traits::cast::AsPrimitive;

use super::{
    app::Kithara,
    frontend::Boot,
    message::Message,
    reads::ReadRoot,
    ui::{self, window::consts::WINDOW_SIZE},
    update,
};

pub(crate) struct Studio {
    state: Kithara,
    ui_config: UiConfig,
}

impl Studio {
    pub(crate) fn new(boot: Boot) -> Self {
        Self {
            ui_config: boot.ui_config.clone(),
            state: Kithara::mounted(boot, Id::unique()),
        }
    }
}

impl App for Studio {
    fn document(&self) -> &str {
        self.state.ui.package.document(self.state.ui.cache.layout())
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        let root = ReadRoot::new(&self.state);
        with(&Walk::new(&root))
    }

    fn resized(&mut self, width: f32, height: f32) {
        drop(update::update(
            &mut self.state,
            Message::WindowResized(Size::new(width, height)),
        ));
    }

    fn set_waker(&mut self, wake: Arc<dyn Fn() + Send + Sync>) {
        self.state.ui_wake.set_waker(wake);
    }

    fn skin(&self) -> &Skin {
        self.state.ui.package.skin()
    }

    fn tick(&mut self) {
        drop(update::update(&mut self.state, Message::Tick));
    }

    fn turned(&mut self, view: &kithara::ui::view::ViewState) {
        self.state
            .settings
            .stand(crate::gui::settings::node::selected(view));
    }

    fn update(&mut self, event: UiEvent) {
        if matches!(event, UiEvent::Window(_)) {
            return;
        }
        if let Some(message) = ui::translate(&mut self.state, event) {
            drop(update::update(&mut self.state, message));
        }
    }

    fn context_menu(&self, request: &ContextRequest) -> Option<Menu> {
        crate::gui::menu::answer(&self.state, &request.menu, &request.scope)
    }
}

/// Opens the studio window and runs it under the retained host.
///
/// # Errors
/// Returns [`RunError`] if the event loop cannot be built or fails.
pub(crate) fn run(app: Studio) -> Result<(), RunError> {
    let package = Rc::clone(&app.state.ui.package);
    let (size, min_size) = (window_size(), window_min(app.state.ui.window_min()));
    let ui_config = app.ui_config.clone();
    app::run(
        app,
        Config::builder()
            .endpoints(package.registry())
            .resolver(package.resolver())
            .text(package.text())
            .decorations(false)
            .min_size(min_size)
            .settings(&ui_config)
            .title("Kithara - DJ Studio")
            .build(),
        size,
    )
}

pub(crate) fn window_size() -> (u32, u32) {
    (whole(WINDOW_SIZE.width), whole(WINDOW_SIZE.height))
}

fn window_min(min: Size) -> (u32, u32) {
    (whole(min.width), whole(min.height))
}

fn whole(value: f32) -> u32 {
    value.as_()
}

#[cfg(test)]
mod tests {
    use ::kithara::ui::{
        app::Ui,
        render::{ReadValue, Reads},
    };
    use kithara_test_utils::kithara;

    use super::{App, Config, Rc, Skin, ui, ui::package::Package};

    struct Empty {
        package: Rc<Package>,
    }

    impl Reads for Empty {
        fn get(&self, _endpoint: &str) -> Option<ReadValue<'_>> {
            None
        }
    }

    impl App for Empty {
        fn document(&self) -> &str {
            self.package.document(ui::cache::DeckLayout::Dual)
        }

        fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
            with(self)
        }

        fn skin(&self) -> &Skin {
            self.package.skin()
        }

        fn update(&mut self, _event: ::kithara::ui::render::UiEvent) {}
    }

    #[kithara::test]
    fn the_studio_draws_under_the_retained_host() {
        let package = crate::gui::test_fixture::package(None)
            .expect("the app package must answer for both decks");
        let ui_config = crate::gui::menu::prepared(&::kithara::ui::source::UiConfig::default());
        let mut ui = Ui::new(
            Empty {
                package: Rc::clone(&package),
            },
            Config::builder()
                .endpoints(package.registry())
                .resolver(package.resolver())
                .text(package.text())
                .settings(&ui_config)
                .build(),
            (1280, 760),
            1.0,
        )
        .unwrap_or_else(|error| panic!("the studio must mount under the retained host: {error}"));

        let frame = ui
            .render()
            .unwrap_or_else(|error| panic!("the studio must reach a paint pass: {error}"));

        let encoding = frame.scene().encoding();

        assert!(
            !encoding.is_empty(),
            "the retained host mounted the studio and drew nothing"
        );
        assert!(
            !encoding.resources.glyphs.is_empty(),
            "the studio is a page of labelled controls; a scene with no glyphs in it is a \
             background and nothing else"
        );
    }
}

#[cfg(test)]
mod library {
    use ::kithara::ui::{
        app::{App as _, Ui},
        render::ReadValue::Text,
    };
    use kithara_test_utils::kithara;

    use super::{Studio, window_size};
    use crate::{
        gui::test_fixture::{
            self,
            retained::{click, laid, press, studio, studio_with_snapshot, tree_row},
        },
        signal::tests::fixture_deck,
    };

    fn mounted(check: impl FnOnce(&mut Ui<'_, Studio>)) {
        studio(Vec::new(), window_size(), check);
    }

    fn shown(ui: &mut Ui<'_, Studio>) -> Vec<&'static str> {
        ["startup", "explorer"]
            .into_iter()
            .filter(|source| laid(ui, &format!("library/pages/{source}/rows")).is_some())
            .collect()
    }

    fn labels(ui: &Ui<'_, Studio>) -> Vec<String> {
        ui.app()
            .state
            .library
            .tree()
            .iter()
            .map(|row| row.label.to_owned())
            .collect()
    }

    #[kithara::test(native, timeout(Long))]
    fn the_page_on_screen_is_the_selected_sources() {
        mounted(|ui| {
            assert_eq!(shown(ui), ["startup"], "Startup starts selected");

            let explorer = tree_row(ui, 3);
            click(ui, explorer);
            assert_eq!(shown(ui), ["explorer"]);

            let startup = tree_row(ui, 1);
            click(ui, startup);
            assert_eq!(shown(ui), ["startup"]);
        });
    }

    #[kithara::test(native)]
    fn a_plugin_page_stands_when_its_source_is_selected() {
        let (probe, _) = test_fixture::Probe::registered("menu.module.library");
        studio(vec![probe], window_size(), |ui| {
            let page = "library/pages/probe/rows";
            assert!(laid(ui, page).is_none(), "Startup starts selected");

            let label = labels(ui)
                .iter()
                .position(|label| label == "leaf")
                .unwrap_or_else(|| panic!("the plugin is listed: {:?}", labels(ui)));
            let at = tree_row(ui, u8::try_from(label).unwrap_or(u8::MAX));
            click(ui, at);

            assert_eq!(ui.app().state.library.page(), Some("probe"));
            assert!(laid(ui, page).is_some(), "the plugin page stands");
            assert_eq!(shown(ui), Vec::<&str>::new());
        });
    }

    #[kithara::test(native)]
    fn library_followup_section_label_toggles_without_selecting() {
        mounted(|ui| {
            let closed = labels(ui);
            let chevron = tree_row(ui, 0);

            click(ui, chevron);
            assert_eq!(labels(ui).len(), closed.len() - 1);
            assert_eq!(shown(ui), ["startup"]);

            click(ui, chevron);
            assert_eq!(labels(ui), closed);
        });
    }

    #[kithara::test(native)]
    fn signal_path_popover_toggles_per_deck_in_retained_studio() {
        const WIDE_STUDIO: (u32, u32) = (1800, 900);
        let mut engine = crate::engine::EngineSnapshot::unpublished();
        engine.decks = vec![fixture_deck("a", 0, true), fixture_deck("b", 1, false)];
        studio_with_snapshot(Vec::new(), WIDE_STUDIO, engine, |ui| {
            let (cell_a, cell_b) = ("deck-a/signal-path/value", "deck-b/signal-path/value");
            assert!(laid(ui, cell_a).is_some() && laid(ui, cell_b).is_none());
            ui.app().reads(|r| {
                let v = r.get("deck.signal_path.verdict@deck=a");
                let s0 = r.get("deck.signal_path.stage_label@deck=a,stage=0");
                assert!(v == Some(Text("SHARED")) && s0 == Some(Text("Transport & Codec")));
            });
            press(ui, cell_a);
            let head = "deck-a/signal-path/head-label";
            let s5 = "deck-a/signal-path/stage-5/detail";
            assert!(laid(ui, head).is_some() && laid(ui, s5).is_some());
            press(ui, cell_a);
            assert!(laid(ui, head).is_none());
        });
    }
}
