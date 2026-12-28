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
        pointer::{PointerButton, PointerButtonEvent, PointerInfo, PointerState, PointerType},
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
    masonry::{
        retained::{MasonryControl, MasonryNode, custom::HostAction},
        widgets::mount::{NodeLayout, Viewport},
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
