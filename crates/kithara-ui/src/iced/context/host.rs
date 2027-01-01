use std::cell::RefCell;

use iced::{
    Element, Event, Length, Rectangle, Renderer, Size, Theme, Vector,
    advanced::{
        Clipboard, Shell, Widget,
        layout::{self, Layout, Node},
        mouse::{self, Cursor},
        overlay::{self as overlays, Nested},
        renderer,
        widget::{
            Operation, Tree,
            tree::{State, Tag},
        },
    },
};

#[cfg(target_arch = "wasm32")]
use super::browser;
use super::{focus, overlay};
use crate::{
    hosts::context::{Snapshot, Surface},
    render::{Published, Skin, document::Ctx},
};

struct Host<'document> {
    child: Element<'document, Published>,
    skin: &'document Skin,
    snapshot: Snapshot,
}

#[derive(Default)]
pub(super) struct Held {
    pub(super) surface: RefCell<Surface>,
    pub(super) focus: RefCell<Option<String>>,
    pub(super) cancel: std::cell::Cell<bool>,
    pub(super) fresh: std::cell::Cell<bool>,
    #[cfg(target_arch = "wasm32")]
    browser: RefCell<Option<browser::Suppression>>,
}

#[cfg(target_arch = "wasm32")]
impl Held {
    fn attach_browser(&self) {
        let mut browser = self.browser.borrow_mut();
        if browser.is_none() {
            *browser = browser::attach();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Held {
    fn attach_browser(&self) {}
}

pub(crate) fn mount<'document>(
    child: Element<'document, Published>,
    ctx: Ctx<'document, '_>,
    skin: &'document Skin,
) -> Element<'document, Published> {
    Element::new(Host {
        child,
        skin,
        snapshot: Snapshot::capture(ctx, ctx.stage_room()),
    })
}

impl Widget<Published, Theme, Renderer> for Host<'_> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.child)]
    }
    fn tag(&self) -> Tag {
        Tag::of::<Held>()
    }
    fn state(&self) -> State {
        State::new(Held::default())
    }
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }
    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.child));
        tree.state.downcast_ref::<Held>().fresh.set(true);
    }
    fn layout(&mut self, tree: &mut Tree, renderer: &Renderer, limits: &layout::Limits) -> Node {
        let child = self
            .child
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        Node::with_children(
            limits.resolve(Length::Fill, Length::Fill, child.size()),
            vec![child],
        )
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        pointer: Cursor,
        viewport: &Rectangle,
    ) {
        if let Some(child) = layout.children().next() {
            self.child.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                child,
                pointer,
                viewport,
            );
        }
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        pointer: Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        layout
            .children()
            .next()
            .map_or(mouse::Interaction::None, |child| {
                self.child.as_widget().mouse_interaction(
                    &tree.children[0],
                    child,
                    pointer,
                    viewport,
                    renderer,
                )
            })
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if let Some(child) = layout.children().next() {
            self.child
                .as_widget_mut()
                .operate(&mut tree.children[0], child, renderer, operation);
        }
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlays::Element<'b, Published, Theme, Renderer>> {
        let child_layout = layout.children().next()?;
        tree.state.downcast_ref::<Held>().attach_browser();
        focus::prepare(
            &mut self.child,
            &mut tree.children[0],
            child_layout,
            renderer,
            tree.state.downcast_ref::<Held>(),
            self.snapshot.clone(),
            layout.bounds().into(),
        );
        if tree.state.downcast_ref::<Held>().fresh.replace(false) {
            focus::restore(
                &mut self.child,
                &mut tree.children[0],
                child_layout,
                renderer,
                tree.state.downcast_ref::<Held>(),
            );
        }
        tree.state
            .downcast_ref::<Held>()
            .surface
            .borrow_mut()
            .layout(self.skin);
        let child = self.child.as_widget_mut().overlay(
            &mut tree.children[0],
            child_layout,
            renderer,
            viewport,
            translation,
        );
        Some(overlays::Element::new(Box::new(overlay::Menu {
            held: tree.state.downcast_ref::<Held>(),
            skin: self.skin,
            child: RefCell::new(child.map(Nested::new)),
        })))
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        pointer: Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
        viewport: &Rectangle,
    ) {
        if let Some(child) = layout.children().next() {
            if tree.state.downcast_ref::<Held>().cancel.replace(false) {
                crate::iced::immediate::cancel_captures(&mut tree.children[0], &mut Vec::new());
            }
            if !shell.is_event_captured() {
                self.child.as_widget_mut().update(
                    &mut tree.children[0],
                    event,
                    child,
                    pointer,
                    renderer,
                    clipboard,
                    shell,
                    viewport,
                );
            }
        }
    }
}
