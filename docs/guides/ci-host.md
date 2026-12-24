# Dedicated CI host

Mac mini uses `xtask ci`; GitLab YAML and `just` pick typed commands. `.config/ci-pins.toml` owns versions; untracked profiles own host settings. Executors set `KITHARA_CI_HOST_CONFIG` to `/etc/kithara-ci/mac-host.toml` (`C:/KitharaCI/mac-host.toml` on Windows).

## Host installation

Profiles live outside repo (`xtask/tests/fixtures/ci-mac-host.toml`, `ci-linux-host.toml`, `ci-linux-gitlab-host.toml`).

- `xtask ci host mac`: export `KITHARA_CI_HOST_CONFIG`; run `bootstrap`, `install-host-tools`, `finish` (`sudo -E` as needed) from a reviewed commit. `finish` installs binary, profile, pins in `/Volumes/KitharaCI/services` and publishes lane profile. Continue in `kithara-ci` GUI session.
- Linux images pin `RUST_VERSION`, `RUST_BASE_DIGEST`, tool args; builds advance floating tags.
- Apple lanes print Xcode version; need license and first-launch setup (also after updates). Target snapshots include Xcode/macOS SDK builds; source snapshots do not.
- Lanes add checkout nextest pin to `PATH` from trust/platform cache (misses installed as CI user).

## Provisioning

`ci host provision` idempotently deploys its commit (macOS: services, config, agents; Linux: images, cache mounts, units). Never on push: GitLab `host:provision` needs default branch + `KITHARA_PROVISION=1`; GitHub uses manual `Host`. Unreviewed/quarantine refs never provision shared hosts.

One-time prerequisites: non-ephemeral Linux runner (`KITHARA_HOST_RUNNER_LABEL`, Docker, `systemctl`); passwordless `sudo -n` (macOS runs `toolchains/shared-bin/kithara-ci`, never per-generation xtask cache); Rust toolchain.

Exact rule (no wildcard) in `/etc/sudoers.d/kithara-ci` (`sudo visudo -cf /etc/sudoers.d/kithara-ci`):

```sudoers
kithara-ci ALL=(root) NOPASSWD: /Volumes/KitharaCI/toolchains/shared-bin/kithara-ci ci host mac --config /etc/kithara-ci/mac-host.toml --pins .config/ci-pins.toml install-services
```

## GitLab runners

Linux workers: [Linux CI host provisioning](ci-linux-host.md).

### Mac shell workers

| Config | Jobs | Tag | Notes |
| --- | --- | --- | --- |
| `config.toml` | `N - 1` | `kithara-macos` | Android, release, non-sim Apple, frameworks |
| `device.toml` | 1 | `kithara-apple-device` | `apple:ios-test` only; no untagged |
| `control.toml` | 1 | `kithara-macos-control` | Builds nothing |
| `measured.toml` | 1 | `kithara-macos-measured` | Issued paused; unpaused fails |

- `job_concurrency = N` (min 2). Tokens: `macos-1`..`macos-(N-1)` in `~/.config/kithara-ci/runner-<name>.token` (`0600`). Keep release protected. Budget: `(cores - 1) / N` floored. Drain/unload old general runner before enabling `device.toml`.
- Control/device/measured tokens use `GITLAB_TOKEN` (`create_runner`). Metadata-read + `CI_PROJECT_ID` check tags, untagged policy, ownership (drift fails). Health checks 4 processes.
- Agents run `shared-bin/kithara-ci` (`host:replace-binary` updates on main merges). Native/dep audits share roots; Mac runs no Linux/Docker/Colima runner.
- `build_root` moves checkouts off `host_root` (`builds_dir`). Check `gitlab_url` against platform trust store (no private CA).

## Apple USDT observer

`apple:usdt` (branch/review required) attaches `sudo -n /usr/sbin/dtrace` to same-user child, parses raw `kithara:::probe_0`..`probe_5` (external ABI proof), runs contracts including HLS seek stress. Grant narrow passwordless sudo for `/usr/sbin/dtrace` and same-user attach; check in logged-in session:

```sh
sudo -n /usr/sbin/dtrace -q -n 'syscall:::entry { exit(0); }' -c '/bin/true'
```

If SIP/Developer Mode/entitlements block it, fix policy; never skip or use tracing. Launch agent needs launchd `Interactive` (`Background` throttles Cargo/linters).

## Pipeline scheduling

- Dispatch waits for child verdict (no host resource group).
- Measured jobs hold `kithara-suite-<job>`. `apple:ios-test` holds `kithara-mac-measured`. `apple:ios-test-build` does not.
- Step 1 keeps `apple:test`, `apple:test-flash-off`, and `apple:safari` as combined jobs. Each holds `kithara-mac-measured` for the whole job, including compile.
- The host admits producer checkouts for `apple-ios-test`, `apple-test`, `apple-test-flash-off`, and `apple-safari`. Install that host binary before planned Step 2 enables split jobs.
- Planned Step 2 adds `apple:test-build`, `apple:test-flash-off-build`, and `apple:safari-build`. Those producers then compile off the measured lock. The consumer jobs hold the lock for the run.
- Each job owns checkout/cache slot. Journal locks read-modify-write.
- `kithara-macos`: native lint, tests, verdict, frameworks (bindings, staging, DerivedData stay per checkout). Simulator/server holds `kithara-apple-device` through shutdown/deletion.
- Host-shell registrations run preflight before fetch; job gate waits, reclaims, decides room. Provisioning installs binary, profile, pins together.
- Network compiles and Stress units use Linux room gate (Stress passes subject build after lease). Reclaim uses source-aware walk; ignores build aliases.
- Superseded branch/MR children cancel interruptible checks (iOS/e2e included). Main/scheduled/release/platform runs keep policy. Unique quarantine refs retire old tries.

## Windows

`xtask ci host mac` provisions UTM guest `<host_root>/vm/windows` (disk sizes in profile; media/license manual). Manual Windows 11 ARM GitLab Runner: tag `kithara-windows`, `concurrent = 1`, root `C:\KitharaCI`. Runs `xtask ci run windows` (no PowerShell), last in nightly.

## Repository bridge

See [CI bridge and verdict](ci-bridge.md#repository-bridge).

## The verdict

See [CI bridge and verdict](ci-bridge.md#the-verdict).

## Object cache service

- Main publishers: `linux-lint` (GitHub), `apple-lint` (Mac GitLab); credential bucket only. Branch/quarantine restore only; main fails on upload error; cross-host runs never fill store.
- Archive/restore holds Cargo package-cache download lock (blocks mutations/GC; readers continue). Fetch before lock; upload after unlock.
- Private Cargo homes share registry/config, isolate Git/usage. Publish supervises cancel, records presence after restore. Cleanup keeps `Cargo.lock` pins/readers under both locks, clears presence on Git prune.
- Before daemon stop, save sanitized job-keyed report to `.ci-artifacts/cache/` (also on failure): kache/sccache, rev, costs, key-history digests. Unknowns stay unknown; no raw config/env/args; current key only.
- Root `justfile` disables kache store-wide scheduler on Linux CI runners before xtask bootstrap (CPU/memory limits admit compiles). Other runs keep it on.
- Local RustFS (no shared/public S3): Mac launchd `127.0.0.1:9000`; Linux Compose `127.0.0.1:19000`.
- Mac: `ci host mac install-cache` installs `toolchains/rustfs/`, stages `com.zvuk.kithara-ci.cache.plist` (not started). `services/ci-cache/macos.env` sets scopes/quotas. Agent runs `ci cache serve --root <host-root>/services/ci-cache` (private `admin-home` for rc; launchd restarts).
- Migration: drain writers, copy offline (never share writable dir). Stop container, disable restart, start native, check writes/reuse, update envs, resume. Rollback stops native, restores backup. After acceptance, remove idle Colima agent/profile; delete VM with Colima, not host data.
- Supervisors keep admin/client identities, init buckets/lifecycle with `ci::cache::provision`, run audit receiver + evictor (host dirs only, no named volumes).
- Linux: `docker/ci-cache.compose.yml` + host env file (Docker init forwards stops). Refresh `/etc/kithara-ci/cache-compose/source`, save `source.before-<stamp>`, rebuild for policy changes. Check running source:

```sh
docker inspect kithara-ci-cache \
  --format '{{index .Config.Labels "com.docker.compose.project.working_dir"}}'
```

- Recreate from deployment copy + complete `linux.env`. Empty-key denial = `ListBucket` policy error. Full env needs `CACHE_ENV_FILE` + `env_file` (`--env-file` only interpolates Compose).
- Quotas: whole KiB/MiB/GiB/TiB; `CACHE_BUCKET_QUOTA_<SCOPE>` overrides `CACHE_BUCKET_QUOTA` for `CACHE_SCOPES` (omitted scopes lost). Start clears RustFS quotas (RustFS 1.0.1 lock returns 503 after 5 s; ~10,000/day Linux, 2026-10-06). Manual `rc bucket quota set` lasts until restart.
- Routine kache counters use Unix IPC stats, not `kache stats --json` (walks blobs, syncs Linux extents). Maintenance uses foreground daemon (private runtime, auto-GC off) + `kache gc --json` (busy/skipped fails); timeouts reap owned process group. Failed scopes stay unknown.
- Compiler cache has no age rule. RustFS posts 1 audit record/request to loopback (sole allowed origin; shared network). Read/write = use. Every 30 min, buckets >= 4/5 quota evict oldest-used to < 13/20, saving reads to `ci-cache-recency` (1 object/scope; unreadable set aside). Lost events only age entries. Free space bounds; `docker logs kithara-ci-cache` logs passes.

## Storage policy

| Key | Purpose |
| --- | --- |
| `sccache_size` | kache local target (host + job store); S3 fallback unreserved; imports can exceed |
| `removable_roots` | Whole trees deleted (never delete individual Cargo/Gradle/sccache files) |
| `active_lease_hours` | Tree lease TTL |
| `log_limit_bytes` | Log rotation limit |
| `build_cache_size` | Build cap/kernel (Mac admission; Linux 10 min sweep) |
| `job_room_wait_seconds` | Max volume-room wait |
| `cache_namespaces` | Live dirs (`cargo`, `kache`); edit `/etc/kithara-ci/mac-host.toml` when adding |
| `cleanup_deadline_seconds` | Pass cap, 30 min default (Mac watchdog; Linux `TimeoutStartSec`) |

- Size `sccache_size` with protected set (unknown bytes stay unknown), Cargo slots, RustFS, guest disks, floor.
- Keep 2 jobs until matched trials qualify more (10 cores: 4 workers/job at 2 slots, 3 at 3, including bootstrap). Need >= 3 paired runs of same cohort/cache class (failures, swap, pressure, timing).
- Thresholds are used-vs-quota bytes; cleanup reads free-to-keep (shared APFS reports `Normal` while refusing jobs). `diskutil apfs` has no `-quota` after creation.
- Mac owns native builds. Bootstrap xtask and idle targets GC superseded Cargo units under locks/lease (newest, reachable deps, 1-day window). `cache-exec` leases target through child run and cache stop.
- At `Soft` or worse after stale trees and compiler GC, reclaim idle builds to soft floor (past cap). Keep live jobs and retained iOS handoffs.
- Prune default `KitharaDemo-*` DerivedData only after 1 stale day and idle checks. Keep leased and busy trees. Scratch `kache` job dirs also need age and idle checks.
- Health and cleanup report service-cache and simulator footprints. Simulator devices stay report-only. Cleanup runs no `simctl` mutation. APFS free space already includes them. Do not subtract them again.
- The cache service owns object eviction. Its RustFS launcher uses the `high_latency` drive timeout profile.
- Leased build bytes still count against ceiling. Never age-prune base VM bundle (only `tart create --from-ipsw` rebuilds). Delete clones only when tart reports stopped + untouched 1 day (`tart clone` CoW overstates size). `CiEnvironment` puts `TMPDIR` in `/tmp/kithara-ci` (short sockets, guest-bindable; prune by age alone, `lsof` costs hours).
- Safe reclaim keeps service data/config. A soft-floor miss warns; unresolved aggressive pressure fails cleanup. Runtime deletion is explicit maintenance only.
- Each pass runs kache collector on native stores (local-only runtime), bypassing 6 h import pin (keeps locks and in-flight restores). Prediction hints expire in 1 day.
- Run `ci host mac health` / `ci host mac cleanup`. Because `KeepAlive` restarts forever, health checks each `always_on_agents` process (missing ones stall jobs at `pending`).
- `ci host linux health` (2 min timer) rejects stopped/failed services (allows ephemeral exits) and unreachable crate index/GitHub. Check GitHub registration separately.
- Non-overlapping schedulers (`opendir` hung > 1 day once silenced cleanup). Use least-free volume and floor shortfall; never sum APFS free space.

## GitLab project settings

Protect `develop`, release tags, `release` env, runner/release/bridge credentials. Keep publish manual, maintainer-only. Set nightly/weekly kind var for `.gitlab-ci.yml`. Terminal checkouts without iOS retention marker need no age lease (still need unchanged API snapshots, lease fence, idle tree). Published iOS handoffs keep server-clock retention. A native or Safari receipt keeps that retention only while its consumer is unfinished. Soft pressure drops that receipt lease on a terminal pipeline. Active jobs, lease holders, and uncertain evidence stay protected.

### Renaming the default branch

Rules read `$CI_DEFAULT_BRANCH` (no repo edit):

1. Create branch, then move default-branch setting (before move, pushes use `branch`, not `main`).
1. Protect new branch before deleting old (protected vars reach protected branches only).
1. Repoint schedules (each keeps its creation branch).
1. Retarget open MRs (GitLab closes them with their target).
1. Set `gitlab_branch` on host; run `ci host mac activate-bridge`.
1. Delete old branch last.
