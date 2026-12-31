use kithara_platform::sync::Arc;
use kithara_ui_draw::Rect;
use masonry::{
    app::{RenderRootOptions, WindowSizePolicy},
    dpi::PhysicalSize,
    theme::default_property_set,
};
use num_traits::cast::AsPrimitive;

use super::{
    App, Clock, Config, Ctx, MasonryRoot, MasonryState, Published, Reads, RunError, Skin,
    ViewState, document,
};
use crate::{
    compile::{CompiledUi, compile},
    masonry::retained::MasonryHost,
    source::UiConfig,
};

pub(super) fn compile_document(
    (document, skin): &(String, Skin),
    config: &Config<'_>,
    doc: &UiConfig,
    view: &ViewState,
    rule: Option<&crate::render::presentation::Transition>,
) -> Result<CompiledUi, RunError> {
    compile(
        document,
        config.resolver,
        config.endpoints,
        skin.document(),
        config.text,
        doc,
        view,
    )
    .map_err(|error| match rule {
        Some(_) => Box::new(crate::render::presentation::Rejected::new(
            rule,
            Box::new(error),
        ))
        .into(),
        None => RunError::Document(error),
    })
}

pub(super) fn frame_ctx<'a, 'r>(
    ui: &'a CompiledUi,
    reads: &'r dyn Reads,
    view: &'r ViewState,
    skin: &'a Skin,
    config: &Config<'a>,
    clock: Clock,
    viewport: Rect,
) -> Ctx<'a, 'r> {
    let viewport = ui.viewport.map_or(viewport, |design| Rect {
        x: 0.0,
        y: 0.0,
        w: design.design_size.0,
        h: design.design_size.1,
    });
    let ctx = Ctx::new(ui, reads, view, skin.document(), clock).with_viewport(Some(viewport));
    config.kinds.map_or(ctx, |kinds| ctx.with_kinds(kinds))
}

pub(super) fn mount<Application>(
    app: &Application,
    config: &Config<'_>,
    state: &MasonryState,
    (ui, skin): (&CompiledUi, &Skin),
    options: RenderRootOptions,
    clock: Clock,
    (view, presentation): (&ViewState, &crate::render::presentation::Presentation),
) -> Result<MasonryRoot<Published>, RunError>
where
    Application: App,
{
    let viewport = logical_viewport(options.size, options.scale_factor);
    let node = app.reads(|reads| {
        let mut ctx = frame_ctx(ui, reads, view, skin, config, clock, viewport);
        presentation
            .admit(
                &ui.root,
                ctx,
                crate::render::ArtBackend::Vello,
                app.transition(),
            )
            .map_err(Box::new)?;
        presentation.sync_input();
        ctx.presentation = Some(presentation);
        let host = MasonryHost::new(ctx, skin).with_state(state.clone());
        Ok::<_, RunError>(document::render(&ui.root, ctx, host))
    })?;
    MasonryRoot::new(node, options)
        .map(|root| root.with_animates(ui.animates))
        .map_err(RunError::from)
}

pub(super) fn logical_viewport(size: PhysicalSize<u32>, scale: f64) -> Rect {
    Rect {
        x: 0.0,
        y: 0.0,
        w: (f64::from(size.width) / scale).as_(),
        h: (f64::from(size.height) / scale).as_(),
    }
}

pub(super) fn root_options(size: PhysicalSize<u32>, scale_factor: f64) -> RenderRootOptions {
    RenderRootOptions {
        size,
        scale_factor,
        default_properties: Arc::new(default_property_set()),
        use_system_fonts: false,
        size_policy: WindowSizePolicy::User,
        test_font: None,
    }
}
