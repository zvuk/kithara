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
        render::{Clock, Ctx, Published, Scope, UiEvent, Walk, tree},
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
    dual: CompiledUi,
    single: CompiledUi,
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
        let ui = screen(&self.single, &self.dual, self.cache.layout());
        ui.views().dismiss_unplaced(&mut self.view, |view| {
            Ctx::new(
                ui,
                &self.cache.modules,
                view,
                self.package.skin().document(),
                self.clock,
            )
            .modules_at(Rect {
                x: 0.0,
                y: 0.0,
                w: size.width,
                h: size.height,
            })
        });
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
    let restricted = tree::admit(&state.ui.single).is_err() || tree::admit(&state.ui.dual).is_err();
    let mut view = if restricted {
        state.ui.view.clone()
    } else {
        std::mem::take(&mut state.ui.view)
    };
    let event = {
        let root = ReadRoot::new(state);
        state.ui.compiled(state.ui.cache.layout()).views().settle(
            published,
            &Walk::new(&root),
            &mut view,
        )
    };
    if restricted && let Some(UiEvent::Write { key, value }) = &event {
        let (id, scope) = Scope::split(key);
        if let Some(layout) = requested_layout(id, scope, value)
            && let Err(error) = tree::admit(state.ui.compiled(layout))
        {
            tracing::error!(%error, "Iced refused the layout change");
            return None;
        }
    }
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
