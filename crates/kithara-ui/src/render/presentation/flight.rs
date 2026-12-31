use std::{cell::RefCell, collections::HashMap, rc::Rc};

use kithara_platform::{sync::Arc, time::Duration};
use num_traits::cast::AsPrimitive;

use super::{
    Group, InputPolicy, LayerKey, LayerState, Recording, Rejected, Role, Timing, Transition,
    TransitionError,
};
use crate::{
    draw::{Pt, Rect, Transform},
    interact::{PointerId, PointerInput, PointerPhase},
    module::Easing,
    render::ArtBackend,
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
        if self.input == InputPolicy::Blocked
            || self.state.opacity <= 0.0
            || !self.clip?.contains(at)
        {
            return None;
        }
        self.state.pose.matrix().unapply(at)
    }
}

#[derive(Clone, Debug)]
enum Contact {
    Outside,
    Layer(LayerKey),
    Retired,
}

#[derive(Clone, Debug, Default)]
struct Timeline {
    contacts: HashMap<PointerId, (PointerInput, Contact)>,
    parent: Transform,
    recordings: HashMap<String, Recording>,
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
    fn samples(&self, viewport: Rect) -> Vec<Sample> {
        let t = self;
        t.layers(t.elapsed(), viewport)
            .into_iter()
            .map(|layer| {
                let motion = t.tracks.iter().find(|m| m.layer.key == layer.key);
                let input = if layer.decorative || motion.is_some_and(|m| m.exit) {
                    InputPolicy::Blocked
                } else if t.elapsed() >= t.end {
                    InputPolicy::Destination
                } else {
                    motion.map_or(InputPolicy::Destination, |m| m.input)
                };
                Sample {
                    key: layer.key,
                    state: layer.state,
                    input,
                    clip: viewport.intersect(layer.state.clip.unwrap_or(viewport)),
                }
            })
            .collect()
    }

    fn elapsed(&self) -> Duration {
        self.now.saturating_sub(self.started)
    }

    fn layers(&self, at: Duration, viewport: Rect) -> Vec<Endpoint> {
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
                Some(Endpoint::new(
                    m.layer.key.clone(),
                    state,
                    m.layer.decorative,
                ))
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

    fn retire_contacts(
        &mut self,
        scope: &str,
        target: &[Endpoint],
        tracks: &[Motion],
        moving: bool,
    ) {
        let same_scope = self.scope == scope;
        for (_, contact) in self.contacts.values_mut() {
            let Contact::Layer(key) = contact else {
                continue;
            };
            if !same_scope
                || !target.iter().any(|e| e.key == *key && !e.decorative)
                || (moving
                    && tracks
                        .iter()
                        .any(|m| m.layer.key == *key && m.input == InputPolicy::Blocked))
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

    pub(crate) fn blocked(&self, key: &str) -> bool {
        let t = self.inner.borrow();
        t.target
            .iter()
            .find(|e| e.key.as_str() == key)
            .is_some_and(|e| {
                e.decorative
                    || e.state.opacity == 0.0
                    || (t.elapsed() < t.end
                        && t.tracks
                            .iter()
                            .any(|m| m.layer.key == e.key && m.input == InputPolicy::Blocked))
            })
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn candidate(&self) -> Self {
        Self {
            inner: Rc::new(RefCell::new(self.inner.borrow().clone())),
            displayed: Rc::clone(&self.displayed),
        }
    }

    pub(crate) fn changed_paths(
        &self,
        rule: &Transition,
        paths: &HashMap<LayerKey, Vec<String>>,
    ) -> bool {
        let t = self.inner.borrow();
        t.scope == rule.scope
            && t.current == Some(rule.revision)
            && paths.iter().any(|(key, names)| {
                t.groups
                    .get(key)
                    .is_none_or(|group| group.parts.iter().map(|(name, _)| name).ne(names))
            })
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn needs_mount(&self, candidate: &Self) -> bool {
        let old = self.inner.borrow();
        let next = candidate.inner.borrow();
        old.scope != next.scope
            || next
                .recordings
                .keys()
                .any(|name| !old.recordings.contains_key(name))
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn commit(&self, candidate: &Self) {
        self.inner.swap(&candidate.inner);
    }

    /// Commit only a successfully displayed frame.
    pub(crate) fn complete_frame(&mut self) -> bool {
        let mut t = self.inner.borrow_mut();
        t.dirty = false;
        if t.elapsed() >= t.end {
            t.tracks.clear();
            let Timeline { groups, target, .. } = &mut *t;
            groups.retain(|key, _| target.iter().any(|e| &e.key == key));
        }
        let mut frame = t.clone();
        frame.contacts.clear();
        frame.refusal = None;
        for group in frame.groups.values_mut() {
            group.refused = Arc::default();
            group.picture(frame.parent);
        }
        *self.displayed.borrow_mut() = Some(frame);
        let moving = t.moving();
        drop(t);
        self.sync_input();
        moving
    }

    /// Check the device result before accepting the prepared frame.
    ///
    /// # Errors
    /// Returns the refused candidate and keeps the last displayed frame.
    pub fn try_complete_frame(&mut self) -> Result<bool, Rejected> {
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
            displayed: Rc::clone(&self.displayed),
        }
    }

    pub(crate) fn matches(&self, scope: &str) -> bool {
        self.inner.borrow().scope == scope
    }

    #[cfg(feature = "iced")]
    pub(crate) fn animated_frame(&self) -> bool {
        self.inner.borrow().current.is_some() && self.needs_frame()
    }

    #[must_use]
    pub fn needs_frame(&self) -> bool {
        let t = self.inner.borrow();
        t.dirty || t.moving()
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
        self.inner.borrow_mut().parent = parent;
        self.inner.borrow_mut().viewport = Some(viewport);
        let samples = self.samples(viewport);
        let t = self.inner.borrow();
        for sample in samples {
            if sample.state.opacity <= 0.0 || sample.clip.is_none() {
                continue;
            }
            if let Some(group) = t.groups.get(&sample.key) {
                draw(sample, group);
            }
        }
    }

    fn pick(&self, viewport: Rect, at: Pt) -> Option<(Pt, Option<LayerKey>, bool)> {
        let active = self.inner.borrow();
        let displayed = self.displayed.borrow();
        let t = displayed.as_ref().unwrap_or(&active);
        if t.groups.is_empty() {
            return Some((at, None, false));
        }
        let parent = t.parent.unapply(at)?;
        for s in t.samples(t.viewport.unwrap_or(viewport)).iter().rev() {
            if !t.target.iter().any(|e| e.key == s.key && !e.decorative) {
                continue;
            }
            let Some(group) = t.groups.get(&s.key) else {
                continue;
            };
            if let Some(local) = s.state.pose.matrix().unapply(parent)
                && group
                    .displayed(t.parent)
                    .iter()
                    .any(|part| part.contains(local))
                && s.clip.is_some_and(|clip| clip.contains(parent))
                && s.state.opacity > 0.0
            {
                return Some((
                    t.parent.apply(s.local(parent)?),
                    Some(s.key.clone()),
                    s.input == InputPolicy::Navigation,
                ));
            }
        }
        Some((at, None, false))
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn geometry(&self, path: &str) -> Option<(Transform, Transform)> {
        let frame = self.displayed.borrow();
        let t = frame.as_ref()?;
        let (key, _) = t
            .groups
            .iter()
            .find(|(_, group)| group.parts.iter().any(|(name, _)| name == path))?;
        let sample = t.samples(t.viewport?).into_iter().find(|s| &s.key == key)?;
        Some((t.parent, sample.state.pose.matrix()))
    }

    #[cfg(feature = "iced")]
    pub(crate) fn member(&self, key: &str) -> Option<Recording> {
        self.inner
            .borrow()
            .groups
            .iter()
            .find(|(k, _)| k.as_str() == key)?
            .1
            .parts
            .first()
            .map(|(_, rec)| rec.clone())
    }

    fn select(&self, owner: Option<&LayerKey>) {
        for (key, group) in &self.inner.borrow().groups {
            for (_, rec) in &group.parts {
                rec.exclude(owner != Some(key));
            }
        }
    }

    #[cfg(any(feature = "iced", test))]
    pub(crate) fn clear_immediate(&self) {
        for rec in self.inner.borrow().recordings.values() {
            rec.clear();
        }
    }

    pub(crate) fn slot(&self, slot: usize, count: usize) -> usize {
        let mut t = self.inner.borrow_mut();
        if slot == 0 && t.target.is_empty() {
            return t.slot.min(count);
        }
        t.slot = slot.saturating_sub(t.target.len());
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
        for (key, names) in paths {
            let group = data.groups.entry(key).or_default();
            if names.is_empty() {
                group.cached.take();
            }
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
        self.inner.borrow().recordings.get(path).cloned()
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn replacement(&self) -> Self {
        let next = self.candidate();
        next.inner.borrow_mut().recordings.clear();
        next.reset_contacts();
        next
    }

    pub(crate) fn reset_contacts(&self) {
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

    pub(crate) fn reset_selection(&self) {
        for rec in self.inner.borrow().recordings.values() {
            rec.exclude(false);
        }
    }

    pub(crate) fn positionless(&self, pointer: PointerInput) {
        if let Some(Contact::Layer(key)) = self.finish_contact(pointer) {
            self.select(Some(&key));
        } else {
            self.reset_selection();
        }
    }

    pub(crate) fn route(
        &self,
        viewport: Rect,
        at: Pt,
        pointer: Option<PointerInput>,
    ) -> Option<(Pt, bool)> {
        if let Some(event) = pointer
            && !event.presses_primary()
            && let Some(owner) = self.finish_contact(event)
        {
            return match owner {
                Contact::Outside => {
                    self.select(None);
                    Some((at, false))
                }
                Contact::Retired => None,
                Contact::Layer(key) => {
                    self.select(Some(&key));
                    let active = self.inner.borrow();
                    let displayed = self.displayed.borrow();
                    let t = displayed.as_ref().unwrap_or(&active);
                    let sample = t
                        .samples(t.viewport.unwrap_or(viewport))
                        .into_iter()
                        .find(|s| s.key == key && s.input != InputPolicy::Blocked)?;
                    let local = sample.state.pose.matrix().unapply(t.parent.unapply(at)?)?;
                    Some((t.parent.apply(local), false))
                }
            };
        }
        let (local, key, navigation) = self.pick(viewport, at)?;
        self.select(key.as_ref());
        let Some(pointer) = pointer.filter(PointerInput::presses_primary) else {
            return Some((local, false));
        };
        let mut t = self.inner.borrow_mut();
        let mut preempt = false;
        if navigation {
            for (_, contact) in t.contacts.values_mut() {
                if !matches!(contact, Contact::Layer(_)) {
                    continue;
                }
                *contact = Contact::Retired;
                preempt = true;
            }
        }
        if !t.groups.is_empty() {
            t.contacts.insert(
                pointer.id,
                (pointer, key.map_or(Contact::Outside, Contact::Layer)),
            );
        }
        Some((local, preempt))
    }

    pub(crate) fn samples(&self, viewport: Rect) -> Vec<Sample> {
        self.inner.borrow().samples(viewport)
    }

    pub(crate) fn submit(
        &self,
        scope: &str,
        target: Vec<Endpoint>,
        rule: Option<&Transition>,
        now: Duration,
    ) -> Result<(), TransitionError> {
        validate_target(&target)?;
        let mut t = self.inner.borrow_mut();
        let mut tracks: Vec<Motion> = Vec::new();
        let mut end = Duration::ZERO;
        let start = now.max(t.now);
        if let Some(rule) = rule {
            if t.repeated(scope, &target, rule)? {
                drop(t);
                self.advance(now);
                return Ok(());
            }
            let displayed = self.displayed.borrow();
            let previous = displayed.as_ref().unwrap_or(&t);
            let source = if previous.scope == scope {
                previous.layers(
                    previous.elapsed(),
                    previous.viewport.unwrap_or(Rect {
                        x: 0.0,
                        y: 0.0,
                        w: 0.0,
                        h: 0.0,
                    }),
                )
            } else {
                Vec::new()
            };
            (tracks, end) = plan(rule, &source, &target)?;
            start
                .checked_add(end)
                .ok_or(TransitionError::InvalidScope)?;
            t.revisions.insert(scope.to_owned(), rule.clone());
        } else if t.scope == scope && t.target == target && t.current.is_none() {
            return Ok(());
        }
        t.retire_contacts(scope, &target, &tracks, !end.is_zero());
        let parent = t.parent;
        let displayed = self.displayed.borrow();
        let exits = tracks.iter().filter(|m| m.exit);
        for motion in exits {
            let key = &motion.layer.key;
            if let Some(frame) = displayed.as_ref()
                && let Some(group) = frame.groups.get(key)
            {
                t.groups
                    .insert(key.clone(), Group::frozen(group.displayed(frame.parent)));
            } else if let Some(group) = t.groups.get_mut(key) {
                group.freeze(parent);
            }
        }
        if let Some(frame) = displayed.as_ref().filter(|f| f.scope == scope) {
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
        for layer in &t.target {
            let blocked = self.blocked(layer.key.as_str());
            if let Some(group) = t.groups.get(&layer.key) {
                for (_, recording) in &group.parts {
                    recording.block(blocked);
                }
            }
        }
    }

    pub(crate) fn reject_backend(&self) -> bool {
        let mut t = self.inner.borrow_mut();
        let Some(key) = t
            .groups
            .iter()
            .find_map(|(k, g)| g.refused.get().map(|_| k.clone()))
        else {
            return false;
        };
        let refusal = (t.scope.clone(), t.current.unwrap_or_default(), key);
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
            operation: "offscreen dimensions",
        };
        Some(Rejected {
            scope,
            revision,
            cause: cause.into(),
        })
    }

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
    for endpoint in [source, target] {
        let mut rest = tracks.as_slice();
        for layer in endpoint {
            let Some(i) = rest.iter().position(|m| m.layer.key == layer.key) else {
                return Err(TransitionError::Missing {
                    key: layer.key.clone(),
                });
            };
            rest = &rest[i + 1..];
        }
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
