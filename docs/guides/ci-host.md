# Dedicated CI host

The CI-owned Mac mini uses `xtask ci`; GitLab YAML and `just` select typed commands.

Repository-reviewed versions live in `.config/ci-pins.toml`; untracked machine
profiles hold host settings. Host-shell executors set `KITHARA_CI_HOST_CONFIG` to
`/etc/kithara-ci/mac-host.toml` (`C:/KitharaCI/mac-host.toml` on Windows).

## Host installation

Write the machine profile first, outside the repository; its fields are in
`xtask/tests/fixtures/ci-mac-host.toml` (`ci-linux-host.toml` for GitHub Linux,
`ci-linux-gitlab-host.toml` for GitLab Linux).

`xtask ci host mac` owns the procedure. From a reviewed GitLab commit, with
`KITHARA_CI_HOST_CONFIG` exported and `sudo -E` where root is needed, run
`bootstrap`, `install-host-tools`, `finish`; `finish` installs binary, profile
and pins under `/Volumes/KitharaCI/services` and publishes the profile where the
lanes read it. Run the rest in the logged-in `kithara-ci` GUI session, against
those installed copies.

On the Linux host, the image is built from the pins alone: `RUST_VERSION` and
`RUST_BASE_DIGEST` select the base, every tool version arrives as a build
argument. The runners name the floating tag — the toolchain image and
its runner siblings — never the pin, so a pin bump cannot strand a lane on an image
nobody built: the pin says what to build, the floating tag says what to run,
and whatever builds an image moves the tag onto it.

Xcode follows the host installation rather than an exact repository version gate.
Every Apple lane reports its version and requires completed first-launch setup.
Target snapshot keys include the actual Xcode and macOS SDK builds; dependency
source snapshots remain independent of the Apple toolchain. After an Xcode
installation or update, finish its licence and first-launch components through
host setup before admitting Apple jobs.

Declared lanes select the checkout's nextest pin in child `PATH` from a
versioned cache scoped to trust and host platform. A cache miss installs it as
the CI user into that cache while host setup retains ownership of global tools
and privileged fleet provisioning.

## Provisioning

`ci host provision` rolls out the commit it runs on. macOS reinstalls services,
rewrites native runner config and reloads agents; Linux builds profile images,
prepares cache mounts for the job user and installs units. Every step is
idempotent, so no-op runs take seconds.

Pipelines never run it on a push: GitLab runs `host:provision` only on a default
branch pipeline with `KITHARA_PROVISION=1`, and GitHub runs the manual `Host`
workflow. Unreviewed branch or quarantine refs never provision a shared host.

Three prerequisites are granted once by hand:

- A non-ephemeral Linux host runner (`KITHARA_HOST_RUNNER_LABEL`) with Docker
  and `systemctl` access; container runners have neither.
- Passwordless `sudo -n` for steps that own root files. On macOS, provisioning
  first updates `toolchains/shared-bin/kithara-ci` from the checkout build and
  invokes that fixed path (never the per-generation xtask cache path).
- A Rust toolchain on the provisioning host to build this executable.

Grant the Mac runner user that exact command (no wildcard) in
`/etc/sudoers.d/kithara-ci` and validate with `sudo visudo -cf /etc/sudoers.d/kithara-ci`:

```sudoers
kithara-ci ALL=(root) NOPASSWD: /Volumes/KitharaCI/toolchains/shared-bin/kithara-ci ci host mac --config /etc/kithara-ci/mac-host.toml --pins .config/ci-pins.toml install-services
```

## GitLab runners

Linux Docker worker setup is in [Linux CI host provisioning](ci-linux-host.md).

### Mac shell workers

For `job_concurrency = N` (minimum two), `config.toml` admits `N - 1` general
jobs and `device.toml` reserves one for `apple:ios-test`. Its sole tag is
`kithara-apple-device`; untagged jobs are refused. Non-simulator Apple and
framework jobs use the general pool, shared with Android and release.

General Mac tokens are numbered `macos-1` through `macos-(N-1)`, stored as
`~/.config/kithara-ci/runner-<name>.token`, mode `0600`. Keep the release
registration protected. Cargo and nextest share the per-job budget
`(cores - 1) / N`, rounded down.

Before first enabling the device process, gracefully drain and unload the old
general runner. Let active jobs finish before activating the new processes.

Control jobs build nothing: `control.toml`, one job, tag `kithara-macos-control`.
Provisioning issues control, device and measurement tokens with `GITLAB_TOKEN`
(`create_runner` scope). Metadata-read access and `CI_PROJECT_ID` verify exact
tags, untagged policy and project ownership; drift fails without retagging or
reissuing. `measured.toml` takes one job with tag `kithara-macos-measured`, issued
paused; provisioning rejects unpaused measurement runners. Health monitors all
four processes.

Control and periodic agents run `shared-bin/kithara-ci`; `host:replace-binary`
updates it after relevant main merges. Native Apple and dependency-audit jobs
share filesystem/cache roots. Linux and browser placement is separate; the Mac
has no Linux runner, Docker builder or Colima agent.

Set `build_root` when checkouts need a separate storage location from
`host_root`; every runner uses it for `builds_dir`.

Runners and the bridge validate `gitlab_url` against the platform trust store;
no private CA is installed. A host that cannot build that chain is a network
fault to fix upstream.

## Apple USDT observer

`apple:usdt` is required on every branch and review pipeline. It runs an
external observer with `sudo -n /usr/sbin/dtrace`, attaches it to a same-user
child, and parses the raw `kithara:::probe_0` through `probe_5` records. This
is the acceptance boundary for the provider ABI; an in-process collector does
not prove that DTrace can discover or read the probes.

The same job runs the feature-gated product contracts, including HLS seek
stress, under the external-observer feature closure.

The `kithara-ci` runner account needs a narrowly scoped passwordless sudoers
entry for `/usr/sbin/dtrace`, and macOS must permit DTrace attachment to a
same-user process. Install or upgrade the runner only after this succeeds in
the logged-in `kithara-ci` session:

```sh
sudo -n /usr/sbin/dtrace -q -n 'syscall:::entry { exit(0); }' -c '/bin/true'
```

If SIP, Developer Mode, or the runner's entitlement blocks that command, fix
the host policy. Do not mark the lane optional or replace it with tracing
capture.

The runner's launch agent uses launchd's `Interactive` process type and host
shell jobs inherit that scheduling policy, so marking the parent `Background`
throttles Cargo and the single-threaded source linters.

## Pipeline scheduling

Dispatch waits for its child's verdict without holding a host resource group.
Independent pipelines can therefore fill the runner's available slots. A
measured job holds `kithara-suite-<job>`. `apple:ios-test` holds
`kithara-mac-measured`; `apple:ios-test-build` does not. `apple:test`,
`apple:test-flash-off`, and `apple:safari` still compile in it. The runner
limits parallelism, each
job owns its checkout and compiler-cache slot, and the verdict journal locks its
read-modify-write transaction.

Native lint, tests and verdict jobs use the shared `kithara-macos` tag so a general
native registration can take them. Each registration retains its own checkout,
build root and compiler-cache socket. Framework packaging also uses the common
native pool; bindings, staging and Xcode DerivedData stay in each job's
checkout. Simulator/server work retains the dedicated `kithara-apple-device`
registration through shutdown and device deletion.

Host-shell registrations run the installed host preflight before fetching sources.
It reclaims and reports pressure; the job's own gate, which waits and reclaims,
decides whether it has room. Provisioning installs the executable, host profile
and pins together; the admission hook uses that installed set.

Network compilation phases and Stress units use the Linux executor's room gate
as well. Stress passes its validated subject build after taking its lease;
admission therefore measures the volume it actually builds on. Reclaim searches
the executor's configured cache roots through the source-aware build walk and
does not traverse build aliases as independent roots.

Superseded branch and merge-request child pipelines cancel interruptible checks,
including iOS and end-to-end review suites. Main, scheduled, release, and explicit
platform runs retain their cancellation policy. Quarantine refs are unique per
head/base pair; the bridge retires obsolete attempts rather than relying on
same-ref push cancellation.

## Windows

`xtask ci host mac` provisions the UTM guest under `<host_root>/vm/windows`
from the profile, which owns its disk sizes; media and license are deliberately
not automated. Install the official GitLab Runner in the Windows 11 ARM guest
by hand: one shell executor, tag `kithara-windows`, `concurrent = 1`, builds
and cache under `C:\KitharaCI`. Its job runs `xtask ci run windows`; no
PowerShell script. Windows runs last in the nightly chain.

## Repository bridge

See [CI bridge and verdict](ci-bridge.md#repository-bridge) for repository
synchronization, PR status publication and bridge deployment.

## The verdict

See [CI bridge and verdict](ci-bridge.md#the-verdict) for lane reports and the
shared regression journal.

## Object cache service

Each independent host store needs a default-branch dependency-source publisher:
`linux-lint` on GitHub and `apple-lint` on the Mac's GitLab pipeline. Publication
uses the bucket named by the job's actual credentials; a claimed trust label
does not select another bucket. Branch and quarantine runs only restore the
layer. A main publisher fails if its upload fails. A main run on another host
does not fill this host's store.

Source snapshot archive and restore hold Cargo's package-cache download lock.
That excludes concurrent source mutations and garbage collection while existing
compiler readers continue. The publisher fetches before taking the lock and
releases it before uploading the completed archive.

Private Cargo homes retain registry/configuration sharing while isolating Git and
usage metadata. Source publication supervises cancellation and records shared-home
presence only after restoration. Cleanup protects installed Cargo.lock pins and
live readers under both source locks, invalidating presence when pruning old Git.

Before its compiler daemon stops, a lane retains sanitized observations in
a job-keyed file under `.ci-artifacts/cache/`. The report separates kache and sccache, records
the checkout revision and available step/cache costs, and carries bounded
key-history digests for that job. Missing earlier history, provider queue
timestamps or a binary linker observation remain unknown. The report contains
neither raw configuration/environment data nor compiler arguments. GitHub and
GitLab retain it as a job artifact even when the lane fails. Provider upload
paths select only the current job key, so inherited upstream reports are never
re-uploaded as a consumer result if bootstrap fails.

Linux CI containers leave compile admission to their CPU and memory limits.
The root `justfile` disables kache's store-wide scheduler for configured Linux
CI runners before bootstrapping xtask. Kache sizes that shared pool from the
calling container's CPU count, so independent containers would otherwise
compete for one container's slots. Other invocations retain their scheduler
setting, enabled by default.

Each office has RustFS; their firewalls prevent a shared
endpoint. No public S3 route is needed. Mac runs native RustFS under launchd
on `127.0.0.1:9000`. Linux
retains the Compose service published on `127.0.0.1:19000`.

As the Mac CI user, run `ci host mac install-cache` with the profile and pins. It verifies the pinned archive, installs under `toolchains/rustfs/`
and stages `com.zvuk.kithara-ci.cache.plist` without starting it. Scopes and
quotas come from `services/ci-cache/macos.env`. The agent runs
`ci cache serve --root <host-root>/services/ci-cache` with a private
`admin-home` for rc; launchd restarts the supervisor when a child fails.

Drain writers and retain an offline copy before replacing the old container.
Never open the same writable data directory from both servers. Stop the old
container, disable its restart, load the native agent, verify scoped writes
and independent compiler reuse, update runner environments, then resume jobs.
Rollback stops native RustFS before restoring the offline data, configuration
and old container before the guest is retired. After native audit and cache
acceptance, remove the obsolete Colima agent and profile with no jobs running.
Its old RustFS bind mount names the native data directory: delete the VM through
Colima, never the host-mounted service data.

Both supervisors preserve administrator and client identities, initialize
scope buckets and lifecycle rules through `ci::cache::provision`, and run the
audit receiver and evictor beside RustFS. State lives in host directories;
Linux state must survive container resets; do not use Docker named volumes.

Linux uses `docker/ci-cache.compose.yml` and a host-owned environment file.
Docker init propagates stop signals.
Refresh `/etc/kithara-ci/cache-compose/source`, retain the previous tree as
`source.before-<stamp>`, and rebuild to deploy changed bucket policy.

Verify the running stack's actual source before deploying policy:

```
docker inspect kithara-ci-cache \
  --format '{{index .Config.Labels "com.docker.compose.project.working_dir"}}'
```

Recreate the stack from the deployment copy and its complete `linux.env`; changing
an unused copy changes nothing at runtime. Merging policy also does not deploy it.
A source-layer listing denied at an empty bucket key is a `ListBucket` policy
failure; it does not prove that the snapshot is absent.

Quotas are per scope, written in the host's environment file as a whole number
of KiB, MiB, GiB or TiB. The evictor reads them when the stack starts and keeps
each bucket under its own, so a quota changes in the file and takes effect at
the next start. The store itself carries none: every start clears any quota a
bucket has. With a quota, RustFS 1.0.1 passes every write to the bucket through
one lock and refuses a write that has waited five seconds for it with 503.
Under the fleet's load that was about ten thousand refused writes a day on the
Linux store, measured on 2026-10-06; each cost the writer a retry. A quota set
by hand with `rc bucket quota set` brings that back until the next start.

The host environment must describe the live scopes and their quotas before
provisioning. `CACHE_BUCKET_QUOTA_<SCOPE>` overrides `CACHE_BUCKET_QUOTA` for a
scope named in `CACHE_SCOPES`; omitted scopes cannot be preserved by setup.

Compose must receive the complete environment through `CACHE_ENV_FILE` and the
service's `env_file`. `--env-file` alone only interpolates the Compose file.
Refresh the host's source before restarting the stack.

Policy checks and routine counters read the pinned kache daemon's IPC
statistics on Unix. They do not run `kache stats --json`, whose disk accounting
walks blobs and synchronizes Linux extents. Full event reports remain available.
Maintenance owns a foreground daemon in a short private runtime, disables
its opportunistic auto-GC, and reads one `kache gc --json` result. A busy or
skipped collector is not recorded as successful collection. No second
`stats --json` extent walk is needed. Stop failures and timeouts terminate and
reap only the owned foreground process group; another collector's lock remains
untouched. Collection failures keep that scope's accounting unknown and do not
prevent maintenance of other scopes.

The compiler cache has no age rule: a hit does not renew an object's date, so
an age rule expires first the entries every build reads. The evictor keeps
each scope's compiler cache under its quota by last use instead. The store
posts its audit log to it, one record per request, on the container's
loopback: the evictor takes the log on trust, and every job shares the network
the store is published on. RustFS refuses to send to loopback unless the
origin is allowed, so the stack allows exactly that one. A successful read or
write of an entry is a use. Every half hour it lists each scope, and once the
bucket holds four fifths of its quota it removes the entries used longest ago
until it is under thirteen twentieths. Each finished pass writes the last
reads to the `ci-cache-recency` bucket, one object per scope, so a restart of
the evictor loses only the reads since; a record that does not read back is
set aside. Either only makes entries look older than they are.

Between evictions, writes can exceed the quota; a failed pass leaves its work
for the next one. Physical free space remains the final bound. Store and
evictor stop together. Undelivered audit events wait in bounded memory and are
lost on restart, making affected entries look older. `docker logs kithara-ci-cache` includes each eviction pass.

## Storage policy

The host profile's `sccache_size` also sets kache's local store target, including
the runner host layer and each job's scoped store. The S3-backed fallback does
not reserve its local limit in advance. Keep this one policy consistent before
introducing a second budget. Protected/import-pinned entries can leave actual
usage above the target; lowering a target does not make those bytes reclaimable.
Size it against the protected working set, persistent Cargo slots, RustFS and
guest disks, retaining the existing physical free-space floor. Unknown protected
byte counts must stay unknown rather than being inferred from entry counts.

Keep two admitted jobs until matched trials qualify a larger setting. For ten
cores the existing worker budget gives four Cargo workers per job at two slots
and three at three slots, including bootstrap. Compare the same revision cohort
and cache-state class in at least three paired runs, retaining failures, swap,
storage pressure and measured-suite timing. More slots are accepted only when
cohort completion improves without violating those contracts; inconclusive
results keep the previous profile.

Profile thresholds are bytes used against the quota; cleanup takes each as the
free space to keep. On an APFS container shared with other volumes those differ:
read used-against-quota as free space and a volume reports `Normal` while jobs
are already refused.

The profile owns this policy: `removable_roots` names the trees cleanup takes
whole, `active_lease_hours` how long a cache lease keeps one alive,
`log_limit_bytes` when a log rotates. Individual Cargo, Gradle and sccache files
are never deleted in place; sccache keeps its own LRU limit. No `diskutil apfs`
verb accepts `-quota` after creation, so the quota cannot be raised and cleanup
is the whole answer.

`build_cache_size` caps the build directories one kernel sees: a Mac job
enforces it at admission, Linux cleanup every 10 minutes. A lane starts once
its volume has the room its host profile names, waiting up to
`job_room_wait_seconds`. Mac cleanup owns native builds. Bootstrap xtask and
idle retained CI targets collect superseded Cargo units under build/Cargo
locks or an exclusive lease, retaining the newest units, reachable dependencies
and a one-day window. `cache-exec` leases its target through child execution
and cache shutdown.
RustFS holds reusable compiler entries; Cargo still materializes the binaries,
linker inputs and build-script output a job executes in its local target.
Warm builds are the last
rung: when stale trees and compiler-cache collection still leave
the volume at `Aggressive` or worse, the pass reclaims what it is short of the
soft floor, evicting past the cap. What its sweeps cannot show:

- A cache namespace that stops being written to goes invisible rather than
  stale, leaving a retired tool's store behind; `cache_namespaces` lists the
  live ones and cleanup takes the rest whole. A namespace with an owner belongs
  there even when it is quiet: `cargo` holds downloaded packages and `kache` holds
  kache's host files and the store of compiles no job placed.
  An installed profile carries the list verbatim, so adding a name reaches a
  running host only by editing its `/etc/kithara-ci/mac-host.toml` as well.
- Build-cache bytes for a lane's leased build directory still count against
  the ceiling.
- A macOS job VM clone outlives the runner that cloned it, and age alone cannot
  prune its bundle without taking the base bundle, which only
  `tart create --from-ipsw` and a person can rebuild. It goes once tart reports
  it stopped *and* untouched for a day: a boot outlasts the cleanup interval and
  an idle booted guest writes nothing for hours, so neither alone separates idle
  from dead. `tart clone` copies on write, so a walk overstates what deleting one
  returns.
- `CiEnvironment` points every lane's `TMPDIR` under `/tmp/kithara-ci`: outside
  the checkout and both CI roots, short enough for the Unix sockets the suite
  binds, on storage the macOS guest can bind. Killed jobs leak there steadily
  and are pruned on age alone, an `lsof` walk per candidate costing hours over
  that backlog.

Automatic cleanup preserves service data and configuration. If safe cache
reclamation cannot restore the free-space floor, cleanup reports failure and
the job's gate refuses new jobs. Runtime deletion is an explicit maintenance
operation, never a disk-pressure cleanup step.

Each pass also runs kache's requested collector against native-platform stores,
using the host's size limit and an isolated local-only maintenance runtime.
Automatic kache collection protects remote imports for six hours even above
that limit; host maintenance must enforce the budget without that import pin.
The collector retains its locks and protection for restores in flight. RustFS
bucket eviction bounds remote objects separately and cannot reclaim local copies.
Remote prediction hints expire after one day through bucket lifecycle; they are
re-derived when absent. Compiler manifests and packs remain under the evictor's
last-use policy, so reading an old result does not make it expire by write age.

Health and cleanup run through launchd, and directly as `ci host mac health` /
`ci host mac cleanup`. A `KeepAlive` agent that dies on startup stays loaded
and is restarted forever, so health checks each `always_on_agents` process, not
the loaded service: a missing one looks like nothing from outside, its jobs
sitting `pending` while the pipeline reads as hung.

`ci host linux health` rejects stopped or failed services, accepting successful
ephemeral transitions, and a host that cannot reach the crate index or GitHub;
a timer runs it every two minutes. GitHub registration needs a separate check.

Neither scheduler starts a second pass while one is alive, so a wedged pass
silences cleanup: one hung for over a day inside `opendir` on a volume that had
stopped answering, and nothing said so. Each host ends a pass at its profile's
`cleanup_deadline_seconds`, 30 minutes by default: a watchdog thread on the
Mac, `TimeoutStartSec` on the Linux oneshot. It cannot be a check between
steps, because such a pass never reaches the next step.

## GitLab project settings

Protect `develop`, release tags, the `release` environment, and the runner,
release and bridge credentials. Keep release publication manual and restricted
to maintainers. Give the nightly and weekly schedules the kind variable
`.gitlab-ci.yml` reads.

### Renaming the default branch

Pipeline rules read `$CI_DEFAULT_BRANCH`, so the repository needs no edit; what
follows the name is outside it, and the order matters:

1. Create the branch, then move the default-branch setting — until it moves, a
  push to the new branch dispatches as the `branch` kind, not the `main`
  kind.
1. Protect it before deleting the old one: protected variables reach protected
  branches only, so release jobs fail on a missing secret instead.
1. Repoint the schedules; a schedule keeps the branch it was created with.
1. Retarget open merge requests, which GitLab closes with their target branch.
1. Set `gitlab_branch` on the host, then `ci host mac activate-bridge`.
1. Delete the old branch last.

Completed project-scoped pipeline checkouts with no published iOS retention
marker can retire immediately after terminal API evidence, a second unchanged
snapshot, an exclusive lease fence and idle-tree checks. A young idle heartbeat
is not an active lease. Published iOS handoffs keep their existing retention;
running jobs, live lease holders and uncertain API/liveness evidence remain
protected. The API server clock continues to validate timestamps and retention.

When several volumes reach the same pressure tier, health and cleanup select
the one with the least available space. APFS shared-container free space is
not summed across volumes, and cache reclamation uses that volume's shortfall
against the configured free-space floor rather than its logical quota usage.
