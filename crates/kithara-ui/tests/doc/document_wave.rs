#![cfg(feature = "render")]

use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    compile::{CompiledUi, compile},
    expand::{Binding, ControlSpec, ExpandedNode},
    geom::Transform,
    ids::{InternId, SourceUri},
    module::WaveStyle,
    registry::{EndpointCategory, EndpointDesc, ValueKind},
    render::{
        InputOwner, Reads,
        document::{
            Clock, Ctx, Group, GroupMount, Host, Measured, Modal, Module, PlacedMount, Popover,
            render,
        },
    },
    size::SizeSpec,
    source::UiConfig,
    text::parse_text,
    view,
};

use crate::mount::{flatten, pass_through_mounts};

fn builtin_layout() -> &'static str {
    r#"(
        schema: "kithara.layout",
        version: 1,
        id: "wave-document",
        root: Module(
            instance: "deck-a",
            source: "modules/wave-document.kmodule.ron",
            with: { "deck": "a" },
        ),
    )"#
}

fn studio_layout() -> &'static str {
    r#"(
        schema: "kithara.layout",
        version: 1,
        id: "wave-document",
        root: Module(
            instance: "deck-a",
            source: "modules/wave-document.kmodule.ron",
            with: { "deck": "a" },
        ),
    )"#
}

struct EmptyReads;

impl Reads for EmptyReads {
    fn get(&self, _endpoint: &str) -> Option<kithara_ui::render::ReadValue<'_>> {
        None
    }
}

#[derive(Debug, PartialEq)]
struct MountedWave {
    owner: InputOwner,
    path: String,
    style: WaveStyle,
}

struct WaveHost<'a> {
    ui: &'a CompiledUi,
}

impl<'a> WaveHost<'a> {
    const fn new(ui: &'a CompiledUi) -> Self {
        Self { ui }
    }
}

impl Host for WaveHost<'_> {
    type Output = Vec<MountedWave>;

    fn control(
        &mut self,
        path: InternId,
        spec: &ControlSpec,
        _read: Option<&Binding>,
        owner: InputOwner,
        _size: Option<SizeSpec>,
        _transform: Transform,
    ) -> Self::Output {
        match spec {
            ControlSpec::Wave { style, .. } => vec![MountedWave {
                owner,
                path: self.ui.resolve(path).to_owned(),
                style: *style,
            }],
            _ => Vec::new(),
        }
    }

    fn group(
        &mut self,
        _group: Group<'_>,
        children: Vec<GroupMount<Self::Output>>,
    ) -> Self::Output {
        flatten(children.into_iter().map(|cell| cell.output))
    }

    fn hosted(&mut self, _: &ExpandedNode, child: Self::Output, _: Transform) -> Self::Output {
        child
    }

    fn measured(&mut self, _plan: Measured, branches: Vec<Self::Output>) -> Self::Output {
        flatten(branches)
    }

    fn modal(
        &mut self,
        modal: Modal<'_>,
        content: &mut dyn FnMut(&mut Self) -> Self::Output,
    ) -> Self::Output {
        if modal.is_open() {
            content(self)
        } else {
            Vec::new()
        }
    }

    fn module(&mut self, _module: Module<'_>, content: Option<Self::Output>) -> Self::Output {
        content.unwrap_or_default()
    }

    fn placed(&mut self, _placement: PlacedMount<'_>, child: Self::Output) -> Self::Output {
        child
    }

    /// Counts what the document shows, so a shut surface contributes nothing.
    fn popover(
        &mut self,
        popover: Popover<'_>,
        mut anchor: Self::Output,
        content: &mut dyn FnMut(&mut Self) -> Self::Output,
    ) -> Self::Output {
        if popover.is_open() {
            anchor.extend(content(self));
        }
        anchor
    }

    pass_through_mounts!();
}

fn studio_registry() -> kithara_ui::mock::MapEndpoints {
    let mut registry = kithara_ui::mock::player_registry();
    for (category, id, value) in [
        (
            EndpointCategory::Command,
            "deck.transport.prev",
            ValueKind::Trigger,
        ),
        (
            EndpointCategory::Command,
            "deck.transport.next",
            ValueKind::Trigger,
        ),
        (
            EndpointCategory::Command,
            "deck.queue.load",
            ValueKind::Record,
        ),
        (
            EndpointCategory::Telemetry,
            "deck.playback.bpm",
            ValueKind::Text,
        ),
        (
            EndpointCategory::Telemetry,
            "deck.playback.remain",
            ValueKind::Text,
        ),
        (EndpointCategory::Telemetry, "deck.focused", ValueKind::Bool),
        (
            EndpointCategory::Telemetry,
            "deck.playback.position_secs",
            ValueKind::Scalar,
        ),
        (
            EndpointCategory::Telemetry,
            "deck.track.title",
            ValueKind::Text,
        ),
        (
            EndpointCategory::Parameter,
            "deck.tempo.rate",
            ValueKind::Scalar,
        ),
        (EndpointCategory::Model, "deck.view.zoom", ValueKind::Scalar),
        (
            EndpointCategory::Command,
            "deck.tempo.reset",
            ValueKind::Trigger,
        ),
        (
            EndpointCategory::Telemetry,
            "deck.signal_path.hidden",
            ValueKind::Bool,
        ),
        (
            EndpointCategory::Telemetry,
            "deck.signal_path.clean",
            ValueKind::Bool,
        ),
        (
            EndpointCategory::Telemetry,
            "deck.signal_path.verdict",
            ValueKind::Text,
        ),
        (
            EndpointCategory::Telemetry,
            "deck.signal_path.summary",
            ValueKind::Text,
        ),
    ] {
        registry.insert(category, id, EndpointDesc::new(value).with_scope("deck"));
    }
    for (id, value) in [
        ("deck.signal_path.stage_hidden", ValueKind::Bool),
        ("deck.signal_path.stage_active", ValueKind::Bool),
        ("deck.signal_path.stage_label", ValueKind::Text),
        ("deck.signal_path.stage_status", ValueKind::Text),
        ("deck.signal_path.stage_detail", ValueKind::Text),
    ] {
        registry.insert(
            EndpointCategory::Telemetry,
            id,
            EndpointDesc::new(value)
                .with_scope("deck")
                .with_scope("stage"),
        );
    }
    registry
}

fn mounted_wave(module: &str, source: &str, layout: &str, studio: bool) -> Vec<MountedWave> {
    let mut resolver = builtin::resolver();
    resolver.insert("wave-document.klayout.ron", layout);
    resolver.insert("modules/wave-document.kmodule.ron", source);
    let text = if studio {
        resolver.insert(
            "modules/app-deck/signal-path.kmodule.ron",
            include_str!("../../../kithara-app/assets/ui/modules/app-deck/signal-path.kmodule.ron"),
        );
        resolver.insert(
            "modules/app-deck/signal-path/row.kmodule.ron",
            include_str!(
                "../../../kithara-app/assets/ui/modules/app-deck/signal-path/row.kmodule.ron"
            ),
        );
        let origin = SourceUri("app-en.ktext.ron".to_owned());
        let app_text = parse_text(
            include_str!("../../../kithara-app/assets/ui/app-en.ktext.ron"),
            &origin,
        )
        .unwrap_or_else(|error| panic!("app catalog must parse: {error}"));
        builtin::text_doc()
            .merge(&app_text, &origin)
            .unwrap_or_else(|error| panic!("app catalog must merge: {error}"))
    } else {
        builtin::text_doc().clone()
    };
    let registry = if studio {
        studio_registry()
    } else {
        kithara_ui::mock::player_registry()
    };
    let config = UiConfig {
        context_menus: ["reset".to_owned()].into(),
        ..UiConfig::default()
    };
    let ui = compile(
        "wave-document.klayout.ron",
        &resolver,
        &registry,
        builtin::skin_doc(),
        &text,
        &config,
        &view::EMPTY,
    )
    .unwrap_or_else(|error| panic!("{module} must compile: {error}"));

    render(
        &ui.root,
        Ctx::new(
            &ui,
            &EmptyReads,
            &view::EMPTY,
            builtin::skin_doc(),
            Clock::default(),
        ),
        WaveHost::new(&ui),
    )
}

#[kithara::test]
fn all_four_shipped_wave_documents_mount_through_the_neutral_facade() {
    let cases = [
        (
            "deck",
            include_str!("../../assets/modules/deck.kmodule.ron"),
            builtin_layout(),
            &[("deck-a/wave", WaveStyle::Hero)][..],
            InputOwner::Leaf,
            false,
        ),
        // The micro player stacks the bar over the deck, so it carries the two
        // waves those two documents own rather than one of its own.
        (
            "deck-micro",
            include_str!("../../assets/modules/deck-micro.kmodule.ron"),
            builtin_layout(),
            &[
                ("deck-a/bar/wave", WaveStyle::Micro),
                ("deck-a/deck/wave", WaveStyle::Hero),
            ][..],
            InputOwner::Leaf,
            false,
        ),
        (
            "app-deck",
            include_str!("../../../kithara-app/assets/ui/modules/app-deck.kmodule.ron"),
            studio_layout(),
            &[("deck-a/wave", WaveStyle::Hero)][..],
            InputOwner::Engine,
            true,
        ),
        (
            "deck-overview-row",
            include_str!("../../assets/modules/deck/overview-row.kmodule.ron"),
            studio_layout(),
            &[("deck-a/wave", WaveStyle::Default)][..],
            InputOwner::Engine,
            true,
        ),
    ];

    for (module, source, layout, waves, owner, studio) in cases {
        let expected: Vec<MountedWave> = waves
            .iter()
            .map(|(path, style)| MountedWave {
                owner,
                path: (*path).to_owned(),
                style: *style,
            })
            .collect();

        assert_eq!(
            mounted_wave(module, source, layout, studio),
            expected,
            "{module} must mount its Waves through render::document",
        );
    }
}
