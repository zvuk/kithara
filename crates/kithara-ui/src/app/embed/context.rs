use kithara_platform::time::Duration;
use masonry::core::WidgetId;

use super::{App, Ctx, Ui, UiEvent, mount::logical_viewport};
use crate::{
    hosts::{
        context::{Drive, Snapshot, surviving_key},
        menu::MenuOutcome,
    },
    interact::Input,
    render::{ContextRequest, WriteValue},
};

impl<Application: App> Ui<'_, Application> {
    pub(super) fn sync_context(&mut self) {
        let mut viewport = logical_viewport(self.size, self.scale);
        let fit = self.root.design().and_then(|d| d.fit);
        if let Some(design) = self.root.design() {
            (viewport.w, viewport.h) = design.viewport.design_size;
        }
        let snapshot = self.app.reads(|reads| {
            let ctx = Ctx::new(
                self.screens.shown(),
                reads,
                &self.view,
                self.built_from.1.document(),
                self.clock,
            );
            Snapshot {
                clock: self.clock,
                zones: ctx.context_zones_scrolled(viewport, |path| self.state.scroll_offset(path)),
                viewport,
                #[cfg(feature = "iced")]
                open: None,
            }
        });
        self.state.context.surface.borrow_mut().fit = fit;
        let valid = self.state.context.surface.borrow_mut().sync(snapshot);
        if !valid {
            self.close_context();
        }
        self.state
            .context
            .surface
            .borrow_mut()
            .layout(&self.built_from.1);
    }

    pub(super) fn context_input(&mut self, input: Input<'_>) -> bool {
        self.sync_context();
        let focused = self.root.focused_path().or_else(|| {
            self.root
                .root()
                .focused_widget()
                .and_then(|id| self.state.path_for(id))
        });
        let input = match input {
            Input::Pointer(mut p) => {
                if let Some(fit) = self.root.design().and_then(|d| d.fit) {
                    p.at = p.at.and_then(|at| fit.local(at));
                }
                Input::Pointer(p)
            }
            other => other,
        };
        let (drive, outcome) = self
            .state
            .context
            .surface
            .borrow_mut()
            .input(input, focused.as_deref());
        if let Some(outcome) = outcome {
            match outcome {
                MenuOutcome::Choose(write) => {
                    self.sync_context();
                    let valid = {
                        let inner = self.state.context.surface.borrow();
                        inner.open.as_ref().is_some_and(|open| {
                            inner.session.accepts(&open.request, &inner.snapshot)
                        })
                    };
                    if valid {
                        self.app.update(UiEvent::Write {
                            key: crate::expand::scoped_key(&write.id, &write.scope),
                            value: WriteValue::Trigger,
                        });
                    }
                    self.close_context();
                }
                MenuOutcome::Dismiss => self.close_context(),
                MenuOutcome::Idle => {}
            }
        }
        match drive {
            Drive::Open(request) => self.open_context(request),
            Drive::Close => self.close_context(),
            Drive::Pass => return false,
            Drive::Capture => {}
        }
        self.root.paint_context(self.state.context.layer.get());
        true
    }

    pub(super) fn context_tick(&mut self, inclusive: bool) {
        self.sync_context();
        let request = self.state.context.surface.borrow_mut().drain(inclusive);
        if let Some(request) = request {
            self.lose_pointer();
            self.open_context(request);
        }
        self.restore_context_focus();
    }

    fn open_context(&mut self, request: ContextRequest) {
        if self.state.context.surface.borrow_mut().dismiss() {
            self.app.update(UiEvent::ContextClosed);
        }
        self.app.update(UiEvent::Context(request.clone()));
        if let Some(menu) = self.app.context_menu(&request).filter(|m| !m.is_empty()) {
            self.sync_context();
            let mut surface = self.state.context.surface.borrow_mut();
            surface.show(request, menu);
            surface.layout(&self.built_from.1);
            drop(surface);
            self.root.paint_context(self.state.context.layer.get());
        } else {
            self.close_context();
        }
    }

    pub(super) fn close_context(&mut self) {
        if self.state.context.surface.borrow_mut().close() {
            self.app.update(UiEvent::ContextClosed);
        }
        self.refresh();
        self.sync_context();
        self.root.paint_context(self.state.context.layer.get());
        self.restore_context_focus();
    }

    pub(super) fn restore_context_focus(&mut self) {
        let request = {
            let mut inner = self.state.context.surface.borrow_mut();
            if inner.session.pending() || !inner.session.focused {
                return;
            }
            inner.session.restore.take()
        };
        if let Some(request) = request {
            let snapshot = self.state.context.surface.borrow().snapshot.clone();
            let key = surviving_key(&request, &snapshot, |path| self.focus_id(path).is_some());
            let id = key.as_deref().and_then(|key| self.focus_id(key));
            self.root.focus_widget(id, key.as_deref());
        }
    }

    fn focus_id(&self, key: &str) -> Option<WidgetId> {
        self.state.focusable_id(self.root.root(), key)
    }

    /// Earliest pending gesture in elapsed UI time.
    #[must_use]
    pub fn next_press_deadline(&self) -> Option<Duration> {
        self.root
            .next_press_deadline()
            .into_iter()
            .chain(self.state.context.surface.borrow().session.deadline())
            .min()
    }
}
