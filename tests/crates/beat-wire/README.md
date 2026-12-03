# kithara-beat-wire-tests

Data-only consumer regressions for beat-grid JSON and correctly rounded numeric
parsing. This crate has no dependency on `kithara-test-fixtures`, so fixture
features cannot supply the parser contract during an isolated consumer probe.

The regular workspace test lane discovers the package. Its isolated precision
probe is `cargo test -p kithara-beat-wire-tests --profile test-release`; CI
acceptance uses the repository `just test` harness and the PR package selection.
The `grid` benchmark reuses the owning beat crate's benchmark source.

## Usage

```sh
just test run --narrow='package(kithara-beat-wire-tests)'
```

See the [beat-grid contract](https://github.com/zvuk/kithara/wiki/kithara-beat).
