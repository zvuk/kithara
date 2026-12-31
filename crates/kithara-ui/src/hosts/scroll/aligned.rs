use std::collections::HashSet;

use kithara_platform::time::Duration;
use num_traits::cast::AsPrimitive;

use super::Window;
use crate::{
    draw::Pt,
    hosts::controls::PressTarget,
    interact::{
        Input, Key, Outcome, PointerId, PointerInput, PointerPhase, Scroll, ScrollAxis,
        recognizers::wheel,
    },
    render::{Published, ScrollPhase, ScrollPosition, ScrollSnap, SnapMode, UiEvent},
};

mod consts {
    use kithara_platform::time::Duration;

    pub(super) const STOP_TIME: Duration = Duration::from_millis(100);
}

#[derive(Clone)]
pub(super) struct Alignment {
    path: String,
    binding: ScrollSnap,
    anchor: Option<String>,
    accepted: usize,
    viewport: f32,
    valid: bool,
    motion: Motion,
}

#[derive(Clone, Copy)]
enum Motion {
    Idle,
    Contact(Contact),
    Retired(PointerId),
    Coast {
        from: f32,
        target: usize,
        elapsed: Duration,
    },
}

#[derive(Clone, Copy)]
struct Contact {
    id: PointerId,
    child: PressTarget,
    start: f32,
    origin: f32,
    sample_age: Duration,
    hold_age: Duration,
    hold_armed: bool,
    velocity: f32,
    moved: bool,
}

impl Contact {
    fn outcome(self) -> Outcome<Published> {
        if self.child == PressTarget::Child {
            Outcome::IGNORED
        } else {
            Outcome::captured()
        }
    }
}

impl Alignment {
    fn accept(&mut self, next: usize) -> bool {
        let previous = std::mem::replace(&mut self.accepted, next);
        self.binding.keys[previous] != self.binding.keys[next]
    }

    fn accepts(&mut self, path: &str, binding: &ScrollSnap) -> bool {
        if self.path != path {
            return false;
        }
        if self.valid
            && binding.selected.is_some()
            && binding.selected == self.binding.keys.get(self.accepted).copied()
        {
            self.binding.selected = binding.selected;
        }
        if self.binding.slots != binding.slots {
            if matches!(self.motion, Motion::Contact(_))
                && let Some(path) = &self.anchor
                && self.binding.slots.get(path) != binding.slots.get(path)
            {
                return false;
            }
            self.binding.slots.clone_from(&binding.slots);
        }
        self.binding == *binding
    }

    fn aligned(&self, index: usize) -> f32 {
        AsPrimitive::<f32>::as_(index) * self.pitch()
    }

    fn along(&self, point: Pt) -> f32 {
        match self.binding.axis {
            ScrollAxis::Horizontal => point.x,
            ScrollAxis::Vertical => point.y,
        }
    }

    fn can_resume(&self, binding: &ScrollSnap, accepted: usize) -> bool {
        self.binding.axis == binding.axis
            && self.binding.snap == binding.snap
            && self.accepted == accepted
    }

    fn cancel_item(&self, offset: f32) -> Option<Published> {
        let Motion::Contact(Contact {
            child: PressTarget::Pending(key),
            ..
        }) = self.motion
        else {
            return None;
        };
        self.event(offset, ScrollPhase::Cancel { key }).value()
    }

    fn event(&self, offset: f32, phase: ScrollPhase) -> Outcome<Published> {
        self.position(offset)
            .map_or_else(Outcome::captured, |position| {
                Outcome::set(Published::Host(UiEvent::Scroll {
                    position,
                    phase,
                    path: self.path.clone(),
                }))
            })
    }

    fn frame(&mut self, offset: &mut f32, step: Duration, inclusive: bool) -> Option<Published> {
        let Motion::Coast {
            from,
            target,
            elapsed,
        } = self.motion
        else {
            if let Motion::Contact(contact) = &mut self.motion {
                contact.sample_age = contact.sample_age.saturating_add(step);
                if !contact.hold_armed {
                    contact.hold_armed = true;
                    return None;
                }
                contact.hold_age = contact.hold_age.saturating_add(step);
                if let Some(key) =
                    contact
                        .child
                        .hold(contact.hold_age, self.binding.hold, inclusive)
                {
                    return self.event(*offset, ScrollPhase::Hold { key }).value();
                }
            }
            return None;
        };
        let elapsed = elapsed.saturating_add(step);
        let end = self.aligned(target);
        if elapsed >= self.binding.max_coast {
            self.motion = Motion::Idle;
            *offset = end;
            let changed = self.accept(target);
            return self.event(end, ScrollPhase::Rest { changed }).value();
        }
        self.motion = Motion::Coast {
            from,
            target,
            elapsed,
        };
        let remaining = 1.0 - elapsed.as_secs_f32() / self.binding.max_coast.as_secs_f32();
        let next = end + (from - end) * remaining * remaining;
        if next == *offset {
            return None;
        }
        *offset = next;
        self.event(next, ScrollPhase::Motion).value()
    }

    fn leading(&self) -> f32 {
        match self.binding.snap {
            SnapMode::Item { extent, band } => self.viewport * band - extent * 0.5,
            SnapMode::Page => 0.0,
        }
    }

    fn nearest(&self, offset: f32) -> usize {
        let index: usize = (offset / self.pitch()).round().as_();
        index.min(self.last())
    }

    fn pitch(&self) -> f32 {
        match self.binding.snap {
            SnapMode::Item { extent, .. } => extent,
            SnapMode::Page => self.viewport,
        }
    }

    fn pointer(
        &mut self,
        offset: &mut f32,
        pointer: PointerInput,
        slot: Option<String>,
        watch: bool,
    ) -> Outcome<Published> {
        if pointer.presses_primary() {
            if matches!(self.motion, Motion::Contact(_)) {
                return Outcome::captured();
            }
            let Some(origin) = pointer
                .at
                .map(|at| self.along(at))
                .filter(|at| at.is_finite())
            else {
                return Outcome::IGNORED;
            };
            let key = slot
                .as_ref()
                .and_then(|path| self.binding.slots.get(path))
                .copied();
            self.anchor = slot;
            let contact = Contact {
                id: pointer.id,
                start: *offset,
                origin,
                sample_age: Duration::ZERO,
                hold_age: Duration::ZERO,
                hold_armed: key.is_none() || self.binding.hold.is_none(),
                child: if watch {
                    PressTarget::Child
                } else {
                    key.map_or(PressTarget::Free, PressTarget::Pending)
                },
                velocity: 0.0,
                moved: false,
            };
            self.motion = Motion::Contact(contact);
            return contact.outcome();
        }
        let Motion::Contact(mut contact) = self.motion else {
            return Outcome::IGNORED;
        };
        if pointer.id != contact.id {
            return Outcome::IGNORED;
        }
        let ignored = contact.outcome();
        if pointer.is_other_button() {
            return ignored;
        }
        match pointer.phase {
            PointerPhase::Up | PointerPhase::DoubleClick => self.release(*offset, contact),
            PointerPhase::Cancel if contact.child == PressTarget::Child => {
                self.release(*offset, contact)
            }
            PointerPhase::Cancel => {
                self.motion = Motion::Idle;
                *offset = self.aligned(self.accepted);
                contact.child.take().map_or_else(Outcome::captured, |key| {
                    self.event(*offset, ScrollPhase::Cancel { key })
                })
            }
            PointerPhase::Move | PointerPhase::MoveLongPress => {
                let Some(at) = pointer
                    .at
                    .map(|at| self.along(at))
                    .filter(|at| at.is_finite())
                else {
                    return ignored;
                };
                let distance = contact.origin - at;
                if contact.child == PressTarget::Held
                    || (!contact.moved && distance.abs() < self.binding.threshold)
                {
                    return ignored;
                }
                if contact.child == PressTarget::Child {
                    contact.child = PressTarget::Free;
                    contact.moved = true;
                }
                self.anchor = None;
                let cancelled = contact.child.take();
                let next = (contact.start + distance).clamp(0.0, self.aligned(self.last()));
                if next == *offset {
                    self.motion = Motion::Contact(contact);
                    return cancelled.map_or_else(Outcome::captured, |key| {
                        self.event(next, ScrollPhase::Cancel { key })
                    });
                }
                contact.velocity = if contact.sample_age.is_zero() {
                    0.0
                } else {
                    (next - *offset) / contact.sample_age.as_secs_f32()
                };
                contact.sample_age = Duration::ZERO;
                contact.moved = true;
                self.motion = Motion::Contact(contact);
                *offset = next;
                self.event(
                    next,
                    cancelled.map_or(ScrollPhase::Motion, |key| ScrollPhase::Cancel { key }),
                )
            }
            _ => ignored,
        }
    }

    fn position(&self, offset: f32) -> Option<ScrollPosition> {
        if self.empty() {
            return None;
        }
        let key = *self.binding.keys.get(self.nearest(offset))?;
        let travel = self.aligned(self.last());
        let progress = if travel > 0.0 {
            (offset / travel).clamp(0.0, 1.0)
        } else {
            0.0
        };
        Some(ScrollPosition {
            key,
            offset,
            progress,
        })
    }

    fn release(&mut self, offset: f32, mut contact: Contact) -> Outcome<Published> {
        if !contact.moved {
            self.motion = if offset == self.aligned(self.accepted) {
                Motion::Idle
            } else {
                Motion::Coast {
                    from: offset,
                    target: self.accepted,
                    elapsed: Duration::ZERO,
                }
            };
            if contact.child == PressTarget::Child {
                return Outcome::IGNORED;
            }
            if let Some(key) = contact
                .child
                .hold(contact.hold_age, self.binding.hold, true)
            {
                return self.event(offset, ScrollPhase::Hold { key });
            }
            return contact.child.take().map_or_else(Outcome::captured, |key| {
                self.event(offset, ScrollPhase::Tap { key })
            });
        }
        let velocity = if contact.sample_age >= consts::STOP_TIME {
            0.0
        } else {
            contact.velocity
        };
        let distance = velocity * self.binding.max_coast.as_secs_f32() * 0.5;
        let target = self.nearest(offset + distance);
        self.motion = Motion::Coast {
            from: offset,
            target,
            elapsed: Duration::ZERO,
        };
        let changed = self.accept(self.nearest(offset));
        self.event(offset, ScrollPhase::Release { changed })
    }

    fn step(&self, input: Input<'_>, accum: &mut f32) -> Option<usize> {
        let next = match input {
            Input::KeyPressed { key: Key::Home, .. } => 0,
            Input::KeyPressed { key: Key::End, .. } => self.last(),
            Input::KeyPressed { key, .. } => match (self.binding.axis, key) {
                (_, Key::PageUp)
                | (ScrollAxis::Vertical, Key::ArrowUp)
                | (ScrollAxis::Horizontal, Key::ArrowLeft) => self.accepted.saturating_sub(1),
                (_, Key::PageDown)
                | (ScrollAxis::Vertical, Key::ArrowDown)
                | (ScrollAxis::Horizontal, Key::ArrowRight) => self.accepted + 1,
                _ => return None,
            },
            Input::Wheel(scroll) => {
                let delta = scroll.delta(self.binding.axis);
                let y = if delta == 0.0 { scroll.y() } else { delta };
                if !y.is_finite() || y == 0.0 {
                    return None;
                }
                let projected = if scroll.is_pixels() {
                    Scroll::Pixels { y, x: 0.0 }
                } else {
                    Scroll::lines(y)
                };
                self.accepted
                    .saturating_add_signed(wheel::steps(accum, projected).as_())
            }
            _ => return None,
        };
        Some(next.min(self.last()))
    }

    delegate::delegate! {
        to self.binding.keys {
            #[expr(!self.valid || $)]
            #[call(is_empty)]
            fn empty(&self) -> bool;
            #[expr($.saturating_sub(1))]
            #[call(len)]
            fn last(&self) -> usize;
        }
    }
}

impl Window {
    pub(crate) fn slot_identity(&self, path: &str) -> Option<(String, u64)> {
        let snap = self.snap.as_ref()?;
        let key = snap.binding.slot_key(path)?;
        Some((snap.path.clone(), key))
    }

    pub(crate) fn coasting(&self) -> bool {
        self.snap
            .as_ref()
            .is_some_and(|snap| matches!(snap.motion, Motion::Coast { .. }))
    }

    pub(crate) fn arrest_coast(&mut self) {
        if let Some(snap) = &mut self.snap
            && matches!(snap.motion, Motion::Coast { .. })
        {
            snap.motion = Motion::Coast {
                from: self.offset,
                target: snap.accepted,
                elapsed: Duration::ZERO,
            };
        }
    }

    pub(crate) fn advance(&mut self, elapsed: Duration, inclusive: bool) -> Option<Published> {
        self.snap
            .as_mut()?
            .frame(&mut self.offset, elapsed, inclusive)
    }

    pub(crate) fn bind(
        &mut self,
        path: &str,
        binding: Option<&ScrollSnap>,
    ) -> (bool, Option<Published>) {
        let Some(binding) = binding else {
            let Some(snap) = self.snap.take() else {
                return (false, None);
            };
            let cancelled = snap.cancel_item(self.offset);
            *self = Self::new();
            return (true, cancelled);
        };
        if self
            .snap
            .as_mut()
            .is_some_and(|snap| snap.accepts(path, binding))
        {
            return (false, None);
        }
        let cancelled = self
            .snap
            .as_ref()
            .and_then(|snap| snap.cancel_item(self.offset));
        let mut motion = self.contact().map_or(Motion::Idle, Motion::Retired);
        let prior = self.snap.as_ref().filter(|snap| snap.path == path);
        let key =
            if prior.is_some_and(|snap| snap.valid && snap.binding.selected == binding.selected) {
                prior.and_then(|snap| snap.binding.keys.get(snap.accepted).copied())
            } else {
                binding.selected
            };
        let selected = binding
            .selected
            .and_then(|id| binding.keys.iter().position(|k| *k == id));
        let accepted = binding
            .keys
            .iter()
            .position(|k| Some(*k) == key)
            .or(selected)
            .unwrap_or_default();
        let mut unique = HashSet::with_capacity(binding.keys.len());
        let invalid = matches!(binding.snap, SnapMode::Item { extent, band }
            if !extent.is_finite() || extent <= 0.0 || !(0.0..=1.0).contains(&band));
        let valid = !invalid
            && (binding.selected.is_none() || selected.is_some())
            && binding.keys.iter().all(|key| unique.insert(*key))
            && !binding.max_coast.is_zero()
            && binding.threshold.is_finite()
            && binding.threshold > 0.0
            && binding.hold != Some(Duration::ZERO);
        let mut anchor = None;
        if let (Some(old), Some(slot)) = (prior, self.watched())
            && old.binding.slot_key(slot) == binding.slot_key(slot)
        {
            motion = Motion::Idle;
            if valid && old.can_resume(binding, accepted) {
                motion = old.motion;
                anchor = old.anchor.clone();
            }
        }
        let snap = Alignment {
            binding: binding.clone(),
            anchor,
            path: path.to_owned(),
            accepted,
            viewport: prior.map_or(0.0, |snap| snap.viewport),
            motion,
            valid,
        };
        *self = Self::new();
        if !snap.empty() {
            self.offset = snap.aligned(accepted);
        }
        self.snap = Some(Box::new(snap));
        (true, cancelled)
    }

    pub(crate) fn contact(&self) -> Option<PointerId> {
        match self.snap.as_ref()?.motion {
            Motion::Contact(contact) => Some(contact.id),
            Motion::Retired(id) => Some(id),
            _ => None,
        }
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn inherit_contact(&mut self, old: &Self) -> bool {
        let (Some(next), Some(mut previous)) = (&mut self.snap, old.snap.clone()) else {
            return false;
        };
        if !previous.accepts(&next.path, &next.binding) {
            return false;
        }
        next.motion = previous.motion;
        next.anchor = previous.anchor;
        self.offset = old.offset;
        true
    }

    pub(crate) fn has_contact(&self, id: PointerId) -> bool {
        self.contact() == Some(id)
    }

    pub(crate) fn needs_tick(&self) -> bool {
        self.snap.as_ref().is_some_and(|snap| match snap.motion {
            Motion::Coast { .. } => true,
            Motion::Contact(c) => {
                matches!(c.child, PressTarget::Pending(_)) && snap.binding.hold.is_some()
            }
            Motion::Idle | Motion::Retired(_) => false,
        })
    }

    pub(crate) fn placement(&mut self, content: Pt, size: Pt) -> Pt {
        let Some(snap) = &mut self.snap else {
            return Pt {
                x: 0.0,
                y: -self.measured(content.y, size.y),
            };
        };
        if snap.empty() {
            return Pt { x: 0.0, y: 0.0 };
        }
        let extent = snap.along(size);
        if extent != snap.viewport {
            let previous = snap.viewport;
            snap.viewport = extent;
            if previous > 0.0 && matches!(snap.binding.snap, SnapMode::Page) {
                let scale = extent / previous;
                self.offset *= scale;
                match &mut snap.motion {
                    Motion::Coast { from, .. } => *from *= scale,
                    Motion::Contact(contact) => contact.start *= scale,
                    _ => self.offset = snap.aligned(snap.accepted),
                }
            } else if previous == 0.0 {
                self.offset = snap.aligned(snap.accepted);
            }
        }
        let start = snap.leading() - self.offset;
        match snap.binding.axis {
            ScrollAxis::Horizontal => Pt { x: start, y: 0.0 },
            ScrollAxis::Vertical => Pt { x: 0.0, y: start },
        }
    }

    pub(crate) fn slot(&self, mut hits: impl FnMut(&str) -> bool) -> Option<String> {
        let binding = &self.snap.as_ref()?.binding;
        binding
            .slots
            .keys()
            .find(|path| hits(path) && binding.slot_key(path).is_some())
            .cloned()
    }

    pub(crate) fn snap_input(
        &mut self,
        input: Input<'_>,
        slot: Option<String>,
    ) -> Outcome<Published> {
        let Some(snap) = self.snap.as_mut() else {
            return Outcome::IGNORED;
        };
        if let Input::Pointer(pointer) = input
            && matches!(pointer.phase, PointerPhase::Up | PointerPhase::DoubleClick)
            && pointer.is_other_button()
        {
            return Outcome::IGNORED;
        }
        if let Motion::Retired(id) = snap.motion
            && let Input::Pointer(pointer) = input
            && pointer.id == id
        {
            if matches!(
                pointer.phase,
                PointerPhase::Up
                    | PointerPhase::Cancel
                    | PointerPhase::DoubleClick
                    | PointerPhase::Down
            ) {
                snap.motion = Motion::Idle;
            }
            if !pointer.presses_primary() {
                return Outcome::captured();
            }
        }
        if snap.empty() {
            return Outcome::IGNORED;
        }
        if let Input::Pointer(pointer) = input {
            return snap.pointer(&mut self.offset, pointer, slot, false);
        }
        let Some(index) = snap.step(input, &mut self.accum) else {
            return Outcome::IGNORED;
        };
        if matches!(snap.motion, Motion::Contact(_)) || !snap.accept(index) {
            return Outcome::captured();
        }
        snap.motion = Motion::Idle;
        self.offset = snap.aligned(index);
        snap.event(self.offset, ScrollPhase::Rest { changed: true })
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn stop_watching(&mut self) {
        if self.watched().is_some()
            && let Some(snap) = &mut self.snap
        {
            snap.motion = Motion::Idle;
            snap.anchor = None;
        }
    }

    pub(crate) fn watch_child(&mut self, press: PointerInput, slot: String) -> Outcome<Published> {
        let Some(snap) = &mut self.snap else {
            return Outcome::IGNORED;
        };
        snap.pointer(&mut self.offset, press, Some(slot), true)
    }

    pub(crate) fn watched(&self) -> Option<&str> {
        let snap = self.snap.as_ref()?;
        snap.anchor.as_deref().filter(
            |_| matches!(snap.motion, Motion::Contact(press) if press.child == PressTarget::Child),
        )
    }

    delegate::delegate! {
        to self.snap {
            #[expr($.is_some_and(Alignment::empty))]
            #[call(as_deref)]
            pub(crate) fn empty(&self) -> bool;
            #[expr($.is_some_and(|snap| snap.binding.axis == ScrollAxis::Horizontal))]
            #[call(as_ref)]
            pub(crate) fn horizontal(&self) -> bool;
            #[expr($?.position(self.offset))]
            #[call(as_ref)]
            pub(crate) fn position(&self) -> Option<ScrollPosition>;
            #[call(is_some)]
            pub(crate) const fn snapping(&self) -> bool;
            #[cfg(feature = "iced")]
            #[expr($.map(|snap| snap.path.as_str()))]
            #[call(as_ref)]
            pub(crate) fn snap_path(&self) -> Option<&str>;
            #[expr($.is_some_and(|s| matches!(s.motion, Motion::Contact(c) if c.child != PressTarget::Child)))]
            #[call(as_ref)]
            pub(crate) fn dragging(&self) -> bool;
        }
    }
}
