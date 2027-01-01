use js_sys::{Object, Reflect};
use kithara::events::TrackId;
use wasm_bindgen::{JsCast, JsValue};

use crate::types::{FfiCrossfadeLength, FfiSourceFailure, FfiSourceFailureKind};

pub(crate) mod consts {
    pub(crate) const DETAIL: &str = "detail";
    pub(crate) const FAILURE: &str = "failure";
    pub(crate) const KIND: &str = "kind";
    pub(crate) const RETRY_AFTER_SECS: &str = "retry_after_secs";
}

#[inline(never)]
pub(crate) fn set_str(obj: &Object, key: &str, val: &str) {
    set_js(obj, key, &JsValue::from_str(val));
}

#[inline(never)]
pub(crate) fn set_f64(obj: &Object, key: &str, val: f64) {
    set_js(obj, key, &JsValue::from_f64(val));
}

#[inline(never)]
pub(crate) fn set_bool(obj: &Object, key: &str, val: bool) {
    set_js(obj, key, &JsValue::from_bool(val));
}

/// Set `key` to a lossless `u64`. A `Number` rounds above 2^53, so the wire
/// carries a `BigInt`.
#[inline(never)]
pub(crate) fn set_u64(obj: &Object, key: &str, val: u64) {
    set_js(obj, key, &JsValue::from(js_sys::BigInt::from(val)));
}

/// Read a `u64` set by [`set_u64`], tolerating a whole `Number` below 2^53.
#[inline(never)]
pub(crate) fn get_u64(val: &JsValue, key: &str) -> Option<u64> {
    let raw = Reflect::get(val, &JsValue::from_str(key)).ok()?;
    if let Some(big) = raw.dyn_ref::<js_sys::BigInt>() {
        return u64::try_from(big.clone()).ok();
    }
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    let number = raw.as_f64()?;
    if number.is_finite() && number >= 0.0 && number.fract() == 0.0 && number <= MAX_SAFE_INTEGER {
        num_traits::cast(number)
    } else {
        None
    }
}

#[inline(never)]
pub(crate) fn set_opt_f64(obj: &Object, key: &str, val: Option<f64>) {
    if let Some(val) = val {
        set_f64(obj, key, val);
    }
}

#[inline(never)]
pub(crate) fn set_opt_str(obj: &Object, key: &str, val: Option<&str>) {
    if let Some(val) = val {
        set_str(obj, key, val);
    }
}

#[inline(never)]
pub(crate) fn set_id(obj: &Object, key: &str, id: TrackId) {
    set_u64_f64(obj, key, id.as_u64());
}

#[inline(never)]
pub(crate) fn set_u64_f64(obj: &Object, key: &str, val: u64) {
    set_f64(obj, key, num_traits::cast(val).unwrap_or(0.0));
}

#[inline(never)]
pub(crate) fn set_opt_u64_f64(obj: &Object, key: &str, val: Option<u64>) {
    set_opt_f64(obj, key, val.and_then(num_traits::cast));
}

#[inline(never)]
pub(crate) fn set_js(obj: &Object, key: &str, val: &JsValue) {
    let _ = Reflect::set(obj, &JsValue::from_str(key), val);
}

#[inline(never)]
pub(super) fn set_retry_after(obj: &Object, key: &str, seconds: Option<u64>) {
    match seconds {
        Some(secs) => set_u64(obj, key, secs),
        None => set_js(obj, key, &JsValue::NULL),
    }
}

#[inline(never)]
pub(crate) fn set_opt_id(obj: &Object, key: &str, id: Option<TrackId>) {
    if let Some(id) = id {
        set_id(obj, key, id);
    }
}

#[inline(never)]
pub(crate) fn get_str(val: &JsValue, key: &str) -> Option<String> {
    Reflect::get(val, &JsValue::from_str(key))
        .ok()
        .and_then(|v| v.as_string())
}

#[inline(never)]
pub(crate) fn get_f64(val: &JsValue, key: &str) -> Option<f64> {
    Reflect::get(val, &JsValue::from_str(key))
        .ok()
        .and_then(|v| v.as_f64())
}

#[inline(never)]
pub(crate) fn get_bool(val: &JsValue, key: &str) -> Option<bool> {
    Reflect::get(val, &JsValue::from_str(key))
        .ok()
        .and_then(|v| v.as_bool())
}

#[inline(never)]
pub(crate) fn get_opt_id(val: &JsValue, key: &str) -> Option<TrackId> {
    get_f64(val, key).map(|raw| TrackId(num_traits::cast(raw.max(0.0)).unwrap_or(0)))
}

#[inline(never)]
pub(crate) fn get_id_req(val: &JsValue, key: &str) -> Option<TrackId> {
    Some(TrackId(
        num_traits::cast(get_f64(val, key)?.max(0.0)).unwrap_or(0),
    ))
}

pub(crate) fn narrow_f32(value: f64) -> f32 {
    num_traits::cast(value).unwrap_or(0.0)
}

pub(crate) fn discriminant(code: f64) -> u32 {
    num_traits::cast(code).unwrap_or(0)
}

#[inline(never)]
pub(crate) fn crossfade_length(value: &JsValue) -> Option<FfiCrossfadeLength> {
    let unit = get_str(value, "unit")?;
    let value = get_f64(value, "value")?;
    match unit.as_str() {
        "seconds" if value.is_finite() && (0.0..=f64::from(f32::MAX)).contains(&value) => {
            Some(FfiCrossfadeLength::Seconds(num_traits::cast(value)?))
        }
        "bars" if value.fract() == 0.0 && (1.0..=f64::from(u16::MAX)).contains(&value) => {
            Some(FfiCrossfadeLength::Bars(num_traits::cast(value)?))
        }
        _ => None,
    }
}

#[inline(never)]
pub(crate) fn encode_crossfade_duration(
    obj: &Object,
    duration: FfiCrossfadeLength,
) -> Result<(), JsValue> {
    let (unit, value) = match duration {
        FfiCrossfadeLength::Seconds(seconds) => ("seconds", f64::from(seconds)),
        FfiCrossfadeLength::Bars(bars) => ("bars", f64::from(bars)),
    };
    let dur = Object::new();
    Reflect::set(&dur, &"unit".into(), &unit.into())?;
    Reflect::set(&dur, &"value".into(), &value.into())?;
    Reflect::set(obj, &"duration".into(), &dur.into())?;
    Ok(())
}

/// Set `key` to a failure's wire shape: `{ kind, detail }`, plus
/// `retry_after_secs` as a number or `null` when the kind is rate limited.
#[inline(never)]
pub(crate) fn set_failure(obj: &Object, key: &str, failure: &FfiSourceFailure) {
    let wire = Object::new();
    set_str(&wire, consts::KIND, source_failure_kind_str(failure.kind));
    set_str(&wire, consts::DETAIL, &failure.detail);
    if let FfiSourceFailureKind::RateLimited { retry_after_secs } = failure.kind {
        set_retry_after(&wire, consts::RETRY_AFTER_SECS, retry_after_secs);
    }
    set_js(obj, key, &wire);
}

#[inline(never)]
pub(crate) fn get_failure(val: &JsValue, key: &str) -> Option<FfiSourceFailure> {
    decode_source_failure(Reflect::get(val, &JsValue::from_str(key)).ok().as_ref()?)
}

fn decode_source_failure(val: &JsValue) -> Option<FfiSourceFailure> {
    let kind_name = get_str(val, consts::KIND)?;
    Some(FfiSourceFailure {
        kind: decode_source_failure_kind(&kind_name, val),
        detail: get_str(val, consts::DETAIL).unwrap_or_default(),
    })
}

fn source_failure_kind_str(kind: FfiSourceFailureKind) -> &'static str {
    match kind {
        FfiSourceFailureKind::AuthExpired => "AuthExpired",
        FfiSourceFailureKind::Forbidden => "Forbidden",
        FfiSourceFailureKind::Unavailable => "Unavailable",
        FfiSourceFailureKind::RateLimited { .. } => "RateLimited",
        FfiSourceFailureKind::Offline => "Offline",
        FfiSourceFailureKind::TransientNetwork => "TransientNetwork",
        FfiSourceFailureKind::UnsupportedRange => "UnsupportedRange",
        FfiSourceFailureKind::DrmKeyRefused => "DrmKeyRefused",
        FfiSourceFailureKind::UnsupportedMedia => "UnsupportedMedia",
        FfiSourceFailureKind::Cancelled => "Cancelled",
        FfiSourceFailureKind::Other => "Other",
    }
}

fn decode_source_failure_kind(name: &str, val: &JsValue) -> FfiSourceFailureKind {
    match name {
        "AuthExpired" => FfiSourceFailureKind::AuthExpired,
        "Forbidden" => FfiSourceFailureKind::Forbidden,
        "Unavailable" => FfiSourceFailureKind::Unavailable,
        "RateLimited" => FfiSourceFailureKind::RateLimited {
            retry_after_secs: get_u64(val, consts::RETRY_AFTER_SECS),
        },
        "Offline" => FfiSourceFailureKind::Offline,
        "TransientNetwork" => FfiSourceFailureKind::TransientNetwork,
        "UnsupportedRange" => FfiSourceFailureKind::UnsupportedRange,
        "DrmKeyRefused" => FfiSourceFailureKind::DrmKeyRefused,
        "UnsupportedMedia" => FfiSourceFailureKind::UnsupportedMedia,
        "Cancelled" => FfiSourceFailureKind::Cancelled,
        _ => FfiSourceFailureKind::Other,
    }
}
