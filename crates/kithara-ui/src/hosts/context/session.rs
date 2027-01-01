use kithara_platform::time::Duration;

use super::Snapshot;
use crate::{
    draw::Pt,
    interact::{
        Hit, Input, Key, MOUSE, Modifiers, PointerButton, PointerId, PointerPhase, PressKind,
        PressPolicy, PressState,
    },
    render::{ContextRequest, ContextZoneHit},
};

mod consts {
    pub(super) const HOLD_TOLERANCE: f32 = 8.0;
}

use consts::HOLD_TOLERANCE;

pub(crate) enum Drive {
    Pass,
    Capture,
    Open(ContextRequest),
    Close,
}

struct Hold {
    policy: PressPolicy,
    state: PressState,
    zone: ContextZoneHit,
    at: Pt,
}

pub(crate) struct Anchor {
    pub(crate) request: ContextRequest,
    pub(crate) ancestors: Vec<String>,
}

pub(crate) struct Session {
    serial: u64,
    pending: Option<ContextRequest>,
    hold: Option<Hold>,
    release: Option<PointerId>,
    pub(crate) restore: Option<Anchor>,
    pub(crate) focused: bool,
    modifiers: Modifiers,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            serial: 0,
            pending: None,
            hold: None,
            release: None,
            restore: None,
            focused: true,
            modifiers: Modifiers::default(),
        }
    }
}

impl Session {
    pub(crate) fn accepts(&self, request: &ContextRequest, snapshot: &Snapshot) -> bool {
        self.pending.as_ref() == Some(request) && snapshot.accepts(request)
    }

    pub(crate) fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn close(&mut self) {
        self.serial = self.serial.saturating_add(1);
        self.pending = None;
        self.hold = None;
    }

    pub(crate) fn consume_release(&mut self, id: PointerId) {
        self.release = Some(id);
    }

    pub(crate) fn cancel_hold(&mut self) {
        self.hold = None;
    }

    pub(crate) fn deadline(&self) -> Option<Duration> {
        self.hold.as_ref()?.state.next_deadline()
    }

    pub(crate) fn sync(&mut self, snapshot: &Snapshot) -> bool {
        if self.hold.as_ref().is_some_and(|hold| {
            snapshot.of(&hold.zone.key).is_none_or(|zone| {
                zone.scope != hold.zone.scope
                    || zone.identity != hold.zone.identity
                    || zone.bounds != hold.zone.bounds
            })
        }) {
            self.hold = None;
        }
        if self.pending.as_ref().is_some_and(|r| !snapshot.accepts(r)) {
            self.close();
            return false;
        }
        true
    }

    pub(crate) fn drain(&mut self, now: Duration, inclusive: bool) -> Option<ContextRequest> {
        let hold = self.hold.as_mut()?;
        let mut recognized = false;
        let mut emit = |event: crate::interact::PressEvent| {
            recognized |= event.kind == PressKind::LongPress;
        };
        if inclusive {
            hold.state.drain_through(&hold.policy, now, &mut emit);
        } else {
            hold.state.drain_before(&hold.policy, now, &mut emit);
        }
        if !recognized {
            return None;
        }
        let hold = self.hold.take()?;
        self.release = hold.state.contact();
        Some(self.issue(&hold.zone, hold.at))
    }

    fn issue(&mut self, zone: &ContextZoneHit, at: Pt) -> ContextRequest {
        self.serial = self.serial.saturating_add(1);
        self.hold = None;
        let request = ContextRequest {
            token: self.serial,
            identity: zone.identity.clone(),
            menu: zone.menu.clone(),
            scope: zone.scope.clone(),
            key: zone.key.clone(),
            at,
        };
        self.pending = Some(request.clone());
        self.restore = Some(Anchor {
            request: request.clone(),
            ancestors: zone.ancestors.clone(),
        });
        request
    }

    pub(crate) fn input(
        &mut self,
        input: Input<'_>,
        snapshot: &Snapshot,
        focused: Option<&str>,
        open: bool,
    ) -> Drive {
        match input {
            Input::ModifiersChanged(modifiers) => self.modifiers = modifiers,
            Input::Wheel(_) => self.cancel_hold(),
            Input::KeyPressed { key, modifiers, .. } if opens_key(key, modifiers) => {
                return focused.and_then(|key| snapshot.of(key)).map_or(
                    if open { Drive::Close } else { Drive::Pass },
                    |zone| {
                        Drive::Open(self.issue(
                            zone,
                            Pt {
                                x: zone.bounds.x,
                                y: zone.bounds.y,
                            },
                        ))
                    },
                );
            }
            Input::Pointer(pointer) => {
                if self.release == Some(pointer.id)
                    && matches!(pointer.phase, PointerPhase::Up | PointerPhase::Cancel)
                {
                    self.release = None;
                    return Drive::Capture;
                }
                if pointer == crate::interact::PointerInput::cancel_every() {
                    self.cancel_hold();
                    self.release = None;
                    return if open { Drive::Close } else { Drive::Pass };
                }
                if opens_pointer(pointer, self.modifiers) {
                    self.cancel_hold();
                    return pointer
                        .at
                        .and_then(|at| snapshot.at(at).map(|zone| (zone, at)))
                        .map_or(
                            if open { Drive::Close } else { Drive::Pass },
                            |(zone, at)| {
                                self.release = Some(pointer.id);
                                Drive::Open(self.issue(zone, at))
                            },
                        );
                }
                if open {
                    return Drive::Pass;
                }
                if pointer.id != MOUSE && pointer.presses_primary() {
                    if let Some((zone, at)) =
                        pointer.at.and_then(|at| snapshot.at(at).map(|z| (z, at)))
                    {
                        let Ok(policy) = PressPolicy::new(
                            Some(Duration::from_millis(zone.hold_ms)),
                            None,
                            None,
                            HOLD_TOLERANCE,
                        ) else {
                            return Drive::Pass;
                        };
                        let mut state = PressState::default();
                        let _ = state.input(
                            &policy,
                            pointer,
                            Hit::new(Some(at), zone.bounds),
                            snapshot.clock.elapsed,
                            |_| {},
                        );
                        self.hold = Some(Hold {
                            policy,
                            state,
                            zone: zone.clone(),
                            at,
                        });
                    }
                } else if let Some(hold) = &mut self.hold {
                    let _ = hold.state.input(
                        &hold.policy,
                        pointer,
                        Hit::new(pointer.at, hold.zone.bounds),
                        snapshot.clock.elapsed,
                        |_| {},
                    );
                    if !hold.state.is_pressed() {
                        self.hold = None;
                    }
                }
            }
            _ => {}
        }
        Drive::Pass
    }
}

pub(crate) fn opens_key(key: Key<'_>, modifiers: Modifiers) -> bool {
    key == Key::ContextMenu || (key == Key::F10 && modifiers.shift())
}

pub(crate) fn opens_pointer(pointer: crate::interact::PointerInput, modifiers: Modifiers) -> bool {
    pointer.phase == PointerPhase::Down
        && (pointer.button == Some(PointerButton::Secondary)
            || (cfg!(target_os = "macos") && pointer.presses_primary() && modifiers.control()))
}
