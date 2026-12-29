# Review And Validation

Use this guide before you finalize a PR, handoff, or non-trivial change.

## Review Discipline

- Fix the whole bug class in the same concern: sibling entry points, sync/async
  twins, fast/slow paths, platform branches, and copied patterns.
- Keep one concern per PR. Same-class fixes are one concern; drive-by refactors
  are not.
- Treat test expectation changes as suspicious until the contract change is
  explicit.
- Do not weaken, skip, or delete existing tests or safety nets silently.
- Reject platform `#[cfg(...)]` gates scattered per import, constant, function,
  or test. Reject stacked `#[cfg(test)]` and platform `#[cfg(...)]` attributes.
  Reject per-target files made for one or two small helpers.
- Reject redundant prose, test comments, non-ASD-STE100 text, vague
  non-IEEE-830 contract wording, and skipped `just lint fix <paths>`.

## Tests

- Reject tests that copy live repository policy. A change to config values
  alone must not break a test if the code contract stays the same.
- Add an automated test for every behavior change unless the task says
  otherwise.
- Make each regression test fail for the right reason on the old code.
- Make every assertion able to fail. Assert the strongest useful invariant.
- Prefer exact normalized values over broad `contains` or "does not panic"
  checks.
- Keep tests deterministic, hermetic, and free of external network access.
- Do not use sleeps or timeouts to pass races. Await the condition or add a
  deterministic probe.

## Validation Reporting

- Report the exact commands you ran and what they proved.
- Keep fast compile, focused tests, architecture lint, and broad test runs as
  separate signals.
- If validation is blocked or skipped, state that explicitly.
- If a lint fails, open only the reported rule or check. Fix the design cause
  instead of suppressing the finding.
