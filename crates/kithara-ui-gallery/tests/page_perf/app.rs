use kithara_ui::{
    app::App,
    builtin,
    render::{Reads, Skin, UiEvent},
};

use crate::{Page, Run, demo::DemoReads, reading::Reading};

/// The gallery as an application, with the page it shows fixed by the harness.
///
/// The document never changes under measurement, so no frame is spent
/// recompiling: a page that turned itself mid-run would measure the mount.
pub(crate) struct PageApp {
    entry: &'static str,
    reads: DemoReads,
    /// Whether what the document publishes is fed back into the demo model.
    ///
    /// A drag is a closed loop: the pointer moves, the fader publishes a value,
    /// and the next frame draws the fader at it. Left open, the run measures a
    /// still page under a moving pointer. A wheel is not a loop - the viewport
    /// holds its own offset inside the host - and closing it there would change
    /// what the scroll runs measure: the retained library page publishes a
    /// selection with its scroll, and applying that scrolls the list back to it.
    closes_loop: bool,
    pub(crate) published: usize,
}

impl PageApp {
    pub(crate) fn new(page: &Page, run: Run) -> Self {
        let mut reads = DemoReads::default();
        reads.show(page.tab);
        if let Run::Buckets(count) = run {
            reads.set_wave_buckets(count);
        }
        Self {
            reads,
            closes_loop: matches!(run, Run::Moves(_)),
            entry: page.document(),
            published: 0,
        }
    }

    /// Fingerprints the reading and, for waveforms, its bucket contents.
    pub(crate) fn digest_of(&self, endpoint: &str) -> Option<Reading> {
        Reading::of(self.reads.get(endpoint)?)
    }
}

impl App for PageApp {
    fn document(&self) -> &str {
        self.entry
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(&self.reads)
    }

    fn skin(&self) -> &Skin {
        builtin::skin()
    }

    fn tick(&mut self) {
        self.reads.tick();
    }

    fn update(&mut self, event: UiEvent) {
        self.published += 1;
        if self.closes_loop
            && let UiEvent::Write { key, value } = event
        {
            self.reads.write(&key, value);
        }
    }
}
