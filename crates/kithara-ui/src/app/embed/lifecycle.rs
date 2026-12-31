use kithara_platform::time::Duration;
use kithara_ui_input::PointerInput;
use masonry::{
    accesskit::{ActionHandler, ActionRequest},
    core::WindowEvent,
    dpi::PhysicalSize,
};

use super::{
    super::pointer::Pointers,
    App, Clock, Config, CustomKinds, MasonryRoot, MasonryState, Published, RunError, Screens, Skin,
    UiEvent, ViewState, WindowCommand,
    mount::{compile_document, frame_ctx, logical_viewport, mount, root_options},
};
use crate::{
    error::UiDocError,
    layout::{GeometryError, Insets},
};

/// One mounted document, driven by whoever owns the window.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct Ui<'config, Application> {
    /// The application this UI is showing.
    #[field(get, vis = "pub")]
    pub(super) app: Application,
    access_tree: bool,
    /// This host's own reading of time, advanced once per frame so a document
    /// bound to it animates without the application having to keep a timer.
    #[field(get(copy), vis = "pub")]
    pub(super) clock: Clock,
    pub(super) unframed: Duration,
    config: Config<'config>,
    pub(super) root: MasonryRoot<Published>,
    pub(super) state: MasonryState,
    pub(super) pointers: Pointers,
    pub(super) size: PhysicalSize<u32>,
    pub(super) screens: Screens,
    doc: crate::source::UiConfig,
    commands: Vec<WindowCommand>,
    pub(super) view: ViewState,
    pub(super) scale: f64,
    pub(super) built_from: (String, Skin),
}

impl<Application: App> ActionHandler for Ui<'_, Application> {
    fn do_action(&mut self, request: ActionRequest) {
        if self.access_tree && !self.root.suspended() {
            match self.root.handle_access_event(request) {
                Ok(()) => self.settle(),
                Err(error) => tracing::error!(%error, "accessibility action"),
            }
        }
    }
}

impl<'config, Application> Ui<'config, Application>
where
    Application: App,
{
    /// Compiles the application's document and mounts it at the given physical
    /// size and display scale.
    ///
    /// # Errors
    /// Returns [`RunError`] when the document does not compile or does not mount.
    pub fn new(
        mut app: Application,
        config: Config<'config>,
        size: (u32, u32),
        scale: f64,
    ) -> Result<Self, RunError> {
        GeometryError::scale(scale)?;
        let size = PhysicalSize::new(size.0, size.1);
        let viewport = logical_viewport(size, scale);
        app.resized(viewport.w, viewport.h);
        let state = MasonryState::default();
        let mut doc = config.settings.cloned().unwrap_or_default();
        doc.art_backend = crate::render::ArtBackend::Vello;
        doc.custom_kinds = config
            .kinds
            .map_or_else(Default::default, CustomKinds::names);
        let clock = Clock::default();
        let view = ViewState::default();
        let built_from = (app.document().to_owned(), app.skin().clone());
        let ui = compile_document(&built_from, &config, &doc, &view)?;
        let root = mount(
            &app,
            &config,
            &state,
            (&ui, &built_from.1),
            root_options(size, scale),
            clock,
            &view,
        )?;
        let screens = Screens::new(doc.screen_cache, ui);
        Ok(Self {
            built_from,
            app,
            clock,
            config,
            doc,
            root,
            scale,
            screens,
            size,
            state,
            view,
            unframed: Duration::ZERO,
            access_tree: false,
            commands: Vec::new(),
            pointers: Pointers::default(),
        })
    }

    /// Tells the UI how big its rectangle is now, in physical pixels.
    pub fn resize(&mut self, size: (u32, u32), scale: f64) {
        if let Err(error) = self.try_resize(size, scale) {
            tracing::error!(%error,"surface resize");
        }
    }

    /// Enables or disables `AccessKit` updates on rendered frames.
    ///
    /// # Errors
    /// Returns a host error if the window event fails.
    pub fn set_access_tree(&mut self, enabled: bool) -> Result<(), RunError> {
        let event = if enabled {
            WindowEvent::EnableAccessTree
        } else {
            WindowEvent::DisableAccessTree
        };
        self.root
            .handle_window_event(event)
            .map_err(|error| RunError::Host(error.to_string()))?;
        self.access_tree = enabled;
        Ok(())
    }

    /// Applies logical safe-area and keyboard insets to the design.
    ///
    /// # Errors
    /// Reports invalid geometry or a failed host update.
    pub fn set_insets(&mut self, safe_area: Insets, keyboard: Insets) -> Result<(), RunError> {
        self.root.set_insets(safe_area, keyboard)?;
        self.settle();
        Ok(())
    }

    /// Takes what the document asked its window to do since the last call. A
    /// document that draws its own title bar asks to be dragged, minimised,
    /// maximised, or closed this way. A host with no window can ignore it.
    pub fn take_window_commands(&mut self) -> Vec<WindowCommand> {
        std::mem::take(&mut self.commands)
    }

    /// Replaces physical surface bounds and pixel scale.
    ///
    /// # Errors
    /// Rejects invalid geometry before it reaches layout.
    pub fn try_resize(&mut self, size: (u32, u32), scale: f64) -> Result<(), RunError> {
        let size = PhysicalSize::new(size.0, size.1);
        self.root.resize(size, scale)?;
        self.size = size;
        self.scale = scale;
        let viewport = logical_viewport(size, scale);
        self.app.resized(viewport.w, viewport.h);
        self.settle();
        let ui = self.screens.shown();
        ui.views().dismiss_unplaced(&mut self.view, |view| {
            self.app.reads(|reads| {
                frame_ctx(
                    ui,
                    reads,
                    view,
                    self.app.skin(),
                    &self.config,
                    self.clock,
                    viewport,
                )
                .modules_at(viewport)
            })
        });
        self.refresh();
        Ok(())
    }
}

impl<Application> Ui<'_, Application>
where
    Application: App,
{
    fn apply_actions(&mut self) -> bool {
        let actions = self.root.take_actions();
        let acted = !actions.is_empty();
        for published in actions {
            let Self {
                app, screens, view, ..
            } = self;
            let Some(event) =
                app.reads(|reads| screens.shown().views().settle(published, reads, view))
            else {
                continue;
            };
            if let UiEvent::Window(command) = event {
                if command.takes_pointer() {
                    self.scroll_pointer(PointerInput::cancel_every());
                    self.lose_pointer();
                }
                self.commands.push(command);
            }
            self.app.update(event);
        }
        acted
    }

    fn install(&mut self, mut next: MasonryRoot<Published>) -> Result<(), RunError> {
        next.handle_window_event(WindowEvent::Resize(self.size))
            .map_err(|error| RunError::Host(error.to_string()))?;
        next.press_time(self.clock.elapsed);
        self.root.replace_with(next)?;
        Ok(())
    }

    fn retire_pointer(&mut self) -> Result<(), RunError> {
        self.root.retire_presses();
        self.pointers.retire();
        self.root.cancel_contact()?;
        self.apply_actions();
        Ok(())
    }

    fn mount_shown(&mut self) -> Result<(), RunError> {
        self.retire_pointer()?;
        self.state.remember_axes(&self.state, self.root.root());
        self.view.retain(self.screens.shown().views().named());
        self.app.turned(&self.view);
        let next = mount(
            &self.app,
            &self.config,
            &self.state,
            (self.screens.shown(), &self.built_from.1),
            root_options(self.size, self.scale),
            self.clock,
            &self.view,
        )?;
        self.install(next)?;
        self.restore_access_tree()
    }

    pub(super) fn refresh(&mut self) {
        let viewport = logical_viewport(self.size, self.scale);
        self.app.reads(|reads| {
            self.root.refresh_settled(frame_ctx(
                self.screens.shown(),
                reads,
                &self.view,
                &self.built_from.1,
                &self.config,
                self.clock,
                viewport,
            ));
        });
    }

    fn remount(&mut self) -> Result<(), RunError> {
        let proposed = (self.app.document().to_owned(), self.app.skin().clone());
        let ui = compile_document(&proposed, &self.config, &self.doc, &self.view)?;
        let mut view = self.view.clone();
        view.retain(ui.views().named());
        let state = self.state.for_remount();
        state.remember_axes(&self.state, self.root.root());
        let next = mount(
            &self.app,
            &self.config,
            &state,
            (&ui, &proposed.1),
            root_options(self.size, self.scale),
            self.clock,
            &view,
        )?;
        self.retire_pointer()?;
        self.install(next)?;
        self.screens.reset(ui);
        self.built_from = proposed;
        self.view = view;
        self.state = state;
        self.restore_access_tree()
    }

    fn restore_access_tree(&mut self) -> Result<(), RunError> {
        if self.access_tree {
            self.set_access_tree(true)?;
        }
        Ok(())
    }

    /// Turns one flag the screen keeps for itself, and shows what that changed.
    ///
    /// A flag turned here comes from the application rather than from a press.
    /// A harness uses that to open the surface a page is about before it
    /// photographs the page. The name is checked against what the shown screen
    /// names, so a state no document wrote leaves the screen where it is.
    ///
    /// # Errors
    /// Returns [`UiDocError::UnknownState`] when the shown screen names no such
    /// state, and whatever compiling the screen it does show fails with.
    pub fn set(&mut self, state: &str, set: crate::module::ViewSet) -> Result<(), RunError> {
        if !self.screens.shown().views().named().contains(state) {
            return Err(UiDocError::UnknownState {
                origin: crate::ids::SourceUri(self.built_from.0.clone()),
                id: state.to_owned(),
            }
            .into());
        }
        if !self.view.set(state, set) {
            return Ok(());
        }
        if self.turn()? {
            return Ok(());
        }
        self.mount_shown()
    }

    /// Hands the application what the document published, then shows the new
    /// state.
    ///
    /// Showing re-reads the mounted document's endpoints in place. Rebuilding
    /// the widget tree would discard the gesture in progress, the pointer
    /// capture that feeds it, and the clicks a double click is made of. The tree
    /// is rebuilt only for another document or another skin, the cases where its
    /// shape changed, and only then is the document compiled again. A knob
    /// publishes an action per step, and compiling the page for each costs more
    /// than drawing it. A turn can happen with nothing published, so every call
    /// looks for one, not only the call after an action.
    pub(super) fn settle(&mut self) {
        loop {
            let acted = self.apply_actions();
            if self.sync_document() || !acted {
                break;
            }
            match self.turn() {
                Ok(false) => self.refresh(),
                Ok(true) => break,
                Err(error) => {
                    tracing::error!(%error, "page did not follow the state that turns it");
                    break;
                }
            }
        }
        if self.root.take_pointer_reset() {
            self.pointers.retire();
        }
        self.app.turned(&self.view);
    }

    pub(super) fn sync_document(&mut self) -> bool {
        if self.app.document() == self.built_from.0
            && self.app.skin().same_revision(&self.built_from.1)
        {
            return false;
        }
        if let Err(error) = self.remount() {
            tracing::error!(%error, "document did not follow its application");
        }
        true
    }

    /// Stands the screen's own state at one page, and shows that page.
    ///
    /// A page named here comes from the application rather than from a document.
    /// The host checks it against what the shown screen offers before anything
    /// moves. A name no screen offers leaves the screen where it is.
    ///
    /// # Errors
    /// Returns [`UiDocError::UnknownPage`] when the shown screen turns no such
    /// state. The same error returns when that state turns between pages that
    /// do not include `page`. It also returns whatever compiling the offered
    /// page fails with.
    pub fn stand(&mut self, state: &str, page: &str) -> Result<(), RunError> {
        let views = self.screens.shown().views();
        if !views
            .pages()
            .get(state)
            .is_some_and(|at| at.offered.contains(page))
        {
            return Err(UiDocError::UnknownPage {
                origin: crate::ids::SourceUri(self.built_from.0.clone()),
                id: state.to_owned(),
                page: page.to_owned(),
                path: String::new(),
            }
            .into());
        }
        self.view.stand(state, page);
        self.turn().map(|_| ())
    }

    fn turn(&mut self) -> Result<bool, RunError> {
        let Self {
            built_from,
            config,
            doc,
            screens,
            view,
            ..
        } = self;
        if !screens.show(view, || compile_document(built_from, config, doc, view))? {
            return Ok(false);
        }
        self.mount_shown().map(|()| true)
    }

    /// The state the shown screen keeps for itself.
    ///
    /// An application can read what a document turned for itself without
    /// having declared, answered, or been asked for any of it.
    #[must_use]
    pub const fn view(&self) -> &ViewState {
        &self.view
    }
}
