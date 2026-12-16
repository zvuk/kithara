use kithara_test_utils::kithara;

use super::{
    FontFamily, FontWeight, SkinLayer,
    controls::*,
    palette::ColorRole,
    primitives::{FrameSkin, StateColors, TextCase, TextRoleSkin},
};
use crate::{builtin, doc::ron_io, layout::FrameSides, size::SizeSpec};

const fn mono(size: f32, spacing: f32, color: ColorRole) -> TextRoleSkin {
    TextRoleSkin {
        size,
        spacing,
        color,
        font: FontFamily::Mono,
        weight: FontWeight::Normal,
        case: TextCase::AsWritten,
        elide: None,
    }
}

#[kithara::test]
fn menu_holds_exactly_the_declared_glyph_sizes() {
    assert_eq!(
        builtin::skin_doc().menu,
        MenuSkin {
            icon_color: ColorRole::Text,
            icon_size: 11.0,
            burger_icon_size: 14.0,
            small_icon_size: 10.0,
            cell_icon_size: 9.0,
        }
    );
}

#[kithara::test]
fn the_mono_pair_transcribes_the_design_defaults() {
    let text = builtin::skin_doc().text;

    assert_eq!(text.mono, mono(10.0, 0.0, ColorRole::TextDim));
    assert_eq!(text.caption, mono(7.0, 0.08, ColorRole::Muted));
}

#[kithara::test]
fn control_patches_keep_their_compact_ron_fields_in_wire_order() {
    let ron = ron_io::options();
    let knob = KnobPatch {
        track_width: Some(0.0),
        ..KnobPatch::default()
    };
    let button = ButtonPatch {
        primary_portion: Some(0),
        ..ButtonPatch::default()
    };
    assert_eq!(
        ron.to_string(&knob).expect("serializable knob patch"),
        "(body_border:None,body_border_width:None,body_fill:None,body_ratio:None,\
         drag_range:None,indicator_color:None,indicator_width:None,label_gap:None,\
         label_height:None,label_text:None,neutral_angle:None,outer_inset:None,size:None,\
         start_angle:None,sweep_angle:None,track_alpha:None,track_color:None,track_width:0.0,\
         value_color:None,wheel_step:None)"
    );
    assert_eq!(
        ron.to_string(&button).expect("serializable button patch"),
        "(dim_text_color:None,fill:None,frame:None,icon_gap:None,icon_size:None,\
         micro_icon_size:None,micro_size:None,padding_x:None,padding_y:None,primary_fill:None,\
         primary_frame:None,primary_portion:0,primary_text:None,size:None,text:None,\
         transport_fill:None,transport_icon_size:None,transport_portion:None,transport_sides:None)"
    );
}

macro_rules! check_fields {
    ($base:expr, $patch:ident, $($field:ident: $value:expr),+ $(,)?) => {{
        let base = $base;
        let ron = ron_io::options();
        $(
            let mut expected = base;
            expected.$field = $value;
            assert_ne!(base, expected, stringify!($field));
            let patch = $patch {
                $field: Some(expected.$field),
                ..$patch::default()
            };
            let wire = ron.to_string(&patch).expect("serializable patch");
            let decoded: $patch = ron.from_str(&wire).expect("round-trip patch");
            assert_eq!(decoded, patch, stringify!($field));
            let mut actual = base;
            actual.patch(decoded);
            assert_eq!(actual, expected, stringify!($field));
        )+
    }};
}

#[kithara::test]
fn knob_fields_round_trip_and_apply_independently() {
    check_fields! {
        builtin::skin_doc().knob, KnobPatch,
        body_border: ColorRole::Danger,
        body_border_width: 0.0,
        body_fill: ColorRole::Danger,
        body_ratio: 0.0,
        drag_range: 0.0,
        indicator_color: ColorRole::Danger,
        indicator_width: 0.0,
        label_gap: 0.0,
        label_height: 0.0,
        label_text: mono(13.0, 0.0, ColorRole::Danger),
        neutral_angle: 0.0,
        outer_inset: 0.0,
        size: SizeSpec::FILL,
        start_angle: 0.0,
        sweep_angle: 0.0,
        track_alpha: 0.0,
        track_color: ColorRole::Danger,
        track_width: 0.0,
        value_color: ColorRole::Danger,
        wheel_step: 0.0,
    }
}

#[kithara::test]
fn button_fields_round_trip_and_apply_independently() {
    let fill = StateColors {
        hovered: None,
        idle: Some(ColorRole::Danger),
        pressed: None,
    };
    let frame = FrameSkin {
        border: ColorRole::Danger,
        border_width: 0.0,
        radius: 3.0,
    };
    check_fields! {
        builtin::skin_doc().button, ButtonPatch,
        dim_text_color: ColorRole::Danger,
        fill: fill,
        frame: frame,
        icon_gap: 0.0,
        icon_size: 0.0,
        micro_icon_size: 0.0,
        micro_size: 0.0,
        padding_x: 0.0,
        padding_y: 1.0,
        primary_fill: fill,
        primary_frame: frame,
        primary_portion: 0,
        primary_text: mono(13.0, 0.0, ColorRole::Danger),
        size: SizeSpec::FILL,
        text: mono(13.0, 0.0, ColorRole::Danger),
        transport_fill: fill,
        transport_icon_size: 0.0,
        transport_portion: 0,
        transport_sides: FrameSides::default(),
    }
}

#[kithara::test]
fn control_patches_preserve_absent_values_and_reject_unknown_fields() {
    let ron = ron_io::options();
    let base = builtin::skin_doc();
    let mut knob = base.knob;
    let mut button = base.button;
    knob.patch(ron.from_str("(body_fill:None)").expect("absent color"));
    button.patch(ron.from_str("(fill:None)").expect("absent fill"));
    assert_eq!(knob, base.knob);
    assert_eq!(button, base.button);
    assert!(ron.from_str::<KnobPatch>("(unknown:0)").is_err());
    assert!(ron.from_str::<ButtonPatch>("(unknown:0)").is_err());
    assert!(ron.from_str::<ButtonPatch>("(frame:(radius:0))").is_err());
}

#[kithara::test]
fn button_replaces_whole_nested_values_including_defaults() {
    let mut button = builtin::skin_doc().button;
    button.patch(
        ron_io::options()
            .from_str("(fill:(idle:None),transport_sides:(right:false))")
            .expect("nested patch"),
    );
    assert_eq!(
        button.fill,
        StateColors {
            hovered: None,
            idle: None,
            pressed: None,
        }
    );
    assert_eq!(
        button.transport_sides,
        FrameSides {
            top: true,
            right: false,
            bottom: true,
            left: true,
        }
    );
}

#[kithara::test]
fn control_sections_override_common_frames_and_text() {
    let layer: SkinLayer = ron_io::options()
        .from_str(
            "(frames:(radius:6.0),text_roles:(color:Danger),
              button:(frame:(border:Line,border_width:1.0,radius:0.0)),
              knob:(label_text:(color:Text,font:Mono,size:13.0,spacing:0.0,weight:Normal)))",
        )
        .expect("common and section patches");
    let mut doc = builtin::skin_doc().clone();
    layer.apply(&mut doc);
    assert_eq!(doc.button.primary_frame.radius, 6.0);
    assert_eq!(doc.button.frame.radius, 0.0);
    assert_eq!(doc.button.text.color, ColorRole::Danger);
    assert_eq!(doc.knob.label_text, mono(13.0, 0.0, ColorRole::Text));
}
