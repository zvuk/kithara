use kithara_command::{Mailbox, PostError, Postbox, Refused, Seq, Ticket};
use kithara_platform::{
    maybe_send::{MaybeSend, MaybeSync},
    time::Instant,
};
use kithara_play::PlayError;
pub(crate) use kithara_play::{SessionError, SessionSampleRate};

use crate::session::context::SessionGraph;

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{message}")]
pub(crate) struct StreamStartError {
    message: String,
    recoverable: bool,
}

impl StreamStartError {
    pub(crate) fn recoverable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            recoverable: true,
        }
    }

    #[cfg(any(test, not(target_arch = "wasm32")))]
    pub(crate) fn terminal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            recoverable: false,
        }
    }

    delegate::delegate! {
        to self {
            #[field(recoverable)]
            pub(crate) const fn is_recoverable(&self) -> bool;
        }
    }
}

impl From<String> for StreamStartError {
    fn from(message: String) -> Self {
        Self::recoverable(message)
    }
}

pub(crate) type StartStreamFn<T> = Box<
    dyn FnMut(
            &mut SessionGraph,
            u32,
            &mut [super::state::DeckNode],
            Option<super::state::SessionStream<T>>,
            &mut crate::OutputDeviceSnapshot,
        ) -> Result<super::state::SessionStream<T>, StreamStartError>
        + Send
        + 'static,
>;
/// A queued root settings or FX edit. Other admissions return `None`.
pub(crate) type Admitted = Option<Seq>;
pub(crate) type HostPostbox<C> = Postbox<C, PlayError, Admitted>;
pub(crate) type HostMailbox<C> = Mailbox<C, PlayError, Admitted>;
pub(crate) type HostTicket = Ticket<PlayError, Admitted>;

pub(crate) enum HostDispatchError {
    NotTaken(PlayError),
    Refused(PlayError),
    Unanswered,
}

impl From<HostDispatchError> for PlayError {
    fn from(error: HostDispatchError) -> Self {
        match error {
            HostDispatchError::NotTaken(error) | HostDispatchError::Refused(error) => error,
            HostDispatchError::Unanswered => Self::SessionGone {
                reason: "the owner dropped a command unanswered",
            },
        }
    }
}

pub(crate) trait HostDispatcher<C>: MaybeSend + MaybeSync {
    fn can_wait_for_owner(&self) -> bool {
        true
    }

    fn dispatch(&self, command: C) -> Result<HostTicket, HostDispatchError>;
    fn shutdown(&self);
}

pub(crate) fn ask<C, D: HostDispatcher<C> + ?Sized>(
    dispatcher: &D,
    command: C,
) -> Result<Admitted, HostDispatchError> {
    settle(dispatcher.dispatch(command)?)
}

/// Waits for the answer to a posted command.
#[kithara_test_utils::kithara::hang_watchdog(ctx = String, timeout = kithara_test_utils::hang::default_timeout().min(kithara_platform::time::Duration::from_secs(4)))]
pub(crate) fn settle<T>(mut ticket: Ticket<PlayError, T>) -> Result<T, HostDispatchError> {
    loop {
        hang_tick!(format!(
            "host command post {} has no owner answer",
            ticket.seq().get()
        ));
        match ticket.wait_until(Instant::now() + __hang_detector.remaining()) {
            Ok(answer) => {
                hang_reset!();
                return answer.map_err(|refused| match refused {
                    Refused::Owner(error) => HostDispatchError::Refused(error),
                    Refused::Unanswered => HostDispatchError::Unanswered,
                });
            }
            Err(pending) => ticket = pending,
        }
    }
}

pub(crate) fn not_taken(_: PostError) -> HostDispatchError {
    HostDispatchError::NotTaken(PlayError::SessionGone {
        reason: "the owner stopped taking commands",
    })
}

#[cfg(test)]
mod tests {
    use kithara_command::{Post, answering_mailbox};
    use kithara_platform::sync::Mutex;
    use kithara_test_utils::{bufpool::TestPools, kithara};

    use super::*;
    use crate::HostCommand;

    type BaseCommand = HostCommand<dyn kithara_play::HostedDeck<TestPools>>;

    /// A session that drains each post as it lands and answers it with what
    /// `outcome` gives, or drops it unanswered for `None`.
    struct Session {
        postbox: HostPostbox<BaseCommand>,
        mailbox: Mutex<HostMailbox<BaseCommand>>,
        outcome: fn() -> Option<Result<Admitted, PlayError>>,
    }

    impl HostDispatcher<BaseCommand> for Session {
        fn dispatch(&self, cmd: BaseCommand) -> Result<HostTicket, HostDispatchError> {
            let ticket = self.postbox.post(cmd).map_err(not_taken)?;
            for Post { answer, .. } in self.mailbox.lock().drain() {
                if let Some(outcome) = (self.outcome)() {
                    answer.answer(outcome);
                }
            }
            Ok(ticket)
        }

        fn shutdown(&self) {}
    }

    fn session(outcome: fn() -> Option<Result<Admitted, PlayError>>) -> Session {
        let (postbox, mailbox) = answering_mailbox();
        Session {
            postbox,
            mailbox: Mutex::new(mailbox),
            outcome,
        }
    }

    #[kithara::test]
    fn a_post_the_session_drops_reads_unanswered() {
        let asked = ask(&session(|| None), HostCommand::Restart);

        assert!(matches!(asked, Err(HostDispatchError::Unanswered)));
    }

    #[kithara::test]
    fn the_session_refusal_reaches_the_caller() {
        let asked = ask(
            &session(|| Some(Err(PlayError::Late))),
            HostCommand::Restart,
        );

        assert!(matches!(
            asked,
            Err(HostDispatchError::Refused(PlayError::Late))
        ));
    }

    #[kithara::test(hang_timeout_secs(1), timeout(Long), cfg(panic = "unwind"))]
    fn an_unanswered_ask_fails_with_its_post_within_the_watchdog_budget() {
        struct StalledSession {
            postbox: HostPostbox<BaseCommand>,
            _mailbox: Mutex<HostMailbox<BaseCommand>>,
        }

        impl HostDispatcher<BaseCommand> for StalledSession {
            fn dispatch(&self, command: BaseCommand) -> Result<HostTicket, HostDispatchError> {
                self.postbox.post(command).map_err(not_taken)
            }

            fn shutdown(&self) {}
        }

        let (postbox, mailbox) = answering_mailbox();
        let dispatcher = StalledSession {
            postbox,
            _mailbox: Mutex::new(mailbox),
        };
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = ask(&dispatcher, HostCommand::Restart);
        }))
        .expect_err("an unanswered ask must trip the watchdog");
        let reason = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .expect("watchdog panic text");
        let elapsed_ns = reason
            .split_whitespace()
            .find_map(|field| field.strip_prefix("elapsed_ns="))
            .expect("watchdog observation time")
            .parse::<u128>()
            .expect("elapsed nanoseconds");
        assert!(elapsed_ns >= kithara_platform::time::Duration::from_secs(1).as_nanos());
        assert!(elapsed_ns < kithara_platform::time::Duration::from_secs(2).as_nanos());
        assert!(reason.contains("host command post"), "{reason}");
        assert!(reason.contains("has no owner answer"), "{reason}");
    }
}
