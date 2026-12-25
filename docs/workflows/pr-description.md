# PR Description Contract

Canonical shape for PR descriptions.

A reviewer must understand the change from the PR description alone, without
reopening the issue, handoff, or chat history.

Include:

- `Summary`: plain prose stating what changed, why it changed, and reviewer impact.
- `Behavior / scope`: the main contract change and affected area.
- `Validation`: exact commands run locally, or explicit `not run` entries.
- `Surface impact`: whether public API, platform/runtime, or perf-sensitive paths changed.
- `Risks / follow-ups`: deferred work, uncertainty, or extra review focus.

State every impact field explicitly. Write `none` when there is no impact.
Follow `docs/guides/writing-style.md`: use compact ASD-STE100, IEEE 830
contract precision, and zero filler.

Use this template:

```md
## Summary
Plain-language prose covering what changed, why it changed, and what it means.

## Behavior / scope
- contract or behavior: ...
- affected area: ...

## Validation
- `...`
- not run: ...

## Surface impact
- Public API: none | changed: ...
- Platform/runtime: none | changed: browser/wasm | apple | android | native app | tooling surface
- Perf-sensitive paths: none | changed: ...

## Risks / follow-ups
- none
```
