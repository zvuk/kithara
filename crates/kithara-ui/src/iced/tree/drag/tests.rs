use iced::{
    Color, Element, Event, Length, Point, Renderer, Size, Theme,
    advanced::{
        Shell,
        clipboard::Null,
        layout::{self, Layout, Limits},
        renderer::{Headless, Style},
        widget::{Operation, Tree},
    },
    keyboard::{
        self, Key, Location, Modifiers,
        key::{Code, Named, Physical},
    },
    mouse::Cursor,
    time::Instant,
    touch::{Event as Touch, Finger},
    widget::{Space, container, row},
    window,
};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;

use super::{Root, drag_root};
use crate::{
    builtin,
    draw::{Pt, Transform},
    iced::{
        immediate::{Custom, Viewport, viewport_window},
        testing::headless_renderer,
        tree::measure::{Flex, Measured},
    },
    interact::{PointerPhase, ScrollAxis},
    module::MeasureAxis,
    render::{
        Published, ScrollPhase, ScrollPosition, ScrollSnap, SnapMode, UiEvent, WriteValue,
        custom::{AxisValue, CustomKinds, PairAction, Size2, Surface, TwoAxis},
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
        PointerPhase::Move => Touch::FingerMoved { id, position },
        PointerPhase::Cancel => Touch::FingerLost { id, position },
        _ => panic!("pointer phase"),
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

fn pager<'a>(kinds: &'a CustomKinds, snap: &ScrollSnap, adaptive: bool) -> Element<'a, Published> {
    let pair: Element<'_, Published> = container(pad(kinds, "pair")).width(100).height(100).into();
    let pair = if adaptive {
        Measured::new(
            vec![Space::new().into(), pair],
            Plan {
                axis: MeasureAxis::Width,
                size: SizeSpec::FILL,
                steps: vec![0.0],
            },
            Size::new(Length::Fixed(100.0), Length::Fixed(100.0)),
        )
        .into()
    } else {
        pair
    };
    let child = row![pair, Space::new().width(100).height(100)];
    let viewport = Viewport::new(
        child.into(),
        Length::Fixed(100.0),
        Length::Fixed(100.0),
        builtin::skin(),
    )
    .bind("pages", Some(snap));
    drag_root(
        container(viewport).width(300).height(100).into(),
        builtin::skin(),
    )
}

fn snap(keys: Vec<u64>) -> ScrollSnap {
    ScrollSnap::builder()
        .axis(ScrollAxis::Horizontal)
        .snap(SnapMode::Page)
        .keys(keys)
        .build()
}

fn page(tree: &Tree) -> Option<ScrollPosition> {
    viewport_window(tree)
        .and_then(|window| window.position())
        .or_else(|| tree.children.iter().find_map(page))
}

#[derive(Default)]
struct Readings(Vec<AxisValue>);

impl Operation for Readings {
    fn custom(
        &mut self,
        _: Option<&iced::advanced::widget::Id>,
        _: iced::Rectangle,
        state: &mut dyn std::any::Any,
    ) {
        if let Some(axis) = state.downcast_ref::<AxisValue>() {
            self.0.push(*axis);
        }
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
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
#[case::direct(false)]
#[case::adaptive(true)]
fn an_independently_admitted_pair_keeps_its_release_and_blocks_page_keys(#[case] adaptive: bool) {
    let kinds = kinds();
    let renderer = headless_renderer();
    let mut element = pager(&kinds, &snap(vec![1, 2]), adaptive);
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
    let mut readings = Readings::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut readings);
    assert_eq!(readings.0.len(), 2);
    assert_eq!(readings.0.iter().filter(|axis| axis.focused).count(), 1);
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

#[kithara::test]
#[case::up(PointerPhase::Up, "commit")]
#[case::lost(PointerPhase::Cancel, "cancel")]
fn an_ordinary_pair_releases_its_lead_for_the_next_finger(
    #[case] phase: PointerPhase,
    #[case] terminal: &str,
) {
    let kinds = kinds();
    let renderer = headless_renderer();
    let mut element = drag_root(pad(&kinds, "pair"), builtin::skin());
    let mut tree = Tree::new(&element);
    let node = layout(&mut element, &mut tree, &renderer, 100.0);
    for id in [1, 2] {
        assert_eq!(
            send(
                &mut element,
                &mut tree,
                &node,
                &renderer,
                &touch(id, PointerPhase::Down, 50.0)
            ),
            [write("preview")]
        );
        assert_eq!(
            send(
                &mut element,
                &mut tree,
                &node,
                &renderer,
                &touch(id, phase, 50.0)
            ),
            [write(terminal)]
        );
    }
}

#[kithara::test]
fn an_empty_pager_cancels_once_and_keeps_accepted_values() {
    let kinds = kinds();
    let renderer = headless_renderer();
    let mut element = pager(&kinds, &snap(vec![1, 2]), false);
    let mut tree = Tree::new(&element);
    let node = layout(&mut element, &mut tree, &renderer, 300.0);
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
    let accepted = Published::Host(UiEvent::Write {
        key: "commit".into(),
        value: WriteValue::Point(Pt { x: 1.0, y: 0.5 }),
    });
    assert_eq!(
        send(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            &touch(1, PointerPhase::Up, 90.0)
        ),
        [accepted]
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
    let mut empty = pager(&kinds, &snap(Vec::new()), false);
    empty.as_widget().diff(&mut tree);
    let node = layout(&mut empty, &mut tree, &renderer, 300.0);
    assert_eq!(
        send(
            &mut empty,
            &mut tree,
            &node,
            &renderer,
            &touch(2, PointerPhase::Up, 50.0)
        ),
        [Published::Host(UiEvent::Write {
            key: "cancel".into(),
            value: WriteValue::Point(Pt { x: 1.0, y: 0.5 })
        })]
    );
    assert!(
        send(
            &mut empty,
            &mut tree,
            &node,
            &renderer,
            &Event::Window(window::Event::Unfocused)
        )
        .is_empty()
    );
    let mut restored = pager(&kinds, &snap(vec![1, 2]), false);
    restored.as_widget().diff(&mut tree);
    let node = layout(&mut restored, &mut tree, &renderer, 300.0);
    let mut readings = Readings::default();
    restored
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut readings);
    assert_eq!(
        readings.0.iter().map(|axis| axis.value).collect::<Vec<_>>(),
        [1.0, 0.5]
    );
    assert_eq!(
        send(
            &mut restored,
            &mut tree,
            &node,
            &renderer,
            &touch(3, PointerPhase::Down, 50.0)
        ),
        [write("preview")]
    );
    assert_eq!(
        send(
            &mut restored,
            &mut tree,
            &node,
            &renderer,
            &touch(3, PointerPhase::Up, 50.0)
        ),
        [write("commit")]
    );
}

#[kithara::test]
fn a_foreign_press_preserves_escape_focus_and_an_unrelated_lead() {
    let kinds = kinds();
    let renderer = headless_renderer();
    let mut element = pager(&kinds, &snap(vec![1, 2]), true);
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
    assert!(
        send(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            &touch(3, PointerPhase::Down, 95.0)
        )
        .is_empty()
    );
    assert_eq!(
        send(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            &key(Named::Escape)
        ),
        [write("cancel")]
    );
    assert!(
        tree.state
            .downcast_mut::<Root>()
            .dispatch(
                &touch(4, PointerPhase::Down, 260.0),
                Cursor::Unavailable,
                false
            )
            .is_none()
    );
    for id in [2, 3, 1] {
        assert!(
            send(
                &mut element,
                &mut tree,
                &node,
                &renderer,
                &touch(id, PointerPhase::Up, 50.0)
            )
            .is_empty()
        );
    }
    assert_eq!(
        send(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            &touch(5, PointerPhase::Down, 50.0)
        ),
        [write("preview")]
    );
    assert_eq!(
        send(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            &touch(5, PointerPhase::Up, 50.0)
        ),
        [write("commit")]
    );
}

fn cell(output: Element<'_, Published>) -> GroupMount<Element<'_, Published>> {
    GroupMount {
        band: Band::ALWAYS,
        block: None,
        minimum: None,
        maximum: None,
        floats: false,
        output,
    }
}

#[kithara::test]
#[case::overflow(false)]
#[case::overlap(true)]
fn posed_ink_survives_ancestor_culling_and_only_the_front_pad_captures(#[case] overlap: bool) {
    let kinds = kinds();
    let mut renderer = headless_renderer();
    let rear = if overlap {
        pad(&kinds, "rear")
    } else {
        Space::new().into()
    };
    let front = Custom::new("pair", Some(&kinds), builtin::skin())
        .posed("front", Transform::translate(Pt { x: -80.0, y: 0.0 }));
    let row = Flex::row([
        cell(container(rear).width(100).height(100).into()),
        cell(container(front).width(100).height(100).into()),
    ])
    .width(Length::Fixed(200.0))
    .height(Length::Fixed(100.0));
    let viewport = Viewport::new(
        row.into(),
        Length::Fixed(100.0),
        Length::Fixed(100.0),
        builtin::skin(),
    )
    .bind("pages", Some(&snap(vec![1, 2])));
    let mut element = drag_root(
        container(viewport).width(200).height(100).into(),
        builtin::skin(),
    );
    let mut tree = Tree::new(&element);
    let node = layout(&mut element, &mut tree, &renderer, 200.0);
    element.as_widget().draw(
        &tree,
        &mut renderer,
        &Theme::Dark,
        &Style::default(),
        Layout::new(&node),
        Cursor::Unavailable,
        &node.bounds(),
    );
    let pixels = renderer.screenshot(Size::new(200, 100), 1.0, Color::WHITE);
    let pixel = |x: usize| &pixels[(50 * 200 + x) * 4..(50 * 200 + x + 1) * 4];
    assert_ne!(pixel(70), &[255; 4]);
    assert_eq!(pixel(105), &[255; 4]);
    assert_eq!(
        send(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            &touch(1, PointerPhase::Down, 70.0)
        ),
        [write("preview")]
    );
    assert_eq!(
        send(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            &touch(1, PointerPhase::Up, 70.0)
        ),
        [write("commit")]
    );
    if overlap {
        let messages = send(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            &touch(2, PointerPhase::Down, 25.0),
        );
        assert_eq!(
            messages,
            [Published::Host(UiEvent::Write {
                key: "preview".into(),
                value: WriteValue::Point(Pt { x: 0.1875, y: 0.5 })
            })]
        );
    }
}

#[kithara::test]
fn a_child_edit_suspends_coast_until_its_terminal_action() {
    let kinds = kinds();
    let renderer = headless_renderer();
    let mut element = pager(&kinds, &snap(vec![1, 2]), false);
    let mut tree = Tree::new(&element);
    let mut node = layout(&mut element, &mut tree, &renderer, 300.0);
    for (phase, x) in [
        (PointerPhase::Down, 95.0),
        (PointerPhase::Move, 75.0),
        (PointerPhase::Up, 75.0),
    ] {
        send(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            &touch(1, phase, x),
        );
        node = layout(&mut element, &mut tree, &renderer, 300.0);
    }
    let offset = page(&tree).expect("pager").offset;
    assert!(offset > 0.0 && offset < 50.0);
    let messages = send(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        &touch(2, PointerPhase::Down, 50.0),
    );
    assert!(
        matches!(messages.as_slice(), [Published::Host(UiEvent::Write { key, .. })] if key == "preview")
    );
    let now = Instant::now();
    for millis in [500, 1000] {
        let event = Event::Window(window::Event::RedrawRequested(
            now + Duration::from_millis(millis),
        ));
        assert!(send(&mut element, &mut tree, &node, &renderer, &event).is_empty());
        node = layout(&mut element, &mut tree, &renderer, 300.0);
        assert_eq!(page(&tree).expect("frozen pager").offset, offset);
    }
    let messages = send(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        &touch(2, PointerPhase::Up, 50.0),
    );
    assert!(
        matches!(messages.as_slice(), [Published::Host(UiEvent::Write { key, .. })] if key == "commit")
    );
    let mut resumed = Vec::new();
    for millis in [1000, 1500, 2000] {
        resumed.extend(send(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            &Event::Window(window::Event::RedrawRequested(
                now + Duration::from_millis(millis),
            )),
        ));
        node = layout(&mut element, &mut tree, &renderer, 300.0);
    }
    assert_eq!(page(&tree).expect("settled pager").offset, 0.0);
    assert_eq!(resumed.len(), 1);
    assert!(matches!(
        &resumed[0],
        Published::Host(UiEvent::Scroll {
            phase: ScrollPhase::Rest { changed: false },
            ..
        })
    ));
}
