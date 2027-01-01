use std::{
    any::Any,
    collections::{BTreeMap, BTreeSet},
};

use iced::{
    Element, Rectangle, Renderer,
    advanced::{
        Layout,
        widget::{Id, Operation, Tree, operation::Focusable},
    },
};

use super::Held;
use crate::{
    engine::Engine,
    hosts::context::{Snapshot, surviving_key},
    render::Published,
};

struct Focus {
    candidates: Vec<String>,
    eligible: BTreeSet<String>,
    focused: Option<String>,
    restore: Option<Option<String>>,
}

impl Operation for Focus {
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Any) {
        if let Some(engine) = state.downcast_mut::<Engine>() {
            self.focused = self
                .focused
                .take()
                .or_else(|| engine.focused_path().map(str::to_owned));
            self.eligible
                .extend(engine.focus_paths().map(str::to_owned));
            if let Some(key) = &self.restore {
                engine.focus_path(key.as_deref());
            }
        }
    }

    fn focusable(&mut self, id: Option<&Id>, _: Rectangle, state: &mut dyn Focusable) {
        if let Some(path) = self
            .candidates
            .iter()
            .find(|p| id == Some(&Id::from((*p).clone())))
        {
            self.eligible.insert(path.clone());
            if state.is_focused() {
                self.focused = Some(path.clone());
            }
        }
        if let Some(restore) = &self.restore {
            if restore
                .as_ref()
                .is_some_and(|p| id == Some(&Id::from(p.clone())))
            {
                state.focus();
            } else {
                state.unfocus();
            }
        }
    }

    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
}

fn operation(snapshot: &Snapshot) -> Focus {
    let mut candidates = BTreeSet::new();
    for zone in &snapshot.zones {
        candidates.insert(zone.key.clone());
        candidates.extend(zone.ancestors.iter().cloned());
    }
    Focus {
        candidates: candidates.into_iter().collect(),
        eligible: BTreeSet::new(),
        focused: None,
        restore: None,
    }
}

fn offsets(tree: &Tree, result: &mut BTreeMap<String, f32>) {
    if let Some((path, offset)) = crate::iced::immediate::viewport::context_scroll(tree) {
        result.insert(path.to_owned(), offset);
    }
    for child in &tree.children {
        offsets(child, result);
    }
}

pub(crate) fn prepare(
    child: &mut Element<'_, Published>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
    held: &Held,
    mut snapshot: Snapshot,
) {
    let mut scrolls = BTreeMap::new();
    offsets(tree, &mut scrolls);
    snapshot.apply_scrolls(layout.bounds().into(), &scrolls);
    let mut surface = held.surface.borrow_mut();
    if !surface.sync(snapshot.clone()) {
        held.closed.set(surface.close() || held.closed.get());
    }
    if let Some(open) = snapshot.open {
        if surface.session.accepts(&open.request, &surface.snapshot)
            && surface
                .open
                .as_ref()
                .is_none_or(|o| o.request.token != open.request.token)
        {
            surface.show(open.request, open.menu);
        }
    } else if surface.open.is_some() {
        held.closed.set(surface.close() || held.closed.get());
    }
    drop(surface);
    if held.fresh.replace(false) {
        restore(child, tree, layout, renderer, held);
    }
    let mut focus = operation(&held.surface.borrow().snapshot);
    child
        .as_widget_mut()
        .operate(tree, layout, renderer, &mut focus);
    *held.focus.borrow_mut() = focus.focused;
}

fn restore(
    child: &mut Element<'_, Published>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
    held: &Held,
) {
    let request = {
        let mut surface = held.surface.borrow_mut();
        if surface.session.pending() || !surface.session.focused {
            return;
        }
        surface.session.restore.take()
    };
    if let Some(request) = request {
        let snapshot = held.surface.borrow().snapshot.clone();
        let mut focus = operation(&snapshot);
        child
            .as_widget_mut()
            .operate(tree, layout, renderer, &mut focus);
        focus.restore = Some(surviving_key(&request, &snapshot, |p| {
            focus.eligible.contains(p)
        }));
        child
            .as_widget_mut()
            .operate(tree, layout, renderer, &mut focus);
    }
}
