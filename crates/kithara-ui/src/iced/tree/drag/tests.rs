use iced::{
    Element, Event, Length, Point, Renderer, Size,
    advanced::{
        Shell,
        clipboard::Null,
        layout::{self, Layout, Limits},
        widget::Tree,
    },
    keyboard::{
        self, Key, Location, Modifiers,
        key::{Code, Named, Physical},
    },
    mouse::Cursor,
    touch::{Event as Touch, Finger},
    widget::{Space, container, row},
};
use kithara_test_utils::kithara;

use super::{Root, drag_root};
use crate::{
    builtin,
    draw::{Pt, Transform},
    iced::{
        immediate::{Custom, Viewport},
        testing::headless_renderer,
        tree::measure::{Flex, Measured},
    },
    interact::{PointerPhase, ScrollAxis},
    module::MeasureAxis,
    render::{
        Published, ScrollSnap, SnapMode, UiEvent, WriteValue,
        custom::{CustomKinds, PairAction, Size2, Surface, TwoAxis},
        document::{Band, GroupMount, Measured as Plan},
    },
    size::SizeSpec,
};

fn kinds() -> CustomKinds {
    CustomKinds::default().with(
        "pair",
        || {
            let surface =
                Surface::rectangle(Size2::new(100.0, 100.0), [5.0; 4], Size2::new(10.0, 10.0))
                    .expect("surface");
            TwoAxis::new(7, ["X", "Y"], [0.5; 2], 0.25, surface).expect("pair")
        },
        |action| {
            let (key, [x, y]) = match action {
                PairAction::Preview(_, pair) => ("preview", pair),
                PairAction::Commit(_, pair) => ("commit", pair),
                PairAction::Cancel(_, pair) => ("cancel", pair),
                _ => panic!("edit action"),
            };
            UiEvent::Write {
                key: key.into(),
                value: WriteValue::Point(Pt { x, y }),
            }
        },
    )
}

fn pad<'a>(kinds: &'a CustomKinds, path: &'a str) -> Element<'a, Published> {
    Custom::new("pair", Some(kinds), builtin::skin())
        .posed(path, Transform::IDENTITY)
        .into()
}

fn layout(
    element: &mut Element<'_, Published>,
    tree: &mut Tree,
    renderer: &Renderer,
    width: f32,
) -> layout::Node {
    element.as_widget_mut().layout(
        tree,
        renderer,
        &Limits::new(Size::ZERO, Size::new(width, 100.0)),
    )
}

fn touch(id: u64, phase: PointerPhase, x: f32) -> Event {
    let id = Finger(id);
    let position = Point::new(x, 50.0);
    Event::Touch(match phase {
        PointerPhase::Down => Touch::FingerPressed { id, position },
        PointerPhase::Up => Touch::FingerLifted { id, position },
        _ => panic!("press or release"),
    })
}

fn key(named: Named) -> Event {
    Event::Keyboard(keyboard::Event::KeyPressed {
        key: Key::Named(named),
        modified_key: Key::Named(named),
        physical_key: Physical::Code(Code::ArrowRight),
        location: Location::Standard,
        modifiers: Modifiers::default(),
        text: None,
        repeat: false,
    })
}

fn send(
    element: &mut Element<'_, Published>,
    tree: &mut Tree,
    node: &layout::Node,
    renderer: &Renderer,
    event: &Event,
) -> Vec<Published> {
    let mut messages = Vec::new();
    element.as_widget_mut().update(
        tree,
        event,
        Layout::new(node),
        Cursor::Unavailable,
        renderer,
        &mut Null,
        &mut Shell::new(&mut messages),
        &node.bounds(),
    );
    messages
}

fn write(key: &str) -> Published {
    Published::Host(UiEvent::Write {
        key: key.into(),
        value: WriteValue::Point(Pt { x: 0.5, y: 0.5 }),
    })
}

#[kithara::test]
#[case::band(false)]
#[case::adaptive(true)]
fn hiding_a_pair_queues_one_cancel_before_discard(#[case] adaptive: bool) {
    let kinds = kinds();
    let renderer = headless_renderer();
    let child: Element<'_, Published> = if adaptive {
        Measured::new(
            vec![Space::new().into(), pad(&kinds, "pair")],
            Plan {
                axis: MeasureAxis::Width,
                size: SizeSpec::FILL,
                steps: vec![150.0],
            },
            Size::new(Length::Fill, Length::Fill),
        )
        .into()
    } else {
        Flex::row([GroupMount {
            band: Band::new(150.0, None),
            block: None,
            minimum: None,
            maximum: None,
            floats: false,
            output: pad(&kinds, "pair"),
        }])
        .measure(Some(MeasureAxis::Width))
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    };
    let mut element = drag_root(child, builtin::skin());
    let mut tree = Tree::new(&element);
    let node = layout(&mut element, &mut tree, &renderer, 200.0);
    let messages = send(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        &touch(1, PointerPhase::Down, 100.0),
    );
    assert!(
        matches!(messages.as_slice(), [Published::Host(UiEvent::Write { key, .. })] if key == "preview")
    );
    let node = layout(&mut element, &mut tree, &renderer, 100.0);
    assert_eq!(tree.state.downcast_ref::<Root>().pending, [write("cancel")]);
    assert_eq!(
        send(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            &touch(1, PointerPhase::Up, 100.0)
        ),
        [write("cancel")]
    );
    assert!(
        send(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            &touch(1, PointerPhase::Up, 100.0)
        )
        .is_empty()
    );
}

#[kithara::test]
#[case::same_path("first", "commit")]
#[case::new_path("second", "cancel")]
fn a_reconciled_capture_follows_only_its_original_path(#[case] path: &str, #[case] terminal: &str) {
    let kinds = kinds();
    let renderer = headless_renderer();
    let mut element = drag_root(pad(&kinds, "first"), builtin::skin());
    let mut tree = Tree::new(&element);
    let node = layout(&mut element, &mut tree, &renderer, 100.0);
    assert_eq!(
        send(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            &touch(1, PointerPhase::Down, 50.0)
        ),
        [write("preview")]
    );
    let mut replacement = drag_root(pad(&kinds, path), builtin::skin());
    replacement.as_widget().diff(&mut tree);
    let node = layout(&mut replacement, &mut tree, &renderer, 100.0);
    assert_eq!(
        send(
            &mut replacement,
            &mut tree,
            &node,
            &renderer,
            &touch(1, PointerPhase::Up, 50.0)
        ),
        [write(terminal)]
    );
    assert_eq!(
        send(
            &mut replacement,
            &mut tree,
            &node,
            &renderer,
            &touch(2, PointerPhase::Down, 50.0)
        ),
        [write("preview")]
    );
    assert_eq!(
        send(
            &mut replacement,
            &mut tree,
            &node,
            &renderer,
            &touch(2, PointerPhase::Up, 50.0)
        ),
        [write("commit")]
    );
}

#[kithara::test]
fn an_independently_admitted_pair_keeps_its_release_and_blocks_page_keys() {
    let kinds = kinds();
    let renderer = headless_renderer();
    let snap = ScrollSnap::builder()
        .axis(ScrollAxis::Horizontal)
        .snap(SnapMode::Page)
        .keys(vec![1, 2])
        .build();
    let child = row![
        container(pad(&kinds, "pair")).width(100).height(100),
        Space::new().width(100).height(100)
    ];
    let viewport = Viewport::new(
        child.into(),
        Length::Fixed(100.0),
        Length::Fixed(100.0),
        builtin::skin(),
    )
    .bind("pages", Some(&snap));
    let mut element = drag_root(
        container(viewport).width(300).height(100).into(),
        builtin::skin(),
    );
    let mut tree = Tree::new(&element);
    let node = layout(&mut element, &mut tree, &renderer, 300.0);
    assert!(
        send(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            &touch(1, PointerPhase::Down, 250.0)
        )
        .is_empty()
    );
    assert_eq!(
        send(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            &touch(2, PointerPhase::Down, 50.0)
        ),
        [write("preview")]
    );
    for named in [Named::ArrowRight, Named::PageDown, Named::End] {
        assert!(send(&mut element, &mut tree, &node, &renderer, &key(named)).is_empty());
    }
    assert_eq!(
        send(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            &touch(2, PointerPhase::Up, 50.0)
        ),
        [write("commit")]
    );
    let messages = send(&mut element, &mut tree, &node, &renderer, &key(Named::End));
    assert!(messages.iter().any(|message| matches!(message, Published::Host(UiEvent::Scroll { position, .. }) if position.offset == 100.0)));
}
