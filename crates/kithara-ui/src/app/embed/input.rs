use kithara_platform::time::Duration;
use kithara_ui_draw::Pt;
use masonry::{
    app::RenderRootSignal,
    core::{CursorIcon, Handled, PointerEvent, TextEvent, WindowEvent},
};

use super::{App, Ctx, Ui, UiEvent, mount::logical_viewport};
use crate::{
    interact::{Input, MOUSE, PointerInput, masonry::masonry_text_event},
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
        self.text(TextEvent::WindowFocusChange(false));
        self.lose_pointer();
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
        self.press_batch(false);
        self.app.tick();
        if !self.sync_document() {
            self.refresh();
        }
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
        if matches!(input,Input::Pointer(p) if p==PointerInput::cancel_every()) {
            self.root.retire_presses();
        }
        if self.root.take_pointer_reset() {
            self.pointers.retire();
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
            Input::Pointer(pointer) => self
                .pointers
                .event(pointer, self.scale)
                .map_or(Handled::No, |event| self.pointer_input(event)),
            Input::Wheel(scroll) => self.pointer_input(self.pointers.wheel(scroll, self.scale)),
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
        let lost = PointerInput::cancel_every();
        if let Some(event) = self.pointers.event(lost, self.scale) {
            self.pointer_input(event);
        }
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
        while self.root.fire_due(self.clock.elapsed, inclusive) {
            self.settle();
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

    pub(crate) fn until_press(&self) -> Option<Duration> {
        self.next_press_deadline()
            .map(|at| at.saturating_sub(self.clock.elapsed))
    }

    delegate::delegate! {
        to self.root {
            /// Satisfies the redraw signals covered by a frame the host completed.
            ///
            /// Returns whether another frame is needed. Every unrelated
            /// platform signal remains queued on the retained root.
            pub fn complete_frame(&mut self) -> bool;
            /// Whether the widget holding the keyboard takes text input, so a
            /// paste the window reads belongs to it.
            pub fn editing_text(&self) -> bool;
            /// Takes requests for IME, clipboard and other external host actions.
            pub fn take_platform_signals(&mut self) -> Vec<RenderRootSignal>;
            /// Reports whether the next retained frame would change the picture.
            pub fn needs_frame(&self) -> bool;
            /// Returns an aligned viewport's current position in logical points.
            pub fn scroll_position(&self, path: &str) -> Option<ScrollPosition>;
            /// Takes the cursor the document last asked its window to show.
            ///
            /// A host that owns a window applies it; a host without one can
            /// drop it, but takes it either way so the queue stays bounded.
            pub fn take_cursor(&mut self) -> Option<CursorIcon>;
            /// Earliest pending gesture in elapsed UI time.
            #[must_use]
            pub fn next_press_deadline(&self)->Option<Duration>;
        }
    }
}
