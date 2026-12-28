use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    compile::{CompiledUi, compile},
    draw::{Pt, Rect},
    error::UiDocError,
    expand::{ControlSpec, ExpandedNode},
    interact::Key,
    module::ArtState,
    registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
    render::{
        ArtFailure, Clock, ControlAction, Ctx, Published, ReadValue, Reads, UiEvent, WriteValue,
    },
    source::{MemResolver, UiConfig},
    view::{self, ViewState},
};

struct Model {
    active: bool,
    disabled: bool,
}

impl Reads for Model {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        match endpoint {
            "active" => Some(ReadValue::Bool(self.active)),
            "off" => Some(ReadValue::Bool(self.disabled)),
            "selected" => Some(ReadValue::Text("north")),
            "index" => Some(ReadValue::Scalar(1.0)),
            _ => None,
        }
    }
}

fn compile_root(root: &str) -> Result<CompiledUi, UiDocError> {
    let mut resolver = MemResolver::default();
    resolver.insert("layout.ron", r#"(schema: "kithara.layout", version: 1, id: "art",
        root: Module(instance: "demo", source: "module.ron", with: {"options": "[\"One\", \"Two\"]"}))"#);
    resolver.insert(
        "module.ron",
        &format!(
            r#"(schema: "kithara.module", version: 1, id: "art",
        parameters: ["options"], root: {root})"#
        ),
    );
    let mut endpoints = MapEndpoints::default();
    for (name, kind) in [
        ("active", ValueKind::Bool),
        ("off", ValueKind::Bool),
        ("selected", ValueKind::Text),
        ("index", ValueKind::Scalar),
    ] {
        endpoints.insert(EndpointCategory::Model, name, EndpointDesc::new(kind));
    }
    for (name, kind) in [
        ("go", ValueKind::Trigger),
        ("pick", ValueKind::Text),
        ("choose", ValueKind::Index),
    ] {
        endpoints.insert(EndpointCategory::Command, name, EndpointDesc::new(kind));
    }
    compile(
        "layout.ron",
        &resolver,
        &endpoints,
        builtin::skin_doc(),
        builtin::text_doc(),
        &UiConfig::default(),
        &view::EMPTY,
    )
}

fn settle(ui: &CompiledUi, model: &Model, action: ControlAction) -> Option<UiEvent> {
    ui.views().settle(
        Published::Gesture {
            action,
            path: "demo/go".into(),
        },
        model,
        &mut ViewState::default(),
    )
}

#[kithara::test]
#[case::toggle("Toggle", r#"write: Command(id: "go")"#)]
#[case::button("Button", r#"write: Command(id: "go")"#)]
#[case::tab("TabLarge", r#"write: Command(id: "go")"#)]
#[case::pressable("Pressable", r#"press: Command(id: "go"), child: Spacer(id: "space")"#)]
fn image_only_controls_keep_their_label_size_and_action(#[case] kind: &str, #[case] binding: &str) {
    for label in ["Start", "Resume"] {
        let root = format!(
            r#"{kind}(id: "go", label: "{label}", read: Model(id: "active"), disabled: Model(id: "off"),
            art: (normal: Icon(Play), active: Icon(Pause), pressed: Icon(Plus), disabled: Icon(Lock)), {binding})"#
        );
        let ui = compile_root(&root).unwrap();
        for (active, pressed, disabled, state) in [
            (false, false, false, ArtState::Normal),
            (true, false, false, ArtState::Active),
            (true, true, false, ArtState::Pressed),
            (true, true, true, ArtState::Disabled),
        ] {
            let model = Model { active, disabled };
            let ctx = Ctx::new(
                &ui,
                &model,
                &view::EMPTY,
                builtin::skin_doc(),
                Clock::default(),
            );
            let frame = ctx.control_art("demo/go").unwrap();
            assert_eq!(frame.label(0), Some(label));
            assert_eq!(frame.image(0, pressed).unwrap().0, state);
            let event = frame
                .activate(0)
                .and_then(|action| settle(&ui, &model, action));
            assert_eq!(
                event,
                (!disabled).then(|| UiEvent::Write {
                    key: "go".into(),
                    value: WriteValue::Trigger
                })
            );
        }
    }
}

const NORTH: &str = r#"(key: "north", label: "Upper", art: (normal: Icon(Play), active: Icon(Pause)),
    hit: AnnularSector(center: (20.0, 20.0), inner: 5.0, outer: 20.0, start: 180.0, sweep: 180.0))"#;
const SOUTH: &str = r#"(key: "south", label: "Lower", art: (normal: Icon(Plus), active: Icon(Lock)),
    hit: AnnularSector(center: (20.0, 20.0), inner: 5.0, outer: 20.0, start: 0.0, sweep: 180.0))"#;

#[kithara::test]
fn reordered_sectors_select_and_write_by_key() {
    let model = Model {
        active: false,
        disabled: false,
    };
    for (first, second, selected) in [(NORTH, SOUTH, 0), (SOUTH, NORTH, 1)] {
        let ui = compile_root(&format!(
            r#"Segmented(id: "go", read: Model(id: "selected"),
            write: Command(id: "pick"), segments: [{first},{second}])"#
        ))
        .unwrap();
        let ctx = Ctx::new(
            &ui,
            &model,
            &view::EMPTY,
            builtin::skin_doc(),
            Clock::default(),
        );
        let frame = ctx.control_art("demo/go").unwrap();
        assert_eq!(frame.label(selected), Some("Upper"));
        assert_eq!(frame.image(selected, false).unwrap().0, ArtState::Active);
        assert_eq!(
            frame.image(1 - selected, false).unwrap().0,
            ArtState::Normal
        );
        let area = Rect {
            x: 10.0,
            y: 30.0,
            w: 40.0,
            h: 40.0,
        };
        let hit = |x, y| frame.index_at(area, Pt { x, y });
        assert_eq!(hit(30.0, 50.0), None);
        assert_eq!(hit(30.0, 30.0), None);
        assert_eq!(hit(25.0, 50.0), Some(selected));
        assert_eq!(hit(35.0, 50.0), Some(1 - selected));
        let index = hit(30.0, 65.0).unwrap();
        assert_eq!(frame.label(index), Some("Lower"));
        let action = frame.activate(index).unwrap();
        assert_eq!(
            frame.key_action(Key::ArrowRight, None),
            Some(action.clone())
        );
        assert_eq!(
            frame.key_action(Key::Enter, Some("south")),
            Some(action.clone())
        );
        assert_eq!(frame.key_action(Key::Enter, Some("removed")), None);
        assert_eq!(
            frame.key_action(Key::Enter, None),
            Some(ControlAction::Text("north".into()))
        );
        assert_eq!(
            settle(&ui, &model, action),
            Some(UiEvent::Write {
                key: "pick".into(),
                value: WriteValue::Text("south".into())
            })
        );
    }
}

#[kithara::test]
fn blank_segment_labels_are_refused() {
    let root = format!(
        r#"Segmented(id: "go", segments: [{}])"#,
        NORTH.replace("Upper", "  ")
    );
    assert!(
        matches!(compile_root(&root), Err(UiDocError::ControlArt(error)) if matches!(error.source, ArtFailure::Label))
    );
}

#[kithara::test]
#[case::literal(r#"["One","Two"]"#)]
#[case::parameter(r#""$options""#)]
fn string_items_keep_index_writes(#[case] items: &str) {
    let ui = compile_root(&format!(r#"Segmented(id: "go", items: {items}, read: Model(id: "index"), write: Command(id: "choose"))"#)).unwrap();
    let kithara_ui::compile::CompiledNode::Module { root, .. } = &ui.root else {
        panic!()
    };
    let ExpandedNode::Control {
        spec: ControlSpec::Segmented { items },
        ..
    } = &**root
    else {
        panic!()
    };
    assert_eq!(
        items.iter().map(|id| ui.resolve(*id)).collect::<Vec<_>>(),
        ["One", "Two"]
    );
    assert!(ui.control_art("demo/go").is_none());
    let model = Model {
        active: false,
        disabled: false,
    };
    assert_eq!(
        settle(&ui, &model, ControlAction::SelectIndex(1)),
        Some(UiEvent::Write {
            key: "choose".into(),
            value: WriteValue::Index(1)
        })
    );
}

#[kithara::test]
fn an_omitted_state_uses_the_next_declared_image_and_retains_the_active_label() {
    let ui = compile_root(
        r#"Button(id:"go",label:"Start",active_label:"Stop",
        read:Model(id:"active"),disabled:Model(id:"off"),
        art:(normal:Icon(Play),active:Icon(Pause)),write:Command(id:"go"))"#,
    )
    .unwrap();
    let model = Model {
        active: true,
        disabled: true,
    };
    let frame = Ctx::new(
        &ui,
        &model,
        &view::EMPTY,
        builtin::skin_doc(),
        Clock::default(),
    )
    .control_art("demo/go")
    .unwrap();
    assert_eq!(frame.label(0), Some("Stop"));
    assert_eq!(frame.image(0, true).unwrap().0, ArtState::Active);
    assert_eq!(frame.key_action(Key::Enter, None), None);
    assert_eq!(
        frame.index_at(
            Rect {
                x: 0.0,
                y: 0.0,
                w: 16.0,
                h: 16.0
            },
            Pt { x: 5.0, y: 5.0 }
        ),
        None
    );
}

#[kithara::test]
fn mixed_segment_models_are_rejected() {
    let root = format!(r#"Segmented(id:"go",items:["One"],segments:[{NORTH}])"#);
    assert!(
        matches!(compile_root(&root), Err(UiDocError::ControlArt(error)) if matches!(error.source,ArtFailure::Mixed))
    );
}

#[kithara::test]
fn a_graphical_toggle_requires_an_accessible_name() {
    let root = r#"Toggle(id:"go", art:(normal:Icon(Play)))"#;
    assert!(
        matches!(compile_root(root),Err(UiDocError::ControlArt(error)) if matches!(error.source, ArtFailure::Label))
    );
}

#[kithara::test]
fn an_artwork_occurrence_cannot_shadow_a_literal_control_id() {
    let ui = compile_root(
        r#"Row(children:[
        Button(id:"go",label:"Go",art:(normal:Icon(Play)),write:Command(id:"go")),
        Button(id:"go#0",label:"Other",read:View(id:"other"),write:View(id:"other"))
    ])"#,
    )
    .unwrap();
    let model = Model {
        active: false,
        disabled: false,
    };
    let mut view = ViewState::default();
    let event = ui.views().settle(
        Published::Gesture {
            path: "demo/go#0".into(),
            action: ControlAction::Activate,
        },
        &model,
        &mut view,
    );
    assert_eq!(event, None);
    assert!(view.flag("demo/other"));
    assert_eq!(
        settle(&ui, &model, ControlAction::Activate),
        Some(UiEvent::Write {
            key: "go".into(),
            value: WriteValue::Trigger
        })
    );
}
