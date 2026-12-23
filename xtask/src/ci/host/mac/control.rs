use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    StatusCode,
    blocking::{Client, Response},
    header::{HeaderMap, HeaderValue},
};
use serde::{Deserialize, de::DeserializeOwned};
use tracing::info;

use super::runners::{read_token, write_secure};
use crate::consts;

/// Where a registration is issued, and the credentials that can issue one.
pub(super) struct Gitlab<'a> {
    /// The REST root, `<origin>/api/v4`.
    pub(super) api: &'a str,
    pub(super) project: Option<&'a str>,
    pub(super) token: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub(super) enum Registration {
    Control,
    Device,
    Measurement,
}

impl Registration {
    const fn name(self) -> &'static str {
        match self {
            Self::Control => consts::MAC_CONTROL_RUNNER,
            Self::Device => consts::MAC_DEVICE_RUNNER,
            Self::Measurement => consts::MAC_MEASURE_RUNNER,
        }
    }

    const fn tag(self) -> &'static str {
        match self {
            Self::Control => consts::MAC_CONTROL_TAG,
            Self::Device => consts::MAC_DEVICE_TAG,
            Self::Measurement => consts::MAC_MEASURE_TAG,
        }
    }

    const fn description(self) -> &'static str {
        match self {
            Self::Control => consts::MAC_CONTROL_DESCRIPTION,
            Self::Device => consts::MAC_DEVICE_DESCRIPTION,
            Self::Measurement => consts::MAC_MEASURE_DESCRIPTION,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Device => "device",
            Self::Measurement => "measurement",
        }
    }

    const fn starts_paused(self) -> bool {
        matches!(self, Self::Measurement)
    }
}

#[derive(Deserialize)]
struct AccessToken {
    scopes: Vec<String>,
}

#[derive(Deserialize)]
struct Issued {
    id: u64,
    token: String,
}

#[derive(Deserialize)]
struct Verified {
    id: u64,
}

#[derive(Deserialize)]
struct AssignedProject {
    id: u64,
}

#[derive(Deserialize)]
struct Runner {
    tag_list: Vec<String>,
    run_untagged: bool,
    runner_type: String,
    projects: Vec<AssignedProject>,
    paused: bool,
}

/// Leaves a token GitLab accepts in `root`, issuing a registration only when
/// there is no token file.
///
/// A file whose token GitLab rejects stops provisioning. Issuing another would
/// leave the rejected registration behind and hide why it stopped working.
pub(super) fn enrol(root: &Path, gitlab: &Gitlab<'_>, registration: Registration) -> Result<()> {
    let label = registration.label();
    let path = root.join(format!("runner-{}.token", registration.name()));
    let token = gitlab
        .token
        .context("GITLAB_TOKEN is not set: provisioning verifies runner properties with it")?;
    let project = gitlab
        .project
        .context("CI_PROJECT_ID is not set: provisioning verifies runner ownership with it")?;
    let project_id = project
        .parse::<u64>()
        .context("CI_PROJECT_ID is not a numeric project id")?;
    let mut credential =
        HeaderValue::from_str(token).context("GITLAB_TOKEN is not a usable header value")?;
    credential.set_sensitive(true);
    let mut headers = HeaderMap::new();
    headers.insert("PRIVATE-TOKEN", credential);
    let client = Client::builder()
        .no_proxy()
        .timeout(consts::GITLAB_API_TIMEOUT)
        .default_headers(headers)
        .build()
        .context("building the GitLab client")?;
    let id = if path.try_exists()? {
        let token = read_token(root, registration.name())?;
        let response = client
            .post(format!("{}/runners/verify", gitlab.api))
            .form(&[("token", token.as_str())])
            .send()
            .with_context(|| format!("verifying the {label} runner token"))?;
        if response.status() == StatusCode::FORBIDDEN {
            bail!(
                "GitLab rejects the {label} runner token in {}: its registration is gone. \
                 Remove the file and provision again to issue a new one",
                path.display()
            );
        }
        let verified: Verified = json(response, &format!("verifying the {label} runner token"))?;
        verified.id
    } else {
        let issued = issue(&client, gitlab, registration)?;
        write_secure(&path, &issued.token)?;
        info!(tag = registration.tag(), "runner registration issued");
        issued.id
    };
    let runner: Runner = json(
        client
            .get(format!("{}/runners/{id}", gitlab.api))
            .send()
            .context("reading runner properties")?,
        "reading runner properties",
    )?;
    ensure!(
        runner.tag_list == [registration.tag()] && !runner.run_untagged,
        "the {label} runner must accept only its {} tag and refuse untagged jobs",
        registration.tag()
    );
    ensure!(
        runner.runner_type == "project_type"
            && matches!(runner.projects.as_slice(), [assigned] if assigned.id == project_id),
        "the {label} runner must belong only to project {project_id}"
    );
    ensure!(
        !registration.starts_paused() || runner.paused,
        "the measurement runner must be paused outside an admission window"
    );
    Ok(())
}

fn issue(client: &Client, gitlab: &Gitlab<'_>, registration: Registration) -> Result<Issued> {
    let label = registration.label();
    let project = gitlab.project.context("CI_PROJECT_ID is not set")?;
    let granted: AccessToken = json(
        client
            .get(format!("{}/personal_access_tokens/self", gitlab.api))
            .send()
            .context("reading the scopes of GITLAB_TOKEN")?,
        "reading the scopes of GITLAB_TOKEN",
    )?;
    ensure!(
        granted
            .scopes
            .iter()
            .any(|scope| scope == consts::CREATE_RUNNER_SCOPE),
        "GITLAB_TOKEN lacks {}: grant it or issue the {label} runner token",
        consts::CREATE_RUNNER_SCOPE
    );

    let issued: Issued = json(
        client
            .post(format!("{}/user/runners", gitlab.api))
            .form(&[
                ("runner_type", "project_type"),
                ("project_id", project),
                ("description", registration.description()),
                ("tag_list", registration.tag()),
                ("run_untagged", "false"),
                ("locked", "true"),
                ("access_level", "not_protected"),
                (
                    "paused",
                    if registration.starts_paused() {
                        "true"
                    } else {
                        "false"
                    },
                ),
            ])
            .send()
            .with_context(|| format!("issuing the {label} runner"))?,
        &format!("issuing the {label} runner"),
    )?;
    ensure!(
        issued.token.starts_with("glrt-") && !issued.token.chars().any(char::is_whitespace),
        "GitLab issued the {label} runner an unexpected token"
    );
    Ok(issued)
}

fn json<T: DeserializeOwned>(response: Response, action: &str) -> Result<T> {
    let status = response.status();
    if !status.is_success() {
        bail!("{action} failed with HTTP {status}");
    }
    response
        .json()
        .with_context(|| format!("{action}: unreadable response"))
}
