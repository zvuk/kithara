# Linux CI host provisioning

Storage policy lives in [CI host storage policy](ci-host-storage.md). Cache service and room policy live in [Dedicated CI host](ci-host.md).

## Profiles and runner targets

- `compiler_cache_root` holds scoped compiler stores and default lane slots (default: `cache_root/kache`).
- Each scope uses one container mount for its store and slots. A separate `build_slots_root` keeps an explicit separate slot volume.
- Each scope has sibling `store/` and `builds/` directories. Host store GC mounts only `store/`.
- Host and job configs disable daemon target cleanup. Host cleanup owns build budgets and respects slot leases.
- Default slots move from `cache_root/builds/<scope>` to the scope's `builds/` child. Existing default compiler-store paths stay fixed.
- Equal compiler and cache roots use `scope/<scope>` for every slot configuration. An older explicit-slot profile can need an offline store move.
- Before rollout, drain the affected runners and stop host cleanup. Move retained slots to the new path while no slot lease is held.
- Before a compiler-store move, stop all daemons for that scope. Move the complete store directory; do not copy live SQLite files.
- Keep the previous service deployment for rollback. Drain runners and stop host cleanup and all scope daemons before rollback.
- Move retained slots back. If rollout moved a compiler store, move the complete store back before restoring the old deployment. Do not copy live SQLite files.
- After merge, deploy through `host.yml` or `install-services` with affected runners drained. Existing containers keep their mounts until replaced.
- Old slot paths remain in the cleanup budget. Without migration, the next job starts cold and restores from the cache.
- Every Linux runner requires an explicit `[runners.target]` (no default provider):
  - GitHub: `provider = "github"` and `repository`.
  - GitLab: `provider = "gitlab"`, `url`, numeric `project`, and `token_file`.
- GitHub profiles map one repo per credential file. Uncredentialed repos fail profile read.
- Write tokens with `install -m 600 -o root -g root /dev/stdin` (`sudo` breaks `tee` umask).
- Migration: move `repository` into explicit target before installing the binary. Install stages profile, pins, and binary in a content-addressed dir under `cache_root/services`. Active jobs keep their deployment.

## Private egress

- List private destinations as exact TCP sockets in `private_egress` (for example `["10.20.30.40:443", "172.18.0.2:9000"]`).
- Only the runner subnet enters its two filter chains; unlisted private ranges stay blocked.
- Apply updates chains in one `iptables-restore --noflush` transaction. Never open a full private CIDR.
- Changes need a safe admission boundary and a new reviewed snapshot.

## Corporate GitLab runners

- Declare GitLab targets only; omit `repositories` and GitHub credentials.
- `[gitlab]` names native runner binary, systemd service, config file, and digest-pinned helper image. Binary version must match `gitlab_runner_version` in pins (no substitute download).
- Issue project registrations through the control plane; keep API credentials outside jobs. Bind each mode-0600 JSON receipt:

```json
{
  "url": "https://gitlab.example",
  "project": 42,
  "id": 101,
  "token": "<issued runner authentication token>",
  "labels": ["kithara-linux"],
  "protected": false
}
```

- Tags and protection come from the server registration. Trusted cache workers need protected runners.
- Native manager owns token rotation and keeps expiry metadata. Never print receipts, cache env values, or generated config to CI logs.

## Standalone setup and runtime

Build the reviewed image outside CI after preparing the cache service. Plain Linux checks need no QEMU or GPU; missing optional devices block only that worker.

```sh
just ci host linux --config /etc/kithara-ci/linux-host.toml install-tools
just ci host linux --config /etc/kithara-ci/linux-host.toml image toolchain
just ci host linux --config /etc/kithara-ci/linux-host.toml bootstrap
just ci host linux --config /etc/kithara-ci/linux-host.toml gitlab-config --out /root/gitlab-candidate.toml
just ci host linux --config /etc/kithara-ci/linux-host.toml install-services
```

- Stage candidate separately from active config (path aliases fail). Applying checks manager binding, keeps global settings, saves rollback copy, and reloads without restart. Concurrent edits abort before replacement.
- Both backends share CPU, memory, nice, Cargo, cache, slot, lease, and room limits. Nice syntax: `[runners.docker.ulimit] nice = "40:40"`.
- Jobs run as UID/GID 1000 without Docker socket (`USER runner` required in job image). Optional `ca_file` names an approved bundle without mutating trust stores.
- Require pinned-image job witnesses (checkout, resource, cache hit, report, concurrent output) before production use.

## Trusted action archives

- GitHub containers mount `/etc/kithara-ci/action-archives` read-only at `/cache/action-archives` and set `ACTIONS_RUNNER_ACTION_ARCHIVE_CACHE`.
- Runner reads `<owner>_<repository>/<resolved-sha>.tar.gz` (never writes). Missing archives fall back to download.
- Seed must be root-owned, mode non-writable by job user, readable/traversable, with no symlinks or special entries above or inside.
- Provision and register check seed before mutations. Refuse missing seeds, untrusted trees, or overlapping mounts.
- Operator checks TLS, single gzip root, and SHA-256 before/after transfer; publish atomically outside provisioning.
- `install-services` restarts GitHub runners whose image digest differs from the pinned tag without checking active jobs. Activate only when pinned or stopped.
- Confirm read-only mount, env var, and cache hit on a rotated canary before fleet use.
