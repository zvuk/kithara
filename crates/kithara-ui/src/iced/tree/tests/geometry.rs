use std::collections::BTreeMap;

use iced::{Size, widget::Space};
use kithara_test_utils::kithara;

use super::{
    Element, ExpandedNode, FrameCorners, Length, Published, Rendered, SizeSpec, Skin, apply_size,
    corner_radius, effective_size,
};
use crate::{
    builtin,
    expand::{Binding, BindingKind, BlockSpec, ControlSpec, MeasureSpec},
    ids::{InternId, Interner, SourceUri},
    module::{PopoverAlign, PopoverAt},
    size::{Dim, Snapshot, consts::DEFAULTS},
};

#[kithara::test]
fn fixed_size_spec_sets_both_element_axes() {
    let element: Element<'static, Published> = Space::new().into();
    let element = apply_size(
        Rendered::leading(element),
        Some(SizeSpec::new(Dim::Fixed(34.0), Dim::Fixed(6.0))),
    );

    assert_eq!(
        element.as_widget().size(),
        Size::new(Length::Fixed(34.0), Length::Fixed(6.0))
    );
}

#[kithara::test]
fn shrink_size_spec_reaches_the_toolkit() {
    let element: Element<'static, Published> =
        Space::new().width(Length::Fill).height(Length::Fill).into();
    let element = apply_size(
        Rendered::leading(element),
        Some(SizeSpec::new(Dim::Shrink, Dim::Fill)),
    );

    assert_eq!(
        element.as_widget().size(),
        Size::new(Length::Shrink, Length::Fill)
    );
}

fn timed(size: Option<SizeSpec>) -> (Skin, ExpandedNode) {
    let origin = SourceUri("tree-test.ron".to_owned());
    let skin = Skin::resolve(
        builtin::skin_doc().clone(),
        builtin::text_doc(),
        &origin,
        &builtin::resolver(),
    )
    .unwrap();
    let mut interner = Interner::new(1024);
    let id = interner.intern("cell", &origin).unwrap();
    let node = ExpandedNode::Control {
        context: None,
        art: None,
        path: id,
        id,
        spec: ControlSpec::Time,
        size,
        read: None,
        write: None,
    };
    (skin, node)
}

#[kithara::test]
fn a_declared_box_reaches_both_axes_unchanged() {
    let declared = SizeSpec::new(Dim::Fixed(40.0), Dim::Shrink);
    let (skin, node) = timed(Some(declared));

    assert_eq!(effective_size(&node, &skin, DEFAULTS), Some(declared));
}

#[kithara::test]
fn a_control_declaring_no_box_takes_the_one_its_skin_names() {
    let (skin, node) = timed(None);

    assert_eq!(
        effective_size(&node, &skin, DEFAULTS),
        Some(skin.document().deck.time_size)
    );
}

fn control(
    interner: &mut Interner,
    origin: &SourceUri,
    name: &str,
    size: SizeSpec,
) -> ExpandedNode {
    let id = interner.intern(name, origin).unwrap();
    ExpandedNode::Control {
        context: None,
        art: None,
        path: id,
        id,
        spec: ControlSpec::Time,
        size: Some(size),
        read: None,
        write: None,
    }
}

#[kithara::test]
fn a_wrapper_over_an_adaptive_node_measures_the_selected_branch() {
    let origin = SourceUri("tree-test.ron".to_owned());
    let skin = Skin::resolve(
        builtin::skin_doc().clone(),
        builtin::text_doc(),
        &origin,
        &builtin::resolver(),
    )
    .unwrap();
    let mut interner = Interner::new(1024);
    let narrow = SizeSpec::new(Dim::Fixed(34.0), Dim::Fixed(45.0));
    let wide = SizeSpec::new(Dim::Fixed(68.0), Dim::Fixed(45.0));
    let pressable = ExpandedNode::Pressable {
        context: None,
        art: None,
        path: interner.intern("bank", &origin).unwrap(),
        press: model(interner.intern("deck.eq.menu", &origin).unwrap()),
        secondary: None,
        double: None,
        button: None,
        hint: None,
        hover_background: None,
        child: Box::new(ExpandedNode::Adaptive {
            measure: MeasureSpec::Read(model(interner.intern("deck.eq.bands", &origin).unwrap())),
            size: None,
            base: Box::new(control(&mut interner, &origin, "three", narrow)),
            steps: vec![(4.0, control(&mut interner, &origin, "four", wide))],
        }),
    };

    assert_eq!(
        effective_size(&pressable, &skin, &Measured(Some(4.0))),
        Some(wide),
        "a press target takes the size of the branch that is drawn"
    );
    assert_eq!(
        effective_size(&pressable, &skin, &Measured(None)),
        Some(narrow),
        "nothing read leaves the base branch"
    );
}

struct Measured(Option<f32>);

impl Snapshot for Measured {
    fn hidden(&self, _: &BlockSpec) -> bool {
        false
    }

    fn measure(&self, _: &Binding) -> Option<f32> {
        self.0
    }
}

fn model(id: InternId) -> Binding {
    Binding {
        kind: BindingKind::Model,
        id,
        key: id,
        with: BTreeMap::new(),
    }
}

#[kithara::test]
fn a_popover_measures_its_anchor_and_a_pressable_its_child() {
    let origin = SourceUri("tree-test.ron".to_owned());
    let skin = Skin::resolve(
        builtin::skin_doc().clone(),
        builtin::text_doc(),
        &origin,
        &builtin::resolver(),
    )
    .unwrap();
    let mut interner = Interner::new(1024);
    let anchor = SizeSpec::new(Dim::Fixed(36.0), Dim::Fixed(36.0));
    let content = SizeSpec::new(Dim::Fixed(298.0), Dim::Fixed(400.0));
    let popover = ExpandedNode::Popover {
        path: interner.intern("menu", &origin).unwrap(),
        open: model(interner.intern("ui.menu.open", &origin).unwrap()),
        at: PopoverAt::Anchor,
        align: PopoverAlign::Start,
        anchor: Box::new(control(&mut interner, &origin, "burger", anchor)),
        content: Box::new(control(&mut interner, &origin, "pop", content)),
    };
    let pressable = ExpandedNode::Pressable {
        context: None,
        art: None,
        path: interner.intern("row", &origin).unwrap(),
        press: model(interner.intern("ui.menu.toggle", &origin).unwrap()),
        secondary: None,
        double: None,
        button: None,
        hint: None,
        hover_background: None,
        child: Box::new(control(&mut interner, &origin, "cell", content)),
    };

    assert_eq!(
        effective_size(&popover, &skin, DEFAULTS),
        Some(anchor),
        "the content is laid out in the overlay and never in flow"
    );
    assert_eq!(effective_size(&pressable, &skin, DEFAULTS), Some(content));
}

#[kithara::test]
fn a_window_corner_takes_the_skin_radius() {
    let skin = builtin::skin();

    let radius = corner_radius(
        FrameCorners {
            top_left: true,
            ..FrameCorners::EMPTY
        },
        skin,
    );

    assert_eq!(radius.top_left, skin.chrome.frame.radius);
}

#[kithara::test]
fn a_corner_the_layout_leaves_out_stays_square() {
    let radius = corner_radius(
        FrameCorners {
            top_left: true,
            ..FrameCorners::EMPTY
        },
        builtin::skin(),
    );

    assert_eq!(radius.top_right, 0.0);
}

#[kithara::test]
fn range_preserves_widget_fill_portion() {
    let element: Element<'static, Published> = Space::new()
        .width(Length::FillPortion(2))
        .height(Length::Fill)
        .into();
    let element = apply_size(
        Rendered::leading(element),
        Some(SizeSpec::new(
            Dim::Range {
                min: 20.0,
                max: None,
            },
            Dim::Fill,
        )),
    );

    assert_eq!(
        element.as_widget().size(),
        Size::new(Length::FillPortion(2), Length::Fill)
    );
}
