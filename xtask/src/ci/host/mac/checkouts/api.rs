#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    collections::BTreeSet,
    fs,
    path::{Component, Path},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use reqwest::{
    StatusCode,
    blocking::Client,
    header::{HeaderMap, HeaderValue},
};
use time::{OffsetDateTime, format_description::well_known::Rfc2822};
use tracing::{info, warn};

use super::{
    super::read_secret,
    owner::{Control, checkout_retention},
    state::{BridgeBody, JobBody, PipelineBody, ProjectBody, Qualified, TokenBody, qualify},
};
use crate::{ci::config::CiConfig, consts};

pub(super) fn read_credential(config: &CiConfig, path: &Path) -> Result<String> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        bail!("pipeline checkout credential path must be absolute");
    }
    #[cfg(not(unix))]
    {
        let _ = config;
        bail!("pipeline checkout credential ownership can only be checked on Unix");
    }
    #[cfg(unix)]
    {
        let before = fs::symlink_metadata(path)
            .with_context(|| format!("reading pipeline checkout credential {}", path.display()))?;
        ensure_ci_owner(&before, config)?;
        let token = read_secret(path).context("reading the pipeline checkout credential")?;
        let after = fs::symlink_metadata(path).with_context(|| {
            format!("re-reading pipeline checkout credential {}", path.display())
        })?;
        ensure_ci_owner(&after, config)?;
        if before.dev() != after.dev() || before.ino() != after.ino() || before.uid() != after.uid()
        {
            bail!("pipeline checkout credential changed while it was read");
        }
        if token.starts_with("glrt-") || token.chars().any(char::is_whitespace) {
            bail!("pipeline checkout credential must be a read_api token, not a runner token");
        }
        Ok(token)
    }
}

fn ensure_ci_owner(metadata: &fs::Metadata, config: &CiConfig) -> Result<()> {
    #[cfg(unix)]
    {
        let owner = metadata.uid();
        if !credential_owner_ok(owner, config.host.ci_uid, config.host.sync_uid) {
            bail!(
                "pipeline checkout credential must be owned by ci uid {}, not {owner}",
                config.host.ci_uid
            );
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (metadata, config);
        bail!("pipeline checkout credential ownership can only be checked on Unix");
    }
}

pub(super) fn credential_owner_ok(owner: u32, ci_uid: u32, sync_uid: u32) -> bool {
    owner != 0 && owner != sync_uid && owner == ci_uid
}

pub(super) struct Gitlab {
    client: Client,
    origin: String,
    pub(super) deadline: Instant,
    pub(super) halted: bool,
    server_now: Option<SystemTime>,
    next_page_header: Option<String>,
}

impl Gitlab {
    pub(super) fn open(origin: &str, token: &str, budget: Duration) -> Result<Option<Self>> {
        let mut credential = HeaderValue::from_str(token)
            .context("pipeline checkout credential is not a header value")?;
        credential.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert("PRIVATE-TOKEN", credential);
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(consts::GITLAB_API_TIMEOUT)
            .default_headers(headers)
            .build()
            .context("building the pipeline checkout client")?;
        let mut api = Self {
            client,
            origin: origin.trim_end_matches('/').to_owned(),
            deadline: Instant::now() + budget,
            halted: false,
            server_now: None,
            next_page_header: None,
        };
        match api.activate() {
            Ok(()) => Ok(Some(api)),
            Err(Control::Halt | Control::Keep) => Ok(None),
        }
    }

    pub(super) fn bind(&mut self, project_path: &str) -> Result<u64, Control> {
        let project: ProjectBody = self.get(
            &format!("/api/v4/projects/{}", encode_project(project_path)),
            Scope::Pass,
        )?;
        if project.path_with_namespace != project_path || project.id == 0 {
            self.halted = true;
            warn!("pipeline checkout project binding did not match; retaining checkouts");
            return Err(Control::Halt);
        }
        Ok(project.id)
    }

    pub(super) fn snapshot(
        &mut self,
        project_id: u64,
        pipeline_id: u64,
        path: &Path,
        under_pressure: bool,
    ) -> Result<Qualified, Control> {
        let pipeline: PipelineBody = self.get(
            &format!("/api/v4/projects/{project_id}/pipelines/{pipeline_id}"),
            Scope::Entry,
        )?;
        let jobs = self.paged(
            &format!(
                "/api/v4/projects/{project_id}/pipelines/{pipeline_id}/jobs?include_retried=true&per_page={}", consts::PIPELINE_CHECKOUT_PAGE_LEN
            ),
            |job: &JobBody| job.id,
        )?;
        let bridges = self.paged(
            &format!(
                "/api/v4/projects/{project_id}/pipelines/{pipeline_id}/bridges?per_page={}",
                consts::PIPELINE_CHECKOUT_PAGE_LEN
            ),
            |bridge: &BridgeBody| bridge.id,
        )?;
        let now = self.server_now.ok_or_else(|| {
            note_keep(pipeline_id, "server_clock");
            Control::Keep
        })?;
        let retention =
            checkout_retention(path, &jobs, under_pressure, self.deadline).map_err(|error| {
                warn!(
                    pipeline = pipeline_id,
                    %error,
                    "retaining checkout with unreadable handoff state"
                );
                Control::Keep
            })?;
        qualify(
            project_id,
            pipeline_id,
            pipeline,
            jobs,
            bridges,
            now,
            retention,
        )
        .map_err(|reason| {
            note_keep(pipeline_id, reason);
            Control::Keep
        })
    }

    fn activate(&mut self) -> Result<(), Control> {
        let token: TokenBody = self.get("/api/v4/personal_access_tokens/self", Scope::Pass)?;
        if token.revoked || !token.active || token.scopes != ["read_api"] {
            self.halted = true;
            warn!(
                "pipeline checkout credential is not an active read_api token; retaining checkouts"
            );
            return Err(Control::Halt);
        }
        Ok(())
    }

    fn paged<T, F>(&mut self, stem: &str, mut id_of: F) -> Result<Vec<T>, Control>
    where
        T: serde::de::DeserializeOwned,
        F: FnMut(&T) -> u64,
    {
        let mut collected = Vec::new();
        let mut seen = BTreeSet::new();
        let mut page = 1_u32;
        loop {
            if page > 1_000 {
                warn!("pipeline checkout listing did not end; retaining the checkout");
                return Err(Control::Keep);
            }
            let batch: Vec<T> = self.get(&format!("{stem}&page={page}"), Scope::Entry)?;
            if batch.len() > consts::PIPELINE_CHECKOUT_PAGE_LEN {
                warn!("pipeline checkout page exceeded its known size; retaining the checkout");
                return Err(Control::Keep);
            }
            for item in &batch {
                if !seen.insert(id_of(item)) {
                    warn!("pipeline checkout page repeated an entry; retaining the checkout");
                    return Err(Control::Keep);
                }
            }
            let next = self.next_inventory_page(page)?;
            collected.extend(batch);
            match next {
                Some(next) => page = next,
                None => return Ok(collected),
            }
        }
    }

    fn next_inventory_page(&self, current: u32) -> Result<Option<u32>, Control> {
        let Some(header) = &self.next_page_header else {
            warn!("pipeline checkout pagination metadata missing; retaining the checkout");
            return Err(Control::Keep);
        };
        if header.is_empty() {
            return Ok(None);
        }
        let next = header.parse::<u32>().ok();
        if next.is_none() || next != current.checked_add(1) {
            warn!(
                "pipeline checkout pagination did not advance coherently; retaining the checkout"
            );
            return Err(Control::Keep);
        }
        Ok(next)
    }

    fn get<T: serde::de::DeserializeOwned>(
        &mut self,
        path: &str,
        scope: Scope,
    ) -> Result<T, Control> {
        if self.halted {
            return Err(Control::Halt);
        }
        let Some(timeout) = request_budget(self.deadline) else {
            self.halted = true;
            warn!("pipeline checkout cleanup reached its deadline; retaining the rest");
            return Err(Control::Halt);
        };
        let url = format!("{}{path}", self.origin);
        let response = match self.client.get(&url).timeout(timeout).send() {
            Ok(response) => response,
            Err(error) => {
                self.halted = true;
                warn!(%error, "pipeline checkout query failed; retaining the rest");
                return Err(Control::Halt);
            }
        };
        self.read_response(response, scope)
    }

    fn read_response<T: serde::de::DeserializeOwned>(
        &mut self,
        response: reqwest::blocking::Response,
        scope: Scope,
    ) -> Result<T, Control> {
        let status = response.status();
        self.server_now = response_clock(response.headers());
        self.next_page_header = response
            .headers()
            .get("x-next-page")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        if status == StatusCode::NOT_FOUND {
            return Err(self.missing(scope));
        }
        if !status.is_success() {
            self.halted = true;
            warn!(%status, "pipeline checkout query was rejected; retaining the rest");
            return Err(Control::Halt);
        }
        match response.json() {
            Ok(body) => Ok(body),
            Err(error) => {
                warn!(%error, "pipeline checkout response did not match the expected document");
                Err(self.schema(scope))
            }
        }
    }

    fn missing(&mut self, scope: Scope) -> Control {
        match scope {
            Scope::Pass => {
                self.halted = true;
                warn!("pipeline checkout authority is missing; retaining checkouts");
                Control::Halt
            }
            Scope::Entry => {
                info!("pipeline checkout is missing on the server; retaining it");
                Control::Keep
            }
        }
    }

    fn schema(&mut self, scope: Scope) -> Control {
        match scope {
            Scope::Pass => {
                self.halted = true;
                Control::Halt
            }
            Scope::Entry => Control::Keep,
        }
    }
}

#[derive(Clone, Copy)]
enum Scope {
    Pass,
    Entry,
}

pub(super) fn encode_project(path: &str) -> String {
    path.split('/')
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("%2F")
}

fn encode_segment(segment: &str) -> String {
    let mut encoded = String::new();
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn note_keep(pipeline: u64, reason: &str) {
    match reason {
        "status" | "manual" | "young" => {
            info!(pipeline, reason, "retaining pipeline checkout");
        }
        _ => warn!(pipeline, reason, "retaining pipeline checkout"),
    }
}

fn request_budget(deadline: Instant) -> Option<Duration> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    let budget = remaining.min(consts::GITLAB_API_TIMEOUT);
    (budget >= Duration::from_millis(200)).then_some(budget)
}

pub(super) fn response_clock(headers: &HeaderMap) -> Option<SystemTime> {
    let date = headers.get(reqwest::header::DATE)?.to_str().ok()?;
    let seconds = OffsetDateTime::parse(date, &Rfc2822).ok()?.unix_timestamp();
    Some(UNIX_EPOCH + Duration::from_secs(u64::try_from(seconds).ok()?))
}
