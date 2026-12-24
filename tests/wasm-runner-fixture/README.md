# kithara-wasm-runner-fixture

This crate supplies browser and worker fixtures for the wasm test runner.
The `browser` binary runs on the page; `worker` runs in a dedicated worker.
Each has one passing, one failing, and one ignored test.
The browser passing test also requires genuine user activation from the runner.

Browser lanes build both binaries without running them and pass their paths
to the `kithara-wasm-test-runner` protocol test.
Run the browser lanes with `just test wasm`.
To build only the fixtures, run:

```sh
cargo +nightly-2026-09-30 test --target wasm32-unknown-unknown -p kithara-wasm-runner-fixture --no-run
```
