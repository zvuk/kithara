//! GitLab registrations for independent native service runners.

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

/// Where a registration is issued, and the credentials that may issue one.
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

    const fn name(self) -> &'static str {
        match self {
            Self::Control => consts::MAC_CONTROL_RUNNER,
            Self::Device => consts::MAC_DEVICE_RUNNER,
            Self::Measurement => consts::MAC_MEASURE_RUNNER,
        }
    }

    const fn starts_paused(self) -> bool {
        matches!(self, Self::Measurement)
    }

    const fn tag(self) -> &'static str {
        match self {
            Self::Control => consts::MAC_CONTROL_TAG,
            Self::Device => consts::MAC_DEVICE_TAG,
            Self::Measurement => consts::MAC_MEASURE_TAG,
        }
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

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::{Arc, Mutex},
        thread,
    };

    use super::*;

    /// One request the fake GitLab saw: method, path and form body.
    type Seen = Arc<Mutex<Vec<(String, String, String)>>>;

    /// A GitLab that answers each path from `routes` and records every request.
    fn gitlab(routes: Vec<(&'static str, u16, String)>) -> (String, Seen) {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("bind the fake GitLab");
        let api = format!("http://{}/api/v4", server.server_addr());
        let seen = Seen::default();
        let record = Arc::clone(&seen);
        thread::spawn(move || {
            for mut request in server.incoming_requests() {
                let mut body = String::new();
                request
                    .as_reader()
                    .read_to_string(&mut body)
                    .expect("read the request body");
                let path = request.url().trim_start_matches("/api/v4").to_owned();
                let (status, answer) = routes
                    .iter()
                    .find(|(route, ..)| *route == path)
                    .map_or((404, "{}"), |(_, status, answer)| {
                        (*status, answer.as_str())
                    });
                record.lock().expect("record lock").push((
                    request.method().to_string(),
                    path,
                    body,
                ));
                request
                    .respond(tiny_http::Response::from_string(answer).with_status_code(status))
                    .expect("answer the request");
            }
        });
        (api, seen)
    }

    fn paths(seen: &Seen) -> Vec<String> {
        seen.lock()
            .expect("record lock")
            .iter()
            .map(|(method, path, _)| format!("{method} {path}"))
            .collect()
    }

    fn token_file(root: &Path) -> std::path::PathBuf {
        root.join(format!("runner-{}.token", consts::MAC_CONTROL_RUNNER))
    }

    fn properties(registration: Registration) -> serde_json::Value {
        serde_json::json!({
            "tag_list": [registration.tag()],
            "run_untagged": false,
            "runner_type": "project_type",
            "projects": [{"id": 42}],
            "paused": matches!(registration, Registration::Measurement)
        })
    }

    #[test]
    fn an_unpaused_measurement_registration_is_not_silently_reconfigured() {
        for existing in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            if existing {
                write_secure(
                    &directory.path().join("runner-macos-measured.token"),
                    "glrt-measure",
                )
                .unwrap();
            }
            let mut details = properties(Registration::Measurement);
            details["paused"] = false.into();
            let (api, seen) = gitlab(vec![
                (
                    "/personal_access_tokens/self",
                    200,
                    r#"{"scopes":["create_runner"]}"#.into(),
                ),
                (
                    "/user/runners",
                    201,
                    r#"{"id":7,"token":"glrt-measure"}"#.into(),
                ),
                ("/runners/verify", 200, r#"{"id":7}"#.into()),
                ("/runners/7", 200, details.to_string()),
            ]);
            let error = enrol(
                directory.path(),
                &Gitlab {
                    api: &api,
                    project: Some("42"),
                    token: Some("glpat-fixture"),
                },
                Registration::Measurement,
            )
            .unwrap_err();
            assert!(format!("{error:#}").contains("must be paused outside an admission window"));
            let expected = if existing {
                vec!["POST /runners/verify", "GET /runners/7"]
            } else {
                vec![
                    "GET /personal_access_tokens/self",
                    "POST /user/runners",
                    "GET /runners/7",
                ]
            };
            assert_eq!(paths(&seen), expected);
            assert_eq!(
                read_token(directory.path(), "macos-measured").unwrap(),
                "glrt-measure"
            );
        }
    }

    #[test]
    fn a_token_without_create_runner_issues_nothing() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let (api, seen) = gitlab(vec![(
            "/personal_access_tokens/self",
            200,
            r#"{"scopes":["api","read_repository"]}"#.into(),
        )]);

        let error = enrol(
            directory.path(),
            &Gitlab {
                api: &api,
                project: Some("42"),
                token: Some("glpat-fixture"),
            },
            Registration::Control,
        )
        .expect_err("a token that cannot create runners issues none");

        assert!(
            format!("{error:#}").contains(
                "GITLAB_TOKEN lacks create_runner: grant it or issue the control runner token"
            ),
            "{error:#}"
        );
        assert_eq!(paths(&seen), ["GET /personal_access_tokens/self"]);
        assert!(!token_file(directory.path()).exists());
    }

    #[test]
    fn a_rejected_token_stops_provisioning_instead_of_issuing_another() {
        let directory = tempfile::tempdir().expect("temporary directory");
        write_secure(&token_file(directory.path()), "glrt-removed").expect("write the token");
        let (api, seen) = gitlab(vec![("/runners/verify", 403, "{}".into())]);

        let error = enrol(
            directory.path(),
            &Gitlab {
                api: &api,
                project: Some("42"),
                token: Some("glpat-fixture"),
            },
            Registration::Control,
        )
        .expect_err("a rejected token is an error");

        assert!(
            format!("{error:#}").contains("rejects the control runner token"),
            "{error:#}"
        );
        assert_eq!(paths(&seen), ["POST /runners/verify"]);
        assert_eq!(
            fs::read_to_string(token_file(directory.path())).expect("read the token"),
            "glrt-removed"
        );
    }

    #[test]
    fn a_missing_token_is_issued_once_under_its_service_tag_alone() {
        for registration in [
            Registration::Control,
            Registration::Device,
            Registration::Measurement,
        ] {
            let directory = tempfile::tempdir().expect("temporary directory");
            let (api, seen) = gitlab(vec![
                (
                    "/personal_access_tokens/self",
                    200,
                    r#"{"scopes":["api","create_runner"]}"#.into(),
                ),
                (
                    "/user/runners",
                    201,
                    r#"{"id":7,"token":"glrt-control"}"#.into(),
                ),
                ("/runners/verify", 200, r#"{"id":7}"#.into()),
                ("/runners/7", 200, properties(registration).to_string()),
            ]);
            let gitlab = Gitlab {
                api: &api,
                project: Some("42"),
                token: Some("glpat-fixture"),
            };

            enrol(directory.path(), &gitlab, registration).expect("the registration is issued");
            enrol(directory.path(), &gitlab, registration).expect("the issued token is accepted");

            assert_eq!(
                read_token(directory.path(), registration.name()).expect("a 0600 glrt token file"),
                "glrt-control"
            );
            assert_eq!(
                paths(&seen),
                [
                    "GET /personal_access_tokens/self",
                    "POST /user/runners",
                    "GET /runners/7",
                    "POST /runners/verify",
                    "GET /runners/7",
                ]
            );
            let form = seen.lock().expect("record lock")[1].2.clone();
            let fields: Vec<(String, String)> = form
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect();
            for expected in [
                ("runner_type", "project_type"),
                ("project_id", "42"),
                ("tag_list", registration.tag()),
                ("run_untagged", "false"),
                (
                    "paused",
                    if matches!(registration, Registration::Measurement) {
                        "true"
                    } else {
                        "false"
                    },
                ),
            ] {
                assert!(
                    fields
                        .iter()
                        .any(|(key, value)| (key.as_str(), value.as_str()) == expected),
                    "{expected:?} missing from {form}"
                );
            }
        }
    }

    #[test]
    fn wrong_runner_properties_stop_provisioning_without_reissuing_or_retagging() {
        for registration in [
            Registration::Control,
            Registration::Device,
            Registration::Measurement,
        ] {
            for (field, value) in [
                ("tag_list", serde_json::json!(["kithara-macos"])),
                (
                    "tag_list",
                    serde_json::json!([registration.tag(), "kithara-macos"]),
                ),
                ("run_untagged", serde_json::json!(true)),
                ("projects", serde_json::json!([{"id": 77}])),
                ("projects", serde_json::json!([{"id": 42}, {"id": 77}])),
                ("runner_type", serde_json::json!("instance_type")),
            ] {
                for existing in [false, true] {
                    let directory = tempfile::tempdir().unwrap();
                    let path = directory
                        .path()
                        .join(format!("runner-{}.token", registration.name()));
                    if existing {
                        write_secure(&path, "glrt-control").unwrap();
                    }
                    let mut details = properties(registration);
                    details[field] = value.clone();
                    let (api, seen) = gitlab(vec![
                        (
                            "/personal_access_tokens/self",
                            200,
                            r#"{"scopes":["create_runner"]}"#.into(),
                        ),
                        (
                            "/user/runners",
                            201,
                            r#"{"id":7,"token":"glrt-control"}"#.into(),
                        ),
                        ("/runners/verify", 200, r#"{"id":7}"#.into()),
                        ("/runners/7", 200, details.to_string()),
                    ]);
                    let gitlab = Gitlab {
                        api: &api,
                        project: Some("42"),
                        token: Some("glpat-fixture"),
                    };
                    for _ in 0..2 {
                        let error = enrol(directory.path(), &gitlab, registration)
                            .expect_err("unqualified registration");
                        assert!(
                            format!("{error:#}").contains(registration.label()),
                            "{error:#}"
                        );
                    }
                    assert_eq!(fs::read_to_string(path).unwrap(), "glrt-control");
                    assert_eq!(
                        paths(&seen)
                            .iter()
                            .filter(|path| *path == "POST /user/runners")
                            .count(),
                        usize::from(!existing)
                    );
                    assert!(paths(&seen).iter().all(|path| !path.starts_with("PUT ")));
                }
            }
        }
    }
}
