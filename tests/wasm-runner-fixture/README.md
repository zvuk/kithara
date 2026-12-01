# kithara-wasm-runner-fixture

Minimal `wasm-bindgen-test` binaries for the `kithara-wasm-test-runner`
`protocol` test: `browser` runs on the page and `worker` in a dedicated
worker. Each exports one passing, one failing and one ignored test. The
browser passing test also requires genuine user activation from the runner.
The browser lanes build them with `--no-run` and pass their paths to the
`protocol` test.

## Usage

```rust,no_run
pub(crate) fn is_cross_origin_isolated() -> Option<bool> {
    js_sys::Reflect::get(&js_sys::global(), &"crossOriginIsolated".into())
        .ok()
        .and_then(|value| value.as_bool())
}
```
