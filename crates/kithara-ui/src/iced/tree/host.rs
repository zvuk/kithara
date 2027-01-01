use std::{any::Any, ops::Range};

use iced::{
    Border, Color, Element, Event, Length, Point, Rectangle, Renderer, Size, Theme, Vector,
    advanced::{
        Clipboard, Renderer as _, Shell, Widget as IcedWidget,
        layout::{self, Layout},
        mouse,
        mouse::Cursor,
        overlay, renderer,
        renderer::Quad,
        widget::{self, Operation, Tree, operation::focusable, tree::Tag},
    },
    widget::canvas::Action,
    window,
    window::RedrawRequest,
};
use kithara_platform::time::Instant;

use super::{
    event::{captures_event, control_pointer_answered, document_input, host_input, pointer_down},
    geometry::{Capture, HostedLayout, Pick, Picked, PressKind},
};
use crate::{
    backends::rect_rectangle,
    consts,
    draw::Rect,
    engine::{Engine, Target},
    expand::ExpandedNode,
    hosts::picker::Menu,
    iced::{
        controls::{blur_artwork, snapped, sync_tree_scroll},
        immediate::{Pressed, blur_custom, blur_window, clipped, project_capture},
        picker::{hosted_picker_overlay, sync_picker},
        skin::IcedSkin,
        table::sync_table_scroll,
        text_input::{blur_field, sync_text_input},
        tree::{engine as engine_event, measure},
    },
    interact::{Hit, Input, PointerId, PointerPhase, iced as iced_interact},
    module::ChromeStyle,
    render::{Published, Skin, document::Ctx},
    skin::ColorRole,
};

#[derive(Clone, Copy)]
pub(super) struct ModuleHost<'a> {
    pub(super) instance: &'a str,
    pub(super) chrome: ChromeStyle,
    pub(super) collapsed: bool,
    pub(super) drop: Option<Border>,
    pub(super) os_hovered: bool,
}

pub(super) fn module_host<'a>(
    child: Element<'a, Published>,
    spec: ModuleHost<'a>,
) -> Element<'a, Published> {
    Element::new(Host {
        child,
        layout: HostedLayout::module(spec),
        outline: spec.drop.unwrap_or_default(),
        focus: Border::default(),
        os_hovered: spec.os_hovered,
    })
}

pub(in crate::iced) fn pending_child(tree: &mut Tree) -> Option<&mut Engine> {
    if tree.tag == Tag::of::<State>() {
        let engine = &mut tree.state.downcast_mut::<State>().engine;
        if engine.pending_press().is_some() {
            return Some(engine);
        }
    }
    tree.children.iter_mut().find_map(pending_child)
}

pub(in crate::iced) fn press_engine(tree: &mut Tree) -> Option<&mut Engine> {
    (tree.tag == Tag::of::<State>()).then(|| &mut tree.state.downcast_mut::<State>().engine)
}

pub(in crate::iced) struct Retire(pub Option<PointerId>);

pub(super) fn blur_tree(tree: &mut Tree) {
    blur(tree, None);
}

pub(in crate::iced) fn focus_choices(tree: &mut Tree, selected: &str, count: usize) {
    if tree.tag == Tag::of::<State>() {
        let state = tree.state.downcast_mut::<State>();
        state.engine.focus_choices(selected, count);
    }
}

pub(in crate::iced) fn blur_skipped(tree: &mut Tree, shell: &mut Shell<'_, Published>) {
    blur(tree, Some(shell));
}

fn blur(tree: &mut Tree, mut skipped: Option<&mut Shell<'_, Published>>) {
    if tree.tag == Tag::of::<State>() {
        let state = tree.state.downcast_mut::<State>();
        let engine = &mut state.engine;
        if let Some(shell) = skipped.as_deref_mut() {
            if engine.focused_path().is_some() {
                engine.router.clear_focus(&mut engine.components);
                shell.invalidate_layout();
                shell.request_redraw();
            }
        } else {
            engine.retain_visible_input(&[]);
            if state.holder.take().is_some() {
                mark_windows(&mut tree.children[0], &[]);
            }
        }
    } else if tree.tag == Tag::of::<measure::State>()
        && let Some((_, surface)) = &mut tree.state.downcast_mut::<measure::State>().surface
    {
        surface.close();
    } else {
        blur_artwork(tree);
        if let Some(shell) = skipped.as_deref_mut() {
            blur_custom(tree);
            blur_window(tree);
            blur_field(tree, shell);
        }
    }
    for child in &mut tree.children {
        blur(child, skipped.as_deref_mut());
    }
}

pub(in crate::iced) fn engine_captured(tree: &Tree) -> bool {
    (tree.tag == Tag::of::<State>() && tree.state.downcast_ref::<State>().engine.captures_pointer())
        || tree.children.iter().any(engine_captured)
}

fn mark_windows(tree: &mut Tree, paths: &[&str]) {
    if tree.tag != Tag::of::<State>() {
        project_capture(tree, paths);
        for child in &mut tree.children {
            mark_windows(child, paths);
        }
    }
}

pub(super) fn hosted<'a>(
    child: Element<'a, Published>,
    layout: HostedLayout,
    skin: &Skin,
) -> Element<'a, Published> {
    let focus = Border {
        color: skin.color(ColorRole::AccentStrong),
        width: consts::FOCUS_WIDTH,
        ..Border::default()
    };
    Element::new(Host {
        child,
        layout,
        focus,
        outline: Border::default(),
        os_hovered: false,
    })
}

pub(super) fn host<'a>(
    child: Element<'a, Published>,
    root: &ExpandedNode,
    ctx: Ctx<'_, '_>,
    skin: &Skin,
) -> Element<'a, Published> {
    hosted(child, HostedLayout::new(root, ctx, skin), skin)
}

struct Host<'a> {
    child: Element<'a, Published>,
    layout: HostedLayout,
    outline: Border,
    focus: Border,
    os_hovered: bool,
}

struct State {
    engine: Engine,
    last_hovered_control: Option<String>,
    last_mouse_interaction: Option<mouse::Interaction>,
    zone: Zone,
    /// The pointer whose input last reached a component that captures it.
    holder: Option<PointerId>,
}

#[derive(Default)]
struct Captured {
    event: bool,
    pointer: bool,
    scroll: bool,
}

impl Captured {
    fn blur_child_on_press(
        &self,
        tree: &mut Tree,
        input: Option<Input<'_>>,
        took_focus: bool,
        shell: &mut Shell<'_, Published>,
    ) {
        if (self.event || took_focus) && pointer_down(input) {
            blur_skipped(tree, shell);
            shell.request_redraw();
        }
    }
}

#[derive(Clone, Copy)]
struct ProjectionChanges {
    item: bool,
    overlay: bool,
    picker: bool,
    scroll: bool,
    text: bool,
}

impl State {
    fn new(layout: &HostedLayout) -> Self {
        let mut engine = Engine::default();
        engine.reconcile(layout.descriptors());
        Self {
            engine,
            last_hovered_control: None,
            last_mouse_interaction: None,
            zone: Zone {
                path: layout.drop_zone().map(str::to_owned),
                hovered: false,
            },
            holder: None,
        }
    }
}

pub(super) struct Zone {
    path: Option<String>,
    hovered: bool,
}

impl Zone {
    fn follow(&mut self, path: Option<&str>) {
        if self.path.as_deref() != path {
            self.path = path.map(str::to_owned);
            self.hovered = false;
        }
    }

    pub(super) fn hover(&mut self, zone: Option<&str>) {
        self.hovered = self.path.is_some() && self.path.as_deref() == zone;
    }
}

impl Host<'_> {
    fn admits(&self, layout: Layout<'_>, cursor: Cursor) -> bool {
        let HostedLayout::Mask(pose, region, _) = &self.layout else {
            return true;
        };
        let hit = iced_interact::hit(layout.bounds(), cursor).unapply(*pose);
        region.as_ref().is_some_and(|mask| mask.admit(hit).over())
    }

    fn sync_capture(&self, tree: &mut Tree, layout: Layout<'_>, state: &State) {
        let mut paths: Vec<&str> = Vec::new();
        if state.holder.is_some() {
            let mut targets: Vec<Target<'_>> = Vec::new();
            let mut windows: Vec<(&str, Range<usize>)> = Vec::new();
            super::geometry::append_targets(
                &self.layout,
                layout,
                Cursor::Unavailable,
                Some(&state.engine),
                &mut targets,
                &mut |_| {},
                &mut |path, range| windows.push((path, range)),
            );
            paths.extend(windows.into_iter().filter_map(|(path, range)| {
                targets[range]
                    .iter()
                    .any(|target| state.engine.captures(target.path))
                    .then_some(path)
            }));
        }
        mark_windows(tree, &paths);
    }

    fn child_first(
        &self,
        input: Option<Input<'_>>,
        targets: &[Target<'_>],
        engine: &Engine,
        menu_open: bool,
    ) -> bool {
        let layout = self.layout.content();
        matches!(layout, HostedLayout::Pressable { child: None, .. })
            || (picks_target(input)
                && !engine.captures_pointer()
                && !menu_open
                && engine
                    .active_hit(targets)
                    .is_some_and(|target| target.native))
    }

    /// Return the focus bounds only for a fully visible control.
    fn focused_bounds(
        &self,
        engine: &Engine,
        layout: Layout<'_>,
        viewport: Rectangle,
    ) -> Option<Rectangle> {
        let path = engine.outlined_path()?;
        let hit = |cursor| {
            self.layout
                .targets_in(viewport.into(), layout, cursor, engine)
                .into_iter()
                .find(|target| target.path == path)
                .map(|target| target.hit)
        };
        let bounds = rect_rectangle(hit(Cursor::Unavailable)?.area());
        let inner = bounds.shrink(consts::FOCUS_WIDTH / 2.0);
        [
            inner.position(),
            Point::new(inner.x + inner.width, inner.y + inner.height),
        ]
        .into_iter()
        .all(|corner| hit(clipped(Cursor::Available(corner), viewport)).is_some_and(Hit::over))
        .then(|| snapped(bounds))
    }

    fn route_input(
        &self,
        engine: &mut Engine,
        input: Option<Input<'_>>,
        targets: &[Target<'_>],
        shell: &mut Shell<'_, Published>,
        child_first: bool,
    ) -> Captured {
        let Some(input) = input else {
            return Captured::default();
        };
        if child_first && shell.is_event_captured() {
            if pointer_down(Some(input)) {
                engine.router.clear_focus(&mut engine.components);
            }
            return Captured::default();
        }
        let Some(emission) = engine.handle(input, targets, Instant::now()) else {
            return Captured::default();
        };
        let event = emission.outcome.is_captured();
        let thumb_moved = matches!(input, Input::Pointer(_)) && !emission.outcome.has_value();
        let scroll = event
            && (matches!(input, Input::Wheel(_)) || thumb_moved)
            && engine.scroll_offset(&emission.path).is_some();
        let pointer = control_pointer_answered(engine, input, &emission.path, event)
            || (event
                && matches!(
                    self.layout.content(),
                    HostedLayout::SelfMeasuredControl(_)
                        | HostedLayout::Stage { .. }
                        | HostedLayout::Group {
                            surfaced: Some(_),
                            ..
                        }
                        | HostedLayout::Pressable { child: None, .. }
                )
                && pointer_down(Some(input)));
        let captured = Captured {
            event,
            pointer,
            scroll,
        };
        if let Some(action) = engine_event(&emission.path, emission.child, emission.outcome) {
            publish_action(shell, action);
        }
        captured
    }

    fn sync_projections(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        shell: &mut Shell<'_, Published>,
        engine: &Engine,
        changed: ProjectionChanges,
    ) {
        if !(changed.scroll || changed.item || changed.picker || changed.overlay || changed.text) {
            return;
        }
        let plan = &self.layout;
        let targets = plan.targets_with_engine(layout, Cursor::Unavailable, Some(engine));
        sync_scrolls(&mut self.child, tree, layout, renderer, engine, &targets);
        if changed.picker {
            sync_pickers(&mut self.child, tree, layout, renderer, plan, engine);
        }
        if changed.text {
            sync_text_inputs(&mut self.child, tree, layout, renderer, engine);
        }
        if changed.picker || changed.overlay {
            shell.invalidate_layout();
        }
        shell.request_redraw();
    }

    fn track_cursor(
        &self,
        state: &mut State,
        (layout, cursor, room): (Layout<'_>, Cursor, Rect),
        event: &Event,
        shell: &mut Shell<'_, Published>,
    ) {
        if matches!(event, Event::Window(window::Event::RedrawRequested(_))) {
            let targets = self.layout.targets_in(room, layout, cursor, &state.engine);
            let request = iced_interact::input_method(state.engine.input_method(&targets));
            shell.request_input_method(&request);
        }

        if shell.redraw_request() != RedrawRequest::NextFrame {
            let targets = self.layout.targets_in(room, layout, cursor, &state.engine);
            let interaction = state.engine.cursor(&targets).into();
            let hovered = hovered_control(&targets);
            if matches!(event, Event::Window(window::Event::RedrawRequested(_))) {
                if state.last_hovered_control.as_deref() != hovered {
                    state.last_hovered_control = hovered.map(ToOwned::to_owned);
                }
                state.last_mouse_interaction = Some(interaction);
            } else if state
                .last_mouse_interaction
                .is_some_and(|last| last != interaction)
                || state.last_hovered_control.as_deref() != hovered
            {
                shell.request_redraw();
            }
        }
    }
}

impl IcedWidget<Published, Theme, Renderer> for Host<'_> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.child)]
    }

    fn diff(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<State>();
        state.engine.reconcile(self.layout.descriptors());
        state.zone.follow(self.layout.drop_zone());
        tree.diff_children(std::slice::from_ref(&self.child));
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: Cursor,
        viewport: &Rectangle,
    ) {
        if let HostedLayout::Pressable { plan, .. } = self.layout.content() {
            plan.project_press(&tree.state.downcast_ref::<State>().engine);
        }
        self.child.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
        let state = tree.state.downcast_ref::<State>();
        if let Some(bounds) = self.focused_bounds(&state.engine, layout, *viewport) {
            renderer.fill_quad(
                Quad {
                    bounds: bounds.expand(consts::FOCUS_REACH),
                    border: self.focus,
                    ..Quad::default()
                },
                Color::TRANSPARENT,
            );
        }
        if state.zone.hovered || self.os_hovered {
            renderer.fill_quad(
                Quad {
                    bounds: layout.bounds(),
                    border: self.outline,
                    ..Quad::default()
                },
                Color::TRANSPARENT,
            );
        }
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let node = self
            .child
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        let child_layout = Layout::new(&node);
        let state = tree.state.downcast_mut::<State>();
        let targets = self.layout.reconcile(child_layout, &mut state.engine);
        if state.holder.is_some() {
            note_holder(state, None);
            self.sync_capture(&mut tree.children[0], child_layout, state);
        }
        for target in &targets {
            state
                .engine
                .set_scroll_viewport(target.path, target.hit.area());
        }
        let engine = &state.engine;
        let child = &mut self.child;
        let subtree = &mut tree.children[0];
        sync_scrolls(child, subtree, child_layout, renderer, engine, &targets);
        sync_pickers(child, subtree, child_layout, renderer, &self.layout, engine);
        sync_text_inputs(child, subtree, child_layout, renderer, engine);
        node
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        if !self.admits(layout, cursor) {
            return mouse::Interaction::None;
        }
        let engine = &tree.state.downcast_ref::<State>().engine;
        let targets = self
            .layout
            .targets_in((*viewport).into(), layout, cursor, engine);
        let interaction = engine.cursor(&targets).into();
        if interaction == mouse::Interaction::None {
            let child = self.child.as_widget();
            child.mouse_interaction(&tree.children[0], layout, cursor, viewport, renderer)
        } else {
            interaction
        }
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let bounds = layout.bounds();
        let state = tree.state.downcast_mut::<State>();
        operation.custom(None, bounds, &mut state.zone);
        operation.custom(None, bounds, &mut state.engine);
        let Some(probe) = Pick::request(operation, bounds) else {
            if let Some(holder) = state.holder.filter(|_| state.engine.captures_pointer()) {
                let mut retire = Retire(None);
                operation.custom(None, bounds, &mut retire);
                if retire.0 == Some(holder) {
                    state.engine.retain_visible_input(&[]);
                    state.holder = None;
                    mark_windows(&mut tree.children[0], &[]);
                } else {
                    operation.custom(None, bounds, &mut Capture(holder));
                }
            }
            self.child
                .as_widget_mut()
                .operate(&mut tree.children[0], layout, renderer, operation);
            return;
        };
        if !self.admits(layout, probe.cursor()) {
            return;
        }
        let pickers = self.layout.picker_snapshots(&state.engine);
        if pickers.iter().any(|(_, snapshot)| snapshot.open) {
            Pick::report(operation, bounds, Picked::surface(PressKind::Blocked));
            return;
        }
        let mut child = Pick::new(probe);
        self.child
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut child);
        child.target = super::geometry::press_target(
            &self.layout,
            layout,
            probe.cursor(),
            &state.engine,
            child.target.take(),
            &child.misses,
        );
        child.finish(operation, bounds);
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Published, Theme, Renderer>> {
        let layout_tree = &self.layout;
        let state = tree.state.downcast_mut::<State>();
        let open = layout_tree
            .picker_snapshots(&state.engine)
            .iter()
            .any(|(_, snapshot)| snapshot.open);
        let widget = self.child.as_widget_mut();
        let subtree = &mut tree.children[0];
        let child = widget.overlay(subtree, layout, renderer, viewport, translation)?;
        if !open {
            return Some(child);
        }
        Some(hosted_picker_overlay(
            child,
            move |event, (cursor, room), shell| {
                let room = Rectangle::with_size(room) - translation;
                let at = (layout, cursor - translation, room.into());
                route_open_picker(layout_tree, state, at, event, shell)
            },
        ))
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(State::new(&self.layout))
    }

    fn tag(&self) -> Tag {
        Tag::of::<State>()
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State>();
        let pasted = state
            .engine
            .editing_text()
            .then(|| crate::iced::text_input::paste(event, clipboard))
            .flatten();
        let event = pasted.as_ref().unwrap_or(event);
        let focus_before = state.engine.focused_path().map(ToOwned::to_owned);
        let outlined_before = state.engine.outlined_path().map(ToOwned::to_owned);
        let item_was_pressed = state.engine.has_pressed_item();
        let picker_before = self.layout.picker_snapshots(&state.engine);
        let menu_open = picker_before.iter().any(|(_, snapshot)| snapshot.open);
        let input = host_input(event, cursor, menu_open);
        if picks_target(input) && !self.admits(layout, cursor) {
            if pointer_down(input) {
                blur_skipped(tree, shell);
            }
            return;
        }
        let text_before = state.engine.text_input_snapshots();
        let room = (*viewport).into();
        let mut targets =
            self.layout
                .targets_for_input(&state.engine, input, (layout, cursor, room));
        let child_first = self.child_first(input, &targets, &state.engine, menu_open);
        if child_first {
            let mut messages = Vec::new();
            let mut child = Shell::new(&mut messages);
            self.child.as_widget_mut().update(
                &mut tree.children[0],
                event,
                layout,
                cursor,
                renderer,
                clipboard,
                &mut child,
                viewport,
            );
            merge_child(shell, child, pointer_down(input));
            targets.retain(|t| !t.delegated);
        }
        let state = tree.state.downcast_mut::<State>();
        let holder = state.holder;
        let captured = self.route_input(&mut state.engine, input, &targets, shell, child_first);
        note_holder(state, input);
        if holder != state.holder {
            self.sync_capture(&mut tree.children[0], layout, state);
            shell.request_redraw();
        }
        let took_focus = state
            .engine
            .focused_path()
            .is_some_and(|path| focus_before.as_deref() != Some(path));
        if took_focus {
            let mut unfocus = focusable::unfocus();
            self.child.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut unfocus,
            );
        }
        captured.blur_child_on_press(&mut tree.children[0], input, took_focus, shell);
        let handled = input.filter(|_| captured.event);
        if let Some(mut pressed) = Pressed::of(handled, cursor) {
            self.child.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut pressed,
            );
        }
        if !captured.event && !child_first {
            self.child.as_widget_mut().update(
                &mut tree.children[0],
                event,
                layout,
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
        }
        if outlined_before.as_deref() != state.engine.outlined_path() {
            shell.request_redraw();
        }
        let item_projection_changed = item_was_pressed || state.engine.has_pressed_item();
        let picker_after = self.layout.picker_snapshots(&state.engine);
        let picker_projection_changed = picker_before != picker_after;
        let text_after = state.engine.text_input_snapshots();
        let text_projection_changed = text_before != text_after;
        let picker_overlay_needs_rebuild =
            matches!(
                handled,
                Some(Input::KeyPressed { .. } | Input::KeyReleased { .. })
            ) && picker_after.iter().any(|(_, snapshot)| snapshot.open);
        self.sync_projections(
            &mut tree.children[0],
            layout,
            renderer,
            shell,
            &state.engine,
            ProjectionChanges {
                item: item_projection_changed,
                overlay: picker_overlay_needs_rebuild,
                picker: picker_projection_changed,
                scroll: captured.scroll,
                text: text_projection_changed,
            },
        );
        if captures_event(
            input,
            captured.event,
            captured.scroll,
            captured.pointer,
            state.engine.captures_pointer(),
        ) {
            shell.capture_event();
        }

        self.track_cursor(state, (layout, cursor, room), event, shell);
    }

    delegate::delegate! {
        to self.child.as_widget() {
            fn size(&self) -> Size<Length>;
            fn size_hint(&self) -> Size<Length>;
        }
    }
}

/// Rebuild after the batch when the last menu closes so Iced keeps pending releases.
fn route_open_picker(
    layout_tree: &HostedLayout,
    state: &mut State,
    (layout, cursor, room): (Layout<'_>, Cursor, Rect),
    event: &Event,
    shell: &mut Shell<'_, Published>,
) -> bool {
    let Some(input @ (Input::Pointer(_) | Input::Wheel(_))) = document_input(event, cursor) else {
        return false;
    };
    let engine = &mut state.engine;
    if let Input::Pointer(pointer) = input
        && !matches!(pointer.phase, PointerPhase::Down | PointerPhase::Move)
        && !engine.captures_pointer()
    {
        return false;
    }
    let before = layout_tree.picker_snapshots(engine);
    if !before.iter().any(|(_, snapshot)| snapshot.open) {
        return false;
    }
    let mut targets = layout_tree.targets_in(room, layout, cursor, engine);
    if matches!(input, Input::Wheel(_)) {
        targets.retain(|target| {
            target.hit.over()
                && before
                    .iter()
                    .any(|(path, menu)| menu.open && *path == target.path)
        });
    }
    let emission = engine.handle(input, &targets, Instant::now());
    let after = layout_tree.picker_snapshots(engine);
    if state.holder.is_some() != engine.captures_pointer() || before != after {
        if state.holder.is_none() {
            note_holder(state, Some(input));
        }
        shell.request_redraw();
        if after.iter().any(|(_, menu)| menu.open) {
            shell.invalidate_layout();
        } else {
            shell.invalidate_widgets();
        }
    }
    let Some(emission) = emission else {
        return false;
    };
    let captured = emission.outcome.is_captured();
    if let Some(action) = engine_event(&emission.path, emission.child, emission.outcome) {
        publish_action(shell, action);
    }
    if captured {
        shell.capture_event();
    }
    captured
}

fn sync_scrolls(
    child: &mut Element<'_, Published>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
    engine: &Engine,
    targets: &[Target<'_>],
) {
    for target in targets {
        let Some(offset) = engine.scroll_offset(target.path) else {
            continue;
        };
        let mut sync = sync_tree_scroll(target.path, offset);
        child
            .as_widget_mut()
            .operate(tree, layout, renderer, &mut sync);
        let horizontal_path = format!("{}/scroll-x", target.path);
        let horizontal = engine.scroll_offset(&horizontal_path).unwrap_or(0.0);
        let pressed = engine.pressed_item_index(target.path);
        let mut sync = sync_table_scroll(target.path, horizontal, pressed, offset);
        child
            .as_widget_mut()
            .operate(tree, layout, renderer, &mut sync);
    }
}

fn sync_pickers(
    child: &mut Element<'_, Published>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
    layout_tree: &HostedLayout,
    engine: &Engine,
) {
    for Menu { path, .. } in layout_tree.menus() {
        let snapshot = engine.picker_snapshot(path).unwrap_or_default();
        let mut sync = sync_picker(path, snapshot);
        child
            .as_widget_mut()
            .operate(tree, layout, renderer, &mut sync);
    }
}

fn sync_text_inputs(
    child: &mut Element<'_, Published>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
    engine: &Engine,
) {
    for (path, snapshot) in engine.text_input_snapshots() {
        let mut sync = sync_text_input(&path, snapshot);
        child
            .as_widget_mut()
            .operate(tree, layout, renderer, &mut sync);
    }
}

fn hovered_control<'a>(targets: &[Target<'a>]) -> Option<&'a str> {
    targets
        .iter()
        .rev()
        .find(|target| target.hit.over())
        .map(|target| target.path)
}

/// Records which pointer a captured component answers, and forgets it once
/// the capture ends.
fn note_holder(state: &mut State, input: Option<Input<'_>>) {
    if !state.engine.captures_pointer() {
        state.holder = None;
        return;
    }
    if let Some(Input::Pointer(pointer)) = input {
        state.holder = Some(pointer.id);
    }
}

fn picks_target(input: Option<Input<'_>>) -> bool {
    pointer_down(input) || matches!(input, Some(Input::Wheel(_)))
}

fn merge_child<M>(shell: &mut Shell<'_, M>, mut child: Shell<'_, M>, down: bool) {
    if down && !child.is_empty() {
        child.capture_event();
    }
    shell.merge(child, std::convert::identity);
}

pub(crate) fn absorb_shell(into: &mut Shell<'_, Published>, local: &Shell<'_, Published>) {
    if local.is_event_captured() {
        into.capture_event();
    }
    absorb_effects(into, local);
}

pub(super) fn absorb_effects(into: &mut Shell<'_, Published>, local: &Shell<'_, Published>) {
    if local.is_layout_invalid() {
        into.invalidate_layout();
    }
    if local.are_widgets_invalid() {
        into.invalidate_widgets();
    }
    into.request_redraw_at(local.redraw_request());
    into.input_method_mut().merge(local.input_method());
}

fn publish_action(shell: &mut Shell<'_, Published>, action: Action<Published>) {
    let (message, redraw_request, _) = action.into_inner();
    shell.request_redraw_at(redraw_request);
    if let Some(message) = message {
        shell.publish(message);
    }
}

pub(crate) fn widget_state_sync<'a, S, T>(
    path: &'a str,
    value: T,
    apply: fn(&mut S, &str, T),
) -> impl Operation + 'a
where
    S: 'static,
    T: Clone + Send + 'a,
{
    struct Op<'a, S, T> {
        apply: fn(&mut S, &str, T),
        path: &'a str,
        value: T,
    }

    impl<S: 'static, T: Clone + Send> Operation for Op<'_, S, T> {
        fn custom(&mut self, _id: Option<&widget::Id>, _bounds: Rectangle, state: &mut dyn Any) {
            if let Some(state) = state.downcast_mut::<S>() {
                (self.apply)(state, self.path, self.value.clone());
            }
        }

        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
    }

    Op { apply, path, value }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc, sync::LazyLock};

    use iced::{
        Point, Rectangle, Size,
        advanced::{
            InputMethod as IcedInputMethod, clipboard, input_method,
            layout::{Layout, Limits},
            overlay,
            widget::{Tree, tree::Tag},
        },
        keyboard::{
            self, Location, Modifiers as IcedModifiers,
            key::{Code, Named, Physical},
        },
        mouse::{self, Button, Cursor},
        time::Instant as IcedInstant,
        widget::{Space, Stack, container, mouse_area},
        window,
    };
    use kithara_test_utils::kithara;
    use num_traits::cast::AsPrimitive;

    use self::hosting::{hosted_child, render_compiled};
    use super::*;
    use crate::{
        builtin,
        compile::{Address, CompiledNode, CompiledUi, compile},
        draw::{DrawList, Pt, Rect},
        engine::{Descriptor, PickerSnapshot, Presses, ScrollConfig},
        expand::{ControlSpec, ExpandedNode, header_path},
        hosts::{
            drop_fixture,
            event::control_event,
            layer::{HostLayer, LayerHit, WindowLayerProgram},
            solve::{Length as SolveLength, Size as SolveSize},
        },
        iced::{
            immediate::{ModuleChrome, WheelSurface},
            layer::window_layer,
            testing::headless_renderer,
            text_input::ClipboardText,
            tree::control::HostedControl,
        },
        ids::EndpointId,
        interact::{CursorShape, Key, Modifiers, ScrollAxis, mouse as mouse_input},
        module::{IconName, WaveStyle},
        registry::{EndpointCategory, EndpointDesc, EndpointRegistry, ValueKind},
        render::{
            Badge, Carry, ControlAction, InputOwner, ReadValue, Reads, StereoLevels, TableCell,
            TableRow, TreeRow, WaveBands, WaveBucket, WaveformView, WindowCommand,
            document::{Clock, Ctx},
        },
        shaping::TextResources,
        source::{MemResolver, UiConfig},
        view,
    };

    mod hosting {
        use std::ptr;

        use iced::widget::Space;

        use crate::{
            compile::CompiledNode,
            draw::Transform,
            expand::{Binding, ControlSpec, ExpandedNode},
            iced::tree::node::IcedHost,
            ids::InternId,
            layout::Axis,
            module::MeasureAxis,
            render::{
                InputOwner, Published, Skin,
                document::{
                    Ctx, Group, GroupMount, Host, Measured, Modal, Module, PlacedMount, Popover,
                    Presses, SplitMount, StageMount, render,
                },
            },
            size::SizeSpec,
        };

        type Output<'a> = iced::Element<'a, Published>;

        pub(super) fn render_compiled<'a>(
            node: &CompiledNode,
            ctx: Ctx<'a, '_>,
            skin: &'a Skin,
        ) -> Output<'a> {
            render(node, ctx, IcedHost::new(ctx, skin))
        }

        pub(super) fn hosted_child<'a>(
            document: &CompiledNode,
            target: &ExpandedNode,
            ctx: Ctx<'a, '_>,
            skin: &'a Skin,
        ) -> Output<'a> {
            let mut child = None;
            drop(render(
                document,
                ctx,
                Hosting {
                    target,
                    child: &mut child,
                    inner: IcedHost::new(ctx, skin),
                },
            ));
            child.expect("the document must host the target node")
        }

        struct Hosting<'a, 'r, 'c> {
            target: &'c ExpandedNode,
            child: &'c mut Option<Output<'a>>,
            inner: IcedHost<'a, 'r>,
        }

        impl<'a> Host for Hosting<'a, '_, '_> {
            type Output = Output<'a>;

            const MOUNTS_HIDDEN: bool = <IcedHost<'a, '_> as Host>::MOUNTS_HIDDEN;

            fn hosted(
                &mut self,
                node: &ExpandedNode,
                child: Self::Output,
                pose: Transform,
            ) -> Self::Output {
                if ptr::eq(node, self.target) {
                    *self.child = Some(child);
                    Space::new().into()
                } else {
                    self.inner.hosted(node, child, pose)
                }
            }

            fn modal(
                &mut self,
                modal: Modal<'_>,
                content: &mut dyn FnMut(&mut Self) -> Self::Output,
            ) -> Self::Output {
                let mut built = Some(content(self));
                self.inner.modal(modal, &mut |_| {
                    built.take().expect("a modal builds its content once")
                })
            }

            fn popover(
                &mut self,
                popover: Popover<'_>,
                anchor: Self::Output,
                content: &mut dyn FnMut(&mut Self) -> Self::Output,
            ) -> Self::Output {
                let mut built = Some(content(self));
                self.inner.popover(popover, anchor, &mut |_| {
                    built.take().expect("a popover builds its content once")
                })
            }

            delegate::delegate! {
                to self.inner {
                    fn control(
                        &mut self,
                        path: InternId,
                        spec: &ControlSpec,
                        read: Option<&Binding>,
                        owner: InputOwner,
                        size: Option<SizeSpec>,
                        transform: Transform,
                    ) -> Self::Output;
                    fn group(
                        &mut self,
                        group: Group<'_>,
                        children: Vec<GroupMount<Self::Output>>,
                    ) -> Self::Output;
                    fn measured(&mut self, plan: Measured, branches: Vec<Self::Output>) -> Self::Output;
                    fn module(&mut self, module: Module<'_>, content: Option<Self::Output>) -> Self::Output;
                    fn placed(&mut self, placement: PlacedMount<'_>, child: Self::Output) -> Self::Output;
                    fn pressable(
                        &mut self,
                        path: InternId,
                        presses: Presses,
                        owner: InputOwner,
                        child: Self::Output,
                        size: Option<SizeSpec>,
                        transform: Transform,
                    ) -> Self::Output;
                    fn scroll(
                        &mut self,
                        id: InternId,
                        child: Self::Output,
                        size: Option<SizeSpec>,
                    ) -> Self::Output;
                    fn slot(
                        &mut self,
                        children: Vec<GroupMount<Self::Output>>,
                        size: Option<SizeSpec>,
                    ) -> Self::Output;
                    fn split(
                        &mut self,
                        axis: Axis,
                        measure: Option<MeasureAxis>,
                        children: Vec<SplitMount<Self::Output>>,
                    ) -> Self::Output;
                    fn stage(&mut self, children: Vec<StageMount<Self::Output>>, size: Option<SizeSpec>) -> Self::Output;
                    fn window(&mut self, content: Self::Output, resize_edges: bool) -> Self::Output;
                }
            }
        }
    }

    fn redraw_event() -> Event {
        Event::Window(window::Event::RedrawRequested(IcedInstant::now()))
    }

    fn pointer_input(phase: PointerPhase, at: Option<Pt>) -> Input<'static> {
        Input::Pointer(mouse_input(phase, at))
    }

    struct OverlapWindowProgram {
        area: Rc<Cell<Rect>>,
    }

    impl WindowLayerProgram for OverlapWindowProgram {
        type State = ();

        fn layer(
            &self,
            _state: &(),
            bounds: Rect,
            _pointer: Option<Pt>,
        ) -> HostLayer<WindowCommand> {
            HostLayer::new(
                bounds,
                DrawList::default(),
                vec![LayerHit::new(
                    self.area.get(),
                    CursorShape::None,
                    WindowCommand::Drag,
                )],
            )
        }
    }

    impl crate::hosts::layer::WindowLayerView for OverlapWindowProgram {
        fn resources(&self) -> Option<&TextResources> {
            None
        }

        fn size(&self) -> SolveSize<SolveLength> {
            SolveSize::new(SolveLength::Fill, SolveLength::Fill)
        }
    }

    fn dispatch_press(
        element: &mut Element<'_, Published>,
        tree: &mut Tree,
        node: &layout::Node,
        renderer: &Renderer,
        viewport: Size,
        point: Point,
    ) -> (Vec<Published>, bool) {
        let event = Event::Mouse(mouse::Event::ButtonPressed(Button::Left));
        dispatch(element, tree, node, renderer, viewport, &event, point)
    }

    fn dispatch(
        element: &mut Element<'_, Published>,
        tree: &mut Tree,
        node: &layout::Node,
        renderer: &Renderer,
        viewport: Size,
        event: &Event,
        point: Point,
    ) -> (Vec<Published>, bool) {
        let cursor = Cursor::Available(point);
        let bounds = Rectangle::with_size(viewport);
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        let mut base_cursor = cursor;
        {
            let root_layout = Layout::new(node);
            if let Some(overlay) =
                element
                    .as_widget_mut()
                    .overlay(tree, root_layout, renderer, &bounds, Vector::ZERO)
            {
                let mut nested = overlay::Nested::new(overlay);
                let overlay_node = nested.layout(renderer, viewport);
                nested.update(
                    event,
                    Layout::new(&overlay_node),
                    cursor,
                    renderer,
                    &mut clipboard,
                    &mut shell,
                );
                if !shell.is_event_captured()
                    && nested.mouse_interaction(Layout::new(&overlay_node), cursor, renderer)
                        != mouse::Interaction::None
                {
                    base_cursor = Cursor::Unavailable;
                }
            }
        }
        if !shell.is_event_captured() {
            element.as_widget_mut().update(
                tree,
                event,
                Layout::new(node),
                base_cursor,
                renderer,
                &mut clipboard,
                &mut shell,
                &bounds,
            );
        }
        let captured = shell.is_event_captured();
        drop(shell);
        (messages, captured)
    }

    struct Fixtures {
        table_rows: Vec<TableRow<'static>>,
        tree_rows: [TreeRow<'static>; 8],
        wave_buckets: [WaveBucket; 2],
    }

    static FIXTURES: LazyLock<Fixtures> = LazyLock::new(|| Fixtures {
        table_rows: vec![
            TableRow::new(
                vec![
                    TableCell::text("title", "Row"),
                    TableCell::text("artist", "Detail"),
                    TableCell::text("time", "04:12"),
                    TableCell::badges(
                        "deck",
                        &[Badge {
                            label: "A",
                            active: true,
                        }],
                    ),
                    TableCell::text("bpm", "124.0"),
                    TableCell::text("key", "8A"),
                    TableCell::number("energy", 7),
                    TableCell::text("transition", "blend"),
                ],
                false,
            );
            9
        ],
        tree_rows: [TreeRow {
            depth: 1,
            label: "Row",
            icon: IconName::Folder,
            count: None,
            expanded: None,
            page: false,
            selected: false,
            muted: false,
        }; 8],
        wave_buckets: [
            WaveBucket {
                left: [51, 102, 102, 153],
                right: [51, 102, 102, 153],
            },
            WaveBucket {
                left: [77, 128, 128, 179],
                right: [77, 128, 128, 179],
            },
        ],
    });

    struct Registry {
        boolean: EndpointDesc,
        column_scalar: EndpointDesc,
        column_trigger: EndpointDesc,
        deck_trigger: EndpointDesc,
        index: EndpointDesc,
        scalar: EndpointDesc,
        scoped_scalar: EndpointDesc,
        stereo: EndpointDesc,
        table: EndpointDesc,
        text: EndpointDesc,
        tree: EndpointDesc,
        trigger: EndpointDesc,
        waveform: EndpointDesc,
    }

    impl Default for Registry {
        fn default() -> Self {
            Self {
                boolean: EndpointDesc::new(ValueKind::Bool),
                column_scalar: EndpointDesc::new(ValueKind::Scalar).with_scope("column"),
                column_trigger: EndpointDesc::new(ValueKind::Trigger).with_scope("column"),
                deck_trigger: EndpointDesc::new(ValueKind::Trigger).with_scope("deck"),
                index: EndpointDesc::new(ValueKind::Index),
                scalar: EndpointDesc::new(ValueKind::Scalar),
                scoped_scalar: EndpointDesc::new(ValueKind::Scalar).with_scope("deck"),
                stereo: EndpointDesc::new(ValueKind::Stereo),
                text: EndpointDesc::new(ValueKind::Text),
                table: EndpointDesc::new(ValueKind::Table),
                tree: EndpointDesc::new(ValueKind::Tree),
                trigger: EndpointDesc::new(ValueKind::Trigger),
                waveform: EndpointDesc::new(ValueKind::Waveform).with_scope("deck"),
            }
        }
    }

    impl EndpointRegistry for Registry {
        fn endpoint(&self, category: EndpointCategory, id: &EndpointId) -> Option<&EndpointDesc> {
            match (category, id.0.as_str()) {
                (EndpointCategory::Parameter, "gain" | "demo.volume" | "demo.levels.volume")
                | (EndpointCategory::Model, "demo.cells.segmented" | "demo.volume") => {
                    Some(&self.scalar)
                }
                (
                    EndpointCategory::Command,
                    "demo.cells.select"
                    | "library.select_tree_row"
                    | "library.select_scope"
                    | "gallery.table.select_preset",
                ) => Some(&self.index),
                (
                    EndpointCategory::Command,
                    "demo.button.toggle_play"
                    | "demo.button.toggle_cue"
                    | "demo.button.toggle_sync"
                    | "demo.toggle.toggle_on"
                    | "demo.toggle.toggle_off"
                    | "demo.checkbox.toggle_on"
                    | "demo.checkbox.toggle_off"
                    | "demo.chip.toggle_active"
                    | "demo.chip.toggle_inactive"
                    | "gallery.table.reset_columns"
                    | "eq-menu-toggle",
                ) => Some(&self.trigger),
                (EndpointCategory::Command, "gallery.table.toggle_column") => {
                    Some(&self.column_trigger)
                }
                (EndpointCategory::Parameter, "gallery.table.width") => Some(&self.column_scalar),
                (EndpointCategory::Command, "deck.transport.toggle_play") => {
                    Some(&self.deck_trigger)
                }
                (EndpointCategory::Telemetry, "levels")
                | (EndpointCategory::Model, "demo.levels") => Some(&self.stereo),
                (
                    EndpointCategory::Model,
                    "demo.toggle.on" | "demo.toggle.off" | "demo.checkbox.on" | "demo.checkbox.off"
                    | "demo.button.play" | "demo.button.cue" | "demo.button.sync"
                    | "demo.chip.active" | "demo.chip.inactive",
                ) => Some(&self.boolean),
                (
                    EndpointCategory::Model,
                    "gallery.label.meters"
                    | "gallery.label.toggles"
                    | "gallery.label.chips"
                    | "gallery.label.transport"
                    | "gallery.label.regular"
                    | "gallery.label.text"
                    | "gallery.label.faders"
                    | "gallery.label.scalar"
                    | "demo.track.title"
                    | "demo.track.artist",
                ) => Some(&self.text),
                (EndpointCategory::Model, endpoint)
                    if endpoint.starts_with("gallery.tab.")
                        || endpoint.starts_with("gallery.module.") =>
                {
                    Some(&self.boolean)
                }
                (EndpointCategory::Model, "demo.wave") => Some(&self.waveform),
                (
                    EndpointCategory::Model,
                    "gallery.table.preset" | "library.scope" | "deck.view.zoom",
                ) => Some(&self.scalar),
                (EndpointCategory::Model, "library.breadcrumb" | "library.query") => {
                    Some(&self.text)
                }
                (EndpointCategory::Model, "library.visible_tracks") => Some(&self.table),
                (EndpointCategory::Model, "library.tree") => Some(&self.tree),
                (EndpointCategory::Model, endpoint)
                    if endpoint.starts_with("gallery.table.columns.") =>
                {
                    Some(&self.boolean)
                }
                (EndpointCategory::Command, "demo.seek")
                | (EndpointCategory::Telemetry, "deck.playback.position_normalized") => {
                    Some(&self.scoped_scalar)
                }
                _ => None,
            }
        }
    }

    fn ctx<'a>(ui: &'a CompiledUi, reads: &'a dyn Reads) -> Ctx<'a, 'a> {
        Ctx::new(
            ui,
            reads,
            &view::EMPTY,
            builtin::skin_doc(),
            Clock::default(),
        )
    }

    fn compile_resolved(entry: &str, resolver: &MemResolver, label: &str) -> CompiledUi {
        compile(
            entry,
            resolver,
            &Registry::default(),
            builtin::skin_doc(),
            builtin::text_doc(),
            &UiConfig::default(),
            &view::EMPTY,
        )
        .unwrap_or_else(|error| panic!("{label}: {error}"))
    }

    fn layout_tree(
        element: &mut Element<'_, Published>,
        renderer: &Renderer,
        viewport: Size,
    ) -> (Tree, layout::Node) {
        let mut tree = Tree::new(element.as_widget());
        let node =
            element
                .as_widget_mut()
                .layout(&mut tree, renderer, &Limits::new(Size::ZERO, viewport));
        (tree, node)
    }

    fn hosted_element<'a>(
        ui: &'a CompiledUi,
        root: &'a ExpandedNode,
        reads: &'a dyn Reads,
    ) -> Element<'a, Published> {
        let child = hosted_child(&ui.root, root, ctx(ui, reads), builtin::skin());
        host(child, root, ctx(ui, reads), builtin::skin())
    }

    struct FixtureReads {
        query: String,
        gain: f64,
        progress: f64,
    }

    impl Default for FixtureReads {
        fn default() -> Self {
            Self {
                gain: 0.5,
                progress: 0.75,
                query: String::new(),
            }
        }
    }

    impl Reads for FixtureReads {
        fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
            match endpoint {
                "gain" | "demo.volume" => Some(ReadValue::Scalar(self.gain)),
                "levels" | "demo.levels" => Some(ReadValue::Stereo(StereoLevels {
                    l: 0.4,
                    r: 0.6,
                    volume: 0.5,
                })),
                "demo.toggle.on" | "demo.checkbox.on" | "demo.button.play" | "demo.button.sync" => {
                    Some(ReadValue::Bool(true))
                }
                "demo.toggle.off" | "demo.checkbox.off" | "demo.button.cue" => {
                    Some(ReadValue::Bool(false))
                }
                "demo.chip.active" => Some(ReadValue::Bool(true)),
                "demo.chip.inactive" => Some(ReadValue::Bool(false)),
                "demo.cells.segmented" => Some(ReadValue::Scalar(2.0)),
                "gallery.table.preset" | "library.scope" => Some(ReadValue::Scalar(0.0)),
                "library.breadcrumb" => Some(ReadValue::Text("All Tracks")),
                "library.query" => Some(ReadValue::Text(&self.query)),
                "library.visible_tracks" => Some(ReadValue::Table(&FIXTURES.table_rows)),
                "library.tree" => Some(ReadValue::Tree(&FIXTURES.tree_rows)),
                "gallery.label.meters" => Some(ReadValue::Text("VU / STEREO / VERTICAL")),
                "gallery.label.toggles" => Some(ReadValue::Text("TOGGLES / CHECKBOXES")),
                "gallery.label.chips" => Some(ReadValue::Text("CHIP")),
                "gallery.label.transport" => Some(ReadValue::Text("TRANSPORT")),
                "gallery.label.regular" => Some(ReadValue::Text("REGULAR")),
                "gallery.label.text" => Some(ReadValue::Text("TEXT STYLES")),
                "gallery.label.faders" => Some(ReadValue::Text("HORIZONTAL FADERS")),
                "gallery.label.scalar" => Some(ReadValue::Text("SCALAR TELEMETRY")),
                "demo.track.title" => Some(ReadValue::Text("Track")),
                "demo.track.artist" => Some(ReadValue::Text("Artist")),
                endpoint if endpoint.starts_with("gallery.tab.") => {
                    Some(ReadValue::Bool(endpoint == "gallery.tab.atoms"))
                }
                endpoint if endpoint.starts_with("gallery.module.") => {
                    Some(ReadValue::Bool(endpoint == "gallery.module.deck"))
                }
                endpoint if endpoint.starts_with("gallery.table.columns.width.") => None,
                endpoint if endpoint.starts_with("gallery.table.columns.") => {
                    Some(ReadValue::Bool(true))
                }
                "demo.wave@deck=a" => Some(ReadValue::Waveform(WaveformView {
                    bands: WaveBands::Three,
                    buckets: &FIXTURES.wave_buckets,
                    revision: 0,
                    beats: &[],
                    downbeats: &[],
                    unready: &[],
                    bpm: None,
                    r#loop: None,
                    cues: &[],
                })),
                "deck.playback.position_normalized@deck=a" => {
                    Some(ReadValue::Scalar(self.progress))
                }
                "deck.view.zoom" => Some(ReadValue::Scalar(0.25)),
                _ => None,
            }
        }
    }

    fn compiled_fixture() -> CompiledUi {
        let mut resolver = MemResolver::default();
        resolver.insert(
            "layout.klayout.ron",
            include_str!("../../../tests/fixtures/retained_host/layout.klayout.ron"),
        );
        resolver.insert(
            "mixer.kmodule.ron",
            include_str!("../../../tests/fixtures/retained_host/mixer.kmodule.ron"),
        );
        resolver.insert(
            "app-strip.kmodule.ron",
            include_str!("../../../tests/fixtures/retained_host/app-strip.kmodule.ron"),
        );
        compile_resolved(
            "layout.klayout.ron",
            &resolver,
            "retained host fixture must compile",
        )
    }

    fn compiled_tree_surface() -> CompiledUi {
        let mut resolver = MemResolver::default();
        resolver.insert(
            "tree.klayout.ron",
            r#"(schema: "kithara.layout", version: 1, id: "tree-surface-host",
                root: Module(instance: "tree", source: "tree.kmodule.ron"))"#,
        );
        resolver.insert(
            "tree.kmodule.ron",
            r#"(schema: "kithara.module", version: 1, id: "gallery-tree-tab",
                root: Column(
                    id: "surface",
                    write: Parameter(id: "gain"),
                    children: [
                        Tree(id: "browser", read: Model(id: "library.tree")),
                    ],
                ))"#,
        );
        compile_resolved(
            "tree.klayout.ron",
            &resolver,
            "tree surface fixture must compile",
        )
    }

    fn compiled_gallery_library() -> CompiledUi {
        let mut resolver = MemResolver::default();
        resolver.insert(
            "library.klayout.ron",
            r#"(schema: "kithara.layout", version: 1, id: "gallery-library-host",
                root: Module(instance: "library2", source: "library2.kmodule.ron"))"#,
        );
        resolver.insert(
            "library2.kmodule.ron",
            include_str!("../../../../kithara-ui-gallery/assets/modules/tabs/library2.kmodule.ron"),
        );
        compile_resolved(
            "library.klayout.ron",
            &resolver,
            "gallery library fixture must compile",
        )
    }

    fn compiled_page_search() -> CompiledUi {
        let mut resolver = MemResolver::default();
        resolver.insert("search.klayout.ron", r#"(schema: "kithara.layout", version: 1, id: "page-search", root: Module(instance: "page", source: "search.kmodule.ron"))"#);
        resolver.insert("search.kmodule.ron", r#"(schema: "kithara.module", version: 1, id: "gallery-library2-tab", chrome: Plain,
            root: Column(size: (w: Fill, h: Fill), children: [Search(id: "query", read: Model(id: "library.query"), write: Model(id: "library.query"))]))"#);
        compile_resolved(
            "search.klayout.ron",
            &resolver,
            "standalone page Search compiles",
        )
    }

    fn compiled_gallery_primitive(page: &str, source: &str) -> CompiledUi {
        let mut resolver = MemResolver::default();
        resolver.insert(
            "gallery.klayout.ron",
            r#"(schema: "kithara.layout", version: 1, id: "gallery-primitive-host",
                root: Module(instance: "atoms", source: "modules/tabs/atoms.kmodule.ron"))"#,
        );
        let tab = format!(
            r#"(schema: "kithara.module", version: 1, id: "gallery-atoms-tab",
                root: Column(children: [
                    Text(id: "intro", label: "ATOMS"),
                    Include(id: "{page}", source: "../primitives/{page}.kmodule.ron"),
                ]))"#
        );
        resolver.insert("modules/tabs/atoms.kmodule.ron", &tab);
        resolver.insert(&format!("modules/primitives/{page}.kmodule.ron"), source);
        let label = format!("gallery {page} fixture must compile");
        compile_resolved("gallery.klayout.ron", &resolver, &label)
    }

    fn compiled_gallery_meters() -> CompiledUi {
        compiled_gallery_primitive(
            "meters",
            include_str!(
                "../../../../kithara-ui-gallery/assets/modules/primitives/meters.kmodule.ron"
            ),
        )
    }

    fn compiled_gallery_toggles() -> CompiledUi {
        compiled_gallery_primitive(
            "toggles",
            include_str!(
                "../../../../kithara-ui-gallery/assets/modules/primitives/toggles.kmodule.ron"
            ),
        )
    }

    fn compiled_gallery_chips() -> CompiledUi {
        compiled_gallery_primitive(
            "chips",
            include_str!(
                "../../../../kithara-ui-gallery/assets/modules/primitives/chips.kmodule.ron"
            ),
        )
    }

    fn compiled_tab_module(instance: &str, file: &str, source: &str, label: &str) -> CompiledUi {
        let mut resolver = MemResolver::default();
        let layout = format!(
            r#"(schema: "kithara.layout", version: 1, id: "gallery-{instance}-host",
                root: Module(instance: "{instance}", source: "{file}"))"#
        );
        resolver.insert("gallery.klayout.ron", &layout);
        resolver.insert(file, source);
        compile_resolved("gallery.klayout.ron", &resolver, label)
    }

    fn compiled_gallery_buttons() -> CompiledUi {
        compiled_tab_module(
            "buttons",
            "buttons.kmodule.ron",
            include_str!("../../../../kithara-ui-gallery/assets/modules/tabs/buttons.kmodule.ron"),
            "gallery buttons fixture must compile",
        )
    }

    fn compiled_gallery_cells() -> CompiledUi {
        compiled_tab_module(
            "cells",
            "cells.kmodule.ron",
            include_str!("../../../../kithara-ui-gallery/assets/modules/tabs/cells.kmodule.ron"),
            "gallery cells fixture must compile",
        )
    }

    fn compiled_gallery_table() -> CompiledUi {
        compiled_tab_module(
            "table",
            "table.kmodule.ron",
            include_str!("../../../../kithara-ui-gallery/assets/modules/tabs/table.kmodule.ron"),
            "gallery track-list fixture must compile",
        )
    }

    fn compiled_gallery_faders() -> CompiledUi {
        compiled_tab_module(
            "faders",
            "faders.kmodule.ron",
            include_str!("../../../../kithara-ui-gallery/assets/modules/tabs/faders.kmodule.ron"),
            "gallery faders fixture must compile",
        )
    }

    fn tabs_over(state: &str, node: &str, pages: &[&str]) -> String {
        let offered: String = pages
            .iter()
            .map(|page| format!(r#""{page}": {node},"#))
            .collect();
        let initial = pages[0];
        format!(
            r#"(schema: "kithara.layout", version: 1, id: "tabs-host",
                root: Tabs(state: "{state}", initial: "{initial}", pages: {{{offered}}}))"#
        )
    }

    fn compiled_gallery_tabs() -> CompiledUi {
        let mut resolver = MemResolver::default();
        resolver.insert(
            "gallery.klayout.ron",
            &tabs_over(
                "module",
                r#"Module(instance: "modules-tabs", source: "module-tabs.kmodule.ron")"#,
                &["deck", "deck-micro", "global-bar", "layout", "telemetry"],
            ),
        );
        resolver.insert(
            "module-tabs.kmodule.ron",
            include_str!("../../../../kithara-ui-gallery/assets/modules/module-tabs.kmodule.ron"),
        );
        compile_resolved(
            "gallery.klayout.ron",
            &resolver,
            "gallery module tabs fixture must compile",
        )
    }

    fn compiled_gallery_nav() -> CompiledUi {
        const NAV_PAGES: &[&str] = &[
            "atoms",
            "buttons",
            "faders",
            "routing",
            "modules",
            "typography",
            "assets",
            "cells",
            "sizes",
            "tokens",
            "micro",
            "mixer",
            "vis",
            "chrome",
            "titlebars",
            "table",
            "tree",
            "search",
            "library2",
            "stress",
            "menu",
            "context",
            "modal",
            "fill",
            "clock",
            "pivot",
            "shader",
            "objects",
            "motion",
            "sprites",
            "lottie",
            "scene",
            "table-long",
            "custom",
            "skins",
            "settings",
        ];

        let mut resolver = MemResolver::default();
        resolver.insert(
            "gallery.klayout.ron",
            &tabs_over(
                "page",
                r#"Module(instance: "gallery", source: "modules/nav.kmodule.ron")"#,
                NAV_PAGES,
            ),
        );
        resolver.insert(
            "modules/nav.kmodule.ron",
            include_str!("../../../../kithara-ui-gallery/assets/modules/nav.kmodule.ron"),
        );
        resolver.insert(
            "modules/nav/item.kmodule.ron",
            include_str!("../../../../kithara-ui-gallery/assets/modules/nav/item.kmodule.ron"),
        );
        compile_resolved(
            "gallery.klayout.ron",
            &resolver,
            "gallery nav fixture must compile",
        )
    }

    fn compiled_leaf_nav_item() -> CompiledUi {
        let mut resolver = MemResolver::default();
        resolver.insert(
            "layout.klayout.ron",
            r#"(schema: "kithara.layout", version: 1, id: "nav-leaf-host",
                root: Module(instance: "nav", source: "nav-leaf.kmodule.ron"))"#,
        );
        resolver.insert(
            "nav-leaf.kmodule.ron",
            r#"(schema: "kithara.module", version: 1, id: "nav-leaf",
                root: NavItem(
                    id: "item",
                    label: "BUTTONS",
                    icon: "Play",
                    read: Model(id: "demo.toggle.off"),
                ))"#,
        );
        compile_resolved(
            "layout.klayout.ron",
            &resolver,
            "the leaf nav fixture must compile",
        )
    }

    fn compiled_clipped_scroll() -> CompiledUi {
        let mut resolver = MemResolver::default();
        resolver.insert(
            "layout.klayout.ron",
            r#"(schema: "kithara.layout", version: 1, id: "clipped-scroll-host",
                root: Module(instance: "nav", source: "clipped-scroll.kmodule.ron"))"#,
        );
        resolver.insert(
            "clipped-scroll.kmodule.ron",
            r#"(schema: "kithara.module", version: 1, id: "gallery-nav",
                root: Column(children: [
                    Scroll(
                        id: "rows",
                        size: (w: Fill, h: Fixed(30.0)),
                        child: Column(children: [
                            NavItem(id: "first", label: "FIRST", icon: "Play",
                                read: Model(id: "demo.toggle.off")),
                            NavItem(id: "second", label: "SECOND", icon: "Play",
                                read: Model(id: "demo.toggle.off")),
                            NavItem(id: "third", label: "THIRD", icon: "Play",
                                read: Model(id: "demo.toggle.off")),
                            NavItem(id: "fourth", label: "FOURTH", icon: "Play",
                                read: Model(id: "demo.toggle.off")),
                        ]),
                    ),
                ]))"#,
        );
        compile_resolved(
            "layout.klayout.ron",
            &resolver,
            "the clipped scroll fixture must compile",
        )
    }

    fn compiled_clipped_drag() -> CompiledUi {
        let mut resolver = MemResolver::default();
        resolver.insert(
            "layout.klayout.ron",
            r#"(schema: "kithara.layout", version: 1, id: "clipped-drag-host",
                root: Module(instance: "nav", source: "clipped-drag.kmodule.ron"))"#,
        );
        resolver.insert(
            "clipped-drag.kmodule.ron",
            r#"(schema: "kithara.module", version: 1, id: "gallery-knobs",
                root: Column(gap: 0.0, children: [
                    Scroll(
                        id: "rows",
                        size: (w: Fill, h: Fixed(120.0)),
                        child: Column(gap: 0.0, children: [
                            VuVertical(
                                id: "held",
                                size: (w: Fill, h: Fixed(240.0)),
                                read: Telemetry(id: "levels"),
                                write: Parameter(id: "gain"),
                            ),
                        ]),
                    ),
                    Knob(id: "other", read: Parameter(id: "gain"),
                        write: Parameter(id: "gain")),
                ]))"#,
        );
        compile_resolved(
            "layout.klayout.ron",
            &resolver,
            "the clipped drag fixture must compile",
        )
    }

    fn compiled_hero_wave() -> CompiledUi {
        let mut resolver = MemResolver::default();
        resolver.insert(
            "layout.klayout.ron",
            r#"(schema: "kithara.layout", version: 1, id: "hero-host",
                root: Module(instance: "deck-a", source: "hero.kmodule.ron"))"#,
        );
        resolver.insert(
            "hero.kmodule.ron",
            r#"(schema: "kithara.module", version: 1, id: "hero",
                root: Wave(
                    id: "wave",
                    style: Hero,
                    read: Model(id: "demo.wave", with: { "deck": "a" }),
                    write: Command(id: "demo.seek", with: { "deck": "a" }),
                    zoom: Model(id: "deck.view.zoom"),
                ))"#,
        );
        compile_resolved(
            "layout.klayout.ron",
            &resolver,
            "hero wave fixture must compile",
        )
    }

    fn compiled_overview_row() -> CompiledUi {
        let mut resolver = MemResolver::default();
        resolver.insert(
            "layout.klayout.ron",
            r#"(schema: "kithara.layout", version: 1, id: "overview-host",
                root: Module(instance: "overview", source: "app-overview.kmodule.ron"))"#,
        );
        resolver.insert(
            "app-overview.kmodule.ron",
            r#"(schema: "kithara.module", version: 1, id: "app-overview",
                root: Row(children: [
                    Include(
                        id: "a",
                        source: "deck-overview-row.kmodule.ron",
                        with: { "deck": "a" },
                    ),
                ]))"#,
        );
        resolver.insert(
            "deck-overview-row.kmodule.ron",
            r#"(schema: "kithara.module", version: 1, id: "deck-overview-row",
                parameters: ["deck"],
                root: Row(gap: 0.0, size: (w: Fill, h: Fixed(40.0)), children: [
                    Text(id: "letter", label: "A"),
                    Wave(
                        id: "wave",
                        read: Model(id: "demo.wave", with: { "deck": "$deck" }),
                        write: Command(id: "demo.seek", with: { "deck": "$deck" }),
                    ),
                    Text(id: "remain", label: "00:00"),
                ]))"#,
        );
        compile_resolved(
            "layout.klayout.ron",
            &resolver,
            "overview row fixture must compile",
        )
    }

    fn key_event(key: Named, code: Code) -> Event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key),
            modified_key: keyboard::Key::Named(key),
            physical_key: Physical::Code(code),
            location: Location::Standard,
            modifiers: IcedModifiers::empty(),
            text: None,
            repeat: false,
        })
    }

    fn key_release_event(key: Named, code: Code) -> Event {
        Event::Keyboard(keyboard::Event::KeyReleased {
            key: keyboard::Key::Named(key),
            modified_key: keyboard::Key::Named(key),
            physical_key: Physical::Code(code),
            location: Location::Standard,
            modifiers: IcedModifiers::empty(),
        })
    }

    fn character_event(character: &str, code: Code) -> Event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Character(character.into()),
            modified_key: keyboard::Key::Character(character.into()),
            physical_key: Physical::Code(code),
            location: Location::Standard,
            modifiers: IcedModifiers::empty(),
            text: Some(character.into()),
            repeat: false,
        })
    }

    fn host_count(tree: &Tree) -> usize {
        usize::from(tree.tag == Tag::of::<State>())
            + tree.children.iter().map(host_count).sum::<usize>()
    }

    fn claimed_components(node: &ExpandedNode, components: &mut Vec<&'static str>) {
        match node {
            ExpandedNode::Row { children, .. }
            | ExpandedNode::Column { children, .. }
            | ExpandedNode::Slot { children, .. }
            | ExpandedNode::Stage { children, .. } => {
                for child in children {
                    claimed_components(child, components);
                }
            }
            ExpandedNode::Object { child, .. }
            | ExpandedNode::Optional { child, .. }
            | ExpandedNode::Reveal { child, .. }
            | ExpandedNode::Scroll { child, .. }
            | ExpandedNode::Placed { child, .. }
            | ExpandedNode::Pressable { child, .. }
            | ExpandedNode::Modal { content: child, .. } => {
                claimed_components(child, components);
            }
            ExpandedNode::Adaptive { base, steps, .. } => {
                claimed_components(base, components);
                for (_, branch) in steps {
                    claimed_components(branch, components);
                }
            }
            ExpandedNode::Control { spec, .. } => match spec {
                ControlSpec::Button { .. }
                | ControlSpec::NavItem { .. }
                | ControlSpec::TabLarge { .. }
                | ControlSpec::Toggle
                | ControlSpec::Checkbox
                | ControlSpec::Chip { .. } => {
                    components.push("activation");
                }
                ControlSpec::Segmented { .. } => {
                    components.push("segmented");
                }
                ControlSpec::ContextBar { .. } => {
                    components.push("picker");
                }
                ControlSpec::Table { .. } => {
                    components.push("track-list");
                }
                ControlSpec::Fader { .. } => {
                    components.push("fader");
                }
                ControlSpec::Knob { .. }
                | ControlSpec::BipolarKnob { .. }
                | ControlSpec::RouteBar { .. } => {
                    components.push("knob");
                }
                ControlSpec::DualRingKnob { .. } => components.push("route"),
                ControlSpec::VuStereo {
                    style: crate::module::VuStereoStyle::Recorder,
                    ..
                } => {}
                ControlSpec::VuStereo { .. } => {
                    components.push("stereo-meter");
                }
                ControlSpec::VuVertical { .. } => {
                    components.push("vertical-vu");
                }
                ControlSpec::Crossfader { .. } => {
                    components.push("crossfader");
                }
                ControlSpec::Wave { style, .. } => {
                    components.push(if *style == WaveStyle::Hero {
                        "hero-wave"
                    } else {
                        "wave"
                    });
                }
                ControlSpec::Tree { .. } => {
                    components.push("text-input");
                    components.push("scroll");
                }
                _ => {}
            },
            ExpandedNode::Popover { anchor, .. } => claimed_components(anchor, components),
        }
    }

    fn descriptor_path(descriptor: &Descriptor) -> &str {
        match descriptor {
            Descriptor::Activation { path, .. }
            | Descriptor::Crossing { path }
            | Descriptor::Segmented { path, .. }
            | Descriptor::Picker { path, .. }
            | Descriptor::TextInput { path, .. }
            | Descriptor::Scroll { path, .. }
            | Descriptor::ColumnDivider { path, .. }
            | Descriptor::Fader { path, .. }
            | Descriptor::Crossfader { path }
            | Descriptor::Knob { path, .. }
            | Descriptor::Route { path, .. }
            | Descriptor::StereoMeter { path }
            | Descriptor::VerticalVu { path }
            | Descriptor::Wave { path }
            | Descriptor::HeroWave { path, .. } => path,
            Descriptor::Item { target, .. } => target,
        }
    }

    fn chrome_child<'a>(
        content: Element<'a, Published>,
        instance: &str,
        style: ChromeStyle,
        collapsed: bool,
    ) -> Element<'a, Published> {
        ModuleChrome::builder()
            .content(content)
            .header(header_path(instance))
            .assign(Vec::new())
            .style(style)
            .input_owner(InputOwner::Engine)
            .collapsed(collapsed)
            .skin(builtin::skin())
            .build()
            .view()
    }

    #[kithara::test]
    fn module_drop_crossing_observes_boundaries_and_forwards_to_the_child() {
        let instance = "deck-a";
        let spec = ModuleHost {
            instance,
            chrome: ChromeStyle::Plain,
            collapsed: false,
            drop: Some(Border::default()),
            os_hovered: false,
        };
        let content = mouse_area(Space::new().width(Length::Fill).height(Length::Fill))
            .on_move(|_| Published::window(WindowCommand::Minimize))
            .on_exit(Published::window(WindowCommand::Minimize))
            .into();
        let child = chrome_child(content, instance, ChromeStyle::Plain, false);
        let mut element = module_host(child, spec);
        let renderer = headless_renderer();
        let viewport = Size::new(100.0, 40.0);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::module(spec);
        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        assert_eq!(
            targets.iter().map(|target| target.path).collect::<Vec<_>>(),
            ["deck-a/drop"],
            "the whole drop zone is the outer host's only target"
        );
        assert_eq!(targets[0].hit.area(), Rectangle::with_size(viewport).into());

        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let inside = Point::new(50.0, 20.0);
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::CursorMoved { position: inside }),
            Layout::new(&node),
            Cursor::Available(inside),
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(!shell.is_event_captured());
        drop(shell);
        assert_eq!(
            messages,
            [
                Published::Carry {
                    path: "deck-a/drop".to_owned(),
                    step: Carry::Over(true),
                },
                Published::window(WindowCommand::Minimize),
            ],
            "entry publishes once and the observed move still reaches the child"
        );

        let still_inside = Point::new(60.0, 20.0);
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: still_inside,
            }),
            Layout::new(&node),
            Cursor::Available(still_inside),
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(!shell.is_event_captured());
        drop(shell);
        assert_eq!(
            messages,
            [
                Published::Carry {
                    path: "deck-a/drop".to_owned(),
                    step: Carry::Over(true),
                },
                Published::window(WindowCommand::Minimize),
                Published::window(WindowCommand::Minimize),
            ],
            "an inside move produces no second crossing and still reaches the child"
        );

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::CursorLeft),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(!shell.is_event_captured());
        drop(shell);
        assert_eq!(
            messages,
            [
                Published::Carry {
                    path: "deck-a/drop".to_owned(),
                    step: Carry::Over(true),
                },
                Published::window(WindowCommand::Minimize),
                Published::window(WindowCommand::Minimize),
                Published::Carry {
                    path: "deck-a/drop".to_owned(),
                    step: Carry::Over(false),
                },
                Published::window(WindowCommand::Minimize),
            ],
            "exit publishes once and the observed leave still reaches the child"
        );
    }

    #[kithara::test]
    fn full_module_header_activation_publishes_a_press_on_the_header() {
        let instance = "deck-a";
        let spec = ModuleHost {
            instance,
            chrome: ChromeStyle::Full,
            collapsed: false,
            drop: Some(Border::default()),
            os_hovered: false,
        };
        let content = Space::new().width(Length::Fill).height(Length::Fill).into();
        let child = chrome_child(content, instance, ChromeStyle::Full, false);
        let mut element = module_host(child, spec);
        let renderer = headless_renderer();
        let viewport = Size::new(200.0, 120.0);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::module(spec);
        let descriptors = hosted.descriptors();
        assert_eq!(
            descriptors.iter().map(descriptor_path).collect::<Vec<_>>(),
            ["deck-a/drop", "deck-a/header"]
        );
        assert!(matches!(
            descriptors.as_slice(),
            [Descriptor::Crossing { .. }, Descriptor::Activation { .. }]
        ));
        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        assert_eq!(
            targets.iter().map(|target| target.path).collect::<Vec<_>>(),
            ["deck-a/drop", "deck-a/header"]
        );
        let header = targets[1].hit.area();
        let cursor = Cursor::Available(Point::new(
            header.x + header.w / 2.0,
            header.y + header.h / 2.0,
        ));
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(
            !shell.is_event_captured(),
            "the stateless activation does not retain the engine capture slot"
        );
        drop(shell);

        assert_eq!(
            messages,
            [control_event("deck-a/header", ControlAction::Activate)]
        );
    }

    #[kithara::test]
    fn decoded_input_unanswered_by_the_engine_reaches_the_child() {
        let child = mouse_area(Space::new().width(Length::Fill).height(Length::Fill))
            .on_press(Published::window(WindowCommand::Minimize))
            .into();
        let mut element = Element::new(Host {
            child,
            layout: HostedLayout::Control(None),
            outline: Border::default(),
            focus: Border::default(),
            os_hovered: false,
        });
        let renderer = headless_renderer();
        let viewport = Size::new(100.0, 40.0);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);

        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            Cursor::Available(Point::new(50.0, 20.0)),
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        drop(shell);

        assert_eq!(messages, [Published::window(WindowCommand::Minimize)]);
    }

    #[kithara::test]
    fn only_keys_answered_by_focus_are_reported_captured_to_the_host() {
        for key in [Key::Delete, Key::Backspace] {
            let input = Some(Input::KeyPressed {
                key,
                modifiers: Modifiers::default(),
                text: None,
            });
            assert!(
                captures_event(input, true, false, false, false),
                "a focused component's answer must suppress the app shortcut"
            );
            assert!(
                !captures_event(input, false, false, false, true),
                "an unrelated pointer capture must not swallow a key focus declined"
            );
        }
    }

    #[kithara::test]
    fn answered_control_pointer_input_is_reported_captured_to_the_host() {
        assert!(captures_event(
            Some(pointer_input(PointerPhase::Down, None)),
            true,
            false,
            true,
            false,
        ));
        assert!(captures_event(
            Some(pointer_input(
                PointerPhase::Move,
                Some(Pt { x: 1.0, y: 1.0 }),
            )),
            true,
            false,
            true,
            false,
        ));
        assert!(captures_event(
            Some(pointer_input(PointerPhase::Up, None)),
            true,
            false,
            true,
            false,
        ));
    }

    #[kithara::test]
    fn unanswered_wheel_reaches_the_still_iced_tempo_surface_once() {
        let mut flex = measure::Flex::row([])
            .width(Length::Fill)
            .height(Length::Fill);
        flex.wheel = Some(WheelSurface {
            path: "deck-a/tempo".into(),
            entry: None,
        });
        let child = flex.into();
        let mut element = Element::new(Host {
            child,
            layout: HostedLayout::Control(None),
            outline: Border::default(),
            focus: Border::default(),
            os_hovered: false,
        });
        let renderer = headless_renderer();
        let viewport = Size::new(100.0, 40.0);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);

        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 },
            }),
            Layout::new(&node),
            Cursor::Available(Point::new(50.0, 20.0)),
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(
            shell.is_event_captured(),
            "the still-iced tempo surface owns its wheel detent"
        );
        drop(shell);

        assert_eq!(
            messages,
            [Published::Gesture {
                path: "deck-a/tempo".to_owned(),
                action: ControlAction::StepScalar(1.0),
            }],
            "the unanswered detent must reach the child exactly once"
        );
    }

    #[kithara::test]
    fn tree_boundary_passes_downward_wheel_to_the_iced_surface_but_keeps_upward_wheel() {
        let ui = compiled_tree_surface();
        let reads = FixtureReads::default();
        let CompiledNode::Module { module, root, .. } = &ui.root else {
            panic!("tree surface fixture root must be a module");
        };
        assert_eq!(ui.resolve(*module), "gallery-tree-tab");

        let mut element = hosted_element(&ui, root, &reads);
        let renderer = headless_renderer();
        let viewport = Size::new(232.0, 120.0);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::new(root, ctx(&ui, &reads), builtin::skin());
        let descriptors = hosted.descriptors();
        assert!(matches!(
            descriptors.as_slice(),
            [
                Descriptor::Scroll {
                    path,
                    config,
                },
            ] if path == "tree/browser"
                && *config == ScrollConfig::items(
                    ScrollAxis::Vertical,
                    192.0,
                    8,
                    24.0,
                    24.0,
                    6.0,
                )
        ));
        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        let [target] = targets.as_slice() else {
            panic!("a tree without a query must expose only its scroll viewport");
        };
        assert_eq!(target.path, "tree/browser");
        let area = target.hit.area();
        let cursor = Cursor::Available(Point::new(area.x + area.w / 2.0, area.y + area.h / 2.0));
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Pixels {
                    x: 0.0,
                    y: -1_000.0,
                },
            }),
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(shell.is_event_captured());
        drop(shell);
        let bottom = tree
            .state
            .downcast_ref::<State>()
            .engine
            .scroll_offset("tree/browser")
            .expect("the retained tree must own an offset");
        assert!(bottom > 0.0);
        assert!(
            messages.is_empty(),
            "engine-owned scrolling emits no Published"
        );

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 },
            }),
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(shell.is_event_captured());
        drop(shell);
        assert_eq!(
            messages,
            [Published::Gesture {
                path: "tree/surface".to_owned(),
                action: ControlAction::StepScalar(1.0),
            }],
            "a downward wheel at the tree boundary must continue to the iced ancestor"
        );

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 },
            }),
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(shell.is_event_captured());
        drop(shell);
        assert_eq!(
            messages.len(),
            1,
            "the movable tree must keep the upward wheel"
        );
        assert!(
            tree.state
                .downcast_ref::<State>()
                .engine
                .scroll_offset("tree/browser")
                .is_some_and(|offset| offset < bottom)
        );

        let offset = tree
            .state
            .downcast_ref::<State>()
            .engine
            .scroll_offset("tree/browser")
            .expect("the retained offset must survive the upward wheel");
        let expected = ((offset + 1.0) / builtin::skin().tree.row_height)
            .floor()
            .as_();
        let row_cursor = Cursor::Available(Point::new(area.x + 20.0, area.y + 1.0));
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            row_cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        drop(shell);
        assert_eq!(
            messages.last(),
            Some(&Published::Gesture {
                path: "tree/browser".to_owned(),
                action: ControlAction::SelectIndex(expected),
            }),
            "row activation must keep the existing SelectIndex emission"
        );
    }

    #[kithara::test]
    fn dragging_the_tree_thumb_moves_the_engine_offset_and_keeps_the_event() {
        let ui = compiled_tree_surface();
        let reads = FixtureReads::default();
        let CompiledNode::Module { root, .. } = &ui.root else {
            panic!("tree surface fixture root must be a module");
        };
        let mut element = hosted_element(&ui, root, &reads);
        let renderer = headless_renderer();
        let viewport = Size::new(232.0, 120.0);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::new(root, ctx(&ui, &reads), builtin::skin());
        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        let area = targets[0].hit.area();
        let lane_x = area.x + area.w - 2.0;
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut send = |tree: &mut Tree, event: Event, y: f32| {
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                tree,
                &event,
                Layout::new(&node),
                Cursor::Available(Point::new(lane_x, y)),
                &renderer,
                &mut clipboard,
                &mut shell,
                &Rectangle::with_size(viewport),
            );
            shell.is_event_captured()
        };
        let offset = |tree: &Tree| {
            tree.state
                .downcast_ref::<State>()
                .engine
                .scroll_offset("tree/browser")
                .expect("the retained tree must own an offset")
        };

        assert!(send(
            &mut tree,
            Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            area.y + 1.0
        ));
        assert!(
            tree.state.downcast_ref::<State>().engine.captures_pointer(),
            "a pressed thumb must hold the pointer"
        );
        assert!(send(
            &mut tree,
            Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(lane_x, area.y + 31.0),
            }),
            area.y + 31.0
        ));
        assert!(offset(&tree) > 0.0);
        assert!(send(
            &mut tree,
            Event::Mouse(mouse::Event::ButtonReleased(Button::Left)),
            area.y + 31.0
        ));
        assert!(!tree.state.downcast_ref::<State>().engine.captures_pointer());
    }

    #[kithara::test]
    fn compiled_tree_surface_installs_the_retained_host() {
        let ui = compiled_tree_surface();
        let reads = FixtureReads::default();
        let element = render_compiled(&ui.root, ctx(&ui, &reads), builtin::skin());
        let tree = Tree::new(element.as_widget());

        fn retained_hosts(tree: &Tree) -> usize {
            usize::from(tree.tag == Tag::of::<State>())
                + tree.children.iter().map(retained_hosts).sum::<usize>()
        }

        fn retained_state(tree: &Tree) -> Option<&State> {
            if tree.tag == Tag::of::<State>() {
                return Some(tree.state.downcast_ref::<State>());
            }
            tree.children.iter().find_map(retained_state)
        }

        assert_eq!(retained_hosts(&tree), 1);
        assert!(
            retained_state(&tree)
                .and_then(|state| state.engine.scroll_offset("tree/browser"))
                .is_some()
        );
    }

    #[kithara::test]
    fn engine_cursor_wins_and_none_falls_back_to_the_child() {
        let renderer = headless_renderer();
        let viewport = Size::new(100.0, 40.0);
        let cursor = Cursor::Available(Point::new(50.0, 20.0));
        let bounds = Rectangle::with_size(viewport);

        for (layout, expected) in [
            (
                HostedLayout::Control(Some(HostedControl::mounted(
                    crate::hosts::hosted::HostedControlPlan::Activation {
                        path: "hosted/button".to_owned(),
                        art: None,
                        policy: None,
                        presses: Presses::default(),
                    },
                ))),
                mouse::Interaction::Pointer,
            ),
            (
                HostedLayout::Control(None),
                mouse::Interaction::ResizingHorizontally,
            ),
        ] {
            let child = container(
                mouse_area(Space::new().width(Length::Fill).height(Length::Fill))
                    .interaction(mouse::Interaction::ResizingHorizontally),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
            let mut element = Element::new(Host {
                child,
                layout,
                outline: Border::default(),
                focus: Border::default(),
                os_hovered: false,
            });
            let (tree, node) = layout_tree(&mut element, &renderer, viewport);

            assert_eq!(
                element.as_widget().mouse_interaction(
                    &tree,
                    Layout::new(&node),
                    cursor,
                    &bounds,
                    &renderer,
                ),
                expected,
            );
        }
    }

    #[kithara::test]
    fn the_meter_publishes_the_seek_target_under_its_own_path() {
        let path = "mixer/deck-a/volume";
        let bounds = Rectangle::new(Point::new(0.0, 10.0), Size::new(12.0, 40.0));
        let cursor = Cursor::Available(Point::new(6.0, 30.0));
        let press = Event::Mouse(mouse::Event::ButtonPressed(Button::Left));
        let mut engine = Engine::default();
        engine.reconcile([Descriptor::vertical_vu(path.to_owned())]);

        let input = iced_interact::input(&press).expect("a left press must become portable input");
        let target = Target::new(path, iced_interact::hit(bounds, cursor));
        let emission = engine
            .handle(input, &[target], Instant::now())
            .expect("a press on the meter must publish");
        let action = engine_event(&emission.path, emission.child, emission.outcome)
            .expect("the published value must cross the iced boundary");

        assert_eq!(
            action.into_inner().0,
            Some(Published::Gesture {
                path: path.to_owned(),
                action: ControlAction::SetScalar(0.5),
            })
        );
    }

    fn stepped_faders(path: &str) -> Skin {
        let origin = crate::ids::SourceUri("stepped.kskin.ron".to_owned());
        let text = format!(
            r##"(
                schema: "kithara.skin",
                version: 1,
                id: "kithara-stepped",
                overrides: {{
                    "{path}": (fader: (step: 0.25)),
                }},
            )"##
        );
        let document = crate::skin::parse_skin_over(builtin::skin_doc(), &text, &origin)
            .expect("the stepped patch parses");
        Skin::resolve(document, builtin::text_doc(), &origin, &builtin::resolver())
            .expect("the stepped document resolves")
    }

    fn hosted_fader_step(path: &str) -> Option<f64> {
        let ui = compiled_gallery_faders();
        let reads = FixtureReads::default();
        let CompiledNode::Module { root, .. } = &ui.root else {
            panic!("gallery faders fixture root must be a module");
        };
        let skin = stepped_faders(path);
        let hosted = HostedLayout::new(root, ctx(&ui, &reads), &skin);
        let descriptors = hosted.descriptors();
        let [Descriptor::Fader { drag_step, .. }, ..] = descriptors.as_slice() else {
            panic!("the faders page hosts a fader first");
        };
        *drag_step
    }

    #[kithara::test]
    fn a_fader_the_skin_dresses_by_path_drags_by_the_step_it_was_dressed_with() {
        assert_eq!(hosted_fader_step("faders/default"), Some(0.25));
    }

    #[kithara::test]
    fn a_fader_the_skin_dressed_another_control_with_keeps_its_own_step() {
        assert_eq!(
            hosted_fader_step("faders/volume"),
            Some(builtin::skin().fader.step)
        );
    }

    #[kithara::test]
    fn gallery_faders_host_their_exact_input_surfaces() {
        let ui = compiled_gallery_faders();
        let reads = FixtureReads::default();
        let CompiledNode::Module { module, root, .. } = &ui.root else {
            panic!("gallery faders fixture root must be a module");
        };

        assert_eq!(ui.resolve(*module), "gallery-faders-tab");
        let mut components = Vec::new();
        claimed_components(root, &mut components);
        assert_eq!(components, ["fader", "fader", "vertical-vu"]);

        let full = render_compiled(&ui.root, ctx(&ui, &reads), builtin::skin());
        let full_tree = Tree::new(full.as_widget());
        assert_eq!(host_count(&full_tree), 1, "the faders page owns one engine");

        let renderer = headless_renderer();
        let viewport = Size::new(320.0, 500.0);
        let mut element = hosted_element(&ui, root, &reads);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::new(root, ctx(&ui, &reads), builtin::skin());
        let descriptors = hosted.descriptors();
        assert_eq!(
            descriptors.iter().map(descriptor_path).collect::<Vec<_>>(),
            ["faders/default", "faders/volume", "faders/vertical"]
        );
        let [
            Descriptor::Fader {
                drag_step: default_step,
                ..
            },
            Descriptor::Fader {
                drag_step: volume_step,
                ..
            },
            Descriptor::VerticalVu { .. },
        ] = descriptors.as_slice()
        else {
            panic!("the hosted fader descriptors must keep one shared kind");
        };
        assert_eq!(*default_step, Some(builtin::skin().fader.step));
        assert_eq!(*volume_step, None);

        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        assert_eq!(
            targets.iter().map(|target| target.path).collect::<Vec<_>>(),
            ["faders/default", "faders/volume", "faders/vertical"]
        );
        let area = |path: &str| {
            targets
                .iter()
                .find(|target| target.path == path)
                .unwrap_or_else(|| panic!("the hosted `{path}` target must exist"))
                .hit
                .area()
        };
        let default = area("faders/default");
        let volume = area("faders/volume");
        let vertical = area("faders/vertical");
        assert_eq!(default.h, 16.0);
        assert_eq!(volume.h, 14.0);
        assert_eq!((vertical.w, vertical.h), (18.0, 120.0));

        let speaker = Cursor::Available(Point::new(
            volume.x - builtin::skin().fader.content_gap - builtin::skin().fader.icon_width / 2.0,
            volume.y + volume.h / 2.0,
        ));
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            speaker,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(!shell.is_event_captured());
        drop(shell);
        assert!(
            messages.is_empty(),
            "the Volume speaker is outside the fader input surface"
        );

        let cursor = Cursor::Available(Point::new(
            default.x + default.w / 2.0,
            default.y + default.h / 2.0,
        ));
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(shell.is_event_captured());
        drop(shell);

        assert_eq!(
            messages,
            [Published::Gesture {
                path: "faders/default".to_owned(),
                action: ControlAction::SetScalar(0.5),
            }]
        );
    }

    #[kithara::test(timeout(Long))]
    fn gallery_meters_is_explicitly_hosted_and_routes_the_stereo_gesture() {
        let ui = compiled_gallery_meters();
        let reads = FixtureReads::default();
        let CompiledNode::Module { instance, root, .. } = &ui.root else {
            panic!("gallery fixture root must be a module");
        };
        let ExpandedNode::Column { children, .. } = root.as_ref() else {
            panic!("gallery atoms root must be a column");
        };
        let meters = &children[1];

        assert!(ui.includes_module(*instance, &Address::Root.child(1), "gallery-meters"));
        let mut components = Vec::new();
        claimed_components(meters, &mut components);
        assert_eq!(
            components,
            ["stereo-meter", "stereo-meter", "vertical-vu", "vertical-vu"]
        );

        let full = render_compiled(&ui.root, ctx(&ui, &reads), builtin::skin());
        let full_tree = Tree::new(full.as_widget());
        assert_eq!(
            host_count(&full_tree),
            1,
            "only the meter include owns an engine"
        );

        let renderer = headless_renderer();
        let viewport = Size::new(400.0, 180.0);
        let child = hosted_child(&ui.root, meters, ctx(&ui, &reads), builtin::skin());
        let mut element = host(child, meters, ctx(&ui, &reads), builtin::skin());
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::new(meters, ctx(&ui, &reads), builtin::skin());
        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        assert_eq!(
            targets.iter().map(|target| target.path).collect::<Vec<_>>(),
            [
                "atoms/meters/stereo",
                "atoms/meters/recorder",
                "atoms/meters/vertical-120",
                "atoms/meters/vertical-64",
            ]
        );
        let stereo = targets
            .iter()
            .find(|target| target.path == "atoms/meters/stereo")
            .expect("the hosted stereo meter target must exist");
        let area = stereo.hit.area();
        assert_eq!((area.w, area.h), (129.0, 9.0));
        let expected_path = stereo.path.to_owned();
        let cursor = Cursor::Available(Point::new(area.x + area.w * 0.25, area.y + area.h / 2.0));
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(shell.is_event_captured());
        drop(shell);

        assert_eq!(messages.len(), 1);
        let Published::Gesture { path, action } = &messages[0] else {
            panic!("the hosted stereo meter must publish a control event");
        };
        assert_eq!(path, &expected_path);
        assert_eq!(action, &ControlAction::SetScalar(0.25));
    }

    #[kithara::test]
    fn gallery_toggles_route_activation_without_retaining_capture() {
        let ui = compiled_gallery_toggles();
        let reads = FixtureReads::default();
        let CompiledNode::Module { instance, root, .. } = &ui.root else {
            panic!("gallery fixture root must be a module");
        };
        let ExpandedNode::Column { children, .. } = root.as_ref() else {
            panic!("gallery atoms root must be a column");
        };
        let toggles = &children[1];

        assert!(ui.includes_module(*instance, &Address::Root.child(1), "gallery-toggles"));
        let mut components = Vec::new();
        claimed_components(toggles, &mut components);
        assert_eq!(components, ["activation"; 4]);

        let full = render_compiled(&ui.root, ctx(&ui, &reads), builtin::skin());
        let full_tree = Tree::new(full.as_widget());
        assert_eq!(
            host_count(&full_tree),
            1,
            "only the toggles include owns an engine"
        );

        let renderer = headless_renderer();
        let viewport = Size::new(200.0, 100.0);
        let child = hosted_child(&ui.root, toggles, ctx(&ui, &reads), builtin::skin());
        let mut element = host(child, toggles, ctx(&ui, &reads), builtin::skin());
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::new(toggles, ctx(&ui, &reads), builtin::skin());
        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();

        for expected_path in ["atoms/toggles/toggle-on", "atoms/toggles/checkbox-on"] {
            let target = targets
                .iter()
                .find(|target| target.path == expected_path)
                .unwrap_or_else(|| panic!("the hosted `{expected_path}` target must exist"));
            let area = target.hit.area();
            let cursor =
                Cursor::Available(Point::new(area.x + area.w / 2.0, area.y + area.h / 2.0));
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
                Layout::new(&node),
                cursor,
                &renderer,
                &mut clipboard,
                &mut shell,
                &Rectangle::with_size(viewport),
            );
            assert!(
                !shell.is_event_captured(),
                "activation publishes without retaining the engine capture slot"
            );
        }

        assert_eq!(
            messages,
            [
                Published::Gesture {
                    path: "atoms/toggles/toggle-on".to_owned(),
                    action: ControlAction::Activate,
                },
                Published::Gesture {
                    path: "atoms/toggles/checkbox-on".to_owned(),
                    action: ControlAction::Activate,
                },
            ]
        );
    }

    #[kithara::test]
    fn gallery_chips_host_their_exact_activation_inventory() {
        let ui = compiled_gallery_chips();
        let reads = FixtureReads::default();
        let CompiledNode::Module { instance, root, .. } = &ui.root else {
            panic!("gallery fixture root must be a module");
        };
        let ExpandedNode::Column { children, .. } = root.as_ref() else {
            panic!("gallery atoms root must be a column");
        };
        let chips = &children[1];

        assert!(ui.includes_module(*instance, &Address::Root.child(1), "gallery-chips"));
        let mut components = Vec::new();
        claimed_components(chips, &mut components);
        assert_eq!(components, ["activation"; 2]);

        let full = render_compiled(&ui.root, ctx(&ui, &reads), builtin::skin());
        let full_tree = Tree::new(full.as_widget());
        assert_eq!(
            host_count(&full_tree),
            1,
            "only the chips include owns an engine"
        );

        let renderer = headless_renderer();
        let viewport = Size::new(100.0, 80.0);
        let child = hosted_child(&ui.root, chips, ctx(&ui, &reads), builtin::skin());
        let mut element = host(child, chips, ctx(&ui, &reads), builtin::skin());
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::new(chips, ctx(&ui, &reads), builtin::skin());
        let descriptors = hosted.descriptors();
        assert_eq!(
            descriptors.iter().map(descriptor_path).collect::<Vec<_>>(),
            ["atoms/chips/active", "atoms/chips/inactive"]
        );
        assert!(
            descriptors
                .iter()
                .all(|descriptor| matches!(descriptor, Descriptor::Activation { .. }))
        );

        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        assert_eq!(
            targets.iter().map(|target| target.path).collect::<Vec<_>>(),
            ["atoms/chips/active", "atoms/chips/inactive"]
        );
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        for expected_path in ["atoms/chips/active", "atoms/chips/inactive"] {
            let target = targets
                .iter()
                .find(|target| target.path == expected_path)
                .unwrap_or_else(|| panic!("the hosted `{expected_path}` target must exist"));
            let area = target.hit.area();
            let cursor =
                Cursor::Available(Point::new(area.x + area.w / 2.0, area.y + area.h / 2.0));
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
                Layout::new(&node),
                cursor,
                &renderer,
                &mut clipboard,
                &mut shell,
                &Rectangle::with_size(viewport),
            );
            assert!(
                !shell.is_event_captured(),
                "activation publishes without retaining the engine capture slot"
            );
        }

        assert_eq!(
            messages,
            [
                Published::Gesture {
                    path: "atoms/chips/active".to_owned(),
                    action: ControlAction::Activate,
                },
                Published::Gesture {
                    path: "atoms/chips/inactive".to_owned(),
                    action: ControlAction::Activate,
                },
            ]
        );
    }

    #[kithara::test]
    fn gallery_buttons_share_the_host_activation_component() {
        let ui = compiled_gallery_buttons();
        let reads = FixtureReads::default();
        let CompiledNode::Module { module, root, .. } = &ui.root else {
            panic!("gallery buttons fixture root must be a module");
        };

        assert_eq!(ui.resolve(*module), "gallery-buttons-tab");
        let mut components = Vec::new();
        claimed_components(root, &mut components);
        assert_eq!(components, ["activation"; 6]);

        let full = render_compiled(&ui.root, ctx(&ui, &reads), builtin::skin());
        let full_tree = Tree::new(full.as_widget());
        assert_eq!(
            host_count(&full_tree),
            1,
            "the buttons page owns one engine"
        );

        let renderer = headless_renderer();
        let viewport = Size::new(320.0, 160.0);
        let mut element = hosted_element(&ui, root, &reads);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::new(root, ctx(&ui, &reads), builtin::skin());
        let descriptors = hosted.descriptors();
        assert_eq!(
            descriptors.iter().map(descriptor_path).collect::<Vec<_>>(),
            [
                "buttons/play",
                "buttons/cue",
                "buttons/sync",
                "buttons/default",
                "buttons/primary",
                "buttons/micro",
            ]
        );
        assert!(
            descriptors
                .iter()
                .all(|descriptor| matches!(descriptor, Descriptor::Activation { .. }))
        );

        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let center = |path: &str| {
            let target = targets
                .iter()
                .find(|target| target.path == path)
                .unwrap_or_else(|| panic!("the hosted `{path}` target must exist"));
            let area = target.hit.area();
            Point::new(area.x + area.w / 2.0, area.y + area.h / 2.0)
        };
        let cue = center("buttons/cue");
        let state = tree.state.downcast_mut::<State>();
        state.last_hovered_control = Some("buttons/play".to_owned());
        state.last_mouse_interaction = Some(mouse::Interaction::Pointer);
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::CursorMoved { position: cue }),
            Layout::new(&node),
            Cursor::Available(cue),
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert_eq!(
            shell.redraw_request(),
            RedrawRequest::NextFrame,
            "moving between adjacent activation controls must repaint both hover states"
        );
        drop(shell);

        for expected_path in ["buttons/play", "buttons/default"] {
            let target = targets
                .iter()
                .find(|target| target.path == expected_path)
                .unwrap_or_else(|| panic!("the hosted `{expected_path}` target must exist"));
            let area = target.hit.area();
            let cursor =
                Cursor::Available(Point::new(area.x + area.w / 2.0, area.y + area.h / 2.0));
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
                Layout::new(&node),
                cursor,
                &renderer,
                &mut clipboard,
                &mut shell,
                &Rectangle::with_size(viewport),
            );
            assert!(
                !shell.is_event_captured(),
                "the hosted `{expected_path}` press in {area:?} publishes without retaining the \
                 engine capture slot"
            );
        }

        assert_eq!(
            messages,
            [
                Published::Gesture {
                    path: "buttons/play".to_owned(),
                    action: ControlAction::Activate,
                },
                Published::Gesture {
                    path: "buttons/default".to_owned(),
                    action: ControlAction::Activate,
                },
            ],
            "a button with no read endpoint must still have the same activation contract"
        );
    }

    #[kithara::test]
    fn gallery_cells_hosts_its_exact_engine_control_inventory() {
        let ui = compiled_gallery_cells();
        let reads = FixtureReads::default();
        let CompiledNode::Module { module, root, .. } = &ui.root else {
            panic!("gallery cells fixture root must be a module");
        };

        assert_eq!(ui.resolve(*module), "gallery-cells-tab");
        let mut components = Vec::new();
        claimed_components(root, &mut components);
        assert_eq!(
            components,
            [
                "activation",
                "activation",
                "activation",
                "activation",
                "activation",
                "activation",
                "segmented",
                "activation",
                "activation",
                "activation",
                "activation",
            ]
        );

        let full = render_compiled(&ui.root, ctx(&ui, &reads), builtin::skin());
        let full_tree = Tree::new(full.as_widget());
        assert_eq!(host_count(&full_tree), 1, "the cells page owns one engine");

        let renderer = headless_renderer();
        let viewport = Size::new(1_000.0, 400.0);
        let mut element = hosted_element(&ui, root, &reads);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::new(root, ctx(&ui, &reads), builtin::skin());
        let descriptors = hosted.descriptors();
        assert_eq!(
            descriptors.iter().map(descriptor_path).collect::<Vec<_>>(),
            [
                "cells/cue",
                "cells/play",
                "cells/deck-b",
                "cells/deck-a",
                "cells/fx-1",
                "cells/fx-2",
                "cells/beat",
                "cells/toggle-off",
                "cells/toggle-on",
                "cells/checkbox-off",
                "cells/checkbox-on",
            ]
        );
        assert!(matches!(
            descriptors.as_slice(),
            [
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
                Descriptor::Segmented { item_count: 4, .. },
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
            ]
        ));

        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        let target = targets
            .iter()
            .find(|target| target.path == "cells/beat")
            .expect("the hosted segmented target must exist");
        let area = target.hit.area();
        assert_eq!((area.w, area.h), (220.0, 26.0));
        let cursor = Cursor::Available(Point::new(area.x + area.w * 0.625, area.y + area.h / 2.0));
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(!shell.is_event_captured());
        drop(shell);

        assert_eq!(
            messages,
            [Published::Gesture {
                path: "cells/beat".to_owned(),
                action: ControlAction::SelectIndex(2),
            }]
        );
    }

    #[kithara::test]
    fn library_followup_gallery_table_retains_its_descriptor_inventory() {
        let ui = compiled_gallery_table();
        let reads = FixtureReads::default();
        let CompiledNode::Module { module, root, .. } = &ui.root else {
            panic!("gallery track-list fixture root must be a module");
        };

        assert_eq!(ui.resolve(*module), "gallery-table-tab");
        let mut components = Vec::new();
        claimed_components(root, &mut components);
        assert_eq!(
            components,
            [
                "segmented",
                "track-list",
                "activation",
                "activation",
                "activation",
                "activation",
                "activation",
                "activation",
                "activation",
                "activation",
                "activation",
                "activation",
            ]
        );

        let full = render_compiled(&ui.root, ctx(&ui, &reads), builtin::skin());
        let full_tree = Tree::new(full.as_widget());
        assert_eq!(
            host_count(&full_tree),
            1,
            "the track-list page owns one engine"
        );

        let renderer = headless_renderer();
        let narrow = Size::new(1_000.0, 640.0);
        let mut element = hosted_element(&ui, root, &reads);
        let mut tree = Tree::new(element.as_widget());
        let node =
            element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &Limits::new(Size::ZERO, narrow));
        let hosted = HostedLayout::new(root, ctx(&ui, &reads), builtin::skin());
        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        assert_eq!(
            targets
                .iter()
                .filter(|target| target.path.starts_with("table/table"))
                .map(|target| target.path)
                .collect::<Vec<_>>(),
            [
                "table/table/scroll-x",
                "table/table",
                "table/table/rows",
                "table/table/width/index",
                "table/table/width/deck",
                "table/table/width/title",
                "table/table/width/artist",
                "table/table/width/bpm",
                "table/table/width/key",
                "table/table/width/time",
            ]
        );
        let descriptors = hosted.descriptors();
        assert_eq!(
            descriptors.iter().map(descriptor_path).collect::<Vec<_>>(),
            [
                "table/column-preset",
                "table/table/scroll-x",
                "table/table",
                "table/table/rows",
                "table/table/width/index",
                "table/table/width/deck",
                "table/table/width/title",
                "table/table/width/artist",
                "table/table/width/bpm",
                "table/table/width/key",
                "table/table/width/time",
                "table/table/width/energy",
                "table/table/width/transition",
                "table/column-index",
                "table/column-deck",
                "table/column-title",
                "table/column-artist",
                "table/column-bpm",
                "table/column-key",
                "table/column-time",
                "table/column-energy",
                "table/column-transition",
                "table/reset-columns",
            ]
        );
        assert!(matches!(
            descriptors.as_slice(),
            [
                Descriptor::Segmented { item_count: 3, .. },
                Descriptor::Scroll { config: horizontal, .. },
                Descriptor::Scroll { config: vertical, .. },
                Descriptor::Item { .. },
                Descriptor::ColumnDivider { .. },
                Descriptor::ColumnDivider { .. },
                Descriptor::ColumnDivider { .. },
                Descriptor::ColumnDivider { .. },
                Descriptor::ColumnDivider { .. },
                Descriptor::ColumnDivider { .. },
                Descriptor::ColumnDivider { .. },
                Descriptor::ColumnDivider { .. },
                Descriptor::ColumnDivider { .. },
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
                Descriptor::Activation { .. },
            ] if horizontal.axis() == ScrollAxis::Horizontal
                && vertical.axis() == ScrollAxis::Vertical
        ));
        let divider_targets: Vec<_> = targets
            .iter()
            .filter(|target| target.path.contains("/width/"))
            .collect();
        assert_eq!(divider_targets.len(), 7);
        assert!(
            divider_targets
                .iter()
                .all(|target| { target.hit.area().w == builtin::skin().table.divider_hit_width })
        );
        let viewport = targets
            .iter()
            .find(|target| target.path == "table/table/scroll-x")
            .map_or_else(
                || panic!("the narrow table must expose its horizontal viewport"),
                |target| target.hit.area(),
            );
        assert!(divider_targets.iter().all(|target| {
            let hit = target.hit.area();
            hit.x >= viewport.x && hit.x + hit.w <= viewport.x + viewport.w
        }));

        let wide = Size::new(1_200.0, 640.0);
        let mut child = hosted_child(&ui.root, root, ctx(&ui, &reads), builtin::skin());
        let mut child_tree = Tree::new(child.as_widget());
        let wide_node = child.as_widget_mut().layout(
            &mut child_tree,
            &renderer,
            &Limits::new(Size::ZERO, wide),
        );
        let wide_targets =
            hosted.targets_with_engine(Layout::new(&wide_node), Cursor::Unavailable, None);
        assert_eq!(
            wide_targets
                .iter()
                .filter(|target| target.path.starts_with("table/table"))
                .map(|target| target.path)
                .collect::<Vec<_>>(),
            [
                "table/table",
                "table/table/rows",
                "table/table/width/index",
                "table/table/width/deck",
                "table/table/width/artist",
                "table/table/width/bpm",
                "table/table/width/key",
                "table/table/width/time",
                "table/table/width/energy",
                "table/table/width/transition",
            ]
        );
        assert!(
            wide_targets
                .iter()
                .all(|target| target.path != "table/table/scroll-x")
        );
        assert!(
            hosted
                .descriptors()
                .iter()
                .any(|descriptor| descriptor_path(descriptor) == "table/table/scroll-x")
        );
    }

    #[kithara::test]
    fn gallery_library_hosts_the_picker_and_its_exact_descriptor_inventory() {
        let ui = compiled_gallery_library();
        let reads = FixtureReads::default();
        let CompiledNode::Module { module, root, .. } = &ui.root else {
            panic!("gallery library fixture root must be a module");
        };

        assert_eq!(ui.resolve(*module), "gallery-library2-tab");
        let mut components = Vec::new();
        claimed_components(root, &mut components);
        assert_eq!(components, ["text-input", "scroll", "picker", "track-list"]);

        let full = render_compiled(&ui.root, ctx(&ui, &reads), builtin::skin());
        let full_tree = Tree::new(full.as_widget());
        assert_eq!(
            host_count(&full_tree),
            1,
            "the library page owns one engine"
        );

        let renderer = headless_renderer();
        let viewport = Size::new(900.0, 600.0);
        let mut element = hosted_element(&ui, root, &reads);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::new(root, ctx(&ui, &reads), builtin::skin());
        let descriptors = hosted.descriptors();
        assert_eq!(
            descriptors.iter().map(descriptor_path).collect::<Vec<_>>(),
            [
                "library2/browser/search",
                "library2/browser",
                "library2/context",
                "library2/table/scroll-x",
                "library2/table",
                "library2/table/rows",
            ]
        );
        assert!(matches!(
            &descriptors[2],
            Descriptor::Picker {
                path,
                item_count: 2,
                selected: Some(0),
            } if path == "library2/context"
        ));

        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        assert_eq!(
            targets.iter().map(|target| target.path).collect::<Vec<_>>(),
            [
                "library2/browser/search",
                "library2/browser",
                "library2/context",
                "library2/table",
                "library2/table/rows",
            ]
        );
        let picker = targets
            .iter()
            .find(|target| target.path == "library2/context")
            .expect("the ContextBar picker target must exist");
        assert_eq!(picker.hit.area().h, builtin::skin().tree.scope_item_height);
        assert_eq!(
            hosted.descriptors().len(),
            6,
            "the table retains both scroll descriptors"
        );

        let area = picker.hit.area();
        let picker_cursor =
            Cursor::Available(Point::new(area.x + area.w / 2.0, area.y + area.h / 2.0));
        let viewport_bounds = Rectangle::with_size(viewport);
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let search = targets[0].hit.area();
        let browser = targets[1].hit.area();
        let search_cursor = Cursor::Available(Point::new(
            search.x + search.w / 2.0,
            search.y + search.h / 2.0,
        ));
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            search_cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        drop(shell);
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonReleased(Button::Left)),
            Layout::new(&node),
            search_cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        drop(shell);
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &character_event("x", Code::KeyX),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        drop(shell);
        assert_eq!(
            messages,
            [control_event(
                "library2/browser/search",
                ControlAction::Text("x".to_owned())
            )]
        );
        messages.clear();

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            picker_cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        assert!(
            shell.is_event_captured(),
            "the engine picker press must not click through its iced host"
        );
        drop(shell);
        assert_eq!(
            tree.state
                .downcast_ref::<State>()
                .engine
                .picker_snapshot("library2/context"),
            Some(PickerSnapshot {
                open: true,
                highlighted: Some(0),
            })
        );
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &character_event("y", Code::KeyY),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        drop(shell);
        assert!(
            messages.is_empty(),
            "picker focus must keep ignored text away from the search document"
        );
        assert!(
            element
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport_bounds,
                    Vector::ZERO,
                )
                .is_some(),
            "the open picker must escape through the host's iced overlay route"
        );

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &key_event(Named::ArrowDown, Code::ArrowDown),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        assert!(shell.is_event_captured());
        drop(shell);
        assert_eq!(
            tree.state
                .downcast_ref::<State>()
                .engine
                .picker_snapshot("library2/context")
                .and_then(|snapshot| snapshot.highlighted),
            Some(1)
        );

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &key_event(Named::Enter, Code::Enter),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        assert!(shell.is_event_captured());
        drop(shell);
        assert_eq!(
            messages,
            [Published::Gesture {
                path: "library2/context".to_owned(),
                action: ControlAction::SelectIndex(1),
            }]
        );
        assert_eq!(
            tree.state
                .downcast_ref::<State>()
                .engine
                .picker_snapshot("library2/context")
                .map(|snapshot| snapshot.open),
            Some(false)
        );

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &key_release_event(Named::Enter, Code::Enter),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        assert!(shell.is_event_captured());
        drop(shell);

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &key_event(Named::Enter, Code::Enter),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        assert!(shell.is_event_captured());
        drop(shell);
        assert_eq!(
            tree.state
                .downcast_ref::<State>()
                .engine
                .picker_snapshot("library2/context")
                .map(|snapshot| snapshot.open),
            Some(true)
        );

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &key_event(Named::Enter, Code::Enter),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        assert!(shell.is_event_captured());
        assert!(
            shell.is_layout_invalid(),
            "an inert captured repeat must rebuild iced's cached open overlay"
        );
        drop(shell);
        assert_eq!(
            tree.state
                .downcast_ref::<State>()
                .engine
                .picker_snapshot("library2/context")
                .map(|snapshot| snapshot.open),
            Some(true)
        );

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &key_event(Named::Escape, Code::Escape),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        assert!(shell.is_event_captured());
        drop(shell);
        assert_eq!(
            tree.state
                .downcast_ref::<State>()
                .engine
                .picker_snapshot("library2/context")
                .map(|snapshot| snapshot.open),
            Some(false)
        );
        assert_eq!(
            messages.len(),
            1,
            "closing the picker without selection must publish nothing"
        );

        for (key, code) in [
            (Named::Delete, Code::Delete),
            (Named::Backspace, Code::Backspace),
        ] {
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &key_event(key, code),
                Layout::new(&node),
                Cursor::Unavailable,
                &renderer,
                &mut clipboard,
                &mut shell,
                &viewport_bounds,
            );
            assert!(
                shell.is_event_captured(),
                "the focused picker must suppress the app shortcut"
            );
        }

        let browser_cursor = Cursor::Available(Point::new(
            browser.x + browser.w / 2.0,
            browser.y + browser.h / 2.0,
        ));
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            browser_cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        drop(shell);
        for (key, code) in [
            (Named::Delete, Code::Delete),
            (Named::Backspace, Code::Backspace),
        ] {
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &key_event(key, code),
                Layout::new(&node),
                Cursor::Unavailable,
                &renderer,
                &mut clipboard,
                &mut shell,
                &viewport_bounds,
            );
            assert!(
                !shell.is_event_captured(),
                "a key with engine focus elsewhere must reach the app as Ignored"
            );
        }
    }

    #[kithara::test]
    fn an_engine_picker_popup_captures_before_an_overlapping_window_layer() {
        let ui = compiled_gallery_library();
        let reads = FixtureReads::default();
        let CompiledNode::Module { root, .. } = &ui.root else {
            panic!("gallery library fixture root must be a module");
        };
        let renderer = headless_renderer();
        let viewport = Size::new(900.0, 600.0);
        let hosted_layout = HostedLayout::new(root, ctx(&ui, &reads), builtin::skin());
        let child = hosted_child(&ui.root, root, ctx(&ui, &reads), builtin::skin());
        let hosted = host(child, root, ctx(&ui, &reads), builtin::skin());
        let area = Rc::new(Cell::new(Rect {
            h: 0.0,
            w: 0.0,
            x: 0.0,
            y: 0.0,
        }));
        let chrome = window_layer(OverlapWindowProgram {
            area: Rc::clone(&area),
        });
        let mut element: Element<'_, Published> = Stack::with_children(vec![hosted, chrome])
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
        let mut tree = Tree::new(element.as_widget());
        let mut node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, viewport),
        );

        let picker_area = hosted_layout
            .targets_with_engine(
                Layout::new(&node)
                    .children()
                    .next()
                    .expect("the stack must retain the hosted document"),
                Cursor::Unavailable,
                None,
            )
            .into_iter()
            .find(|target| target.path == "library2/context")
            .map_or_else(
                || panic!("the hosted picker target must exist"),
                |target| target.hit.area(),
            );
        let popup = Rect {
            h: picker_area.h,
            w: picker_area.w,
            x: picker_area.x,
            y: picker_area.y + picker_area.h,
        };
        area.set(popup);

        let (opened, captured) = dispatch_press(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            viewport,
            Point::new(
                picker_area.x + picker_area.w / 2.0,
                picker_area.y + picker_area.h / 2.0,
            ),
        );
        assert!(opened.is_empty());
        assert!(captured);
        assert!(
            tree.children[0]
                .state
                .downcast_ref::<State>()
                .engine
                .picker_snapshot("library2/context")
                .is_some_and(|snapshot| snapshot.open)
        );

        node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, viewport),
        );
        let (selected, captured) = dispatch_press(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            viewport,
            Point::new(popup.x + popup.w / 2.0, popup.y + popup.h / 2.0),
        );
        assert_eq!(
            selected,
            [Published::Gesture {
                path: "library2/context".to_owned(),
                action: ControlAction::SelectIndex(0),
            }]
        );
        assert!(captured);
        assert!(!selected.contains(&Published::window(WindowCommand::Drag)));
        assert!(
            tree.children[0]
                .state
                .downcast_ref::<State>()
                .engine
                .picker_snapshot("library2/context")
                .is_some_and(|snapshot| !snapshot.open)
        );
    }

    #[kithara::test]
    fn hosted_search_reports_two_carets_and_forwards_replacing_preedit_until_one_commit() {
        let ui = compiled_gallery_library();
        let reads = FixtureReads {
            query: "ab".to_owned(),
            ..FixtureReads::default()
        };
        let CompiledNode::Module { root, .. } = &ui.root else {
            panic!("gallery library fixture root must be a module");
        };
        let renderer = headless_renderer();
        let viewport = Size::new(900.0, 600.0);
        let viewport_bounds = Rectangle::with_size(viewport);
        let mut element = hosted_element(&ui, root, &reads);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::new(root, ctx(&ui, &reads), builtin::skin());
        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        let search = targets
            .iter()
            .find(|target| target.path == "library2/browser/search")
            .map_or_else(
                || panic!("the search target must exist"),
                |target| target.hit.area(),
            );
        let first_position = Point::new(
            search.x + builtin::skin().tree.search_padding_x,
            search.y + search.h / 2.0,
        );
        let first_pointer = Cursor::Available(first_position);
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();

        for event in [
            Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(Button::Left)),
        ] {
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                first_pointer,
                &renderer,
                &mut clipboard,
                &mut shell,
                &viewport_bounds,
            );
            assert!(
                shell.is_event_captured(),
                "the hosted search must retain both pointer press and release"
            );
        }

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &redraw_event(),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        let first_caret = match shell.input_method() {
            IcedInputMethod::Enabled {
                cursor,
                preedit: None,
                ..
            } => *cursor,
            request => panic!("focused search must enable IME without preedit: {request:?}"),
        };
        assert_eq!(
            first_caret.x,
            search.x + builtin::skin().tree.search_padding_x.floor()
        );
        drop(shell);

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &key_event(Named::ArrowRight, Code::ArrowRight),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        assert!(shell.is_event_captured());
        drop(shell);
        assert!(messages.is_empty(), "caret movement must not publish");

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &redraw_event(),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        let second_caret = match shell.input_method() {
            IcedInputMethod::Enabled { cursor, .. } => *cursor,
            IcedInputMethod::Disabled => panic!("moved caret must keep IME enabled"),
        };
        assert!(second_caret.x > first_caret.x);
        assert_eq!(second_caret.y, first_caret.y);
        drop(shell);

        let shifted_right = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::ArrowRight),
            modified_key: keyboard::Key::Named(Named::ArrowRight),
            physical_key: Physical::Code(Code::ArrowRight),
            location: Location::Standard,
            modifiers: IcedModifiers::SHIFT,
            text: None,
            repeat: false,
        });
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &shifted_right,
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        assert!(shell.is_event_captured());
        assert_ne!(shell.redraw_request(), RedrawRequest::Wait);
        drop(shell);
        assert!(messages.is_empty(), "selection changes must not publish");
        assert_eq!(
            tree.state
                .downcast_ref::<State>()
                .engine
                .text_input_snapshot("library2/browser/search")
                .and_then(|snapshot| snapshot.selection),
            Some(1..2)
        );

        for event in [
            input_method::Event::Preedit("かな".to_owned(), Some(0..3)),
            input_method::Event::Preedit("日本".to_owned(), Some(3..6)),
        ] {
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &Event::InputMethod(event),
                Layout::new(&node),
                Cursor::Unavailable,
                &renderer,
                &mut clipboard,
                &mut shell,
                &viewport_bounds,
            );
            assert!(shell.is_event_captured());
        }
        assert!(messages.is_empty(), "preedit replacement must not publish");

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &redraw_event(),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        match shell.input_method() {
            IcedInputMethod::Enabled {
                cursor,
                preedit: Some(preedit),
                ..
            } => {
                assert_eq!(*cursor, second_caret);
                assert_eq!(preedit.content, "日本");
                assert_eq!(preedit.selection, Some(3..6));
            }
            request => panic!("latest preedit must reach iced at the caret: {request:?}"),
        }
        drop(shell);

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::InputMethod(input_method::Event::Commit("日".to_owned())),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &viewport_bounds,
        );
        assert!(shell.is_event_captured());
        drop(shell);
        assert_eq!(
            messages,
            [control_event(
                "library2/browser/search",
                ControlAction::Text("a\u{65e5}".to_owned())
            )]
        );
        assert!(
            tree.state
                .downcast_ref::<State>()
                .engine
                .text_input_snapshot("library2/browser/search")
                .is_some_and(|snapshot| snapshot.preedit.is_none())
        );
    }

    #[kithara::test]
    fn hosted_search_owns_delete_and_backspace_only_after_focus() {
        let ui = compiled_gallery_library();
        let reads = FixtureReads {
            query: "ab".to_owned(),
            ..FixtureReads::default()
        };
        let CompiledNode::Module { root, .. } = &ui.root else {
            panic!("gallery library fixture root must be a module");
        };
        let renderer = headless_renderer();
        let viewport = Size::new(900.0, 600.0);
        let viewport_bounds = Rectangle::with_size(viewport);
        let hosted = HostedLayout::new(root, ctx(&ui, &reads), builtin::skin());

        for (key, code) in [
            (Named::Delete, Code::Delete),
            (Named::Backspace, Code::Backspace),
        ] {
            let mut element = hosted_element(&ui, root, &reads);
            let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
            let search = hosted
                .targets_with_engine(Layout::new(&node), Cursor::Unavailable, None)
                .into_iter()
                .find(|target| target.path == "library2/browser/search")
                .map_or_else(
                    || panic!("the search target must exist"),
                    |target| target.hit.area(),
                );
            let mut clipboard = clipboard::Null;
            let mut messages = Vec::new();

            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &key_event(key, code),
                Layout::new(&node),
                Cursor::Unavailable,
                &renderer,
                &mut clipboard,
                &mut shell,
                &viewport_bounds,
            );
            assert!(!shell.is_event_captured());
            drop(shell);

            let pointer = Cursor::Available(Point::new(
                search.x + search.w - 1.0,
                search.y + search.h / 2.0,
            ));
            for event in [
                Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(Button::Left)),
            ] {
                let mut shell = Shell::new(&mut messages);
                element.as_widget_mut().update(
                    &mut tree,
                    &event,
                    Layout::new(&node),
                    pointer,
                    &renderer,
                    &mut clipboard,
                    &mut shell,
                    &viewport_bounds,
                );
            }
            messages.clear();

            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &key_event(key, code),
                Layout::new(&node),
                Cursor::Unavailable,
                &renderer,
                &mut clipboard,
                &mut shell,
                &viewport_bounds,
            );
            assert!(shell.is_event_captured());
            drop(shell);
            assert_eq!(messages.len(), 1, "focused {key:?} must publish once");
        }
    }

    #[kithara::test]
    fn hosted_page_search_pastes_through_the_engine() {
        let ui = compiled_page_search();
        let reads = FixtureReads {
            query: "ab".to_owned(),
            ..FixtureReads::default()
        };
        let CompiledNode::Module { root, .. } = &ui.root else {
            panic!("Search fixture is a module")
        };
        let renderer = headless_renderer();
        let viewport = Size::new(240.0, 120.0);
        let mut element = hosted_element(&ui, root, &reads);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let pointer =
            Cursor::Available(Point::new(230.0, builtin::skin().tree.search_height / 2.0));
        let mut clipboard = ClipboardText;
        let mut messages = Vec::new();
        for event in [
            Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(Button::Left)),
        ] {
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                pointer,
                &renderer,
                &mut clipboard,
                &mut Shell::new(&mut messages),
                &Rectangle::with_size(viewport),
            );
        }
        assert!(messages.is_empty());
        let mut event = character_event("v", Code::KeyV);
        if let Event::Keyboard(keyboard::Event::KeyPressed { modifiers, .. }) = &mut event {
            *modifiers = IcedModifiers::COMMAND;
        }
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut Shell::new(&mut messages),
            &Rectangle::with_size(viewport),
        );
        assert_eq!(
            messages,
            [control_event(
                "page/query",
                ControlAction::Text("ab pasted".to_owned())
            )]
        );
    }

    #[kithara::test]
    fn gallery_module_tabs_share_the_host_activation_component() {
        let ui = compiled_gallery_tabs();
        let reads = FixtureReads::default();
        let CompiledNode::Module { module, root, .. } = &ui.root else {
            panic!("gallery module tabs fixture root must be a module");
        };

        assert_eq!(ui.resolve(*module), "gallery-module-tabs");
        let mut components = Vec::new();
        claimed_components(root, &mut components);
        assert_eq!(components, ["activation"; 5]);

        let full = render_compiled(&ui.root, ctx(&ui, &reads), builtin::skin());
        let full_tree = Tree::new(full.as_widget());
        assert_eq!(host_count(&full_tree), 1, "the tabs own one engine");

        let renderer = headless_renderer();
        let viewport = Size::new(500.0, 80.0);
        let mut element = hosted_element(&ui, root, &reads);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::new(root, ctx(&ui, &reads), builtin::skin());
        let descriptors = hosted.descriptors();
        assert_eq!(
            descriptors.iter().map(descriptor_path).collect::<Vec<_>>(),
            [
                "modules-tabs/deck",
                "modules-tabs/deck-micro",
                "modules-tabs/global-bar",
                "modules-tabs/telemetry",
                "modules-tabs/layout",
            ]
        );
        assert!(
            descriptors
                .iter()
                .all(|descriptor| matches!(descriptor, Descriptor::Activation { .. }))
        );

        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        let target = targets
            .iter()
            .find(|target| target.path == "modules-tabs/deck-micro")
            .expect("the hosted DECK MICRO target must exist");
        let area = target.hit.area();
        assert!((area.w - 94.0).abs() < 0.001);
        assert_eq!(area.h, builtin::skin().tab_large.height);
        let cursor = Cursor::Available(Point::new(area.x + area.w / 2.0, area.y + area.h / 2.0));
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(!shell.is_event_captured());
        drop(shell);

        assert_eq!(
            messages,
            [Published::Gesture {
                path: "modules-tabs/deck-micro".to_owned(),
                action: ControlAction::Activate,
            }]
        );
    }

    #[kithara::test]
    fn gallery_nav_shares_the_host_activation_component() {
        let ui = compiled_gallery_nav();
        let reads = FixtureReads::default();
        let CompiledNode::Module { module, root, .. } = &ui.root else {
            panic!("gallery nav fixture root must be a module");
        };

        assert_eq!(ui.resolve(*module), "gallery-nav");
        let mut components = Vec::new();
        claimed_components(root, &mut components);
        assert_eq!(components, ["activation"; 36]);

        let full = render_compiled(&ui.root, ctx(&ui, &reads), builtin::skin());
        let full_tree = Tree::new(full.as_widget());
        assert_eq!(host_count(&full_tree), 1, "the nav owns one engine");

        let renderer = headless_renderer();
        let viewport = Size::new(198.0, 620.0);
        let mut element = hosted_element(&ui, root, &reads);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::new(root, ctx(&ui, &reads), builtin::skin());
        let descriptors = hosted.descriptors();
        assert_eq!(
            descriptors.iter().map(descriptor_path).collect::<Vec<_>>(),
            [
                "gallery/atoms/item",
                "gallery/buttons/item",
                "gallery/faders/item",
                "gallery/routing/item",
                "gallery/modules/item",
                "gallery/typography/item",
                "gallery/assets/item",
                "gallery/cells/item",
                "gallery/sizes/item",
                "gallery/tokens/item",
                "gallery/micro/item",
                "gallery/mixer/item",
                "gallery/vis/item",
                "gallery/chrome/item",
                "gallery/titlebars/item",
                "gallery/table/item",
                "gallery/tree/item",
                "gallery/search/item",
                "gallery/library2/item",
                "gallery/stress/item",
                "gallery/menu/item",
                "gallery/context/item",
                "gallery/modal/item",
                "gallery/fill/item",
                "gallery/clock/item",
                "gallery/pivot/item",
                "gallery/shader/item",
                "gallery/objects/item",
                "gallery/motion/item",
                "gallery/sprites/item",
                "gallery/lottie/item",
                "gallery/scene/item",
                "gallery/table-long/item",
                "gallery/custom/item",
                "gallery/skins/item",
                "gallery/settings/item",
            ]
        );
        assert!(
            descriptors
                .iter()
                .all(|descriptor| matches!(descriptor, Descriptor::Activation { .. }))
        );

        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        let target = targets
            .iter()
            .find(|target| target.path == "gallery/buttons/item")
            .expect("the hosted buttons nav item target must exist");
        let area = target.hit.area();
        assert_eq!((area.w, area.h), (198.0, builtin::skin().nav.item_height));
        let cursor = Cursor::Available(Point::new(area.x + area.w / 2.0, area.y + area.h / 2.0));
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(
            !shell.is_event_captured(),
            "activation publishes without retaining the engine capture slot"
        );
        drop(shell);

        assert_eq!(
            messages,
            [Published::Gesture {
                path: "gallery/buttons/item".to_owned(),
                action: ControlAction::Activate,
            }]
        );
    }

    #[kithara::test]
    fn a_leaf_nav_item_publishes_an_activation_of_its_own() {
        let ui = compiled_leaf_nav_item();
        let reads = FixtureReads::default();
        let renderer = headless_renderer();
        let viewport = Size::new(198.0, 30.0);
        let mut element = render_compiled(&ui.root, ctx(&ui, &reads), builtin::skin());
        let mut tree = Tree::new(element.as_widget());
        assert_eq!(host_count(&tree), 0, "a leaf nav item owns no engine");

        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, viewport),
        );
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            Cursor::Available(Point::new(99.0, 15.0)),
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        drop(shell);

        assert_eq!(
            messages,
            [Published::Gesture {
                path: "nav/item".to_owned(),
                action: ControlAction::Activate,
            }]
        );
    }

    #[kithara::test]
    fn presses_in_a_hosted_popover_reach_its_rows() {
        let mut resolver = MemResolver::default();
        resolver.insert(
            "layout.klayout.ron",
            r#"(schema: "kithara.layout", version: 1, id: "popover-host",
                root: Module(instance: "deck-a", source: "deck.kmodule.ron"))"#,
        );
        resolver.insert(
            "deck.kmodule.ron",
            r#"(schema: "kithara.module", version: 1, id: "app-deck", chrome: Plain,
                root: Popover(id: "quality", open: Model(id: "demo.toggle.on"),
                    anchor: Spacer(id: "anchor", size: Some((w: Fixed(120.0), h: Fixed(24.0)))),
                    content: Column(id: "choices", gap: 0.0, pad: 0.0, children: [
                        Pressable(id: "high", press: Command(id: "eq-menu-toggle"),
                            child: Spacer(id: "high-face", size: Some((w: Fixed(120.0), h: Fixed(30.0))))),
                        Pressable(id: "auto", press: Command(id: "eq-menu-toggle"),
                            child: Spacer(id: "auto-face", size: Some((w: Fixed(120.0), h: Fixed(30.0))))),
                    ])))"#,
        );
        let ui = compile_resolved(
            "layout.klayout.ron",
            &resolver,
            "hosted popover fixture compiles",
        );
        let reads = FixtureReads::default();
        let renderer = headless_renderer();
        let viewport = Size::new(300.0, 200.0);
        let mut element = render_compiled(&ui.root, ctx(&ui, &reads), builtin::skin());
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);

        for (y, path) in [(12.0, "deck-a/high"), (42.0, "deck-a/auto")] {
            let (messages, _) = dispatch(
                &mut element,
                &mut tree,
                &node,
                &renderer,
                viewport,
                &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
                Point::new(42.0, y),
            );
            assert_eq!(messages, [control_event(path, ControlAction::Activate)]);
        }
    }

    fn mounted<T>(
        ui: &CompiledUi,
        viewport: Size,
        act: impl FnOnce(
            &mut Element<'_, Published>,
            &mut Tree,
            &layout::Node,
            &Renderer,
            Size,
            &HostedLayout,
        ) -> T,
    ) -> T {
        let reads = FixtureReads::default();
        let CompiledNode::Module { root, .. } = &ui.root else {
            panic!("the fixture root must be a module");
        };
        let renderer = headless_renderer();
        let child = hosted_child(&ui.root, root, ctx(ui, &reads), builtin::skin());
        let mut element = host(child, root, ctx(ui, &reads), builtin::skin());
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::new(root, ctx(ui, &reads), builtin::skin());
        act(&mut element, &mut tree, &node, &renderer, viewport, &hosted)
    }

    fn clipped_window() -> Size {
        Size::new(198.0, 400.0)
    }

    fn box_of(targets: &[Target<'_>], path: &str) -> Rect {
        targets
            .iter()
            .find(|target| target.path == path)
            .unwrap_or_else(|| panic!("{path} must have a target"))
            .hit
            .area()
    }

    fn centre_of(targets: &[Target<'_>], path: &str) -> Point {
        let area = box_of(targets, path);
        Point::new(area.x + area.w / 2.0, area.y + area.h / 2.0)
    }

    #[kithara::test]
    fn a_press_below_a_scrolling_box_is_not_seen_by_the_rows_it_clipped() {
        let (published, at) = mounted(
            &compiled_clipped_scroll(),
            clipped_window(),
            |element, tree, node, renderer, viewport, hosted| {
                let targets =
                    hosted.targets_with_engine(Layout::new(node), Cursor::Unavailable, None);
                let at = centre_of(&targets, "nav/fourth");
                let (messages, _) = dispatch_press(element, tree, node, renderer, viewport, at);
                (messages, at)
            },
        );

        assert!(
            at.y > builtin::skin().nav.item_height,
            "the fourth row has to sit past the fold of a box one row tall for a press there to \
             mean anything, and the layout puts its centre at {at:?}"
        );
        assert_eq!(
            published,
            [],
            "the box scrolls one row and nothing is drawn below it, so a press on blank window \
             answered by a row is a press the box never cut"
        );
    }

    #[kithara::test]
    fn a_press_inside_a_scrolling_box_still_reaches_the_row_under_it() {
        let (published, at) = mounted(
            &compiled_clipped_scroll(),
            clipped_window(),
            |element, tree, node, renderer, viewport, hosted| {
                let targets =
                    hosted.targets_with_engine(Layout::new(node), Cursor::Unavailable, None);
                let at = centre_of(&targets, "nav/first");
                let (messages, _) = dispatch_press(element, tree, node, renderer, viewport, at);
                (messages, at)
            },
        );

        assert!(
            at.y < builtin::skin().nav.item_height,
            "the first row is the one the box shows, and the layout puts its centre at {at:?}"
        );
        assert_eq!(
            published,
            [Published::Gesture {
                path: "nav/first".to_owned(),
                action: ControlAction::Activate,
            }]
        );
    }

    struct DraggedOut {
        at: Point,
        held: Rect,
        other: Rect,
        published: Vec<Published>,
        armed: bool,
    }

    fn dragged_out_of_the_box() -> DraggedOut {
        mounted(
            &compiled_clipped_drag(),
            clipped_window(),
            |element, tree, node, renderer, viewport, hosted| {
                let targets =
                    hosted.targets_with_engine(Layout::new(node), Cursor::Unavailable, None);
                let held = box_of(&targets, "nav/held");
                // The box shows the top half of the meter, so a quarter of the
                // way down the meter is the middle of what is on screen.
                let start = Point::new(held.x + held.w / 2.0, held.y + held.h / 4.0);
                let at = centre_of(&targets, "nav/other");
                let other = box_of(&targets, "nav/other");
                let bounds = Rectangle::with_size(viewport);
                let mut clipboard = clipboard::Null;
                let mut armed_messages = Vec::new();
                let mut shell = Shell::new(&mut armed_messages);
                element.as_widget_mut().update(
                    tree,
                    &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
                    Layout::new(node),
                    Cursor::Available(start),
                    renderer,
                    &mut clipboard,
                    &mut shell,
                    &bounds,
                );
                let armed = shell.is_event_captured();
                drop(shell);

                let mut published = Vec::new();
                let mut shell = Shell::new(&mut published);
                element.as_widget_mut().update(
                    tree,
                    &Event::Mouse(mouse::Event::CursorMoved { position: at }),
                    Layout::new(node),
                    Cursor::Available(at),
                    renderer,
                    &mut clipboard,
                    &mut shell,
                    &bounds,
                );
                drop(shell);

                DraggedOut {
                    at,
                    held,
                    other,
                    published,
                    armed,
                }
            },
        )
    }

    #[kithara::test]
    fn a_drag_that_leaves_the_box_it_started_in_still_reaches_its_owner() {
        let dragged = dragged_out_of_the_box();

        assert!(
            dragged.armed,
            "the press inside the box must arm the meter there, or the move that follows measures \
             nothing"
        );
        assert!(
            dragged.held.contains(dragged.at.into()),
            "the pointer has to leave the scrolling box while staying inside the meter's own box, \
             or a cut is not what would silence it: it ended at {:?} against a meter of {:?}",
            dragged.at,
            dragged.held
        );
        let [Published::Gesture { path, action }] = dragged.published.as_slice() else {
            panic!(
                "the drag must publish one control event, and it published {:?}",
                dragged.published
            );
        };
        assert_eq!(path, "nav/held");
        assert!(
            matches!(action, ControlAction::SetScalar(_)),
            "the owner of a drag sets its own value, and it published {action:?}"
        );
    }

    #[kithara::test]
    fn a_subtree_the_drag_passes_over_never_answers_it() {
        let dragged = dragged_out_of_the_box();

        assert!(
            dragged.other.contains(dragged.at.into()),
            "the drag has to end over the other knob for its silence to mean anything, and it \
             ended at {:?} against a box of {:?}",
            dragged.at,
            dragged.other
        );
        assert!(
            !dragged.published.iter().any(|event| matches!(
                event,
                Published::Gesture { path, .. } if path == "nav/other"
            )),
            "the knob under the pointer answered a drag it never started: {:?}",
            dragged.published
        );
    }

    #[kithara::test]
    fn studio_overview_row_hosts_its_click_wave() {
        let ui = compiled_overview_row();
        let reads = FixtureReads::default();
        let CompiledNode::Module {
            instance,
            module,
            root,
            ..
        } = &ui.root
        else {
            panic!("overview fixture root must be a module");
        };
        let ExpandedNode::Row { children, .. } = root.as_ref() else {
            panic!("overview fixture body must be a row");
        };
        let row = &children[0];

        assert_eq!(ui.resolve(*module), "app-overview");
        assert!(ui.includes_module(*instance, &Address::Root.child(0), "deck-overview-row"));
        let mut components = Vec::new();
        claimed_components(row, &mut components);
        assert_eq!(components, ["wave"]);

        let full = render_compiled(&ui.root, ctx(&ui, &reads), builtin::skin());
        let full_tree = Tree::new(full.as_widget());
        assert_eq!(
            host_count(&full_tree),
            1,
            "the overview row owns one engine"
        );

        let renderer = headless_renderer();
        let viewport = Size::new(200.0, 40.0);
        let mut element = hosted_element(&ui, root, &reads);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::new(root, ctx(&ui, &reads), builtin::skin());
        let descriptors = hosted.descriptors();
        assert_eq!(descriptors.len(), 1);
        let Descriptor::Wave { path } = &descriptors[0] else {
            panic!("the overview wave must produce a wave descriptor");
        };
        assert_eq!(path, "overview/a/wave");

        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        assert_eq!(
            targets.iter().map(|target| target.path).collect::<Vec<_>>(),
            ["overview/a/wave"]
        );
        let area = targets[0].hit.area();
        let cursor = Cursor::Available(Point::new(area.x + area.w * 0.25, area.y + area.h / 2.0));
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(
            !shell.is_event_captured(),
            "the click wave publishes without retaining the engine capture slot"
        );
        drop(shell);

        let outside = Point::new(area.x + area.w + 10.0, area.y + area.h / 2.0);
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::CursorMoved { position: outside }),
            Layout::new(&node),
            Cursor::Available(outside),
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(!shell.is_event_captured());
        drop(shell);

        assert_eq!(
            messages,
            [Published::Gesture {
                path: "overview/a/wave".to_owned(),
                action: ControlAction::SetScalar(0.25),
            }]
        );
    }

    #[kithara::test]
    fn hosted_hero_wave_keeps_grip_outside_bounds() {
        let path = "deck-a/wave";
        let ui = compiled_hero_wave();
        let reads = FixtureReads::default();
        let CompiledNode::Module { root, .. } = &ui.root else {
            panic!("hero wave fixture root must be a module");
        };
        let child = container(Space::new().width(Length::Fill).height(Length::Fill))
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
        let mut element = Element::new(Host {
            child,
            layout: HostedLayout::new(root, ctx(&ui, &reads), builtin::skin()),
            outline: Border::default(),
            focus: Border::default(),
            os_hovered: false,
        });
        let renderer = headless_renderer();
        let viewport = Size::new(100.0, 40.0);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            Cursor::Available(Point::new(50.0, 20.0)),
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(shell.is_event_captured());
        drop(shell);
        assert!(messages.is_empty());

        let outside = Point::new(150.0, 20.0);
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::CursorMoved { position: outside }),
            Layout::new(&node),
            Cursor::Available(outside),
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(shell.is_event_captured());
        drop(shell);

        assert_eq!(
            messages,
            [Published::Gesture {
                path: path.to_owned(),
                action: ControlAction::SetScalar(0.5),
            }]
        );
    }

    #[kithara::test]
    fn outer_module_marker_survives_a_root_include_chain() {
        let mut resolver = MemResolver::default();
        resolver.insert(
            "layout.klayout.ron",
            r#"(schema: "kithara.layout", version: 1, id: "chain",
                root: Module(instance: "mixer", source: "mixer.kmodule.ron"))"#,
        );
        resolver.insert(
            "mixer.kmodule.ron",
            r#"(schema: "kithara.module", version: 1, id: "mixer",
                root: Row(children: [
                    Include(id: "strip", source: "app-strip.kmodule.ron"),
                ]))"#,
        );
        resolver.insert(
            "app-strip.kmodule.ron",
            r#"(schema: "kithara.module", version: 1, id: "app-strip",
                root: Include(id: "body", source: "strip-body.kmodule.ron"))"#,
        );
        resolver.insert(
            "strip-body.kmodule.ron",
            r#"(schema: "kithara.module", version: 1, id: "strip-body",
                root: Knob(id: "gain"))"#,
        );
        let ui = compile_resolved(
            "layout.klayout.ron",
            &resolver,
            "root include chain must compile",
        );
        let CompiledNode::Module { instance, .. } = &ui.root else {
            panic!("fixture root must be a module");
        };

        assert!(ui.includes_module(*instance, &Address::Root.child(0), "strip-body"));
        assert!(ui.includes_module(*instance, &Address::Root.child(0), "app-strip"));
    }

    #[kithara::test]
    fn the_app_shaped_mixer_owns_one_engine_for_both_strips() {
        let ui = compiled_fixture();
        let reads = FixtureReads::default();
        let CompiledNode::Module {
            instance,
            module,
            root,
            ..
        } = &ui.root
        else {
            panic!("fixture root must be the mixer module");
        };
        let ExpandedNode::Column { children, .. } = root.as_ref() else {
            panic!("mixer root must be a column");
        };
        let ExpandedNode::Row {
            children: strips, ..
        } = &children[0]
        else {
            panic!("mixer strips must be a row");
        };
        assert_eq!(strips.len(), 3, "two strips must surround one divider");

        assert_eq!(ui.resolve(*module), "app-mixer");
        assert!(ui.includes_module(*instance, &Address::Root.child(0).child(0), "app-strip"));
        assert!(ui.includes_module(*instance, &Address::Root.child(0).child(2), "app-strip"));
        let mut components = Vec::new();
        claimed_components(root, &mut components);
        assert_eq!(
            components,
            [
                "knob",
                "knob",
                "knob",
                "vertical-vu",
                "knob",
                "knob",
                "knob",
                "vertical-vu",
                "crossfader",
            ]
        );

        let renderer = headless_renderer();
        let viewport = Size::new(224.0, 420.0);
        let full = render_compiled(&ui.root, ctx(&ui, &reads), builtin::skin());
        let full_tree = Tree::new(full.as_widget());
        assert_eq!(host_count(&full_tree), 1, "the whole mixer owns one engine");

        let mut element = hosted_element(&ui, root, &reads);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let hosted = HostedLayout::new(root, ctx(&ui, &reads), builtin::skin());
        let descriptors = hosted.descriptors();
        let targets = hosted.targets_with_engine(Layout::new(&node), Cursor::Unavailable, None);
        let expected_paths = [
            "mixer/a/eq-menu-anchor",
            "mixer/a/high",
            "mixer/a/mid",
            "mixer/a/low",
            "mixer/a/volume",
            "mixer/b/eq-menu-anchor",
            "mixer/b/high",
            "mixer/b/mid",
            "mixer/b/low",
            "mixer/b/volume",
            "mixer/xfade",
        ];
        assert_eq!(
            descriptors.iter().map(descriptor_path).collect::<Vec<_>>(),
            expected_paths,
            "every interactive control needs its own descriptor"
        );
        assert_eq!(
            targets.iter().map(|target| target.path).collect::<Vec<_>>(),
            expected_paths,
        );
        assert!(
            targets
                .iter()
                .all(|target| target.hit.area().w > 0.0 && target.hit.area().h > 0.0),
            "every retained component must resolve to its paint-only canvas bounds",
        );
        for target in targets.iter().filter(|target| {
            target.path != "mixer/xfade" && !target.path.ends_with("/eq-menu-anchor")
        }) {
            let area = target.hit.area();
            if target.path.ends_with("/volume") {
                assert_eq!(area.w, 38.0, "the VU target must be its declared canvas");
            } else {
                assert_eq!(
                    (area.w, area.h),
                    (28.0, 39.0),
                    "a knob target must be its intrinsic canvas",
                );
            }
        }

        let high_a = targets
            .iter()
            .find(|target| target.path == "mixer/a/high")
            .expect("strip A high target must exist");
        let high_b = targets
            .iter()
            .find(|target| target.path == "mixer/b/high")
            .expect("strip B high target must exist");
        let center = |target: &Target<'_>| {
            let area = target.hit.area();
            Point::new(area.x + area.w / 2.0, area.y + area.h / 2.0)
        };
        let start = center(high_a);
        let over_b = center(high_b) - Vector::new(0.0, 7.0);
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 },
            }),
            Layout::new(&node),
            Cursor::Available(start),
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(
            shell.is_event_captured(),
            "a knob wheel emission is taken from the scroll around it"
        );
        drop(shell);
        assert!(
            !tree.state.downcast_ref::<State>().engine.captures_pointer(),
            "a knob wheel emission does not retain the engine pointer slot"
        );
        assert_eq!(
            messages.len(),
            1,
            "a wheel on the real hosted knob must publish exactly once"
        );
        let Published::Gesture { path, action } = &messages[0] else {
            panic!("the hosted knob wheel must publish a control event");
        };
        assert_eq!(path, "mixer/a/high");
        assert!(matches!(action, ControlAction::SetScalar(_)));
        messages.clear();

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            Cursor::Available(start),
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(shell.is_event_captured());
        drop(shell);
        assert!(messages.is_empty(), "arming a knob must not publish");

        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::CursorMoved { position: over_b }),
            Layout::new(&node),
            Cursor::Available(over_b),
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(shell.is_event_captured());
        drop(shell);
        assert_eq!(
            messages.len(),
            1,
            "the hosted knob's paint-only child must not answer the move a second time, and strip \
             B must stay silent while strip A owns the mixer's capture slot"
        );
        let Published::Gesture { path, action } = &messages[0] else {
            panic!("the captured strip A knob must publish a control event");
        };
        assert_eq!(path, "mixer/a/high");
        assert_eq!(
            action,
            &ControlAction::SetScalar(f64::from(0.5_f32 + 7.0 / 140.0))
        );
    }

    #[kithara::test]
    fn the_host_retains_an_armed_component_across_fresh_descriptors() {
        let ui = compiled_fixture();
        let reads = FixtureReads::default();
        let CompiledNode::Module { root, .. } = &ui.root else {
            panic!("fixture root must be the mixer module");
        };
        let renderer = headless_renderer();
        let viewport = Size::new(224.0, 420.0);
        let mut element = hosted_element(&ui, root, &reads);
        let (mut tree, node) = layout_tree(&mut element, &renderer, viewport);
        let layout = HostedLayout::new(root, ctx(&ui, &reads), builtin::skin());
        let high = layout
            .targets_with_engine(Layout::new(&node), Cursor::Unavailable, None)
            .into_iter()
            .find(|target| target.path == "mixer/a/high")
            .expect("strip A high target must exist");
        let area = high.hit.area();
        let start = Point::new(area.x + area.w / 2.0, area.y + area.h / 2.0);
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
            Layout::new(&node),
            Cursor::Available(start),
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(shell.is_event_captured());
        drop(shell);
        assert!(messages.is_empty(), "arming a knob must not publish");
        drop(element);

        let refreshed_reads = FixtureReads {
            gain: 0.9,
            ..FixtureReads::default()
        };
        let next_child = hosted_child(&ui.root, root, ctx(&ui, &refreshed_reads), builtin::skin());
        let mut next = host(
            next_child,
            root,
            ctx(&ui, &refreshed_reads),
            builtin::skin(),
        );
        tree.diff(next.as_widget());
        let next_node =
            next.as_widget_mut()
                .layout(&mut tree, &renderer, &Limits::new(Size::ZERO, viewport));
        let moved = Point::new(start.x, start.y - builtin::skin().knob.drag_range * 0.25);
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        next.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::CursorMoved { position: moved }),
            Layout::new(&next_node),
            Cursor::Available(moved),
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(viewport),
        );
        assert!(shell.is_event_captured());
        drop(shell);

        assert_eq!(messages.len(), 1);
        let Published::Gesture { path, action } = &messages[0] else {
            panic!("the retained knob must publish a control event");
        };
        assert_eq!(path, "mixer/a/high");
        assert_eq!(action, &ControlAction::SetScalar(0.75));
    }

    mod dropping {
        use std::any::Any;

        use iced::{
            Color, Element, Event, Point, Rectangle, Size, Theme,
            advanced::{
                Renderer as _,
                layout::{self, Limits},
                renderer,
                renderer::Headless as _,
                widget::{Id, Operation, Tree},
            },
            mouse::{self, Button, Cursor},
        };
        use num_traits::cast::AsPrimitive;

        use super::{
            super::{Renderer, Zone},
            headless_renderer,
        };
        use crate::{
            builtin,
            compile::CompiledUi,
            draw::{Pt, Rect},
            hosts::{
                drag::DragSession,
                drop_fixture::{self, DropHost, DropReads},
                window::DragGhost,
            },
            iced::{
                layer::draw_host_layer,
                tree::{drag::Root, render},
            },
            render::{Published, UiEvent},
            shaping::TextContext,
        };

        fn viewport() -> Size {
            Size::new(drop_fixture::WIDTH, drop_fixture::HEIGHT)
        }

        pub(super) struct Window {
            renderer: Renderer,
            tree: Option<Tree>,
            published: Vec<Published>,
        }

        impl Window {
            pub(super) fn event(
                &mut self,
                ui: &CompiledUi,
                reads: &DropReads,
                event: &Event,
                at: Point,
            ) {
                let mut element: Element<'_, Published> =
                    render(&ui.root, super::ctx(ui, reads), builtin::skin());
                let tree = self
                    .tree
                    .get_or_insert_with(|| Tree::new(element.as_widget()));
                tree.diff(element.as_widget());
                let node: layout::Node = element.as_widget_mut().layout(
                    tree,
                    &self.renderer,
                    &Limits::new(Size::ZERO, viewport()),
                );
                let (published, _) = super::dispatch(
                    &mut element,
                    tree,
                    &node,
                    &self.renderer,
                    viewport(),
                    event,
                    at,
                );
                self.published.extend(published);
            }

            pub(super) fn host_saw_a_carry(&self) -> bool {
                self.published
                    .iter()
                    .any(|event| matches!(event, Published::Carry { .. }))
            }

            pub(super) fn let_go(&mut self, ui: &CompiledUi, reads: &DropReads) -> Vec<UiEvent> {
                let published = DropHost::let_go(self, ui, reads, drop_fixture::OVER_THE_DECK);
                drop_fixture::writes(ui, &published, reads)
            }

            pub(super) fn lit(&mut self, ui: &CompiledUi, reads: &DropReads) -> Vec<String> {
                let mut element: Element<'_, Published> =
                    render(&ui.root, super::ctx(ui, reads), builtin::skin());
                let tree = self
                    .tree
                    .as_mut()
                    .expect("the window must have drawn a frame");
                let node = element.as_widget_mut().layout(
                    tree,
                    &self.renderer,
                    &Limits::new(Size::ZERO, viewport()),
                );
                let mut lit = Lit(Vec::new());
                element.as_widget_mut().operate(
                    tree,
                    layout::Layout::new(&node),
                    &self.renderer,
                    &mut lit,
                );
                lit.0
            }

            pub(super) fn open() -> Self {
                Self {
                    renderer: headless_renderer(),
                    tree: None,
                    published: Vec::new(),
                }
            }

            pub(super) fn photo(
                &mut self,
                ui: &CompiledUi,
                reads: &DropReads,
                (x, y): (f32, f32),
            ) -> Vec<u8> {
                let mut element: Element<'_, Published> =
                    render(&ui.root, super::ctx(ui, reads), builtin::skin());
                let tree = self
                    .tree
                    .as_mut()
                    .expect("the window must have drawn a frame");
                tree.diff(element.as_widget());
                let node = element.as_widget_mut().layout(
                    tree,
                    &self.renderer,
                    &Limits::new(Size::ZERO, viewport()),
                );
                element.as_widget().draw(
                    tree,
                    &mut self.renderer,
                    &Theme::Dark,
                    &renderer::Style::default(),
                    layout::Layout::new(&node),
                    Cursor::Available(Point::new(x, y)),
                    &Rectangle::with_size(viewport()),
                );
                screenshot(&mut self.renderer, Color::BLACK)
            }

            pub(super) fn pick_up_and_carry(&mut self, ui: &CompiledUi, reads: &DropReads) {
                self.pick_up(ui, reads, drop_fixture::FROM);
                for at in drop_fixture::CARRY {
                    self.to(ui, reads, at);
                }
                self.to(ui, reads, drop_fixture::OVER_THE_DECK);
            }

            pub(super) fn press_drag_release(
                &mut self,
                ui: &CompiledUi,
                reads: &DropReads,
                from: (f32, f32),
                to: (f32, f32),
            ) -> Vec<Published> {
                self.to(ui, reads, from);
                self.event(
                    ui,
                    reads,
                    &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
                    Point::new(from.0, from.1),
                );
                self.to(ui, reads, to);
                self.event(
                    ui,
                    reads,
                    &Event::Mouse(mouse::Event::ButtonReleased(Button::Left)),
                    Point::new(to.0, to.1),
                );
                std::mem::take(&mut self.published)
            }

            pub(super) fn session(&self) -> &DragSession {
                self.tree.as_ref().map_or_else(
                    || panic!("the document root must follow the drag"),
                    |tree| &tree.state.downcast_ref::<Root>().session,
                )
            }

            pub(super) fn to(&mut self, ui: &CompiledUi, reads: &DropReads, (x, y): (f32, f32)) {
                let at = Point::new(x, y);
                self.event(
                    ui,
                    reads,
                    &Event::Mouse(mouse::Event::CursorMoved { position: at }),
                    at,
                );
            }
        }

        impl DropHost for Window {
            fn carry_to(&mut self, ui: &CompiledUi, reads: &DropReads, at: (f32, f32)) {
                self.to(ui, reads, at);
            }

            fn let_go(
                &mut self,
                ui: &CompiledUi,
                reads: &DropReads,
                at: (f32, f32),
            ) -> Vec<Published> {
                self.to(ui, reads, at);
                self.event(
                    ui,
                    reads,
                    &Event::Mouse(mouse::Event::ButtonReleased(Button::Left)),
                    Point::new(at.0, at.1),
                );
                std::mem::take(&mut self.published)
            }

            fn open(_ui: &CompiledUi, _reads: &DropReads) -> Self {
                Self::open()
            }

            fn pick_up(&mut self, ui: &CompiledUi, reads: &DropReads, at: (f32, f32)) {
                self.to(ui, reads, at);
                self.event(
                    ui,
                    reads,
                    &Event::Mouse(mouse::Event::ButtonPressed(Button::Left)),
                    Point::new(at.0, at.1),
                );
            }

            fn refresh(&mut self, _ui: &CompiledUi, _reads: &DropReads) {}
        }

        fn screenshot(renderer: &mut Renderer, background: Color) -> Vec<u8> {
            let size = viewport();
            renderer.screenshot(
                Size::new(size.width.as_(), size.height.as_()),
                1.0,
                background,
            )
        }

        pub(super) struct Ghost {
            pixels: Vec<(usize, [u8; 4])>,
        }

        impl Ghost {
            pub(super) fn shown_in(&self, photo: &[u8]) -> bool {
                self.pixels
                    .iter()
                    .all(|(at, pixel)| photo.get(at * 4..at * 4 + 4) == Some(&pixel[..]))
            }
        }

        pub(super) fn ghost_alone(title: &str) -> Ghost {
            let skin = builtin::skin();
            let (x, y) = drop_fixture::OVER_THE_DECK;
            let bounds = Rect {
                x: 0.0,
                y: 0.0,
                w: drop_fixture::WIDTH,
                h: drop_fixture::HEIGHT,
            };
            let mut text = TextContext::from(skin.text_resources.as_ref());
            let layer =
                DragGhost::new(Some(title), skin).layer(Some(Pt { x, y }), bounds, &mut text);
            let over = |background: Color| {
                let mut renderer = headless_renderer();
                renderer.with_layer(Rectangle::with_size(viewport()), |renderer| {
                    draw_host_layer(renderer, &layer, skin.text_resources.as_ref());
                });
                screenshot(&mut renderer, background)
            };
            let (black, white) = (over(Color::BLACK), over(Color::WHITE));
            let pixels: Vec<(usize, [u8; 4])> = black
                .as_chunks::<4>()
                .0
                .iter()
                .zip(white.as_chunks::<4>().0)
                .enumerate()
                .filter(|(_, (black, white))| black == white)
                .map(|(at, (black, _))| (at, *black))
                .collect();
            assert!(
                !pixels.is_empty(),
                "the ghost must paint something of its own"
            );
            Ghost { pixels }
        }

        struct Lit(Vec<String>);

        impl Operation for Lit {
            fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Any) {
                if let Some(Zone {
                    path: Some(path),
                    hovered: true,
                }) = state.downcast_ref::<Zone>()
                {
                    self.0.push(path.clone());
                }
            }

            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
        }
    }

    drop_fixture::drop_suite!(dropping::Window);

    mod leaf_tree {
        use kithara_test_utils::kithara;

        use super::dropping;

        crate::hosts::drop_fixture::tree_suite!(dropping::Window, false);
    }

    mod engine_tree {
        use kithara_test_utils::kithara;

        use super::dropping;

        crate::hosts::drop_fixture::tree_suite!(dropping::Window, true);
    }

    #[kithara::test]
    fn a_badge_cell_paints_an_active_letter_apart_from_an_inactive_one() {
        let ui = drop_fixture::compiled_with_badges();
        let reads = drop_fixture::DropReads::new(drop_fixture::Rows::Badged);
        let mut window = dropping::Window::open();

        window.to(&ui, &reads, drop_fixture::OVER_THE_DECK);
        let photo = window.photo(&ui, &reads, drop_fixture::OVER_THE_DECK);
        let [playing, loaded, empty] = [0, 1, 2].map(|row| drop_fixture::lead_cell(&photo, row));

        assert!(
            playing != loaded,
            "the letter of the deck playing the row must look apart from a deck that only holds it"
        );
        assert!(loaded != empty, "a held row must show its deck's letter");
    }

    #[kithara::test]
    fn a_table_without_write_width_offers_no_column_resize() {
        let ui = drop_fixture::compiled_with_columns();
        let reads = drop_fixture::DropReads::new(drop_fixture::Rows::Listed);
        let mut window = dropping::Window::open();

        let published =
            window.press_drag_release(&ui, &reads, drop_fixture::BORDER, drop_fixture::WIDER);

        assert_eq!(published, []);
    }

    #[kithara::test]
    fn a_table_with_write_width_resizes_the_column_dragged_by_its_border() {
        let ui = drop_fixture::compiled_with_column_widths();
        let reads = drop_fixture::DropReads::new(drop_fixture::Rows::Listed);
        let mut window = dropping::Window::open();

        let published =
            window.press_drag_release(&ui, &reads, drop_fixture::BORDER, drop_fixture::WIDER);

        assert!(
            published.iter().any(
                |event| matches!(event, Published::Gesture { path, .. } if path == drop_fixture::RESIZED)
            ),
            "the border drag must publish the column's width: {published:?}"
        );
    }

    #[kithara::test]
    fn the_root_keeps_every_carry_step_from_the_host() {
        let ui = drop_fixture::compiled();
        let reads = drop_fixture::DropReads::new(drop_fixture::Rows::Listed);
        let mut window = dropping::Window::open();

        window.pick_up_and_carry(&ui, &reads);

        assert!(!window.host_saw_a_carry());
    }

    #[kithara::test]
    fn unfocused_cancels_table_drag_without_a_drop() {
        let ui = drop_fixture::compiled();
        let reads = drop_fixture::DropReads::new(drop_fixture::Rows::Listed);
        let mut window = dropping::Window::open();
        let ghost = dropping::ghost_alone(drop_fixture::DRAGGED_TITLE);
        let at = drop_fixture::OVER_THE_DECK;

        window.pick_up_and_carry(&ui, &reads);
        assert_eq!(window.lit(&ui, &reads), [drop_fixture::ZONE]);
        assert!(ghost.shown_in(&window.photo(&ui, &reads, at)));
        window.event(
            &ui,
            &reads,
            &Event::Window(window::Event::Unfocused),
            Point::new(at.0, at.1),
        );
        assert_eq!(window.session().label(), None);
        assert_eq!(window.session().hovered(), None);
        assert!(window.lit(&ui, &reads).is_empty());
        assert!(!ghost.shown_in(&window.photo(&ui, &reads, at)));
        assert!(drop_fixture::DropHost::let_go(&mut window, &ui, &reads, at).is_empty());
    }

    #[kithara::test]
    fn modal_takeover_cancels_a_carried_table_row() {
        let ui = drop_fixture::compiled_with_modal();
        let reads = drop_fixture::DropReads::new(drop_fixture::Rows::Listed);
        let mut window = dropping::Window::open();
        let ghost = dropping::ghost_alone(drop_fixture::DRAGGED_TITLE);
        let at = drop_fixture::OVER_THE_DECK;

        window.pick_up_and_carry(&ui, &reads);
        assert_eq!(window.lit(&ui, &reads), [drop_fixture::ZONE]);
        assert!(ghost.shown_in(&window.photo(&ui, &reads, at)));
        for open in [true, false] {
            reads.modal.set(open);
            window.to(&ui, &reads, at);
            assert_eq!(window.session().label(), None);
            assert_eq!(window.session().hovered(), None);
            assert!(window.lit(&ui, &reads).is_empty());
            assert!(!ghost.shown_in(&window.photo(&ui, &reads, at)));
        }
        assert!(!window.host_saw_a_carry());
        assert!(
            drop_fixture::DropHost::let_go(&mut window, &ui, &reads, drop_fixture::FROM).is_empty()
        );
        window.pick_up_and_carry(&ui, &reads);
        assert_eq!(
            window.let_go(&ui, &reads),
            [drop_fixture::load(drop_fixture::DRAGGED)]
        );
    }

    #[kithara::test]
    fn a_zone_is_hovered_only_while_a_carried_row_is_over_it() {
        let ui = drop_fixture::compiled();
        let reads = drop_fixture::DropReads::new(drop_fixture::Rows::Listed);
        let mut window = dropping::Window::open();
        let hovered = |window: &mut dropping::Window| {
            let lit = window.lit(&ui, &reads) == [drop_fixture::ZONE];
            (window.session().hovered() == Some(drop_fixture::ZONE), lit)
        };

        window.to(&ui, &reads, drop_fixture::OVER_THE_DECK);
        let hovered_empty = hovered(&mut window);
        window.pick_up_and_carry(&ui, &reads);
        let carried_over = hovered(&mut window);
        window.to(&ui, &reads, drop_fixture::AWAY);
        let carried_away = hovered(&mut window);
        window.to(&ui, &reads, drop_fixture::OVER_THE_DECK);
        window.let_go(&ui, &reads);
        let released = hovered(&mut window);

        assert_eq!(
            [hovered_empty, carried_over, carried_away, released],
            [(false, false), (true, true), (false, false), (false, false)],
            "the zone is hovered, and outlines itself, while a carried row is over it and at no \
             other time"
        );
    }

    #[kithara::test]
    fn a_row_dropped_from_a_list_an_engine_drives_delivers_the_decks_write() {
        let ui = drop_fixture::compiled_engine_hosted();
        let reads = drop_fixture::DropReads::new(drop_fixture::Rows::Listed);
        let mut window = dropping::Window::open();

        window.pick_up_and_carry(&ui, &reads);
        let writes = window.let_go(&ui, &reads);

        assert_eq!(writes, [drop_fixture::load(drop_fixture::DRAGGED)]);
    }

    #[kithara::test]
    fn the_ghost_carries_the_dragged_rows_title_until_it_is_let_go() {
        let ui = drop_fixture::compiled();
        let reads = drop_fixture::DropReads::new(drop_fixture::Rows::Listed);
        let mut window = dropping::Window::open();

        let ghost = dropping::ghost_alone(drop_fixture::DRAGGED_TITLE);
        let at = drop_fixture::OVER_THE_DECK;

        window.pick_up_and_carry(&ui, &reads);
        let carried = ghost.shown_in(&window.photo(&ui, &reads, at));
        window.let_go(&ui, &reads);
        let released = ghost.shown_in(&window.photo(&ui, &reads, at));

        assert_eq!(
            [carried, released],
            [true, false],
            "the window draws the ghost with the dragged row's title while the row is carried"
        );
    }

    mod two_axis {
        use iced::widget::{Row, button, row};

        use super::*;
        use crate::{
            iced::{
                immediate::{Anchored, Custom, Modal, Placement, Viewport},
                testing::{pair_kinds, pair_write, snap, touch},
                tree::{drag::drag_root, measure::width_switch},
            },
            interact::PointerPhase::{Down, Move, Up},
            module::{PopoverAlign, PopoverAt},
            render::{UiEvent, custom::CustomKinds},
        };

        fn pad(kinds: &CustomKinds) -> Element<'_, Published> {
            container(Custom::new("pair", Some(kinds), builtin::skin()))
                .width(100)
                .height(100)
                .into()
        }

        fn frames() -> impl FnMut(Element<'_, Published>, Size, &[Event], Point) -> Vec<Published> {
            let renderer = headless_renderer();
            let mut tree = Tree::empty();
            move |mut root, size, events, at| {
                tree.diff(root.as_widget());
                let limits = Limits::new(Size::ZERO, size);
                let node = root.as_widget_mut().layout(&mut tree, &renderer, &limits);
                let mut trace = Vec::new();
                for event in events {
                    let out = dispatch(&mut root, &mut tree, &node, &renderer, size, event, at);
                    trace.extend(out.0);
                }
                trace
            }
        }

        #[kithara::test]
        fn modal_takeover_cancels_the_popover_edit_once() {
            let kinds = pair_kinds();
            let skin = builtin::skin();
            let x = 50.0 + skin.pop.frame.border_width;
            let at = Point::new(x, x + skin.pop.cap_height);
            let place = Placement {
                at: PopoverAt::Anchor,
                align: PopoverAlign::Start,
            };
            let mut frame = frames();
            let mut send = |open, event, point| {
                let close = Published::window(WindowCommand::Close);
                let anchor = Space::new().into();
                let pop = Anchored::new(anchor, pad(&kinds), true, place, close.clone(), skin);
                let modal = Modal::new(Space::new().into(), open, close, skin);
                let root = drag_root(row![pop, modal].into(), skin);
                frame(root, Size::new(240.0, 240.0), &[Event::Mouse(event)], point)
            };
            let down = mouse::Event::ButtonPressed(Button::Left);
            let up = mouse::Event::ButtonReleased(Button::Left);
            assert_eq!(send(false, down, at), [pair_write("preview", 0.5, 0.5)]);
            let released = send(true, up, Point::new(220.0, 220.0));
            assert_eq!(released, [pair_write("cancel", 0.5, 0.5)]);
            let moved = mouse::Event::CursorMoved { position: at };
            assert!(send(false, moved, at).is_empty());
        }

        #[derive(Clone, Copy, Debug)]
        enum Mount {
            Modal,
            Offset(u32),
            Adaptive,
        }

        #[kithara::test]
        #[case::modal_moved(Mount::Modal, 1, "cancel")]
        #[case::modal_unchanged(Mount::Modal, 2, "commit")]
        #[case::offset_moved(Mount::Offset(100), 1, "cancel")]
        #[case::offset_unchanged(Mount::Offset(100), 2, "commit")]
        #[case::parent_moved(Mount::Offset(80), 2, "cancel")]
        #[case::hidden(Mount::Adaptive, 2, "cancel")]
        fn measured_page_release(#[case] mount: Mount, #[case] page: u64, #[case] end: &str) {
            let kinds = pair_kinds();
            let skin = builtin::skin();
            let adaptive = matches!(mount, Mount::Adaptive);
            let view = |selected, mount| {
                let mut pages = snap(vec![1, 2]);
                pages.selected = Some(selected);
                let mut cells = [Space::new().width(100).into(), pad(&kinds)];
                if adaptive {
                    cells.reverse();
                }
                let row = Row::with_children(cells);
                let edge = Length::Fixed(100.0);
                let scroll =
                    Viewport::new(row.into(), edge, edge, skin).bind("pages", Some(&pages));
                let content = match mount {
                    Mount::Offset(x) => {
                        let root = drag_root(scroll.into(), skin);
                        return row![Space::new().width(x), root].into();
                    }
                    Mount::Modal => scroll.into(),
                    Mount::Adaptive => {
                        let branches = [Space::new().into(), scroll.into()];
                        width_switch(branches, 150.0, Length::Shrink)
                    }
                };
                let close = Published::window(WindowCommand::Close);
                drag_root(Modal::new(content, true, close, skin).into(), skin)
            };
            let mut frame = frames();
            let mut size = Size::new(240.0, 240.0);
            let (initial, at) = match mount {
                Mount::Offset(_) => (Mount::Offset(100), Point::new(150.0, 50.0)),
                _ => (mount, Point::new(120.0, 120.0)),
            };
            let root = view(if adaptive { 1 } else { 2 }, initial);
            let start = frame(root, size, &[touch(1, Down, at)], at);
            assert_eq!(start, [pair_write("preview", 0.5, 0.5)]);
            if adaptive {
                size.width = 160.0;
            }
            let finish = frame(view(page, mount), size, &[touch(1, Up, at)], at);
            assert_eq!(finish, [pair_write(end, 0.5, 0.5)]);
        }

        #[kithara::test(timeout(Long))]
        #[case::escape(Some(key_event(Named::Escape, Code::Escape)))]
        #[case::blur(Some(Event::Window(window::Event::Unfocused)))]
        #[case::modal(None)]
        fn cancellation_releases_the_lead_once(#[case] interrupt: Option<Event>) {
            let kinds = pair_kinds();
            let skin = builtin::skin();
            let view = |open| {
                let close = Published::window(WindowCommand::Close);
                let veil = Modal::new(pad(&kinds), open, close, skin);
                drag_root(row![pad(&kinds), veil].into(), skin)
            };
            let mut frame = frames();
            let size = Size::new(100.0, 100.0);
            let at = Point::new(50.0, 50.0);
            let modal = interrupt.is_none();
            let mut events = vec![touch(1, Down, at)];
            let mut trace = Vec::new();
            if let Some(event) = interrupt {
                events.push(event);
            } else {
                trace = frame(view(false), size, &events, at);
                events.clear();
            }
            events.extend([touch(2, Down, at), touch(2, Up, at), touch(1, Up, at)]);
            trace.extend(frame(view(modal), size, &events, at));
            let keys = ["preview", "cancel", "preview", "commit"];
            assert_eq!(trace, keys.map(|key| pair_write(key, 0.5, 0.5)));
        }

        #[kithara::test]
        fn clipped_touch_cannot_start_but_can_finish_a_drag() {
            let kinds = pair_kinds();
            let skin = builtin::skin();
            let scroll =
                Viewport::new(pad(&kinds), Length::Fixed(100.0), Length::Fixed(60.0), skin);
            let mut root = drag_root(scroll.into(), skin);
            let renderer = headless_renderer();
            let size = Size::new(100.0, 100.0);
            let (mut tree, node) = layout_tree(&mut root, &renderer, size);
            let mut send = |phase, point| {
                let event = touch(1, phase, point);
                dispatch(&mut root, &mut tree, &node, &renderer, size, &event, point)
            };
            let hidden = Point::new(50.0, 80.0);
            let visible = Point::new(50.0, 40.0);
            assert_eq!(send(Down, hidden), (vec![], false));
            send(Up, hidden);
            for (phase, at, expected) in [
                (Down, visible, "preview"),
                (Move, hidden, "preview"),
                (Up, hidden, "commit"),
            ] {
                let (messages, captured) = send(phase, at);
                assert!(captured);
                assert!(
                    matches!(messages.as_slice(), [Published::Host(UiEvent::Write { key, .. })] if key == expected)
                );
            }
        }

        #[kithara::test]
        fn only_the_pressed_pad_keeps_keys_until_a_button_takes_focus() {
            let kinds = pair_kinds();
            let skin = builtin::skin();
            let snap = snap(vec![1, 2]);
            let edge = Length::Fixed(100.0);
            let scroll = Viewport::new(pad(&kinds), edge, edge, skin).bind("pages", Some(&snap));
            let row = row![Space::new().width(100), scroll, pad(&kinds)];
            let action = || Published::window(WindowCommand::Minimize);
            let top = button(Space::new()).width(80).height(80).on_press(action());
            let mut root = drag_root(Stack::new().push(row).push(top).into(), skin);
            let renderer = headless_renderer();
            let size = Size::new(300.0, 100.0);
            let (mut tree, node) = layout_tree(&mut root, &renderer, size);
            for x in [150.0, 250.0, 50.0] {
                let at = Point::new(x, 50.0);
                let mut send =
                    |event| dispatch(&mut root, &mut tree, &node, &renderer, size, &event, at);
                send(Event::Mouse(mouse::Event::ButtonPressed(Button::Left)));
                let released = send(Event::Mouse(mouse::Event::ButtonReleased(Button::Left)));
                let space = send(key_event(Named::Space, Code::Space));
                let arrow = send(key_event(Named::ArrowDown, Code::ArrowDown));
                if x == 50.0 {
                    assert_eq!(released.0, [action()]);
                    assert_eq!(space, (vec![], false));
                    assert_eq!(arrow, (vec![], false));
                } else {
                    assert_eq!(space, (vec![], true));
                    assert_eq!(arrow.0, [pair_write("commit", 0.5, 0.75)]);
                }
            }
        }
    }
}
