use bon::Builder;
use kithara_platform::time::Duration;
use thiserror::Error;

use crate::{
    draw::Rect,
    error::UiDocError,
    layout::GeometryError,
    module::{Easing, Pose},
};

/// Stable identity within one stage.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct LayerKey(String);

impl LayerKey {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// # Errors
    /// Returns an error for an empty name.
    pub fn try_new<S: Into<String>>(value: S) -> Result<Self, TransitionError> {
        let name = value.into();
        if name.trim().is_empty() {
            return Err(TransitionError::EmptyKey);
        }
        Ok(Self(name))
    }

    pub(super) fn unsupported(self, operation: &'static str) -> TransitionError {
        TransitionError::Unsupported {
            operation,
            key: self,
        }
    }
}

/// An ordered request in logical parent coordinates.
#[derive(Builder, Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Transition {
    pub scope: String,
    pub revision: u64,
    pub tracks: Vec<Track>,
}

#[derive(Builder, Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Track {
    pub key: LayerKey,
    pub role: Role,
    pub timing: Timing,
    #[builder(default)]
    pub input: InputPolicy,
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum Role {
    Enter { from: LayerState },
    Exit { to: LayerState },
    Shared,
}

#[derive(Builder, Clone, Copy, Debug, PartialEq, kithara_derive::BuiltDefault)]
#[non_exhaustive]
pub struct LayerState {
    #[builder(default)]
    pub pose: Pose,
    #[builder(default = 1.0)]
    pub opacity: f32,
    pub clip: Option<Rect>,
}

#[derive(Builder, Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Timing {
    #[builder(default)]
    pub delay: Duration,
    pub duration: Duration,
    #[builder(default)]
    pub easing: Easing,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum InputPolicy {
    #[default]
    Blocked,
    Destination,
    Navigation,
}

#[derive(Clone, Debug, Error, PartialEq)]
#[non_exhaustive]
pub enum TransitionError {
    #[error("empty layer key")]
    EmptyKey,
    #[error("adaptive stage needs viewport dimensions")]
    MissingViewport,
    #[error("invalid stage scope")]
    InvalidScope,
    #[error("stale or conflicting revision")]
    StaleRevision,
    #[error("duplicate layer {key:?}")]
    Duplicate { key: LayerKey },
    #[error("missing layer {key:?}")]
    Missing { key: LayerKey },
    #[error("incorrect role for {key:?}")]
    WrongRole { key: LayerKey },
    #[error("invalid {field} for {key:?}")]
    InvalidState { key: LayerKey, field: &'static str },
    #[error("unsupported {operation} for {key:?}")]
    Unsupported {
        key: LayerKey,
        operation: &'static str,
    },
    #[error("{count} active layers exceed the limit of 64")]
    Capacity { count: usize },
}

#[derive(Debug, Error)]
#[non_exhaustive]
#[error("stage {scope} revision {revision}: {cause}")]
pub struct Rejected {
    pub scope: String,
    pub revision: u64,
    #[source]
    pub cause: AdmissionError,
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum AdmissionError {
    #[error(transparent)]
    Image(#[from] crate::draw::Unsupported),
    #[error(transparent)]
    Plan(#[from] TransitionError),
    #[error(transparent)]
    Document(#[from] Box<UiDocError>),
    #[error(transparent)]
    Geometry(#[from] GeometryError),
    #[error("{reason}")]
    Mount { reason: String },
}

impl Rejected {
    pub(crate) fn new(rule: Option<&Transition>, cause: impl Into<AdmissionError>) -> Self {
        Self {
            scope: rule.map_or_else(String::new, |r| r.scope.clone()),
            revision: rule.map_or(0, |r| r.revision),
            cause: cause.into(),
        }
    }
}
