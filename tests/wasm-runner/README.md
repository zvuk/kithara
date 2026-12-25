# kithara-wasm-test-runner

`cargo test` runner for `wasm32-unknown-unknown` binaries configured in
`.cargo/config.toml`. Builds bindings, serves the test page on loopback, and
runs tests over `WebDriver` on page (`run_in_browser`) or worker
(`run_in_dedicated_worker`).

Inspect CLI without opening a browser:

```sh,doctest
cargo run --locked --profile test-release -p kithara-wasm-test-runner --bin wasm_test_runner -- --help
```

```sh
CHROMEDRIVER=/path/to/chromedriver \
  cargo +nightly test --target wasm32-unknown-unknown -p <crate> -- [FILTER] [--exact] [--include-ignored]
```

- `CHROMEDRIVER`, `GECKODRIVER`, or `SAFARIDRIVER` picks the browser;
  `<VAR>_ARGS` passes extra driver args (shell-split).
- Capabilities come from `webdriver.json`. Sends a key action before tests for
  Safari Web Audio activation.
- Chrome saves perf logs and network logs in `KITHARA_WEB_NETLOG_DIR` for
  traced fixtures.
- Starts adjacent `test_server` (built by `kithara-integration-tests`) unless
  `TEST_SERVER_PORT` already answers.
- `lock` test checks matching bindgen, `wasm-bindgen`, and `wasm-bindgen-test`
  versions. `protocol` test runs `kithara-wasm-runner-fixture` binaries in
  browser lanes.
