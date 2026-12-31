use std::{
    cell::{Cell, OnceCell, RefCell},
    rc::Rc,
};

use kithara_platform::sync::Arc;
use kithara_test_utils::kithara;
use masonry::{
    app::{RenderRootOptions, WindowSizePolicy},
    core::{Handled, PointerEvent, TextEvent},
    dpi::{PhysicalPosition, PhysicalSize},
    kurbo::{Affine, Rect},
    theme::default_property_set,
    ui_events::{
        keyboard::{Key, NamedKey},
        pointer::{
            PointerButton, PointerButtonEvent, PointerInfo, PointerState, PointerType,
            PointerUpdate,
        },
    },
};

use super::MasonryRoot;
use crate::{
    builtin,
    draw::{DrawList, Rect as DrawRect},
    hosts::{
        scroll::{Bar, Window},
        solve::{Length, Size},
    },
    ids::SourceUri,
    interact::{Hit, Input, Outcome, PointerOwnership, PointerPhase},
    layout::{Fit, Insets, Viewport as DesignViewport},
    masonry::{
        retained::{MasonryControl, MasonryNode, custom::HostAction, node::Node},
        widgets::mount::{Design, NodeLayout, Viewport},
    },
    render::Skin,
    shaping::FontPolicy,
    skin::ScrollStyle,
};

fn mounted(node: MasonryNode<Rect>) -> MasonryRoot<Rect> {
    MasonryRoot::new(
        node,
        RenderRootOptions {
            size: PhysicalSize::new(100, 100),
            scale_factor: 1.0,
            default_properties: Arc::new(default_property_set()),
            use_system_fonts: false,
            size_policy: WindowSizePolicy::User,
            test_font: None,
        },
    )
    .expect("mount the fixture")
}

fn press() -> PointerButtonEvent {
    let mut state = PointerState {
        position: PhysicalPosition::new(50.0, 20.0),
        count: 1,
        scale_factor: 1.0,
        ..PointerState::default()
    };
    state.buttons.insert(PointerButton::Primary);
    PointerButtonEvent {
        pointer: PointerInfo {
            pointer_id: None,
            persistent_device_id: None,
            pointer_type: PointerType::Mouse,
        },
        button: Some(PointerButton::Primary),
        state,
    }
}

#[kithara::test]
fn leave_and_cancel_clear_the_window_pointer() {
    let pointer = Rc::default();
    let mut node = MasonryNode::empty(Size::new(Length::Fill, Length::Fill));
    node.set_window_pointer(Rc::clone(&pointer));
    let mut root = mounted(node);
    let info = press().pointer;
    for event in [PointerEvent::Leave(info), PointerEvent::Cancel(info)] {
        root.handle_pointer_event(PointerEvent::Down(press()))
            .expect("deliver the press");
        assert!(pointer.get().is_some());
        root.handle_pointer_event(event)
            .expect("deliver the terminal event");
        assert!(pointer.get().is_none());
    }
}

#[derive(Default)]
struct Capture {
    bounds: OnceCell<Rc<Cell<Rect>>>,
}

impl MasonryControl for Rc<Capture> {
    fn accepts_input(&self) -> bool {
        true
    }

    fn draw_list(&mut self, _: DrawRect) -> DrawList {
        DrawList::default()
    }

    fn input(&mut self, input: Input<'_>, _: &Hit) -> Outcome<HostAction> {
        let Input::Pointer(pointer) = input else {
            return Outcome::IGNORED;
        };
        match pointer.phase {
            PointerPhase::Down => Outcome::captured().with_ownership(PointerOwnership::Claim),
            PointerPhase::Cancel => Outcome::set(HostAction::new(
                self.bounds.get().expect("capture has mounted bounds").get(),
            ))
            .with_ownership(PointerOwnership::Release),
            _ => Outcome::IGNORED,
        }
    }
}

#[kithara::test]
fn captured_motion_updates_the_window_point_without_picking_a_target() {
    let pointer = Rc::default();
    let mut node = MasonryNode::control_leaf(
        Rc::new(Capture::default()),
        Size::new(Length::Fill, Length::Fill),
    );
    let id = node.widget_id();
    node.set_window_pointer(Rc::clone(&pointer));
    let mut root = mounted(node);
    root.handle_pointer_event(PointerEvent::Down(press()))
        .unwrap();
    assert_eq!(root.root.pointer_capture_target(), Some(id));
    assert_eq!(pointer.get().unwrap().owner, Some(id));
    let mut event = press();
    event.state.position = PhysicalPosition::new(60.0, 30.0);
    root.handle_pointer_event(PointerEvent::Move(PointerUpdate {
        pointer: event.pointer,
        current: event.state,
        coalesced: Vec::new(),
        predicted: Vec::new(),
    }))
    .unwrap();
    let location = pointer.get().unwrap();
    assert_eq!((location.at.x, location.at.y), (60.0, 30.0));
    assert_eq!(location.owner, None);
    assert_eq!(root.root.pointer_capture_target(), Some(id));
}

#[kithara::test]
#[case::page_down(true)]
#[case::layout(false)]
fn cancel_reads_the_previous_box_before_it_moves(#[case] keyboard: bool) {
    let mut skin = Skin::resolve_with_font_policy(
        builtin::skin_doc().clone(),
        builtin::text_doc(),
        &SourceUri("fixture:rack".into()),
        &builtin::resolver(),
        FontPolicy::Embedded,
    )
    .expect("resolve the embedded skin");
    skin.scroll.style = ScrollStyle::Rack;
    let bar = Bar::new(&skin);
    let capture = Rc::new(Capture::default());
    let mut target = MasonryNode::control_leaf(
        Rc::clone(&capture),
        Size::new(Length::Fill, Length::Fixed(300.0)),
    );
    let id = target.widget_id();
    let bounds = target.geometry();
    capture
        .bounds
        .set(Rc::clone(&bounds))
        .expect("install bounds once");
    let mut rack = MasonryNode::document(
        NodeLayout::Scroll(Viewport::new(bar, Rc::new(RefCell::new(Window::new())))),
        Size::new(Length::Fill, Length::Fill),
        vec![target],
        false,
        None,
        None,
    );
    rack.hide_overflow(bar.rail());
    rack.hold_keys();
    let mut root = mounted(rack);
    let original = bounds.get();
    assert_eq!(
        root.handle_pointer_event(PointerEvent::Down(press()))
            .expect("deliver the rack press"),
        Handled::Yes
    );
    assert_eq!(root.root.pointer_capture_target(), Some(id));
    if keyboard {
        root.handle_text_event(TextEvent::key_down(Key::Named(NamedKey::PageDown)))
            .expect("deliver PageDown");
    } else {
        root.root.edit_widget(id, |mut target| {
            target.ctx.set_transform(Affine::translate((0.0, -50.0)));
        });
        root.sync_boxes();
    }
    assert_eq!(root.take_actions(), [original]);
    assert!(bounds.get().y0 < original.y0);
    assert!(root.root.pointer_capture_target().is_none());
}

#[kithara::test(timeout(Long))]
fn stashing_a_captured_leaf_submits_its_cancel_action() {
    let capture = Rc::new(Capture::default());
    let mut target =
        MasonryNode::control_leaf(Rc::clone(&capture), Size::new(Length::Fill, Length::Fill));
    let id = target.widget_id();
    let bounds = target.geometry();
    capture
        .bounds
        .set(Rc::clone(&bounds))
        .expect("install bounds");
    let design = Design {
        viewport: DesignViewport::new((100.0, 100.0), Fit::Contain, Insets::default()),
        fit: None,
    };
    let mut root = mounted(MasonryNode::document(
        NodeLayout::Design(design),
        Size::new(Length::Fill, Length::Fill),
        vec![target],
        false,
        None,
        None,
    ));
    root.root.handle_pointer_event(PointerEvent::Down(press()));
    assert_eq!(root.root.pointer_capture_target(), Some(id));
    let original = bounds.get();
    root.root.edit_base_layer(|mut base| {
        let mut node = base.downcast::<Node>();
        node.widget.set_design(design);
        node.ctx.request_layout();
    });
    root.sync().expect("drain actions");
    assert_eq!(root.take_actions(), [original]);
}

#[kithara::test]
#[case::implicit_up(None, 1)]
#[case::explicit_up(Some(PointerButton::Primary), 1)]
#[case::implicit_double(None, 2)]
#[case::explicit_double(Some(PointerButton::Primary), 2)]
fn native_primary_release_matrix(#[case] initial: Option<PointerButton>, #[case] clicks: u8) {
    for button in [
        Some(PointerButton::Secondary),
        Some(PointerButton::Auxiliary),
        None,
        Some(PointerButton::Primary),
    ] {
        let node = MasonryNode::control_leaf(
            Rc::new(Capture::default()),
            Size::new(Length::Fill, Length::Fill),
        );
        let id = node.widget_id();
        let mut root = mounted(node);
        let mut down = press();
        down.button = initial;
        down.state.count = clicks;
        root.handle_pointer_event(PointerEvent::Down(down)).unwrap();
        assert_eq!(root.root.pointer_capture_target(), Some(id));
        let mut up = press();
        up.button = button;
        up.state.count = clicks;
        if matches!(button, None | Some(PointerButton::Primary)) {
            up.state.buttons.remove(PointerButton::Primary);
        }
        root.handle_pointer_event(PointerEvent::Up(up)).unwrap();
        let foreign = matches!(
            button,
            Some(PointerButton::Secondary | PointerButton::Auxiliary)
        );
        assert_eq!(
            root.root.pointer_capture_target(),
            foreign.then_some(id),
            "{button:?}"
        );
    }
}
