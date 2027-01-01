use std::rc::Rc;

use iced::{Element, Rectangle, Size};
use kithara::{
    platform::{time::Duration, tokio::runtime::Handle},
    ui::{
        compile::{CompiledNode, CompiledUi, compile},
        draw::{Pt, Rect},
        error::UiDocError,
        expand::ExpandedNode,
        ids::SourceUri,
        render::{
            Clock, Ctx, OpenContext, Published, Scope, UiEvent, Walk, presentation::Presentation,
            tree,
        },
        source::UiConfig,
        view::ViewState,
    },
};

use super::{
    cache::{DeckLayout, ViewCache},
    events::requested_layout,
    modules::{Modules, States},
    package::Package,
    window,
};
use crate::gui::{app::Kithara, message::Message, reads::ReadRoot};

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
pub(crate) struct AppUi {
    pub(crate) cache: ViewCache,
    pub(in crate::gui) runtime: Handle,
    pub(in crate::gui) package: Rc<Package>,
    clock: Clock,
    presentation: Presentation,
    staged: Option<(DeckLayout, ViewState, Option<UiEvent>)>,
    dual: CompiledUi,
    single: CompiledUi,
    #[field(get, vis = "pub(in crate::gui)")]
    view: ViewState,
    pub(in crate::gui) open: Option<OpenContext>,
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
            presentation: Presentation::new(),
            staged: None,
            package,
            runtime,
            view,
            open: None,
        })
    }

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

    pub(in crate::gui) fn module_states(&self) -> States {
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
        Modules::ALL.map(|key| {
            let instance = match key {
                "ov" => "overview",
                "mix" => "mixer",
                "lib" => "library",
                "master" => "band",
                _ => "bar",
            };
            let shown = placed.iter().any(|(name, bounds)| {
                *name == instance && (key != "cpu" || cpu_visible(&ctx.ui.root, ctx, bounds.w))
            });
            self.cache.modules.state(key, shown)
        })
    }

    pub(in crate::gui) fn resize(&mut self, size: Size) {
        self.cache.window.set_size(size);
        let current = (self.cache.layout(), &mut self.view);
        let staged = self.staged.as_mut().map(|(l, v, _)| (*l, v));
        let skin = self.package.skin().document();
        let bounds = Rectangle::with_size(size).into();
        for (layout, view) in std::iter::once(current).chain(staged) {
            let ui = screen(&self.single, &self.dual, layout);
            ui.views().dismiss_unplaced(view, |v| {
                Ctx::new(ui, &self.cache.modules, v, skin, self.clock).modules_at(bounds)
            });
        }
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
        &crate::gui::menu::prepared(&UiConfig::default()),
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
    if let Published::Presented(accepted) = published {
        let (_, view, event) = state.ui.staged.take().filter(|_| accepted)?;
        state.ui.view = view;
        return event;
    }
    let mut view = state.ui.view.clone();
    let event = {
        let root = ReadRoot::new(state);
        state.ui.compiled(state.ui.cache.layout()).views().settle(
            published,
            &Walk::new(&root),
            &mut view,
        )
    };
    let current = state.ui.cache.layout();
    let layout = match &event {
        Some(UiEvent::Write { key, value }) => {
            let (id, scope) = Scope::split(key);
            requested_layout(id, scope, value).unwrap_or(current)
        }
        _ => current,
    };
    let next = state.ui.compiled(layout);
    if let Err(error) = tree::admit(next) {
        tracing::error!(%error, "Iced refused the layout change");
        return None;
    }
    if next.has_layers && (current != layout || view != state.ui.view) {
        state.ui.staged = Some((layout, view, event));
        return None;
    }
    state.ui.view = view;
    event
}

pub(crate) fn view(state: &Kithara) -> Element<'_, Message> {
    let root = ReadRoot::new(state);
    let reads = Walk::new(&root);
    let ui = &state.ui;
    let current = (ui.cache.layout(), &ui.view);
    let (layout, view) = ui.staged.as_ref().map_or(current, |(l, v, _)| (*l, v));
    let compiled = ui.compiled(layout);
    let size = state.ui.cache.window.size();
    let skin = state.ui.package.skin();
    let viewport = Rectangle::with_size(size);
    let ctx = Ctx::new(compiled, &reads, view, skin.document(), ui.clock)
        .with_presentation(&ui.presentation)
        .with_viewport(Some(viewport.into()))
        .with_os_drop_zone(ui.cache.os_drop_hover().map(|letter| match letter {
            "b" => "deck-b",
            _ => "deck-a",
        }));
    let ctx = match ui.open.as_ref() {
        Some(open) => ctx.with_context(open),
        Some(_) | None => ctx,
    };
    tree::render(&compiled.root, ctx, skin).map(Message::Ui)
}
