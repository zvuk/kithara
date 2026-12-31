use kithara_test_utils::kithara;
use kithara_ui::{
    builtin,
    envelope::{DocKind, probe},
    error::UiDocError,
    ids::{DocId, SourceUri},
    render::Skin,
    skin::{FontFamily, parse_skin, parse_skin_over},
    source::SourceResolver,
};

fn origin() -> SourceUri {
    SourceUri("kithara-dark.kskin.ron".to_owned())
}

fn dark_skin() -> String {
    builtin::resolver()
        .load(None, builtin::DARK_SKIN_PATH)
        .expect("the shipped folder holds the dark skin")
        .text
}

#[kithara::test]
fn builtin_skin_parses_every_required_section() {
    let document = parse_skin(&dark_skin(), &origin()).unwrap();

    assert_eq!(document.id, DocId("kithara-dark".to_owned()));
}

#[kithara::test]
fn every_shipped_skin_resolves_under_its_own_name() {
    let names: Vec<&str> = builtin::skins().iter().map(Skin::id).collect();

    assert_eq!(
        names,
        [
            "kithara-dark",
            "kithara-light",
            "kithara-neon",
            "kithara-soft"
        ]
    );
}

#[kithara::test]
fn a_skin_written_over_the_dark_one_keeps_its_measurements() {
    let [dark, light, ..] = builtin::skins() else {
        panic!("the crate must ship a dark skin and a skin written over it")
    };

    assert_ne!(light.palette.bg, dark.palette.bg);
    assert_eq!(light.chrome.header_height, dark.chrome.header_height);
}

#[kithara::test]
fn a_skin_may_restate_one_measurement_of_a_section() {
    let [dark, _, neon, ..] = builtin::skins() else {
        panic!("the crate must ship a dark skin and a neon one written over it")
    };

    assert_ne!(neon.nav.item_height, dark.nav.item_height);
    assert_eq!(neon.nav.icon_size, dark.nav.icon_size);
}

fn soft() -> &'static Skin {
    builtin::skins()
        .iter()
        .find(|skin| skin.id() == "kithara-soft")
        .unwrap_or_else(|| panic!("the crate must ship the soft skin"))
}

#[kithara::test]
fn a_frame_blanket_reaches_a_frame_the_skin_never_names() {
    assert_eq!(soft().table.badge_frame.radius, 12.0);
}

#[kithara::test]
fn a_frame_blanket_reaches_a_frame_nested_in_another_value() {
    assert_eq!(soft().wave.overlay.art_frame.radius, 12.0);
}

#[kithara::test]
fn a_stated_frame_wins_over_the_blanket_around_it() {
    assert_eq!(soft().fader.rail_frame.radius, 3.0);
}

#[kithara::test]
fn a_role_blanket_reaches_a_role_a_section_holds() {
    assert_eq!(soft().window.titlebar_text.font, FontFamily::Sans);
}

#[kithara::test]
fn a_role_blanket_leaves_the_rest_of_the_role_alone() {
    let [dark, ..] = builtin::skins() else {
        panic!("the crate must ship a dark skin")
    };

    assert_eq!(
        soft().window.titlebar_text.size,
        dark.window.titlebar_text.size
    );
}

#[kithara::test]
fn a_stated_role_wins_over_the_blanket_around_it() {
    assert_eq!(soft().text.section.font, FontFamily::Display);
}

#[kithara::test]
fn skin_envelope_is_probed_as_skin() {
    let envelope = probe(&dark_skin(), &origin()).unwrap();

    assert_eq!(envelope.kind, DocKind::Skin);
}

#[kithara::test]
fn unknown_skin_field_is_rejected() {
    let text = dark_skin().replacen(
        "id: \"kithara-dark\",",
        "id: \"kithara-dark\", unknown: 1,",
        1,
    );
    let error = parse_skin(&text, &origin()).unwrap_err();

    assert!(matches!(error, UiDocError::Syntax { .. }));
}

#[kithara::test]
fn a_required_skin_field_is_rejected_when_missing() {
    for line in [
        "        body_fill: BgSelect,\n",
        "        rail_height: 6.0,\n",
        "        header_height: 26.0,\n",
    ] {
        let text = dark_skin().replacen(line, "", 1);
        let error = parse_skin(&text, &origin()).unwrap_err();

        assert!(
            matches!(error, UiDocError::Syntax { .. }),
            "a skin without `{}` must be refused",
            line.trim()
        );
    }
}

#[kithara::test]
fn malformed_skin_hex_has_typed_error() {
    let text = dark_skin().replacen("#12121f", "#12xx1f", 1);
    let error = parse_skin(&text, &origin()).unwrap_err();

    assert!(matches!(
        error,
        UiDocError::BadColor { origin, value }
            if origin == self::origin() && value == "#12xx1f"
    ));
}

#[kithara::test]
#[case::zero_step("tick_step: 0.0", "scroll.rack.tick_step")]
#[case::endless_tick("tick_width: inf", "scroll.rack.tick_width")]
#[case::negative_height("tick_height: -1.0", "scroll.rack.tick_height")]
#[case::negative_lane("lane: -7.0", "scroll.rack.lane")]
#[case::negative_length("min_length: -8.0", "scroll.rack.min_length")]
fn rack_geometry_that_cannot_be_drawn_is_refused(#[case] line: &str, #[case] field: &str) {
    let (name, _) = line.split_once(':').expect("a case names its field");
    let rest = [
        "lane: 7.0",
        "min_length: 18.0",
        "tick_height: 4.0",
        "tick_step: 7.0",
        "tick_width: 2.0",
    ]
    .into_iter()
    .filter(|kept| !kept.starts_with(name))
    .collect::<Vec<_>>()
    .join(", ");
    refuse(
        "scroll",
        &format!("rack: (thumb: Line, tick: LineInner, {rest}, {line})"),
        field,
    );
}

#[kithara::test]
#[case::unknown_width("width: NaN", "scroll.width")]
#[case::negative_inset("inset: -1.0", "scroll.inset")]
#[case::negative_length("min_length: -8.0", "scroll.min_length")]
fn bar_geometry_that_cannot_be_drawn_is_refused(#[case] line: &str, #[case] field: &str) {
    refuse("scroll", line, field);
}

#[kithara::test]
#[case::no_detent("detent: 0.0", "bipolar_knob.detent")]
#[case::unknown_detent("detent: NaN", "bipolar_knob.detent")]
#[case::floor_on_the_detent("floor: 0.04", "bipolar_knob.floor")]
#[case::floor_at_full_travel("floor: 1.0", "bipolar_knob.floor")]
#[case::step_inside_the_detent("step: 0.04", "bipolar_knob.step")]
#[case::endless_step("step: inf", "bipolar_knob.step")]
#[case::no_travel("drag_range: 0.0", "bipolar_knob.drag_range")]
#[case::hidden_amount("coded_side: 100.0", "bipolar_knob.coded_side")]
#[case::negative_tick("tick_length: -1.0", "bipolar_knob.tick_length")]
#[case::no_tick_length("tick_length: 0.0", "bipolar_knob.tick_length")]
#[case::no_tick_width("tick_width: 0.0", "bipolar_knob.tick_width")]
#[case::pointer_past_the_rim("coded_indicator_start: 1.0", "bipolar_knob.coded_indicator_start")]
#[case::negative_side("size: (w: Fixed(-42.0), h: Fixed(42.0))", "bipolar_knob.size")]
#[case::negative_least(
    "size: (w: Range(min: -10.0, max: Some(5.0)), h: Fill)",
    "bipolar_knob.size"
)]
#[case::unknown_code(
    "code_text: (font: Mono, weight: Normal, size: NaN, spacing: 0.0, color: Text)",
    "bipolar_knob.code_text"
)]
#[case::negative_amount(
    "amount_text: (font: Mono, weight: Normal, size: -7.0, spacing: 0.0, color: Text)",
    "bipolar_knob.amount_text"
)]
fn a_signed_dial_that_cannot_work_is_refused(#[case] line: &str, #[case] field: &str) {
    refuse("bipolar_knob", line, field);
}

#[kithara::test]
#[case::unknown_fine_drag("fine_drag: NaN", "knob.fine_drag")]
#[case::body_past_the_arc("body_ratio: 2.0", "knob.body_ratio")]
#[case::arc_past_a_turn("sweep_angle: 7.0", "knob.sweep_angle")]
#[case::arc_of_a_full_turn("sweep_angle: 6.2831855", "knob.sweep_angle")]
#[case::narrow_gap("start_angle: 1.712389, sweep_angle: 6.0", "knob.sweep_angle")]
#[case::active_arc_in_gap("start_angle: 2.35614, sweep_angle: 4.7125435", "knob.sweep_angle")]
#[case::arc_over_the_bottom("start_angle: 0.0", "knob.start_angle")]
#[case::arc_off_the_top_tick("start_angle: 3.1415927", "knob.start_angle")]
#[case::arc_from_the_bottom("start_angle: 1.5707964, sweep_angle: 6.2831", "knob.start_angle")]
#[case::arc_to_the_bottom("start_angle: 1.5708818, sweep_angle: 6.2831", "knob.sweep_angle")]
#[case::over_the_bottom("sweep_angle: 5.5", "knob.sweep_angle")]
#[case::over_the_readout("sweep_angle: 5.49", "knob.sweep_angle")]
#[case::many_turns("start_angle: 10000013.0, sweep_angle: 4.0", "knob.sweep_angle")]
#[case::rounded_span("start_angle: 10000012.0, sweep_angle: 3.6", "knob.sweep_angle")]
#[case::collapsed("start_angle: 134217728.0, sweep_angle: 4.0", "knob.sweep_angle")]
#[case::past_the_window("start_angle: 0.00007, sweep_angle: 0.78542817", "knob.start_angle")]
#[case::half_arc_beyond("start_angle: 2.8, sweep_angle: 4.2686834", "knob.sweep_angle")]
#[case::negative_ring("track_width: -2.0", "knob.track_width")]
#[case::invisible_ring("track_width: 0.0", "knob.track_width")]
#[case::opaque_past_one("disabled_alpha: 1.5", "knob.disabled_alpha")]
fn a_shared_dial_that_cannot_work_is_refused(#[case] line: &str, #[case] field: &str) {
    refuse("knob", line, field);
}

#[kithara::test]
fn shared_text_metrics_must_fit_the_dial() {
    refuse("text_roles", "size: NaN", "knob.label_text");
}

#[kithara::test]
#[case::no_ring("dual_ring_knob", "ring_width: 0.0", "dual_ring_knob.ring_width")]
#[case::negative_ring("dual_ring_knob", "ring_width: -3.0", "dual_ring_knob.ring_width")]
#[case::no_disc(
    "dual_ring_knob",
    "inner_disc_ratio: 0.0",
    "dual_ring_knob.inner_disc_ratio"
)]
#[case::disc_over_the_ring(
    "dual_ring_knob",
    "inner_disc_ratio: 1.0",
    "dual_ring_knob.inner_disc_ratio"
)]
#[case::unknown_disc(
    "dual_ring_knob",
    "inner_disc_ratio: NaN",
    "dual_ring_knob.inner_disc_ratio"
)]
#[case::no_travel("dual_ring_knob", "drag_range: 0.0", "dual_ring_knob.drag_range")]
#[case::negative_touch("dual_ring_knob", "touch_slop: -1.0", "dual_ring_knob.touch_slop")]
#[case::zero_touch("dual_ring_knob", "touch_slop: 0.0", "dual_ring_knob.touch_slop")]
#[case::long_touch("dual_ring_knob", "touch_slop: 10.0", "dual_ring_knob.touch_slop")]
#[case::endless_touch("dual_ring_knob", "touch_slop: inf", "dual_ring_knob.touch_slop")]
#[case::no_list(
    "dual_ring_knob",
    "menu_item_height: 0.0",
    "dual_ring_knob.menu_item_height"
)]
#[case::flat_dial(
    "dual_ring_knob",
    "step_size: (w: Fixed(42.0), h: Fixed(0.0))",
    "dual_ring_knob.step_size"
)]
#[case::flat_bar(
    "route_bar",
    "size: (w: Fixed(132.0), h: Fixed(0.0))",
    "route_bar.size"
)]
#[case::no_step("route_bar", "step: 0.0", "route_bar.step")]
#[case::negative_padding("route_bar", "mode_padding: -4.0", "route_bar.mode_padding")]
fn a_control_of_a_mode_that_cannot_work_is_refused(
    #[case] section: &str,
    #[case] line: &str,
    #[case] field: &str,
) {
    refuse(section, line, field);
}

#[kithara::test]
fn every_shipped_skin_inherits_the_routing_controls() {
    let [dark, themes @ ..] = builtin::skins() else {
        panic!("the crate must ship a dark skin")
    };

    assert_eq!(
        (dark.bipolar_knob.detent, dark.bipolar_knob.floor),
        (0.04, 0.1)
    );
    for theme in themes {
        let mut dial = theme.bipolar_knob;
        dial.code_text = dark.bipolar_knob.code_text;
        dial.amount_text = dark.bipolar_knob.amount_text;
        assert_eq!(dial, dark.bipolar_knob, "{}", theme.id());

        let mut ring = theme.dual_ring_knob;
        ring.code_text = dark.dual_ring_knob.code_text;
        ring.amount_text = dark.dual_ring_knob.amount_text;
        ring.menu_text = dark.dual_ring_knob.menu_text;
        ring.menu_title_text = dark.dual_ring_knob.menu_title_text;
        assert_eq!(ring, dark.dual_ring_knob, "{}", theme.id());

        let mut bar = theme.route_bar;
        bar.value_text = dark.route_bar.value_text;
        bar.mode_text = dark.route_bar.mode_text;
        assert_eq!(bar, dark.route_bar, "{}", theme.id());
    }
}

fn refuse(section: &str, line: &str, field: &str) {
    for text in [
        format!(r#"(schema: "kithara.skin", version: 1, id: "bad", {section}: ({line}))"#),
        format!(
            r#"(schema: "kithara.skin", version: 1, id: "bad",
                overrides: {{"demo/fx": ({section}: ({line}))}})"#
        ),
    ] {
        let Err(error) = parse_skin_over(builtin::skin_doc(), &text, &origin()) else {
            panic!("{line} must be refused");
        };

        assert!(
            matches!(error, UiDocError::BadSkinMetric { field: named, .. } if named == field),
            "`{line}` must be refused as {field}: {error}"
        );
    }
}

#[kithara::test]
fn a_dial_with_rounded_angles_within_tolerance_is_accepted() {
    for line in [
        "start_angle: 2.35619, sweep_angle: 4.71238",
        "start_angle: 2.35620, sweep_angle: 4.712398",
    ] {
        for text in [
            format!(r#"(schema: "kithara.skin", version: 1, id: "clear", knob: ({line}))"#),
            format!(
                r#"(schema: "kithara.skin", version: 1, id: "clear",
                    overrides: {{"demo/fx": (knob: ({line}))}})"#
            ),
        ] {
            let parsed = parse_skin_over(builtin::skin_doc(), &text, &origin());
            assert!(parsed.is_ok(), "{line} must be accepted: {text}");
        }
    }
}

#[kithara::test]
fn resolution_refuses_rack_geometry_built_in_code() {
    let mut document = builtin::skin_doc().clone();
    document.scroll.rack.tick_step = 0.0;
    let resolved = Skin::resolve(
        document,
        builtin::text_doc(),
        &origin(),
        &builtin::resolver(),
    );

    assert!(matches!(
        resolved,
        Err(UiDocError::BadSkinMetric { field, .. }) if field == "scroll.rack.tick_step"
    ));
}
