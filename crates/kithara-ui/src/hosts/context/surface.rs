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
    #[cfg(feature = "masonry")]
    pub(crate) fit: Option<crate::layout::FittedViewport>,
    text: Option<TextContext>,
}

impl Surface {
    pub(crate) fn is_open(&self) -> bool {
        self.open.is_some()
    }

    pub(crate) fn sync(&mut self, snapshot: Snapshot) -> bool {
        let valid = self.session.sync(&snapshot);
        if self.snapshot.clock.frame != snapshot.clock.frame {
            self.state.tick_hold();
        }
        self.snapshot = snapshot;
        valid
    }

    pub(crate) fn close(&mut self) -> bool {
        self.session.close();
        self.dismiss()
    }

    pub(crate) fn dismiss(&mut self) -> bool {
        self.state.reset();
        self.layers.clear();
        self.open.take().is_some()
    }

    pub(crate) fn show(&mut self, request: ContextRequest, menu: kithara_ui_menu::Menu) {
        if !self.session.accepts(&request, &self.snapshot) {
            return;
        }
        self.state.reset();
        self.open = Some(OpenContext::new(request, menu));
    }

    pub(crate) fn drain(&mut self, inclusive: bool) -> Option<ContextRequest> {
        let now = self.snapshot.clock.elapsed;
        self.session.drain(now, inclusive)
    }

    pub(crate) fn input(
        &mut self,
        input: Input<'_>,
        focused: Option<&str>,
    ) -> (Drive, Option<MenuOutcome>) {
        if !self.session.focused
            && matches!(
                input,
                Input::KeyPressed { .. } | Input::KeyReleased { .. } | Input::InputMethod(_)
            )
        {
            return (Drive::Capture, None);
        }
        let snapshot = self.snapshot.clone();
        let open = self.open.is_some();
        let drive = self.session.input(input, &snapshot, focused, open);
        if !matches!(drive, Drive::Pass) || !open {
            return (drive, None);
        }
        let outcome = match input {
            Input::Pointer(pointer) => {
                let hit = pointer.at.and_then(|at| {
                    self.layers
                        .iter()
                        .rev()
                        .find_map(|layer| layer.action_at(Some(at)).copied())
                });
                match pointer.phase {
                    PointerPhase::Move => {
                        self.state.hover(hit);
                        None
                    }
                    PointerPhase::Down => {
                        self.session.consume_release(pointer.id);
                        Some(if let Some(hit) = hit {
                            self.state.press(hit)
                        } else if pointer
                            .at
                            .is_some_and(|at| self.layers.iter().any(|l| l.bounds().contains(at)))
                        {
                            MenuOutcome::Idle
                        } else {
                            MenuOutcome::Dismiss
                        })
                    }
                    _ => None,
                }
            }
            Input::KeyPressed { key, .. } => Some(self.state.key(key)),
            Input::Wheel(scroll) => {
                self.state.scroll(-scroll.y());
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
