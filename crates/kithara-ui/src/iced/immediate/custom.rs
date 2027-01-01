use std::{
    any::Any,
    cell::{Cell, RefCell},
};

use iced::{
    Element, Event, Length, Rectangle, Renderer, Size as IcedSize, Theme, Vector,
    advanced::{
        Clipboard, Shell, Widget as IcedWidget,
        layout::{self, Layout, Node},
        renderer,
        widget::{
            Id, Operation, Tree,
            operation::Focusable,
            tree::{State, Tag},
        },
    },
    mouse::Cursor,
    time::Instant as IcedInstant,
    window,
};
use kithara_platform::{sync::Arc, time::Duration};

use crate::{
    draw::{DrawList, DrawListBuilder, Pt, Rect, Transform},
    hosts::{event::press_events, scroll::Window},
    iced::{
        controls::{PaintState, Probe, paint_region, snapped},
        tree::{
            geometry::{Pick, Picked, PressKind},
            press_engine,
        },
    },
    interact::{
        Hit, Input, Outcome, PointerId, PointerInput, PointerOwnership, PointerPhase, PressEvent,
        PressState, iced as iced_interact,
    },
    module::BoundPress,
    render::{
        Published, Skin,
        custom::{CustomKinds, CustomWidget, Repaint, Size2, SizeLimits, TextMeasurer},
    },
};

/// One registered extension drawn straight into an iced canvas.
///
/// The widget owns its state, so callers cannot tell if its picture changed.
/// Each frame rebuilds the list and drops geometry only on change. Retained
/// hosts do the same.
pub(crate) struct Custom<'a> {
    route: &'a str,
    slot_path: &'a str,
    transform: Transform,
    skin: &'a Skin,
    kind: &'a str,
    kinds: Option<&'a CustomKinds>,
}

impl<'a> Custom<'a> {
    pub(crate) const fn new(kind: &'a str, kinds: Option<&'a CustomKinds>, skin: &'a Skin) -> Self {
        Self {
            skin,
            kind,
            kinds,
            route: kind,
            slot_path: kind,
            transform: Transform::IDENTITY,
        }
    }

    pub(crate) const fn posed(
        mut self,
        route: &'a str,
        slot_path: &'a str,
        transform: Transform,
    ) -> Self {
        self.route = route;
        self.slot_path = slot_path;
        self.transform = transform;
        self
    }
}

/// A picture nothing outside the widget can key.
///
/// The probe never holds, so each frame rebuilds the list. `Marks` compares
/// lists so unchanged drawings skip tessellation.
struct Redrawn;

impl Probe for Redrawn {
    type Key = ();

    fn holds(&self, _key: &Self::Key) -> bool {
        false
    }

    fn keep(self) -> Self::Key {}
}

impl Focusable for CustomState {
    fn focus(&mut self) {
        self.focused = true;
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn unfocus(&mut self) {
        self.focused = false;
    }
}

pub(crate) type Retired = Vec<(PointerId, Option<Published>)>;

#[derive(Default)]
struct CustomState {
    route: String,
    slot_path: String,
    holds: Option<PointerInput>,
    press_geometry: (Rectangle, Transform),
    key_release: Option<PointerId>,
    transform: Transform,
    clip: Cell<Option<Rectangle>>,
    focused: bool,
    drawn: Option<IcedInstant>,
    paint: PaintState<()>,
    widget: RefCell<Option<Box<dyn CustomWidget<Action = Published>>>>,
    kind: String,
}

impl CustomState {
    fn new(custom: &Custom<'_>) -> Self {
        let mut state = Self::vacant(custom.route, custom.slot_path, custom.kind);
        *state.widget.get_mut() = custom.kinds.and_then(|kinds| kinds.make(custom.kind));
        if state.widget.get_mut().is_none() {
            tracing::error!(kind = custom.kind, "no registered widget for this kind");
        }
        state
    }

    fn cancel(&mut self, retired: &mut Retired) {
        if let Some(press) = self.holds.take() {
            self.focused = false;
            let action = self.widget.get_mut().as_mut().and_then(|widget| {
                widget
                    .input(
                        Input::Pointer(PointerInput::cancel_every()),
                        Hit::new(None, Rectangle::default().into()),
                    )
                    .value()
            });
            retired.push((press.id, action));
        }
    }

    fn redraw(&mut self, now: IcedInstant, shell: &mut Shell<'_, Published>) {
        let elapsed = self.drawn.replace(now).map(|last| now.duration_since(last));
        let asked = self.repaint();
        if let Some(elapsed) = elapsed
            && let Some(published) = self
                .widget
                .get_mut()
                .as_mut()
                .and_then(|widget| widget.frame(elapsed))
        {
            shell.publish(published);
        }
        if asked != Repaint::None || self.repaint() == Repaint::Continuous {
            shell.request_redraw();
        }
    }

    fn repaint(&self) -> Repaint {
        self.widget
            .borrow()
            .as_deref()
            .map_or(Repaint::None, CustomWidget::repaint)
    }

    fn vacant(route: &str, slot_path: &str, kind: &str) -> Self {
        Self {
            route: route.to_owned(),
            slot_path: slot_path.to_owned(),
            kind: kind.to_owned(),
            ..Self::default()
        }
    }
}

impl Custom<'_> {
    fn dispatch(
        &self,
        state: &mut CustomState,
        input: Input<'_>,
        hit: Hit,
        bounds: Rectangle,
        viewport: &Rectangle,
        captured: bool,
    ) -> Option<Outcome<Published>> {
        let widget = state.widget.get_mut().as_mut()?;
        match input {
            Input::Pointer(p) if state.holds.is_some_and(|press| !press.owns(p)) => return None,
            Input::Pointer(pointer) if pointer.phase == PointerPhase::Down => {
                if captured {
                    return None;
                }
                let admitted = pointer
                    .at
                    .is_some_and(|point| viewport.contains(point.into()))
                    && bounds.intersects(viewport)
                    && widget.hit_test(hit);
                if pointer.presses_primary() {
                    state.focused = admitted;
                }
                if !admitted {
                    return None;
                }
            }
            Input::Pointer(pointer) if pointer == PointerInput::cancel_every() => {
                state.focused = false;
            }
            Input::KeyPressed { .. } | Input::KeyReleased { .. } => {
                let clip = state.clip.take().unwrap_or(*viewport);
                if state.focused && state.holds.is_none() {
                    state.focused = bounds.intersects(viewport)
                        && self.posed_bounds(snapped(bounds)).intersects(&clip);
                }
                if !state.focused {
                    return None;
                }
            }
            _ => {}
        }
        Some(widget.input(input, hit))
    }

    fn hit(&self, layout: Layout<'_>, input: Input<'_>, cursor: Cursor) -> Hit {
        let bounds = snapped(layout.bounds());
        let at = match input {
            Input::Pointer(pointer) => pointer.at,
            Input::Wheel(_) => cursor.position().map(Into::into),
            _ => None,
        };
        let local = at.and_then(|point| {
            self.transform.unapply(Pt {
                x: point.x - bounds.x,
                y: point.y - bounds.y,
            })
        });
        Hit::new(
            local,
            Rect {
                x: 0.0,
                y: 0.0,
                w: bounds.width,
                h: bounds.height,
            },
        )
    }

    fn list(&self, state: &CustomState, bounds: Rect) -> DrawList {
        let mut list = DrawListBuilder::default();
        state
            .paint
            .shaped(self.skin.text_resources.as_ref(), |text| {
                if let Some(widget) = state.widget.borrow_mut().as_mut() {
                    list.transformed(self.transform, |list| {
                        widget.paint(
                            list,
                            &mut TextMeasurer::new(text),
                            bounds,
                            self.skin.custom(&state.kind),
                        );
                    });
                }
            });
        list.finish()
    }

    fn posed_bounds(&self, bounds: Rectangle) -> Rectangle {
        let span = |a: f32, b: f32| {
            let (x, y) = (a * bounds.width, b * bounds.height);
            (x.min(0.0) + y.min(0.0), x.abs() + y.abs())
        };
        let (left, width) = span(self.transform.xx, self.transform.xy);
        let (top, height) = span(self.transform.yx, self.transform.yy);
        Rectangle {
            x: bounds.x + self.transform.dx + left,
            y: bounds.y + self.transform.dy + top,
            width,
            height,
        }
    }

    fn state_for<'s>(&self, tree: &'s mut Tree) -> &'s mut CustomState {
        let state = tree.state.downcast_mut::<CustomState>();
        if state.kind != self.kind || state.route != self.route || state.slot_path != self.slot_path
        {
            *state = CustomState::new(self);
        }
        state
    }
}

impl IcedWidget<Published, Theme, Renderer> for Custom<'_> {
    fn diff(&self, tree: &mut Tree) {
        self.state_for(tree);
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let state = tree.state.downcast_ref::<CustomState>();
        if bounds.width < 1.0 || bounds.height < 1.0 || !bounds.intersects(viewport) {
            return;
        }
        let bounds = snapped(bounds);
        state.paint.mark(Redrawn, || {
            self.list(state, Rectangle::with_size(bounds.size()).into())
        });
        let clip = state
            .clip
            .take()
            .map(|area| area - Vector::new(bounds.x, bounds.y));
        state.paint.replay(
            renderer,
            bounds,
            |list| {
                let region = paint_region(self.transform, bounds.size(), list);
                clip.map_or(region, |clip| {
                    region.intersection(&clip).unwrap_or_default()
                })
            },
            self.skin.text_resources.as_ref(),
        );
    }

    fn layout(&mut self, tree: &mut Tree, _renderer: &Renderer, limits: &layout::Limits) -> Node {
        let resources = self.skin.text_resources.as_ref();
        let state = self.state_for(tree);
        if state.widget.get_mut().is_none() {
            *state = CustomState::new(self);
        }
        state.transform = self.transform;
        state.clip.set(None);
        let asked = SizeLimits::new(
            Size2::new(limits.min().width, limits.min().height),
            Size2::new(limits.max().width, limits.max().height),
        );
        let intrinsic = state.paint.shaped(resources, |text| {
            state
                .widget
                .borrow_mut()
                .as_mut()
                .map_or_else(Size2::default, |widget| {
                    widget.measure(&mut TextMeasurer::new(text), asked)
                })
        });
        Node::new(limits.resolve(
            Length::Fill,
            Length::Fill,
            IcedSize::new(intrinsic.w, intrinsic.h),
        ))
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if let Some(probe) = Pick::request(operation, layout.bounds()) {
            let state = tree.state.downcast_ref::<CustomState>();
            let hit = self.hit(layout, Input::Pointer(probe.pointer), probe.cursor());
            let widget = state.widget.borrow();
            let eligible = state.holds.is_none()
                && probe.cursor().is_over(probe.clip)
                && hit.at().is_some()
                && widget.as_ref().is_some_and(|widget| widget.hit_test(hit));
            if eligible {
                Pick::report(
                    operation,
                    layout.bounds(),
                    Picked::control(self.route, PressKind::Custom),
                );
            } else {
                Pick::miss(operation, layout.bounds(), self.route);
            }
            return;
        }
        let bounds = snapped(layout.bounds());
        let posed = self.posed_bounds(bounds);
        let state = self.state_for(tree);
        if state.holds.is_some() || state.key_release.is_some() {
            operation.custom(None, bounds, state);
        }
        let Some(axes) = state
            .widget
            .get_mut()
            .as_ref()
            .and_then(|widget| widget.axes())
        else {
            operation.focusable(None, posed, state);
            operation.custom(None, posed, &mut state.holds);
            return;
        };
        let focused = state.focused;
        let mut selected = None;
        let mut focused_id = None;
        for mut axis in axes {
            let id = Id::from(format!("{}/{:?}", self.route, axis.axis));
            state.focused = focused && axis.focused;
            operation.focusable(Some(&id), posed, state);
            axis.focused = state.focused;
            operation.custom(Some(&id), posed, &mut axis);
            if axis.focused {
                selected = Some(axis.axis);
                focused_id = Some(id);
            }
        }
        state.focused = selected.is_some();
        if let Some(axis) = selected
            && let Some(widget) = state.widget.get_mut().as_mut()
        {
            widget.focus_axis(axis);
        }
        operation.custom(focused_id.as_ref(), posed, &mut state.holds);
    }

    fn size(&self) -> IcedSize<Length> {
        IcedSize::new(Length::Fill, Length::Fill)
    }

    fn state(&self) -> State {
        State::new(CustomState::new(self))
    }

    fn tag(&self) -> Tag {
        Tag::of::<CustomState>()
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
        viewport: &Rectangle,
    ) {
        let state = self.state_for(tree);
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            state.redraw(*now, shell);
            return;
        }
        let Some(mut input) = iced_interact::input_at(event, cursor) else {
            return;
        };
        if !self.transform.is_invertible() {
            input = Input::Pointer(PointerInput::cancel_every());
        }
        let hit = self.hit(layout, input, cursor);
        let taken = shell.is_event_captured();
        let bounds = layout.bounds();
        let Some(outcome) = self.dispatch(state, input, hit, bounds, viewport, taken) else {
            return;
        };
        if outcome.ownership() == PointerOwnership::Release {
            if matches!(input, Input::KeyPressed { .. }) {
                state.key_release = state.holds.map(|press| press.id);
            }
            state.holds = None;
        } else if let Input::Pointer(pointer) = input {
            match pointer.phase {
                PointerPhase::Down if outcome.ownership() == PointerOwnership::Claim => {
                    state.holds = Some(pointer);
                    state.press_geometry = (snapped(bounds), self.transform);
                }
                PointerPhase::Up | PointerPhase::DoubleClick | PointerPhase::Cancel => {
                    state.holds = None;
                }
                _ => {}
            }
        }
        let captured = outcome.is_captured();
        if let Some(published) = outcome.value() {
            shell.publish(published);
        }
        if captured {
            shell.request_redraw();
            if !matches!(input, Input::Pointer(p) if p.phase == PointerPhase::Cancel) {
                shell.capture_event();
            }
        }
        if state.repaint() != Repaint::None {
            shell.request_redraw();
        }
    }
}

fn visit<'a>(
    tree: &'a mut Tree,
    windows: &mut Vec<&'a Window>,
    apply: &mut impl FnMut(&mut Tree, &[&Window]),
) {
    apply(tree, windows);
    let depth = windows.len();
    windows
        .extend(super::viewport::window(tree.tag, &tree.state).filter(|window| window.snapping()));
    for child in crate::iced::tree::visible_children(tree.tag, &tree.state, &mut tree.children) {
        visit(child, windows, apply);
    }
    windows.truncate(depth);
}

pub(crate) fn reconcile_captures(
    tree: &mut Tree,
    child: &Element<'_, Published>,
    now: Duration,
    replaced: bool,
    due: &mut Vec<(String, PressEvent)>,
) -> Retired {
    type Slots = Vec<(String, u64)>;
    let slots = |windows: &[&Window], path: &str| -> Slots {
        windows
            .iter()
            .filter_map(|window| window.slot_identity(path))
            .collect()
    };
    let mut active: Vec<(Slots, CustomState)> = Vec::new();
    let mut presses: Vec<(Slots, String, BoundPress, PressState)> = Vec::new();
    visit(tree, &mut Vec::new(), &mut |node, windows| {
        if let Some(engine) = press_engine(node) {
            engine.set_press_time(now);
            for c in &mut engine.components {
                if replaced {
                    c.cancel_scalar();
                }
                if let Some((path, t)) = c.timed_mut()
                    && (t.state.is_pressed() || t.state.next_deadline().is_some())
                {
                    t.state
                        .drain_before(&t.policy, now, |e| due.push((path.to_owned(), e)));
                    let state = std::mem::take(&mut t.state);
                    presses.push((
                        slots(windows, path),
                        path.to_owned(),
                        Arc::clone(&t.policy),
                        state,
                    ));
                }
            }
        }
        if node.tag != Tag::of::<CustomState>() {
            return;
        }
        let state = node.state.downcast_mut::<CustomState>();
        if state.holds.is_some() {
            let keys = slots(windows, &state.slot_path);
            let vacant = CustomState::vacant(&state.route, &state.slot_path, &state.kind);
            active.push((keys, std::mem::replace(state, vacant)));
        }
    });
    tree.diff(child.as_widget());
    let mut retired = Retired::new();
    if !active.is_empty() || !presses.is_empty() {
        visit(tree, &mut Vec::new(), &mut |node, windows| {
            if let Some(engine) = press_engine(node) {
                engine.set_press_time(now);
                for c in &mut engine.components {
                    if let Some((key, t)) = c.timed_mut()
                        && let Some(index) = presses.iter().position(|(keys, path, policy, ..)| {
                            path == key
                                && *keys == slots(windows, key)
                                && Arc::ptr_eq(&t.policy, policy)
                        })
                    {
                        t.state = presses.swap_remove(index).3;
                    }
                }
            }
            if node.tag != Tag::of::<CustomState>() {
                return;
            }
            let state = node.state.downcast_mut::<CustomState>();
            if let Some(index) = active.iter().position(|(keys, old)| {
                old.kind == state.kind
                    && old.route == state.route
                    && old.slot_path == state.slot_path
                    && (windows.iter().any(|window| window.empty())
                        || *keys == slots(windows, &state.slot_path))
            }) {
                *state = active.swap_remove(index).1;
            }
        });
        for (_, path, _, mut state) in presses {
            state.retire(now, |event| {
                press_events(path.clone(), event, |action| {
                    retired.push((event.contact, Some(action)));
                });
            });
        }
        for (_, mut lost) in active {
            lost.cancel(&mut retired);
        }
    }
    retired
}

#[derive(Default)]
pub(crate) struct Release(pub(crate) Retired);

impl Operation for Release {
    fn custom(&mut self, _: Option<&Id>, bounds: Rectangle, state: &mut dyn Any) {
        if let Some(state) = state.downcast_mut::<CustomState>() {
            if let Some(id) = state.key_release.take() {
                self.0.push((id, None));
            }
            if state.press_geometry != (bounds, state.transform) {
                state.cancel(&mut self.0);
            }
        } else if let Some(retired) = state.downcast_mut::<Retired>() {
            self.0.append(retired);
        }
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
}

pub(crate) fn blur_custom(tree: &mut Tree) {
    if tree.tag == Tag::of::<CustomState>() {
        let state = tree.state.downcast_mut::<CustomState>();
        if state.holds.is_none() {
            state.unfocus();
        }
    }
}

pub(crate) fn cancel_captures(tree: &mut Tree, retired: &mut Retired) {
    visit(tree, &mut Vec::new(), &mut |node, _| {
        if node.tag == Tag::of::<CustomState>() {
            node.state.downcast_mut::<CustomState>().cancel(retired);
        }
        if let Some(engine) = press_engine(node) {
            engine.retire_presses();
            for (key, event) in engine.take_presses() {
                press_events(key, event, |action| {
                    retired.push((event.contact, Some(action)));
                });
            }
        }
    });
}

pub(crate) fn overflows(tree: &Tree, clip: Option<Rectangle>) -> bool {
    if super::viewport_window(tree).is_some() {
        return false;
    }
    if tree.tag == Tag::of::<CustomState>() {
        let state = tree.state.downcast_ref::<CustomState>();
        if clip.is_some() {
            state.clip.set(state.clip.get().or(clip));
        }
        return !state.transform.is_identity();
    }
    let mut overflow = false;
    for child in &tree.children {
        overflow |= overflows(child, clip);
        if overflow && clip.is_none() {
            break;
        }
    }
    overflow
}

pub(crate) fn input_viewport(
    tree: &Tree,
    bounds: Rectangle,
    viewport: Rectangle,
    input: Option<Input<'_>>,
) -> Rectangle {
    if let Some(Input::KeyPressed { .. } | Input::KeyReleased { .. }) = input {
        return draw_viewport(tree, bounds, &viewport).unwrap_or(viewport);
    }
    if let Some(Input::Pointer(pointer)) = input
        && pointer.phase == PointerPhase::Down
        && pointer.at.is_some_and(|at| viewport.contains(at.into()))
    {
        return traversal(tree, bounds, &viewport, None).unwrap_or(viewport);
    }
    viewport
}

pub(crate) fn draw_viewport(
    tree: &Tree,
    bounds: Rectangle,
    viewport: &Rectangle,
) -> Option<Rectangle> {
    traversal(tree, bounds, viewport, Some(*viewport))
}

fn traversal(
    tree: &Tree,
    bounds: Rectangle,
    viewport: &Rectangle,
    clip: Option<Rectangle>,
) -> Option<Rectangle> {
    if viewport.width <= 0.0 || viewport.height <= 0.0 {
        None
    } else if bounds.intersects(viewport) {
        Some(*viewport)
    } else {
        overflows(tree, clip).then(|| viewport.union(&bounds))
    }
}

pub(crate) fn captured(tree: &Tree) -> bool {
    (tree.tag == Tag::of::<CustomState>()
        && tree.state.downcast_ref::<CustomState>().holds.is_some())
        || tree.children.iter().any(captured)
}

impl<'a> From<Custom<'a>> for Element<'a, Published> {
    fn from(custom: Custom<'a>) -> Self {
        Self::new(custom)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use iced::{
        Pixels, Point, Size,
        advanced::{
            clipboard,
            layout::{Layout, Limits},
            widget::Tree,
        },
        keyboard::key::Named,
        mouse::Button,
    };
    use iced_renderer::fallback::Renderer as FallbackRenderer;
    use iced_tiny_skia::Renderer as TinySkiaRenderer;
    use kithara_platform::time::Duration;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        builtin,
        draw::{DrawCmd, Geom, Rgba},
        iced::{
            fonts::SANS,
            testing::{Readings, key, pair_kinds, pair_write, sized_pair, touch},
        },
        ids::SourceUri,
        interact::{Hit, Input, Outcome, PointerOwnership, PointerPhase},
        render::{
            CustomSkin, UiEvent, WindowCommand,
            custom::{Axis, CustomWidget},
        },
        skin::parse_skin_over,
    };

    mod consts {
        use super::Size;

        pub(super) const KIND: &str = "press-extension";
        pub(super) const VIEWPORT: Size = Size {
            width: 200.0,
            height: 120.0,
        };
    }

    /// An extension that answers a press with its own action and asks for the
    /// frame schedule the test names.
    struct PressExtension(Repaint);

    impl CustomWidget for PressExtension {
        type Action = ();

        fn hit_test(&self, hit: Hit) -> bool {
            hit.inside().is_some_and(|point| point.x < 20.0)
        }

        fn input(&mut self, input: Input<'_>, hit: Hit) -> Outcome<Self::Action> {
            let Input::Pointer(pointer) = input else {
                return Outcome::IGNORED;
            };
            if pointer.phase == PointerPhase::Down && hit.over() {
                return Outcome::set(()).with_ownership(PointerOwnership::Claim);
            }
            Outcome::IGNORED
        }

        fn measure(&mut self, _text: &mut TextMeasurer<'_>, _limits: SizeLimits) -> Size2 {
            Size2::new(40.0, 40.0)
        }

        fn paint(
            &mut self,
            list: &mut DrawListBuilder,
            _text: &mut TextMeasurer<'_>,
            bounds: Rect,
            skin: &CustomSkin,
        ) {
            list.fill_rect(
                bounds,
                skin.color("ink").unwrap_or(Rgba {
                    a: 1.0,
                    b: 1.0,
                    g: 1.0,
                    r: 1.0,
                }),
            );
        }

        fn repaint(&self) -> Repaint {
            self.0
        }
    }

    fn kinds(repaint: Repaint) -> CustomKinds {
        press_kinds(consts::KIND, repaint)
    }

    pub(in crate::iced) fn press_kinds(kind: &str, repaint: Repaint) -> CustomKinds {
        CustomKinds::default().with(
            kind,
            move || PressExtension(repaint),
            |()| UiEvent::Window(WindowCommand::Minimize),
        )
    }

    fn renderer() -> Renderer {
        FallbackRenderer::Secondary(TinySkiaRenderer::new(SANS, Pixels(14.0)))
    }

    /// A skin dressing the extension this host mounts in one named colour.
    fn dressed(ink: &str) -> Skin {
        let origin = SourceUri("skins/dressed.kskin.ron".to_owned());
        let text = format!(
            r#"(schema: "kithara.skin", version: 1, id: "dressed",
                custom: {{ "{kind}": {{ "ink": Color("{ink}") }} }})"#,
            kind = consts::KIND,
        );
        let document =
            parse_skin_over(builtin::skin_doc(), &text, &origin).expect("the patch parses");
        Skin::resolve(document, builtin::text_doc(), &origin, &builtin::resolver())
            .expect("the dressed document resolves")
    }

    /// What the mounted extension draws under one skin.
    fn drawn(skin: &Skin) -> DrawList {
        let kinds = kinds(Repaint::None);
        let custom = Custom::new(consts::KIND, Some(&kinds), skin);
        let state = CustomState::new(&custom);
        custom.list(
            &state,
            Rect {
                h: consts::VIEWPORT.height,
                w: consts::VIEWPORT.width,
                x: 0.0,
                y: 0.0,
            },
        )
    }

    /// The skin reaches the extension every frame rather than at its making,
    /// so a host that changed skins draws the extension in the new one.
    #[kithara::test]
    fn the_extension_is_drawn_in_what_the_skin_dresses_its_kind_in() {
        assert_ne!(
            drawn(&dressed("#ff0000")),
            drawn(&dressed("#0000ff")),
            "the two skins dress this kind in two colours, so an extension drawing the same list              under both is reading neither"
        );
    }

    /// One press delivered to a mounted extension, with what the host published
    /// and whether it kept the event to itself.
    fn press(kinds: &CustomKinds) -> (Vec<Published>, bool) {
        deliver(
            kinds,
            &Event::Mouse(iced::mouse::Event::ButtonPressed(Button::Left)),
            Cursor::Available(Point::new(10.0, 10.0)),
        )
    }

    #[kithara::test]
    fn unavailable_cursor_does_not_hide_touch() {
        let (events, captured) = deliver(
            &kinds(Repaint::None),
            &touch(1, PointerPhase::Down, Point::new(10.0, 10.0)),
            Cursor::Unavailable,
        );
        assert!(captured);
        assert_eq!(events, [Published::window(WindowCommand::Minimize)]);
    }

    fn deliver(kinds: &CustomKinds, event: &Event, cursor: Cursor) -> (Vec<Published>, bool) {
        let mut element: Element<'_, Published> =
            Custom::new(consts::KIND, Some(kinds), builtin::skin()).into();
        let renderer = renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, consts::VIEWPORT),
        );
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            event,
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(consts::VIEWPORT),
        );
        let captured = shell.is_event_captured();
        drop(shell);
        (messages, captured)
    }

    /// The frame schedule the host asked for after one delivered animation
    /// frame.
    fn after_a_frame(kinds: &CustomKinds) -> window::RedrawRequest {
        let mut element: Element<'_, Published> =
            Custom::new(consts::KIND, Some(kinds), builtin::skin()).into();
        let renderer = renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, consts::VIEWPORT),
        );
        let mut clipboard = clipboard::Null;
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Window(window::Event::RedrawRequested(
                IcedInstant::now() + Duration::from_millis(16),
            )),
            Layout::new(&node),
            Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut shell,
            &Rectangle::with_size(consts::VIEWPORT),
        );
        let asked = shell.redraw_request();
        drop(shell);
        asked
    }

    #[kithara::test(timeout(Long))]
    fn a_press_leaves_as_the_event_the_registry_maps_it_to() {
        let (messages, _) = press(&kinds(Repaint::None));

        assert_eq!(messages, [Published::window(WindowCommand::Minimize)]);
    }

    #[kithara::test]
    fn a_claimed_press_does_not_reach_the_rest_of_the_tree() {
        let (_, captured) = press(&kinds(Repaint::None));

        assert!(captured);
    }

    #[kithara::test]
    fn a_continuous_extension_keeps_the_loop_awake() {
        assert_eq!(
            after_a_frame(&kinds(Repaint::Continuous)),
            window::RedrawRequest::NextFrame,
        );
    }

    #[kithara::test(timeout(Long))]
    fn an_extension_that_asks_for_nothing_lets_the_loop_sleep() {
        assert_ne!(
            after_a_frame(&kinds(Repaint::None)),
            window::RedrawRequest::NextFrame,
        );
    }

    #[kithara::test]
    fn custom_hit_test_can_decline_a_press_inside_the_layout() {
        let event = Event::Mouse(iced::mouse::Event::ButtonPressed(Button::Left));
        let result = deliver(
            &kinds(Repaint::None),
            &event,
            Cursor::Available(Point::new(30.0, 10.0)),
        );
        assert_eq!(result, (Vec::new(), false));
    }

    #[kithara::test(timeout(Long))]
    fn transformed_touch_paints_and_steps_only_the_focused_pair() {
        let kinds = sized_pair(Size2::new(200.0, 120.0), ["Width", "Height"]);
        let renderer = renderer();
        let pose = Transform::scale(Pt { x: 0.5, y: 0.5 })
            .then(Transform::translate(Pt { x: 20.0, y: 10.0 }));
        let mut mounted = [("one", 0.0), ("two", 200.0)].map(|(name, x)| {
            let mut custom =
                Custom::new("pair", Some(&kinds), builtin::skin()).posed(name, name, pose);
            let mut tree = Tree::new(&custom as &dyn IcedWidget<Published, Theme, Renderer>);
            let limits = Limits::new(Size::ZERO, consts::VIEWPORT);
            let mut node = custom.layout(&mut tree, &renderer, &limits);
            node.move_to_mut(Point::new(x, 0.0));
            (custom, tree, node)
        });
        let mut messages = Vec::new();
        let start = Point::new(270.0, 40.0);
        let mut pictures = Vec::new();
        let outside = Point::new(500.0, 200.0);
        for (event, values, second) in [
            (touch(1, PointerPhase::Down, start), [0.5; 2], false),
            (touch(1, PointerPhase::Move, outside), [1.0; 2], false),
            (touch(1, PointerPhase::Up, outside), [1.0; 2], false),
            (key(Named::Space), [1.0; 2], true),
            (key(Named::ArrowUp), [1.0, 0.75], true),
            (touch(1, PointerPhase::Down, start), [0.5; 2], true),
            (key(Named::Escape), [1.0, 0.75], true),
        ] {
            for (custom, tree, node) in &mut mounted {
                custom.update(
                    tree,
                    &event,
                    Layout::new(node),
                    Cursor::Unavailable,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &Rectangle::with_size(Size::new(400.0, 120.0)),
                );
            }
            let (custom, tree, node) = &mut mounted[1];
            let mut readings = Readings::default();
            custom.operate(tree, Layout::new(node), &renderer, &mut readings);
            let axes = readings.0.iter().map(|axis| (axis.value, axis.focused));
            assert!(axes.eq([(values[0], !second), (values[1], second)]));
            let state = tree.state.downcast_mut::<CustomState>();
            assert_eq!(state.repaint(), Repaint::NextFrame);
            pictures.push(custom.list(state, Rectangle::with_size(consts::VIEWPORT).into()));
            let commands = pictures.last().expect("picture").commands();
            let mut fills = commands.iter().rev().map(|command| match command {
                DrawCmd::Fill { geom, .. } => geom,
                _ => panic!("marker fill"),
            });
            let Some(Geom::Rect(mark)) = fills.next() else {
                panic!("mark")
            };
            let Some(Geom::RoundedRect { rect, .. }) = fills.next() else {
                panic!("handle")
            };
            let x = 25.0 + 90.0 * values[0];
            let y = 15.0 + 50.0 * values[1];
            let centered = |w, h| Rect {
                x: x - w * 0.5,
                y: y - h * 0.5,
                w,
                h,
            };
            assert_eq!(*rect, centered(5.0, 5.0));
            let (w, h) = if second { (1.0, 3.0) } else { (3.0, 1.0) };
            assert_eq!(*mark, centered(w, h));
            let now = IcedInstant::now();
            state.drawn.get_or_insert(now);
            state.redraw(now, &mut Shell::new(&mut messages));
            let mut idle = Shell::new(&mut messages);
            state.redraw(now, &mut idle);
            assert_ne!(idle.redraw_request(), window::RedrawRequest::NextFrame);
            assert_eq!(state.repaint(), Repaint::None);
        }
        assert_ne!(pictures[0], pictures[1]);
        assert_eq!(pictures[1], pictures[2]);
        assert_ne!(pictures[2], pictures[3]);
        assert_ne!(pictures[3], pictures[4]);
        assert_ne!(pictures[4], pictures[5]);
        assert_eq!(pictures[4], pictures[6]);
        let mut readings = Readings::default();
        for (custom, tree, node) in &mut mounted {
            custom.operate(tree, Layout::new(node), &renderer, &mut readings);
        }
        assert_eq!(readings.0.len(), 4);
        let focused: Vec<_> = readings.0.iter().filter(|axis| axis.focused).collect();
        assert_eq!(focused.len(), 1);
        let axis = focused[0];
        assert_eq!(
            (axis.axis, axis.name, axis.value, axis.step),
            (Axis::Second, "Height", 0.75, 0.25)
        );
        let expected = [
            pair_write("preview", 0.5, 0.5),
            pair_write("preview", 1.0, 1.0),
            pair_write("commit", 1.0, 1.0),
            pair_write("commit", 1.0, 0.75),
            pair_write("preview", 0.5, 0.5),
            pair_write("cancel", 1.0, 0.75),
        ];
        assert_eq!(messages, expected);
    }

    #[kithara::test]
    fn translated_custom_ink_and_focus_extend_past_the_layout_box() {
        let kinds = pair_kinds();
        let renderer = renderer();
        let pose = Transform::translate(Pt { x: 120.0, y: -30.0 });
        let mut custom =
            Custom::new("pair", Some(&kinds), builtin::skin()).posed("pair", "pair", pose);
        let mut tree = Tree::new(&custom as &dyn IcedWidget<Published, Theme, Renderer>);
        let size = Size::new(100.0, 100.0);
        let node = custom.layout(&mut tree, &renderer, &Limits::new(Size::ZERO, size));
        let state = tree.state.downcast_ref::<CustomState>();
        let list = custom.list(state, Rectangle::with_size(node.size()).into());
        let clip = paint_region(pose, node.size(), &list);
        assert!(clip.contains(Point::new(170.0, 20.0)));
        assert!(clip.y < 0.0);
        let mut bounds = Readings::default();
        custom.operate(&mut tree, Layout::new(&node), &renderer, &mut bounds);
        let expected = Rectangle::new(Point::new(120.0, -30.0), size);
        assert_eq!(bounds.1, [expected; 2]);
    }
}
