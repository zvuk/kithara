# CI bridge and verdict

## Repository bridge

`ci host mac --config` sets `host_root` (`<host_root>` below).

### Setup and binary updates

- Copy `.config/bridge/config.example.toml` to `<host_root>/services/bridge/config.toml` owned by `sync_user` (`sync_uid`), mode `0600` (with both tokens).
- GitHub scopes: `Contents: write`, `Pull requests: read`, `Actions: write`, `Checks: read`, `Commit statuses: write` (reads cover each source repo).
- Keep `github_branch` (`main`) and `gitlab_branch` (`develop`) separate; swapping them fails silently.
- Initial setup or profile changes: run `ci bridge validate`, `ci host mac install-services`, and `ci host mac activate-bridge` (restarts Colima and GitLab Runner).
- Check the new binary checksum. Stage it beside `<host_root>/toolchains/shared-bin/kithara-ci` and swap atomically. As `sync_user`, run `ci bridge validate`, reconcile once and compare PR statuses.

### Sync, status projection, and PR size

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

- Record reviewed and controller commits, workflow artifacts and active and rollback binary hashes. Omit tokens.
- Before activating a binary reading `pr_review_line_limit`, confirm the target commit sets a positive limit.
- Keep a rollback binary that reads the full ledger and retains active and terminal receipts. Before activation, test both states on a ledger copy. Record cancellation and native recovery results.
- Stop the writer. For each placement to restore, run `ci bridge restore-native --config <config> --github-sha <head> --base-sha <base> --attempt <attempt>`.
- This retires the current placement statuses and restores native admission. It keeps receipts and starts no jobs.
- Resume and reconcile. Check that retired runs stop, late receipts cannot change new runs and native admission works.
- Keep `kithara/pr-size` required. Never drop ledger fields or restore stale snapshots.

### Trust gating

- GitLab verification runs only for open PRs from numeric GitHub user IDs in `trusted_authors` (positive IDs or `$VAR_NAME` GitLab vars read per tick).
- `CI authorization` checks `github.sha` against `inputs.expected_sha` before self-hosted jobs. The bridge checks the recorded run identity before cancellation.
- JSON `404` blocks new runs without sweeping refs; API or parse errors fail closed (default-branch sync runs separately).
- Untrusted PRs skip GitLab push/dispatch. `kithara/gitlab-verification` and `GitLab / pipeline` stay pending. ID removal requests cancellation. Release refs only after confirmed stops.
- Native verdicts return with trust. After a cancellation request, use `ci bridge retry`, a new placement or `restore-native`. New runs need fresh proof.

### Lifecycle and recovery

- When default branches match, the bridge reserves exact head/base, pushes one quarantine ref, and dispatches a GitLab pipeline (advisory; maintainer merges).
- Native Full passes carry only across clean, disjoint merges.
- Placements finish on the recorded base. A target change leaves Full passes pending until explicit placement on the new base. It starts no runs.
- Judge the dispatch-triggered child, never the parent.
- Rejections refuse the same head/base until `ci bridge retry` reopens that key. Stopped runs (canceled, emptied queues, runner loss) release the pipeline and retry automatically.
- `ci bridge readmit --config <config> --github-sha <head> --base-sha <expected-base>` admits a settled head on the synchronized base under the reconciliation lock without starting a pipeline. Old `Testing` entries block re-admission.
- Delete verification branches when base moves or no open PR matches head; cancel queued runs first.

## The verdict

- Judged lanes set `allow_failure: true`. Verdict compares regressions against the default branch and Apple network producer before journal updates.
- Dispatcher clears staging and records early failures; each producer clears raw reports and stages fresh XML (marker files flag failure).
- `apple-test` writes `.ci-artifacts/junit/apple-test.selection.json`; Apple network producer writes selection on every kind. Only Draft plans without Apple cases omit JUnit.
- With PR filters, harness checks the configured namespace first. Selected Apple network jobs need at least one run Apple case and zero failures. Invalid `main`/nightly Apple network reports block journal updates.
- `<shared cache root>/verdict/journal.json` records `main`/nightly runs; branch, MR, and quarantine runs check the union of the last five recorded runs.
