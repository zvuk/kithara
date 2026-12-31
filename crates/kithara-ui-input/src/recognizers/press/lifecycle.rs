use kithara_platform::time::Duration;
use kithara_ui_draw::Pt;
use smallvec::SmallVec;
use thiserror::Error;

use crate::{Hit, MOUSE, PointerButton, PointerId, PointerInput, PointerOwnership, PointerPhase};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepeatStage {
    pub start: Duration,
    pub interval: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum PressError {
    #[error("Repeat requires at least one stage")]
    EmptyStages,
    #[error("Stage {index} must start after zero and all previous stages")]
    StageStart { index: usize },
    #[error("Stage {index} must have a positive interval")]
    Interval { index: usize },
    #[error("Hold threshold must be positive")]
    Hold,
    #[error("Double activation window must be positive")]
    Window,
    #[error("Motion tolerance must be finite and nonnegative")]
    Tolerance,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PressKind {
    Down,
    Up,
    Cancel,
    Activate,
    LongPress,
    Repeat,
    DoubleActivate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PressEvent {
    pub kind: PressKind,
    pub contact: PointerId,
    pub button: PointerButton,
    pub at: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepeatPolicy(Vec<RepeatStage>);

impl RepeatPolicy {
    /// # Errors
    /// Requires strictly increasing positive starts and positive intervals.
    pub fn new(stages: Vec<RepeatStage>) -> Result<Self, PressError> {
        if stages.is_empty() {
            return Err(PressError::EmptyStages);
        }
        let mut previous = Duration::ZERO;
        for (index, stage) in stages.iter().enumerate() {
            if stage.start <= previous {
                return Err(PressError::StageStart { index });
            }
            if stage.interval.is_zero() {
                return Err(PressError::Interval { index });
            }
            previous = stage.start;
        }
        Ok(Self(stages))
    }

    fn after(&self, down: Duration, at: Duration) -> Option<Duration> {
        let elapsed = at.checked_sub(down)?;
        let (started, future) = self
            .0
            .split_at(self.0.partition_point(|s| s.start <= elapsed));
        let cadence = at.checked_add(started.last()?.interval);
        let boundary = future.first().and_then(|s| down.checked_add(s.start));
        cadence.into_iter().chain(boundary).min()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PressPolicy {
    hold: Option<Duration>,
    repeat: Option<RepeatPolicy>,
    double_window: Option<Duration>,
    tolerance: f32,
}

impl PressPolicy {
    /// # Errors
    /// Requires positive thresholds and finite nonnegative tolerance.
    pub fn new(
        hold: Option<Duration>,
        repeat: Option<RepeatPolicy>,
        double_window: Option<Duration>,
        tolerance: f32,
    ) -> Result<Self, PressError> {
        if hold == Some(Duration::ZERO) {
            return Err(PressError::Hold);
        }
        if double_window == Some(Duration::ZERO) {
            return Err(PressError::Window);
        }
        if !tolerance.is_finite() || tolerance < 0. {
            return Err(PressError::Tolerance);
        }
        Ok(Self {
            hold,
            repeat,
            double_window,
            tolerance,
        })
    }
}

#[derive(PartialEq, Eq)]
enum Recognition {
    Armed,
    Moved,
    Recognized,
}

struct Active {
    down: PressEvent,
    origin: Pt,
    last: Pt,
    recognition: Recognition,
    hold: Option<Duration>,
    repeat: Option<Duration>,
}

impl Active {
    fn sample(&mut self, hit: Hit, tolerance: f32) {
        if let Some(point) = hit.at().filter(|p| p.x.is_finite() && p.y.is_finite()) {
            self.last = point;
            if self.recognition == Recognition::Armed && point.distance(self.origin) > tolerance {
                self.recognition = Recognition::Moved;
                self.hold = None;
            }
        }
    }
}

struct Pending {
    up: PressEvent,
    point: Pt,
    expiry: Duration,
}

/// One stable target. Drain before the input batch, then through its timestamp.
#[derive(Default)]
pub struct PressState {
    active: Option<Active>,
    pending: SmallVec<[Pending; 1]>,
}

impl PressState {
    /// A viewport can take the contact until the first hold or repeat.
    #[must_use]
    pub fn can_yield_to_scroll(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|p| p.recognition != Recognition::Recognized)
    }

    pub fn cancel<F: FnMut(PressEvent)>(&mut self, now: Duration, mut emit: F) {
        if let Some(active) = self.active.take() {
            emit(PressEvent {
                kind: PressKind::Cancel,
                at: now,
                ..active.down
            });
        }
    }

    pub fn drain_before<F: FnMut(PressEvent)>(
        &mut self,
        policy: &PressPolicy,
        now: Duration,
        emit: F,
    ) {
        if let Some(last) = now.checked_sub(Duration::from_nanos(1)) {
            self.drain_through(policy, last, emit);
        }
    }

    pub fn drain_through<F: FnMut(PressEvent)>(
        &mut self,
        policy: &PressPolicy,
        now: Duration,
        mut emit: F,
    ) {
        while self.next_deadline().is_some_and(|t| t <= now) {
            self.fire_next(policy, &mut emit);
        }
    }

    /// Deliver one scheduled action so the host can merge target deadlines.
    pub fn fire_next<F: FnMut(PressEvent)>(&mut self, policy: &PressPolicy, mut emit: F) {
        let Some(at) = self.next_deadline() else {
            return;
        };
        if self.pending.first().is_some_and(|p| p.expiry == at) {
            let pending = self.pending.remove(0);
            emit(PressEvent {
                kind: PressKind::Activate,
                at,
                ..pending.up
            });
        } else if let Some(active) = &mut self.active {
            active.recognition = Recognition::Recognized;
            let kind = if active.hold.take() == Some(at) {
                active.repeat = None;
                PressKind::LongPress
            } else {
                active.repeat = policy
                    .repeat
                    .as_ref()
                    .and_then(|r| r.after(active.down.at, at));
                PressKind::Repeat
            };
            emit(PressEvent {
                kind,
                at,
                ..active.down
            });
        }
    }

    pub fn input<F: FnMut(PressEvent)>(
        &mut self,
        policy: &PressPolicy,
        pointer: PointerInput,
        hit: Hit,
        now: Duration,
        mut emit: F,
    ) -> PointerOwnership {
        self.drain_before(policy, now, &mut emit);
        if pointer == PointerInput::cancel_every() {
            let pressed = self.is_pressed();
            self.retire(now, emit);
            return if pressed {
                PointerOwnership::Release
            } else {
                PointerOwnership::Unchanged
            };
        }
        let Some(active) = &mut self.active else {
            if pointer.presses_primary()
                && let Some(origin) = hit.inside()
            {
                let down = PressEvent {
                    kind: PressKind::Down,
                    contact: pointer.id,
                    button: PointerButton::Primary,
                    at: now,
                };
                self.active = Some(Active {
                    down,
                    origin,
                    last: origin,
                    recognition: Recognition::Armed,
                    hold: policy.hold.and_then(|h| now.checked_add(h)),
                    repeat: policy
                        .repeat
                        .as_ref()
                        .and_then(|r| now.checked_add(r.0[0].start)),
                });
                emit(down);
                return PointerOwnership::Claim;
            }
            return PointerOwnership::Unchanged;
        };
        if pointer.id != active.down.contact
            || pointer.button.unwrap_or(PointerButton::Primary) != active.down.button
        {
            return PointerOwnership::Unchanged;
        }
        match pointer.phase {
            PointerPhase::Up | PointerPhase::DoubleClick => {
                active.sample(hit, policy.tolerance);
                if let Some(press) = self.active.take() {
                    let up = PressEvent {
                        kind: PressKind::Up,
                        at: now,
                        ..press.down
                    };
                    emit(up);
                    if press.recognition == Recognition::Armed {
                        self.tap(policy, up, press.last, emit);
                    }
                }
                PointerOwnership::Release
            }
            PointerPhase::Cancel => {
                self.cancel(now, emit);
                PointerOwnership::Release
            }
            PointerPhase::Move | PointerPhase::MoveLongPress => {
                active.sample(hit, policy.tolerance);
                PointerOwnership::Unchanged
            }
            _ => PointerOwnership::Unchanged,
        }
    }

    #[must_use]
    pub fn is_pressed(&self) -> bool {
        self.active.is_some()
    }

    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        let pending = self.pending.first().map(|p| p.expiry);
        let Some(active) = &self.active else {
            return pending;
        };
        [pending, active.hold, active.repeat]
            .into_iter()
            .flatten()
            .min()
    }

    pub fn retire<F: FnMut(PressEvent)>(&mut self, now: Duration, emit: F) {
        self.pending.clear();
        self.cancel(now, emit);
    }

    fn tap<F: FnMut(PressEvent)>(
        &mut self,
        policy: &PressPolicy,
        up: PressEvent,
        point: Pt,
        mut emit: F,
    ) {
        let Some(window) = policy.double_window else {
            emit(PressEvent {
                kind: PressKind::Activate,
                ..up
            });
            return;
        };
        if let Some(index) = self.pending.iter().rposition(|p| {
            (p.up.contact == MOUSE) == (up.contact == MOUSE)
                && p.up.at <= up.at
                && up.at <= p.expiry
                && p.point.distance(point) <= policy.tolerance
        }) {
            self.pending.remove(index);
            emit(PressEvent {
                kind: PressKind::DoubleActivate,
                ..up
            });
        } else if let Some(expiry) = up.at.checked_add(window) {
            let index = self.pending.partition_point(|p| p.expiry <= expiry);
            self.pending.insert(index, Pending { up, point, expiry });
        }
    }
}
