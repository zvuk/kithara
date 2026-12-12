#[kithara::test(
    browser,
    timeout(kithara::platform::time::Duration::from_secs(5)),
    hang_timeout_secs(1)
)]
async fn executes_inside_browser_runner() {
    #[cfg(target_arch = "wasm32")]
    wasm::assert_browser_or_worker_global();
}

#[cfg(target_arch = "wasm32")]
mod wasm {
    use js_sys::Reflect;
    use wasm_bindgen::{JsCast, JsValue};

    pub(super) fn assert_browser_or_worker_global() {
        let global = js_sys::global();
        let has_document = Reflect::has(&global, &JsValue::from_str("document"))
            .expect("Reflect::has(document) must succeed");
        let is_worker = global
            .dyn_into::<web_sys::DedicatedWorkerGlobalScope>()
            .is_ok();

        assert!(
            has_document || is_worker,
            "expected browser window or dedicated worker global"
        );
    }
}
