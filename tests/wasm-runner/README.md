# kithara-wasm-test-runner

The `cargo test` runner for `wasm32-unknown-unknown` test binaries.
`.cargo/config.toml` names it as the target runner, so cargo hands it each
Wasm test binary. It generates the bindings, serves the test page on a
loopback port and runs the tests in a headless browser over `WebDriver`, on
the page (`run_in_browser`) or in a dedicated worker
(`run_in_dedicated_worker`).

Inspect the built runner's CLI without opening a browser:

```sh,doctest
cargo run --locked --profile test-release -p kithara-wasm-test-runner --bin wasm_test_runner -- --help
```

```sh
CHROMEDRIVER=/path/to/chromedriver \
  cargo +nightly test --target wasm32-unknown-unknown -p <crate> -- [FILTER] [--exact] [--include-ignored]
```

`CHROMEDRIVER`, `GECKODRIVER` or `SAFARIDRIVER` selects the browser, and
`<VAR>_ARGS` passes extra driver arguments, split as a shell splits them.
Session capabilities come from `webdriver.json`. Before running tests, the
runner waits for the page to initialize and sends a `WebDriver` key action to
start the page, supplying the genuine user activation required by Safari Web Audio.
For the traced fixtures Chrome also records performance logs, and a network log
in `KITHARA_WEB_NETLOG_DIR` when the lane names one. The media fixtures come
from `test_server`, which `kithara-integration-tests` builds next to the runner;
the runner starts it
unless one already answers on `TEST_SERVER_PORT`.

The `lock` test fails when the bindgen generator, the `wasm-bindgen` runtime
and the `wasm-bindgen-test` harness resolve to different versions. The
`protocol` test runs the `kithara-wasm-runner-fixture` binaries in both modes
and is selected only by the browser lanes.
