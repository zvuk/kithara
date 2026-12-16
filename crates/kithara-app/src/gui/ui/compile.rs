use std::rc::Rc;

use iced::{Element, Size};
use kithara::{
    platform::{time::Duration, tokio::runtime::Handle},
    ui::{
        compile::{CompiledUi, compile},
        draw::Rect,
        error::UiDocError,
        ids::SourceUri,
        render::{Clock, Ctx, Published, UiEvent, Walk, tree},
        source::UiConfig,
        view::ViewState,
    },
};

use super::{
    cache::{DeckLayout, ViewCache},
    package::Package,
};
use crate::gui::{app::Kithara, message::Message, reads::ReadRoot};

/// The compiled UI plus the host-owned view state it reads back. Both
/// deck layouts are compiled once; the top bar picks which one renders.
pub(crate) struct AppUi {
    pub(crate) cache: ViewCache,
    /// Decodes the decks' covers off the UI thread.
    pub(in crate::gui) runtime: Handle,
    /// The package every page here was read, dressed and worded by. A host
    /// that has to build its own window reads it from here rather than
    /// loading a second copy.
    pub(in crate::gui) package: Rc<Package>,
    /// This host's own reading of time, advanced once per tick so a document
    /// bound to it animates without the application keeping a timer of its own.
    clock: Clock,
    dual: CompiledUi,
    single: CompiledUi,
    /// State the documents keep for themselves, which no endpoint of this
    /// application declares or answers.
    view: ViewState,
}

impl AppUi {
    pub(crate) fn new(
        package: Rc<Package>,
        doc: &UiConfig,
        runtime: Handle,
    ) -> Result<Self, UiDocError> {
        let view = ViewState::default();
        Ok(Self {
            single: compile_screen(&package, DeckLayout::Single, doc, &view)?,
            dual: compile_screen(&package, DeckLayout::Dual, doc, &view)?,
            cache: ViewCache::default(),
            clock: Clock::default(),
            package,
            runtime,
            view,
        })
    }

    /// Moves this host's clock on by one tick of `step`.
    pub(crate) fn advance(&mut self, step: Duration) {
        self.clock = self.clock.advance(step);
    }

    const fn compiled(&self, layout: DeckLayout) -> &CompiledUi {
        screen(&self.single, &self.dual, layout)
    }

    pub(in crate::gui) fn module_states(&self) -> [super::modules::Visibility; 4] {
        let size = self.cache.window.size();
        let placed = Ctx::new(
            self.compiled(self.cache.layout()),
            &self.cache.modules,
            &self.view,
            self.package.skin().document(),
            self.clock,
        )
        .modules_at(Rect {
            x: 0.0,
            y: 0.0,
            w: size.width,
            h: size.height,
        });
        [
            ("ov", "overview"),
            ("mix", "mixer"),
            ("lib", "library"),
            ("cpu", "bar"),
        ]
        .map(|(key, instance)| {
            let shown = placed.iter().any(|(name, _)| *name == instance)
                && (key != "cpu" || size.width >= 1120.0);
            self.cache.modules.state(key, shown)
        })
    }

    pub(crate) fn window_min(&self) -> Size {
        Size::new(
            self.single.min.w.min().max(self.dual.min.w.min()),
            self.single.min.h.min().max(self.dual.min.h.min()),
        )
    }
}

const fn screen<'a>(
    single: &'a CompiledUi,
    dual: &'a CompiledUi,
    layout: DeckLayout,
) -> &'a CompiledUi {
    match layout {
        DeckLayout::Single => single,
        DeckLayout::Dual => dual,
    }
}

#[cfg(test)]
pub(in crate::gui) fn compile_ui(layout: DeckLayout) -> Result<CompiledUi, UiDocError> {
    compile_package(crate::gui::test_fixture::package(None)?.as_ref(), layout)
}

#[cfg(test)]
pub(in crate::gui) fn compile_package(
    package: &Package,
    layout: DeckLayout,
) -> Result<CompiledUi, UiDocError> {
    compile_screen(
        package,
        layout,
        &UiConfig::default(),
        &kithara::ui::view::EMPTY,
    )
}

fn compile_screen(
    package: &Package,
    layout: DeckLayout,
    doc: &UiConfig,
    view: &ViewState,
) -> Result<CompiledUi, UiDocError> {
    let document = package.document(layout);
    let ui = compile(
        document,
        package.resolver(),
        package.registry(),
        package.skin().document(),
        package.text(),
        doc,
        view,
    )?;
    ui.require_writes(Package::REQUIRED, &SourceUri(document.to_owned()))?;
    Ok(ui)
}

pub(crate) fn settle(state: &mut Kithara, published: Published) -> Option<UiEvent> {
    let mut view = std::mem::take(&mut state.ui.view);
    let event = {
        let root = ReadRoot::new(state);
        state.ui.compiled(state.ui.cache.layout()).views().settle(
            published,
            &Walk::new(&root),
            &mut view,
        )
    };
    state.ui.view = view;
    event
}

pub(crate) fn view(state: &Kithara) -> Element<'_, Message> {
    let root = ReadRoot::new(state);
    let reads = Walk::new(&root);
    let compiled = state.ui.compiled(state.ui.cache.layout());
    let size = state.ui.cache.window.size();
    let skin = state.ui.package.skin();
    let ctx = Ctx::new(
        compiled,
        &reads,
        &state.ui.view,
        skin.document(),
        state.ui.clock,
    )
    .with_viewport(Some(Rect {
        x: 0.0,
        y: 0.0,
        w: size.width,
        h: size.height,
    }));
    tree::render_frame(&compiled.root, ctx, skin).map(Message::Ui)
}
