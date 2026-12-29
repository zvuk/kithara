# CI bridge and verdict

## Repository bridge

`ci host mac --config` sets `host_root` (`<host_root>` below).

### Setup and binary updates

- Copy `.config/bridge/config.example.toml` to `<host_root>/services/bridge/config.toml` owned by `sync_user` (`sync_uid`), mode `0600` (with both tokens).
- GitHub scopes: `Contents: write`, `Pull requests: read`, `Actions: write`, `Checks: read`, `Commit statuses: write` (reads cover each source repo).
- Keep `github_branch` (`main`) and `gitlab_branch` (`develop`) separate; swapping them fails silently.
- Initial setup or profile changes: run `ci bridge validate`, `ci host mac install-services`, and `ci host mac activate-bridge` (restarts Colima and GitLab Runner).
- Binary-only update: keep a ledger-compatible rollback binary, check checksum, copy beside active `<host_root>/toolchains/shared-bin/kithara-ci`, and swap atomically. Run `ci bridge validate` as `sync_user`, reconcile once, and compare PR statuses.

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

- Record the reviewed commit, controller commit, workflow artifacts and active and rollback binary hashes. Keep tokens out of evidence.
- Before activating a binary reading `pr_review_line_limit`, confirm the target commit sets a positive limit.
- Placements and verdict owners extend the ledger schema. The rollback binary MUST read the complete schema and retain active and terminal receipts.
- Before activation, qualify the rollback binary against a ledger copy with active and terminal placements. Record the native restoration and cancellation results.
- Stop the bridge writer. With a compatible binary, run `ci bridge restore-native --config <config> --github-sha <head> --base-sha <base> --attempt <attempt>` for each current placement to restore.
- This command retires placement statuses, replaces the exact current attempt with native admission, and preserves prior receipts. It does not start provider work.
- Resume the compatible binary and reconcile. Confirm retired provider runs stop, late receipts cannot update the new attempt, and native admission remains available.
- Keep `kithara/pr-size` required. Do not remove ledger fields, restore a stale ledger snapshot, or install a binary that cannot read the retained records.

### Trust gating

- GitLab verification runs only for open PRs from numeric GitHub user IDs in `trusted_authors` (positive IDs or `$VAR_NAME` GitLab vars read per tick).
- Dispatch passes `inputs.expected_sha`. `CI authorization` checks `github.sha` before self-hosted jobs. Delegated cancellation uses the recorded run and its verified identity.
- JSON `404` blocks new runs without sweeping refs; API or parse errors fail closed (default-branch sync runs separately).
- Untrusted PRs skip GitLab push/dispatch and stay `pending` on `kithara/gitlab-verification` and `GitLab / pipeline`. Removing an ID requests cancellation. Confirmed placement termination releases its ref. Unknown receipts stay unresolved.
- Native verification restores ledger verdicts when trust returns. Placements with recorded cancellation require explicit `ci bridge retry`, a new placement, or `restore-native`. New attempts require fresh proof.

### Lifecycle and recovery

- When default branches match, the bridge reserves exact head/base, pushes one quarantine ref, and dispatches a GitLab pipeline (advisory; maintainer merges).
- Native admission carries a Full pass across a disjoint, clean merge. Other target changes retire success before new native admission.
- Active placements finish on the recorded base. If the target advances, settled Full success becomes pending until an explicit placement uses the current base.
- Placement target changes do not start replacement runs. Judge on the dispatch-triggered child, never the parent.
- Rejections refuse the same head/base until `ci bridge retry` reopens that key. Stopped runs (canceled, emptied queues, runner loss) release the pipeline and retry automatically.
- `ci bridge readmit --config <config> --github-sha <head> --base-sha <expected-base>` admits a settled head on the synchronized base under the reconciliation lock without starting a pipeline. Old `Testing` entries block re-admission.
- Delete verification branches when base moves or no open PR matches head; cancel queued runs first.

## The verdict

- Judged lanes set `allow_failure: true`. Verdict compares regressions against the default branch and Apple network producer before journal updates.
- Dispatcher clears staging and records early failures; each producer clears raw reports and stages fresh XML (marker files flag failure).
- `apple-test` writes `.ci-artifacts/junit/apple-test.selection.json`; Apple network producer writes selection on every kind. Only Draft plans without Apple cases omit JUnit.
- With PR filters, harness checks the configured namespace first. Selected Apple network jobs need at least one run Apple case and zero failures. Invalid `main`/nightly Apple network reports block journal updates.
- `<shared cache root>/verdict/journal.json` records `main`/nightly runs; branch, MR, and quarantine runs check the union of the last five recorded runs.
