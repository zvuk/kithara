use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

use kithara_platform::time::{Duration, Instant};
use masonry::{
    app::RenderRoot,
    core::{EventCtx, PointerButton, PointerEvent, WidgetId},
    kurbo::{Affine, Rect as MasonryRect},
    ui_events::pointer::{PointerInfo, PointerType},
};
use num_traits::cast::AsPrimitive;

use super::{
    built::{NodeBox, Within},
    custom::HostAction,
    node::Node,
};
use crate::{
    atoms::table::face::Drawn,
    draw::{Pt, Rect, Rgba},
    engine::{Descriptor, Engine, PickerSnapshot, Target, TextInputSnapshot, component::Timed},
    hosts::{
        drag::Carried,
        hosted::{HostedControlPlan, SearchPlan, TablePlan, TreePlan},
        picker::{Menu, raise_menu},
    },
    interact::{
        CursorShape, Input, Outcome, PointerInput, PointerPhase,
        masonry::{pointer_button, portable_pointer_id, portable_scroll},
    },
    masonry::{
        event::engine_value,
        hosted::{MasonryHostedState, SearchProjection, TableProjection, TreeProjection},
        paint::tree::Drawn as TreeDrawn,
        widgets::draw_rect,
    },
    render::{Published, document::Ctx, presentation::Recording},
};

#[derive(Clone, Copy)]
pub(crate) struct PointerLocation {
    pub(crate) at: Pt,
    pub(crate) owner: Option<WidgetId>,
}

impl PointerLocation {
    fn local(self, target: &NodeBox) -> Option<Pt> {
        target.point(self.over(target.node)?)
    }

    pub(crate) fn over(self, node: WidgetId) -> Option<Pt> {
        (self.owner == Some(node)).then_some(self.at)
    }
}

pub(crate) type SharedPointer = Rc<Cell<Option<PointerLocation>>>;
type DrawnMenu = (Rect, Affine, Option<usize>);

/// One control an engine drives: what it is and where it sits.
///
/// The box is a carrier, not a source of truth. The tree owns node
/// positions, and the root fills the box after every event.
pub(crate) struct EngineTarget {
    pub(crate) recording: Option<Recording>,
    blocked: Cell<bool>,
    pub(crate) parent: Option<String>,
    pub(crate) plan: HostedControlPlan<MasonryHostedState>,
    /// The box of the widget that draws this control. It matches the engine
    /// node only for self-hosted controls. A module owns one engine above all
    /// its controls, and Masonry paints only the widget that requested paint.
    pub(crate) stood: Rc<NodeBox>,
}

impl EngineTarget {
    pub(crate) const fn new(
        stood: Rc<NodeBox>,
        plan: HostedControlPlan<MasonryHostedState>,
    ) -> Self {
        Self {
            plan,
            stood,
            parent: None,
            recording: None,
            blocked: Cell::new(false),
        }
    }

    fn local_menu_room(&self, room: Option<MasonryRect>) -> Option<Rect> {
        let room = room?;
        let map = self.stood.map.get();
        map.determinant()
            .is_normal()
            .then(|| draw_rect(map.inverse().transform_rect_bbox(room)))
    }

    fn open_menu(&self, engine: &Engine) -> Option<(Menu<'_>, PickerSnapshot)> {
        let menu = self.plan.menu()?;
        engine
            .picker_snapshot(menu.path)
            .filter(|snapshot| snapshot.open)
            .map(|snapshot| (menu, snapshot))
    }

    fn picker(&self, engine: &Engine, room: Option<MasonryRect>) -> Option<OpenPicker<'_>> {
        let (menu, snapshot) = self.open_menu(engine)?;
        let anchor = part(engine, self, menu.path)?;
        let shape = menu.look.shape;
        (!self.stood.local.get().is_zero_area()).then(|| OpenPicker {
            bounds: shape.bounds(anchor, menu.items.len(), self.local_menu_room(room)),
            anchor,
            node: &self.stood,
            highlighted: snapshot.highlighted,
            menu,
        })
    }
}

/// The face one control an engine drives shows right now.
///
/// The host reads faces from the engine instead of caching them. That
/// tells whether an event changed a control's look. Controls without an
/// engine face show their mount value and repaint on re-read.
#[derive(PartialEq)]
enum Face {
    Table(Option<Drawn>),
    Tree(Option<TreeDrawn>),
    Search(Option<TextInputSnapshot>),
    Picker(Option<PickerSnapshot>),
    Pressed(bool),
    Unread,
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct HostedEngine {
    /// The layer that draws this engine's open menu and its dirty flag.
    /// The layer sits outside this engine's tree, so nothing below marks
    /// it. The root checks this flag after each event and repaints it.
    menu: Cell<Option<WidgetId>>,
    /// Where that layer drew the menu last, and the option it marked.
    menu_drawn: Cell<Option<DrawnMenu>>,
    /// The box of that layer, which the menu keeps inside.
    menu_room: Cell<Option<MasonryRect>>,
    menu_changed: Cell<bool>,
    outlined: Cell<Option<MasonryRect>>,
    focus_color: Rgba,
    engine: Rc<RefCell<Engine>>,
    map_event: Rc<dyn Fn(Published) -> HostAction>,
    pointer: SharedPointer,
    /// What draws each table, tree and search face from the engine.
    _projections: Vec<Rc<EngineProjection>>,
    targets: Vec<Within<EngineTarget>>,
    #[field(get(copy), vis = "pub(crate)")]
    owner: WidgetId,
    #[field(get(copy), vis = "pub(crate)", rename = "accepts_text_input")]
    text_input: bool,
}

fn descriptors<'a>(targets: impl Iterator<Item = &'a EngineTarget>) -> Vec<Descriptor> {
    let mut plans = Vec::with_capacity(targets.size_hint().0);
    for target in targets {
        target.plan.append_descriptors(&mut plans);
    }
    plans
}

impl HostedEngine {
    pub(crate) fn new(
        owner: WidgetId,
        targets: Vec<Within<EngineTarget>>,
        map_event: Rc<dyn Fn(Published) -> HostAction>,
        focus_color: Rgba,
    ) -> Rc<Self> {
        let text_input = targets.iter().any(|target| {
            matches!(
                target.item.plan,
                HostedControlPlan::Tree(_) | HostedControlPlan::Search(_)
            )
        });
        let mut engine = Engine::default();
        engine.reconcile(descriptors(targets.iter().map(|target| &target.item)));
        let engine = Rc::new(RefCell::new(engine));
        let pointer = Rc::new(Cell::new(None));
        Rc::new_cyclic(|host| {
            let projections = targets
                .iter()
                .filter_map(|target| {
                    let projection = Rc::new(EngineProjection {
                        stood: Rc::clone(&target.item.stood),
                        engine: Rc::clone(&engine),
                        host: host.clone(),
                        pointer: Rc::clone(&pointer),
                    });
                    let bound: Weak<EngineProjection> = Rc::downgrade(&projection);
                    match &target.item.plan {
                        HostedControlPlan::Table(plan) => plan.bind_projection(bound),
                        HostedControlPlan::Tree(plan) => plan.bind_projection(bound),
                        HostedControlPlan::Search(plan) => plan.bind_projection(bound),
                        _ => return None,
                    }
                    Some(projection)
                })
                .collect();
            Self {
                map_event,
                owner,
                targets,
                text_input,
                focus_color,
                engine: Rc::clone(&engine),
                outlined: Cell::new(None),
                menu: Cell::new(None),
                menu_drawn: Cell::new(None),
                menu_room: Cell::new(None),
                menu_changed: Cell::new(false),
                pointer: Rc::clone(&pointer),
                _projections: projections,
            }
        })
    }

    pub(crate) fn action(&self, event: Published) -> HostAction {
        (self.map_event)(event)
    }

    fn activation(&self) -> Option<&str> {
        let target = &self.targets.first()?.item;
        let HostedControlPlan::Activation { path, .. } = &target.plan else {
            return None;
        };
        (target.stood.node == self.owner).then_some(path)
    }

    fn all(&self) -> impl Iterator<Item = &EngineTarget> {
        self.targets.iter().map(|target| &target.item)
    }

    pub(crate) fn bubbles_press(&self) -> bool {
        self.activation().is_some() || self.all().any(|target| target.parent.is_some())
    }

    pub(crate) fn captured_node(&self) -> Option<WidgetId> {
        let engine = self.engine.borrow();
        if !engine.captures_pointer() {
            return None;
        }
        let (target, _) = self.target_for(&engine, |path| engine.captures(path))?;
        Some(target.stood.node)
    }

    /// Capture includes release. A list carry still lets drop targets hear the pointer.
    pub(crate) fn captures_pointer(&self) -> bool {
        self.engine.borrow().captures_pointer()
    }

    pub(crate) fn carried(&self, table: &str, index: usize) -> Option<Carried> {
        self.all()
            .find_map(|target| target.plan.carried(table, index))
    }

    pub(crate) fn cursor(&self, point: Pt, picked: Option<WidgetId>) -> CursorShape {
        let engine = self.engine.borrow();
        let targets = self.targets(&engine, Some(point), picked, None);
        engine.cursor(&targets)
    }

    pub(crate) fn page_at(
        &self,
        point: Pt,
        picked: Option<WidgetId>,
        routes: &crate::view::Routes,
    ) -> Option<HostAction> {
        let engine = self.engine.borrow();
        let targets = self.targets(&engine, Some(point), picked, None);
        let hit = engine.active_hit(&targets)?;
        let path = hit.parent.unwrap_or(hit.path);
        routes.selects_page(path).then(|| {
            self.action(crate::hosts::event::control_event(
                path,
                crate::render::ControlAction::Activate,
            ))
        })
    }

    pub(crate) fn defers_press(
        &self,
        event: &PointerEvent,
        point: Option<Pt>,
        picked: Option<WidgetId>,
    ) -> bool {
        if !matches!(event, PointerEvent::Down(_) | PointerEvent::Scroll(_))
            || self.captures_pointer()
            || self.has_open_picker()
        {
            return false;
        }
        let defer = {
            let engine = self.engine.borrow();
            engine
                .active_hit(&self.targets(&engine, point, picked, None))
                .is_some_and(|hit| hit.native || Some(hit.path) == self.activation())
        };
        if defer && matches!(event, PointerEvent::Down(_)) {
            self.clear_focus();
        }
        defer
    }

    fn faces(&self, engine: &Engine, point: Option<PointerLocation>) -> Vec<Face> {
        self.targets
            .iter()
            .map(|target| {
                if !target.within.shown() {
                    return Face::Unread;
                }
                let target = &target.item;
                let point = point.and_then(|pointer| pointer.local(&target.stood));
                match &target.plan {
                    HostedControlPlan::Activation { .. } => target
                        .plan
                        .project_press(engine)
                        .map_or(Face::Unread, Face::Pressed),
                    HostedControlPlan::Table(plan) => {
                        Face::Table(plan.view(engine, point, target_bounds(target)))
                    }
                    HostedControlPlan::Search(plan) => {
                        Face::Search(engine.text_input_snapshot(&plan.path))
                    }
                    HostedControlPlan::Tree(plan) => {
                        Face::Tree(plan.view(engine, point, target_bounds(target)))
                    }
                    plan => plan.menu().map_or(Face::Unread, |menu| {
                        Face::Picker(engine.picker_snapshot(menu.path))
                    }),
                }
            })
            .collect()
    }

    pub(crate) fn focused(&self) -> Option<WidgetId> {
        let engine = self.engine.borrow();
        let path = engine.focused_path()?;
        self.standing()
            .find(|target| part(&engine, target, path).is_some())
            .map(|target| target.stood.node)
            .filter(|id| *id != self.owner)
    }
}

pub(crate) struct OpenPicker<'host> {
    anchor: Rect,
    pub(crate) highlighted: Option<usize>,
    pub(crate) bounds: Rect,
    pub(crate) node: &'host NodeBox,
    pub(crate) menu: Menu<'host>,
}

impl HostedEngine {
    pub(crate) fn focus_choices(&self, root: &RenderRoot, count: usize) -> bool {
        self.standing().any(|target| {
            root.get_widget(target.stood.node)
                .and_then(|widget| widget.downcast::<Node>())
                .and_then(|node| node.inner().button.as_ref()?.pressed)
                == Some(true)
                && self
                    .engine
                    .borrow_mut()
                    .focus_choices(target.plan.path(), count)
        })
    }

    pub(crate) fn has_open_picker(&self) -> bool {
        let engine = self.engine.borrow();
        self.standing()
            .any(|target| target.open_menu(&engine).is_some())
    }

    pub(crate) fn input_method_area(&self) -> Option<Rect> {
        let engine = self.engine.borrow();
        let focused = engine.focused_path()?;
        let (target, targets) = self.target_for(&engine, |path| path == focused)?;
        let request = engine.input_method(&targets)?;
        Some(target.stood.window_rect(request.caret))
    }

    fn mounted(&self) -> impl Iterator<Item = &EngineTarget> {
        self.targets
            .iter()
            .filter(|target| target.within.shown())
            .map(|target| &target.item)
            .filter(|target| !target.recording.as_ref().is_some_and(Recording::blocked))
            .filter(|target| {
                target.stood.area.get() != MasonryRect::ZERO
                    || matches!(
                        target.plan,
                        HostedControlPlan::Table(_) | HostedControlPlan::Tree(_)
                    )
            })
    }

    /// The visible menu, its local bounds, and the active option.
    pub(crate) fn open_picker(&self) -> Option<OpenPicker<'_>> {
        let engine = self.engine.borrow();
        self.standing()
            .find_map(|target| target.picker(&engine, self.menu_room.get()))
    }

    /// Return the focus bounds only for a fully visible control.
    pub(crate) fn outline(&self) -> Option<(MasonryRect, Rgba)> {
        let engine = self.engine.borrow();
        let path = engine.outlined_path()?;
        self.standing().find_map(|target| {
            let local = masonry_rect(part(&engine, target, path)?);
            let area = target.stood.map.get().transform_rect_bbox(local);
            (target.stood.shown().intersect(area) == area).then_some((area, self.focus_color))
        })
    }

    pub(crate) fn picker_at(&self, at: Pt) -> bool {
        self.open_picker().is_some_and(|open| {
            open.node
                .point(at)
                .is_some_and(|point| open.anchor.contains(point) || open.bounds.contains(point))
        })
    }
}

pub(crate) struct Routed {
    pub(crate) outcome: Outcome<HostAction>,
    pub(crate) drag: Option<Published>,
    pub(crate) repaint: Vec<WidgetId>,
    pub(crate) focused: bool,
}

impl HostedEngine {
    pub(crate) fn pending_press(&self, path: &str) -> bool {
        self.engine.borrow().pending_press() == Some(path)
    }

    pub(crate) fn press_actions(&self, root: &mut RenderRoot) -> Vec<HostAction> {
        let events = self.engine.borrow_mut().take_presses();
        let mut actions: Vec<HostAction> = Vec::new();
        for (key, event) in events {
            if event.kind == crate::interact::PressKind::Cancel {
                let targets = self.all().filter(|t| {
                    t.plan.path() == key && t.plan.project_press(&self.engine.borrow()).is_some()
                });
                for target in targets {
                    root.edit_widget(target.stood.node, |mut w| w.ctx.request_paint_only());
                }
            }
            crate::hosts::event::press_events(key, event, |e| actions.push(self.action(e)));
        }
        actions
    }

    pub(super) fn press_target(&self, child: WidgetId) -> WidgetId {
        if self.activation().is_some() {
            self.owner
        } else {
            child
        }
    }

    pub(crate) fn reread(&self, ctx: Ctx<'_, '_>) {
        let mut turned = false;
        for target in self.targets.iter().filter(|target| target.within.shown()) {
            turned |= target.item.plan.reread(ctx);
            if let Some(recording) = &target.item.recording {
                let blocked = recording.blocked();
                turned |= target.item.blocked.replace(blocked) != blocked;
            }
        }
        if turned {
            self.stand(true);
        }
    }

    pub(crate) fn route(
        &self,
        input: Input<'_>,
        point: Option<Pt>,
        picked: Option<WidgetId>,
        crossing: Option<WidgetId>,
    ) -> Routed {
        let mut engine = self.engine.borrow_mut();
        let before = self.faces(&engine, self.pointer.get());
        if matches!(input, Input::Pointer(_) | Input::Wheel(_)) {
            self.pointer
                .set(point.map(|at| PointerLocation { at, owner: picked }));
        }
        let targets = self.targets(&engine, point, picked, crossing);
        engine.reconcile(descriptors(self.mounted()));
        for target in &targets {
            engine.set_scroll_viewport(target.path, target.hit.area());
        }
        let emission = engine.handle(input, &targets, Instant::now());
        let focused = engine.focused_path().is_some();
        let after = self.faces(&engine, self.pointer.get());
        if menu_changed(&before, &after) {
            self.menu_changed.set(true);
        }
        let repaint = self
            .all()
            .zip(&before)
            .zip(&after)
            .filter(|((_, before), after)| before != after)
            .map(|((target, _), _)| target.stood.node)
            .collect::<Vec<WidgetId>>();
        let Some(emission) = emission else {
            return Routed {
                focused,
                repaint,
                drag: None,
                outcome: Outcome::IGNORED,
            };
        };
        let path = emission.path;
        let child = emission.child;
        let outcome = emission
            .outcome
            .map(|event| engine_value(&path, child, event));
        let mut drag = None;
        let outcome = outcome.map(|event| {
            if matches!(event, Published::Carry { .. }) {
                drag = Some(event.clone());
            }
            (self.map_event)(event)
        });
        Routed {
            outcome,
            drag,
            repaint,
            focused,
        }
    }

    pub(crate) fn set_menu_layer(&self, layer: WidgetId) {
        self.menu.set(Some(layer));
    }

    pub(crate) fn set_menu_room(&self, room: MasonryRect) {
        self.menu_room.set(Some(room));
    }

    pub(crate) fn stand(&self, shown: bool) {
        let open = self.has_open_picker();
        self.engine
            .borrow_mut()
            .reconcile(descriptors(self.mounted().filter(|_| shown)));
        if self.has_open_picker() != open {
            self.menu_changed.set(true);
        }
    }

    fn standing(&self) -> impl Iterator<Item = &EngineTarget> {
        self.mounted()
            .filter(|target| target.stood.area.get() != MasonryRect::ZERO)
    }

    /// The layer to repaint, once, because the menu it draws has changed or
    /// the control under the menu has moved.
    pub(crate) fn take_changed_menu(&self) -> Option<WidgetId> {
        let drawn = self
            .open_picker()
            .map(|open| (open.bounds, open.node.map.get(), open.menu.selected));
        let moved = self.menu_drawn.replace(drawn) != drawn;
        let changed = self.menu_changed.replace(false);
        (changed || moved).then(|| self.menu.get())?
    }

    pub(crate) fn take_moved_outline(&self) -> bool {
        let area = self.outline().map(|(area, _)| area);
        self.outlined.replace(area) != area
    }

    fn target_for<'host>(
        &'host self,
        engine: &Engine,
        matches: impl Fn(&str) -> bool,
    ) -> Option<(&'host EngineTarget, Vec<Target<'host>>)> {
        let mut targets = Vec::new();
        for target in self.standing() {
            targets.clear();
            target
                .plan
                .append_targets(target_bounds(target), None, Some(engine), &mut targets);
            if targets.iter().any(|candidate| matches(candidate.path)) {
                return Some((target, targets));
            }
        }
        None
    }

    /// The open menu has its own layer above the picked control.
    fn targets<'a>(
        &'a self,
        engine: &Engine,
        point: Option<Pt>,
        picked: Option<WidgetId>,
        crossing: Option<WidgetId>,
    ) -> Vec<Target<'a>> {
        let parent = picked.and_then(|id| {
            self.standing()
                .find(|target| target.stood.node == id)
                .and_then(|target| target.parent.as_deref())
        });
        let mut targets = Vec::new();
        let mut menu = None;
        for target in self.standing() {
            if let Some((look, _)) = target.open_menu(engine) {
                menu = Some((target, look));
                continue;
            }
            if point.is_some() && target.recording.as_ref().is_some_and(Recording::excluded) {
                continue;
            }
            let start = targets.len();
            target.plan.append_targets(
                target_bounds(target),
                target_point(target, engine, point, picked, parent, crossing),
                Some(engine),
                &mut targets,
            );
            Target::layer(&mut targets[start..]);
            if let Some(native) = targets.get_mut(start) {
                native.parent = target.parent.as_deref();
            }
        }
        if let Some((target, menu)) = menu {
            let local = point.and_then(|at| target.stood.point(at));
            target
                .plan
                .append_targets(target_bounds(target), local, Some(engine), &mut targets);
            raise_menu(
                &mut targets,
                menu,
                local,
                target.local_menu_room(self.menu_room.get()),
            );
        }
        targets
    }

    pub(crate) fn timed_slot(&self, path: &str, id: WidgetId) -> bool {
        self.standing()
            .any(|t| t.stood.node == id && t.plan.path() == path)
            && self.engine.borrow().timed_press(path)
    }

    delegate::delegate! {
        to self.engine.borrow() {
            #[expr($.map(str::to_owned))]
            pub(crate) fn focused_path(&self) -> Option<String>;
            #[expr($.map(|(at, path)| (at, path.to_owned())))]
            pub(crate) fn deadline(&self) -> Option<(Duration, String)>;
        }
        to self.engine.borrow_mut() {
            pub(crate) fn focus_path(&self, path: Option<&str>) -> bool;
            pub(crate) fn fire_press(&self, path: &str);
            pub(crate) fn set_press_time(&self, now: Duration);
            pub(crate) fn retire_presses(&self);
            pub(crate) fn clear_focus(&self);
            pub(crate) fn retain_visible_input(&self, targets: &[Target<'_>]);
        }
    }
}

pub(crate) fn crossing_node(engine: &HostedEngine) -> Option<WidgetId> {
    engine
        .standing()
        .find(|target| matches!(target.plan, HostedControlPlan::Crossing { .. }))
        .map(|target| target.stood.node)
}

pub(in crate::masonry) fn visit_taps(
    engines: &[Within<Rc<HostedEngine>>],
    pending: bool,
    mut visit: impl FnMut(&EngineTarget, &mut Timed),
) {
    for entry in engines.iter().filter(|e| e.within.shown()) {
        let host = &entry.item;
        for (path, timer) in host.engine.borrow_mut().timers() {
            if !timer.state.is_pressed()
                && timer.state.next_deadline().is_some() == pending
                && let Some(target) = host.mounted().find(|t| t.plan.path() == path)
            {
                visit(target, timer);
            }
        }
    }
}

pub(in crate::masonry) fn inherit_capture<F: Fn(&EngineTarget, &EngineTarget) -> bool>(
    next: &HostedEngine,
    old: &HostedEngine,
    same_slots: F,
) -> bool {
    let Some(held) = old
        .mounted()
        .find(|t| old.engine.borrow().captures(t.plan.path()))
    else {
        return false;
    };
    let same = |t: &EngineTarget| {
        Recording::same_owner(held.recording.as_ref(), t.recording.as_ref())
            && t.plan.path() == held.plan.path()
            && std::mem::discriminant(&t.plan) == std::mem::discriminant(&held.plan)
            && t.stood.shown() == held.stood.shown()
            && same_slots(held, t)
    };
    if !next.mounted().any(same) {
        return false;
    }
    next.engine.swap(&old.engine);
    let plans = descriptors(next.mounted());
    next.engine.borrow_mut().reconcile(plans);
    true
}

fn target_point(
    target: &EngineTarget,
    engine: &Engine,
    point: Option<Pt>,
    picked: Option<WidgetId>,
    parent: Option<&str>,
    crossing: Option<WidgetId>,
) -> Option<Pt> {
    let selected = target.recording.as_ref().and_then(Recording::point);
    point
        .filter(|_| {
            picked == Some(target.stood.node)
                || parent == Some(target.plan.path())
                || engine.captures(target.plan.path())
                || (matches!(target.plan, HostedControlPlan::Crossing { .. })
                    && crossing == Some(target.stood.node))
        })
        .map(|at| selected.unwrap_or(at))
        .and_then(|at| target.stood.point(at))
}

struct EngineProjection {
    stood: Rc<NodeBox>,
    engine: Rc<RefCell<Engine>>,
    pointer: SharedPointer,
    host: Weak<HostedEngine>,
}

impl TableProjection for EngineProjection {
    fn project(&self, plan: &TablePlan<MasonryHostedState>) -> Option<Drawn> {
        let engine = self.engine.borrow();
        plan.view(
            &engine,
            self.pointer
                .get()
                .and_then(|pointer| pointer.local(&self.stood)),
            draw_rect(self.stood.local.get()),
        )
    }

    fn reconcile(&self) {
        self.reconcile_engine();
    }
}

impl SearchProjection for EngineProjection {
    fn project(&self, plan: &SearchPlan<MasonryHostedState>) -> Option<TextInputSnapshot> {
        self.engine.borrow().text_input_snapshot(&plan.path)
    }

    fn reconcile(&self) {
        self.reconcile_engine();
    }
}

impl TreeProjection for EngineProjection {
    fn project(&self, plan: &TreePlan<MasonryHostedState>) -> Option<TreeDrawn> {
        let engine = self.engine.borrow();
        plan.view(
            &engine,
            self.pointer
                .get()
                .and_then(|pointer| pointer.local(&self.stood)),
            draw_rect(self.stood.local.get()),
        )
    }

    fn reconcile(&self) {
        self.reconcile_engine();
    }
}

impl EngineProjection {
    fn reconcile_engine(&self) {
        if let Some(host) = self.host.upgrade() {
            host.engine
                .borrow_mut()
                .reconcile(descriptors(host.mounted()));
        }
    }
}

fn menu_changed(before: &[Face], after: &[Face]) -> bool {
    before
        .iter()
        .zip(after)
        .any(|(before, after)| matches!(before, Face::Picker(_)) && before != after)
}

/// The box of the part that this path names, when the control has it.
fn part(engine: &Engine, target: &EngineTarget, path: &str) -> Option<Rect> {
    let mut targets = Vec::new();
    target
        .plan
        .append_targets(target_bounds(target), None, Some(engine), &mut targets);
    targets
        .iter()
        .find(|target| target.path == path && target.index.is_none())
        .map(|target| target.hit.area())
}

fn masonry_rect(area: Rect) -> MasonryRect {
    MasonryRect::new(
        f64::from(area.x),
        f64::from(area.y),
        f64::from(area.x + area.w),
        f64::from(area.y + area.h),
    )
}

fn target_bounds(target: &EngineTarget) -> Rect {
    draw_rect(target.stood.local.get())
}

pub(crate) fn sync_ime_area(ctx: &mut EventCtx<'_>, engine: &HostedEngine) {
    if let Some(area) = local_ime_area(engine, ctx.window_transform()) {
        ctx.set_ime_area(area);
    } else {
        ctx.clear_ime_area();
    }
}

pub(crate) fn local_ime_area(engine: &HostedEngine, transform: Affine) -> Option<MasonryRect> {
    engine
        .input_method_area()
        .map(|area| transform.inverse().transform_rect_bbox(masonry_rect(area)))
}

pub(crate) fn at(event: &PointerEvent) -> Option<Pt> {
    let position = match event {
        PointerEvent::Down(button) | PointerEvent::Up(button) => button.state.logical_position(),
        PointerEvent::Move(update) => update.current.logical_position(),
        PointerEvent::Scroll(scroll) => scroll.state.logical_position(),
        PointerEvent::Gesture(gesture) => gesture.state.logical_position(),
        PointerEvent::Cancel(_) | PointerEvent::Enter(_) | PointerEvent::Leave(_) => return None,
    };
    Some(Pt {
        x: position.x.as_(),
        y: position.y.as_(),
    })
}

/// Where the primary button or a finger goes down, if this event says so.
pub(crate) fn pressed_at(event: &PointerEvent) -> Option<Pt> {
    let PointerEvent::Down(button) = event else {
        return None;
    };
    matches!(button.button, Some(PointerButton::Primary) | None).then(|| at(event))?
}

pub(crate) fn cancel() -> PointerEvent {
    PointerEvent::Cancel(PointerInfo {
        pointer_id: None,
        persistent_device_id: None,
        pointer_type: PointerType::Unknown,
    })
}

/// One pointer event in the neutral vocabulary, and where the hand was when
/// the window reported it.
///
/// Control phases differ from window phases. A second press inside the
/// platform interval arrives as a press and becomes a double click on
/// release. Routing carries the count across both events here instead
/// of inside one control.
pub(crate) fn pointing(
    event: &PointerEvent,
    double_click: &mut bool,
    scale: f64,
) -> Option<(Input<'static>, Option<Pt>)> {
    let at = at(event);
    Some((portable(event, double_click, at, scale)?, at))
}

/// Only a primary press and its release form a double click.
pub(super) fn portable(
    event: &PointerEvent,
    double_click: &mut bool,
    at: Option<Pt>,
    scale: f64,
) -> Option<Input<'static>> {
    let (phase, button, clicks) = match event {
        PointerEvent::Down(button) => {
            if matches!(button.button, Some(PointerButton::Primary) | None) {
                *double_click = button.state.count >= 2;
            }
            (
                PointerPhase::Down,
                button.button.map(pointer_button),
                button.state.count,
            )
        }
        PointerEvent::Move(update) => (PointerPhase::Move, None, update.current.count),
        PointerEvent::Up(button) => {
            let phase = if matches!(button.button, Some(PointerButton::Primary) | None)
                && std::mem::take(double_click)
            {
                PointerPhase::DoubleClick
            } else {
                PointerPhase::Up
            };
            (phase, button.button.map(pointer_button), button.state.count)
        }
        PointerEvent::Leave(_) => (PointerPhase::Leave, None, 0),
        PointerEvent::Cancel(info) => {
            *double_click = false;
            if info.pointer_id.is_none() {
                return Some(Input::Pointer(PointerInput::cancel_every()));
            }
            (PointerPhase::Cancel, None, 0)
        }
        PointerEvent::Scroll(scroll) => {
            return Some(Input::Wheel(portable_scroll(scroll.delta, scale)?));
        }
        PointerEvent::Enter(_) | PointerEvent::Gesture(_) => return None,
    };
    Some(Input::Pointer(PointerInput::new(
        portable_pointer_id(event),
        button,
        phase,
        at,
        clicks,
    )))
}
