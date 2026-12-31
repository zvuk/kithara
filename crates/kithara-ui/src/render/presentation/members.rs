use std::{collections::HashMap, rc::Rc};

use super::{ArtBackend, Contact, InputPolicy, LayerKey, Presentation, Pt, Recording};
#[cfg(feature = "masonry")]
use crate::draw::Transform;
use crate::interact::{LeadPointer, PointerInput, PointerPhase};

impl Presentation {
    #[cfg(any(feature = "iced", test))]
    pub(crate) fn clear_immediate(&self) {
        for other in &self.inner.borrow().others {
            other.clear_immediate();
        }
        for rec in self.inner.borrow().recordings.values() {
            rec.clear();
        }
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn geometry(&self, path: &str) -> Option<(Transform, Transform)> {
        let frame = self.displayed.borrow();
        let t = frame.as_ref()?;
        if let Some(pair) = t.others.iter().find_map(|p| p.geometry(path)) {
            return Some(pair);
        }
        let id = t.recordings.get(path)?.owner.as_ref()?;
        let samples = t.samples(t.viewport?);
        let sample = samples.iter().find(|s| s.layer.key == id.1)?;
        Some((t.parent, sample.layer.state.pose.matrix()))
    }

    pub(crate) fn hover(&self, at: Pt) {
        self.project(at, None, &mut |_| false);
    }

    pub(crate) fn pointer(
        &self,
        pointer: PointerInput,
        mut probe: impl FnMut(Pt) -> bool,
    ) -> Option<bool> {
        if pointer.presses_primary() {
            if let Some(at) = pointer.at {
                self.project(at, None, &mut probe);
            }
            let (owner, nav) = self.winner().unwrap_or((Contact::Outside, false));
            let mut t = self.inner.borrow_mut();
            let cancel = nav && t.retire(true);
            if !t.scope.is_empty() {
                t.contacts.insert(pointer.id, (pointer, owner));
            }
            return Some(cancel);
        }
        if pointer.id == PointerInput::cancel_every().id {
            self.reset_contacts();
        }
        let mut t = self.inner.borrow_mut();
        let pressed = t.contacts.get(&pointer.id).filter(|(p, _)| p.owns(pointer));
        let owner = pressed.map(|(_, o)| o.clone());
        if pressed.is_some_and(|(p, _)| {
            pointer.releases(p.button) || pointer.phase == PointerPhase::Cancel
        }) {
            t.contacts.remove(&pointer.id);
        }
        drop(t);
        if matches!(owner, Some(Contact::Retired)) {
            return None;
        }
        if let Some(at) = pointer.at {
            self.project(at, owner.as_ref(), &mut |_| false);
        }
        Some(false)
    }

    fn project(
        &self,
        at: Pt,
        capture: Option<&Contact>,
        probe: &mut dyn FnMut(Pt) -> bool,
    ) -> Option<()> {
        let active = self.inner.borrow();
        for p in &active.others {
            p.project(at, capture, probe);
        }
        for r in active.recordings.values() {
            r.selected.set(None);
            r.claimed.set(false);
        }
        let shown = self.displayed.borrow();
        let t = shown.as_ref()?;
        let parent = t.parent.unapply(at)?;
        for s in t.samples(t.viewport?).into_iter().rev() {
            let Some(group) = t.groups.get(&s.layer.key) else {
                continue;
            };
            let Some((point, path)) = s.hit(parent, &t.scope, capture) else {
                continue;
            };
            let mut local = point;
            let mut selected = None;
            if t.backend == ArtBackend::Iced {
                let Some(part) = group.picture.iter().rev().find(|p| {
                    path.map_or_else(|| p.contains(point), |path| group.parts[p.slot] == path)
                }) else {
                    continue;
                };
                selected = Some(part.slot);
                local = part.map().unapply(point)?;
                local.x += part.bounds.x;
                local.y += part.bounds.y;
            }
            let mapped = t.parent.apply(local);
            for (slot, name) in group.parts.iter().enumerate() {
                let eligible = selected
                    .is_none_or(|i| i == slot || !group.picture.iter().any(|p| p.slot == slot));
                if eligible && let Some(r) = active.recordings.get(name).filter(|r| !r.blocked()) {
                    r.selected.set(Some(mapped));
                }
            }
            if probe(at) || selected.is_some() {
                break;
            }
        }
        Some(())
    }

    pub(crate) fn reconcile(
        &self,
        paths: HashMap<LayerKey, Vec<String>>,
        hidden: &[String],
        backend: ArtBackend,
        slot: usize,
    ) {
        let data = &mut *self.inner.borrow_mut();
        data.backend = backend;
        if slot > 0 {
            data.slot = slot;
        }
        data.groups
            .retain(|key, _| data.tracks.iter().any(|m| m.exit && m.layer.key == *key));
        let mut previous = std::mem::take(&mut data.recordings);
        if backend == ArtBackend::Iced {
            previous.clear();
        }
        let mut register = |name: &str, owner| {
            let mut r = previous.remove(name).unwrap_or_default();
            r.owner = owner;
            data.recordings.insert(name.to_owned(), r);
        };
        for name in hidden {
            register(name, None);
        }
        for (key, parts) in paths {
            let owner = Rc::new((data.scope.clone(), key.clone()));
            for name in &parts {
                register(name, Some(owner.clone()));
            }
            data.groups.entry(key).or_default().parts = parts;
        }
    }

    pub(crate) fn recording(&self, path: &str) -> Option<Recording> {
        let t = self.inner.borrow();
        let mut r = t
            .recordings
            .get(path)
            .cloned()
            .or_else(|| t.others.iter().find_map(|p| p.recording(path)))?;
        if t.backend == ArtBackend::Iced {
            r.masks = self.masks.clone();
        }
        Some(r)
    }

    pub(crate) fn release_retired(&self, lead: &mut LeadPointer) -> bool {
        let t = self.inner.borrow();
        let cancel = PointerInput::cancel_every();
        !lead.held().is_empty()
            && t.contacts.iter().any(|(&id, (_, owner))| {
                matches!(owner, Contact::Retired) && lead.admits(PointerInput { id, ..cancel })
            })
    }

    pub(crate) fn reset_contacts(&self) {
        self.inner.borrow_mut().contacts.clear();
    }

    pub(crate) fn sync_input(&self) {
        let t = self.inner.borrow();
        for p in &t.others {
            p.sync_input();
        }
        let shown = self.displayed.borrow();
        let policy = shown
            .as_ref()
            .filter(|s| t.current.is_some() && s.current == t.current && s.scope == t.scope)
            .unwrap_or(&t);
        let live = policy.samples(policy.viewport.unwrap_or_default());
        for r in t.recordings.values() {
            let layer = r
                .owner
                .as_ref()
                .and_then(|id| live.iter().find(|s| s.layer.key == id.1));
            r.input.set(layer.map_or(InputPolicy::Blocked, |s| s.input));
            if r.owner.is_none() {
                r.clear();
            }
        }
        if t.backend == ArtBackend::Vello || t.ready.get() {
            drop(t);
            self.inner.borrow_mut().retire(false);
        }
    }

    fn winner(&self) -> Option<(Contact, bool)> {
        let t = self.inner.borrow();
        let mut members = t.recordings.iter();
        let hit = members.find(|(_, r)| r.claimed.get() && !r.excluded());
        let Some((path, r)) = hit else {
            return t.others.iter().find_map(Self::winner);
        };
        let owner = Contact::Layer(r.owner.clone()?, path.clone());
        Some((owner, r.input.get() == InputPolicy::Navigation))
    }
}
