use kithara_platform::time::Duration;
use kithara_ui_draw::Pt;
use masonry::{
    app::RenderRootSignal,
    core::{CursorIcon, Handled, PointerEvent, TextEvent, WindowEvent},
};

use super::{App, Ctx, Ui, UiEvent, mount::logical_viewport};
use crate::{
    interact::{Input, MOUSE, PointerInput, PointerPhase, masonry::masonry_text_event, mouse},
    masonry::retained::pointer_at,
    render::{OsFileEvent, ScrollPosition},
};

impl<'config, Application> Ui<'config, Application>
where
    Application: App,
{
    pub(crate) fn advance_input(&mut self, elapsed: Duration) {
        self.unframed = self.unframed.saturating_add(elapsed);
        self.clock.elapsed = self.clock.elapsed.saturating_add(elapsed);
        self.press_batch(false);
        self.advance_scroll(elapsed);
        self.settle();
    }

    fn advance_scroll(&mut self, elapsed: Duration) {
        if let Err(error) = self.root.scroll_frame(elapsed, false) {
            tracing::error!(%error, "scroll frame");
        }
    }

    /// Tells the document that its window lost the focus.
    pub fn blur(&mut self) {
        self.state.context.surface.borrow_mut().session.focused = false;
        self.close_context();
        self.text(TextEvent::WindowFocusChange(false));
        self.lose_pointer();
        self.settle();
    }

    /// Restores document focus after the window becomes active.
    pub fn focus(&mut self) {
        self.state.context.surface.borrow_mut().session.focused = true;
        self.text(TextEvent::WindowFocusChange(true));
        self.sync_context();
        self.restore_context_focus();
        self.settle();
    }

    /// The instance of the module that takes drops and contains `at`.
    ///
    /// A missing pointer, or a point over ordinary content, names nothing.
    #[must_use]
    pub fn drop_zone_at(&self, at: Option<Pt>) -> Option<String> {
        let mut pt = at?;
        let mut viewport = logical_viewport(self.size, self.scale);
        if let Some(design) = self.root.design() {
            pt = design.fit?.local(pt)?;
            (viewport.w, viewport.h) = design.viewport.design_size;
        }
        let compiled = self.screens.shown();
        self.app.reads(|reads| {
            let ctx = Ctx::new(
                compiled,
                reads,
                &self.view,
                self.built_from.1.document(),
                self.clock,
            );
            ctx.drop_zone_at(viewport, pt).map(str::to_owned)
        })
    }

    /// Advances one frame's worth of animation.
    ///
    /// Advances the clock before ticking the app, so what this frame draws reflects the time this
    /// frame stands at rather than the previous one.
    pub fn frame(&mut self, elapsed: Duration) {
        self.frame_with_input(elapsed, []);
    }

    /// Processes a batch at the end of the frame interval.
    /// Motion precedes a hold at the same timestamp. Earlier deadlines fire first.
    pub fn frame_with_input<'event, I>(&mut self, elapsed: Duration, inputs: I)
    where
        I: IntoIterator<Item = Input<'event>>,
    {
        self.clock = self.clock.advance(elapsed);
        let frame_elapsed = std::mem::take(&mut self.unframed).saturating_add(elapsed);
        self.presentation.advance(self.clock.elapsed);
        self.press_batch(false);
        self.app.tick();
        self.refresh();
        self.advance_scroll(elapsed);
        for input in inputs {
            self.handle_input(input);
        }
        if let Err(error) = self.root.scroll_frame(Duration::ZERO, true).and_then(|()| {
            self.root
                .forward_window_event(WindowEvent::AnimFrame(frame_elapsed))
        }) {
            tracing::error!(%error, "masonry frame");
        }
        self.press_batch(true);
        self.settle();
    }

    /// Feeds one neutral input event in. Whatever the document publishes in
    /// response is applied to the application before this returns.
    pub fn input(&mut self, input: Input<'_>) -> Handled {
        self.press_batch(false);
        let handled = self.handle_input(input);
        self.press_batch(true);
        handled
    }

    fn handle_input(&mut self, input: Input<'_>) -> Handled {
        if self.root.suspended() {
            return Handled::No;
        }
        self.state.context.surface.borrow_mut().session.focused = true;
        self.restore_context_focus();
        if self.context_input(input) {
            self.settle();
            return Handled::Yes;
        }
        if matches!(input,Input::Pointer(p) if p==PointerInput::cancel_every()) {
            self.root.retire_presses();
        }
        if self.root.take_pointer_reset() {
            self.pointers.retire();
        }
        if let Input::Pointer(pointer) = input
            && pointer.presses_primary()
            && let Some(at) = pointer.at
        {
            self.presentation.hover(at);
        }
        let handled = match input {
            Input::Pointer(pointer) if self.pointers.picker_press(pointer) => self
                .root
                .handle_picker_press(pointer)
                .unwrap_or_else(|error| {
                    tracing::error!(%error, "picker press");
                    Handled::Yes
                }),
            Input::Pointer(pointer) if self.scroll_pointer(pointer) => {
                if pointer.id == MOUSE {
                    self.pointers.locate(pointer, self.scale);
                }
                Handled::Yes
            }
            Input::Pointer(p) => {
                let route = self.presentation.pointer(p, |at| self.root.claim_layer(at));
                self.retire_layers();
                if !route {
                    Handled::Yes
                } else if let Some(event) = self.pointers.event(p, self.scale) {
                    self.presentation.admitted(p);
                    self.pointer_input(event)
                } else {
                    Handled::No
                }
            }
            Input::Wheel(scroll) => {
                let event = self.pointers.wheel(scroll, self.scale);
                let motion = mouse(PointerPhase::Move, pointer_at(&event));
                self.presentation
                    .pointer(motion, |at| self.root.claim_layer(at));
                self.pointer_input(event)
            }
            Input::KeyPressed { .. }
            | Input::KeyReleased { .. }
            | Input::InputMethod(_)
            | Input::ModifiersChanged(_) => {
                masonry_text_event(input).map_or(Handled::No, |event| self.text(event))
            }
        };
        self.settle();
        handled
    }

    /// Ends the gesture under way, because its pointer can lift where the
    /// document cannot see.
    pub(super) fn lose_pointer(&mut self) {
        self.presentation.reset_contacts();
        let lost = PointerInput::cancel_every();
        if let Some(event) = self.pointers.event(lost, self.scale) {
            self.pointer_input(event);
        }
    }

    #[must_use]
    pub fn needs_frame(&self) -> bool {
        self.presentation.needs_frame()
            || self.root.needs_frame()
            || self.state.context.is_open()
            || self.state.context.deadline().is_some()
    }

    /// Lights the drop zone under an OS file drag and hands the event to the application.
    pub fn os_file(&mut self, event: OsFileEvent) {
        match &event {
            OsFileEvent::Hovered { at, .. } => {
                let zone = self.drop_zone_at(*at);
                self.root
                    .light_zones(zone.as_deref().map(|z| format!("{z}/drop")).as_deref());
            }
            OsFileEvent::HoverLeft | OsFileEvent::Dropped { .. } => {
                self.root.light_zones(None);
            }
        }
        self.app.update(UiEvent::OsFile(event));
    }

    fn pointer_input(&mut self, event: PointerEvent) -> Handled {
        self.root
            .handle_pointer_event(event)
            .unwrap_or_else(|error| {
                tracing::error!(%error, "masonry pointer");
                Handled::Yes
            })
    }

    fn press_batch(&mut self, inclusive: bool) {
        self.context_tick(inclusive);
        while self.root.fire_due(self.clock.elapsed, inclusive) {
            self.settle();
        }
    }

    pub(super) fn retire_layers(&mut self) {
        let lead = &mut self.pointers.lead;
        if self.presentation.release_retired(lead).is_some() {
            self.root.cancel_for_layout();
            self.root.take_pointer_reset();
        }
    }

    pub(super) fn scroll_pointer(&mut self, pointer: PointerInput) -> bool {
        self.root.scroll_pointer(pointer).unwrap_or_else(|error| {
            tracing::error!(%error, "scroll pointer");
            true
        })
    }

    fn text(&mut self, event: TextEvent) -> Handled {
        let held = self.root.root().pointer_capture_target().is_some();
        let handled = self.root.handle_text_event(event).unwrap_or_else(|error| {
            tracing::error!(%error, "masonry text");
            Handled::Yes
        });
        if held && self.root.root().pointer_capture_target().is_none() {
            self.pointers.retire();
        }
        handled
    }

    pub(crate) fn timestamp_input(&self, since_frame: Duration) -> bool {
        let pending = self.presentation.needs_frame();
        self.presentation
            .advance(self.clock.elapsed.saturating_add(since_frame));
        !pending && self.presentation.needs_frame()
    }

    delegate::delegate! {
        to self.root {
            /// Acknowledge both the widget tree and the displayed layers.
            #[expr({
                let pending = $ | self.presentation.complete_frame();
                self.retire_layers();
                pending
            })]
            pub fn complete_frame(&mut self) -> bool;
            /// Whether the widget holding the keyboard takes text input, so a
            /// paste the window reads belongs to it.
            pub fn editing_text(&self) -> bool;
            /// Takes requests for IME, clipboard and other external host actions.
            pub fn take_platform_signals(&mut self) -> Vec<RenderRootSignal>;

            /// Returns an aligned viewport's current position in logical points.
            pub fn scroll_position(&self, path: &str) -> Option<ScrollPosition>;
            /// Takes the cursor the document last asked its window to show.
            ///
            /// A host that owns a window applies it; a host without one can
            /// drop it, but takes it either way so the queue stays bounded.
            pub fn take_cursor(&mut self) -> Option<CursorIcon>;
        }
    }
}
