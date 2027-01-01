use std::any::Any;

use iced::{
    Rectangle,
    advanced::{
        Shell,
        mouse::Cursor,
        widget::{Id, Operation},
    },
};

use crate::{
    interact::{PointerId, PointerInput, PointerPhase},
    render::{ControlAction, Published},
    view::Routes,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PressKind {
    Free,
    Activation,
    Control,
    Custom,
    Blocked,
}

pub(crate) struct Picked {
    pub(crate) viewport: Option<String>,
    pub(crate) route: Option<String>,
    pub(crate) kind: PressKind,
}

impl Picked {
    pub(crate) fn control(path: &str, kind: PressKind) -> Self {
        Self {
            viewport: None,
            route: Some(path.to_owned()),
            kind,
        }
    }

    pub(crate) fn surface(kind: PressKind) -> Self {
        Self {
            viewport: None,
            route: None,
            kind,
        }
    }

    pub(crate) fn vetoes(&self) -> bool {
        matches!(self.kind, PressKind::Blocked)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Probe {
    pub(crate) pointer: PointerInput,
    pub(crate) clip: Rectangle,
}

impl Probe {
    pub(crate) fn cursor(self) -> Cursor {
        self.pointer
            .at
            .map_or(Cursor::Unavailable, |at| Cursor::Available(at.into()))
    }

    pub(crate) fn within(self, bounds: Rectangle) -> Option<Self> {
        let clip = self.clip.intersection(&bounds)?;
        self.cursor().is_over(clip).then_some(Self { clip, ..self })
    }
}

struct Dismissed;
struct Request(Option<Probe>);
struct Report(Option<Picked>);
struct Miss(String);

pub(crate) struct Capture(pub(crate) PointerId);

pub(crate) struct Pick {
    probe: Probe,
    dismissed: bool,
    pub(crate) target: Option<Picked>,
    pub(crate) misses: Vec<String>,
}

impl Pick {
    pub(crate) const fn new(probe: Probe) -> Self {
        Self {
            probe,
            dismissed: false,
            target: None,
            misses: Vec::new(),
        }
    }

    pub(crate) fn dismiss_choice(
        probe: Probe,
        routes: &Routes,
        shell: &mut Shell<'_, Published>,
        visit: impl FnOnce(&mut Self),
    ) -> bool {
        if probe.pointer.phase != PointerPhase::Down {
            return false;
        }
        let mut pick = Self::new(probe);
        visit(&mut pick);
        if !pick.dismissed {
            return false;
        }
        if probe.pointer.presses_primary()
            && let Some(path) = pick.target.and_then(|hit| hit.route)
            && routes.selects_page(&path)
        {
            shell.publish(Published::Gesture {
                path,
                action: ControlAction::Activate,
            });
        }
        shell.capture_event();
        true
    }

    pub(crate) fn request(operation: &mut dyn Operation, bounds: Rectangle) -> Option<Probe> {
        let mut request = Request(None);
        operation.custom(None, bounds, &mut request);
        request.0
    }

    pub(crate) fn dismissed(operation: &mut dyn Operation, bounds: Rectangle) {
        operation.custom(None, bounds, &mut Dismissed);
    }

    pub(crate) fn report(operation: &mut dyn Operation, bounds: Rectangle, target: Picked) {
        operation.custom(None, bounds, &mut Report(Some(target)));
    }

    pub(crate) fn miss(operation: &mut dyn Operation, bounds: Rectangle, path: &str) {
        operation.custom(None, bounds, &mut Miss(path.to_owned()));
    }

    pub(crate) fn finish(self, operation: &mut dyn Operation, bounds: Rectangle) {
        if self.dismissed {
            Self::dismissed(operation, bounds);
        }
        for path in self.misses {
            operation.custom(None, bounds, &mut Miss(path));
        }
        if let Some(target) = self.target {
            Self::report(operation, bounds, target);
        }
    }

    pub(crate) fn vetoed(&self) -> bool {
        self.target.as_ref().is_some_and(Picked::vetoes)
    }
}

impl Operation for Pick {
    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Any) {
        if state.is::<Dismissed>() {
            self.dismissed = true;
        } else if let Some(request) = state.downcast_mut::<Request>() {
            request.0 = Some(self.probe);
        } else if let Some(report) = state.downcast_mut::<Report>() {
            if !self.vetoed()
                && let Some(target) = report.0.take()
            {
                self.target = Some(target);
            }
        } else if let Some(miss) = state.downcast_mut::<Miss>() {
            self.misses.push(std::mem::take(&mut miss.0));
        }
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
}
