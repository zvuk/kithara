use futures::{FutureExt, channel::oneshot, future::Shared};
use kithara_command::When;
use kithara_render::bridge::SourceGeneration;
use kithara_signal::SessionFrame;

use crate::PlayError;

/// One applied source replacement and the frame it applied at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceActivation {
    /// The generation the replacement installed.
    pub generation: SourceGeneration,
    /// The frame the replacement applied at.
    pub at: SessionFrame,
}

/// A replacement the owner admits for a live deck.
pub struct SourceRequest {
    /// The generation the caller expects the deck to hold.
    pub expected: SourceGeneration,
    /// The frame the replacement applies at.
    pub at: When<SessionFrame>,
    /// Carries the activation once the audio thread answers.
    pub completion: oneshot::Sender<Result<SourceActivation, PlayError>>,
}

impl SourceRequest {
    /// Pairs a request for `expected` at `at` with its completion.
    #[must_use]
    pub fn new(expected: SourceGeneration, at: When<SessionFrame>) -> (Self, SourceCompletion) {
        let (completion, receiver) = oneshot::channel();
        (
            Self {
                expected,
                at,
                completion,
            },
            SourceCompletion {
                receiver,
                result: None,
            },
        )
    }
}

/// Reads the activation of an admitted replacement without blocking.
pub struct SourceCompletion {
    receiver: oneshot::Receiver<Result<SourceActivation, PlayError>>,
    result: Option<Result<SourceActivation, PlayError>>,
}

impl SourceCompletion {
    /// The activation once the audio thread answered it.
    ///
    /// # Errors
    /// Returns the refusal of a rejected replacement. Before an answer the
    /// result is `Ok(None)`.
    pub fn try_activation(&mut self) -> Result<Option<SourceActivation>, PlayError> {
        if let Some(result) = &self.result {
            return result.clone().map(Some);
        }
        let answer = (&mut self.receiver).now_or_never();
        match answer {
            Some(Ok(Ok(activation))) => {
                self.result = Some(Ok(activation));
                Ok(Some(activation))
            }
            Some(Ok(Err(error))) => {
                self.result = Some(Err(error.clone()));
                Err(error)
            }
            Some(Err(_)) => Err(PlayError::Closed),
            None => Ok(None),
        }
    }
}

/// The lifetime of one source's controls.
#[derive(Clone)]
pub struct SourceLifetime {
    retired: Shared<oneshot::Receiver<()>>,
}

impl SourceLifetime {
    /// Fails once the source of this lifetime can no longer take commands.
    ///
    /// # Errors
    /// Returns `StaleGeneration` after its replacement and `Closed` when its
    /// owner dropped without a replacement.
    pub fn check(&self) -> Result<(), PlayError> {
        let retired = self.retired.clone();
        match retired.now_or_never() {
            Some(Ok(())) => Err(PlayError::StaleGeneration),
            Some(Err(_)) => Err(PlayError::Closed),
            None => Ok(()),
        }
    }
}

/// Stages a replacement and owns the lifetime of the active source's controls.
pub struct SourceBinding {
    request: Option<SourceRequest>,
    retirement: Option<oneshot::Sender<()>>,
    lifetime: SourceLifetime,
}

impl Default for SourceBinding {
    fn default() -> Self {
        let (retirement, receiver) = oneshot::channel();
        Self {
            request: None,
            retirement: Some(retirement),
            lifetime: SourceLifetime {
                retired: receiver.shared(),
            },
        }
    }
}

impl SourceBinding {
    /// A binding whose source can still take commands.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The lifetime every control of the active source holds.
    #[must_use]
    pub fn lifetime(&self) -> SourceLifetime {
        self.lifetime.clone()
    }

    /// Stages `request` for the owner's next registration of this deck.
    ///
    /// # Errors
    /// Returns `Full` while an earlier request waits for its registration.
    pub fn stage(&mut self, request: SourceRequest) -> Result<(), PlayError> {
        if self.request.is_some() {
            return Err(PlayError::Full("source request"));
        }
        self.request = Some(request);
        Ok(())
    }

    /// Takes the staged request, if any.
    pub fn take_request(&mut self) -> Option<SourceRequest> {
        self.request.take()
    }

    /// Retires every control of the active source.
    pub fn retire(&mut self) {
        if let Some(retirement) = self.retirement.take() {
            let _ = retirement.send(());
        }
    }
}
