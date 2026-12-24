# CI checks

Keep infrastructure in this checkout. Review the runner change and its consumer at the same revision.

## Check ownership

| Area | Keep in the tooling gate | Check at deployment or provider |
| --- | --- | --- |
| Lane model, bridge, verdict | Manual input, trust, evidence, replay, cancellation | Required job outcomes and queue delay |
| GitLab catalog and pipelines | Manual input and report paths | YAML expansion, signing isolation, dependencies and runner selection |
| GitHub workflows | Authorization and required results | Workflow syntax, token scope, report uploads and dispatch |
| Host, bootstrap, self-cache | Locking, path containment, ownership, failure cleanup, version parsing | Mounts, binaries, quotas, services |
| Cache, image, transport | Integrity, restore isolation, eviction and retry behavior | Connectivity, hit rate, capacity |

Check host settings on a test worker. Do not copy service commands into tests.
Do not simulate a service manager or a runner API in the PR gate.

Change each setting in its source file. If the code has a defect, add a test that shows the defect.
Do not add a Rust assertion that searches installed scripts for command text.
Keep a policy test until the replacement rejects the same unsafe input.

## Job selection

Edit the lane settings in `.config/xtask.toml`.
Run `just ci gitlab` to update the GitLab catalog.
Run `just ci gitlab --check` to compare the catalog with the settings.

Keep the checks for changed paths, dependencies and test filters.
Compare the selected jobs and the filters for each provider with the same base commit.
Check the draft and full review paths separately.

## Local checks

Run `just lint gate` for static checks and xtask tests.
This command needs no runner administration privileges.

## Compiler cache

Run `just ci cache-verify` on the target runner after a change to the compiler cache.
Use the environment file for that runner.
Check reuse between independent daemons.
Check the service after cleanup.
Keep these operations out of the local test suite.

## Provider checks

Use GitHub Actions to check the workflow on the candidate commit.
Use GitLab CI Lint to check the parent and child pipelines.
Check the revision of each included file.
A syntax check does not run the jobs.

## Runner acceptance

1. Stop new jobs on the runner.
1. Wait for the active jobs to stop.
1. Check the disk and the free space with the service account.
1. Check write access to the build directory. Check that the host has the required programs.
1. On Windows, check the cache tools and the FFmpeg and libclang paths.
  Use the [Windows setup script](../../.config/windows/provision.ps1) to identify the required paths.
1. Use the protected job to install the host binary and its configuration together.
1. Run the review pipeline on the candidate.
1. Check that the parent pipeline, the child pipeline and the final result refer to the same commit.
1. Check each required Apple, Linux, Windows, Android and browser job.
1. Check the schedule for device jobs on the target runner.
1. Check the versions of the cache client and the engine.
1. Restore and compile a small target.
1. Read the journal after the next job.
1. Check the logs, queue delay, disk usage and cache hit rate on the provider and host dashboards.
1. Record the links to the jobs, the commit SHA and the results.

If a required job does not run or fails, keep acceptance open.
A manual job needs a successful result.

## Review of access and results

1. Check that the hosted job rejects a request from an unauthorized account.
1. Check that no job on a private runner starts after this rejection.
1. Check that a review job cannot publish a release or change a host.
1. Use a test token to check which repositories receive the authorization header.
1. Check that the stress controller uses the trusted revision and a separate directory for the test source.
1. Reject a report outside the temporary directory of the job.
1. Check that a missing report or a canceled producer causes a failed result.
1. Check that the test timeout expires before the dump timer and the runner limit.

## Slow jobs

Use the job history for the same lane and runner type.
Record the commit, runner, queue time and run time for each job.
Find the sequence of jobs that determines the pipeline duration.
Use the job log to separate setup, cache transfer, compilation and tests.
A local test result gives no evidence about queue time or runner speed.

## Recovery

1. Stop new jobs on the affected runner.
1. Wait for the active jobs to stop.
1. Use the protected job to restore the last good host binary and its configuration.
1. Before you accept new jobs, repeat the checks.

## Ready test selection

Set `affected_tests = true` in the lane table in `.config/xtask.toml`.
Use this setting for nextest suites with the same arguments on main and Ready runs.
The planner reads the original Cargo graph.
The test harness applies the filter to test execution only.
Compile-only steps keep all targets.

CI records whether the filter comes from affected selection or an explicit request.
An automatic filter can leave no eligible cases after the default nextest filter.
Cargo keeps the original build scope in this case.
An empty selection contributes no passing test cases.
Explicit filters fail on empty results by default.

GitLab supplies `KITHARA_MERGE_REQUEST_BASE_SHA` for merge requests.
The bridge supplies `KITHARA_QUARANTINE_BASE_SHA` for imported pull requests.
A fixed plan or an explicit filter takes precedence.
A missing base or an uncertain graph keeps the full suite.

List lint inputs in `ext.ci.tooling_config`.
Use a final slash for a directory.
If only these inputs change, automatic Ready checks omit the clock suites.
For a change to `.config/xtask.toml`, the planner compares shared settings and the selected lane with the merge base.
Changes to other lanes alone do not start this suite.
An explicit lane request keeps the lane.

GitLab can reuse a passed Draft for the same head and base.
The lane must have the same test arguments in both runs.
Reuse also needs a successful result for that job in the prior Draft pipeline.
A profile change does not prove that the job ran.
Without job evidence, Ready does not subtract the Draft scope.
The `gitlab-only` profile includes Draft jobs from the GitHub lane list.
The verdict uses the base for the current pipeline.
An explicit `--base` takes precedence.

## Build inputs

Set suite arguments and job variables in the lane table.
Set nextest profiles in `.config/nextest.toml`.
The harness reads these settings at run time.
The `ext.xtask.cache.extra_inputs` list specifies additional files for the xtask build key.
The cache excludes package directories named `tests/fixtures`.
Keep compiler inputs outside these directories or add them to `extra_inputs`.
The image recipe controls the image build.
A change to a shared CI file can also select more jobs.
Check job selection, build time and test time separately.

## Apple build reuse

Run each measured Apple suite in one job on its runner slot's default checkout.
Keep the target directory beside that checkout.
The measured lock covers compilation and test execution.
Do not add pipeline or job IDs to these checkout paths.
Target snapshots include absolute source paths because Cargo outputs can contain them.
Keep the snapshot path and toolchain checks.
Check a second run on the same slot for retained build reuse.
A compiler-cache hit alone does not prove that Cargo reused the target graph.
