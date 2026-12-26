use js_sys::{Array, Object, Reflect};
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};

use crate::{
    master_slots::{FfiMasterEdit, FfiMasterFx},
    player::AudioPlayer,
    web::marshal::{get_bool, get_f64, get_str, get_u64, set_bool},
};

fn index(edit: &JsValue, key: &str) -> Result<u8, JsValue> {
    get_u64(edit, key)
        .and_then(|value| u8::try_from(value).ok())
        .ok_or_else(|| JsValue::from_str("expected an unsigned byte index"))
}

fn choice(edit: &JsValue) -> Result<Option<FfiMasterFx>, JsValue> {
    let value = Reflect::get(edit, &"choice".into())?;
    if value.is_null() {
        return Ok(None);
    }
    match value.as_string().as_deref() {
        Some("sub") => Ok(Some(FfiMasterFx::Sub)),
        Some("tone") => Ok(Some(FfiMasterFx::Tone)),
        Some("glue") => Ok(Some(FfiMasterFx::Glue)),
        Some("drive") => Ok(Some(FfiMasterFx::Drive)),
        _ => Err(JsValue::from_str("unknown master choice")),
    }
}

fn decode(edit: JsValue) -> Result<FfiMasterEdit, JsValue> {
    let slot = index(&edit, "slot")?;
    match get_str(&edit, "kind").as_deref() {
        Some("select") => Ok(FfiMasterEdit::Select {
            slot,
            choice: choice(&edit)?,
        }),
        Some("switch") => Ok(FfiMasterEdit::Switch {
            slot,
            enabled: get_bool(&edit, "enabled")
                .ok_or_else(|| JsValue::from_str("expected enabled boolean"))?,
        }),
        Some("control") => Ok(FfiMasterEdit::Control {
            slot,
            choice: choice(&edit)?.ok_or_else(|| JsValue::from_str("control requires a choice"))?,
            index: index(&edit, "index")?,
            value: get_f64(&edit, "value")
                .ok_or_else(|| JsValue::from_str("expected control value"))?,
        }),
        _ => Err(JsValue::from_str("unknown master edit")),
    }
}

#[wasm_bindgen]
impl AudioPlayer {
    /// Submit an array of edits with a zero-based slot and a kind.
    /// Use select with choice (sub, tone, glue, drive or null), switch with
    /// enabled, or control with choice, zero-based index and native value.
    /// # Errors
    /// Rejects the entire batch on a malformed edit or Host refusal.
    #[wasm_bindgen(js_name = editMasterSlots)]
    pub fn edit_master_slots_js(&self, edits: JsValue) -> Result<(), JsValue> {
        let edits = edits
            .dyn_into::<Array>()
            .map_err(|_| JsValue::from_str("expected master edit array"))?;
        let batch: Result<Vec<_>, _> = edits.iter().map(decode).collect();
        self.edit_master_slots(batch?)
            .map_err(|error| JsValue::from_str(&error.to_string()))
    }

    /// Return confirmed choice, enabled and native controls in signal order.
    /// # Errors
    /// Returns an error if the session or a processor is unavailable.
    #[wasm_bindgen(js_name = masterSlots)]
    pub fn master_slots_js(&self) -> Result<Array, JsValue> {
        let positions = Array::new();
        let slots = self
            .master_slots()
            .map_err(|error| JsValue::from_str(&error.to_string()))?;
        for slot in slots {
            let item = Object::new();
            let name = match slot.choice {
                Some(FfiMasterFx::Sub) => JsValue::from_str("sub"),
                Some(FfiMasterFx::Tone) => JsValue::from_str("tone"),
                Some(FfiMasterFx::Glue) => JsValue::from_str("glue"),
                Some(FfiMasterFx::Drive) => JsValue::from_str("drive"),
                None => JsValue::NULL,
            };
            Reflect::set(&item, &"choice".into(), &name)?;
            set_bool(&item, "enabled", slot.is_enabled);
            let controls = Array::new();
            for value in slot.controls {
                controls.push(&JsValue::from_f64(value));
            }
            Reflect::set(&item, &"controls".into(), &controls)?;
            positions.push(&item);
        }
        Ok(positions)
    }
}

#[cfg(test)]
mod tests {
    use ::kithara::{host::MasterFx, platform::thread};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::web::{
        bridge,
        marshal::{set_f64, set_str},
    };

    fn edit(kind: &str) -> Object {
        let item = Object::new();
        set_str(&item, "kind", kind);
        set_f64(&item, "slot", 0.0);
        item
    }

    fn submit(player: &AudioPlayer, edits: &[Object]) -> Result<(), JsValue> {
        let batch = Array::new();
        for item in edits {
            batch.push(item);
        }
        player.edit_master_slots_js(batch.into())
    }

    fn confirm(player: &AudioPlayer, enabled: bool, amount: Option<f64>) {
        let published = player.master_slots_js().expect("published slots");
        assert_eq!(published.length(), 4);
        let slot = published.get(0);
        assert_eq!(get_bool(&slot, "enabled"), Some(enabled));
        let controls = Reflect::get(&slot, &"controls".into())
            .expect("controls")
            .dyn_into::<Array>()
            .expect("array");
        let choice = Reflect::get(&slot, &"choice".into()).expect("choice");
        if let Some(value) = amount {
            assert_eq!(choice.as_string().as_deref(), Some("glue"));
            assert_eq!(controls.length(), 1);
            assert_eq!(controls.get(0).as_f64(), Some(value));
        } else {
            assert!(choice.is_null());
            assert_eq!(controls.length(), 0);
        }
        let snapshot = bridge::with_session(|host| Ok(host.fx_snapshot())).expect("active Host");
        let first = &snapshot.master()[0];
        assert_eq!(first.choice(), amount.map(|_| MasterFx::Glue));
        let values = first.params().map(|param| param.value());
        assert!(values.eq(amount.into_iter().chain(amount.map(|_| f64::from(enabled)))));
    }

    #[kithara::test(wasm)]
    fn web_master_slots_round_trip_one_host_batch() {
        thread::set_wasm_shim_name("wasm-bindgen-test");
        bridge::initialize().expect("browser Host");
        let player = AudioPlayer::new_js();
        let select = edit("select");
        set_str(&select, "choice", "glue");
        let control = edit("control");
        set_str(&control, "choice", "glue");
        set_f64(&control, "index", 0.0);
        set_f64(&control, "value", 0.75);
        let on = edit("switch");
        set_bool(&on, "enabled", true);
        submit(&player, &[select.clone(), control.clone(), on.clone()]).expect("atomic assignment");
        confirm(&player, true, Some(0.75));
        let off = edit("switch");
        set_bool(&off, "enabled", false);
        submit(&player, &[off]).expect("bypass");
        confirm(&player, false, Some(0.75));
        set_f64(&control, "value", 1.5);
        assert!(submit(&player, &[on.clone(), control.clone()]).is_err());
        let fractional = edit("switch");
        set_bool(&fractional, "enabled", false);
        set_f64(&fractional, "slot", 0.5);
        assert!(submit(&player, &[on.clone(), fractional]).is_err());
        let malformed = edit("select");
        assert!(submit(&player, &[on, malformed]).is_err());
        confirm(&player, false, Some(0.75));
        let clear = edit("select");
        Reflect::set(&clear, &"choice".into(), &JsValue::NULL).expect("null");
        submit(&player, &[clear]).expect("clear");
        confirm(&player, false, None);
        submit(&player, &[select.clone()]).expect("recall");
        confirm(&player, false, Some(0.75));
        set_f64(&control, "value", 1.0 / 3.0);
        set_str(&select, "choice", "sub");
        submit(&player, &[control, select]).expect("restore defaults");
    }
}
