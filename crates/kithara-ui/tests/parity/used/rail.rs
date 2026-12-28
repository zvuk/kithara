use kithara_test_utils::kithara;
use kithara_ui::{render::UiEvent, skin::ColorRole, source::MemResolver};

use super::{
    dial::{
        Act, CLICK, Desk, ENTER, MODULES, SPACE, check, documents, immediate, painted, retained,
        rings, row,
    },
    modal::centre,
};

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
        check(&doc, "demo/tab1", &acts, tab.map(show).as_slice());
    }
}

#[kithara::test]
fn enter_and_space_activate_only_the_focused_tab_or_button() {
    let target = r#"Pressable(id: "switch", press: Command(id: "fixture.show1"), {fields} child: Spacer(id: "face", size: Some((w: Fixed(40.0), h: Fixed(18.0)))))"#;
    let fields =
        r#"button: (name: "Limiter on", active: Model(id: "fixture.front1")), hint: "Turn","#;
    let acts = [&CLICK[..], &[ENTER, SPACE]].concat();
    for module in MODULES {
        let rail = documents(module, RAIL);
        check(&rail, "demo/tab1", &acts, &[show(1), show(1), show(1)]);
        assert_eq!(rings(&rail, "demo/tab1", &CLICK), [0; 2], "in {module}");
        assert_eq!(rings(&rail, "demo/tab1", &acts), [1; 2], "in {module}");
        let button = |spec| row(module, 0.0, 10.0, &target.replace("{fields}", spec));
        let resolver = button(fields);
        retained(&resolver, Desk::at(0.5), "demo/face", &[], |ui, _| {
            let hint = ui.hovered_hint().map(|(text, _)| text);
            assert_eq!(hint.as_deref(), Some("Turn"), "in {module}");
        });
        for (resolver, times) in [(resolver, 3), (button(""), 1)] {
            check(&resolver, "demo/face", &acts, &vec![show(1); times]);
        }
    }
}

pub(super) fn nested_tab(layer: &str) -> MemResolver {
    let tab = super::dial::MASTER;
    let mut resolver = nested("page", &layer.replace("{tab}", tab));
    let bar = r#"(schema: "kithara.module", version: 1, id: "app-bar", chrome: Plain, root: Row(size: (w: Fill, h: Fill), gap: 0.0, pad: 0.0, children: [{tab}]))"#;
    resolver.insert("bar.kmodule.ron", &bar.replace("{tab}", tab));
    resolver
}

pub(super) fn step_surface(module: &str, disabled: Option<&str>, knob: bool) -> MemResolver {
    let face = if knob {
        r#"Knob(id: "face", style: Small, disabled: Model(id: "fixture.front0"), read: Model(id: "fixture.dial"))"#
    } else {
        r#"Spacer(id: "face", size: Some((w: Fixed(60.0), h: Fixed(42.0))))"#
    };
    let surface = r#"Row(id: "tempo", size: (w: Fixed(60.0), h: Fixed(42.0)), gap: 0.0, pad: 0.0, write: Parameter(id: "fixture.dial"), children: [{face}])"#;
    let surface = surface.replace("{face}", face);
    let Some(flag) = disabled else {
        return nested(module, &surface);
    };
    let pair = r#"Row(gap: 0.0, pad: 0.0, children: [{surface}, Knob(id: "dial", style: Small, disabled: Model(id: "{flag}"), read: Model(id: "fixture.dial")), ])"#;
    let child = pair.replace("{surface}", &surface).replace("{flag}", flag);
    nested(module, &child)
}

#[kithara::test]
fn one_update_keeps_the_first_finger_press() {
    let resolver = documents("page", RAIL);
    let (tab0, tab1) = retained(&resolver, Desk::at(0.5), "demo/tab0", &[], |ui, tab0| {
        (tab0, centre(ui.rect_of("demo/tab1").expect("tab1 stands")))
    });
    immediate(&resolver, Desk::at(0.5), tab0, &[], |host| {
        host.fingers_pressed((0, tab0), (1, tab1));
        assert_eq!(host.app().published, [show(0)]);
    });
}

pub(super) fn entry_rows(body: &str) -> MemResolver {
    let field = r#"Row(id: "first", size: (w: Fixed(50.0), h: Fixed(40.0)), background: BgFooter, entry: Model(id: "fixture.title"), write: Parameter(id: "fixture.dial"), children: [Spacer(id: "firstFace", size: Some((w: Fill, h: Fill)))])"#;
    let children = body
        .replace("{field}", field)
        .replace("{next}", &field.replace("first", "next"));
    row("page", 0.0, 0.0, &children)
}

const FILL: ColorRole = ColorRole::Danger;
const MARK: ColorRole = ColorRole::Success;
const AWAY: Act = Act::Travel(50.0, 0.0);
const BACK: Act = Act::Travel(-50.0, 0.0);
const COVER: [Act; 2] = [Act::Disable, Act::Enable];

/// A target with an opaque mark at its left edge.
fn cell(fields: &str) -> String {
    format!(
        r#"Pressable(id: "cell", press: Command(id: "fixture.show1"), {fields}
            child: Row(size: (w: Fixed(40.0), h: Fixed(18.0)), gap: 0.0, pad: 0.0, children: [
                Row(size: (w: Fixed(4.0), h: Fill), background: Success, children: []),
                Spacer(id: "face", size: Some((w: Fill, h: Fill))),
            ]))"#
    )
}

#[kithara::test]
#[case::at_rest("{cell}", &[], &[FILL, MARK])]
#[case::pressed("{cell}", &CLICK, &[FILL, MARK])]
#[case::over_an_opaque_child("{cell}", &[Act::Travel(-20.0, 0.0)], &[FILL, MARK])]
#[case::left("{cell}", &[AWAY], &[MARK])]
#[case::entered_again("{cell}", &[AWAY, BACK], &[FILL, MARK])]
#[case::under_a_menu(MENU, &COVER[..1], &[MARK])]
#[case::after_a_menu(MENU, &COVER, &[FILL, MARK])]
#[case::under_a_window(SCRIM, &COVER[..1], &[MARK])]
#[case::after_a_window(SCRIM, &COVER, &[FILL, MARK])]
#[case::hidden(SHUT, &COVER[..1], &[])]
#[case::shown_again(SHUT, &COVER, &[FILL, MARK])]
#[case::on_a_nested_target(NESTED, &[], &[FILL, MARK])]
#[case::beside_a_nested_target(NESTED, &[Act::Travel(30.0, 0.0)], &[FILL])]
fn a_hover_background_stands_behind_its_target_only_under_the_pointer(
    #[case] root: &str,
    #[case] acts: &[Act],
    #[case] inks: &[ColorRole],
) {
    let root = root.replace("{cell}", &cell("hover_background: Danger,"));
    for module in MODULES {
        let drawn = painted(
            &row(module, 0.0, 10.0, &root),
            "demo/face",
            acts,
            [FILL, MARK],
        );
        assert_eq!(drawn, [inks; 2], "in {module}");
    }
}

const MENU: &str = r#"Column(gap: 0.0, pad: 0.0, children: [
    Popover(id: "menu", open: Model(id: "fixture.disabled"), align: Start,
        anchor: Spacer(id: "anchor", size: Some((w: Fixed(40.0), h: Fixed(10.0)))),
        content: Spacer(id: "body", size: Some((w: Fixed(80.0), h: Fixed(60.0))))),
    {cell},
])"#;
const SCRIM: &str = r#"{cell}, Modal(id: "settings", open: Model(id: "fixture.disabled"),
    close: Command(id: "fixture.show2"),
    content: Spacer(id: "body", size: Some((w: Fixed(50.0), h: Fixed(40.0)))))"#;
const SHUT: &str = r#"Optional(id: "shut", hidden: Model(id: "fixture.disabled"), child: {cell})"#;
const NESTED: &str = r#"Pressable(id: "outer", press: Command(id: "fixture.show0"), hover_background: Danger,
    child: Row(size: (w: Fixed(80.0), h: Fixed(18.0)), gap: 0.0, pad: 0.0, children: [
        Pressable(id: "inner", press: Command(id: "fixture.show1"), hover_background: Success,
            child: Spacer(id: "face", size: Some((w: Fixed(20.0), h: Fill)))),
    ]))"#;

#[kithara::test]
fn a_hover_background_keeps_the_box_and_the_command_of_its_target() {
    for module in MODULES {
        let [plain, filled] =
            ["", "hover_background: Danger,"].map(|fields| row(module, 0.0, 10.0, &cell(fields)));
        assert_eq!(
            painted(&plain, "demo/face", &[], [FILL, MARK]),
            [[MARK]; 2],
            "in {module}"
        );
        let [bare, lit] = [&plain, &filled].map(|resolver| {
            retained(resolver, Desk::at(0.5), "demo/face", &[], |ui, aim| {
                (ui.rect_of("demo/face"), aim)
            })
        });
        assert_eq!(bare, lit, "in {module}");
        check(&filled, "demo/face", &CLICK, &[show(1)]);
        let [inside, left] = [&[][..], &[AWAY]]
            .map(|acts| immediate(&filled, Desk::at(0.5), lit.1, acts, |host| host.frames()));
        assert!(inside < left, "the fill goes in {module}");
    }
}
