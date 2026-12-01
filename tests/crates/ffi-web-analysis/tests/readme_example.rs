use std::{cell::Cell, rc::Rc};

use kithara_ffi::player::AudioPlayer;
use wasm_bindgen::{JsValue, prelude::Closure};
use wasm_bindgen_test::wasm_bindgen_test;

#[wasm_bindgen_test]
fn readme_ffi_web_analysis_example() {
    let player = AudioPlayer::new_js();
    assert_eq!(player.item_count_js(), 0);
    assert!(player.set_analysis_observer_js(JsValue::NULL).is_err());

    let calls = Rc::new(Cell::new(0_usize));
    let calls_ref = Rc::clone(&calls);
    let observer = Closure::wrap(Box::new(move |_event: JsValue| {
        calls_ref.set(calls_ref.get() + 1);
    }) as Box<dyn FnMut(JsValue)>);
    assert!(
        player
            .set_analysis_observer_js(observer.as_ref().clone())
            .is_ok()
    );
    assert!(player.analyze_js(1.0).is_err());
    assert_eq!(calls.get(), 0);
}
