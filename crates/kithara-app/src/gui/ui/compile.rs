use std::rc::Rc;

use iced::{Element, Size};
use kithara::{
    platform::{time::Duration, tokio::runtime::Handle},
    ui::{
        compile::{CompiledNode, CompiledUi, compile},
        draw::{Pt, Rect},
        error::UiDocError,
        expand::ExpandedNode,
        ids::SourceUri,
        render::{Clock, Ctx, Published, UiEvent, Walk, tree},
        source::UiConfig,
        view::ViewState,
    },
};

use super::{
    cache::{DeckLayout, ViewCache},
    package::Package,
    window,
};
use crate::gui::{app::Kithara, message::Message, reads::ReadRoot};

/// The compiled UI plus the host-owned view state it reads back. Both
/// deck layouts are compiled once; the top bar picks which one renders.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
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
    #[field(get, vis = "pub(in crate::gui)")]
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

    pub(in crate::gui) fn drop_zone_at(
        &self,
        at: Option<Pt>,
        reads: &Walk<'_>,
    ) -> Option<&'static str> {
        let at = at?;
        let size = self.cache.window.size();
        let ctx = Ctx::new(
            self.compiled(self.cache.layout()),
            reads,
            &self.view,
            self.package.skin().document(),
            self.clock,
        );
        let zone = ctx.drop_zone_at(
            Rect {
                x: 0.0,
                y: 0.0,
                w: size.width,
                h: size.height,
            },
            at,
        )?;
        match zone {
            "deck-a" => Some("deck-a"),
            "deck-b" => Some("deck-b"),
            _ => None,
        }
    }

    pub(in crate::gui) fn module_states(&self) -> [super::modules::Visibility; 4] {
        let size = self.cache.window.size();
        let ctx = Ctx::new(
            self.compiled(self.cache.layout()),
            &self.cache.modules,
            &self.view,
            self.package.skin().document(),
            self.clock,
        );
        let placed = ctx.modules_at(Rect {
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
            let shown = placed.iter().any(|(name, bounds)| {
                *name == instance && (key != "cpu" || cpu_visible(&ctx.ui.root, ctx, bounds.w))
            });
            self.cache.modules.state(key, shown)
        })
    }

    pub(crate) fn window_min(&self) -> Size {
        let laid = Size::new(
            self.single.min.w.min().max(self.dual.min.w.min()),
            self.single.min.h.min().max(self.dual.min.h.min()),
        );
        Size::new(
            laid.width.max(window::consts::SETTINGS_SIZE_MIN.width),
            laid.height.max(window::consts::SETTINGS_SIZE_MIN.height),
        )
    }
}

/// The bar's width reveals and hidden block are the visibility authority for CPU.
fn cpu_visible(node: &CompiledNode, ctx: Ctx<'_, '_>, width: f32) -> bool {
    match node {
        CompiledNode::Split { children, .. } => children
            .iter()
            .any(|cell| cpu_visible(&cell.node, ctx, width)),
        CompiledNode::Module { instance, root, .. } if ctx.ui.resolve(*instance) == "bar" => {
            cpu_block_visible(root, ctx, width)
        }
        _ => false,
    }
}

fn cpu_block_visible(node: &ExpandedNode, ctx: Ctx<'_, '_>, width: f32) -> bool {
    match node {
        ExpandedNode::Row { children, .. } => children
            .iter()
            .any(|child| cpu_block_visible(child, ctx, width)),
        ExpandedNode::Reveal { from, until, child } => {
            *from <= width
                && until.is_none_or(|until| width < until)
                && cpu_block_visible(child, ctx, width)
        }
        ExpandedNode::Optional { block, .. } => {
            ctx.ui.resolve(block.path) == "bar/cpu-block" && !ctx.flag(Some(&block.hidden))
        }
        _ => false,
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
    }))
    .with_os_drop_zone(state.ui.cache.os_drop_hover().map(|letter| match letter {
        "b" => "deck-b",
        _ => "deck-a",
    }));
    tree::render(&compiled.root, ctx, skin).map(Message::Ui)
}
