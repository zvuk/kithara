use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    render::{UiEvent, WriteValue},
    source::MemResolver,
};

use super::{
    dial::{
        Act, CLICK, Desk, ENTER, MODULES, SPACE, WINDOW, compiled, documents, published, retained,
        rings, row,
    },
    modal::centre,
};
use crate::immediate::Immediate;

pub(super) const RAIL: &str = r#"Row(size: (w: Fill, h: Fixed(82.0)), gap: 0.0, pad: 0.0, children: [ Row(id: "rail", size: (w: Shrink, h: Fill), gap: 0.0, pad: 0.0, background: BgFooter, children: [ Column(size: (w: Shrink, h: Fill), gap: 0.0, pad: 0.0, children: [ TabLarge(id: "tab0", side: Left, label: "WAVES", read: Model(id: "fixture.front0"), write: Command(id: "fixture.show0")), TabLarge(id: "tab1", side: Left, label: "MASTER", read: Model(id: "fixture.front1"), write: Command(id: "fixture.show1")), ]), Column(size: (w: Shrink, h: Fill), gap: 0.0, pad: 0.0, children: [ TabLarge(id: "tab2", side: Left, label: "MIX", read: Model(id: "fixture.front2"), write: Command(id: "fixture.show2")), Column(size: (w: Fixed(20.0), h: Fill), children: []), ]), Column(size: (w: Fixed(1.0), h: Fill), background: Line, children: []), ]), Spacer(id: "body", size: Some((w: Fill, h: Fill))), ])"#;

fn show(tab: usize) -> UiEvent {
    super::press::trigger(&format!("fixture.show{tab}"))
}

fn nested(module: &str, child: &str) -> MemResolver {
    let switch =
        format!(r#"Pressable(id: "switch", press: Command(id: "fixture.show0"), child: {child})"#);
    row(module, 0.0, 10.0, &switch)
}

#[kithara::test]
#[case(-9.5, 20.0, Some(1))]
#[case(9.5, -20.0, Some(1))]
#[case(9.5, 21.0, Some(0))]
#[case(10.5, 20.0, None)]
#[case(10.5, 21.0, Some(2))]
fn rail_hit(#[case] x: f32, #[case] y: f32, #[case] tab: Option<usize>) {
    let acts = [Act::Travel(x, y), Act::Press, Act::Release];
    for module in MODULES {
        let doc = documents(module, RAIL);
        for (host, events) in published(module, &doc, Desk::mid, "demo/tab1", &acts) {
            assert_eq!(events, tab.map(show).as_slice(), "{host} at {x}, {y}");
        }
    }
}

#[kithara::test]
fn enter_and_space_press_the_focused_rail_tab_and_ring_it() {
    let acts = [&CLICK[..], &[ENTER, SPACE]].concat();
    for module in MODULES {
        let resolver = documents(module, RAIL);
        for (host, events) in published(module, &resolver, Desk::mid, "demo/tab1", &acts) {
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
            r#"Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 10.0, children: [ Pressable(id: "switch", press: Command(id: "fixture.show1"), {fields} child: Spacer(id: "face", size: Some((w: Fixed(40.0), h: Fixed(18.0))))), ])"#
        )
    };
    let button = target(
        r#"button: (name: "Limiter on", active: Model(id: "fixture.front1")), hint: "Turn","#,
    );
    let acts = [&CLICK[..], &[ENTER, SPACE]].concat();
    for module in MODULES {
        let resolver = documents(module, &button);
        retained(&resolver, Desk::mid(), "demo/face", &[], |ui, _| {
            let hint = ui.hovered_hint().map(|(text, _)| text);
            assert_eq!(hint.as_deref(), Some("Turn"), "in {module}");
        });
        for (resolver, times) in [(resolver, 3), (documents(module, &target("")), 1)] {
            for (host, events) in published(module, &resolver, Desk::mid, "demo/face", &acts) {
                assert_eq!(events, vec![show(1); times], "{host}");
            }
        }
    }
}

#[kithara::test]
#[case("{tab}", "demo/tab")]
#[case(
    r#"Stage(id: "stage", size: Some((w: Fill, h: Fill)), children: [{tab}])"#,
    "demo/tab"
)]
#[case(r#"Include(id: "bar", source: "bar.kmodule.ron")"#, "demo/bar/tab")]
fn a_nested_rail_tab_consumes_the_press(#[case] layer: &str, #[case] path: &str) {
    let tab = r#"TabLarge(id: "tab", side: Left, label: "MASTER", read: Model(id: "fixture.front1"), write: Command(id: "fixture.show1"))"#;
    let mut resolver = nested("page", &layer.replace("{tab}", tab));
    resolver.insert(
        "bar.kmodule.ron",
        &format!(
            r#"(schema: "kithara.module", version: 1, id: "app-bar", chrome: Plain, root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [{tab}]))"#
        ),
    );
    for (host, events) in published("page", &resolver, Desk::mid, path, &CLICK) {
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
        r#"Row(id: "tempo", size: (w: Fixed(60.0), h: Fixed(42.0)), gap: 0.0, pad: 0.0, write: Parameter(id: "fixture.dial"), children: [{face}])"#
    );
    let child = if let Some(flag) = disabled {
        format!(
            r#"Row(gap: 0.0, pad: 0.0, children: [{surface}, Knob(id: "dial", style: Small, disabled: Model(id: "{flag}"), read: Model(id: "fixture.dial")), ])"#
        )
    } else {
        surface
    };
    let resolver = nested(module, &child);
    let acts = [Act::Press, Act::Travel(0.0, 14.0), Act::Release];
    let [(_, kept), (_, rebuilt)] = published(module, &resolver, Desk::mid, "demo/face", &acts);
    let step = UiEvent::Write {
        key: "fixture.dial".to_owned(),
        value: WriteValue::Step(3.5),
    };
    assert_eq!(rebuilt, [show(0), step]);
    assert_eq!(kept, rebuilt);
}

#[kithara::test]
fn one_update_keeps_the_first_finger_press() {
    let resolver = documents("page", RAIL);
    let (tab0, tab1) = retained(&resolver, Desk::mid(), "demo/tab0", &[], |ui, tab0| {
        (tab0, centre(ui.rect_of("demo/tab1").expect("tab1 stands")))
    });
    let ui = compiled(&resolver).expect("the rail must compile");
    let mut host = Immediate::mount(Desk::mid(), &ui, builtin::skin(), WINDOW);
    host.fingers_pressed((0, tab0), (1, tab1));
    assert_eq!(host.app().published, [show(0)]);
}

#[kithara::test]
#[case::replacement(r#"Optional(id: "slot", hidden: Model(id: "fixture.disabled"), child: {field}), {next}"#, &[Act::Disable], &[])]
#[case::outside(r#"Pressable(id: "pick", press: Command(id: "fixture.show1"), child: Spacer(id: "box", size: Some((w: Fixed(50.0), h: Fixed(40.0))))), {field}"#, &[Act::Travel(-50.0,0.0),Act::Press,Act::Release], &[show(1)])]
fn entry_stays_with_its_row(
    #[case] body: &str,
    #[case] tail: &[Act],
    #[case] expected: &[UiEvent],
) {
    let field = r#"Row(id: "first", size: (w: Fixed(50.0), h: Fixed(40.0)), background: BgFooter, entry: Model(id: "fixture.title"), write: Parameter(id: "fixture.dial"), children: [Spacer(id: "firstFace", size: Some((w: Fill, h: Fill)))])"#;
    let children = body
        .replace("{field}", field)
        .replace("{next}", &field.replace("first", "next"));
    let resolver = row("page", 0.0, 0.0, &children);
    let acts = [&CLICK[..], &CLICK, &[Act::Commit("128")], tail, &[ENTER]].concat();
    for (host, events) in published("page", &resolver, Desk::mid, "demo/firstFace", &acts) {
        assert_eq!(events, expected, "{host}");
    }
}
