use std::path::{Path, PathBuf};

use kithara_net::HttpClient;
use kithara_platform::{CancelToken, tokio::runtime::Handle};
use kithara_ui::error::UiDocError;
use serde::de::DeserializeOwned;
use serde_yaml_ng::Value;
use url::Url;

use crate::{Registration, Secrets};

#[derive(Clone)]
pub struct Environment {
    runtime: Handle,
    net: HttpClient,
    secrets: Secrets,
}

impl Environment {
    #[must_use]
    pub const fn new(runtime: Handle, net: HttpClient, secrets: Secrets) -> Self {
        Self {
            runtime,
            net,
            secrets,
        }
    }

    #[must_use]
    pub const fn net(&self) -> &HttpClient {
        &self.net
    }

    /// # Errors
    /// Returns [`OpenUrlError`] when no browser takes the URL.
    pub fn open_url(&self, url: &Url) -> Result<(), OpenUrlError> {
        webbrowser::open(url.as_str()).map_err(OpenUrlError::from)
    }

    #[must_use]
    pub const fn runtime(&self) -> &Handle {
        &self.runtime
    }

    #[must_use]
    pub const fn secrets(&self) -> &Secrets {
        &self.secrets
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the browser did not open the URL")]
pub struct OpenUrlError(#[from] std::io::Error);

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, with)]
pub struct Context {
    cancel: CancelToken,
    section: Value,
    #[field(with)]
    settings_path: Option<PathBuf>,
}

impl Context {
    #[must_use]
    pub const fn new(cancel: CancelToken, section: Value) -> Self {
        Self {
            cancel,
            section,
            settings_path: None,
        }
    }

    #[must_use]
    pub fn cancel(self) -> CancelToken {
        self.cancel
    }

    /// # Errors
    /// Returns [`SectionError`] when the entry does not match that schema.
    pub fn section<T: DeserializeOwned>(&self) -> Result<T, SectionError> {
        T::deserialize(&self.section).map_err(|_| SectionError)
    }

    /// Native preference file; absent for an explicitly session-only source.
    #[must_use]
    pub fn settings_path(&self) -> Option<&Path> {
        self.settings_path.as_deref()
    }
}

/// Configuration schema mismatch. Omits the entry value to protect secrets.
#[derive(Debug, thiserror::Error)]
#[error("the entry does not match the plugin's schema")]
pub struct SectionError;

#[derive(Debug, thiserror::Error)]
#[error("sources.{id}: {cause}")]
pub struct RegisterError {
    id: &'static str,
    #[source]
    cause: Cause,
}

impl RegisterError {
    #[must_use]
    pub const fn new(id: &'static str, cause: Cause) -> Self {
        Self { id, cause }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Cause {
    #[error(transparent)]
    Section(#[from] SectionError),
    #[error("the native configuration directory is unavailable")]
    SettingsUnavailable,
    #[error("the plugin's document does not parse")]
    Document(#[source] Box<UiDocError>),
}

impl From<UiDocError> for Cause {
    fn from(error: UiDocError) -> Self {
        Self::Document(Box::new(error))
    }
}

pub struct Factory {
    pub id: &'static str,
    pub register: fn(&Environment, Context) -> Result<Registration, Cause>,
}
