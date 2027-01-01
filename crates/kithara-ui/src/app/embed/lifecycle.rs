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
    compile::CompiledUi,
    error::UiDocError,
    layout::{GeometryError, Insets},
    render::presentation::{AdmissionError, Presentation, Rejected},
};

#[derive(Clone, Copy)]
enum Refresh {
    Frame,
    Resize,
    View,
}

/// One mounted document, driven by whoever owns the window.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct Ui<'config, Application> {
    /// The application this UI is showing.
    #[field(get, vis = "pub")]
    pub(super) app: Application,
    pub(in crate::app) presentation: Presentation,
    rejection: Option<Rejected>,
    failed: Option<(String, u64)>,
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
        let ui = compile_document(&built_from, &config, &doc, &view, app.transition())?;
        let presentation = Presentation::new();
        let root = mount(
            &app,
            &config,
            &state,
            (&ui, &built_from.1),
            root_options(size, scale),
            clock,
            (&view, &presentation, app.transition()),
        )?;
        let screens = Screens::new(doc.screen_cache, ui);
        Ok(Self {
            presentation,
            rejection: None,
            failed: None,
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
        GeometryError::scale(scale)?;
        let old = (self.size, self.scale);
        self.size = PhysicalSize::new(size.0, size.1);
        self.scale = scale;
        let viewport = logical_viewport(self.size, scale);
        self.app.resized(viewport.w, viewport.h);
        if let Err(error) = self.refresh_at(Refresh::Resize) {
            (self.size, self.scale) = old;
            let viewport = logical_viewport(self.size, self.scale);
            self.app.resized(viewport.w, viewport.h);
            return Err(error);
        }
        self.settle();
        let ui = self.screens.shown();
        ui.views().dismiss_unplaced(&mut self.view, |view| {
            self.app.reads(|reads| {
                frame_ctx(
                    ui,
                    reads,
                    view,
                    &self.built_from.1,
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

    fn bind(&mut self, ui: &CompiledUi, skin: &Skin) -> Result<(), RunError> {
        let presentation = self.presentation.replacement();
        let mut view = self.view.clone();
        view.retain(ui.views().named());
        let state = self.state.for_remount();
        state.remember_axes(&self.state, self.root.root());
        let options = root_options(self.size, self.scale);
        let stage = (&view, &presentation, self.rule());
        let (app, config) = (&self.app, &self.config);
        let mut next = mount(app, config, &state, (ui, skin), options, self.clock, stage)?;
        next.handle_window_event(WindowEvent::Resize(self.size))?;
        next.press_time(self.clock.elapsed);
        if self.access_tree {
            std::mem::swap(&mut self.root, &mut next);
            let access = self.set_access_tree(true);
            std::mem::swap(&mut self.root, &mut next);
            access?;
        }
        let keep = self.rule().is_some() || (ui.has_layers && !self.replaced());
        let transfer = keep.then_some((&self.state, &state));
        self.root.replace_with(next, transfer)?;
        if self.root.take_pointer_reset() || !keep {
            self.pointers.retire();
        }
        self.presentation = presentation;
        self.retire_layers();
        self.view = view;
        self.state = state;
        Ok(())
    }

    fn change(&mut self, old: ViewState) -> Result<(), RunError> {
        self.turn().inspect_err(|_| self.view = old)?;
        self.settle();
        Ok(())
    }

    fn compile(&self, source: &(String, Skin)) -> Result<CompiledUi, RunError> {
        compile_document(source, &self.config, &self.doc, &self.view, self.rule())
    }

    /// Earliest delayed start on the UI clock.
    #[must_use]
    pub fn next_transition_deadline(&self) -> Option<Duration> {
        self.presentation.next_deadline()
    }

    pub(super) fn refresh(&mut self) {
        if let Err(error) = self.refresh_at(Refresh::Frame) {
            self.reject(error);
        }
    }

    fn refresh_at(&mut self, cause: Refresh) -> Result<(), RunError> {
        let failed = self.rejected();
        if !failed {
            self.failed = None;
            if !matches!(cause, Refresh::View) && self.replaced() {
                return self.remount();
            }
        }
        let ui = self.screens.shown();
        let viewport = logical_viewport(self.size, self.scale);
        let remount = self.app.reads(|reads| {
            let (skin, config) = (&self.built_from.1, &self.config);
            let mut ctx = frame_ctx(ui, reads, &self.view, skin, config, self.clock, viewport);
            let rule = self.app.transition().filter(|_| !failed);
            let candidate = (ui.has_layers || rule.is_some() || !self.presentation.matches(""))
                .then(|| self.presentation.candidate());
            if let Some(p) = &candidate {
                let live = failed.then(|| p.active_rule()).flatten();
                p.admit(&ui.root, ctx, self.doc.art_backend, rule.or(live.as_ref()))
                    .map_err(Box::new)?;
                if self.presentation.needs_mount(p) {
                    return Ok(true);
                }
            }
            ctx.presentation = Some(candidate.as_ref().unwrap_or(&self.presentation));
            let poses = crate::masonry::poses::placements(ctx)?;
            if matches!(cause, Refresh::Resize) {
                self.root.resize(self.size, self.scale)?;
            }
            self.root.refresh_placed(ctx, &poses);
            if let Some(p) = &candidate {
                self.presentation.commit(p);
            }
            Ok::<_, RunError>(false)
        })?;
        if remount {
            self.bind(&ui.clone(), &self.built_from.1.clone())?;
        }
        self.retire_layers();
        Ok(())
    }

    fn reject(&mut self, error: RunError) {
        let rule = self.app.transition();
        self.failed = rule.map(|rule| (rule.scope.clone(), rule.revision));
        self.rejection = Some(match error {
            RunError::Transition(rejected) => *rejected,
            RunError::Document(e) => Rejected::new(rule, Box::new(e)),
            RunError::Geometry(e) => Rejected::new(rule, e),
            RunError::Host(reason) => Rejected::new(rule, AdmissionError::Mount { reason }),
        });
    }

    fn rejected(&self) -> bool {
        let failed = self.failed.as_ref().zip(self.app.transition());
        failed.is_some_and(|((scope, revision), r)| r.scope == *scope && r.revision == *revision)
    }

    fn remount(&mut self) -> Result<(), RunError> {
        let proposed = (self.app.document().to_owned(), self.app.skin().clone());
        let ui = self.compile(&proposed)?;
        self.bind(&ui, &proposed.1)?;
        self.screens.reset(ui);
        self.built_from = proposed;
        Ok(())
    }

    fn replaced(&self) -> bool {
        self.app.document() != self.built_from.0
            || !self.app.skin().same_revision(&self.built_from.1)
    }

    fn rule(&self) -> Option<&crate::render::presentation::Transition> {
        self.app.transition().filter(|_| !self.rejected())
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
        let old = self.view.clone();
        if !self.view.set(state, set) {
            return Ok(());
        }
        self.change(old)
    }

    fn settle_action(&mut self) -> Result<bool, RunError> {
        let old = self.view.clone();
        let acted = self.apply_actions();
        let result = if !self.rejected() && self.replaced() {
            self.remount()
        } else if acted {
            self.turn()
        } else {
            return Ok(false);
        };
        result.inspect_err(|_| self.view = old)?;
        Ok(true)
    }

    /// Apply source actions even when the last candidate failed.
    pub(super) fn settle(&mut self) {
        loop {
            match self.settle_action() {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => return self.reject(error),
            }
        }
        if self.root.take_pointer_reset() {
            self.pointers.retire();
        }
        self.app.turned(&self.view);
        self.sync_context();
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
        let old = self.view.clone();
        self.view.stand(state, page);
        self.change(old)
    }

    /// Takes the last rejection from an infallible event.
    pub fn take_transition_error(&mut self) -> Option<Rejected> {
        self.rejection.take()
    }

    fn turn(&mut self) -> Result<(), RunError> {
        let shown = self.screens.shown();
        let ui = match self.screens.candidate(&self.view) {
            Some(ui) if std::ptr::eq(ui, shown) => return self.refresh_at(Refresh::View),
            Some(ui) => ui.clone(),
            None => self.compile(&self.built_from)?,
        };
        self.bind(&ui, &self.built_from.1.clone())?;
        self.screens.show(&self.view, || Ok(ui)).map(|_| ())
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
