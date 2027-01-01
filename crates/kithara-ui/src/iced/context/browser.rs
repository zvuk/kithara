#[cfg(target_arch = "wasm32")]
use web_sys::wasm_bindgen::{JsCast, closure::Closure};

#[cfg(target_arch = "wasm32")]
pub(super) struct Suppression {
    canvas: web_sys::Element,
    callback: web_sys::wasm_bindgen::closure::Closure<dyn FnMut(web_sys::Event)>,
}

#[cfg(target_arch = "wasm32")]
pub(super) fn attach() -> Option<Suppression> {
    let canvas = web_sys::window()?
        .document()?
        .query_selector("canvas")
        .ok()??;
    let callback = Closure::wrap(Box::new(|event: web_sys::Event| {
        event.prevent_default();
    }) as Box<dyn FnMut(_)>);
    if let Err(error) =
        canvas.add_event_listener_with_callback("contextmenu", callback.as_ref().unchecked_ref())
    {
        tracing::error!(?error, "context menu listener");
        return None;
    }
    Some(Suppression { canvas, callback })
}

#[cfg(target_arch = "wasm32")]
impl Drop for Suppression {
    fn drop(&mut self) {
        if let Err(error) = self.canvas.remove_event_listener_with_callback(
            "contextmenu",
            self.callback.as_ref().unchecked_ref(),
        ) {
            tracing::error!(?error, "context menu listener removal");
        }
    }
}
