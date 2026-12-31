use iced::{
    Color, Element, Event, Length, Point, Renderer, Size, Theme,
    advanced::{
        Shell,
        clipboard::Null,
        layout::{self, Layout, Limits},
        renderer::{Headless, Style},
        widget::Tree,
    },
    keyboard::key::Named,
    mouse::{self, Cursor},
    time::Instant,
    widget::{Space, Stack, container, row},
    window,
};
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;

use super::{Root, drag_root};
use crate::{
    builtin,
    draw::{Pt, Transform},
    engine::Presses,
    hosts::{hosted::HostedControlPlan, scroll::Window},
    iced::{
        immediate::{Custom, Viewport, press_kinds, viewport_window},
        placed::placed,
        testing::{Readings, headless_renderer, key, pair_kinds, pair_write, snap, touch},
        tree::{
            geometry::HostedLayout,
            host::hosted,
            measure::{Flex, width_switch},
        },
    },
    interact::{
        PointerPhase::{self, Cancel, Down, Move, Up},
        PressKind as K, PressPolicy, ScrollAxis,
    },
    module::MeasureAxis,
    render::{
        Published, ScrollPhase, ScrollPosition, ScrollSnap, UiEvent, WindowCommand,
        custom::{AxisValue, CustomKinds, Half, Repaint, Size2, Surface, TwoAxis},
        document::{Band, GroupMount},
    },
};

fn pad<'a>(kinds: &'a CustomKinds, path: &'a str) -> Element<'a, Published> {
    Custom::new("pair", Some(kinds), builtin::skin())
        .posed(path, path, Transform::IDENTITY)
        .into()
}

struct Rig<'view> {
    element: Element<'view, Published>,
    node: layout::Node,
    renderer: Renderer,
    tree: Tree,
}

impl<'a> Rig<'a> {
    fn new(element: Element<'a, Published>, width: f32) -> Self {
        let mut rig = Self {
            tree: Tree::new(&element),
            element,
            renderer: headless_renderer(),
            node: layout::Node::default(),
        };
        rig.layout(width);
        rig
    }

    fn edit(&mut self, id: u64, phase: PointerPhase, x: f32, expected: &str) {
        let messages = self.touch(id, phase, x);
        assert!(
            matches!(messages.as_slice(), [Published::Host(UiEvent::Write { key, .. })] if key == expected)
        );
    }

    fn event(&mut self, event: &Event) -> Vec<Published> {
        self.send(event, Cursor::Unavailable)
    }

    fn layout(&mut self, width: f32) {
        let limits = Limits::new(Size::ZERO, Size::new(width, 100.0));
        let widget = self.element.as_widget_mut();
        self.node = widget.layout(&mut self.tree, &self.renderer, &limits);
    }

    fn pixels(&mut self, width: u32) -> Vec<u8> {
        self.element.as_widget().draw(
            &self.tree,
            &mut self.renderer,
            &Theme::Dark,
            &Style::default(),
            Layout::new(&self.node),
            Cursor::Unavailable,
            &self.node.bounds(),
        );
        self.renderer
            .screenshot(Size::new(width, 100), 1.0, Color::WHITE)
    }

    fn readings(&mut self) -> Vec<AxisValue> {
        let mut readings = Readings::default();
        self.element.as_widget_mut().operate(
            &mut self.tree,
            Layout::new(&self.node),
            &self.renderer,
            &mut readings,
        );
        readings.0
    }

    fn replace(&mut self, element: Element<'a, Published>) {
        self.element = element;
        self.tree.diff(self.element.as_widget());
        self.layout(self.node.size().width);
    }

    fn send(&mut self, event: &Event, cursor: Cursor) -> Vec<Published> {
        let mut messages = Vec::new();
        self.element.as_widget_mut().update(
            &mut self.tree,
            event,
            Layout::new(&self.node),
            cursor,
            &self.renderer,
            &mut Null,
            &mut Shell::new(&mut messages),
            &self.node.bounds(),
        );
        messages
    }

    fn touch(&mut self, id: u64, phase: PointerPhase, x: f32) -> Vec<Published> {
        self.event(&touch(id, phase, Point::new(x, 50.0)))
    }
}

#[kithara::test]
fn an_initial_error_reports_once_across_rebuilds() {
    let error = || super::frame_root(Space::new().into(), builtin::skin(), None, true, None);
    let mut rig = Rig::new(error(), 100.);
    let redraw = Event::Window(window::Event::RedrawRequested(Instant::now()));
    let messages = rig.event(&redraw);
    assert!(matches!(messages.as_slice(), [Published::Presented(false)]));
    rig.replace(error());
    assert!(rig.event(&redraw).is_empty());
}

fn write(key: &str) -> Published {
    pair_write(key, 0.5, 0.5)
}

fn layer<'a>(path: &str, x: f32, child: Element<'a, Published>) -> Element<'a, Published> {
    placed(path.into(), Pt { x, y: 0.0 }, false, None, child)
}

#[derive(Clone, Copy, Debug)]
enum Mount {
    Direct,
    Framed,
    Adaptive,
    Stage,
    Translated,
    Object,
    Nested,
}

fn viewport<'a>(
    child: Element<'a, Published>,
    path: &'a str,
    snap: &ScrollSnap,
) -> Element<'a, Published> {
    let edge = Length::Fixed(100.0);
    Viewport::new(child, edge, edge, builtin::skin())
        .bind(path, Some(snap))
        .into()
}

fn pager<'a>(kinds: &'a CustomKinds, pages: &ScrollSnap, mount: Mount) -> Element<'a, Published> {
    let (route, pose) = match mount {
        Mount::Adaptive => ("pair//1", Transform::IDENTITY),
        Mount::Translated | Mount::Object => ("pair", Transform::translate(Pt { x: 40.0, y: 0.0 })),
        _ => ("pair", Transform::IDENTITY),
    };
    let pair = Custom::new("pair", Some(kinds), builtin::skin()).posed(route, "pair", pose);
    let pair: Element<'_, Published> = container(pair).width(100).height(100).into();
    let row = |pad| row![pad, Space::new().width(100).height(100)].into();
    let child = match mount {
        Mount::Direct | Mount::Framed => row(pair),
        Mount::Nested => row(viewport(pair, "inner", &snap(vec![7]))),
        Mount::Stage | Mount::Translated | Mount::Object => {
            let item = match mount {
                Mount::Object => pair,
                _ => layer("pair", 0.0, pair),
            };
            let stage = Stack::from_vec(vec![Space::new().into(), item]);
            stage.width(200).height(100).into()
        }
        Mount::Adaptive => {
            let branches = [pad(kinds, "pair"), pair];
            row(width_switch(branches, 0.0, Length::Fixed(100.0)))
        }
    };
    let viewport = viewport(child, "pages", pages);
    let page = if matches!(mount, Mount::Framed) {
        layer("frame", 0.0, viewport)
    } else {
        viewport
    };
    let panel = container(page).width(300).height(100);
    drag_root(panel.into(), builtin::skin())
}

fn page(tree: &Tree) -> Option<ScrollPosition> {
    viewport_window(tree)
        .and_then(Window::position)
        .or_else(|| tree.children.iter().find_map(page))
}

#[kithara::test]
#[case::band(false)]
#[case::adaptive(true)]
fn hiding_a_pair_queues_one_cancel_before_discard(#[case] adaptive: bool) {
    let kinds = pair_kinds();
    let child: Element<'_, Published> = if adaptive {
        let branches = [Space::new().into(), pad(&kinds, "pair")];
        width_switch(branches, 150.0, Length::Fill)
    } else {
        Flex::row([GroupMount {
            band: Band::new(150.0, None),
            ..cell(pad(&kinds, "pair"))
        }])
        .measure(Some(MeasureAxis::Width))
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    };
    let mut rig = Rig::new(drag_root(child, builtin::skin()), 200.0);
    rig.edit(1, Down, 100.0, "preview");
    rig.layout(100.0);
    let root = rig.tree.state.downcast_ref::<Root>();
    assert_eq!(root.pending, [write("cancel")]);
    assert_eq!(rig.touch(1, Up, 100.0), [write("cancel")]);
    assert!(rig.touch(1, Up, 100.0).is_empty());
}

#[kithara::test]
#[case::same_path("first", 0.0, "commit")]
#[case::new_path("second", 0.0, "cancel")]
#[case::translated("first", 40.0, "cancel")]
fn capture_requires_the_same_path_and_transform(
    #[case] path: &str,
    #[case] x: f32,
    #[case] terminal: &str,
) {
    let kinds = pair_kinds();
    let first = shifted_pad(&kinds, "first", Pt { x: 0.0, y: 0.0 });
    let mut rig = Rig::new(drag_root(first, builtin::skin()), 100.0);
    assert_eq!(rig.touch(1, Down, 50.0), [write("preview")]);
    let moved = shifted_pad(&kinds, path, Pt { x, y: 0.0 });
    rig.replace(drag_root(moved, builtin::skin()));
    assert_eq!(rig.touch(1, Up, 50.0), [write(terminal)]);
    assert_eq!(rig.touch(2, Down, 50.0 + x), [write("preview")]);
    assert_eq!(rig.touch(2, Up, 50.0 + x), [write("commit")]);
}

#[kithara::test]
#[case::direct(Mount::Direct, 50.0)]
#[case::adaptive(Mount::Adaptive, 50.0)]
#[case::placed(Mount::Stage, 50.0)]
#[case::translated(Mount::Translated, 90.0)]
#[case::object(Mount::Object, 90.0)]
fn a_pair_blocks_page_keys_until_release(#[case] mount: Mount, #[case] x: f32) {
    let kinds = pair_kinds();
    let mut rig = Rig::new(pager(&kinds, &snap(vec![1, 2]), mount), 300.0);
    assert!(rig.touch(1, Down, 250.0).is_empty());
    assert_eq!(rig.touch(2, Down, x), [write("preview")]);
    rig.replace(pager(&kinds, &snap(vec![1, 2]), mount));
    let readings = rig.readings();
    assert_eq!(readings.len(), 2);
    assert_eq!(readings.iter().filter(|axis| axis.focused).count(), 1);
    for named in [Named::ArrowRight, Named::PageDown, Named::End] {
        assert!(rig.event(&key(named)).is_empty());
    }
    assert_eq!(rig.touch(2, Up, x), [write("commit")]);
    for (named, offset) in [(Named::End, 100.0), (Named::ArrowLeft, 0.0)] {
        let messages = rig.event(&key(named));
        assert!(messages.iter().any(|message| matches!(message, Published::Host(UiEvent::Scroll { position, .. }) if position.offset == offset)));
        rig.layout(300.0);
    }
    assert!(rig.readings().iter().all(|axis| !axis.focused));
}

#[kithara::test]
#[case::up(Up, "commit")]
#[case::lost(Cancel, "cancel")]
fn an_ordinary_pair_releases_its_lead_for_the_next_finger(
    #[case] phase: PointerPhase,
    #[case] terminal: &str,
) {
    let kinds = pair_kinds();
    let mut rig = Rig::new(drag_root(pad(&kinds, "pair"), builtin::skin()), 100.0);
    for id in [1, 2] {
        assert_eq!(rig.touch(id, Down, 50.0), [write("preview")]);
        assert_eq!(rig.touch(id, phase, 50.0), [write(terminal)]);
    }
}

#[kithara::test]
#[case::retained(Mount::Direct)]
#[case::remounted(Mount::Framed)]
fn selecting_another_page_cancels_a_stationary_touch_once(#[case] mount: Mount) {
    let kinds = pair_kinds();
    let mut pages = snap(vec![1, 2]);
    let mut rig = Rig::new(pager(&kinds, &pages, Mount::Direct), 300.0);
    assert_eq!(rig.touch(1, Down, 50.0), [write("preview")]);
    pages.selected = Some(2);
    rig.replace(pager(&kinds, &pages, mount));
    let root = rig.tree.state.downcast_ref::<Root>();
    assert_eq!(root.pending, [write("cancel")]);
    assert_eq!(page(&rig.tree).expect("pager").offset, 100.0);
    assert_eq!(rig.touch(1, Up, 50.0), [write("cancel")]);
    assert!(rig.touch(1, Up, 50.0).is_empty());
}

#[kithara::test]
fn an_empty_pager_cancels_once_and_keeps_accepted_values() {
    let kinds = pair_kinds();
    let pages = |keys| pager(&kinds, &snap(keys), Mount::Direct);
    let mut rig = Rig::new(pages(vec![1, 2]), 300.0);
    assert_eq!(rig.touch(1, Down, 50.0), [write("preview")]);
    assert_eq!(rig.touch(1, Up, 90.0), [pair_write("commit", 1.0, 0.5)]);
    assert_eq!(rig.touch(2, Down, 50.0), [write("preview")]);
    rig.replace(pages(Vec::new()));
    assert_eq!(rig.touch(2, Up, 50.0), [pair_write("cancel", 1.0, 0.5)]);
    let blur = Event::Window(window::Event::Unfocused);
    assert!(rig.event(&blur).is_empty());
    rig.replace(pages(vec![1, 2]));
    let values: Vec<_> = rig.readings().iter().map(|axis| axis.value).collect();
    assert_eq!(values, [1.0, 0.5]);
    assert_eq!(rig.touch(3, Down, 50.0), [write("preview")]);
    assert_eq!(rig.touch(3, Up, 50.0), [write("commit")]);
}

#[kithara::test]
fn a_foreign_press_preserves_escape_focus_and_an_unrelated_lead() {
    let kinds = pair_kinds();
    let mut rig = Rig::new(pager(&kinds, &snap(vec![1, 2]), Mount::Adaptive), 300.0);
    assert!(rig.touch(1, Down, 250.0).is_empty());
    assert_eq!(rig.touch(2, Down, 50.0), [write("preview")]);
    assert!(rig.touch(3, Down, 95.0).is_empty());
    assert_eq!(rig.event(&key(Named::Escape)), [write("cancel")]);
    let root = rig.tree.state.downcast_mut::<Root>();
    let extra = touch(4, Down, Point::new(260.0, 50.0));
    assert!(
        root.dispatch(
            &extra,
            Cursor::Unavailable,
            false,
            &mut Shell::new(&mut Vec::new())
        )
        .is_none()
    );
    for id in [2, 3, 1] {
        assert!(rig.touch(id, Up, 50.0).is_empty());
    }
    assert_eq!(rig.touch(5, Down, 50.0), [write("preview")]);
    assert_eq!(rig.touch(5, Up, 50.0), [write("commit")]);
}

#[kithara::test]
#[case::lift(Up)]
#[case::lost(Cancel)]
fn a_pager_accepts_a_swipe_after_a_child_ignores_release(#[case] end: PointerPhase) {
    let kinds = press_kinds("pair", Repaint::None);
    let mut rig = Rig::new(pager(&kinds, &snap(vec![1, 2]), Mount::Direct), 300.0);
    let pressed = Published::window(WindowCommand::Minimize);
    assert_eq!(rig.touch(1, Down, 10.0), [pressed]);
    for phase in [Down, end, Down, Up] {
        assert!(rig.touch(2, phase, 10.0).is_empty());
    }
    assert!(rig.touch(1, end, 10.0).is_empty());
    assert!(rig.touch(2, Down, 95.0).is_empty());
    rig.touch(2, Move, 75.0);
    assert_eq!(page(&rig.tree).expect("moving page").offset, 20.0);
}

#[kithara::test]
fn an_active_page_rejects_a_second_edit_before_preview() {
    let kinds = pair_kinds();
    let mut rig = Rig::new(pager(&kinds, &snap(vec![1, 2]), Mount::Stage), 300.0);
    assert!(rig.touch(1, Down, 95.0).is_empty());
    assert!(rig.touch(2, Down, 50.0).is_empty());
    rig.touch(1, Move, 75.0);
    assert_eq!(page(&rig.tree).expect("moving page").offset, 20.0);
    assert!(rig.touch(2, Up, 50.0).is_empty());
    rig.touch(1, Cancel, 75.0);
    assert_eq!(rig.touch(3, Down, 50.0), [write("preview")]);
    assert_eq!(rig.touch(3, Up, 50.0), [write("commit")]);
}

#[kithara::test]
fn a_mouse_press_cannot_take_escape_from_a_touch_edit() {
    let kinds = pair_kinds();
    let mut rig = Rig::new(pager(&kinds, &snap(vec![1, 2]), Mount::Stage), 300.0);
    assert_eq!(rig.touch(1, Down, 50.0), [write("preview")]);
    let mouse = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    let cursor = Cursor::Available(Point::new(95.0, 50.0));
    assert!(rig.send(&mouse, cursor).is_empty());
    assert_eq!(rig.event(&key(Named::Escape)), [write("cancel")]);
    assert!(rig.touch(1, Up, 50.0).is_empty());
}

#[kithara::test]
fn focus_loss_cancels_both_stage_layers() {
    let kinds = pair_kinds();
    let mut layers = vec![Space::new().into()];
    for (path, x) in [("first", 0.0), ("second", 100.0)] {
        let page = viewport(pad(&kinds, path), path, &snap(vec![1]));
        layers.push(layer(path, x, page));
    }
    let stage = Stack::from_vec(layers).width(200).height(100);
    let mut rig = Rig::new(drag_root(stage.into(), builtin::skin()), 200.0);
    assert_eq!(rig.touch(1, Down, 50.0), [write("preview")]);
    assert_eq!(rig.touch(2, Down, 150.0), [write("preview")]);
    let blur = rig.event(&Event::Window(window::Event::Unfocused));
    assert_eq!(blur, [write("cancel"), write("cancel")]);
    assert!(rig.touch(1, Up, 50.0).is_empty());
    assert!(rig.touch(2, Up, 150.0).is_empty());
}

#[kithara::test]
#[case::direct(Mount::Direct)]
#[case::adaptive(Mount::Adaptive)]
#[case::nested(Mount::Nested)]
fn a_reused_slot_retires_only_the_previous_edit(#[case] mount: Mount) {
    let kinds = pair_kinds();
    let pages = |key| {
        let mut pages = snap(vec![key, 2]);
        pages.slots.insert("pair".into(), key);
        pager(&kinds, &pages, mount)
    };
    let mut rig = Rig::new(pages(1), 300.0);
    assert_eq!(rig.touch(1, Down, 50.0), [write("preview")]);
    rig.replace(pages(3));
    let next = rig.touch(2, Down, 50.0);
    assert_eq!(next, [write("cancel"), write("preview")]);
    assert!(rig.touch(1, Up, 50.0).is_empty());
    rig.replace(pages(3));
    assert_eq!(rig.touch(2, Up, 50.0), [write("commit")]);
    assert_eq!(rig.touch(3, Down, 50.0), [write("preview")]);
    rig.replace(pages(1));
    assert_eq!(rig.touch(3, Up, 50.0), [write("cancel")]);
    assert!(rig.touch(3, Up, 50.0).is_empty());
}

#[kithara::test]
fn a_scaled_polar_band_preserves_both_edges() {
    let size = Size2::new(140.0, 100.0);
    let pole = Pt { x: 70.0, y: 70.0 };
    let area = Surface::rectangle(size, [5.0; 4], Size2::new(10.0, 10.0))
        .and_then(|area| area.semicircle(Half::Upper, pole, 20.0, 60.0, None))
        .expect("upper band");
    let pair = move || TwoAxis::new(7, ["X", "Y"], [0.5; 2], 0.25, area).expect("pair");
    let kinds =
        CustomKinds::default().with("pair", pair, |_| UiEvent::Window(WindowCommand::Minimize));
    let scale = Transform::scale(Pt { x: 2.0, y: 0.5 });
    let pair = Custom::new("pair", Some(&kinds), builtin::skin()).posed("pair", "pair", scale);
    let mut rig = Rig::new(drag_root(pair.into(), builtin::skin()), 280.0);
    let pixels = rig.pixels(280);
    for (y, inside) in [(1_usize, false), (7, true), (23, true), (27, false)] {
        let start = (y * 280 + 140) * 4;
        assert_eq!(pixels[start..start + 4] != [255; 4], inside);
    }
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

fn shifted_pad<'a>(kinds: &'a CustomKinds, path: &'a str, by: Pt) -> Element<'a, Published> {
    let pair = Custom::new("pair", Some(kinds), builtin::skin());
    container(pair.posed(path, path, Transform::translate(by)))
        .width(100)
        .height(100)
        .into()
}

#[kithara::test]
fn a_row_without_root_focus_routing_commits_only_the_last_pressed_pad() {
    let kinds = pair_kinds();
    let pads = ["left", "right"]
        .map(|path| cell(container(pad(&kinds, path)).width(100).height(100).into()));
    let mut rig = Rig::new(Flex::row(pads).into(), 200.0);
    for x in [50.0, 150.0] {
        rig.edit(1, Down, x, "preview");
        rig.edit(1, Up, x, "commit");
    }
    let commits = rig.event(&key(Named::ArrowRight));
    assert_eq!(commits, [pair_write("commit", 0.75, 0.5)]);
    let axes = rig.readings();
    assert_eq!((axes[0].value, axes[2].value), (0.5, 0.75));
}

#[kithara::test]
#[case::visible(200, true)]
#[case::culled(100, false)]
fn column_overflow_respects_container_culling(#[case] height: u32, #[case] visible: bool) {
    let kinds = pair_kinds();
    let moved = shifted_pad(&kinds, "front", Pt { x: 0.0, y: 80.0 });
    let column = Flex::column([cell(moved)]).width(Length::Fixed(100.0));
    let content = container(column).width(100).height(height);
    let stage = Stack::new()
        .push(Space::new().width(100).height(200))
        .push(content);
    let mut pages = snap(vec![1, 2]);
    pages.axis = ScrollAxis::Vertical;
    pages.selected = Some(2);
    let page = viewport(stage.into(), "pages", &pages);
    let mut rig = Rig::new(drag_root(page, builtin::skin()), 100.0);
    let at = Point::new(50.0, 30.0);
    let pixels = rig.pixels(100);
    let start = (30 * 100 + 50) * 4;
    assert_eq!(pixels[start..start + 4] != [255; 4], visible);
    for (phase, key) in [(Down, "preview"), (Up, "commit")] {
        let messages = rig.event(&touch(1, phase, at));
        assert_eq!(messages, visible.then(|| write(key)).as_slice());
    }
}

#[kithara::test]
#[case::overflow(false, false, false)]
#[case::stage(false, true, false)]
#[case::overlap(true, false, false)]
#[case::rear_overflow(true, false, true)]
#[case::rear_stage(true, true, true)]
fn posed_ink_survives_ancestor_culling_and_only_the_front_pad_captures(
    #[case] overlap: bool,
    #[case] stage: bool,
    #[case] reversed: bool,
) {
    let kinds = pair_kinds();
    let (shifted, fixed, x) = if reversed {
        ("rear", "front", 80.0)
    } else {
        ("front", "rear", -80.0)
    };
    let fixed = if overlap {
        pad(&kinds, fixed)
    } else {
        Space::new().into()
    };
    let fixed = cell(container(fixed).width(100).height(100).into());
    let moved = shifted_pad(&kinds, shifted, Pt { x, y: 0.0 });
    let moved = cell(if stage {
        Stack::from_vec(vec![Space::new().into(), layer(shifted, 0.0, moved)])
            .width(100)
            .height(100)
            .into()
    } else if overlap {
        moved
    } else {
        Flex::column([cell(moved)])
            .width(Length::Fixed(100.0))
            .height(Length::Fixed(100.0))
            .into()
    });
    let mut pages = snap(vec![1, 2]);
    pages.selected = reversed.then_some(2);
    let row = Flex::row(if reversed {
        [moved, fixed]
    } else {
        [fixed, moved]
    })
    .width(Length::Fixed(200.0))
    .height(Length::Fixed(100.0));
    let viewport = viewport(row.into(), "pages", &pages);
    let panel = container(viewport).width(200).height(100);
    let mut rig = Rig::new(drag_root(panel.into(), builtin::skin()), 200.0);
    let pixels = rig.pixels(200);
    let pixel = |x: usize, y: usize| &pixels[(y * 200 + x) * 4..(y * 200 + x + 1) * 4];
    let center = if reversed { 50 } else { 70 };
    assert_ne!(pixel(center, 50), &[255; 4]);
    assert_ne!(pixel(center, 47), pixel(center, 50));
    assert_eq!(pixel(105, 50), &[255; 4]);
    let x = if reversed { 50.0 } else { 70.0 };
    assert_eq!(rig.touch(1, Down, x), [write("preview")]);
    assert_eq!(rig.touch(1, Up, x), [write("commit")]);
    let commits = rig.event(&key(Named::ArrowRight));
    assert_eq!(commits, [pair_write("commit", 0.75, 0.5)]);
    let offset = if reversed { 100.0 } else { 0.0 };
    assert_eq!(page(&rig.tree).expect("pager").offset, offset);
    if overlap {
        let preview = rig.touch(2, Down, 25.0);
        assert_eq!(preview, [pair_write("preview", 0.1875, 0.5)]);
    }
}

#[kithara::test]
#[case::placed(false, -80.0, 70.0, 0.75)]
#[case::direct_object(true, 80.0, 30.0, 0.25)]
fn a_culled_stage_child_leaves_the_press_to_the_visible_pad(
    #[case] direct: bool,
    #[case] dx: f32,
    #[case] x: f32,
    #[case] value: f32,
) {
    let kinds = pair_kinds();
    let front = shifted_pad(&kinds, "front", Pt { x: dx, y: 0.0 });
    let rear = container(pad(&kinds, "rear")).width(100).height(100);
    let rear = layer("rear", if direct { 100.0 } else { 0.0 }, rear.into());
    let front = if direct {
        front
    } else {
        layer("front", 100.0, front)
    };
    let stage = Stack::from_vec(vec![Space::new().into(), rear, front])
        .width(200)
        .height(100);
    let mut pages = snap(vec![1, 2]);
    pages.selected = direct.then_some(2);
    let page = viewport(stage.into(), "pages", &pages);
    let mut rig = Rig::new(drag_root(page, builtin::skin()), 100.0);
    let pixels = rig.pixels(100);
    let pixel = |x: usize| &pixels[(47 * 100 + x) * 4..(47 * 100 + x + 1) * 4];
    assert_ne!(pixel(50), pixel(70));
    assert_eq!(pixel(70), pixel(30));
    assert_eq!(rig.touch(1, Down, x), [pair_write("preview", value, 0.5)]);
    assert_eq!(rig.touch(1, Up, x), [pair_write("commit", value, 0.5)]);
}

#[kithara::test]
fn a_child_edit_suspends_coast_until_its_terminal_action() {
    let kinds = pair_kinds();
    let mut rig = Rig::new(pager(&kinds, &snap(vec![1, 2]), Mount::Direct), 300.0);
    for (phase, x) in [(Down, 95.0), (Move, 75.0), (Up, 75.0)] {
        rig.touch(1, phase, x);
        rig.layout(300.0);
    }
    let offset = page(&rig.tree).expect("pager").offset;
    assert!(offset > 0.0 && offset < 50.0);
    rig.edit(2, Down, 50.0, "preview");
    let now = Instant::now();
    let frame = |millis| {
        let at = now + Duration::from_millis(millis);
        Event::Window(window::Event::RedrawRequested(at))
    };
    for millis in [500, 1000] {
        assert!(rig.event(&frame(millis)).is_empty());
        rig.layout(300.0);
        assert_eq!(page(&rig.tree).expect("frozen pager").offset, offset);
    }
    rig.edit(2, Up, 50.0, "commit");
    let mut resumed = Vec::new();
    for millis in [1000, 1500, 2000] {
        resumed.extend(rig.event(&frame(millis)));
        rig.layout(300.0);
    }
    assert_eq!(page(&rig.tree).expect("settled pager").offset, 0.0);
    assert_eq!(resumed.len(), 1);
    assert!(matches!(
        &resumed[0],
        Published::Host(UiEvent::Scroll {
            phase: ScrollPhase::Rest { changed: false },
            ..
        })
    ));
}

#[kithara::test]
fn a_pager_picks_the_pad_at_the_press_before_the_next_move() {
    let kinds = pair_kinds();
    let mut rig = Rig::new(pager(&kinds, &snap(vec![1, 2]), Mount::Direct), 300.0);
    let position = Point::new(50.0, 50.0);
    let end = Cursor::Available(Point::new(95.0, 50.0));
    let moved = Event::Mouse(mouse::Event::CursorMoved { position });
    let down = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    assert!(rig.send(&moved, end).is_empty());
    assert_eq!(rig.send(&down, end), [write("preview")]);
}

#[kithara::test]
#[case::live(None, [K::Down, K::LongPress, K::Up])]
#[case::queued_hold(Some(600), [K::Down, K::LongPress, K::Up])]
#[case::queued_tap(Some(100), [K::Down, K::Up, K::Activate])]
fn overdue_hold_precedes_release(#[case] queued: Option<u64>, #[case] expected: [K; 3]) {
    let ms = Duration::from_millis;
    let policy = PressPolicy::new(Some(ms(500)), None, None, 8.).expect("positive hold");
    let plan = HostedLayout::pressable(HostedControlPlan::Activation {
        path: "pad".into(),
        art: None,
        policy: Some(policy.into()),
        presses: Presses::default(),
    });
    let pad = Space::new().width(Length::Fill).height(Length::Fill);
    let skin = builtin::skin();
    let mut rig = Rig::new(drag_root(hosted(pad.into(), plan, skin), skin), 100.);
    let now = Instant::now();
    let start = now - ms(700);
    let events = if let Some(duration) = queued {
        let clock = &mut rig.tree.state.downcast_mut::<Root>().clock;
        for (phase, at) in [(Down, start), (Up, start + ms(duration))] {
            let event = touch(1, phase, Point::new(50., 50.));
            clock.deferred.push((event, Cursor::Unavailable, Some(at)));
        }
        rig.event(&Event::Window(window::Event::RedrawRequested(now)))
    } else {
        let mut events = rig.touch(1, Down, 50.);
        rig.tree.state.downcast_mut::<Root>().clock.last = Some(start);
        events.extend(rig.touch(1, Up, 50.));
        events
    };
    let presses = events.iter().filter_map(|e| match e {
        Published::Host(UiEvent::Press { event, .. }) => Some(event),
        _ => None,
    });
    if let Some(duration) = queued {
        let last = presses.clone().next_back();
        assert_eq!(last.map(|e| e.at), Some(ms(duration)));
    }
    assert_eq!(presses.map(|e| e.kind).collect::<Vec<_>>(), expected);
}

#[kithara::test]
fn presses_share_the_last_move_only_while_the_cursor_is_available() {
    let mut last = None;
    let mut cursor_at = |event: &Event, cursor| Root::event_cursor(&mut last, event, cursor);
    let position = Point::new(10.0, 20.0);
    let start = Cursor::Available(position);
    let end = Cursor::Available(Point::new(10.0, 55.0));
    let moved = Event::Mouse(mouse::Event::CursorMoved { position });
    let down = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    let up = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
    assert_eq!(cursor_at(&moved, end), start);
    assert_eq!(cursor_at(&down, start), start);
    assert_eq!(cursor_at(&up, start), start);
    assert_eq!(cursor_at(&up, end), start);
    assert_eq!(cursor_at(&down, end), start);
    for cursor in [Cursor::Unavailable, Cursor::Levitating(position)] {
        cursor_at(&moved, start);
        assert_eq!(cursor_at(&down, cursor), cursor);
        assert_eq!(cursor_at(&down, end), end);
    }
    for event in [
        Event::Mouse(mouse::Event::CursorLeft),
        Event::Window(window::Event::Unfocused),
    ] {
        cursor_at(&moved, start);
        cursor_at(&event, start);
        assert_eq!(cursor_at(&down, end), end);
    }
}
