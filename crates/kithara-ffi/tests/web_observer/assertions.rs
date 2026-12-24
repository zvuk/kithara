use js_sys::{Array, Object, Reflect};
use wasm_bindgen::{JsCast, JsValue};

use super::{
    decode, decode_item, encode, encode_item, item_assertions, player_assertions,
    types::{FfiItemEvent, FfiPlayerEvent},
};

pub(super) fn player_round_trip(event: &FfiPlayerEvent, required: &[&str]) {
    let encoded = encode::encode(event);
    let decoded = decode::decode(&encoded).expect("player event must decode");
    player_assertions::player_equal(&decoded, event);
    for key in required {
        assert!(
            decode::decode(&encoded_without(&encoded, key)).is_none(),
            "{event:?} without {key}"
        );
    }
}

pub(super) fn item_round_trip(event: &FfiItemEvent, required: &[&str]) {
    let encoded = encode_item::encode_item_event(event);
    let decoded = decode_item::decode_item_event(&encoded).expect("item event must decode");
    item_assertions::item_equal(&decoded, event);
    for key in required {
        assert!(
            decode_item::decode_item_event(&encoded_without(&encoded, key)).is_none(),
            "{event:?} without {key}"
        );
    }
}

fn encoded_without(encoded: &JsValue, path: &str) -> JsValue {
    let copy = if Array::is_array(encoded) {
        Array::from(encoded).unchecked_into::<Object>()
    } else {
        Object::assign(&Object::new(), encoded.unchecked_ref::<Object>())
    };
    if let Some((key, rest)) = path.split_once('.') {
        let key = JsValue::from_str(key);
        let child = Reflect::get(encoded, &key).expect("nested wire value");
        let child = encoded_without(&child, rest);
        Reflect::set(&copy, &key, &child).expect("copy nested wire value");
    } else {
        assert!(
            Reflect::delete_property(&copy, &JsValue::from_str(path)).expect("delete required key")
        );
    }
    copy.into()
}
