use std::{cell::RefCell, collections::HashMap, rc::Rc};

use kithara_platform::{sync::Arc, time::Duration};
use num_traits::cast::AsPrimitive;

use super::{
    Group, InputPolicy, LayerKey, LayerState, Recording, Rejected, Role, Timing, Transition,
    TransitionError,
};
use crate::{
    compile::CompiledUi,
    draw::{Pt, Rect, Transform},
    interact::{PointerId, PointerInput, PointerPhase},
    module::Easing,
    render::{ArtBackend, Ctx},
};

mod consts {
    pub(super) const KEY_LIMIT: usize = 64;
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Endpoint {
    pub(crate) key: LayerKey,
    pub(crate) state: LayerState,
    pub(crate) decorative: bool,
}

impl Endpoint {
    pub(crate) const fn new(key: LayerKey, state: LayerState, decorative: bool) -> Self {
        Self {
            key,
            state,
            decorative,
        }
    }

    fn invalid(&self, field: &'static str) -> TransitionError {
        TransitionError::InvalidState {
            field,
            key: self.key.clone(),
        }
    }

    fn validate(&self) -> Result<(), TransitionError> {
        let state = self.state;
        if !(0.0..=1.0).contains(&state.opacity) {
            return Err(self.invalid("opacity"));
        }
        if let Some(r) = state.clip
            && (r.w < 0.0
                || r.h < 0.0
                || ![r.x, r.y, r.x + r.w, r.y + r.h]
                    .into_iter()
                    .all(f32::is_finite))
        {
            return Err(self.invalid("clip"));
        }
        let m = state.pose.matrix();
        if state.pose.validate_track(None, !self.decorative).is_err()
            || ![m.xx, m.xy, m.yx, m.yy, m.dx, m.dy]
                .into_iter()
                .all(f32::is_finite)
        {
            return Err(self.invalid("pose"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct Motion {
    layer: Endpoint,
    from: LayerState,
    to: LayerState,
    timing: Timing,
    input: InputPolicy,
    exit: bool,
}

impl Motion {
    fn at(&self, elapsed: Duration, viewport: Rect) -> LayerState {
        let t = self.timing;
        let dt = elapsed.saturating_sub(t.delay);
        if dt >= t.duration {
            return self.to;
        }
        if dt.is_zero() {
            return self.from;
        }
        let ratio: f32 = dt.div_duration_f64(t.duration).as_();
        let phase = t.easing.at(ratio).clamp(0.0, 1.0);
        let mix = |a: f32, b: f32| (1.0 - phase).mul_add(a, phase * b);
        let clip = if self.from.clip == self.to.clip {
            self.from.clip
        } else {
            let a = self.from.clip.unwrap_or(viewport);
            let b = self.to.clip.unwrap_or(viewport);
            Some(Rect {
                x: mix(a.x, b.x),
                y: mix(a.y, b.y),
                w: mix(a.w, b.w),
                h: mix(a.h, b.h),
            })
        };
        LayerState {
            pose: self.from.pose.between(&self.to.pose, phase),
            opacity: mix(self.from.opacity, self.to.opacity),
            clip,
        }
    }

    fn end(&self) -> Result<Duration, TransitionError> {
        if self.timing.duration.is_zero() {
            return Ok(Duration::ZERO);
        }
        self.timing
            .duration
            .checked_add(self.timing.delay)
            .ok_or_else(|| self.layer.invalid("duration"))
    }

    fn validate(&self) -> Result<(), TransitionError> {
        let interactive = !self.layer.decorative && self.input != InputPolicy::Blocked;
        for state in [self.from, self.to] {
            Endpoint::new(self.layer.key.clone(), state, !interactive).validate()?;
        }
        self.from
            .pose
            .validate_track(Some(&self.to.pose), interactive)
            .map_err(|e| self.layer.invalid(e.field))?;
        if let Easing::Cubic { x1, x2, y1, y2 } = self.timing.easing
            && ![x1, x2, y1, y2]
                .into_iter()
                .all(|n| (0.0..=1.0).contains(&n))
        {
            return Err(self.layer.invalid("easing"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Sample {
    pub(crate) key: LayerKey,
    pub(crate) state: LayerState,
    pub(crate) input: InputPolicy,
    pub(crate) clip: Option<Rect>,
}

impl Sample {
    pub(crate) fn local(&self, at: Pt) -> Option<Pt> {
        if self.input == InputPolicy::Blocked || !self.clip?.contains(at) {
            return None;
        }
        self.state.pose.matrix().unapply(at)
    }
}

#[derive(Clone, Debug)]
enum Contact {
    Outside,
    Layer(LayerKey, usize),
    Retired,
}

#[derive(Clone, Debug, Default)]
struct Timeline {
    contacts: HashMap<PointerId, (PointerInput, Contact)>,
    parent: Transform,
    backend: ArtBackend,
    branches: Vec<usize>,
    document: Option<Rc<CompiledUi>>,
    others: Vec<Rc<Presentation>>,
    recordings: HashMap<String, Recording>,
    hidden: Vec<Recording>,
    groups: HashMap<LayerKey, Group>,
    target: Vec<Endpoint>,
    tracks: Vec<Motion>,
    started: Duration,
    now: Duration,
    slot: usize,
    refusal: Option<(String, u64, LayerKey)>,
    viewport: Option<Rect>,
    end: Duration,
    dirty: bool,
    scope: String,
    revisions: HashMap<String, Transition>,
    current: Option<u64>,
}

impl Timeline {
    fn refused(&self) -> Option<(String, u64, LayerKey)> {
        let revision = self.current.unwrap_or_default();
        self.groups
            .iter()
            .find(|(_, g)| g.refused.get().is_some())
            .map(|(key, _)| (self.scope.clone(), revision, key.clone()))
            .or_else(|| self.others.iter().find_map(|p| p.inner.borrow().refused()))
    }

    fn policy(&self, layer: &Endpoint) -> InputPolicy {
        if layer.decorative || layer.state.opacity <= 0.0 {
            return InputPolicy::Blocked;
        }
        match self.tracks.iter().find(|m| m.layer.key == layer.key) {
            Some(m) if m.exit => InputPolicy::Blocked,
            Some(m) if self.elapsed().saturating_sub(m.timing.delay) < m.timing.duration => m.input,
            _ => InputPolicy::Destination,
        }
    }

    fn samples(&self, viewport: Rect) -> Vec<Sample> {
        self.layers(viewport)
            .into_iter()
            .map(|layer| Sample {
                input: self.policy(&layer),
                key: layer.key,
                state: layer.state,
                clip: viewport.intersect(layer.state.clip.unwrap_or(viewport)),
            })
            .collect()
    }

    fn elapsed(&self) -> Duration {
        self.now.saturating_sub(self.started)
    }

    fn layers(&self, viewport: Rect) -> Vec<Endpoint> {
        let at = self.elapsed();
        if self.tracks.is_empty() {
            return self.target.clone();
        }
        self.tracks
            .iter()
            .filter_map(|m| {
                let state = m.at(at, viewport);
                if m.exit
                    && (state.opacity == 0.0
                        || at.saturating_sub(m.timing.delay) >= m.timing.duration)
                {
                    return None;
                }
                Some(Endpoint {
                    state,
                    ..m.layer.clone()
                })
            })
            .collect()
    }

    fn moving(&self) -> bool {
        let at = self.elapsed();
        self.tracks
            .iter()
            .any(|m| at >= m.timing.delay && at.saturating_sub(m.timing.delay) < m.timing.duration)
    }

    fn repeated(
        &self,
        scope: &str,
        target: &[Endpoint],
        rule: &Transition,
    ) -> Result<bool, TransitionError> {
        if scope.trim().is_empty() || rule.scope != scope {
            return Err(TransitionError::InvalidScope);
        }
        let Some(old) = self.revisions.get(scope) else {
            return Ok(false);
        };
        if rule.revision > old.revision {
            return Ok(false);
        }
        if old != rule
            || self.scope != scope
            || self.target != target
            || self.current != Some(rule.revision)
        {
            return Err(TransitionError::StaleRevision);
        }
        Ok(true)
    }

    fn retire_contacts(&mut self, frame: &Self, same_scope: bool) {
        for (_, contact) in self.contacts.values_mut() {
            let Contact::Layer(key, _) = contact else {
                continue;
            };
            if !same_scope
                || !frame
                    .target
                    .iter()
                    .any(|e| e.key == *key && frame.policy(e) != InputPolicy::Blocked)
            {
                *contact = Contact::Retired;
            }
        }
    }
}

/// One host clock and the last acknowledged layer states.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct Presentation {
    inner: Rc<RefCell<Timeline>>,
    displayed: Rc<RefCell<Option<Timeline>>>,
    prepared: Rc<RefCell<Option<Timeline>>>,
}

impl Presentation {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn advance(&self, now: Duration) {
        let mut t = self.inner.borrow_mut();
        if now <= t.now {
            return;
        }
        let before = t.elapsed();
        t.now = now;
        let after = t.elapsed();
        t.dirty |= t.tracks.iter().any(|m| {
            before.saturating_sub(m.timing.delay).min(m.timing.duration)
                != after.saturating_sub(m.timing.delay).min(m.timing.duration)
        });
    }

    pub(super) fn static_stage(&self, name: &str) -> Self {
        self.inner
            .borrow()
            .others
            .iter()
            .find(|p| p.matches(name))
            .map_or_else(Self::new, |p| p.candidate())
    }

    pub(crate) fn candidate(&self) -> Self {
        Self {
            inner: Rc::new(RefCell::new(self.inner.borrow().clone())),
            prepared: Rc::new(RefCell::new(self.prepared.borrow().clone())),
            displayed: Rc::clone(&self.displayed),
        }
    }

    pub(super) fn admit_stage(
        &self,
        ctx: Ctx<'_, '_>,
        scope: &str,
        stage: super::document::Stage,
        rule: Option<&Transition>,
        backend: ArtBackend,
        (branches, others): (Vec<usize>, Vec<Rc<Self>>),
    ) -> Result<(), TransitionError> {
        let t = self.inner.borrow();
        let repeated = rule.is_some_and(|r| t.scope == scope && t.current == Some(r.revision));
        if repeated
            && (t.document.as_deref() != Some(ctx.ui)
                || t.branches != branches
                || stage.parts.iter().any(|(key, names)| {
                    t.groups
                        .get(key)
                        .is_none_or(|g| g.parts.iter().map(|(name, _)| name).ne(names))
                }))
        {
            return Err(TransitionError::StaleRevision);
        }
        drop(t);
        self.submit(scope, stage.layers, rule, ctx.clock.elapsed)?;
        self.reconcile(stage.parts, &stage.hidden, backend);
        let mut t = self.inner.borrow_mut();
        if !repeated {
            t.document = rule.map(|_| Rc::new(ctx.ui.clone()));
        }
        t.branches = branches;
        t.others = others;
        if scope.is_empty() {
            self.prepared.replace(Some(t.clone()));
        }
        Ok(())
    }

    pub(crate) fn stage(&self, name: &str) -> Option<Self> {
        if self.matches(name) {
            return Some(self.handle());
        }
        self.inner
            .borrow()
            .others
            .iter()
            .find(|p| p.matches(name))
            .map(|p| p.handle())
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn needs_mount(&self, candidate: &Self) -> bool {
        let old = self.inner.borrow();
        let next = candidate.inner.borrow();
        old.scope != next.scope
            || old.branches != next.branches
            || old.others.len() != next.others.len()
            || old
                .others
                .iter()
                .zip(&next.others)
                .any(|(a, b)| a.needs_mount(b))
            || next
                .recordings
                .keys()
                .any(|name| !old.recordings.contains_key(name))
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn commit(&self, candidate: &Self) {
        let mut a = self.inner.borrow_mut();
        let mut b = candidate.inner.borrow_mut();
        let changed = a
            .others
            .iter()
            .zip(&b.others)
            .filter(|(p, q)| !Rc::ptr_eq(p, q));
        for (p, q) in changed {
            p.commit(q);
        }
        std::mem::swap(&mut a.others, &mut b.others);
        std::mem::swap(&mut *a, &mut *b);
        self.prepared.swap(&candidate.prepared);
    }

    pub(crate) fn complete_frame(&self) -> bool {
        for other in &self.inner.borrow().others {
            other.complete_frame();
        }
        let Some(mut frame) = self.prepared.take() else {
            return self.needs_frame();
        };
        let mut t = self.inner.borrow_mut();
        let same = self
            .displayed
            .borrow()
            .as_ref()
            .is_some_and(|s| s.scope == frame.scope);
        t.retire_contacts(&frame, same);
        if frame.elapsed() >= frame.end {
            frame.tracks.clear();
            frame
                .groups
                .retain(|key, _| frame.target.iter().any(|e| &e.key == key));
            t.tracks.clear();
            t.groups.retain(|key, _| frame.groups.contains_key(key));
        }
        t.dirty = t.now > frame.now && !t.tracks.is_empty();
        frame.dirty = false;
        frame.contacts.clear();
        frame.refusal = None;
        *self.displayed.borrow_mut() = Some(frame);
        drop(t);
        self.sync_input();
        self.needs_frame()
    }

    /// Check the device result before accepting the prepared frame.
    ///
    /// # Errors
    /// Returns the refused candidate and keeps the last displayed frame.
    pub fn try_complete_frame(&self) -> Result<bool, Rejected> {
        if self.reject_backend()
            && let Some(error) = self.take_error()
        {
            return Err(error);
        }
        Ok(self.complete_frame())
    }

    pub(crate) fn handle(&self) -> Self {
        Self {
            inner: Rc::clone(&self.inner),
            prepared: Rc::clone(&self.prepared),
            displayed: Rc::clone(&self.displayed),
        }
    }

    pub(crate) fn matches(&self, scope: &str) -> bool {
        self.inner.borrow().scope == scope
    }

    #[cfg(feature = "iced")]
    pub(crate) fn animated_frame(&self) -> bool {
        self.inner.borrow().moving()
    }

    #[must_use]
    pub fn needs_frame(&self) -> bool {
        let t = self.inner.borrow();
        t.dirty || t.moving() || t.others.iter().any(|p| p.needs_frame())
    }

    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        let t = self.inner.borrow();
        t.tracks
            .iter()
            .filter(|m| !m.timing.duration.is_zero() && m.timing.delay > t.elapsed())
            .map(|m| t.started + m.timing.delay)
            .min()
    }

    pub(crate) fn paint(
        &self,
        viewport: Rect,
        parent: Transform,
        mut draw: impl FnMut(Sample, &Group),
    ) {
        let mut t = self.inner.borrow_mut();
        t.parent = parent;
        t.viewport = Some(viewport);
        for sample in t.samples(viewport) {
            let Some(group) = t.groups.get_mut(&sample.key) else {
                continue;
            };
            group.refused = Arc::default();
            group.record(parent);
            if sample.state.opacity > 0.0 && sample.clip.is_some() {
                draw(sample, group);
            }
        }
        self.prepared.replace(Some(t.clone()));
    }

    fn pick(&self, at: Pt, capture: Option<Contact>) -> Option<(Pt, Contact, bool)> {
        let displayed = self.displayed.borrow();
        let Some((t, viewport)) = displayed.as_ref().and_then(|t| Some((t, t.viewport?))) else {
            return Some((at, Contact::Outside, false));
        };
        let parent = t.parent.unapply(at)?;
        for s in t.samples(viewport).into_iter().rev() {
            let Some(group) = t.groups.get(&s.key) else {
                continue;
            };
            let parts = &group.picture;
            let (mut point, index) = match &capture {
                Some(Contact::Layer(key, i)) if *key == s.key => {
                    (s.state.pose.matrix().unapply(parent)?, *i)
                }
                Some(Contact::Retired) => return None,
                Some(_) => continue,
                None => {
                    let Some(point) = s.local(parent) else {
                        continue;
                    };
                    let Some(index) = parts.iter().rposition(|part| part.contains(point)) else {
                        continue;
                    };
                    (point, index)
                }
            };
            if t.backend == ArtBackend::Iced {
                let part = parts.get(index)?;
                point = part.map().unapply(point)?;
                point.x += part.bounds.x;
                point.y += part.bounds.y;
            }
            return Some((
                t.parent.apply(point),
                Contact::Layer(s.key, index),
                s.input == InputPolicy::Navigation,
            ));
        }
        (!matches!(capture, Some(Contact::Retired | Contact::Layer(..)))).then_some((
            at,
            Contact::Outside,
            false,
        ))
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn geometry(&self, path: &str) -> Option<(Transform, Transform)> {
        let frame = self.displayed.borrow();
        let t = frame.as_ref()?;
        if let Some(pair) = t.others.iter().find_map(|p| p.geometry(path)) {
            return Some(pair);
        }
        let (key, _) = t
            .groups
            .iter()
            .find(|(_, group)| group.parts.iter().any(|(name, _)| name == path))?;
        let sample = t.samples(t.viewport?).into_iter().find(|s| &s.key == key)?;
        Some((t.parent, sample.state.pose.matrix()))
    }

    fn select(&self, owner: Option<&LayerKey>, at: Pt) {
        for (key, group) in &self.inner.borrow().groups {
            for (_, rec) in &group.parts {
                rec.select((owner == Some(key)).then_some(at));
            }
        }
    }

    #[cfg(any(feature = "iced", test))]
    pub(crate) fn clear_immediate(&self) {
        for other in &self.inner.borrow().others {
            other.clear_immediate();
        }
        for rec in self.inner.borrow().recordings.values() {
            rec.clear();
        }
    }

    pub(crate) fn slot(&self, (slot, keys): (usize, usize), count: usize) -> usize {
        let mut t = self.inner.borrow_mut();
        if slot == 0 && t.target.is_empty() {
            return t.slot.min(count);
        }
        t.slot = slot.saturating_sub(keys);
        slot
    }

    pub(crate) fn reconcile(
        &self,
        paths: HashMap<LayerKey, Vec<String>>,
        hidden: &[String],
        backend: ArtBackend,
    ) {
        let mut t = self.inner.borrow_mut();
        let data = &mut *t;
        data.backend = backend;
        data.groups.retain(|key, _| {
            paths.contains_key(key) || data.tracks.iter().any(|m| m.exit && m.layer.key == *key)
        });
        let mut previous = std::mem::take(&mut data.recordings);
        if backend == ArtBackend::Iced {
            previous.clear();
        }
        for name in paths.values().flatten().chain(hidden) {
            let recording = previous.remove(name).unwrap_or_default();
            data.recordings.insert(name.clone(), recording);
        }
        data.hidden = hidden
            .iter()
            .map(|name| data.recordings[name].clone())
            .collect();
        for (key, names) in paths {
            let group = data.groups.entry(key).or_default();
            group.picture = Arc::default();
            group.parts = names
                .into_iter()
                .map(|name| {
                    let rec = data.recordings[&name].clone();
                    (name, rec)
                })
                .collect();
        }
    }

    pub(crate) fn recording(&self, path: &str) -> Option<Recording> {
        let t = self.inner.borrow();
        t.recordings
            .get(path)
            .cloned()
            .or_else(|| t.others.iter().find_map(|p| p.recording(path)))
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn replacement(&self) -> Self {
        let next = self.candidate();
        next.inner.borrow_mut().recordings.clear();
        next.inner.borrow_mut().others.clear();
        next
    }

    pub(crate) fn reset_contacts(&self) {
        for other in &self.inner.borrow().others {
            other.reset_contacts();
        }
        self.inner.borrow_mut().contacts.clear();
    }

    fn finish_contact(&self, pointer: PointerInput) -> Option<Contact> {
        let mut t = self.inner.borrow_mut();
        if pointer.id == PointerInput::cancel_every().id {
            t.contacts.clear();
            return None;
        }
        let (press, owner) = t.contacts.get(&pointer.id)?;
        if !press.owns(pointer) {
            return None;
        }
        let owner = owner.clone();
        if pointer.releases(press.button) || pointer.phase == PointerPhase::Cancel {
            t.contacts.remove(&pointer.id);
        }
        Some(owner)
    }

    pub(crate) fn pointer(&self, pointer: PointerInput) -> Option<bool> {
        if pointer.at.is_none() {
            for other in &self.inner.borrow().others {
                other.pointer(pointer)?;
            }
        }
        if let Some(at) = pointer.at {
            self.route(at, Some(pointer)).map(|(_, preempt)| preempt)
        } else {
            (!matches!(self.finish_contact(pointer), Some(Contact::Retired))).then_some(false)
        }
    }

    pub(crate) fn route(&self, at: Pt, pointer: Option<PointerInput>) -> Option<(Pt, bool)> {
        for p in &self.inner.borrow().others {
            p.route(at, pointer)?;
        }
        let capture = pointer
            .filter(|p| !p.presses_primary())
            .and_then(|p| self.finish_contact(p));
        let (local, owner, navigation) = self.pick(at, capture)?;
        self.select(
            match &owner {
                Contact::Layer(key, _) => Some(key),
                _ => None,
            },
            local,
        );
        let Some(pointer) = pointer.filter(PointerInput::presses_primary) else {
            return Some((local, false));
        };
        let mut t = self.inner.borrow_mut();
        let mut preempt = false;
        if navigation {
            for (_, contact) in t.contacts.values_mut() {
                if !matches!(contact, Contact::Layer(..)) {
                    continue;
                }
                *contact = Contact::Retired;
                preempt = true;
            }
        }
        if !t.groups.is_empty() {
            t.contacts.insert(pointer.id, (pointer, owner));
        }
        Some((local, preempt))
    }

    #[cfg(test)]
    pub(crate) fn samples(&self, viewport: Rect) -> Vec<Sample> {
        self.inner.borrow().samples(viewport)
    }

    pub(crate) fn submit(
        &self,
        scope: &str,
        mut target: Vec<Endpoint>,
        rule: Option<&Transition>,
        now: Duration,
    ) -> Result<(), TransitionError> {
        validate_target(&target)?;
        if let Some(rule) = rule {
            target.sort_by_key(|layer| rule.tracks.iter().position(|m| m.key == layer.key));
        }
        let mut t = self.inner.borrow_mut();
        let mut tracks = Vec::new();
        let mut end = Duration::ZERO;
        let start = now.max(t.now);
        let displayed = self.displayed.borrow();
        let peer = displayed
            .as_ref()
            .and_then(|f| f.others.iter().find(|p| p.matches(scope)))
            .map(|p| p.displayed.borrow());
        let previous = displayed
            .as_ref()
            .filter(|f| f.scope == scope)
            .or_else(|| peer.as_deref()?.as_ref());
        if let Some(rule) = rule {
            if t.repeated(scope, &target, rule)? {
                drop(t);
                self.advance(now);
                return Ok(());
            }
            let source = previous
                .and_then(|f| Some(f.layers(f.viewport?)))
                .unwrap_or_default();
            (tracks, end) = plan(rule, &source, &target)?;
            start
                .checked_add(end)
                .ok_or(TransitionError::InvalidScope)?;
            t.revisions.insert(scope.to_owned(), rule.clone());
        } else if t.scope == scope && t.target == target && t.current.is_none() {
            return Ok(());
        }
        self.prepared.take();
        let exits = tracks.iter().filter(|m| m.exit);
        for motion in exits {
            let key = &motion.layer.key;
            if let Some(group) = previous.and_then(|f| f.groups.get(key)) {
                t.groups.insert(
                    key.clone(),
                    Group {
                        picture: group.picture.clone(),
                        ..Group::default()
                    },
                );
            }
        }
        if let Some(frame) = previous {
            t.slot = frame.slot;
        }
        t.scope = scope.to_owned();
        t.target = target;
        t.current = rule.map(|r| r.revision);
        t.started = start;
        t.now = start;
        t.dirty = true;
        t.end = end;
        t.tracks = if end.is_zero() { Vec::new() } else { tracks };
        Ok(())
    }

    pub(crate) fn sync_input(&self) {
        let t = self.inner.borrow();
        for p in &t.others {
            p.sync_input();
        }
        for rec in &t.hidden {
            rec.block(true);
            rec.clear();
        }
        for layer in &t.target {
            let blocked = t.policy(layer) == InputPolicy::Blocked;
            if let Some(group) = t.groups.get(&layer.key) {
                for (_, recording) in &group.parts {
                    recording.block(blocked);
                }
            }
        }
    }

    pub(crate) fn reject_backend(&self) -> bool {
        let mut t = self.inner.borrow_mut();
        let Some(refusal) = self.prepared.borrow().as_ref().and_then(Timeline::refused) else {
            return false;
        };
        self.prepared.take();
        let contacts = std::mem::take(&mut t.contacts);
        *t = self.displayed.borrow().clone().unwrap_or_default();
        t.contacts = contacts;
        t.refusal = Some(refusal);
        drop(t);
        self.sync_input();
        true
    }

    /// Take a preparation failure if the host skipped acknowledgment.
    pub fn take_error(&self) -> Option<Rejected> {
        self.reject_backend();
        let (scope, revision, key) = self.inner.borrow_mut().refusal.take()?;
        let cause = TransitionError::Unsupported {
            key,
            operation: "group renderer or texture dimensions",
        };
        Some(Rejected {
            scope,
            revision,
            cause: cause.into(),
        })
    }

    #[cfg(feature = "iced")]
    pub(crate) fn wait(&self) -> Option<Duration> {
        self.next_deadline()
            .map(|deadline| deadline.saturating_sub(self.inner.borrow().now))
    }
}

fn plan(
    rule: &Transition,
    source: &[Endpoint],
    target: &[Endpoint],
) -> Result<(Vec<Motion>, Duration), TransitionError> {
    let mut tracks: Vec<Motion> = Vec::new();
    let mut end = Duration::ZERO;
    for track in &rule.tracks {
        let key = &track.key;
        if tracks.iter().any(|m: &Motion| m.layer.key == *key) {
            return Err(TransitionError::Duplicate { key: key.clone() });
        }
        let old = source.iter().find(|e| e.key == *key);
        let new = target.iter().find(|e| e.key == *key);
        let (layer, from, to) = match (track.role, old, new) {
            (Role::Shared, Some(a), Some(b)) => (b, a.state, b.state),
            (Role::Enter { from }, None, Some(b)) => (b, from, b.state),
            (Role::Exit { to }, Some(a), None) => (a, a.state, to),
            (_, None, None) => return Err(TransitionError::Missing { key: key.clone() }),
            _ => return Err(TransitionError::WrongRole { key: key.clone() }),
        };
        let motion = Motion {
            layer: layer.clone(),
            from,
            to,
            input: track.input,
            timing: track.timing,
            exit: new.is_none(),
        };
        motion.validate()?;
        end = end.max(motion.end()?);
        tracks.push(motion);
    }
    for (index, layer) in source.iter().enumerate() {
        if tracks.iter().any(|m| m.layer.key == layer.key)
            || target.iter().any(|e| e.key == layer.key)
        {
            continue;
        }
        let mut to = layer.state;
        to.opacity = 0.0;
        tracks.insert(
            index.min(tracks.len()),
            Motion {
                layer: layer.clone(),
                from: layer.state,
                to,
                timing: Timing {
                    duration: end,
                    ..Timing::default()
                },
                input: InputPolicy::Blocked,
                exit: true,
            },
        );
    }
    if tracks.len() > consts::KEY_LIMIT {
        return Err(TransitionError::Capacity {
            count: tracks.len(),
        });
    }
    if let Some(layer) = target
        .iter()
        .find(|e| !tracks.iter().any(|m| m.layer.key == e.key))
    {
        return Err(TransitionError::Missing {
            key: layer.key.clone(),
        });
    }
    Ok((tracks, end))
}

fn validate_target(target: &[Endpoint]) -> Result<(), TransitionError> {
    if target.len() > consts::KEY_LIMIT {
        return Err(TransitionError::Capacity {
            count: target.len(),
        });
    }
    for (i, layer) in target.iter().enumerate() {
        layer.validate()?;
        if target[..i].iter().any(|l| l.key == layer.key) {
            return Err(TransitionError::Duplicate {
                key: layer.key.clone(),
            });
        }
    }
    Ok(())
}
