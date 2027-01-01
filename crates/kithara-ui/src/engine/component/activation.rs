use kithara_platform::time::{Duration, Instant};

use super::retained::Component;
use crate::{
    engine::model::{EngineEvent, Kind, Press, Presses},
    interact::{
        CursorShape, Hit, Hover, Input, Outcome, PointerButton, PointerInput, PointerOwnership,
        PointerPhase, PressEvent, PressState,
        recognizers::{DoubleClick, HeldKeys, click},
    },
};

pub(crate) struct Timed {
    pub(crate) now: Duration,
    pub(crate) policy: crate::module::BoundPress,
    pub(crate) state: PressState,
    pub(crate) events: Vec<PressEvent>,
}

impl Timed {
    pub(crate) fn fire(&mut self) {
        self.state
            .fire_next(&self.policy, |event| self.events.push(event));
    }

    pub(crate) fn retire(&mut self) {
        self.state.retire(self.now, |event| self.events.push(event));
    }
}

pub(super) fn follow_selection(press: &mut Option<PointerInput>, pointer: PointerInput) -> bool {
    let Some(owner) = *press else {
        return false;
    };
    if owner.owns(pointer)
        && matches!(
            pointer.phase,
            PointerPhase::Up | PointerPhase::DoubleClick | PointerPhase::Cancel
        )
    {
        *press = None;
    }
    true
}

pub(crate) struct ActivationComponent {
    pub(crate) timed: Option<Box<Timed>>,
    clicks: DoubleClick,
    double: bool,
    held: HeldKeys,
    hover: Hover,
    pub(super) path: String,
    press: Press,
    selection: Option<PointerInput>,
}

impl ActivationComponent {
    pub(super) fn new(path: String, press: Press) -> Self {
        Self {
            path,
            press,
            timed: None,
            clicks: DoubleClick::default(),
            double: false,
            held: HeldKeys::default(),
            hover: Hover::new(CursorShape::Pointer),
            selection: None,
        }
    }

    fn command(&self) -> EngineEvent {
        match self.press {
            Press::Select { index, .. } => EngineEvent::Index(index),
            Press::Activate(_) | Press::Texts(_) => EngineEvent::Activate,
        }
    }

    fn press(
        &mut self,
        pointer: PointerInput,
        hit: &Hit,
        index: Option<usize>,
        now: Instant,
    ) -> Outcome<EngineEvent> {
        let Some(at) = hit.inside() else {
            return Outcome::IGNORED;
        };
        let declared = match &self.press {
            Press::Activate(presses) => *presses,
            Press::Select { .. } | Press::Texts(_) => Presses::default(),
        };
        match pointer.button {
            Some(PointerButton::Primary) | None => {
                self.double = self.clicks.register(at, now) && declared.double;
                match &self.press {
                    Press::Activate(_) => Outcome::set(self.command()),
                    Press::Select { .. } => {
                        self.selection = Some(pointer);
                        Outcome::set(self.command())
                    }
                    Press::Texts(texts) => index
                        .and_then(|index| texts.get(index))
                        .and_then(Option::as_ref)
                        .map_or(Outcome::IGNORED, |text| {
                            Outcome::set(EngineEvent::Text(text.clone()))
                        }),
                }
            }
            Some(PointerButton::Secondary) if declared.secondary => {
                Outcome::set(EngineEvent::SecondaryActivate)
            }
            Some(
                PointerButton::Secondary
                | PointerButton::Auxiliary
                | PointerButton::Back
                | PointerButton::Forward
                | PointerButton::Other(_),
            ) => Outcome::IGNORED,
        }
    }

    pub(super) fn reconcile(mut self, next: Self) -> Self {
        self.path = next.path;
        self.press = next.press;
        self
    }

    pub(super) fn with_policy(mut self, policy: Option<crate::module::BoundPress>) -> Self {
        self.timed = policy.map(|policy| {
            Box::new(Timed {
                policy,
                state: PressState::default(),
                events: Vec::new(),
                now: Duration::ZERO,
            })
        });
        self
    }
}

impl Component for ActivationComponent {
    fn blur(&mut self) {
        self.held = HeldKeys::default();
    }

    fn cancel_pointer(&mut self) {
        if let Some(timed) = &mut self.timed {
            timed.retire();
        }
        self.selection = None;
        self.double = false;
        self.clicks = DoubleClick::default();
    }

    fn captures_pointer(&self) -> bool {
        self.selection.is_some() || self.timed.as_ref().is_some_and(|t| t.state.is_pressed())
    }

    fn cursor(&self, hit: &Hit) -> CursorShape {
        self.hover.cursor(false, hit)
    }

    fn event_path(&self) -> &str {
        match &self.press {
            Press::Select { owner, .. } => owner,
            Press::Activate(_) | Press::Texts(_) => &self.path,
        }
    }

    fn focusable(&self) -> bool {
        match &self.press {
            Press::Activate(presses) => presses.keys,
            Press::Select { .. } => true,
            Press::Texts(_) => false,
        }
    }

    fn handle(
        &mut self,
        input: Input<'_>,
        hit: &Hit,
        index: Option<usize>,
        now: Instant,
    ) -> (Outcome<EngineEvent>, Option<&'static str>) {
        let Input::Pointer(pointer) = input else {
            return (Outcome::IGNORED, None);
        };
        if follow_selection(&mut self.selection, pointer) {
            return (Outcome::captured(), None);
        }
        if let Some(timed) = self.timed.as_deref_mut()
            && !(pointer.phase == PointerPhase::Down
                && pointer.button == Some(PointerButton::Secondary))
        {
            let ownership = timed
                .state
                .input(&timed.policy, pointer, *hit, timed.now, |event| {
                    timed.events.push(event);
                });
            let claimed = ownership != PointerOwnership::Unchanged || timed.state.is_pressed();
            let outcome = if claimed {
                Outcome::captured().with_ownership(ownership)
            } else {
                Outcome::IGNORED
            };
            return (outcome, None);
        }
        let outcome = match pointer.phase {
            PointerPhase::Down => self.press(pointer, hit, index, now),
            PointerPhase::Up | PointerPhase::DoubleClick if std::mem::take(&mut self.double) => {
                Outcome::set(EngineEvent::DoubleActivate)
            }
            PointerPhase::Cancel => {
                self.cancel_pointer();
                Outcome::IGNORED
            }
            PointerPhase::Up
            | PointerPhase::DoubleClick
            | PointerPhase::Leave
            | PointerPhase::LongPress
            | PointerPhase::Move
            | PointerPhase::MoveLongPress => Outcome::IGNORED,
        };
        (outcome, None)
    }

    fn handle_key(&mut self, input: Input<'_>) -> (Outcome<EngineEvent>, Option<&'static str>) {
        let repeats = self.held.repeats(input);
        if !click::is_key(input) {
            return (Outcome::IGNORED, None);
        }
        if repeats {
            return (Outcome::captured(), None);
        }
        self.clicks = DoubleClick::default();
        (Outcome::set(self.command()), None)
    }

    fn kind(&self) -> Kind {
        Kind::Activation
    }

    fn path(&self) -> &str {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use kithara_platform::time::{Duration, Instant};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        draw::{Pt, Rect},
        interact::{Key, MOUSE, Modifiers, PointerButton, PointerInput, PointerPhase},
    };

    fn inside() -> Hit {
        Hit::new(
            Some(Pt { x: 20.0, y: 10.0 }),
            Rect {
                x: 0.0,
                y: 0.0,
                w: 40.0,
                h: 20.0,
            },
        )
    }

    fn pressable() -> ActivationComponent {
        ActivationComponent::new(
            "demo/chip".to_owned(),
            Press::Activate(Presses {
                secondary: true,
                double: true,
                ..Presses::default()
            }),
        )
    }

    fn written(
        component: &mut ActivationComponent,
        button: PointerButton,
        phases: [PointerPhase; 2],
        now: Instant,
    ) -> Vec<EngineEvent> {
        phases
            .into_iter()
            .filter_map(|phase| {
                let input = Input::Pointer(PointerInput::new(MOUSE, Some(button), phase, None, 1));
                component.handle(input, &inside(), None, now).0.value()
            })
            .collect()
    }

    fn click(component: &mut ActivationComponent, now: Instant) -> Vec<EngineEvent> {
        written(
            component,
            PointerButton::Primary,
            [PointerPhase::Down, PointerPhase::Up],
            now,
        )
    }

    #[kithara::test]
    fn a_primary_press_writes_press_once() {
        assert_eq!(
            click(&mut pressable(), Instant::now()),
            [EngineEvent::Activate]
        );
    }

    #[kithara::test]
    fn a_secondary_press_writes_secondary() {
        assert_eq!(
            written(
                &mut pressable(),
                PointerButton::Secondary,
                [PointerPhase::Down, PointerPhase::Up],
                Instant::now()
            ),
            [EngineEvent::SecondaryActivate]
        );
    }

    #[kithara::test]
    #[case::released(PointerPhase::Up)]
    #[case::released_as_double_click(PointerPhase::DoubleClick)]
    fn two_quick_presses_write_press_twice_and_double_once_after_the_second(
        #[case] release: PointerPhase,
    ) {
        let mut component = pressable();
        let first = Instant::now();
        let mut events = click(&mut component, first);
        events.extend(written(
            &mut component,
            PointerButton::Primary,
            [PointerPhase::Down, release],
            first + Duration::from_millis(120),
        ));

        assert_eq!(
            events,
            [
                EngineEvent::Activate,
                EngineEvent::Activate,
                EngineEvent::DoubleActivate
            ]
        );
    }

    #[kithara::test]
    fn a_slow_second_press_is_not_a_double_click() {
        let mut component = pressable();
        let first = Instant::now();
        let mut events = click(&mut component, first);
        events.extend(click(&mut component, first + Duration::from_millis(600)));

        assert_eq!(events, [EngineEvent::Activate, EngineEvent::Activate]);
    }

    #[kithara::test]
    fn an_undeclared_double_click_writes_only_its_presses() {
        let mut component =
            ActivationComponent::new("demo/chip".to_owned(), Press::Activate(Presses::default()));
        let first = Instant::now();
        let mut events = click(&mut component, first);
        events.extend(click(&mut component, first + Duration::from_millis(120)));
        events.extend(written(
            &mut component,
            PointerButton::Secondary,
            [PointerPhase::Down, PointerPhase::Up],
            first + Duration::from_millis(900),
        ));

        assert_eq!(events, [EngineEvent::Activate, EngineEvent::Activate]);
    }

    fn button(double: bool) -> ActivationComponent {
        let presses = Presses {
            keys: true,
            double,
            ..Presses::default()
        };
        ActivationComponent::new("demo/limiter".to_owned(), Press::Activate(presses))
    }

    fn key_down(key: Key<'static>, modifiers: Modifiers) -> Input<'static> {
        Input::KeyPressed {
            key,
            modifiers,
            text: None,
        }
    }

    #[kithara::test]
    fn a_held_key_presses_a_button_once() {
        let plain = Modifiers::default();
        let space = key_down(Key::Space, plain);
        let enter = key_down(Key::Enter, plain);
        let shortcut = key_down(Key::Space, Modifiers::new(false, true, false, false));
        let up = |key| Input::KeyReleased {
            key,
            modifiers: plain,
        };
        for (keys, presses) in [
            (&[space, space, up(Key::Space), space][..], 2),
            (&[space, up(Key::Other), space], 1),
            (&[space, enter, up(Key::Enter), space], 2),
            (&[shortcut, space], 0),
        ] {
            let mut button = button(false);
            let events = keys
                .iter()
                .filter_map(|input| button.handle_key(*input).0.value())
                .collect::<Vec<_>>();
            assert_eq!(events, vec![EngineEvent::Activate; presses], "{keys:?}");
        }
    }

    #[kithara::test]
    fn a_key_press_between_two_clicks_leaves_two_single_clicks() {
        let mut button = button(true);
        let now = Instant::now();
        let first = click(&mut button, now);
        let _ = button.handle_key(key_down(Key::Enter, Modifiers::default()));
        assert_eq!(first, [EngineEvent::Activate]);
        assert_eq!(click(&mut button, now), [EngineEvent::Activate]);
    }
}
