# CI host storage policy

Storage policy for dedicated CI hosts.
Host setup and scheduling: [Dedicated CI host](ci-host.md).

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
