# `#[kithara::test]` flags

A bare `#[kithara::test]` is a sync test on native and wasm. Flags combine, for
example `#[kithara::test(native, tokio, timeout(Long))]`. Flags include `tokio`,
`wasm`, `native`, `browser`, `timeout(...)`, `hang_timeout_secs(N)`,
`tracing(...)`, `soft_fail(...)`, `serial`, `multi_thread`, `selenium`, `loom`,
and `flash(true|false)`.

`loom` is a synchronous, unit-returning, opt-in model marker run by
`just test run --loom=on`. Ordinary test lanes run it once without Loom
exploration. The attribute supports `#[case]` / `#[case::name]`
parameterization and fixture injection.

The `miri` flag opts a test into the interpreter lane. Unmarked tests still
compile under Miri and are reported ignored. Native execution is unchanged.
`#[future]` injects an unpolled async fixture. `#[future(awt)]` awaits the
fixture before the test body and retains its value until test teardown. See
[crate contracts](https://github.com/zvuk/kithara/wiki/kithara-test-macros) for
per-flag semantics and the Flash/Loom debugging rules.

## Timeouts

`timeout(...)` accepts `TestBudget` tier names `Quick`, `Long`, `Heavy`, or
`Network`, including per-case `#[case(...; timeout(<Level>))]` overrides.
Duration expressions are compile errors. An omitted timeout uses `Quick`.

The tier names the allowance a scenario gets on its own clock: real seconds
on the real clock, virtual seconds under Flash. Real time is bounded
separately. Under Flash every tier gets one second of wall time. On the real
clock each tier gets its own allowance.

Under Flash, the allowance is read from the virtual clock and never armed on
it. A scenario spends it only by moving that clock. Waits the engine cannot
see, such as an OS thread, socket, or `flash(false)` region, spend wall time
instead.

## Platforms

`#[kithara::test]` and `#[kithara::test(platform = default)]` use the shared
`DEFAULT_TEST_PLATFORMS` selection in `kithara-test-args`. Its initial empty
selection preserves ordinary portable tests without an OS requirement or a
platform prefix. A case that explicitly names `default` resets the function
selection. An omitted case selection inherits the function selection.
In `[default, android]`, default is restricted to targets not matched by the
explicit entries, so each input is still emitted once per target.

`platform = all` declares a shared contract for every platform lane and emits
each case once on the current target. `platform = [linux, android]` declares
target-specific variants from the same cases. `platform = not(android)` excludes
Android. A case can override the function selection with its own leading
`platform = ...` argument. Positive selections use `platform_<name>_` test
names. `all` uses `platform_all_`, and exclusions use `platform_not_<name>_`.

## Feature guards

`feature = "flash"` requires a Cargo feature for the whole test.
`#[case(feature = "name", values)]` adds a case requirement. Both guards must
hold. `android(feature = "client-host")` qualifies only that platform entry,
so `[default, android(feature = "client-host")]` retains default when the
Android feature is off. Feature guards are independent of runtime `flash(...)`.
The macro import must remain available when the guarded feature is off.

See the [kithara-test-macros README](../README.md).
