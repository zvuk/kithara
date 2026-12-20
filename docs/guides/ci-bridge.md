# CI bridge and verdict

## Repository bridge

`ci host mac --config` sets top-level `host_root` (`<host_root>` below, not a fixed volume name).

### Configuration and setup

- Copy `.config/bridge/config.example.toml` to `<host_root>/services/bridge/config.toml`. Config and both tokens belong to `sync_user` (`sync_uid`), mode `0600`.
- GitHub token scopes: `Contents: write`, `Pull requests: read`, `Actions: read`, `Checks: read`, `Commit statuses: write`. Read scopes must cover each mirrored contributing repo.
- Check with `ci bridge validate` (no mutation), then run `ci host mac activate-bridge`.
- Keep `github_branch` (`main`) and `gitlab_branch` (`develop`) separate. A swap is silent (GitHub returns empty pull list for unknown base).
- Daemon runs the installed binary; merges do not replace it. Initial install and service/profile changes use `ci host mac install-services`, then reload launchd (`launchctl print` shows loaded definition).
- Binary-only update: replace `<host_root>/toolchains/shared-bin/kithara-ci` (run through `/usr/bin/env` each tick). Keep previous binary, check source revision/checksum, copy beside active, recheck checksum, swap atomically. Run `ci bridge validate` as `sync_user` through sudo grant, reconcile once, compare live PR statuses. Roll back atomically on failure; no need to replace root-owned `services/bin` or restart runners. Argument/cadence changes need reloaded launchd definitions.

### Synchronization and status projection

- Default branches fast-forward only, in whichever direction is behind. Never synthesize commits or force-push diverged branches.
- For open PR heads, the bridge reads the PR source repo (no fork/host allowlist). Actions jobs, commit statuses, and check runs map under `GitHub /` (summary: `kithara/github-ci`). External CI must publish to that source repo and exact commit. Observed `ci.yml` still requires passing `CI required`.
- Source commit statuses exclude `kithara/pr-size`, `kithara/github-ci`, `kithara/gitlab-verification`, `kithara/ci`, and the `GitHub /`, `GitLab /`, and `kithara/check/` namespaces, without case sensitivity. Native check runs keep their provider identity even when their names match those contexts.
- GitLab verification parent and child jobs map under `GitLab /` with source links and diagnostic text. External CI must emit separate signals per job; private unpublished jobs stay invisible. Jobs keep actual results, including failures GitLab's verdict allows.
- `kithara/gitlab-verification` is the merge verdict against its recorded base. Missing runs, active retries, and unreadable sources cannot reuse a previous green summary.

### PR size policy

- `kithara/pr-size` reads `[ext.ci].pr_review_line_limit` in `.config/xtask.toml` at the trusted target commit (checked-in: 5000). PRs cannot raise their limit; target changes apply next tick. Missing/invalid policy emits error status.
- Review lines = added text lines from merge-base (deleted lines and unchanged moves cost zero; edits to moved files count additions; binaries have no count). Git computes from fetched objects, ignoring truncated APIs.
- Branch protection or rulesets enforce merge blocks. Require `kithara/pr-size` on target while keeping host-summary and unrelated protections. Rules admin and bridge install are separate privileges.

### Rollout and rollback

- Record reviewed commit, trusted target policy commit, and binary hash; keep previous reviewed binary.
- Check private config without copying tokens into evidence. Confirm active launchd binary matches artifact; check linked job statuses on a live PR.
- `activate` also restarts Colima and GitLab Runner; coordinate with active jobs (not a bridge-only restart).
- Rollback restores previous binary and matching trusted target policy, then activates bridge. Policy changes use target-branch review. Keep size requirement active; report rollout incomplete until required statuses return.
- Trusted target must carry positive review-limit before activating a binary that reads it. Check Actions/checks/status access per source repo and compare projected results. Local fixtures prove observation; live statuses prove runtime acceptance.

### Trust and author gating

- GitLab verification runs only for open PRs from numeric GitHub user IDs in `trusted_authors` whose head is in `github_repo` or their fork.
- Dispatch sends `inputs.expected_sha`, cancels mismatched runs before/after posting, and `CI authorization` checks `github.sha` before self-hosted jobs.
- Entries accept positive IDs or `$VAR_NAME` GitLab vars read per tick (logins in status text only). JSON `404` blocks new runs without sweeping quarantine refs. API or parse errors fail closed before status updates or sweeps; default-branch sync runs separately.
- Untrusted PRs skip GitLab push, ledger writes, and dispatch, reporting `pending` on `kithara/gitlab-verification` and `GitLab / pipeline` even if `kithara/pr-size` fails. Source checks keep mirroring unless a trusted PR shares that SHA.
- Removing an ID in HTTP `200` data cancels and sweeps its quarantine refs next tick; restoring trust restores ledger verdicts without re-running.

### Verification lifecycle and recovery

- When default branches match, the bridge reserves exact head/base, publishes one quarantine ref, and starts a GitLab pipeline (`kithara/gitlab-verification`, advisory; maintainer merges).
- Every verdict names the judged default-branch commit. If base moves after a pass, next tick sets `pending` (older base). Each default-branch commit keeps its own pipeline verdict, watched until finished. Statuses link to pipelines. Next try after base move reserves a new ref.
- Judge on the dispatch-triggered child, never its parent (reports `success` over cancelled child). Divergence fails closed with one deduplicated GitLab incident.
- Rejections record exact head/base and refuse on sight; `ci bridge retry` reopens that exact key.
- `ci bridge readmit --config <config> --github-sha <head> --base-sha <expected-base>` admits a settled head on the current synchronized base (both branches must match `<expected-base>`). Unsynchronized GitHub updates must sync and pass import trust first. Holds reconciliation lock during observation and ledger write. Creates no pipeline and publishes no success; next tick runs normal guards.
- Old receipts stay unchanged; new keys start empty (no pipeline, merge tree, selection, repeats, or carried proof). Existing keys return unchanged (use `retry`). Older `Testing` entries block re-admission even without a pipeline ID (`readmit` never cancels/moves them). Rollback keeps ledger format and keys; it never undoes started pipelines.
- Stopped runs (emptied queues, auto-cancels, runner takedowns) are not verdicts: bridge releases pipeline and opens next try. Only reported runs take `ci bridge retry`.
- Remove verification branches when base moves or no open PR matches head; cancel queued runs first to free resource-group slots.

## The verdict

- Judged lanes set `allow_failure: true`. Verdict checks regressions against default branch and Apple network producer before updating or reading the journal.
- Dispatcher clears staging and records early failures. Each producer clears raw report and stages fresh XML under its build slot. Failure leaves its marker (GitLab exposes no needed-job status).
- Branch `apple-test` writes `.ci-artifacts/junit/apple-test.selection.json`; Apple network producer writes selection on every kind. Only Draft plans excluding Apple cases can omit JUnit.
- With PR filters, harness checks configured namespace before filtered inventory. Selected Apple network jobs need a run Apple case and zero failed runs. On `main`/nightly, invalid Apple network reports block journal updates.
- Executors share `<shared cache root>/verdict/journal.json` (Linux/macOS baseline). `main`/nightly record; branch, MR, and quarantine check the last five recorded runs' union.
