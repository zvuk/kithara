# Linux CI host provisioning

Common storage, cache service, and room-admission policy live in [Dedicated CI host](ci-host.md).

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
- GitHub profiles list each served repo with its own credential file. One registration reaches one repo (peers, no default). Uncredentialed repos fail profile read instead of reporting to the wrong repo.
- Write each token with `install -m 600 -o root -g root /dev/stdin`. `sudo` overrides inherited umask, so `tee` leaves it world-readable.
- Migration: move each runner's `repository` into its explicit GitHub target before installing the matching binary. Do not overwrite a live profile or binary. Install stages validated profile, pins, and binary under a content-addressed dir in `cache_root/services`. Future systemd starts use that immutable deployment; active jobs keep their binary, config, and output ownership.

## Private egress

- Declare private control/cache destinations as exact TCP socket addresses in `private_egress`, for example `["10.20.30.40:443", "172.18.0.2:9000"]`. These are protected deployment bindings, not coverage switches.
- Only the runner subnet enters its two owned filter chains; unlisted private networks and other host services stay blocked.
- Apply replaces those chains and scoped jumps in one `iptables-restore --noflush` transaction without flushing unrelated rules. Established connections and declared endpoints return to the enclosing host policy; foreign denies still apply.
- Changes require the safe admission boundary and a new reviewed deployment snapshot. Check actual resolved addresses before applying; never open an entire private CIDR.

## Corporate GitLab runners

- Corporate profiles declare GitLab targets only, omit `repositories`, and hold no GitHub credentials.
- `[gitlab]` names the installed native runner binary, owned systemd service, active config file, and helper image by immutable repo digest. The installed runner must match `gitlab_runner_version` in reviewed pins. Missing or mismatched binaries block setup (no substitute download).
- Issue project-scoped registrations through the GitLab project control plane; keep API credentials on the operator controller, outside jobs. Each target's mode-0600 JSON enrollment receipt binds its issued identity:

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

- Record tags and protection from the actual project registration; TOML generation does not change server-side properties. Trusted cache workers require a protected registration.
- Native manager owns token rotation; reconfiguration keeps current token and expiry metadata. Receipts must still match server, project, and runner. Never print receipts, cache env values, or generated native config to CI logs.

## Standalone setup and runtime

- Prepare the scoped cache service and image-build environment first, then build the reviewed image outside CI. Ordinary CI keeps its required-cache gate.
- Plain Linux checks need no nested virtualization or QEMU/GPU host packages. Missing optional devices block that worker. GPU runtime setup is explicit; this provisioner never restarts Docker for it.

```sh
just ci host linux --config /etc/kithara-ci/linux-host.toml install-tools
just ci host linux --config /etc/kithara-ci/linux-host.toml image toolchain
just ci host linux --config /etc/kithara-ci/linux-host.toml bootstrap
just ci host linux --config /etc/kithara-ci/linux-host.toml gitlab-config --out /root/gitlab-candidate.toml
just ci host linux --config /etc/kithara-ci/linux-host.toml install-services
```

- Stage the candidate separately from the active file (physical path aliases fail). Cache config and loaded resource slice precede native admission; native parsing runs without printing tokens.
- Applying checks declared manager binding, rejects installed workers outside the profile, keeps native global settings, and saves a protected rollback copy. Existing managers reload without restart; occupied GitHub ephemeral units keep current processes. If the active file changes during preparation, application stops before replacement.
- Both backends share container CPU/memory/nice limits, scoped Cargo/compiler storage, target slots, leases, and room admission. Native nice syntax is `[runners.docker.ulimit] nice = "40:40"`, never `nice=40`.
- Jobs run as UID/GID 1000 without a Docker control socket; the operator manager uses the local Docker API. The job image must declare `USER runner` for native checkout/tmp ownership. Optional `ca_file` names an existing approved bundle; provisioning changes neither trust stores nor certificate checks.
- Stage/install success is preparation only. Require pinned-image jobs with checkout, resource, cache-reuse, report/artifact, and concurrent-output witnesses before production placement.

## Trusted action archives

- A GitHub runner container mounts `/etc/kithara-ci/action-archives` read-only at `/cache/action-archives` and receives `ACTIONS_RUNNER_ACTION_ARCHIVE_CACHE` before entrypoint start.
- The runner looks up `<owner>_<repository>/<resolved-sha>.tar.gz`, copies hits, and extracts them (never writes or populates). Absent archives keep normal download and failure reporting. The filename commit is a lookup key, not a content digest.
- Seed a root-owned tree writable only by root, readable and traversable by the non-root job user. Forbid symlinks and special entries inside or above it.
- Provision and register commands check the seed before mutating dirs, ownership, runners, units, or systemd. They refuse missing seeds, untrusted trees, or mounts overlapping the tree. Non-GitHub machines need no seed; bootstrap and cleanup never touch it.
- Operator owns provenance: download over checked TLS and confirm one gzip root. Check SHA-256 before and after transfer. Publish through trusted staging and atomic move to a fresh root-owned non-writable path, never during provisioning. Ownership and permissions prove access policy only, not downloaded bytes.
- Install from a reviewed revision. Writing units and reloading systemd does not change a running container; the next natural job exit starts the updated command.
- `install-services` restarts a GitHub runner whose running container image digest differs from its pinned tag without checking for active jobs. Activate only when every target runner uses the pinned image or is stopped.
- A rotated canary must report the read-only mount, env var, and native cache hit before claiming fleet use. The host-native image runner is outside this mechanism.
