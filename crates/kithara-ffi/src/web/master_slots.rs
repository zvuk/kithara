use js_sys::{Array, Object, Promise, Reflect, futures::future_to_promise};
use kithara::{host::HostCommand, play::PlayError};
use kithara_command::{Seq, Ticket, When};
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};

use crate::{
    master_slots::{FfiMasterEdit, FfiMasterFx, FfiMasterMapping, FfiMasterUnit},
    player::AudioPlayer,
    types::FfiError,
    web::{
        bridge, inner,
        marshal::{get_bool, get_f64, get_str, get_u64, set_f64, set_str},
    },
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
        Some("param") => Ok(FfiMasterEdit::Param {
            slot,
            index: index(&edit, "index")?,
            value: get_f64(&edit, "value")
                .ok_or_else(|| JsValue::from_str("expected parameter value"))?,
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

#[inline(never)]
fn refusal(error: PlayError) -> JsValue {
    JsValue::from_str(&FfiError::from(error).to_string())
}

fn post(edits: JsValue) -> Result<Ticket<PlayError, Option<Seq>>, JsValue> {
    let edits = edits
        .dyn_into::<Array>()
        .map_err(|_| JsValue::from_str("expected master edit array"))?;
    let batch: Result<Vec<_>, _> = edits
        .iter()
        .map(|edit| decode(edit).map(Into::into))
        .collect();
    let changes = batch?;
    bridge::with_session(|host| {
        host.send(HostCommand::Fx {
            changes,
            at: When::Next,
        })
    })
    .map_err(refusal)
}

fn name(choice: FfiMasterFx) -> JsValue {
    JsValue::from_str(match choice {
        FfiMasterFx::Sub => "sub",
        FfiMasterFx::Tone => "tone",
        FfiMasterFx::Glue => "glue",
        FfiMasterFx::Drive => "drive",
    })
}

#[wasm_bindgen]
impl AudioPlayer {
    /// Submit an array of edits with a zero-based slot and a kind.
    /// Use select with choice (sub, tone, glue, drive or null), switch with
    /// enabled, param with index and value, or control with choice, index and value.
    /// The promise resolves on Host acceptance. Read masterSlots after render
    /// confirmation. A malformed edit or Host refusal rejects the whole batch.
    #[wasm_bindgen(js_name = editMasterSlots)]
    pub fn edit_master_slots_js(&self, edits: JsValue) -> Promise {
        let routes = self.inner.routes.clone();
        let ticket = if routes.arm() {
            post(edits)
        } else {
            Err(JsValue::from_str("player event channel unavailable"))
        };
        future_to_promise(async move {
            let result = match ticket {
                Ok(ticket) => inner::wait(ticket).await.map_err(refusal),
                Err(error) => Err(error),
            };
            result.inspect_err(|error| {
                routes.error(
                    error
                        .as_string()
                        .unwrap_or_else(|| "invalid master edit".into()),
                )
            })?;
            Ok(JsValue::UNDEFINED)
        })
    }

    /// Return confirmed menus, choices and native parameter domains in signal order.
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
            let choices = Array::new();
            for choice in slot.choices {
                choices.push(&name(choice));
            }
            Reflect::set(&item, &"choices".into(), &choices)?;
            Reflect::set(
                &item,
                &"choice".into(),
                &slot.choice.map_or(JsValue::NULL, name),
            )?;
            let params = Array::new();
            for param in slot.params {
                let record = Object::new();
                set_f64(&record, "value", param.value);
                set_f64(&record, "min", param.min);
                set_f64(&record, "max", param.max);
                set_str(
                    &record,
                    "unit",
                    match param.unit {
                        FfiMasterUnit::Ratio => "ratio",
                        FfiMasterUnit::Seconds => "seconds",
                        FfiMasterUnit::Frames => "frames",
                        FfiMasterUnit::Hertz => "hertz",
                        FfiMasterUnit::Decibels => "decibels",
                    },
                );
                let mapping = match param.mapping {
                    Some(FfiMasterMapping::Linear) => JsValue::from_str("linear"),
                    Some(FfiMasterMapping::Log) => JsValue::from_str("log"),
                    None => JsValue::NULL,
                };
                Reflect::set(&record, &"mapping".into(), &mapping)?;
                params.push(&record);
            }
            Reflect::set(&item, &"params".into(), &params)?;
            positions.push(&item);
        }
        Ok(positions)
    }
}

#[cfg(test)]
mod tests {
    wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_browser);

    use ::kithara::{
        host::{FxSlotParamSnapshot, MasterFx},
        platform::{
            sync::{Arc, Mutex},
            thread,
            time::Duration,
        },
    };
    use kithara_test_utils::{kithara, wait_until};

    use super::*;
    use crate::{observer::PlayerObserver, types::FfiPlayerEvent, web::marshal::set_bool};

    #[derive(Default)]
    struct Errors(Mutex<Vec<String>>);

    impl PlayerObserver for Errors {
        fn on_event(&self, event: FfiPlayerEvent) {
            if let FfiPlayerEvent::Error { error } = event {
                self.0.lock().push(error);
            }
        }
    }

    fn array(item: &JsValue, key: &str) -> Array {
        Reflect::get(item, &key.into()).unwrap().dyn_into().unwrap()
    }

    fn edit(kind: &str) -> Object {
        let item = Object::new();
        set_str(&item, "kind", kind);
        set_f64(&item, "slot", 1.0);
        item
    }

    async fn submit(player: &AudioPlayer, edits: &[Object]) -> Result<(), JsValue> {
        let batch = Array::new();
        for item in edits {
            batch.push(item);
        }
        player.edit_master_slots_js(batch.into()).await.map(drop)
    }

    async fn confirm(player: &AudioPlayer, enabled: bool, amount: Option<f64>) {
        wait_until(Duration::from_secs(5), "applied master slot", || {
            let slots = player.master_slots().expect("session snapshot");
            let first = &slots[1];
            first.choice == amount.map(|_| FfiMasterFx::Glue)
                && first
                    .params
                    .iter()
                    .map(|p| p.value)
                    .eq(amount.into_iter().chain(amount.map(|_| f64::from(enabled))))
        })
        .await
        .expect("render confirmation");
        let published = player.master_slots_js().expect("published slots");
        assert_eq!(published.length(), 5);
        let eq = published.get(4);
        assert_eq!(array(&eq, "choices").length(), 0);
        assert_eq!(array(&eq, "params").length(), 12);
        let slot = published.get(1);
        let menu = array(&slot, "choices");
        assert!(
            menu.iter()
                .filter_map(|v| v.as_string())
                .eq(["sub", "tone", "glue", "drive"])
        );
        let controls = array(&slot, "params");
        let choice = Reflect::get(&slot, &"choice".into()).expect("choice");
        if let Some(value) = amount {
            assert_eq!(choice.as_string().as_deref(), Some("glue"));
            assert_eq!(controls.length(), 2);
            let param = controls.get(0);
            assert_eq!(get_f64(&param, "value"), Some(value));
            assert_eq!(get_f64(&param, "min"), Some(0.0));
            assert_eq!(get_f64(&param, "max"), Some(1.0));
            assert_eq!(get_str(&param, "unit").as_deref(), Some("ratio"));
            assert_eq!(get_str(&param, "mapping").as_deref(), Some("linear"));
            assert_eq!(get_f64(&controls.get(1), "value"), Some(f64::from(enabled)));
        } else {
            assert!(choice.is_null());
            assert_eq!(controls.length(), 0);
        }
        let snapshot = bridge::with_session(|host| Ok(host.fx_snapshot())).expect("active Host");
        let first = &snapshot.master()[1];
        assert_eq!(first.choice(), amount.map(|_| MasterFx::Glue));
        let values = first.params().map(FxSlotParamSnapshot::value);
        assert!(values.eq(amount.into_iter().chain(amount.map(|_| f64::from(enabled)))));
    }

    #[kithara::test(wasm)]
    async fn web_master_slots_round_trip_one_host_batch() {
        thread::set_wasm_shim_name("wasm-bindgen-test");
        bridge::initialize().expect("browser Host");
        let player = Arc::new(AudioPlayer::new_js());
        let errors = Arc::new(Errors::default());
        player.set_observer(errors.clone());
        let select = edit("select");
        set_str(&select, "choice", "glue");
        let control = edit("control");
        set_str(&control, "choice", "glue");
        set_f64(&control, "index", 0.0);
        set_f64(&control, "value", 0.75);
        let on = edit("switch");
        set_bool(&on, "enabled", true);
        submit(&player, &[select.clone(), control.clone(), on.clone()])
            .await
            .expect("atomic assignment");
        confirm(&player, true, Some(0.75)).await;
        let off = edit("switch");
        set_bool(&off, "enabled", false);
        submit(&player, &[off]).await.expect("bypass");
        confirm(&player, false, Some(0.75)).await;
        let fixed = edit("param");
        set_f64(&fixed, "slot", 4.0);
        set_f64(&fixed, "index", 0.0);
        set_f64(&fixed, "value", 1.0);
        submit(&player, &[fixed.clone()]).await.unwrap();
        wait_until(Duration::from_secs(5), "EQ update", || {
            get_f64(
                &array(&player.master_slots_js().unwrap().get(4), "params").get(0),
                "value",
            ) == Some(1.0)
        })
        .await
        .unwrap();
        let invalid = edit("select");
        set_f64(&invalid, "slot", 4.0);
        set_str(&invalid, "choice", "glue");
        let refusal = submit(&player, &[on.clone(), invalid]).await.unwrap_err();
        assert_eq!(errors.0.lock().as_slice(), &[refusal.as_string().unwrap()]);
        for index in [12.0, 256.0] {
            set_f64(&fixed, "index", index);
            assert!(submit(&player, &[on.clone(), fixed.clone()]).await.is_err());
        }
        set_f64(&fixed, "index", 0.0);
        set_f64(&fixed, "value", 0.0);
        submit(&player, &[fixed]).await.unwrap();
        set_f64(&control, "value", 1.5);
        assert!(
            submit(&player, &[on.clone(), control.clone()])
                .await
                .is_err()
        );
        let fractional = edit("switch");
        set_bool(&fractional, "enabled", false);
        set_f64(&fractional, "slot", 0.5);
        assert!(submit(&player, &[on.clone(), fractional]).await.is_err());
        let malformed = edit("select");
        assert!(submit(&player, &[on, malformed]).await.is_err());
        confirm(&player, false, Some(0.75)).await;
        let drive = edit("control");
        set_str(&drive, "choice", "drive");
        set_f64(&drive, "index", 0.0);
        set_f64(&drive, "value", 0.5);
        submit(&player, &[drive.clone()]).await.unwrap();
        confirm(&player, false, Some(0.75)).await;
        let recall = edit("select");
        set_str(&recall, "choice", "drive");
        submit(&player, &[recall]).await.unwrap();
        wait_until(Duration::from_secs(5), "Drive recall", || {
            let slot = player.master_slots_js().unwrap().get(1);
            get_str(&slot, "choice").as_deref() == Some("drive")
                && get_f64(&array(&slot, "params").get(0), "value") == Some(0.5)
        })
        .await
        .unwrap();
        let clear = edit("select");
        Reflect::set(&clear, &"choice".into(), &JsValue::NULL).expect("null");
        submit(&player, &[clear]).await.expect("clear");
        confirm(&player, false, None).await;
        submit(&player, &[select.clone()]).await.expect("recall");
        confirm(&player, false, Some(0.75)).await;
        set_f64(&control, "value", 1.0 / 3.0);
        set_str(&select, "choice", "tone");
        set_f64(&drive, "value", 0.25);
        submit(&player, &[drive, control, select])
            .await
            .expect("restore defaults");
        wait_until(Duration::from_secs(5), "restore Tone", || {
            player.master_slots().expect("session snapshot")[1].choice == Some(FfiMasterFx::Tone)
        })
        .await
        .expect("restored position");
    }
}
