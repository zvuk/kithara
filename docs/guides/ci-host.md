# Dedicated CI host

Mac mini runs `xtask ci`. Untracked profiles live outside repo (`xtask/tests/fixtures/ci-mac-host.toml`, `ci-linux-host.toml`, `ci-linux-gitlab-host.toml`). `.config/ci-pins.toml` owns versions. Set `KITHARA_CI_HOST_CONFIG=/etc/kithara-ci/mac-host.toml` (`C:/KitharaCI/mac-host.toml` on Windows).

## Install and provisioning

- `xtask ci host mac`: run `bootstrap`, `install-host-tools`, `finish` (`sudo -E`) from a reviewed commit into `/Volumes/KitharaCI/services`; continue in `kithara-ci` GUI.
- Linux images pin `RUST_VERSION`, `RUST_BASE_DIGEST`, and tool args. Apple lanes need Xcode license/first-launch. Lanes prepend nextest pin to `PATH`.
- `ci host provision` never runs on push (`host:provision` needs default branch + `KITHARA_PROVISION=1`; GitHub uses manual `Host`). Unreviewed/quarantine refs never provision shared hosts.
- Needs non-ephemeral Linux runner (`vars.KITHARA_HOST_RUNNER_LABEL`, Docker, `systemctl`), Rust, passwordless `sudo -n` (macOS runs `toolchains/shared-bin/kithara-ci`, never per-generation xtask cache).

`/etc/sudoers.d/kithara-ci` (`sudo visudo -cf /etc/sudoers.d/kithara-ci`, no wildcard):

```sudoers
kithara-ci ALL=(root) NOPASSWD: /Volumes/KitharaCI/toolchains/shared-bin/kithara-ci ci host mac --config /etc/kithara-ci/mac-host.toml --pins .config/ci-pins.toml install-services
```

## GitLab runners

Linux: [ci-linux-host.md](ci-linux-host.md).

| Config | Jobs | Tag | Notes |
| --- | --- | --- | --- |
| `config.toml` | `N - 1` | `kithara-macos` | Android, release, non-sim Apple |
| `device.toml` | 1 | `kithara-apple-device` | `apple:ios-test` only |
| `control.toml` | 1 | `kithara-macos-control` | Builds nothing |
| `measured.toml` | 1 | `kithara-macos-measured` | Issued paused |

- `job_concurrency = N` (min 2); tokens `macos-1`..`macos-(N-1)` in `~/.config/kithara-ci/runner-<name>.token` (`0600`). Budget: `floor((cores - 1) / N)`. Keep release protected; drain old runner before `device.toml`.
- Other tokens use `GITLAB_TOKEN` (`create_runner`); `CI_PROJECT_ID` checks tags/ownership. Health checks 4 processes.
- Agents run `shared-bin/kithara-ci` (`host:replace-binary`). Mac runs no Linux/Docker/Colima runner. `build_root` separates checkouts; `gitlab_url` uses platform trust.

## Apple USDT observer

`apple:usdt` runs `sudo -n /usr/sbin/dtrace` on a same-user child (`kithara:::probe_0`..`probe_5`):

```sh
sudo -n /usr/sbin/dtrace -q -n 'syscall:::entry { exit(0); }' -c '/bin/true'
```

Fix SIP/entitlement blocks; never skip or use tracing. Agents need launchd `Interactive`.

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

- Main publishers: `linux-lint` (GitHub), `apple-lint` (Mac GitLab); credential bucket only. Branch/quarantine restore only; main fails on upload error; cross-host never fills store.
- Archive/restore holds Cargo download lock (fetch before, upload after). Private Cargo homes share registry/config, isolate Git/usage.
- Save sanitized reports to `.ci-artifacts/cache/` before daemon stop (no raw config/env/args). Linux CI disables kache store-wide scheduler before bootstrap.
- RustFS: Mac `127.0.0.1:9000` (launchd); Linux `127.0.0.1:19000` (Compose); no shared/public S3.
- Mac: `ci host mac install-cache` installs `toolchains/rustfs/` and `com.zvuk.kithara-ci.cache.plist`; `services/ci-cache/macos.env` sets scopes/quotas (`ci cache serve --root <host-root>/services/ci-cache`).
- Migration: drain writers and copy offline (never share writable dir). Stop container, disable restart, start native, check writes/reuse, update envs, resume. Rollback stops native and restores backup. After acceptance, remove idle Colima agent/profile. Delete VM with Colima, not host data.
- Linux: `docker/ci-cache.compose.yml` + env (`/etc/kithara-ci/cache-compose/source`; keep `source.before-<stamp>`). Set `CACHE_ENV_FILE` and `env_file` (empty-key denial = `ListBucket` error). Check source:

```sh
docker inspect kithara-ci-cache \
  --format '{{index .Config.Labels "com.docker.compose.project.working_dir"}}'
```

- Quotas: KiB/MiB/GiB/TiB (`CACHE_BUCKET_QUOTA_<SCOPE>`). Start clears RustFS quotas (1.0.1 lock 503 after 5 s).
- kache counters use Unix IPC (not `kache stats --json`); GC uses foreground daemon + `kache gc --json`.
- Evictor: 1 loopback audit event/request; every 30 min, >= 4/5 quota evicts oldest-used to < 13/20 (`ci-cache-recency`).

## Storage policy

See [CI host storage policy](ci-host-storage.md).

## GitLab settings

Protect `develop`, release tags, `release` env, and runner/release/bridge credentials. Keep publish manual and maintainer-only. Set nightly/weekly kind vars for `.gitlab-ci.yml`.

Terminal checkouts without iOS retention markers need no age lease. They still need unchanged API snapshots, a lease fence, and an idle tree. Published iOS handoffs keep server-clock retention. Native/Safari receipts keep retention only while their consumer is unfinished. Soft pressure drops receipt leases on terminal pipelines. Protect active jobs, lease holders, and uncertain evidence.

### Renaming the default branch

Rules read `$CI_DEFAULT_BRANCH` (no repo edit).

1. Create branch, then move default-branch setting (before move, pushes use `branch`, not `main`).
1. Protect new branch before deleting old (protected vars reach protected branches only).
1. Repoint schedules (each keeps its creation branch).
1. Retarget open MRs (GitLab closes them with their target).
1. Set `gitlab_branch` on host; run `ci host mac activate-bridge`.
1. Delete old branch last.
