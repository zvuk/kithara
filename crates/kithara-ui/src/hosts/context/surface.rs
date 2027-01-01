use kithara_platform::time::Duration;

use super::{Drive, Session, Snapshot};
use crate::{
    hosts::{
        layer::HostLayer,
        menu::{MenuHit, MenuOutcome, MenuPresenter, MenuState},
    },
    interact::{Input, PointerPhase},
    render::{ContextRequest, OpenContext, Skin},
    shaping::TextContext,
};

#[derive(Default)]
pub(crate) struct Surface {
    pub(crate) session: Session,
    pub(crate) snapshot: Snapshot,
    pub(crate) state: MenuState,
    pub(crate) open: Option<OpenContext>,
    pub(crate) layers: Vec<HostLayer<MenuHit>>,
    pub(crate) fit: Option<crate::layout::FittedViewport>,
    text: Option<TextContext>,
}

impl Surface {
    pub(crate) fn is_open(&self) -> bool {
        self.open.is_some()
    }

    pub(crate) fn sync(&mut self, snapshot: Snapshot) -> bool {
        let inner = self;
        let valid = inner.session.sync(&snapshot);
        if inner.snapshot.clock.frame != snapshot.clock.frame {
            inner.state.tick_hold();
        }
        inner.snapshot = snapshot;
        valid
    }

    pub(crate) fn close(&mut self) {
        let inner = self;
        inner.session.close();
        inner.state.close();
        inner.open = None;
        inner.layers.clear();
    }

    pub(crate) fn show(&mut self, request: ContextRequest, menu: kithara_ui_menu::Menu) {
        let inner = self;
        if !inner.session.accepts(&request, &inner.snapshot) {
            return;
        }
        inner.state.open();
        inner.open = Some(OpenContext::new(request, menu));
    }

    pub(crate) fn drain(&mut self, inclusive: bool) -> Option<ContextRequest> {
        let inner = self;
        let now = inner.snapshot.clock.elapsed;
        inner.session.drain(now, inclusive)
    }

    pub(crate) fn input(
        &mut self,
        input: Input<'_>,
        focused: Option<&str>,
    ) -> (Drive, Option<MenuOutcome>) {
        let inner = self;
        let snapshot = inner.snapshot.clone();
        let open = inner.open.is_some();
        let drive = inner.session.input(input, &snapshot, focused, open);
        if !matches!(drive, Drive::Pass) || !open {
            return (drive, None);
        }
        let outcome = match input {
            Input::Pointer(pointer) => {
                let hit = pointer.at.and_then(|at| {
                    inner
                        .layers
                        .iter()
                        .rev()
                        .find_map(|layer| layer.action_at(Some(at)).copied())
                });
                match pointer.phase {
                    PointerPhase::Move => {
                        inner.state.hover(hit);
                        None
                    }
                    PointerPhase::Down => Some(if let Some(hit) = hit {
                        inner.state.press(hit)
                    } else if pointer
                        .at
                        .is_some_and(|at| inner.layers.iter().any(|l| l.bounds().contains(at)))
                    {
                        MenuOutcome::Idle
                    } else {
                        MenuOutcome::Dismiss
                    }),
                    _ => None,
                }
            }
            Input::KeyPressed { key, .. } => Some(inner.state.key(key)),
            Input::Wheel(scroll) => {
                inner.state.scroll(-scroll.y());
                None
            }
            _ => None,
        };
        (Drive::Capture, outcome)
    }

    pub(crate) fn layout(&mut self, skin: &Skin) {
        if let Some(open) = &self.open {
            let text = self
                .text
                .get_or_insert_with(|| TextContext::from(skin.text_resources.as_ref()));
            self.layers = MenuPresenter::new(&open.menu, skin, &mut self.state).layer(
                text,
                open.request.at,
                self.snapshot.viewport,
            );
        }
    }

    pub(crate) fn deadline(&self) -> Option<Duration> {
        self.session.deadline()
    }
}
