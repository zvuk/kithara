use std::{collections::BTreeMap, num::NonZeroU64};

use anyhow::{Context, Result, ensure};
use kithara_devtools::common::timestamp::unix_time_secs;
use tracing::{info, warn};

use super::{
    Bridge, JudgeInput, Ledger, LedgerEntry, PullBridge, ReconcileLock, VerificationState, checks,
    is_trusted_pull, require_sha, resolve_pipeline,
};
use crate::ci::{
    bridge::{
        api::dispatch_rejection,
        placement::{Cancellation, Execution},
    },
    lane::plan::{PlanRequest, PlanningPolicy, bridge::Routes},
};

impl Bridge {
    pub(in crate::ci::bridge) fn place(
        &self,
        request: PlanRequest,
        policy: &PlanningPolicy,
        routes: &Routes,
        queue_seconds: NonZeroU64,
        github_control: bool,
    ) -> Result<()> {
        let _lock = ReconcileLock::acquire(&self.config.state_dir)?;
        let ledger = Ledger::new(&self.config.state_dir)?;
        let identity = &request.identity;
        require_sha("placement head", &identity.head)?;
        require_sha("placement base", &identity.base)?;
        let trusted = self.resolve_trusted_authors()?;
        let pulls = self.open_pull_requests()?;
        let mut matching = pulls.iter().filter(|pull| {
            pull.head_sha == identity.head
                && is_trusted_pull(pull, &trusted, &self.config.github_repo)
        });
        let pull = matching
            .next()
            .context("no trusted open pull for this head")?;
        ensure!(matching.next().is_none(), "ambiguous pull request head");
        ensure!(
            !trusted.is_incomplete() || !super::shared_head(&pulls, pull),
            "unresolved pull request ownership"
        );
        self.repo.fetch(&self.github, &self.gitlab)?;
        let current = self.github.head()?;
        ensure!(current == self.gitlab.head()?, "default branches differ");
        ensure!(
            !ledger.owns_default_context(&identity.head, &current)?,
            "placement cannot own the default branch verdict"
        );
        let prior = ledger.latest_base(&identity.head)?;
        ensure!(
            identity.base == current
                || prior
                    .as_ref()
                    .is_some_and(|latest| latest.base == identity.base),
            "placement must use the current or recorded base"
        );
        self.fetch_pull_head(pull.number, &identity.head)?;
        let placement =
            self.repo
                .placement(pull, request, policy, routes, queue_seconds, github_control)?;
        self.repo.check_objects(&placement)?;
        let identity = &placement.plan.request.identity;
        if prior
            .as_ref()
            .is_some_and(|latest| latest.base == identity.base)
            && ledger
                .get(&identity.head, &identity.base)?
                .is_some_and(|entry| {
                    entry
                        .execution
                        .as_ref()
                        .is_some_and(|run| run.placement == placement)
                })
        {
            return Ok(());
        }
        let previous = ledger
            .placements(&current)?
            .into_iter()
            .map(|(placement, _)| placement)
            .find(|current| current.plan.request.identity.head == identity.head);
        self.retire_placement(
            previous.as_ref().unwrap_or(&placement),
            ledger.owns_default_context(&identity.head, &current)?,
        )?;
        let entry = ledger.place(placement)?;
        info!(head = %pull.head_sha, attempt = entry.attempt, "placement reserved");
        Ok(())
    }

    pub(in crate::ci::bridge) fn restore_native(
        &self,
        head: &str,
        base: &str,
        attempt: u64,
    ) -> Result<()> {
        let _lock = ReconcileLock::acquire(&self.config.state_dir)?;
        require_sha("placement head", head)?;
        require_sha("placement base", base)?;
        let ledger = Ledger::new(&self.config.state_dir)?;
        let entry = ledger.get(head, base)?.context("missing placement")?;
        let run = entry.execution.as_ref().context("missing execution")?;
        ensure!(
            ledger
                .latest_base(head)?
                .is_some_and(|latest| latest.base == base)
                && entry.attempt == attempt,
            "restore requires the current placement attempt"
        );
        self.retire_placement(
            &run.placement,
            ledger.owns_default_context(head, &self.github.head()?)?,
        )?;
        ledger.restore_native(head, base, attempt)
    }

    pub(super) fn reconcile_placement(
        &self,
        ledger: &Ledger,
        input: &JudgeInput<'_>,
        entry: &LedgerEntry,
    ) -> Result<()> {
        let pull = input.pull;
        let base = input
            .verified_base
            .as_deref()
            .context("missing placement base")?;
        let head = &pull.head_sha;
        let run = entry.execution.as_ref().context("missing execution")?;
        let placement = &run.placement;
        let size = self.report_review_size(pull, input.base_sha);
        if input.uncertain {
            self.retire_placement(
                placement,
                ledger.owns_default_context(head, input.base_sha)?,
            )?;
            return size;
        }
        let owned = input.owns(placement.pull_number);
        let valid = owned
            && placement.matches(pull)
            && entry.state != VerificationState::Cancelled
            && placement.plan.request.identity.base == base
            && entry.scope == placement.scope()
            && run.cancellation.is_none()
            && !run.queue_blocked;
        if valid
            && entry.state == VerificationState::Testing
            && size.is_ok()
            && let Err(error) = self.start_placement(ledger, entry, run)
        {
            warn!(%head, error = %format_args!("{error:#}"), "placement admission blocked");
        }
        let current = ledger.get(head, base)?.context("placement disappeared")?;
        ensure!(current.attempt == entry.attempt, "placement superseded");
        let run = current.execution.as_ref().context("missing execution")?;
        let LedgerEntry {
            attempt: number,
            pipeline_id: pipeline,
            state,
            ..
        } = current;
        let attempt = checks::Attempt {
            run,
            number,
            pipeline,
            now: unix_time_secs()?,
            state,
        };
        let (latest, read_error) = match self.github.latest_statuses(head) {
            Ok(statuses) => (statuses, None),
            Err(error) => (BTreeMap::new(), Some(error)),
        };
        let mut projection = checks::project_plan(
            &self.github,
            &self.gitlab,
            pull,
            &attempt,
            &latest,
            valid && read_error.is_none(),
            ledger,
        )?;
        let current = ledger
            .get(head, base)?
            .context("placement disappeared after observation")?;
        ensure!(
            current.attempt == entry.attempt,
            "placement superseded during observation"
        );
        if valid
            && projection.state != VerificationState::Testing
            && (current.state == VerificationState::Testing
                || (current.state == VerificationState::Rejected && projection.queue_blocked))
        {
            let summary = projection
                .statuses
                .iter()
                .find(|status| status.context == "kithara/ci")
                .context("missing placement aggregate")?;
            ledger.finish_placement(
                &current,
                projection.state,
                projection.queue_blocked,
                summary.description.clone(),
            )?;
        }
        if !input.accepts_base(entry.scope, entry.state)
            || !input.accepts_base(entry.scope, projection.state)
        {
            projection.withdraw_success();
        }
        let published = self
            .github
            .report_checks(head, &projection.statuses, &latest);
        let stopping = !owned
            || projection.queue_blocked
            || !placement.matches(pull)
            || run.cancellation.is_some();
        let hosted_active =
            run.github_requested && run.github_cancellation != Some(Cancellation::Observed);
        if stopping
            && run.gitlab_requested
            && (run.cancellation != Some(Cancellation::Observed) || hosted_active)
        {
            self.cancel_pipelines(&placement.reference(current.attempt))?;
        }
        published?;
        if let Some(error) = read_error {
            return Err(error);
        }
        size
    }

    fn start_placement(&self, ledger: &Ledger, entry: &LedgerEntry, run: &Execution) -> Result<()> {
        if run.gitlab_rejection.is_some() {
            return Ok(());
        }
        let placement = &run.placement;
        let identity = &placement.plan.request.identity;
        let (head, base) = (&identity.head, &identity.base);
        let attempt = entry.attempt;
        let reference = placement.reference(attempt);
        if entry.pipeline_id.is_none() {
            self.repo.check_objects(placement)?;
            ensure!(
                run.gitlab_requested || unix_time_secs()? < run.deadline,
                "admission expired"
            );
            if !run.gitlab_requested {
                self.push_gitlab(&placement.merge_commit, &reference)?;
            }
            self.gitlab
                .check_review_ref(&reference, &placement.merge_commit)?;
            let previous = self.verification_pipelines(&reference, head, base)?;
            let id = if run.gitlab_requested {
                let id = resolve_pipeline(&previous)?.context("waiting for GitLab receipt")?;
                ensure!(
                    self.gitlab.check_placement(placement, attempt, id)?,
                    "wrong receipt"
                );
                id
            } else {
                ensure!(previous.is_empty(), "unexpected pipeline before dispatch");
                ensure!(unix_time_secs()? < run.deadline, "admission expired");
                ledger.update_execution(head, base, attempt, |run| run.gitlab_requested = true)?;
                let result = self.gitlab.create_placement(placement, attempt);
                if let Err(error) = &result
                    && let Some(code) = dispatch_rejection(error)
                {
                    ledger.update_execution(head, base, attempt, |run| {
                        run.gitlab_requested = false;
                        run.gitlab_rejection = Some(code);
                    })?;
                }
                result?
            };
            ledger.attach(head, base, attempt, id)?;
        }
        if placement.plan.github.is_some()
            && !run.github_requested
            && run.github_rejection.is_none()
            && unix_time_secs()? < run.deadline
        {
            self.github.dispatch_placement(placement, |result| {
                if matches!(result, Ok(None)) {
                    ensure!(unix_time_secs()? < run.deadline, "admission expired");
                }
                ledger.update_execution(head, base, attempt, |run| {
                    run.github_requested = result.is_ok();
                    run.github_rejection = result.err();
                    run.github_run = result.ok().flatten();
                })
            })?;
        }
        Ok(())
    }
}
