use kithara_platform::maybe_send::{MaybeSend, MaybeSync};
use kithara_play::{HostedDeck, PlayError};

use crate::{DeckId, HostOwner};

/// A deck mailbox or dispatcher receipt wake, never ownership transfer.
#[derive(Clone, Copy)]
pub(crate) enum DeckMsg {
    Drain(DeckId),
    Admission(DeckId),
    Receipts,
}

impl DeckMsg {
    pub(crate) fn run<S, O: HostOwner<S>>(self, owner: &mut O) {
        match self {
            Self::Receipts => owner.begin_pass(),
            Self::Admission(id) => {
                if let Err(error) = owner.with_deck(id, &mut |deck, out, pass| deck.tick(pass, out))
                    && !matches!(error, PlayError::NotReady)
                {
                    tracing::warn!(?id, %error, "host deck admission pass failed");
                }
            }
            Self::Drain(id) => {
                if let Err(error) =
                    owner.with_deck(id, &mut |deck, out, pass| deck.drain(pass, out))
                    && !matches!(error, PlayError::NotReady)
                {
                    tracing::warn!(?id, %error, "host deck drain failed");
                }
            }
        }
    }
}

pub(crate) trait DeckInbox: MaybeSend + MaybeSync + 'static {
    fn post(&self, message: DeckMsg) -> Result<(), PlayError>;

    #[cfg(target_arch = "wasm32")]
    fn waker(self: kithara_platform::sync::Arc<Self>, message: DeckMsg) -> std::task::Waker;
}

#[cfg(not(target_arch = "wasm32"))]
mod platform {
    use std::task::{Wake, Waker};

    use kithara_platform::sync::{Arc, Weak};

    use super::{DeckInbox, DeckMsg};

    pub(crate) struct DeckWake {
        message: DeckMsg,
        inbox: Weak<dyn DeckInbox>,
    }

    impl DeckWake {
        pub(crate) fn waker(inbox: &Arc<dyn DeckInbox>, message: DeckMsg) -> Waker {
            Waker::from(Arc::new(Self {
                message,
                inbox: Arc::downgrade(inbox),
            }))
        }
    }

    impl Wake for DeckWake {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            if let Some(inbox) = self.inbox.upgrade() {
                drop(inbox.post(self.message));
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod platform {
    use std::task::Waker;

    use kithara_platform::sync::Arc;

    use super::{DeckInbox, DeckMsg};

    pub(crate) struct DeckWake;

    impl DeckWake {
        pub(crate) fn waker(inbox: &Arc<dyn DeckInbox>, message: DeckMsg) -> Waker {
            inbox.clone().waker(message)
        }
    }
}

pub(crate) use platform::DeckWake;
