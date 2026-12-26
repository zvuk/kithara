use kithara_test_utils::kithara;
use kithara_ui::{
    render::{UiEvent, WriteValue},
    source::MemResolver,
};

use super::dial::{Act, CLICK, Desk, ENTER, MODULES, SPACE, documents, published, retained, rings};

/// A rail of three tabs, two to a column, and its divider beside the columns.
const RAIL: &str = r#"Row(size: (w: Fill, h: Fixed(82.0)), gap: 0.0, pad: 0.0, children: [
    Row(id: "rail", size: (w: Shrink, h: Fill), gap: 0.0, pad: 0.0, background: BgFooter, children: [
        Column(size: (w: Shrink, h: Fill), gap: 0.0, pad: 0.0, children: [
            TabLarge(id: "tab0", side: Left, label: "WAVES",
                read: Model(id: "fixture.front0"), write: Command(id: "fixture.show0")),
            TabLarge(id: "tab1", side: Left, label: "MASTER",
                read: Model(id: "fixture.front1"), write: Command(id: "fixture.show1")),
        ]),
        Column(size: (w: Shrink, h: Fill), gap: 0.0, pad: 0.0, children: [
            TabLarge(id: "tab2", side: Left, label: "MIX",
                read: Model(id: "fixture.front2"), write: Command(id: "fixture.show2")),
            Column(size: (w: Fixed(20.0), h: Fill), children: []),
        ]),
        Column(size: (w: Fixed(1.0), h: Fill), background: Line, children: []),
    ]),
    Spacer(id: "body", size: Some((w: Fill, h: Fill))),
])"#;

fn rail(module: &str) -> MemResolver {
    documents(module, RAIL)
}

fn show(tab: usize) -> UiEvent {
    UiEvent::Write {
        key: format!("fixture.show{tab}"),
        value: WriteValue::Trigger,
    }
}

#[kithara::test]
fn a_rail_tab_answers_in_its_whole_box_and_nowhere_else() {
    for module in MODULES {
        let resolver = rail(module);
        for (across, up, expected) in [
            (-9.5, 20.0, &[show(1)][..]),
            (9.5, -20.0, &[show(1)]),
            (9.5, 21.0, &[show(0)]),
            (10.5, 20.0, &[]),
            (10.5, 21.0, &[show(2)]),
        ] {
            let acts = [&[Act::Travel(across, up)][..], &CLICK].concat();
            for (host, events) in published(module, &resolver, || Desk::at(0.5), "demo/tab1", &acts)
            {
                assert_eq!(events, expected, "{host} at {across}, {up}");
            }
        }
    }
}

#[kithara::test]
fn enter_and_space_press_the_focused_rail_tab_and_ring_it() {
    let acts = [&CLICK[..], &[ENTER, SPACE]].concat();
    for module in MODULES {
        let resolver = rail(module);
        for (host, events) in published(module, &resolver, || Desk::at(0.5), "demo/tab1", &acts) {
            assert_eq!(events, [show(1), show(1), show(1)], "{host}");
        }
        assert_eq!(rings(&resolver, "demo/tab1", &CLICK), [0; 2], "in {module}");
        assert_eq!(rings(&resolver, "demo/tab1", &acts), [1; 2], "in {module}");
    }
}

#[kithara::test]
fn keys_press_a_button_and_no_other_target() {
    let target = |fields: &str| {
        format!(
            r#"Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 10.0, children: [
                Pressable(id: "switch", press: Command(id: "fixture.show1"), {fields}
                    child: Spacer(id: "face", size: Some((w: Fixed(40.0), h: Fixed(18.0))))),
            ])"#
        )
    };
    let button = target(
        r#"button: (name: "Limiter on", active: Model(id: "fixture.front1")), hint: "Turn","#,
    );
    let acts = [&CLICK[..], &[ENTER, SPACE]].concat();
    for module in MODULES {
        retained(
            &documents(module, &button),
            Desk::at(0.5),
            "demo/face",
            &[],
            |ui, _| {
                let hint = ui.hovered_hint().map(|(text, _)| text);
                assert_eq!(hint.as_deref(), Some("Turn"), "in {module}");
            },
        );
        for (root, times) in [(&button, 3), (&target(""), 1)] {
            let resolver = documents(module, root);
            for (host, events) in published(module, &resolver, || Desk::at(0.5), "demo/face", &acts)
            {
                assert_eq!(events, vec![show(1); times], "{host}");
            }
        }
    }
}

#[kithara::test]
fn a_nested_rail_tab_consumes_the_press() {
    let resolver = documents(
        "page",
        r#"Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 10.0, children: [
            Pressable(id: "switch", press: Command(id: "fixture.show0"),
            child: TabLarge(id: "tab", side: Left, label: "MASTER",
                read: Model(id: "fixture.front1"), write: Command(id: "fixture.show1"))),
        ])"#,
    );
    for (host, events) in published("page", &resolver, || Desk::at(0.5), "demo/tab", &CLICK) {
        assert_eq!(events, [show(1)], "{host}");
    }
}

#[kithara::test]
#[case("page")]
#[case("app-bar")]
fn nested_leaf_consumes_the_press(#[case] module: &str) {
    let resolver = documents(
        module,
        r#"Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 10.0, children: [
        Pressable(id: "switch", press: Command(id: "fixture.show0"),
            button: (name: "Switch"), child: Button(id: "tab", label: "Tab", write: Command(id: "fixture.show1"))),
    ])"#,
    );
    for (host, events) in published(
        module,
        &resolver,
        || Desk::at(0.5),
        "demo/tab",
        &[Act::Press, Act::Release, ENTER],
    ) {
        assert_eq!(events, [show(1)], "{host}");
    }
}

#[kithara::test]
#[case("page", None, false)]
#[case("app-bar", None, false)]
#[case("page", Some("fixture.front0"), false)]
#[case("app-bar", Some("fixture.front0"), false)]
#[case("app-bar", Some("fixture.front1"), false)]
#[case("page", None, true)]
#[case("app-bar", None, true)]
fn nested_step_surface_consumes_the_drag(
    #[case] module: &str,
    #[case] disabled: Option<&str>,
    #[case] knob: bool,
) {
    let face = if knob {
        r#"Knob(id: "face", style: Small, disabled: Model(id: "fixture.front0"), read: Model(id: "fixture.dial"))"#
    } else {
        r#"Spacer(id: "face", size: Some((w: Fixed(60.0), h: Fixed(42.0))))"#
    };
    let surface = format!(
        r#"Row(id: "tempo", size: (w: Fixed(60.0), h: Fixed(42.0)), gap: 0.0, pad: 0.0,
        write: Parameter(id: "fixture.dial"), children: [{face}])"#
    );
    let child = if let Some(flag) = disabled {
        format!(
            r#"Row(gap: 0.0, pad: 0.0, children: [{surface},
            Knob(id: "dial", style: Small, disabled: Model(id: "{flag}"), read: Model(id: "fixture.dial")),
        ])"#
        )
    } else {
        surface
    };
    let resolver = documents(
        module,
        &format!(
            r#"Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 10.0, children: [
        Pressable(id: "switch", press: Command(id: "fixture.show0"), child: {child}),
    ])"#
        ),
    );
    let acts = [Act::Press, Act::Travel(0.0, 14.0), Act::Release];
    let [(_, kept), (_, rebuilt)] =
        published(module, &resolver, || Desk::at(0.5), "demo/face", &acts);
    assert_eq!(
        rebuilt,
        [
            show(0),
            UiEvent::Write {
                key: "fixture.dial".to_owned(),
                value: WriteValue::Step(3.5)
            }
        ]
    );
    assert_eq!(kept, rebuilt);
}
