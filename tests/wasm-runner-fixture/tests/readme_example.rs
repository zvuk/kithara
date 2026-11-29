pub(crate) fn is_cross_origin_isolated() -> Option<bool> {
    js_sys::Reflect::get(&js_sys::global(), &"crossOriginIsolated".into())
        .ok()
        .and_then(|value| value.as_bool())
}
