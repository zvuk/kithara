use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

use kithara_platform::{sync::Arc, time::Duration};
use num_traits::cast::AsPrimitive;

use super::{
    Group, InputPolicy, LayerKey, LayerState, Recording, Rejected, Role, Timing, Transition,
    TransitionError,
};
use crate::{
    compile::CompiledUi,
    draw::{Pt, Rect, Transform},
    interact::{PointerId, PointerInput},
    module::{Easing, LayerClip},
    render::{ArtBackend, Ctx},
};

#[path = "members.rs"]
mod members;
#[cfg(test)]
#[path = "tests.rs"]
mod tests;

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
        if !state.clip.map(LayerClip::from).is_none_or(LayerClip::valid) {
            return Err(self.invalid("clip"));
        }
        let m = state.pose.matrix();
        let matrix = [m.xx, m.xy, m.yx, m.yy, m.dx, m.dy];
        let valid = state.pose.validate_track(None, !self.decorative).is_ok();
        if !valid || !matrix.into_iter().all(f32::is_finite) {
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

    fn done(&self, at: Duration) -> bool {
        at.saturating_sub(self.timing.delay) >= self.timing.duration
    }

    fn validate(&self) -> Result<Duration, TransitionError> {
        let interactive = !self.layer.decorative && self.input != InputPolicy::Blocked;
        for state in [self.from, self.to] {
            Endpoint::new(self.layer.key.clone(), state, !interactive).validate()?;
        }
        self.from
            .pose
            .validate_track(Some(&self.to.pose), interactive)
            .map_err(|e| self.layer.invalid(e.field))?;
        let outside = |n: f32| !(0.0..=1.0).contains(&n);
        if let Easing::Cubic { x1, x2, y1, y2 } = self.timing.easing
            && [x1, x2, y1, y2].into_iter().any(outside)
        {
            return Err(self.layer.invalid("easing"));
        }
        let t = self.timing;
        if t.duration.is_zero() {
            return Ok(Duration::ZERO);
        }
        t.duration
            .checked_add(t.delay)
            .ok_or_else(|| self.layer.invalid("duration"))
    }
}

#[derive(Clone, Debug)]
struct Sample {
    layer: Endpoint,
    input: InputPolicy,
    clip: Option<Rect>,
}

impl Sample {
    fn hit<'a>(
        &self,
        at: Pt,
        scope: &str,
        capture: Option<&'a Contact>,
    ) -> Option<(Pt, Option<&'a str>)> {
        let path = match capture {
            Some(Contact::Layer(id, path)) if id.0 == scope && id.1 == self.layer.key => {
                Some(path.as_str())
            }
            Some(_) => return None,
            None if self.input == InputPolicy::Blocked || !self.clip?.contains(at) => return None,
            None => None,
        };
        Some((self.layer.state.pose.matrix().unapply(at)?, path))
    }
}

#[derive(Clone, Debug)]
enum Contact {
    Outside,
    Layer(Rc<(String, LayerKey)>, String),
    Retired,
}

#[derive(Clone, Debug, Default)]
struct Timeline {
    ready: Rc<Cell<bool>>,
    stale: usize,
    contacts: HashMap<PointerId, (PointerInput, Contact)>,
    parent: Transform,
    backend: ArtBackend,
    branches: Vec<usize>,
    document: Option<Rc<CompiledUi>>,
    view: crate::view::ViewState,
    others: Vec<Presentation>,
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
    fn elapsed(&self) -> Duration {
        self.now.saturating_sub(self.started)
    }

    fn moving(&self) -> bool {
        let at = self.elapsed();
        self.tracks
            .iter()
            .any(|m| at >= m.timing.delay && !m.done(at))
    }

    fn refused(&self) -> Option<(String, u64, LayerKey)> {
        if let Some((key, _)) = self.groups.iter().find(|(_, g)| g.refused.get().is_some()) {
            let revision = self.current.unwrap_or_default();
            return Some((self.scope.clone(), revision, key.clone()));
        }
        self.others
            .iter()
            .find_map(|p| p.prepared.borrow().as_ref()?.refused())
    }

    fn repeats(
        &self,
        scope: &str,
        target: &[Endpoint],
        rule: Option<&Transition>,
    ) -> Result<bool, TransitionError> {
        let revision = rule.map(|r| r.revision);
        let same = self.scope == scope && self.target == target && self.current == revision;
        let Some(rule) = rule else { return Ok(same) };
        if scope.trim().is_empty() || rule.scope != scope {
            return Err(TransitionError::InvalidScope);
        }
        match self.revisions.get(scope) {
            Some(old) if old.revision < rule.revision => Ok(false),
            Some(old) if same && old == rule => Ok(true),
            Some(_) => Err(TransitionError::StaleRevision),
            None => Ok(false),
        }
    }

    fn retire(&mut self, all: bool) {
        for (_, owner) in self.contacts.values_mut() {
            let Contact::Layer(id, path) = owner else {
                continue;
            };
            let live = self
                .recordings
                .get(path)
                .cloned()
                .or_else(|| self.others.iter().find_map(|p| p.recording(path)));
            if all || !live.is_some_and(|r| r.owner.as_ref() == Some(id) && !r.blocked()) {
                *owner = Contact::Retired;
            }
        }
    }

    fn samples(&self, viewport: Rect) -> Vec<Sample> {
        let at = self.elapsed();
        let mut samples: Vec<Sample> = Vec::with_capacity(self.tracks.len().max(self.target.len()));
        let mut push = |layer: &Endpoint, state: LayerState, mut input| {
            if layer.decorative || state.opacity <= 0.0 {
                input = InputPolicy::Blocked;
            }
            samples.push(Sample {
                layer: Endpoint::new(layer.key.clone(), state, layer.decorative),
                input,
                clip: viewport.intersect(state.clip.unwrap_or(viewport)),
            });
        };
        if self.tracks.is_empty() {
            for layer in &self.target {
                push(layer, layer.state, InputPolicy::Destination);
            }
        }
        for m in &self.tracks {
            let state = m.at(at, viewport);
            if m.exit && (state.opacity == 0.0 || m.done(at)) {
                continue;
            }
            let input = match (m.exit, m.done(at)) {
                (true, _) => InputPolicy::Blocked,
                (_, true) => InputPolicy::Destination,
                _ => m.input,
            };
            push(&m.layer, state, input);
        }
        samples
    }
}

/// One host clock and the last acknowledged layer states.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Presentation {
    inner: Rc<RefCell<Timeline>>,
    pub(crate) masks: Rc<RefCell<super::document::Masks>>,
    displayed: Rc<RefCell<Option<Timeline>>>,
    prepared: Rc<RefCell<Option<Timeline>>>,
}

impl Presentation {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn active_rule(&self) -> Option<Transition> {
        let t = self.inner.borrow();
        t.current.and_then(|_| t.revisions.get(&t.scope).cloned())
    }

    pub(super) fn admit_stage(
        &self,
        ctx: Ctx<'_, '_>,
        scope: &str,
        stage: super::document::Stage,
        rule: Option<&Transition>,
        backend: ArtBackend,
        (branches, others): (Vec<usize>, Vec<Self>),
    ) -> Result<(), TransitionError> {
        let t = self.inner.borrow();
        let same_doc = t.document.as_deref() == Some(ctx.ui);
        let repeated = rule.is_some_and(|r| t.scope == scope && t.current == Some(r.revision));
        let changed = !same_doc
            || t.branches != branches
            || stage
                .parts
                .iter()
                .any(|(key, names)| t.groups.get(key).is_none_or(|g| &g.parts != names))
            || t.others.len() != others.len()
            || t.others.iter().zip(&others).any(|(a, b)| {
                let (a, b) = (a.inner.borrow(), b.inner.borrow());
                a.scope != b.scope
                    || a.target != b.target
                    || b.groups
                        .iter()
                        .any(|(k, g)| a.groups.get(k).is_none_or(|old| g.parts != old.parts))
            });
        if repeated && changed {
            return Err(TransitionError::StaleRevision);
        }
        let changed = backend == ArtBackend::Iced && (changed || t.view != *ctx.view);
        drop(t);
        self.submit(scope, stage.layers, rule, ctx.clock.elapsed)?;
        self.reconcile(stage.parts, &stage.hidden, backend, stage.slot);
        let mut t = self.inner.borrow_mut();
        if changed {
            t.view.clone_from(ctx.view);
            self.invalidate(&mut t);
        }
        if changed || t.document.is_none() {
            t.document =
                (rule.is_some() || backend == ArtBackend::Iced).then(|| Rc::new(ctx.ui.clone()));
        }
        t.branches = branches;
        t.others = others;
        if scope.is_empty() {
            t.viewport = None;
            self.prepared.replace(Some(t.clone()));
        }
        Ok(())
    }

    pub(crate) fn advance(&self, now: Duration) {
        let mut t = self.inner.borrow_mut();
        let before = t.elapsed();
        t.now = t.now.max(now);
        let after = t.elapsed();
        t.dirty |= after > before
            && t.tracks
                .iter()
                .any(|m| after > m.timing.delay && !m.done(before));
    }

    #[cfg(any(feature = "masonry", test))]
    pub(crate) fn candidate(&self) -> Self {
        Self {
            inner: Rc::new(self.inner.borrow().clone().into()),
            masks: Rc::default(),
            prepared: Rc::new(self.prepared.borrow().clone().into()),
            displayed: Rc::clone(&self.displayed),
        }
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn commit(&self, candidate: &Self) {
        let (mut a, mut b) = (self.inner.borrow_mut(), candidate.inner.borrow_mut());
        for (p, q) in a.others.iter().zip(&b.others) {
            if Rc::ptr_eq(&p.inner, &q.inner) {
                continue;
            }
            p.commit(q);
        }
        std::mem::swap(&mut a.others, &mut b.others);
        std::mem::swap(&mut *a, &mut *b);
        self.prepared.swap(&candidate.prepared);
    }

    pub(crate) fn complete_frame(&self) -> bool {
        if self.inner.borrow().stale > 0 {
            self.inner.borrow_mut().stale -= 1;
            return true;
        }
        for other in &self.inner.borrow().others {
            other.complete_frame();
        }
        let Some(mut frame) = self.prepared.take() else {
            return self.needs_frame();
        };
        let mut t = self.inner.borrow_mut();
        if frame.elapsed() >= frame.end {
            for state in [&mut frame, &mut *t] {
                state.tracks.clear();
                let live = &state.target;
                state.groups.retain(|k, _| live.iter().any(|e| &e.key == k));
            }
        }
        t.dirty = t.now > frame.now && !t.tracks.is_empty();
        frame.ready.set(true);
        frame.dirty = false;
        frame.stale = 0;
        frame.contacts.clear();
        frame.refusal = None;
        *self.displayed.borrow_mut() = Some(frame);
        let backend = t.backend;
        drop(t);
        self.sync_input();
        crate::backends::uploads::trim(backend);
        self.needs_frame()
    }

    #[cfg(any(feature = "masonry", test))]
    pub(crate) fn discard_frame(&self) {
        self.prepared.take();
        let t = self.inner.borrow();
        t.others.iter().for_each(Self::discard_frame);
    }

    fn invalidate(&self, t: &mut Timeline) {
        t.stale += usize::from(self.prepared.take().is_some_and(|f| f.viewport.is_some()));
        t.ready = Rc::default();
        t.dirty = true;
    }

    pub(crate) fn matches(&self, scope: &str) -> bool {
        self.inner.borrow().scope == scope
    }

    #[must_use]
    pub fn needs_frame(&self) -> bool {
        let t = self.inner.borrow();
        t.dirty || t.moving() || t.others.iter().any(Self::needs_frame)
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn needs_mount(&self, candidate: &Self) -> bool {
        let (a, b) = (self.inner.borrow(), candidate.inner.borrow());
        let mut peers = a.others.iter().zip(&b.others);
        let missing = |name| !a.recordings.contains_key(name);
        a.scope != b.scope
            || a.branches != b.branches
            || a.others.len() != b.others.len()
            || peers.any(|(p, q)| p.needs_mount(q))
            || b.recordings.keys().any(missing)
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
        mut draw: impl FnMut(LayerState, Rect, &Group),
    ) {
        let mut pending = self.prepared.borrow_mut();
        let frame = pending.get_or_insert_with(|| {
            let mut t = self.inner.borrow().clone();
            t.parent = parent;
            t.viewport = Some(viewport);
            for group in t.groups.values_mut() {
                group.refused = Arc::default();
                group.record(parent, &t.recordings);
            }
            t
        });
        for sample in frame.samples(frame.viewport.unwrap_or(viewport)) {
            let Some(clip) = sample.clip.filter(|_| sample.layer.state.opacity > 0.0) else {
                continue;
            };
            if let Some(group) = frame.groups.get(&sample.layer.key) {
                draw(sample.layer.state, clip, group);
            }
        }
    }

    pub(super) fn peer(&self, name: &str) -> Self {
        let Some(old) = self.stage(name) else {
            return Self::new();
        };
        let detach = |mut t: Timeline| {
            t.document = None;
            t.stale = 0;
            t.contacts.clear();
            t.others.clear();
            t
        };
        Self {
            inner: Rc::new(detach(old.inner.borrow().clone()).into()),
            displayed: Rc::new(old.displayed.borrow().clone().map(detach).into()),
            ..Self::default()
        }
    }

    #[cfg(feature = "iced")]
    pub(crate) fn ready(&self) -> Rc<Cell<bool>> {
        self.inner.borrow().ready.clone()
    }

    pub(crate) fn reject_backend(&self) {
        let mut t = self.inner.borrow_mut();
        let refused = self.prepared.borrow().as_ref().and_then(Timeline::refused);
        let Some(refusal) = refused.filter(|_| t.stale == 0) else {
            return;
        };
        self.prepared.take();
        let mut prior = self.displayed.borrow().clone().unwrap_or_default();
        prior.contacts = std::mem::take(&mut t.contacts);
        prior.refusal = Some(refusal);
        *t = prior;
        drop(t);
        self.sync_input();
    }

    #[cfg(any(feature = "masonry", test))]
    pub(crate) fn replacement(&self) -> Self {
        let source = self.inner.borrow();
        let isolate = |stage: &Self| {
            let next = stage.candidate();
            for r in next.inner.borrow_mut().recordings.values_mut() {
                let old = std::mem::take(r);
                let down = source.contacts.values().find_map(|(p, owner)| match owner {
                    Contact::Layer(id, _) if Some(id) == old.owner.as_ref() => p.at,
                    _ => None,
                });
                r.selected.set(down);
            }
            next
        };
        let next = isolate(self);
        for peer in &mut next.inner.borrow_mut().others {
            *peer = isolate(peer);
        }
        next
    }

    pub(crate) fn slot(&self, count: usize) -> usize {
        self.inner.borrow().slot.min(count)
    }

    pub(crate) fn stage(&self, name: &str) -> Option<Self> {
        let t = self.inner.borrow();
        let mut stages = std::iter::once(self).chain(&t.others);
        stages.find(|p| p.matches(name)).cloned()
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
        if t.repeats(scope, &target, rule)? {
            drop(t);
            self.advance(now);
            return Ok(());
        }
        let (mut tracks, mut end) = (Vec::new(), Duration::ZERO);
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
            let source = previous
                .and_then(|f| Some(f.samples(f.viewport?)))
                .unwrap_or_default();
            (tracks, end) = plan(rule, &source, &target)?;
            start
                .checked_add(end)
                .ok_or(TransitionError::InvalidScope)?;
            t.revisions.insert(scope.to_owned(), rule.clone());
        }
        self.invalidate(&mut t);
        if let Some(frame) = previous {
            t.slot = frame.slot.saturating_sub(frame.target.len());
            for key in tracks.iter().filter(|m| m.exit).map(|m| &m.layer.key) {
                if let Some(group) = frame.groups.get(key) {
                    let frozen = t.groups.entry(key.clone()).or_default();
                    frozen.parts.clear();
                    frozen.picture = group.picture.clone();
                }
            }
        }
        t.document = None;
        t.scope = scope.to_owned();
        t.target = target;
        t.current = rule.map(|r| r.revision);
        t.started = start;
        t.now = start;
        t.end = end;
        t.tracks = if end.is_zero() { Vec::new() } else { tracks };
        Ok(())
    }

    /// Take a preparation failure if the host skipped acknowledgment.
    #[must_use]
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

    /// Check the device result before accepting the prepared frame.
    ///
    /// # Errors
    /// Returns the refused candidate and keeps the last displayed frame.
    pub fn try_complete_frame(&self) -> Result<bool, Rejected> {
        self.take_error()
            .map_or_else(|| Ok(self.complete_frame()), Err)
    }

    #[cfg(feature = "iced")]
    pub(crate) fn wait(&self) -> Option<Duration> {
        let t = self.inner.borrow();
        t.moving()
            .then_some(Duration::ZERO)
            .or_else(|| self.next_deadline().map(|at| at.saturating_sub(t.now)))
    }
}

fn plan(
    rule: &Transition,
    source: &[Sample],
    target: &[Endpoint],
) -> Result<(Vec<Motion>, Duration), TransitionError> {
    let mut tracks: Vec<Motion> = Vec::new();
    let mut end = Duration::ZERO;
    for track in &rule.tracks {
        let key = &track.key;
        if tracks.iter().any(|m: &Motion| m.layer.key == *key) {
            return Err(TransitionError::Duplicate { key: key.clone() });
        }
        let old = source.iter().map(|s| &s.layer).find(|e| e.key == *key);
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
        end = end.max(motion.validate()?);
        tracks.push(motion);
    }
    for (index, Sample { layer, .. }) in source.iter().enumerate() {
        if tracks.iter().any(|m| m.layer.key == layer.key)
            || target.iter().any(|e| e.key == layer.key)
        {
            continue;
        }
        let mut to = layer.state;
        to.opacity = 0.0;
        let exit = Motion {
            layer: layer.clone(),
            from: layer.state,
            to,
            timing: Timing::builder().duration(end).build(),
            input: InputPolicy::Blocked,
            exit: true,
        };
        tracks.insert(index.min(tracks.len()), exit);
    }
    check_capacity(tracks.len())?;
    for Endpoint { key, .. } in target {
        if tracks.iter().all(|m| m.layer.key != *key) {
            return Err(TransitionError::Missing { key: key.clone() });
        }
    }
    Ok((tracks, end))
}

fn check_capacity(count: usize) -> Result<(), TransitionError> {
    if count > consts::KEY_LIMIT {
        return Err(TransitionError::Capacity { count });
    }
    Ok(())
}

fn validate_target(target: &[Endpoint]) -> Result<(), TransitionError> {
    check_capacity(target.len())?;
    for (i, layer) in target.iter().enumerate() {
        layer.validate()?;
        let key = &layer.key;
        if target[..i].iter().any(|l| l.key == *key) {
            return Err(TransitionError::Duplicate { key: key.clone() });
        }
    }
    Ok(())
}
